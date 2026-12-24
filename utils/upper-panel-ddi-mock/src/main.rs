use std::process::ExitCode;

#[cfg(not(unix))]
fn main() -> ExitCode {
    eprintln!(
        "error: upper-panel-ddi-mock requires a POSIX PTY and is only supported on Unix platforms"
    );
    ExitCode::FAILURE
}

#[cfg(unix)]
fn main() -> ExitCode {
    unix_app::main_entry()
}

#[cfg(unix)]
mod unix_app {
    use std::{
        io::{self, BufRead},
        process::ExitCode,
        sync::mpsc::{self, Receiver, TryRecvError},
        thread,
        time::{Duration, Instant},
    };

    use clap::Parser;
    use upper_panel_ddi_mock::pty::{Pty, Readiness};
    use upper_panel_ddi_mock::{
        Command, DEFAULT_DEVICE_ID, DeviceNotice, MockDevice, parse_command,
    };

    const IO_POLL_INTERVAL: Duration = Duration::from_millis(20);
    const DEFAULT_TRANSMIT_INTERVAL_MS: u64 = 100;
    const MAX_TRANSMIT_INTERVAL_MS: u64 = 60_000;
    // Must cover one transport chunk (>= 598 bytes) plus parser headroom.
    const IO_BUFFER_SIZE: usize = 1024;
    const _: () = assert!(IO_BUFFER_SIZE >= 598);

