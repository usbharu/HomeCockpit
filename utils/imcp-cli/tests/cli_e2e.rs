#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    io::Write,
    process::{Command, Stdio},
};

use imcp::{
    frame::{Address, Frame, FramePayload, MAX_ENCODED_FRAME_SIZE},
    parser::FrameParser,
};
use serde_json::Value;

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_imcp-cli")
}

fn encode_frame(frame: &Frame) -> Vec<u8> {
    let mut bytes = [0u8; MAX_ENCODED_FRAME_SIZE];
    let len = frame.encode(&mut bytes).expect("frame fits");
    bytes[..len].to_vec()
}

fn encode_frame_hex(frame: &Frame) -> String {
    hex::encode_upper(encode_frame(frame))
}

fn decode_wire_frame(bytes: &[u8]) -> Frame {
    let mut rx = vec![0u8; MAX_ENCODED_FRAME_SIZE * 2];
    let mut frame = vec![0u8; MAX_ENCODED_FRAME_SIZE * 2];
    let mut parser = FrameParser::new(&mut rx, &mut frame);
    parser.write_data(bytes).expect("wire frame fits");
    parser
        .next_frame()
        .expect("complete frame")
        .expect("valid frame")
}

#[test]
fn pack_and_unpack_round_trip_through_stdin() {
    let packed = Command::new(binary())
        .args([
            "pack",
            "--from",
            "0x01",
            "--to",
            "0x02",
            "--packet-type",
            "data",
            "--seq",
            "0x2A",
            "--data",
            "AA55",
        ])
        .output()
        .expect("pack should run");
    assert!(packed.status.success(), "pack failed: {:?}", packed);
    let wire_hex = String::from_utf8(packed.stdout)
        .expect("pack output is UTF-8")
        .trim()
        .to_string();
    assert!(wire_hex.starts_with("FE"));
    assert!(wire_hex.ends_with("FF"));

    let mut child = Command::new(binary())
        .args(["unpack", "--format", "json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("unpack should spawn");
    child
        .stdin
        .take()
        .expect("unpack stdin")
        .write_all(format!("{wire_hex}\n").as_bytes())
        .expect("write unpack stdin");
    let output = child.wait_with_output().expect("unpack should finish");
    assert!(output.status.success(), "unpack failed: {:?}", output);

    let stdout = String::from_utf8(output.stdout).expect("unpack output is UTF-8");
    let frame = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|value| value["event"] == "frame")
        .expect("unpack should emit a frame event");
    assert_eq!(frame["direction"], "rx");
    assert_eq!(frame["to"], 2);
    assert_eq!(frame["from"], 1);
    assert_eq!(frame["seq"], 42);
    assert_eq!(frame["frame_type"], "data");
    assert_eq!(frame["payload"]["data"], "AA55");
}

#[test]
fn unpack_rejects_an_incomplete_frame_at_eof() {
    let output = Command::new(binary())
        .args(["unpack", "--data", "FE0102"])
        .output()
        .expect("unpack should run");
    assert!(!output.status.success(), "incomplete frame must fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("incomplete IMCP frame at end of input"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn master_stdin_processes_wire_frames_and_urgent_responses() {
    let master_ping = Frame::with_seq(Address::Unicast(0x02), 0x01, 0, FramePayload::Ping);
    let device_ping = Frame::with_seq(Address::Unicast(0x01), 0x02, 5, FramePayload::Ping);
    let device_pong = Frame::with_seq(Address::Unicast(0x01), 0x02, 6, FramePayload::Pong(0));

    let mut input = encode_frame_hex(&device_ping);
    input.push_str(&encode_frame_hex(&device_pong));

    let mut child = Command::new(binary())
        .args([
            "master",
            "--stdin",
            "--format",
            "json",
            "--send",
            &encode_frame_hex(&master_ping),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("master should spawn");
    child
        .stdin
        .take()
        .expect("master stdin")
        .write_all(format!("{input}\n").as_bytes())
        .expect("write master stdin");
    let output = child.wait_with_output().expect("master should finish");
    assert!(output.status.success(), "master failed: {:?}", output);

    let stdout = String::from_utf8(output.stdout).expect("master output is UTF-8");
    let events = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect::<Vec<_>>();

    let rx_frames = events
        .iter()
        .filter(|event| event["event"] == "frame" && event["direction"] == "rx")
        .collect::<Vec<_>>();
    assert_eq!(rx_frames.len(), 2);
    assert_eq!(rx_frames[0]["frame_type"], "ping");
    assert_eq!(rx_frames[0]["seq"], 5);
    assert_eq!(rx_frames[1]["frame_type"], "pong");
    assert_eq!(rx_frames[1]["seq"], 6);

    let tx_frames = events
        .iter()
        .filter(|event| event["event"] == "bytes" && event["direction"] == "tx")
        .filter_map(|event| {
            let hex = event["hex"].as_str()?;
            let bytes = hex::decode(hex).ok()?;
            Some(decode_wire_frame(&bytes))
        })
        .collect::<Vec<_>>();
    assert!(
        tx_frames
            .iter()
            .any(|frame| frame.payload() == &FramePayload::Ping),
        "master --send ping should be transmitted: {tx_frames:?}"
    );
    assert!(
        tx_frames.iter().any(|frame| {
            frame.to_address() == Address::Unicast(0x02)
                && frame.from_address() == 0x01
                && frame.payload() == &FramePayload::Pong(5)
        }),
        "master should answer the device ping with Pong(5): {tx_frames:?}"
    );
}

#[cfg(unix)]
#[test]
fn watch_prints_frames_received_on_a_pty() {
    use std::{
        io::{BufRead, BufReader},
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    let (mut master, slave) = serialport::TTYPort::pair().expect("PTY pair");
    let path = serialport::SerialPort::name(&slave).expect("PTY path");
    serialport::SerialPort::set_timeout(&mut master, Duration::from_millis(100))
        .expect("PTY timeout");
    drop(slave);

    let mut child = Command::new(binary())
        .args([
            "watch", "--port", &path, "--baud", "115200", "--format", "json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("watch should spawn");
    let stdout = child.stdout.take().expect("watch stdout");
    let (sender, receiver) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else {
                break;
            };
            if sender.send(line).is_err() {
                break;
            }
        }
    });

    let ping = Frame::with_seq(Address::Unicast(0x02), 0x01, 17, FramePayload::Ping);
    let wire = encode_frame(&ping);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut found = false;
    while Instant::now() < deadline && !found {
        let _ = master.write_all(&wire);
        let _ = master.flush();
        match receiver.recv_timeout(Duration::from_millis(150)) {
            Ok(line) => {
                if let Ok(value) = serde_json::from_str::<Value>(&line)
                    && value["event"] == "frame"
                    && value["direction"] == "rx"
                    && value["frame_type"] == "ping"
                    && value["seq"] == 17
                {
                    found = true;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    assert!(
        found,
        "watch should print the ping frame received on the PTY"
    );
}
