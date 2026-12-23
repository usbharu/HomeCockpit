#![cfg(unix)]

use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Read, Write},
    os::fd::{AsRawFd, FromRawFd, RawFd},
    ptr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures::executor::block_on;
use imcp::{
    EOF, ESC, Imcp, SOF,
    channel::{Receiver, Sender},
    error::{DecodeError, ImcpError},
    frame::{Address, Frame, FramePayload},
    frame::{MAX_ENCODED_FRAME_SIZE, MAX_PAYLOAD_SIZE},
};

const READ_TIMEOUT: Duration = Duration::from_secs(2);
const TEST_BUFFER_SIZE: usize = 256;

type TestImcp = Imcp<'static, 'static, QueueReceiver, QueueSender>;
type TestImcpError = ImcpError<QueueError, QueueError>;

#[derive(Clone)]
struct QueueSender {
    frames: Arc<Mutex<VecDeque<Frame>>>,
}

struct QueueReceiver {
    frames: Arc<Mutex<VecDeque<Frame>>>,
}

#[derive(Debug)]
enum QueueError {
    Empty,
    Poisoned,
}

fn frame_channel() -> (QueueSender, QueueReceiver) {
    let frames = Arc::new(Mutex::new(VecDeque::new()));
    (
        QueueSender {
            frames: Arc::clone(&frames),
        },
        QueueReceiver { frames },
    )
}

impl Sender for QueueSender {
    type Error = QueueError;

    async fn send(&mut self, frame: Frame) -> Result<(), Self::Error> {
        self.frames
            .lock()
            .map_err(|_| QueueError::Poisoned)?
            .push_back(frame);
        Ok(())
    }
}

impl Receiver for QueueReceiver {
    type Error = QueueError;

    async fn receive(&mut self) -> Result<Frame, Self::Error> {
        self.frames
            .lock()
            .map_err(|_| QueueError::Poisoned)?
            .pop_front()
            .ok_or(QueueError::Empty)
    }
}

fn new_master() -> (TestImcp, QueueSender) {
    let (sender, receiver) = frame_channel();
    let injector = sender.clone();
    let rx_buffer = Box::leak(Box::new([0u8; TEST_BUFFER_SIZE]));
    let frame_buffer = Box::leak(Box::new([0u8; TEST_BUFFER_SIZE]));
    let master = Imcp::new_master(receiver, sender, rx_buffer, frame_buffer);
    (master, injector)
}

fn new_client() -> (TestImcp, QueueSender) {
    let (sender, receiver) = frame_channel();
    let injector = sender.clone();
    let rx_buffer = Box::leak(Box::new([0u8; TEST_BUFFER_SIZE]));
    let frame_buffer = Box::leak(Box::new([0u8; TEST_BUFFER_SIZE]));
    let client = Imcp::new_client(receiver, sender, rx_buffer, frame_buffer);
    (client, injector)
}

struct PtyPair {
    master: File,
    slave: File,
}

impl PtyPair {
    fn new() -> io::Result<Self> {
        let mut master_fd: RawFd = -1;
        let mut slave_fd: RawFd = -1;
        // SAFETY: both fd pointers are valid writable storage, and the
        // optional name/termios/winsize pointers are documented as nullable.
        let result = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };

        if result == -1 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: openpty succeeded and master_fd is a fresh descriptor owned
        // by this function, so wrapping it in File transfers unique ownership.
        let master = unsafe { File::from_raw_fd(master_fd) };
        // SAFETY: openpty succeeded and slave_fd is a fresh descriptor owned
        // by this function, so wrapping it in File transfers unique ownership.
        let slave = unsafe { File::from_raw_fd(slave_fd) };
        set_raw_mode(slave.as_raw_fd())?;

        Ok(Self { master, slave })
    }
}

fn set_raw_mode(fd: RawFd) -> io::Result<()> {
    let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: fd is an open PTY descriptor and termios points to valid
    // writable storage for the duration of the tcgetattr call.
    let result = unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: tcgetattr succeeded, so termios has been initialized.
    let mut termios = unsafe { termios.assume_init() };
    // SAFETY: termios is an initialized termios structure owned by this scope.
    unsafe { libc::cfmakeraw(&mut termios) };

    // SAFETY: fd is an open PTY descriptor and termios is a valid initialized
    // termios structure.
    let result = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &termios) };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

