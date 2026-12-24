use std::{
    cell::RefCell,
    collections::VecDeque,
    convert::Infallible,
    io::{self, BufRead, IsTerminal, Read},
    process,
    rc::Rc,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use futures::executor::block_on;
use imcp::{
    Imcp,
    channel::{Receiver, Sender},
    frame::{Address, Frame, FramePayload, MAX_ENCODED_FRAME_SIZE, MAX_PAYLOAD_SIZE},
    parser::FrameParser,
};
use log::LevelFilter;
use serde_json::json;

#[derive(Parser, Debug)]
#[command(version, about = "imcp-cli", long_about = None)]
struct GlobalOptions {
    #[command(subcommand)]
    command: Commands,

    #[arg(short, long, action = ArgAction::Count)]
    verbose: u8,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// オプションからIMCPフレームを作成します。
    Pack(PackArgs),
    /// 標準入力または--dataオプションの16進数をIMCPフレームとして解析します。
    Unpack(UnpackArgs),
    /// シリアルポートを監視し、受信したIMCPフレームを解析します。
    Watch(WatchArgs),
    /// IMCP masterとしてJOINやPINGなどに応答します。
    Master(MasterArgs),
}

#[derive(Args, Debug)]
struct PackArgs {
    #[arg(short, long, value_parser = clap_num::maybe_hex::<u8>)]
    from: u8,
    #[arg(
        short,
        long,
        value_parser = clap_num::maybe_hex::<u8>,
        conflicts_with = "broadcast",
        required_unless_present = "broadcast"
    )]
    to: Option<u8>,
    #[arg(short, long)]
    broadcast: bool,

    #[arg(short = 'p', long = "packet-type", value_enum)]
    packet_type: PacketType,

    #[arg(long, value_parser = clap_num::maybe_hex::<u32>)]
    id: Option<u32>,
    #[arg(long, value_parser = clap_num::maybe_hex::<u8>)]
    address: Option<u8>,
    /// Header sequence number. Imcp assigns one when a frame is sent through a node.
    #[arg(long, value_parser = clap_num::maybe_hex::<u32>, default_value_t = 0)]
    seq: u32,
    /// Sequence number acknowledged by an ACK frame.
    #[arg(long, value_parser = clap_num::maybe_hex::<u32>)]
    acked_seq: Option<u32>,
    /// Ping sequence number answered by a Pong frame.
    #[arg(long, value_parser = clap_num::maybe_hex::<u32>)]
    ping_seq: Option<u32>,
    #[arg(long)]
    data: Option<String>,
}

#[derive(Args, Debug)]
struct UnpackArgs {
    #[arg(long)]
    data: Option<String>,
    #[arg(long, value_enum, default_value_t = OutputFormat::Debug)]
    format: OutputFormat,
}

#[derive(Args, Debug)]
struct WatchArgs {
    /// 監視するシリアルポート (例: "COM3" or "/dev/ttyUSB0")
    #[arg(short, long, required_unless_present = "list")]
    port: Option<String>,

    /// ボーレート (デフォルト: 9600)
    #[arg(short, long, default_value_t = 9600)]
    baud: u32,

    /// 利用可能なシリアルポートを表示して終了します。
    #[arg(short, long)]
    list: bool,

    #[arg(long, value_enum, default_value_t = OutputFormat::Debug)]
    format: OutputFormat,
}

#[derive(Args, Debug)]
struct MasterArgs {
    /// 接続するシリアルポート。--stdin指定時は不要です。
    #[arg(
        short,
        long,
        conflicts_with = "stdin",
        required_unless_present = "stdin"
    )]
    port: Option<String>,

    /// ボーレート (デフォルト: 9600)
    #[arg(short, long, default_value_t = 9600)]
    baud: u32,

    /// 16進数1行ずつ標準入力から受け取り、masterの応答を標準出力へ出します。
    #[arg(long, conflicts_with = "port")]
    stdin: bool,

    /// 起動時にmasterから送信するエンコード済みフレーム。複数指定できます。
    #[arg(long = "send", value_name = "HEX", action = ArgAction::Append)]
    send: Vec<String>,

    /// シリアル接続中に標準入力から `send HEX` を受け取り送信します。
    #[arg(long, requires = "port", conflicts_with = "stdin")]
    control_stdin: bool,

    #[arg(long, value_enum, default_value_t = OutputFormat::Debug)]
    format: OutputFormat,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[value(rename_all = "lower")]
enum OutputFormat {
    Debug,
    Json,
}

#[derive(ValueEnum, Clone, Debug)]
#[value(rename_all = "lower")]
enum PacketType {
    Ping,
    Pong,
    Ack,
    Join,
    #[value(name = "set-address", alias = "setaddress")]
    SetAddress,
    Data,
    Set,
    #[value(name = "release-address", alias = "releaseaddress")]
    ReleaseAddress,
}

type FrameQueue = Rc<RefCell<VecDeque<Frame>>>;

const MASTER_RETRY_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone)]
struct FrameQueueSender(FrameQueue);

struct FrameQueueReceiver(FrameQueue);

#[derive(Debug)]
struct FrameQueueEmpty;

enum StdinEvent {
    Line(String),
    Eof,
    Error(String),
}

#[derive(Debug, Default)]
struct MasterRetryState {
    next_retry_at: Option<Instant>,
}