    #[derive(Debug, Parser)]
    #[command(version, about = "Run an Upper Panel DDI mock on a POSIX PTY")]
    struct Options {
        /// Stable HCP device ID, in decimal or 0x-prefixed hexadecimal notation.
        #[arg(long, default_value_t = DEFAULT_DEVICE_ID, value_parser = parse_device_id)]
        device_id: u64,
        /// Minimum interval in milliseconds between device transmissions.
        #[arg(
            long,
            default_value_t = DEFAULT_TRANSMIT_INTERVAL_MS,
            value_parser = parse_transmit_interval
        )]
        transmit_interval_ms: u64,
    }

    fn parse_device_id(value: &str) -> Result<u64, String> {
        let parsed = if let Some(hex) = value
            .strip_prefix("0x")
            .or_else(|| value.strip_prefix("0X"))
        {
            u64::from_str_radix(hex, 16)
        } else {
            value.parse::<u64>()
        };
        parsed.map_err(|error| format!("invalid device ID '{value}': {error}"))
    }

    pub fn main_entry() -> ExitCode {
        let options = Options::parse();
        match run(options) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("error: {error}");
                ExitCode::FAILURE
            }
        }
    }

    fn parse_transmit_interval(value: &str) -> Result<u64, String> {
        let interval = value
            .parse::<u64>()
            .map_err(|error| format!("invalid transmit interval '{value}': {error}"))?;
        if interval == 0 {
            return Err("transmit interval must be at least 1 ms".to_string());
        }
        if interval > MAX_TRANSMIT_INTERVAL_MS {
            return Err(format!(
                "transmit interval must be at most {MAX_TRANSMIT_INTERVAL_MS} ms"
            ));
        }
        Ok(interval)
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum TxFlushOutcome {
        Complete,
        Pending,
        Disconnected,
    }

    fn flush_pending_tx<W: io::Write>(
        writer: &mut W,
        pending_tx: &mut Option<(Vec<u8>, usize)>,
        peer_connected: &mut bool,
    ) -> Result<TxFlushOutcome, String> {
        let Some((bytes, offset)) = pending_tx.as_mut() else {
            return Ok(TxFlushOutcome::Complete);
        };
        loop {
            if *offset >= bytes.len() {
                *pending_tx = None;
                return Ok(TxFlushOutcome::Complete);
            }
            match writer.write(&bytes[*offset..]) {
                Ok(0) => return Ok(TxFlushOutcome::Pending),
                Ok(written) => {
                    *offset += written;
                    if !*peer_connected {
                        *peer_connected = true;
                        println!("Manager connected; waiting for address assignment");
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(TxFlushOutcome::Pending);
                }
                Err(error) if is_disconnect_error(&error) => {
                    *pending_tx = None;
                    return Ok(TxFlushOutcome::Disconnected);
                }
                Err(error) => return Err(format!("failed to write PTY: {error}")),
            }
        }
    }

    fn run(options: Options) -> Result<(), String> {
        let mut pty = Pty::open().map_err(|error| format!("failed to create PTY: {error}"))?;
        let mut rx_buffer = [0u8; IO_BUFFER_SIZE];
        let mut parser_buffer = [0u8; IO_BUFFER_SIZE];
        let mut device = MockDevice::new(options.device_id, &mut rx_buffer, &mut parser_buffer);
        device.restart().map_err(|error| error.to_string())?;
        let commands = spawn_stdin_reader();

        println!("Upper Panel DDI mock");
        println!("  Device ID : {:016X}", options.device_id);
        println!("  PTY path  : {}", pty.slave_path().display());
        println!("  Manager   : serial / 115200 baud / auto or direct-device");
        print_help();

        let mut peer_connected = false;
        let transmit_interval = Duration::from_millis(options.transmit_interval_ms);
        let mut next_transmit = Instant::now();
        let mut read_buffer = [0u8; IO_BUFFER_SIZE];
        let mut pending_tx: Option<(Vec<u8>, usize)> = None;

        loop {
            match drain_commands(&commands, &mut device)? {
                CommandLoop::Continue => {}
                CommandLoop::Quit => return Ok(()),
            }

            // If a previous write returned Pending, do not call
            // flush_pending_tx again for the same pending bytes without an
            // intervening poll/wait in this loop iteration.
            let pending_before_poll = pending_tx.is_some();
            if pending_before_poll
                && matches!(
                    flush_pending_tx(&mut pty, &mut pending_tx, &mut peer_connected)?,
                    TxFlushOutcome::Disconnected
                )
            {
                mark_disconnected(&mut peer_connected, &mut device, &mut pending_tx)?;
            }
            let mut flush_blocked = pending_before_poll && pending_tx.is_some();

            if device.has_buffered_frames() {
                match device.drain_buffered_frames() {
                    Ok(notices) => print_notices(notices),
                    Err(error) => eprintln!("warning: {error}"),
                }
                if device.has_buffered_frames() {
                    if pending_tx.is_none()
                        && let Some(bytes) = device
                            .next_wire_frame()
                            .map_err(|error| error.to_string())?
                    {
                        pending_tx = Some((bytes, 0));
                        next_transmit = Instant::now()
                            .checked_add(transmit_interval)
                            .unwrap_or_else(Instant::now);
                        if matches!(
                            flush_pending_tx(&mut pty, &mut pending_tx, &mut peer_connected)?,
                            TxFlushOutcome::Disconnected
                        ) {
                            mark_disconnected(&mut peer_connected, &mut device, &mut pending_tx)?;
                        }
                        flush_blocked = pending_tx.is_some();
                    }
                    if device.has_buffered_frames() {
                        thread::sleep(IO_POLL_INTERVAL);
                        continue;
                    }
                }
            }

            let now = Instant::now();
            if pending_tx.is_none() && !flush_blocked && now >= next_transmit {
                next_transmit = now
                    .checked_add(transmit_interval)
                    .unwrap_or_else(Instant::now);
                if let Some(bytes) = device
                    .next_wire_frame()
                    .map_err(|error| error.to_string())?
                {
                    pending_tx = Some((bytes, 0));
                    if matches!(
                        flush_pending_tx(&mut pty, &mut pending_tx, &mut peer_connected)?,
                        TxFlushOutcome::Disconnected
                    ) {
                        mark_disconnected(&mut peer_connected, &mut device, &mut pending_tx)?;
                    }
                }
            }

            match pty.wait_readable(IO_POLL_INTERVAL) {
                Ok(Readiness::Readable) => match pty.read(&mut read_buffer) {
                    Ok(0) => mark_disconnected(&mut peer_connected, &mut device, &mut pending_tx)?,
                    Ok(length) => {
                        if !peer_connected {
                            peer_connected = true;
                            println!("Manager connected");
                        }
                        match device.receive_bytes(&read_buffer[..length]) {
                            Ok(notices) => print_notices(notices),
                            Err(error) => eprintln!("warning: {error}"),
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => {
                        if is_disconnect_error(&error) {
                            mark_disconnected(&mut peer_connected, &mut device, &mut pending_tx)?;
                        } else {
                            return Err(format!("failed to read PTY: {error}"));
                        }
                    }
                },
                Ok(Readiness::Disconnected) => {
                    mark_disconnected(&mut peer_connected, &mut device, &mut pending_tx)?;
                }
                Ok(Readiness::Timeout) => {}
                Err(error) => return Err(format!("failed to poll PTY: {error}")),
            }
        }
    }

    fn spawn_stdin_reader() -> Receiver<String> {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            for line in io::stdin().lock().lines() {
                match line {
                    Ok(line) => {
                        if sender.send(line).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        eprintln!("warning: failed to read command: {error}");
                        return;
                    }
                }
            }
            let _ = sender.send("quit".to_string());
        });
        receiver
    }

    enum CommandLoop {
        Continue,
        Quit,
    }

    fn drain_commands(
        commands: &Receiver<String>,
        device: &mut MockDevice<'_>,
    ) -> Result<CommandLoop, String> {
        loop {
            let line = match commands.try_recv() {
                Ok(line) => line,
                Err(TryRecvError::Empty) => return Ok(CommandLoop::Continue),
                Err(TryRecvError::Disconnected) => return Ok(CommandLoop::Quit),
            };
            let command = match parse_command(&line) {
                Ok(command) => command,
                Err(error) => {
                    eprintln!("warning: {error}");
                    continue;
                }
            };
            match command {
                Command::Press(id) => match device.press(id) {
                    Ok(()) => println!("queued press control-id={id}"),
                    Err(error) => eprintln!("warning: {error}"),
                },
                Command::Release(id) => match device.release(id) {
                    Ok(()) => println!("queued release control-id={id}"),
                    Err(error) => eprintln!("warning: {error}"),
                },
                Command::Tap(id) => match device.tap(id) {
                    Ok(()) => println!("queued tap control-id={id}"),
                    Err(error) => eprintln!("warning: {error}"),
                },
                Command::Status => {
                    let address = device.address().map_or_else(
                        || "unassigned".to_string(),
                        |value| format!("0x{value:02X}"),
                    );
                    let pressed = device
                        .pressed_controls()
                        .map(|id| id.to_string())
                        .collect::<Vec<_>>();
                    let pressed = if pressed.is_empty() {
                        "none".to_string()
                    } else {
                        pressed.join(", ")
                    };
                    println!("address={address} pressed=[{pressed}]");
                }
                Command::Help => print_help(),
                Command::Quit => return Ok(CommandLoop::Quit),
            }
        }
    }

    fn print_help() {
        println!("Commands: press <0-39>, release <0-39>, tap <0-39>, status, help, quit");
    }

    fn print_notices(notices: Vec<DeviceNotice>) {
        for notice in notices {
            match notice {
                DeviceNotice::AddressAssigned(address) => {
                    println!("IMCP address assigned: 0x{address:02X}");
                }
                DeviceNotice::AddressReleased(address) => {
                    println!("IMCP address released: 0x{address:02X}");
                }
                DeviceNotice::DisplayData { data, accepted } => {
                    println!(
                        "DisplayData seq={} target={:?} payload={:?} {}",
                        data.seq,
                        data.target,
                        data.payload,
                        if accepted { "accepted" } else { "stale" }
                    );
                }
                DeviceNotice::DeviceHelloRequested => {
                    println!("DeviceHello requested; queued reply")
                }
            }
        }
    }

    fn mark_disconnected(
        peer_connected: &mut bool,
        device: &mut MockDevice<'_>,
        pending_tx: &mut Option<(Vec<u8>, usize)>,
    ) -> Result<(), String> {
        *pending_tx = None;
        if *peer_connected {
            println!("Manager disconnected; restarting IMCP Join");
            *peer_connected = false;
            device.restart().map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    fn is_disconnect_error(error: &io::Error) -> bool {
        error.kind() == io::ErrorKind::BrokenPipe
            || error.kind() == io::ErrorKind::UnexpectedEof
            || error.raw_os_error() == Some(libc::EIO)
            || error.raw_os_error() == Some(libc::ENXIO)
    }

    #[cfg(test)]
    #[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    mod tests {
        use super::*;

        #[test]
        fn parses_decimal_and_hex_device_ids() {
            assert_eq!(parse_device_id("42"), Ok(42));
            assert_eq!(parse_device_id("0x2A"), Ok(42));
            assert_eq!(parse_device_id("0XDD10"), Ok(0xDD10));
            assert!(parse_device_id("DD10").is_err());
            assert_eq!(DEFAULT_DEVICE_ID, 0xDD10_0000_0000_0001);
        }

        #[test]
        fn parses_configurable_transmit_interval() {
            assert_eq!(parse_transmit_interval("250"), Ok(250));
            assert_eq!(parse_transmit_interval("1"), Ok(1));
            assert_eq!(
                parse_transmit_interval(&MAX_TRANSMIT_INTERVAL_MS.to_string()),
                Ok(MAX_TRANSMIT_INTERVAL_MS)
            );
            assert!(parse_transmit_interval("0").is_err());
            assert!(parse_transmit_interval("slow").is_err());
            assert!(parse_transmit_interval("60001").is_err());
            assert!(parse_transmit_interval("18446744073709551615").is_err());

            let options = Options::try_parse_from([
                "upper-panel-ddi-mock",
                "--device-id",
                "42",
                "--transmit-interval-ms",
                "15",
            ])
            .expect("options should parse");
            assert_eq!(options.device_id, 42);
            assert_eq!(options.transmit_interval_ms, 15);
        }

        fn mock_device() -> MockDevice<'static> {
            let rx_buffer = Box::leak(Box::new([0u8; IO_BUFFER_SIZE]));
            let parser_buffer = Box::leak(Box::new([0u8; IO_BUFFER_SIZE]));
            MockDevice::new(DEFAULT_DEVICE_ID, rx_buffer, parser_buffer)
        }

        enum WriteStep {
            Write(usize),
            Error(io::ErrorKind),
            RawError(i32),
        }

        #[derive(Default)]
        struct ScriptedWriter {
            steps: std::collections::VecDeque<WriteStep>,
            written: Vec<u8>,
        }

        impl ScriptedWriter {
            fn new(steps: impl IntoIterator<Item = WriteStep>) -> Self {
                Self {
                    steps: steps.into_iter().collect(),
                    written: Vec::new(),
                }
            }
        }

        impl io::Write for ScriptedWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                match self.steps.pop_front() {
                    Some(WriteStep::Write(count)) => {
                        let count = count.min(bytes.len());
                        self.written.extend_from_slice(&bytes[..count]);
                        Ok(count)
                    }
                    Some(WriteStep::Error(kind)) => Err(io::Error::new(kind, "scripted error")),
                    Some(WriteStep::RawError(code)) => Err(io::Error::from_raw_os_error(code)),
                    None => Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "script exhausted",
                    )),
                }
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        #[test]
        fn mark_disconnected_always_clears_pending_tx() {
            for peer_was_connected in [true, false] {
                let mut device = mock_device();
                let mut peer_connected = peer_was_connected;
                let mut pending_tx = Some((vec![0xAA, 0xBB, 0xCC], 1));
                mark_disconnected(&mut peer_connected, &mut device, &mut pending_tx).unwrap();
                assert!(pending_tx.is_none());
                assert!(!peer_connected);
            }
        }

        #[test]
        fn flush_pending_tx_handles_partial_writes_and_would_block() {
            let mut writer = ScriptedWriter::new([
                WriteStep::Write(2),
                WriteStep::Write(2),
                WriteStep::Write(2),
            ]);
            let mut pending_tx = Some((vec![1, 2, 3, 4, 5], 0));
            let mut peer_connected = false;
            assert_eq!(
                flush_pending_tx(&mut writer, &mut pending_tx, &mut peer_connected).unwrap(),
                TxFlushOutcome::Complete
            );
            assert!(pending_tx.is_none());
            assert_eq!(writer.written, vec![1, 2, 3, 4, 5]);
            assert!(peer_connected);

            let mut writer = ScriptedWriter::new([
                WriteStep::Write(2),
                WriteStep::Error(io::ErrorKind::WouldBlock),
            ]);
            let mut pending_tx = Some((vec![1, 2, 3, 4], 0));
            let mut peer_connected = false;
            assert_eq!(
                flush_pending_tx(&mut writer, &mut pending_tx, &mut peer_connected).unwrap(),
                TxFlushOutcome::Pending
            );
            assert_eq!(pending_tx, Some((vec![1, 2, 3, 4], 2)));
            assert_eq!(writer.written, vec![1, 2]);
            assert!(peer_connected);
        }

        #[test]
        fn flush_pending_tx_handles_interrupted_zero_and_disconnect_errors() {
            let mut writer = ScriptedWriter::new([
                WriteStep::Error(io::ErrorKind::Interrupted),
                WriteStep::Write(2),
                WriteStep::Error(io::ErrorKind::Interrupted),
                WriteStep::Write(2),
            ]);
            let mut pending_tx = Some((vec![1, 2, 3, 4], 0));
            let mut peer_connected = false;
            assert_eq!(
                flush_pending_tx(&mut writer, &mut pending_tx, &mut peer_connected).unwrap(),
                TxFlushOutcome::Complete
            );
            assert!(pending_tx.is_none());
            assert_eq!(writer.written, vec![1, 2, 3, 4]);

            let mut writer = ScriptedWriter::new([WriteStep::Write(0)]);
            let mut pending_tx = Some((vec![1, 2], 0));
            let mut peer_connected = false;
            assert_eq!(
                flush_pending_tx(&mut writer, &mut pending_tx, &mut peer_connected).unwrap(),
                TxFlushOutcome::Pending
            );
            assert_eq!(pending_tx, Some((vec![1, 2], 0)));

            let mut writer = ScriptedWriter::new([
                WriteStep::Write(1),
                WriteStep::Error(io::ErrorKind::BrokenPipe),
            ]);
            let mut pending_tx = Some((vec![1, 2, 3], 0));
            let mut peer_connected = false;
            assert_eq!(
                flush_pending_tx(&mut writer, &mut pending_tx, &mut peer_connected).unwrap(),
                TxFlushOutcome::Disconnected
            );
            assert!(pending_tx.is_none());
            assert_eq!(writer.written, vec![1]);
            assert!(peer_connected);

            let mut writer = ScriptedWriter::new([WriteStep::RawError(libc::EIO)]);
            let mut pending_tx = Some((vec![1, 2, 3], 1));
            let mut peer_connected = false;
            assert_eq!(
                flush_pending_tx(&mut writer, &mut pending_tx, &mut peer_connected).unwrap(),
                TxFlushOutcome::Disconnected
            );
            assert!(pending_tx.is_none());
            assert!(writer.written.is_empty());
            assert!(!peer_connected);
        }
    }
}