fn read_byte_with_deadline(file: &mut File, deadline: Instant) -> io::Result<u8> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for an IMCP byte",
            ));
        }

        let max_timeout_ms = u128::try_from(i32::MAX)
            .map_err(|_| io::Error::other("failed to calculate poll timeout"))?;
        let timeout_ms = i32::try_from(remaining.as_millis().clamp(1, max_timeout_ms))
            .map_err(|_| io::Error::other("poll timeout is out of range"))?;
        let mut poll_fd = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };

        // SAFETY: poll_fd is a valid pollfd for the duration of the call and
        // nfds is 1, matching the single-element array.
        let result = unsafe { libc::poll(&mut poll_fd, 1, timeout_ms) };
        if result == -1 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if result == 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for an IMCP byte",
            ));
        }

        if poll_fd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
            continue;
        }

        let mut byte = [0u8; 1];
        match file.read(&mut byte) {
            Ok(1) => return Ok(byte[0]),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "PTY closed before an IMCP frame was received",
                ));
            }
            Ok(_) => {
                return Err(io::Error::other(
                    "one-byte read returned more than one byte",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

fn read_next_frame(file: &mut File, node: &mut TestImcp) -> Result<Frame, String> {
    let deadline = Instant::now() + READ_TIMEOUT;

    loop {
        let byte = [read_byte_with_deadline(file, deadline)
            .map_err(|error| format!("read IMCP byte: {error}"))?];
        let frame = block_on(node.read_tick(&byte))
            .map_err(|error| format!("decode IMCP byte: {error:?}"))?;
        if let Some(frame) = frame {
            return Ok(frame);
        }
    }
}

fn read_wire_bytes(file: &mut File, length: usize) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + READ_TIMEOUT;
    let mut bytes = Vec::with_capacity(length);

    for _ in 0..length {
        bytes.push(
            read_byte_with_deadline(file, deadline)
                .map_err(|error| format!("read IMCP byte: {error}"))?,
        );
    }

    Ok(bytes)
}

fn deliver_wire_bytes(node: &mut TestImcp, bytes: &[u8]) -> Result<Option<Frame>, TestImcpError> {
    let mut last_frame = None;

    for byte in bytes {
        last_frame = block_on(node.read_tick(std::slice::from_ref(byte)))?;
    }

    Ok(last_frame)
}

fn write_next_frame(file: &mut File, node: &mut TestImcp) -> Result<Vec<u8>, String> {
    let encoded =
        block_on(node.write_tick()).map_err(|error| format!("encode IMCP frame: {error:?}"))?;
    let bytes = encoded.as_slice().to_vec();
    file.write_all(&bytes)
        .map_err(|error| format!("write IMCP frame: {error}"))?;
    file.flush()
        .map_err(|error| format!("flush IMCP frame: {error}"))?;
    Ok(bytes)
}

fn encode_frame(frame: &Frame) -> Result<Vec<u8>, String> {
    let mut encoded = [0u8; MAX_ENCODED_FRAME_SIZE];
    let encoded_len = frame
        .encode(&mut encoded)
        .map_err(|error| format!("encode IMCP frame: {error:?}"))?;
    Ok(encoded[..encoded_len].to_vec())
}

fn write_wire_bytes(file: &mut File, bytes: &[u8]) -> Result<(), String> {
    file.write_all(bytes)
        .map_err(|error| format!("write IMCP bytes: {error}"))?;
    file.flush()
        .map_err(|error| format!("flush IMCP bytes: {error}"))?;
    Ok(())
}

fn payload_from(bytes: &[u8]) -> heapless::Vec<u8, MAX_PAYLOAD_SIZE> {
    let mut payload = heapless::Vec::new();
    for byte in bytes {
        if payload.push(*byte).is_err() {
            break;
        }
    }
    payload
}

fn write_next_retry(file: &mut File, node: &mut TestImcp) -> Result<Option<Vec<u8>>, String> {
    let encoded = node
        .retry_tick()
        .map_err(|error| format!("encode IMCP retry: {error:?}"))?;
    let Some(encoded) = encoded else {
        return Ok(None);
    };
    let bytes = encoded.as_slice().to_vec();
    file.write_all(&bytes)
        .map_err(|error| format!("write IMCP retry: {error}"))?;
    file.flush()
        .map_err(|error| format!("flush IMCP retry: {error}"))?;
    Ok(Some(bytes))
}

fn join_over_wire(
    master_io: &mut File,
    device_io: &mut File,
    master: &mut TestImcp,
    client: &mut TestImcp,
    join_id: u32,
) -> Result<u8, String> {
    block_on(client.send_join(join_id)).map_err(|error| format!("queue client Join: {error:?}"))?;
    write_next_frame(device_io, client)?;

    let join = read_next_frame(master_io, master)?;
    assert_eq!(join.payload(), &FramePayload::Join(join_id));
    assert_eq!(join.to_address(), Address::Unicast(0x01));
    assert_eq!(join.from_address(), 0x00);

    write_next_frame(master_io, master)?;
    let set_address = read_next_frame(device_io, client)?;
    let assigned_address = match set_address.payload() {
        FramePayload::SetAddress { address, id } => {
            assert_eq!(*id, join_id);
            *address
        }
        payload => return Err(format!("expected SetAddress, got {payload:?}")),
    };

    write_next_frame(device_io, client)?;
    let assignment_ack = read_next_frame(master_io, master)?;
    assert_eq!(
        assignment_ack.payload(),
        &FramePayload::Ack(set_address.sequence())
    );

    Ok(assigned_address)
}

#[test]
fn release_and_reuse_work_over_a_posix_pty_wire() -> Result<(), String> {
    let pty = PtyPair::new().map_err(|error| format!("create POSIX PTY: {error}"))?;
    let mut device_io = pty.master;
    let mut master_io = pty.slave;
    let (mut master, _) = new_master();
    let (mut client, _) = new_client();

    let address = join_over_wire(
        &mut master_io,
        &mut device_io,
        &mut master,
        &mut client,
        0xCAFE_BABE,
    )?;
    assert_eq!(address, 0x02);

    block_on(master.release_address(address))
        .map_err(|error| format!("queue ReleaseAddress: {error:?}"))?;
    write_next_frame(&mut master_io, &mut master)?;
    let release = read_next_frame(&mut device_io, &mut client)?;
    assert_eq!(release.payload(), &FramePayload::ReleaseAddress(address));
    assert_eq!(release.to_address(), Address::Unicast(address));

    write_next_frame(&mut device_io, &mut client)?;
    let release_ack = read_next_frame(&mut master_io, &mut master)?;
    assert_eq!(
        release_ack.payload(),
        &FramePayload::Ack(release.sequence())
    );

    let (mut next_client, _) = new_client();
    let reused = join_over_wire(
        &mut master_io,
        &mut device_io,
        &mut master,
        &mut next_client,
        0xDEAD_BEEF,
    )?;
    assert_eq!(reused, address);
    Ok(())
}

#[test]
fn lost_assignment_frame_is_retried_with_the_same_sequence_over_a_posix_pty_wire()
-> Result<(), String> {
    let pty = PtyPair::new().map_err(|error| format!("create POSIX PTY: {error}"))?;
    let mut device_io = pty.master;
    let mut master_io = pty.slave;
    let (mut master, _) = new_master();
    let (mut client, _) = new_client();

    block_on(client.send_join(0xCAFE_BABE))
        .map_err(|error| format!("queue client Join: {error:?}"))?;
    write_next_frame(&mut device_io, &mut client)?;
    let join = read_next_frame(&mut master_io, &mut master)?;

    let first_set_address = write_next_frame(&mut master_io, &mut master)?;
    let _dropped_set_address = read_wire_bytes(&mut device_io, first_set_address.len())?;

    // The client retransmits its pending Join with the same sequence.
    write_next_frame(&mut device_io, &mut client)?;
    let retried_join = read_next_frame(&mut master_io, &mut master)?;
    assert_eq!(retried_join.sequence(), join.sequence());
    assert_eq!(retried_join.payload(), join.payload());

    let retried_set_address = write_next_retry(&mut master_io, &mut master)?
        .ok_or_else(|| "missing SetAddress retry".to_string())?;
    assert_eq!(retried_set_address, first_set_address);
    let set_address = read_next_frame(&mut device_io, &mut client)?;
    assert_eq!(
        set_address.payload(),
        &FramePayload::SetAddress {
            address: 0x02,
            id: 0xCAFE_BABE,
        }
    );

    write_next_frame(&mut device_io, &mut client)?;
    let assignment_ack = read_next_frame(&mut master_io, &mut master)?;
    assert_eq!(
        assignment_ack.payload(),
        &FramePayload::Ack(set_address.sequence())
    );

    Ok(())
}

#[test]
fn lost_assignment_ack_is_recovered_over_a_posix_pty_wire() -> Result<(), String> {
    let pty = PtyPair::new().map_err(|error| format!("create POSIX PTY: {error}"))?;
    let mut device_io = pty.master;
    let mut master_io = pty.slave;
    let (mut master, _) = new_master();
    let (mut client, _) = new_client();

    block_on(client.send_join(0x1234_ABCD))
        .map_err(|error| format!("queue client Join: {error:?}"))?;
    write_next_frame(&mut device_io, &mut client)?;
    read_next_frame(&mut master_io, &mut master)?;

    let first_set_address = write_next_frame(&mut master_io, &mut master)?;
    let first_set_bytes = read_wire_bytes(&mut device_io, first_set_address.len())?;
    let first_set = deliver_wire_bytes(&mut client, &first_set_bytes)
        .map_err(|error| format!("deliver first SetAddress: {error:?}"))?
        .ok_or_else(|| "missing first SetAddress".to_string())?;

    // Drop the first ACK.
    let first_ack = write_next_frame(&mut device_io, &mut client)?;
    let _dropped_ack = read_wire_bytes(&mut master_io, first_ack.len())?;

    let retried_set_address = write_next_retry(&mut master_io, &mut master)?
        .ok_or_else(|| "missing SetAddress retry".to_string())?;
    assert_eq!(retried_set_address, first_set_address);
    let retried_set_bytes = read_wire_bytes(&mut device_io, retried_set_address.len())?;
    let duplicate_set = deliver_wire_bytes(&mut client, &retried_set_bytes)
        .map_err(|error| format!("deliver duplicate SetAddress: {error:?}"))?;
    assert!(duplicate_set.is_none());

    write_next_frame(&mut device_io, &mut client)?;
    let retry_ack = read_next_frame(&mut master_io, &mut master)?;
    assert_eq!(
        retry_ack.payload(),
        &FramePayload::Ack(first_set.sequence())
    );

    Ok(())
}

#[test]
fn maximum_data_payload_with_stuffing_survives_a_posix_pty_wire() -> Result<(), String> {
    let pty = PtyPair::new().map_err(|error| format!("create POSIX PTY: {error}"))?;
    let mut device_io = pty.master;
    let mut master_io = pty.slave;
    let (mut master, mut master_injector) = new_master();
    let (mut client, _) = new_client();
    join_over_wire(
        &mut master_io,
        &mut device_io,
        &mut master,
        &mut client,
        0xFACE_CAFE,
    )?;

    let mut max_payload_bytes = [0u8; MAX_PAYLOAD_SIZE];
    for (index, byte) in max_payload_bytes.iter_mut().enumerate() {
        *byte = match index % 3 {
            0 => SOF,
            1 => EOF,
            _ => ESC,
        };
    }
    let max_payload = payload_from(&max_payload_bytes);
    block_on(master_injector.send(Frame::new(
        Address::Unicast(0x02),
        0x01,
        FramePayload::Data(max_payload.clone()),
    )))
    .map_err(|error| format!("queue maximum Data: {error:?}"))?;
    let encoded = write_next_frame(&mut master_io, &mut master)?;
    assert!(encoded.len() <= MAX_ENCODED_FRAME_SIZE);

    let data = read_next_frame(&mut device_io, &mut client)?;
    assert_eq!(data.payload(), &FramePayload::Data(max_payload));
    assert_eq!(data.to_address(), Address::Unicast(0x02));
    assert_eq!(data.from_address(), 0x01);

    Ok(())
}

#[test]
fn malformed_wire_frames_are_rejected_and_following_frames_recover() -> Result<(), String> {
    let pty = PtyPair::new().map_err(|error| format!("create POSIX PTY: {error}"))?;
    let mut device_io = pty.master;
    let mut master_io = pty.slave;
    let (mut master, mut master_injector) = new_master();
    let (mut client, _) = new_client();
    join_over_wire(
        &mut master_io,
        &mut device_io,
        &mut master,
        &mut client,
        0xDEAD_BEEF,
    )?;

    let valid_data = encode_frame(&Frame::new(
        Address::Unicast(0x02),
        0x01,
        FramePayload::Data(payload_from(&[SOF])),
    ))?;
    let mut invalid_checksum = valid_data.clone();
    let checksum_index = invalid_checksum
        .len()
        .checked_sub(2)
        .ok_or_else(|| "encoded frame is too short to corrupt".to_string())?;
    invalid_checksum[checksum_index] ^= 0x01;
    write_wire_bytes(&mut master_io, &invalid_checksum)?;
    let invalid_checksum_wire = read_wire_bytes(&mut device_io, invalid_checksum.len())?;
    let checksum_result = deliver_wire_bytes(&mut client, &invalid_checksum_wire);
    assert!(matches!(
        checksum_result,
        Err(ImcpError::DecodeError(DecodeError::InvalidChecksum))
    ));

    block_on(master_injector.send(Frame::new(Address::Unicast(0x02), 0x01, FramePayload::Ping)))
        .map_err(|error| format!("queue recovery Ping: {error:?}"))?;
    write_next_frame(&mut master_io, &mut master)?;
    let ping = read_next_frame(&mut device_io, &mut client)?;
    assert_eq!(ping.payload(), &FramePayload::Ping);

    write_next_frame(&mut device_io, &mut client)?;
    let pong = read_next_frame(&mut master_io, &mut master)?;
    assert_eq!(pong.payload(), &FramePayload::Pong(ping.sequence()));

    Ok(())
}