impl MasterRetryState {
    fn is_due(&self, now: Instant) -> bool {
        self.next_retry_at.is_some_and(|deadline| now >= deadline)
    }

    fn schedule_if_idle(&mut self, now: Instant, pending_count: usize) {
        if pending_count == 0 {
            self.next_retry_at = None;
        } else if self.next_retry_at.is_none() {
            self.next_retry_at = Some(now + MASTER_RETRY_INTERVAL);
        }
    }

    fn schedule_after_retry(&mut self, now: Instant, pending_count: usize) {
        self.next_retry_at = (pending_count != 0).then_some(now + MASTER_RETRY_INTERVAL);
    }
}

impl Sender for FrameQueueSender {
    type Error = Infallible;

    async fn send(&mut self, frame: Frame) -> Result<(), Self::Error> {
        self.0.borrow_mut().push_back(frame);
        Ok(())
    }
}

impl Receiver for FrameQueueReceiver {
    type Error = FrameQueueEmpty;

    async fn receive(&mut self) -> Result<Frame, Self::Error> {
        self.0.borrow_mut().pop_front().ok_or(FrameQueueEmpty)
    }

    fn try_receive_urgent(&mut self) -> Result<Option<Frame>, Self::Error> {
        let mut frames = self.0.borrow_mut();
        let Some(index) = frames.iter().position(|frame| {
            matches!(
                frame.payload(),
                FramePayload::Ack(_) | FramePayload::Pong(_)
            )
        }) else {
            return Ok(None);
        };
        Ok(frames.remove(index))
    }
}

fn main() {
    let cli = GlobalOptions::parse();

    let log_level = match cli.verbose {
        0 => LevelFilter::Warn,
        1 => LevelFilter::Info,
        2 => LevelFilter::Debug,
        _ => LevelFilter::Trace,
    };

    env_logger::Builder::new().filter_level(log_level).init();

    let result = match cli.command {
        Commands::Pack(pack_args) => pack(pack_args),
        Commands::Unpack(unpack_args) => unpack(unpack_args),
        Commands::Watch(watch_args) => watch(watch_args),
        Commands::Master(master_args) => master(master_args),
    };

    if let Err(error) = result {
        eprintln!("error: {error}");
        process::exit(1);
    }
}

fn print_frame(format: OutputFormat, direction: &str, frame: &Frame) {
    match format {
        OutputFormat::Debug => println!("{} {:?}", direction.to_uppercase(), frame),
        OutputFormat::Json => println!(
            "{}",
            json!({
                "event": "frame",
                "direction": direction,
                "to": frame.to_address().as_byte(),
                "to_kind": address_kind(frame.to_address()),
                "from": frame.from_address(),
                "seq": frame.sequence(),
                "frame_type": frame_type_name(frame.payload()),
                "payload": payload_json(frame.payload()),
            })
        ),
    }
}

fn print_bytes(format: OutputFormat, direction: &str, bytes: &[u8]) {
    let encoded = hex::encode_upper(bytes);
    match format {
        OutputFormat::Debug => println!("{} {}", direction.to_uppercase(), encoded),
        OutputFormat::Json => println!(
            "{}",
            json!({
                "event": "bytes",
                "direction": direction,
                "hex": encoded,
            })
        ),
    }
}

fn print_error(format: OutputFormat, direction: &str, error: &impl std::fmt::Debug) {
    match format {
        OutputFormat::Debug => eprintln!("{} error: {:?}", direction.to_uppercase(), error),
        OutputFormat::Json => println!(
            "{}",
            json!({
                "event": "error",
                "direction": direction,
                "error": format!("{:?}", error),
            })
        ),
    }
}

fn address_kind(address: Address) -> &'static str {
    match address {
        Address::Unicast(_) => "unicast",
        Address::Broadcast => "broadcast",
    }
}

fn frame_type_name(payload: &FramePayload) -> &'static str {
    match payload {
        FramePayload::Ping => "ping",
        FramePayload::Pong(_) => "pong",
        FramePayload::Ack(_) => "ack",
        FramePayload::Join(_) => "join",
        FramePayload::SetAddress { .. } => "set_address",
        FramePayload::Data(_) => "data",
        FramePayload::Set(_) => "set",
        FramePayload::ReleaseAddress(_) => "release_address",
    }
}

fn payload_json(payload: &FramePayload) -> serde_json::Value {
    match payload {
        FramePayload::Ping => json!({}),
        FramePayload::Pong(ping_seq) => json!({ "pingSeq": ping_seq }),
        FramePayload::Ack(acked_seq) => json!({ "ackedSeq": acked_seq }),
        FramePayload::Join(id) => json!({ "id": id }),
        FramePayload::SetAddress { address, id } => json!({
            "address": address,
            "id": id,
        }),
        FramePayload::ReleaseAddress(address) => json!({ "address": address }),
        FramePayload::Data(data) | FramePayload::Set(data) => {
            json!({ "data": hex::encode_upper(data.as_slice()) })
        }
    }
}

fn handle_line(
    bytes: &[u8],
    frame_parser: &mut FrameParser<'_, '_>,
    format: OutputFormat,
    direction: &str,
) {
    if bytes.is_empty() {
        return;
    }

    if let Err(error) = frame_parser.write_data(bytes) {
        print_error(format, direction, &error);
        return;
    }

    while let Some(frame) = frame_parser.next_frame() {
        match frame {
            Ok(frame) => print_frame(format, direction, &frame),
            Err(error) => print_error(format, direction, &error),
        }
    }
}

fn serial_open_baud_rate(
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] port_name: &str,
    baud: u32,
) -> u32 {
    #[cfg(target_os = "macos")]
    if is_macos_pty_path(port_name) {
        // serialport uses IOSSIOSPEED for non-zero baud rates on macOS, which
        // PTYs reject with ENOTTY. Zero leaves the PTY speed unchanged.
        return 0;
    }
    baud
}

#[cfg(target_os = "macos")]
fn is_macos_pty_path(path: &str) -> bool {
    path.strip_prefix("/dev/ttys").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn watch(watch_args: WatchArgs) -> Result<(), String> {
    if watch_args.list {
        let ports = serialport::available_ports()
            .map_err(|error| format!("failed to list serial ports: {error}"))?;
        for port in ports {
            match watch_args.format {
                OutputFormat::Debug => println!("{} {:?}", port.port_name, port.port_type),
                OutputFormat::Json => println!(
                    "{}",
                    json!({
                        "event": "port",
                        "port": port.port_name,
                        "port_type": format!("{:?}", port.port_type),
                    })
                ),
            }
        }
        return Ok(());
    }

    let port_name = watch_args
        .port
        .ok_or_else(|| "--port is required unless --list is used".to_string())?;
    let mut port = serialport::new(
        &port_name,
        serial_open_baud_rate(&port_name, watch_args.baud),
    )
    .timeout(Duration::from_secs(1))
    .dtr_on_open(true)
    .open()
    .map_err(|error| format!("failed to open port {port_name}: {error}"))?;

    let mut rx_buffer = vec![0; 1024];
    let mut frame_buffer = vec![0; 1024];
    let mut frame_parser = FrameParser::new(&mut rx_buffer, &mut frame_buffer);
    let mut serial_buf = vec![0; 1024];

    log::info!("Watching port {} at {} baud...", port_name, watch_args.baud);
    loop {
        match port.read(serial_buf.as_mut_slice()) {
            Ok(bytes_read) if bytes_read > 0 => {
                log::debug!("read uart: {} {:?}", bytes_read, &serial_buf[..bytes_read]);
                handle_line(
                    &serial_buf[..bytes_read],
                    &mut frame_parser,
                    watch_args.format,
                    "rx",
                );
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
            Err(error) => return Err(format!("port read error: {error}")),
        }
    }
}

fn unpack(unpack_args: UnpackArgs) -> Result<(), String> {
    let reader: Box<dyn Iterator<Item = Result<String, io::Error>>> =
        if let Some(data_str) = unpack_args.data {
            Box::new(std::iter::once(Ok(data_str)))
        } else {
            if io::stdin().is_terminal() {
                return Err("--data or a non-interactive stdin pipeline is required".to_string());
            }
            Box::new(io::stdin().lock().lines())
        };

    let mut rx_buffer = vec![0; 1024];
    let mut frame_buffer = vec![0; 1024];
    let mut frame_parser = FrameParser::new(&mut rx_buffer, &mut frame_buffer);
    let mut tracker = FrameBoundaryTracker::default();

    for line in reader {
        let line = line.map_err(|error| format!("stdin read error: {error}"))?;
        let trimmed_line = line.trim();
        if trimmed_line.is_empty() {
            continue;
        }

        match hex::decode(trimmed_line) {
            Ok(bytes) => {
                tracker.feed(&bytes);
                handle_line(&bytes, &mut frame_parser, unpack_args.format, "rx");
            }
            Err(error) => print_error(unpack_args.format, "input", &error),
        }
    }

    if tracker.has_incomplete_frame() {
        return Err("incomplete IMCP frame at end of input".to_string());
    }
    Ok(())
}

fn parse_address(value: &str) -> Result<u8, String> {
    if let Some(hex) = value.strip_prefix("0x") {
        u8::from_str_radix(hex, 16).map_err(|_| format!("invalid address: {value}"))
    } else if let Some(hex) = value.strip_prefix("0X") {
        u8::from_str_radix(hex, 16).map_err(|_| format!("invalid address: {value}"))
    } else {
        value
            .parse::<u8>()
            .map_err(|_| format!("invalid address: {value}"))
    }
}

fn pack(pack_args: PackArgs) -> Result<(), String> {
    let to_address = if pack_args.broadcast {
        Address::Broadcast
    } else {
        Address::Unicast(
            pack_args
                .to
                .ok_or_else(|| "--to or --broadcast is required".to_string())?,
        )
    };

    let frame_payload = match pack_args.packet_type {
        PacketType::Ping => FramePayload::Ping,
        PacketType::Pong => FramePayload::Pong(
            pack_args
                .ping_seq
                .ok_or_else(|| "--ping-seq is required for pong".to_string())?,
        ),
        PacketType::Ack => FramePayload::Ack(
            pack_args
                .acked_seq
                .ok_or_else(|| "--acked-seq is required for ack".to_string())?,
        ),
        PacketType::Join => FramePayload::Join(
            pack_args
                .id
                .ok_or_else(|| "--id is required for join".to_string())?,
        ),
        PacketType::SetAddress => FramePayload::SetAddress {
            address: pack_args
                .address
                .ok_or_else(|| "--address is required for set-address".to_string())?,
            id: pack_args
                .id
                .ok_or_else(|| "--id is required for set-address".to_string())?,
        },
        PacketType::Data => FramePayload::Data(parse_payload(pack_args.data, "data")?),
        PacketType::Set => FramePayload::Set(parse_payload(pack_args.data, "set")?),
        PacketType::ReleaseAddress => FramePayload::ReleaseAddress(
            pack_args
                .address
                .ok_or_else(|| "--address is required for release-address".to_string())?,
        ),
    };

    let frame = Frame::with_seq(to_address, pack_args.from, pack_args.seq, frame_payload);
    let mut buffer = [0u8; MAX_ENCODED_FRAME_SIZE];
    let size = frame
        .encode(&mut buffer)
        .map_err(|error| format!("failed to encode frame: {error:?}"))?;
    println!("{}", hex::encode_upper(&buffer[..size]));
    Ok(())
}

fn parse_payload(
    data: Option<String>,
    name: &str,
) -> Result<heapless::Vec<u8, MAX_PAYLOAD_SIZE>, String> {
    let data = data.ok_or_else(|| format!("--data is required for {name}"))?;
    let bytes = hex::decode(&data).map_err(|error| format!("invalid --data hex: {error}"))?;
    heapless::Vec::from_slice(&bytes)
        .map_err(|_| format!("--data is too large; maximum payload is {MAX_PAYLOAD_SIZE} bytes"))
}

fn decode_single_wire_bytes(bytes: &[u8]) -> Result<Frame, String> {
    if bytes.first() != Some(&imcp::SOF) {
        return Err(format!(
            "single IMCP frame must start with SOF 0x{:02X}",
            imcp::SOF
        ));
    }

    let mut rx_buffer = vec![0; MAX_ENCODED_FRAME_SIZE * 2];
    let mut frame_buffer = vec![0; MAX_ENCODED_FRAME_SIZE * 2];
    let mut parser = FrameParser::new(&mut rx_buffer, &mut frame_buffer);
    parser
        .write_data(bytes)
        .map_err(|error| format!("invalid single IMCP frame: {error:?}"))?;
    let frame = match parser.next_frame() {
        Some(Ok(frame)) => frame,
        Some(Err(error)) => return Err(format!("invalid single IMCP frame: {error:?}")),
        None => return Err("single IMCP frame is incomplete".to_string()),
    };
    if parser.next_frame().is_some() {
        return Err("input must contain exactly one IMCP frame".to_string());
    }

    let mut encoded = [0u8; MAX_ENCODED_FRAME_SIZE];
    let encoded_len = frame
        .encode(&mut encoded)
        .map_err(|error| format!("failed to re-encode frame: {error:?}"))?;
    if encoded[..encoded_len] != *bytes {
        return Err("input must consume exactly one complete IMCP frame".to_string());
    }
    Ok(frame)
}

#[derive(Default)]
struct FrameBoundaryTracker {
    receiving: bool,
    is_escaping: bool,
}

impl FrameBoundaryTracker {
    fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if !self.receiving {
                if byte == imcp::SOF {
                    self.receiving = true;
                    self.is_escaping = false;
                }
                continue;
            }

            if self.is_escaping {
                self.is_escaping = false;
                let valid_escape = byte == (imcp::SOF ^ imcp::ESC_XOR)
                    || byte == (imcp::EOF ^ imcp::ESC_XOR)
                    || byte == (imcp::ESC ^ imcp::ESC_XOR);
                if !valid_escape {
                    self.receiving = byte == imcp::SOF;
                }
                continue;
            }

            match byte {
                imcp::SOF => {}
                imcp::EOF => self.receiving = false,
                imcp::ESC => self.is_escaping = true,
                _ => {}
            }
        }
    }

    fn has_incomplete_frame(&self) -> bool {
        self.receiving
    }
}

fn decode_single_wire_frame(hex_data: &str) -> Result<Frame, String> {
    let bytes = hex::decode(hex_data.trim())
        .map_err(|error| format!("invalid frame hex for --send: {error}"))?;
    decode_single_wire_bytes(&bytes)
}

fn master(master_args: MasterArgs) -> Result<(), String> {
    let queue = Rc::new(RefCell::new(VecDeque::new()));
    let sender = FrameQueueSender(Rc::clone(&queue));
    let receiver = FrameQueueReceiver(Rc::clone(&queue));

    let mut imcp_rx_buffer = vec![0; 1024];
    let mut imcp_frame_buffer = vec![0; 1024];
    let mut imcp = Imcp::new_master(
        receiver,
        sender,
        &mut imcp_rx_buffer,
        &mut imcp_frame_buffer,
    );

    let format = master_args.format;
    let mut retry_state = MasterRetryState::default();
    let send_frames = master_args
        .send
        .iter()
        .map(|frame| decode_single_wire_frame(frame))
        .collect::<Result<Vec<_>, _>>()?;

    if master_args.stdin {
        run_master_stdin(&mut imcp, &queue, format, &send_frames, &mut retry_state)
    } else {
        let port_name = master_args
            .port
            .ok_or_else(|| "--port is required unless --stdin is used".to_string())?;
        let mut port = serialport::new(
            &port_name,
            serial_open_baud_rate(&port_name, master_args.baud),
        )
        .timeout(Duration::from_millis(100))
        .dtr_on_open(true)
        .open()
        .map_err(|error| format!("failed to open port {port_name}: {error}"))?;

        log::info!(
            "Running as IMCP master on {} at {} baud...",
            port_name,
            master_args.baud
        );

        enqueue_frames(&queue, &send_frames);
        {
            let mut transmit = |bytes: &[u8]| transmit_serial(&mut *port, format, bytes);
            flush_master_tx(
                &mut imcp,
                &queue,
                &mut retry_state,
                Instant::now(),
                &mut transmit,
            )?;
        }

        let control_receiver = if master_args.control_stdin {
            Some(spawn_control_reader())
        } else {
            None
        };
        let mut serial_buf = vec![0; 1024];
        loop {
            if let Some(receiver) = control_receiver.as_ref() {
                for event in receiver.try_iter() {
                    match event {
                        StdinEvent::Line(line) => {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            if let Some(address) = trimmed.strip_prefix("release ") {
                                match parse_address(address.trim()) {
                                    Ok(address) => {
                                        if let Err(error) = block_on(imcp.release_address(address))
                                        {
                                            print_error(format, "control", &error);
                                        }
                                    }
                                    Err(error) => print_error(format, "control", &error),
                                }
                                continue;
                            }
                            let frame_hex = trimmed.strip_prefix("send ").unwrap_or(trimmed);
                            match decode_single_wire_frame(frame_hex) {
                                Ok(frame) => enqueue_frames(&queue, &[frame]),
                                Err(error) => print_error(format, "control", &error),
                            }
                        }
                        StdinEvent::Error(error) => print_error(format, "control", &error),
                        StdinEvent::Eof => {}
                    }
                }
                let mut transmit = |bytes: &[u8]| transmit_serial(&mut *port, format, bytes);
                flush_master_tx(
                    &mut imcp,
                    &queue,
                    &mut retry_state,
                    Instant::now(),
                    &mut transmit,
                )?;
            }

            match port.read(serial_buf.as_mut_slice()) {
                Ok(bytes_read) if bytes_read > 0 => {
                    log::debug!("read uart: {} {:?}", bytes_read, &serial_buf[..bytes_read]);
                    let mut transmit = |bytes: &[u8]| transmit_serial(&mut *port, format, bytes);
                    process_master_bytes(
                        &mut imcp,
                        &queue,
                        &serial_buf[..bytes_read],
                        format,
                        &mut retry_state,
                        &mut transmit,
                    )?;
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
                Err(error) => return Err(format!("port read error: {error}")),
            }

            if retry_state.is_due(Instant::now()) {
                let mut transmit = |bytes: &[u8]| transmit_serial(&mut *port, format, bytes);
                retry_master_frame(&mut imcp, &mut retry_state, Instant::now(), &mut transmit)?;
                flush_master_tx(
                    &mut imcp,
                    &queue,
                    &mut retry_state,
                    Instant::now(),
                    &mut transmit,
                )?;
            }
        }
    }
}

fn run_master_stdin(
    imcp: &mut Imcp<'_, '_, FrameQueueReceiver, FrameQueueSender>,
    queue: &FrameQueue,
    format: OutputFormat,
    send_frames: &[Frame],
    retry_state: &mut MasterRetryState,
) -> Result<(), String> {
    if io::stdin().is_terminal() {
        return Err("--stdin requires a non-interactive stdin pipeline".to_string());
    }

    let mut transmit = |bytes: &[u8]| {
        print_bytes(format, "tx", bytes);
        Ok(())
    };
    enqueue_frames(queue, send_frames);
    flush_master_tx(imcp, queue, retry_state, Instant::now(), &mut transmit)?;

    let receiver = spawn_control_reader();
    let mut input_closed = false;
    let mut pending_event = None;
    loop {
        if let Some(event) = pending_event.take() {
            input_closed |=
                process_master_stdin_event(event, imcp, queue, format, retry_state, &mut transmit)?;
        }
        for event in receiver.try_iter() {
            input_closed |=
                process_master_stdin_event(event, imcp, queue, format, retry_state, &mut transmit)?;
        }

        if retry_state.is_due(Instant::now()) {
            retry_master_frame(imcp, retry_state, Instant::now(), &mut transmit)?;
            flush_master_tx(imcp, queue, retry_state, Instant::now(), &mut transmit)?;
        }

        if input_closed && retry_state.next_retry_at.is_none() {
            break;
        }
        if input_closed {
            if let Some(deadline) = retry_state.next_retry_at {
                let wait = deadline.saturating_duration_since(Instant::now());
                if !wait.is_zero() {
                    thread::sleep(wait);
                }
            }
            continue;
        }

        match retry_state
            .next_retry_at
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
        {
            Some(wait) => match receiver.recv_timeout(wait) {
                Ok(event) => pending_event = Some(event),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => input_closed = true,
            },
            None => match receiver.recv() {
                Ok(event) => pending_event = Some(event),
                Err(mpsc::RecvError) => input_closed = true,
            },
        }
    }

    Ok(())
}

fn process_master_stdin_event(
    event: StdinEvent,
    imcp: &mut Imcp<'_, '_, FrameQueueReceiver, FrameQueueSender>,
    queue: &FrameQueue,
    format: OutputFormat,
    retry_state: &mut MasterRetryState,
    transmit: &mut impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<bool, String> {
    match event {
        StdinEvent::Line(line) => {
            let trimmed_line = line.trim();
            if trimmed_line.is_empty() {
                return Ok(false);
            }

            let bytes = match hex::decode(trimmed_line) {
                Ok(bytes) => bytes,
                Err(error) => {
                    print_error(format, "input", &error);
                    return Ok(false);
                }
            };
            process_master_bytes(imcp, queue, &bytes, format, retry_state, transmit)?;
            Ok(false)
        }
        StdinEvent::Eof => Ok(true),
        StdinEvent::Error(error) => {
            print_error(format, "input", &error);
            Ok(true)
        }
    }
}

fn process_master_bytes(
    imcp: &mut Imcp<'_, '_, FrameQueueReceiver, FrameQueueSender>,
    queue: &FrameQueue,
    bytes: &[u8],
    format: OutputFormat,
    retry_state: &mut MasterRetryState,
    transmit: &mut impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut new_data = bytes;
    loop {
        let result = block_on(imcp.read_tick(new_data));
        new_data = &[];
        match result {
            Ok(Some(frame)) => print_frame(format, "rx", &frame),
            Ok(None) => {}
            Err(error) => print_error(format, "protocol", &error),
        }

        flush_master_tx(imcp, queue, retry_state, Instant::now(), transmit)?;
        if !imcp.has_complete_frame() {
            break;
        }
    }
    Ok(())
}

fn enqueue_frames(queue: &FrameQueue, frames: &[Frame]) {
    queue.borrow_mut().extend(frames.iter().cloned());
}

fn spawn_control_reader() -> mpsc::Receiver<StdinEvent> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            match line {
                Ok(line) => {
                    if sender.send(StdinEvent::Line(line)).is_err() {
                        return;
                    }
                }
                Err(error) => {
                    let _ = sender.send(StdinEvent::Error(error.to_string()));
                    return;
                }
            }
        }
        let _ = sender.send(StdinEvent::Eof);
    });
    receiver
}

fn transmit_serial(
    port: &mut dyn serialport::SerialPort,
    format: OutputFormat,
    bytes: &[u8],
) -> Result<(), String> {
    port.write_all(bytes)
        .map_err(|error| format!("port write error: {error}"))?;
    port.flush()
        .map_err(|error| format!("port flush error: {error}"))?;
    print_bytes(format, "tx", bytes);
    Ok(())
}

fn flush_master_tx(
    imcp: &mut Imcp<'_, '_, FrameQueueReceiver, FrameQueueSender>,
    queue: &FrameQueue,
    retry_state: &mut MasterRetryState,
    now: Instant,
    transmit: &mut impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    // Protocol responses (ACK/Pong) live in the same queue as application
    // frames but are selected first through the core's try_receive_urgent.
    // The core also assigns every header sequence, including responses.
    while queue_has_frames(queue) {
        let encoded = block_on(imcp.write_tick())
            .map_err(|error| format!("failed to encode master response: {error:?}"))?;
        transmit(encoded.as_slice())?;
    }
    retry_state.schedule_if_idle(now, imcp.pending_response_count());
    Ok(())
}

fn retry_master_frame(
    imcp: &mut Imcp<'_, '_, FrameQueueReceiver, FrameQueueSender>,
    retry_state: &mut MasterRetryState,
    now: Instant,
    transmit: &mut impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    if let Some(encoded) = imcp
        .retry_tick()
        .map_err(|error| format!("failed to encode master retry: {error:?}"))?
    {
        transmit(encoded.as_slice())?;
    }
    retry_state.schedule_after_retry(now, imcp.pending_response_count());
    Ok(())
}

fn queue_has_frames(queue: &FrameQueue) -> bool {
    !queue.borrow().is_empty()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::{
        Commands, FrameBoundaryTracker, GlobalOptions, MasterArgs, MasterRetryState, OutputFormat,
        PackArgs, PacketType, decode_single_wire_bytes, flush_master_tx, process_master_bytes,
        retry_master_frame,
    };
    use clap::Parser;
    use imcp::{
        Imcp,
        frame::{Address, Frame, FramePayload, MAX_FRAME_SIZE},
        parser::FrameParser,
    };
    use std::{cell::RefCell, collections::VecDeque, rc::Rc, time::Instant};

    fn encode(frame: &Frame) -> Vec<u8> {
        let mut bytes = [0u8; imcp::frame::MAX_ENCODED_FRAME_SIZE];
        let len = frame.encode(&mut bytes).expect("frame fits");
        bytes[..len].to_vec()
    }

    fn decode(bytes: &[u8]) -> Frame {
        let mut rx = [0u8; imcp::frame::MAX_ENCODED_FRAME_SIZE * 2];
        let mut frame = [0u8; MAX_FRAME_SIZE];
        let mut parser = FrameParser::new(&mut rx, &mut frame);
        parser.write_data(bytes).expect("wire frame fits");
        parser.next_frame().unwrap().unwrap()
    }

    struct MasterFixture {
        imcp: Imcp<'static, 'static, super::FrameQueueReceiver, super::FrameQueueSender>,
        queue: Rc<RefCell<VecDeque<Frame>>>,
        retry_state: MasterRetryState,
        transmitted: RefCell<Vec<Vec<u8>>>,
    }

    impl MasterFixture {
        fn new(frames: impl IntoIterator<Item = Frame>) -> Self {
            let queue = Rc::new(RefCell::new(frames.into_iter().collect::<VecDeque<_>>()));
            let sender = super::FrameQueueSender(Rc::clone(&queue));
            let receiver = super::FrameQueueReceiver(Rc::clone(&queue));
            Self {
                imcp: Imcp::new_master(
                    receiver,
                    sender,
                    Box::leak(Box::new([0u8; 256])),
                    Box::leak(Box::new([0u8; 256])),
                ),
                queue,
                retry_state: MasterRetryState::default(),
                transmitted: RefCell::new(Vec::new()),
            }
        }

        fn flush(&mut self, now: Instant) -> Result<(), String> {
            let mut transmit = |bytes: &[u8]| {
                self.transmitted.borrow_mut().push(bytes.to_vec());
                Ok(())
            };
            flush_master_tx(
                &mut self.imcp,
                &self.queue,
                &mut self.retry_state,
                now,
                &mut transmit,
            )
        }

        fn process(&mut self, wire: &[u8]) -> Result<(), String> {
            let mut transmit = |bytes: &[u8]| {
                self.transmitted.borrow_mut().push(bytes.to_vec());
                Ok(())
            };
            process_master_bytes(
                &mut self.imcp,
                &self.queue,
                wire,
                OutputFormat::Debug,
                &mut self.retry_state,
                &mut transmit,
            )
        }

        fn retry(&mut self, now: Instant) -> Result<(), String> {
            let mut transmit = |bytes: &[u8]| {
                self.transmitted.borrow_mut().push(bytes.to_vec());
                Ok(())
            };
            retry_master_frame(&mut self.imcp, &mut self.retry_state, now, &mut transmit)
        }
    }

    #[test]
    fn parses_pack_arguments_for_release_and_sequence() {
        let parsed = GlobalOptions::try_parse_from([
            "imcp-cli",
            "pack",
            "--from",
            "0x01",
            "--to",
            "0x02",
            "--packet-type",
            "release-address",
            "--address",
            "0x02",
            "--seq",
            "0x10",
        ])
        .expect("pack args should parse");

        assert!(matches!(
            parsed,
            GlobalOptions {
                command: Commands::Pack(PackArgs {
                    from: 0x01,
                    to: Some(0x02),
                    address: Some(0x02),
                    seq: 0x10,
                    packet_type: PacketType::ReleaseAddress,
                    ..
                }),
                ..
            }
        ));
    }

    #[test]
    fn parses_master_stdin_json_arguments() {
        let parsed = GlobalOptions::try_parse_from([
            "imcp-cli",
            "master",
            "--stdin",
            "--format",
            "json",
            "--send",
            "FE02010000000000000003FF",
        ])
        .expect("master args should parse");

        assert!(matches!(
            parsed.command,
            Commands::Master(MasterArgs {
                stdin: true,
                format: OutputFormat::Json,
                send,
                ..
            }) if send == vec!["FE02010000000000000003FF".to_string()]
        ));
    }

    #[test]
    fn master_emits_set_address_for_join() {
        let mut fixture = MasterFixture::new([]);
        let join = encode(&Frame::with_seq(
            Address::Unicast(0x01),
            0x00,
            10,
            FramePayload::Join(0xCAFE_BABE),
        ));

        fixture.process(&join).expect("master should process join");

        assert_eq!(fixture.transmitted.borrow().len(), 1);
        let transmitted = fixture.transmitted.borrow();
        assert_eq!(
            decode(&transmitted[0]).payload(),
            &FramePayload::SetAddress {
                address: 0x02,
                id: 0xCAFE_BABE,
            }
        );
        assert_eq!(fixture.imcp.pending_response_count(), 1);
    }

    #[test]
    fn master_emits_pong_for_ping_with_the_ping_sequence() {
        let mut fixture = MasterFixture::new([]);
        let ping = encode(&Frame::with_seq(
            Address::Unicast(0x01),
            0x02,
            11,
            FramePayload::Ping,
        ));

        fixture.process(&ping).expect("master should process ping");

        assert_eq!(fixture.transmitted.borrow().len(), 1);
        let pong = decode(&fixture.transmitted.borrow()[0]);
        assert_eq!(pong.to_address(), Address::Unicast(0x02));
        assert_eq!(pong.from_address(), 0x01);
        assert_eq!(pong.payload(), &FramePayload::Pong(11));
    }

    #[test]
    fn master_flushes_all_queued_frames_into_the_lru() {
        let mut fixture = MasterFixture::new([
            Frame::new(
                Address::Unicast(0x02),
                0x01,
                FramePayload::Set([0x01].into()),
            ),
            Frame::new(Address::Unicast(0x03), 0x01, FramePayload::Ping),
        ]);
        let now = Instant::now();

        fixture
            .flush(now)
            .expect("master should send queued frames");

        assert_eq!(fixture.transmitted.borrow().len(), 2);
        assert_eq!(fixture.imcp.pending_response_count(), 2);
        assert!(fixture.retry_state.next_retry_at.is_some());
    }

    #[test]
    fn master_retries_lru_and_expires_after_three_transmissions() {
        let mut fixture = MasterFixture::new([Frame::new(
            Address::Unicast(0x02),
            0x01,
            FramePayload::Set([0x01].into()),
        )]);
        let now = Instant::now();
        fixture.flush(now).expect("outgoing Set should be sent");
        assert_eq!(fixture.transmitted.borrow().len(), 1);

        fixture.retry(now).expect("first retry");
        fixture.retry(now).expect("second retry");
        assert_eq!(fixture.transmitted.borrow().len(), 3);
        assert_eq!(fixture.imcp.pending_response_count(), 1);

        fixture.retry(now).expect("retry limit should expire");
        assert_eq!(fixture.transmitted.borrow().len(), 3);
        assert_eq!(fixture.imcp.pending_response_count(), 0);
        assert!(fixture.retry_state.next_retry_at.is_none());
    }

    #[test]
    fn master_acks_incoming_set_without_disturbing_its_outgoing_lru() {
        let mut fixture = MasterFixture::new([Frame::new(
            Address::Unicast(0x02),
            0x01,
            FramePayload::Set([0x01].into()),
        )]);
        let now = Instant::now();
        fixture.flush(now).expect("outgoing Set should be sent");
        let outgoing = decode(&fixture.transmitted.borrow()[0]);
        assert_eq!(fixture.imcp.pending_response_count(), 1);

        let incoming = encode(&Frame::with_seq(
            Address::Unicast(0x01),
            0x02,
            12,
            FramePayload::Set([0x02].into()),
        ));
        fixture
            .process(&incoming)
            .expect("incoming Set should be ACKed");

        let sent = fixture.transmitted.borrow();
        assert_eq!(sent.len(), 2);
        assert_eq!(decode(&sent[1]).payload(), &FramePayload::Ack(12));
        drop(sent);
        assert_eq!(fixture.imcp.pending_response_count(), 1);

        let reply_ack = encode(&Frame::with_seq(
            Address::Unicast(0x01),
            0x02,
            13,
            FramePayload::Ack(outgoing.sequence()),
        ));
        fixture.process(&reply_ack).expect("matching ACK");
        assert_eq!(fixture.imcp.pending_response_count(), 0);
    }

    #[test]
    fn master_prioritizes_protocol_responses_over_queued_application_frames() {
        let mut fixture = MasterFixture::new([
            Frame::with_seq(
                Address::Unicast(0x02),
                0x01,
                5,
                FramePayload::Data([0x01].into()),
            ),
            Frame::with_seq(Address::Unicast(0x02), 0x01, 6, FramePayload::Ack(42)),
        ]);
        fixture.flush(Instant::now()).expect("frames should flush");

        let sent = fixture.transmitted.borrow();
        assert_eq!(sent.len(), 2);
        assert_eq!(decode(&sent[0]).payload(), &FramePayload::Ack(42));
        assert_eq!(
            decode(&sent[1]).payload(),
            &FramePayload::Data([0x01].into())
        );
        // The core assigns header sequences to urgent responses too.
        assert_eq!(decode(&sent[0]).sequence(), 0);
        assert_eq!(decode(&sent[1]).sequence(), 1);
    }

    #[test]
    fn single_wire_decoder_requires_sof_and_consumes_every_byte() {
        let ping = Frame::with_seq(Address::Unicast(0x02), 0x01, 7, FramePayload::Ping);
        let wire = encode(&ping);
        assert_eq!(decode_single_wire_bytes(&wire).unwrap(), ping);

        let mut leading_garbage = vec![0x00];
        leading_garbage.extend_from_slice(&wire);
        assert!(decode_single_wire_bytes(&leading_garbage).is_err());

        let mut trailing_byte = wire.clone();
        trailing_byte.push(0x00);
        assert!(decode_single_wire_bytes(&trailing_byte).is_err());

        assert!(decode_single_wire_bytes(&wire[..wire.len() - 1]).is_err());
        assert!(decode_single_wire_bytes(&[]).is_err());

        let other = Frame::with_seq(Address::Unicast(0x02), 0x01, 8, FramePayload::Ping);
        let mut two_frames = wire.clone();
        two_frames.extend_from_slice(&encode(&other));
        assert!(decode_single_wire_bytes(&two_frames).is_err());
    }

    #[test]
    fn frame_boundary_tracker_detects_incomplete_frames_across_chunks() {
        let ping = Frame::with_seq(Address::Unicast(0x02), 0x01, 9, FramePayload::Ping);
        let wire = encode(&ping);
        let mut tracker = FrameBoundaryTracker::default();
        tracker.feed(&wire);
        assert!(!tracker.has_incomplete_frame());

        tracker.feed(&wire[..wire.len() / 2]);
        assert!(tracker.has_incomplete_frame());
        tracker.feed(&wire[wire.len() / 2..]);
        assert!(!tracker.has_incomplete_frame());

        tracker.feed(&[imcp::SOF, 0x01, 0x02]);
        assert!(tracker.has_incomplete_frame());
        tracker.feed(&[imcp::EOF]);
        assert!(!tracker.has_incomplete_frame());
    }
}
