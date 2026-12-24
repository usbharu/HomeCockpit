use std::{
    collections::VecDeque,
    fmt,
    sync::{Arc, Mutex},
};

use futures_executor::block_on;
use hcp::{Capabilities, DeviceKind, DisplayData, Version};
use homecockpit_firmware_base::{
    DeviceDescriptor, DeviceRuntimeState, FEATURE_CONTROL_EVENTS, apply_master_application_frame,
    build_button_control_event, build_device_hello_packet, encode_set_frame,
    try_assign_address_from_frame, try_release_address_from_frame,
};
#[cfg(test)]
use imcp::frame::MAX_ENCODED_FRAME_SIZE;
use imcp::{
    ImcpClient,
    channel::{Receiver, Sender},
    error::ImcpError,
    frame::Frame,
};

#[cfg(unix)]
pub mod pty;

pub const CONTROL_COUNT: u16 = 40;
const CONTROL_COUNT_USIZE: usize = 40;
// A RequestDeviceHello frame produces an ACK and a DeviceHello response.
const FRAME_QUEUE_CAPACITY: usize = 7;
const RESERVED_PROTOCOL_FRAME_SLOTS: usize = 2;
pub const DEFAULT_DEVICE_ID: u64 = 0xDD10_0000_0000_0001;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Press(u16),
    Release(u16),
    Tap(u16),
    Status,
    Help,
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandParseError {
    Empty,
    UnknownCommand(String),
    MissingControlId,
    UnexpectedArgument,
    InvalidControlId(String),
}

impl fmt::Display for CommandParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(formatter, "command is empty"),
            Self::UnknownCommand(command) => write!(formatter, "unknown command: {command}"),
            Self::MissingControlId => write!(formatter, "control-id is required"),
            Self::UnexpectedArgument => write!(formatter, "unexpected argument"),
            Self::InvalidControlId(value) => {
                write!(formatter, "invalid control-id '{value}'; expected 0..=39")
            }
        }
    }
}

pub fn parse_command(line: &str) -> Result<Command, CommandParseError> {
    let mut parts = line.split_whitespace();
    let Some(name) = parts.next() else {
        return Err(CommandParseError::Empty);
    };

    let command = match name.to_ascii_lowercase().as_str() {
        "press" => Command::Press(parse_control_id(parts.next())?),
        "release" => Command::Release(parse_control_id(parts.next())?),
        "tap" => Command::Tap(parse_control_id(parts.next())?),
        "status" => Command::Status,
        "help" => Command::Help,
        "quit" | "exit" => Command::Quit,
        _ => return Err(CommandParseError::UnknownCommand(name.to_string())),
    };

    if parts.next().is_some() {
        return Err(CommandParseError::UnexpectedArgument);
    }
    Ok(command)
}

fn parse_control_id(value: Option<&str>) -> Result<u16, CommandParseError> {
    let value = value.ok_or(CommandParseError::MissingControlId)?;
    let control_id = value
        .parse::<u16>()
        .map_err(|_| CommandParseError::InvalidControlId(value.to_string()))?;
    if control_id >= CONTROL_COUNT {
        return Err(CommandParseError::InvalidControlId(value.to_string()));
    }
    Ok(control_id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameChannelError {
    Empty,
    Full,
    Poisoned,
}

#[derive(Clone)]
struct FrameSender {
    frames: Arc<Mutex<VecDeque<Frame>>>,
}

struct FrameReceiver {
    frames: Arc<Mutex<VecDeque<Frame>>>,
}

fn frame_channel() -> (FrameSender, FrameReceiver) {
    let frames = Arc::new(Mutex::new(VecDeque::new()));
    (
        FrameSender {
            frames: Arc::clone(&frames),
        },
        FrameReceiver { frames },
    )
}

impl FrameSender {
    fn clear(&self) -> Result<(), FrameChannelError> {
        self.frames
            .lock()
            .map_err(|_| FrameChannelError::Poisoned)?
            .clear();
        Ok(())
    }

    fn enqueue(&self, frame: Frame) -> Result<(), FrameChannelError> {
        let mut frames = self
            .frames
            .lock()
            .map_err(|_| FrameChannelError::Poisoned)?;
        if frames.len() >= FRAME_QUEUE_CAPACITY {
            return Err(FrameChannelError::Full);
        }
        frames.push_back(frame);
        Ok(())
    }

    fn enqueue_control(&self, frame: Frame) -> Result<(), FrameChannelError> {
        let mut frames = self
            .frames
            .lock()
            .map_err(|_| FrameChannelError::Poisoned)?;
        if frames.len() + RESERVED_PROTOCOL_FRAME_SLOTS >= FRAME_QUEUE_CAPACITY {
            return Err(FrameChannelError::Full);
        }
        frames.push_back(frame);
        Ok(())
    }

    fn has_control_capacity(&self, frame_count: usize) -> Result<bool, FrameChannelError> {
        let frames = self
            .frames
            .lock()
            .map_err(|_| FrameChannelError::Poisoned)?;
        Ok(frames
            .len()
            .saturating_add(frame_count)
            .saturating_add(RESERVED_PROTOCOL_FRAME_SLOTS)
            <= FRAME_QUEUE_CAPACITY)
    }
}

impl FrameReceiver {
    fn pop(&self) -> Result<Option<Frame>, FrameChannelError> {
        Ok(self
            .frames
            .lock()
            .map_err(|_| FrameChannelError::Poisoned)?
            .pop_front())
    }
}

#[derive(Clone)]
struct ProtocolSender {
    frames: Arc<Mutex<VecDeque<Frame>>>,
}

struct ProtocolReceiver {
    frames: Arc<Mutex<VecDeque<Frame>>>,
}

fn protocol_channel() -> (ProtocolSender, ProtocolReceiver) {
    let frames = Arc::new(Mutex::new(VecDeque::new()));
    (
        ProtocolSender {
            frames: Arc::clone(&frames),
        },
        ProtocolReceiver { frames },
    )
}

impl ProtocolSender {
    fn clear(&self) -> Result<(), FrameChannelError> {
        self.frames
            .lock()
            .map_err(|_| FrameChannelError::Poisoned)?
            .clear();
        Ok(())
    }

    fn enqueue(&self, frame: Frame) -> Result<(), FrameChannelError> {
        let mut frames = self
            .frames
            .lock()
            .map_err(|_| FrameChannelError::Poisoned)?;
        if frames.len() >= RESERVED_PROTOCOL_FRAME_SLOTS {
            return Err(FrameChannelError::Full);
        }
        frames.push_back(frame);
        Ok(())
    }

    fn has_free_capacity(&self) -> Result<bool, FrameChannelError> {
        let frames = self
            .frames
            .lock()
            .map_err(|_| FrameChannelError::Poisoned)?;
        Ok(frames.len() < RESERVED_PROTOCOL_FRAME_SLOTS)
    }
}

impl Sender for ProtocolSender {
    type Error = FrameChannelError;

    async fn send(&mut self, frame: Frame) -> Result<(), Self::Error> {
        self.enqueue(frame)
    }
}

impl ProtocolReceiver {
    fn pop(&self) -> Result<Option<Frame>, FrameChannelError> {
        Ok(self
            .frames
            .lock()
            .map_err(|_| FrameChannelError::Poisoned)?
            .pop_front())
    }
}

struct PriorityReceiver {
    protocol: ProtocolReceiver,
    application: FrameReceiver,
}

impl Receiver for PriorityReceiver {
    type Error = FrameChannelError;

    async fn receive(&mut self) -> Result<Frame, Self::Error> {
        if let Some(frame) = self.try_receive_urgent()? {
            return Ok(frame);
        }
        self.application.pop()?.ok_or(FrameChannelError::Empty)
    }

    fn try_receive_urgent(&mut self) -> Result<Option<Frame>, Self::Error> {
        self.protocol.pop()
    }
}

type Client<'a> = ImcpClient<'a, 'a, PriorityReceiver, ProtocolSender>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceNotice {
    AddressAssigned(u8),
    AddressReleased(u8),
    DisplayData { data: DisplayData, accepted: bool },
    DeviceHelloRequested,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockError {
    ChannelUnavailable,
    Protocol(String),
    NotReady,
    InvalidControlId(u16),
    AlreadyPressed(u16),
    AlreadyReleased(u16),
}

impl fmt::Display for MockError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ChannelUnavailable => write!(formatter, "mock frame channel is unavailable"),
            Self::Protocol(error) => write!(formatter, "IMCP protocol error: {error}"),
            Self::NotReady => write!(formatter, "device has no assigned IMCP address"),
            Self::InvalidControlId(id) => write!(formatter, "control-id {id} is outside 0..=39"),
            Self::AlreadyPressed(id) => write!(formatter, "control-id {id} is already pressed"),
            Self::AlreadyReleased(id) => write!(formatter, "control-id {id} is already released"),
        }
    }
}

pub struct MockDevice<'a> {
    client: Client<'a>,
    injector: FrameSender,
    protocol: ProtocolSender,
    runtime: DeviceRuntimeState,
    device_id: u64,
    join_id: u32,
    buttons: [bool; CONTROL_COUNT_USIZE],
    deferred_input: Vec<u8>,
}

impl<'a> MockDevice<'a> {
    pub fn new(device_id: u64, rx_buffer: &'a mut [u8], parser_buffer: &'a mut [u8]) -> Self {
        let (sender, receiver) = frame_channel();
        let (protocol_sender, protocol_receiver) = protocol_channel();
        let injector = sender.clone();
        let protocol = protocol_sender.clone();
        let tx_receiver = PriorityReceiver {
            protocol: protocol_receiver,
            application: receiver,
        };
        let client = ImcpClient::new(tx_receiver, protocol_sender, rx_buffer, parser_buffer);
        Self {
            client,
            injector,
            protocol,
            runtime: DeviceRuntimeState::new(),
            device_id,
            join_id: join_id_from_device_id(device_id),
            buttons: [false; CONTROL_COUNT_USIZE],
            deferred_input: Vec::new(),
        }
    }

    pub fn restart(&mut self) -> Result<(), MockError> {
        self.injector
            .clear()
            .map_err(|_| MockError::ChannelUnavailable)?;
        self.protocol
            .clear()
            .map_err(|_| MockError::ChannelUnavailable)?;
        self.deferred_input.clear();
        self.runtime = DeviceRuntimeState::new();
        self.buttons.fill(false);
        block_on(self.client.restart_client(self.join_id)).map_err(map_imcp_error)
    }

    pub fn address(&self) -> Option<u8> {
        self.runtime.address()
    }

    pub fn pressed_controls(&self) -> impl Iterator<Item = u16> + '_ {
        self.buttons
            .iter()
            .enumerate()
            .filter_map(|(index, pressed)| {
                if *pressed {
                    u16::try_from(index).ok()
                } else {
                    None
                }
            })
    }

    pub fn receive_bytes(&mut self, bytes: &[u8]) -> Result<Vec<DeviceNotice>, MockError> {
        self.deferred_input.extend_from_slice(bytes);
        self.drain_available_frames()
    }

    /// Returns true when complete frames are still buffered in the parser or
    /// waiting to be handed to it because the protocol response queue was full.
    pub fn has_buffered_frames(&self) -> bool {
        self.client.has_complete_frame() || !self.deferred_input.is_empty()
    }

    /// Drain buffered frames without reading new transport bytes.
    ///
    /// Stops before calling `read_tick` when the protocol response queue has no
    /// free slot so the remaining frames stay buffered for a later drain.
    pub fn drain_buffered_frames(&mut self) -> Result<Vec<DeviceNotice>, MockError> {
        self.drain_available_frames()
    }

    fn drain_available_frames(&mut self) -> Result<Vec<DeviceNotice>, MockError> {
        let mut notices = Vec::new();
        let mut first_error: Option<MockError> = None;
        loop {
            let has_complete = self.client.has_complete_frame();
            if !has_complete && self.deferred_input.is_empty() {
                break;
            }
            if !self
                .protocol
                .has_free_capacity()
                .map_err(|_| MockError::ChannelUnavailable)?
            {
                break;
            }

            let input = if has_complete {
                Vec::new()
            } else {
                core::mem::take(&mut self.deferred_input)
            };
            let result = block_on(self.client.read_tick(&input));
            match result {
                Ok(Some(frame)) => match self.handle_frame(&frame) {
                    Ok(Some(notice)) => notices.push(notice),
                    Ok(None) => {}
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                },
                Ok(None) => {}
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(map_imcp_error(error));
                    }
                }
            }
        }
        if notices.is_empty()
            && let Some(error) = first_error
        {
            return Err(error);
        }
        Ok(notices)
    }

    pub fn next_wire_frame(&mut self) -> Result<Option<Vec<u8>>, MockError> {
        match block_on(self.client.write_tick()) {
            Ok(encoded) => Ok(Some(encoded.as_slice().to_vec())),
            Err(ImcpError::ReceiveError(FrameChannelError::Empty)) => Ok(None),
            Err(error) => Err(map_imcp_error(error)),
        }
    }

    pub fn press(&mut self, control_id: u16) -> Result<(), MockError> {
        self.set_button(control_id, true)
    }

    pub fn release(&mut self, control_id: u16) -> Result<(), MockError> {
        self.set_button(control_id, false)
    }

    pub fn tap(&mut self, control_id: u16) -> Result<(), MockError> {
        self.validate_control_id(control_id)?;
        if self.buttons[usize::from(control_id)] {
            return Err(MockError::AlreadyPressed(control_id));
        }
        if !self
            .injector
            .has_control_capacity(2)
            .map_err(|_| MockError::ChannelUnavailable)?
        {
            return Err(MockError::ChannelUnavailable);
        }
        self.enqueue_button_event(control_id, true)?;
        self.enqueue_button_event(control_id, false)?;
        self.buttons[usize::from(control_id)] = false;
        Ok(())
    }

    fn set_button(&mut self, control_id: u16, pressed: bool) -> Result<(), MockError> {
        self.validate_control_id(control_id)?;
        let index = usize::from(control_id);
        if self.buttons[index] == pressed {
            return if pressed {
                Err(MockError::AlreadyPressed(control_id))
            } else {
                Err(MockError::AlreadyReleased(control_id))
            };
        }
        self.enqueue_button_event(control_id, pressed)?;
        self.buttons[index] = pressed;
        Ok(())
    }

    fn validate_control_id(&self, control_id: u16) -> Result<(), MockError> {
        if control_id >= CONTROL_COUNT {
            return Err(MockError::InvalidControlId(control_id));
        }
        if self.address().is_none() {
            return Err(MockError::NotReady);
        }
        Ok(())
    }

    fn enqueue_button_event(&mut self, control_id: u16, pressed: bool) -> Result<(), MockError> {
        let address = self.address().ok_or(MockError::NotReady)?;
        if !self
            .injector
            .has_control_capacity(1)
            .map_err(|_| MockError::ChannelUnavailable)?
        {
            return Err(MockError::ChannelUnavailable);
        }
        let packet = build_button_control_event(&mut self.runtime, control_id, pressed)
            .map_err(|error| MockError::Protocol(format!("{error:?}")))?;
        let frame = encode_set_frame(address, &packet)
            .map_err(|error| MockError::Protocol(format!("{error:?}")))?;
        self.injector
            .enqueue_control(frame)
            .map_err(|_| MockError::ChannelUnavailable)
    }

    fn handle_frame(&mut self, frame: &Frame) -> Result<Option<DeviceNotice>, MockError> {
        if let Some(address) = try_release_address_from_frame(&mut self.runtime, frame) {
            self.injector
                .clear()
                .map_err(|_| MockError::ChannelUnavailable)?;
            self.buttons.fill(false);
            return Ok(Some(DeviceNotice::AddressReleased(address)));
        }
        if let Some(address) = try_assign_address_from_frame(&mut self.runtime, frame) {
            self.enqueue_device_hello()?;
            return Ok(Some(DeviceNotice::AddressAssigned(address)));
        }

        let effect = apply_master_application_frame(&mut self.runtime, frame);
        if effect.queue_device_hello {
            self.enqueue_device_hello()?;
            return Ok(Some(DeviceNotice::DeviceHelloRequested));
        }
        if let Some(applied) = effect.display {
            return Ok(Some(DeviceNotice::DisplayData {
                data: applied.data,
                accepted: applied.accepted,
            }));
        }
        Ok(None)
    }

    fn enqueue_device_hello(&self) -> Result<(), MockError> {
        let address = self.address().ok_or(MockError::NotReady)?;
        let hello = build_device_hello_packet(DeviceDescriptor {
            device_id: self.device_id,
            device_kind: DeviceKind::UpperPanelDdi,
            firmware_version: Version {
                major: 0,
                minor: 1,
                patch: 0,
            },
            capabilities: Capabilities {
                displays: 0,
                controls: CONTROL_COUNT,
                features: FEATURE_CONTROL_EVENTS,
            },
        });
        let frame = encode_set_frame(address, &hello)
            .map_err(|error| MockError::Protocol(format!("{error:?}")))?;
        self.injector
            .enqueue(frame)
            .map_err(|_| MockError::ChannelUnavailable)
    }
}

fn join_id_from_device_id(device_id: u64) -> u32 {
    let bytes = device_id.to_le_bytes();
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        ^ u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]])
}

fn map_imcp_error(error: ImcpError<FrameChannelError, FrameChannelError>) -> MockError {
    MockError::Protocol(format!("{error:?}"))
}

#[cfg(test)]
pub(crate) fn encode_frame(frame: &Frame) -> Result<Vec<u8>, MockError> {
    let mut bytes = [0u8; MAX_ENCODED_FRAME_SIZE];
    let length = frame
        .encode(&mut bytes)
        .map_err(|error| MockError::Protocol(format!("{error:?}")))?;
    Ok(bytes[..length].to_vec())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use hcp::{
        AppPacketKind, ByteEncoding, ControlEvent, ControlValue, DisplayPayload, DisplayTarget,
        decode_set_packet, encode_data_packet, encode_set_packet,
    };
    use imcp::{
        frame::{Address, FramePayload},
        parser::FrameParser,
    };

    fn device() -> MockDevice<'static> {
        let rx_buffer = Box::leak(Box::new([0u8; 1024]));
        let parser_buffer = Box::leak(Box::new([0u8; 1024]));
        MockDevice::new(DEFAULT_DEVICE_ID, rx_buffer, parser_buffer)
    }

    fn decode_frame(bytes: &[u8]) -> Frame {
        let rx_buffer = Box::leak(Box::new([0u8; 1024]));
        let parser_buffer = Box::leak(Box::new([0u8; 1024]));
        let mut parser = FrameParser::new(rx_buffer, parser_buffer);
        assert!(parser.write_data(bytes).is_ok());
        match parser.next_frame() {
            Some(Ok(frame)) => frame,
            other => panic!("expected frame, got {other:?}"),
        }
    }

    fn master_ack_to(device_address: u8, request: &Frame, sequence: u32) -> Frame {
        Frame::with_seq(
            Address::Unicast(device_address),
            0x01,
            sequence,
            FramePayload::Ack(request.sequence()),
        )
    }

    fn assign_address(device: &mut MockDevice<'_>, address: u8) {
        assert!(device.restart().is_ok());
        let join = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        let FramePayload::Join(join_id) = join.payload() else {
            panic!("expected Join");
        };
        let set_address = Frame::with_seq(
            Address::Unicast(0x00),
            0x01,
            10,
            FramePayload::SetAddress {
                address,
                id: *join_id,
            },
        );
        let notices = device
            .receive_bytes(&encode_frame(&set_address).unwrap())
            .unwrap();
        assert_eq!(notices, vec![DeviceNotice::AddressAssigned(address)]);
    }

    #[test]
    fn parses_interactive_commands_and_rejects_bad_ids() {
        assert_eq!(parse_command("press 0"), Ok(Command::Press(0)));
        assert_eq!(parse_command("tap 39"), Ok(Command::Tap(39)));
        assert!(matches!(
            parse_command("release 40"),
            Err(CommandParseError::InvalidControlId(_))
        ));
        assert_eq!(parse_command("exit"), Ok(Command::Quit));
    }

    #[test]
    fn join_assignment_ack_and_device_hello_follow_protocol() {
        let mut device = device();
        assign_address(&mut device, 0x02);

        let assignment_ack = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        assert_eq!(assignment_ack.to_address(), Address::Unicast(0x01));
        assert_eq!(assignment_ack.from_address(), 0x02);
        assert_eq!(assignment_ack.payload(), &FramePayload::Ack(10));

        let hello_frame = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        let FramePayload::Set(payload) = hello_frame.payload() else {
            panic!("expected DeviceHello Set");
        };
        let hello = decode_set_packet(payload.as_slice()).unwrap();
        let AppPacketKind::DeviceHello(hello) = hello else {
            panic!("expected DeviceHello");
        };
        assert_eq!(hello.device_kind, DeviceKind::UpperPanelDdi);
        assert_eq!(hello.device_id, DEFAULT_DEVICE_ID);
        assert_eq!(hello.capabilities.controls, CONTROL_COUNT);
        assert_eq!(hello.capabilities.displays, 0);
    }

    #[test]
    fn button_events_are_serialized_and_sequenced() {
        let mut device = device();
        assign_address(&mut device, 0x02);
        let _assignment_ack = device.next_wire_frame().unwrap().unwrap();
        let hello = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        let hello_ack = master_ack_to(0x02, &hello, 20);
        assert!(
            device
                .receive_bytes(&encode_frame(&hello_ack).unwrap())
                .is_ok()
        );

        assert!(device.tap(7).is_ok());
        let pressed = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        let FramePayload::Set(payload) = pressed.payload() else {
            panic!("expected pressed Set");
        };
        let AppPacketKind::ControlEvent(event) = decode_set_packet(payload.as_slice()).unwrap()
        else {
            panic!("expected ControlEvent");
        };
        assert_eq!(event.seq, 0);
        assert_eq!(event.control_id, 7);
        assert_eq!(event.event, ControlValue::Button { pressed: true });

        let event_ack = master_ack_to(0x02, &pressed, 21);
        assert!(
            device
                .receive_bytes(&encode_frame(&event_ack).unwrap())
                .is_ok()
        );
        let released = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        let FramePayload::Set(payload) = released.payload() else {
            panic!("expected released Set");
        };
        let AppPacketKind::ControlEvent(event) = decode_set_packet(payload.as_slice()).unwrap()
        else {
            panic!("expected ControlEvent");
        };
        assert_eq!(event.seq, 1);
        assert_eq!(event.event, ControlValue::Button { pressed: false });
    }

    #[test]
    fn release_address_clears_the_device_address_and_acknowledges() {
        let mut device = device();
        assign_address(&mut device, 0x02);
        let _assignment_ack = device.next_wire_frame().unwrap().unwrap();
        let hello = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        let hello_ack = master_ack_to(0x02, &hello, 70);
        device
            .receive_bytes(&encode_frame(&hello_ack).unwrap())
            .unwrap();

        let release = Frame::with_seq(
            Address::Unicast(0x02),
            0x01,
            71,
            FramePayload::ReleaseAddress(0x02),
        );
        assert_eq!(
            device
                .receive_bytes(&encode_frame(&release).unwrap())
                .unwrap(),
            vec![DeviceNotice::AddressReleased(0x02)]
        );
        assert_eq!(device.address(), None);

        let ack = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        assert_eq!(ack.to_address(), Address::Unicast(0x01));
        assert_eq!(ack.from_address(), 0x02);
        assert_eq!(ack.payload(), &FramePayload::Ack(71));
    }

    #[test]
    fn release_discards_queued_application_frames() {
        let mut device = device();
        assign_address(&mut device, 0x02);
        let _assignment_ack = device.next_wire_frame().unwrap().unwrap();
        let hello = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        let hello_ack = master_ack_to(0x02, &hello, 70);
        device
            .receive_bytes(&encode_frame(&hello_ack).unwrap())
            .unwrap();
        assert!(device.press(7).is_ok());

        let release = Frame::with_seq(
            Address::Unicast(0x02),
            0x01,
            71,
            FramePayload::ReleaseAddress(0x02),
        );
        assert_eq!(
            device
                .receive_bytes(&encode_frame(&release).unwrap())
                .unwrap(),
            vec![DeviceNotice::AddressReleased(0x02)]
        );

        let ack = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        assert_eq!(ack.payload(), &FramePayload::Ack(71));
        assert!(
            device.next_wire_frame().unwrap().is_none(),
            "queued button events must not be sent after release"
        );
    }

    #[test]
    fn ping_is_answered_with_pong() {
        let mut device = device();
        assign_address(&mut device, 0x02);
        let _assignment_ack = device.next_wire_frame().unwrap().unwrap();
        let hello = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        let hello_ack = master_ack_to(0x02, &hello, 20);
        assert!(
            device
                .receive_bytes(&encode_frame(&hello_ack).unwrap())
                .is_ok()
        );

        let ping = Frame::with_seq(Address::Unicast(0x02), 0x01, 30, FramePayload::Ping);
        assert!(device.receive_bytes(&encode_frame(&ping).unwrap()).is_ok());
        let pong = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        assert_eq!(pong.to_address(), Address::Unicast(0x01));
        assert_eq!(pong.from_address(), 0x02);
        assert_eq!(pong.payload(), &FramePayload::Pong(30));
    }

    #[test]
    fn display_data_reports_fresh_and_stale_sequences() {
        let mut device = device();
        assign_address(&mut device, 0x02);
        let _assignment_ack = device.next_wire_frame().unwrap().unwrap();
        let _hello = device.next_wire_frame().unwrap().unwrap();

        let display = DisplayData {
            seq: 12,
            target: DisplayTarget::Indicator(3),
            payload: DisplayPayload::Bytes {
                encoding: ByteEncoding::SegmentMap,
                data: [1, 2, 3].into_iter().collect(),
            },
        };
        let payload = encode_data_packet(&display).unwrap();
        let frame = Frame::new(Address::Unicast(0x02), 0x01, FramePayload::Data(payload));
        let wire = encode_frame(&frame).unwrap();

        assert_eq!(
            device.receive_bytes(&wire).unwrap(),
            vec![DeviceNotice::DisplayData {
                data: display.clone(),
                accepted: true,
            }]
        );
        assert_eq!(
            device.receive_bytes(&wire).unwrap(),
            vec![DeviceNotice::DisplayData {
                data: display,
                accepted: false,
            }]
        );
    }

    #[test]
    fn non_master_display_and_hello_do_not_apply() {
        let mut device = device();
        assign_address(&mut device, 0x22);
        let _assignment_ack = device.next_wire_frame().unwrap().unwrap();
        let hello = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        let hello_ack = master_ack_to(0x22, &hello, 20);
        assert!(
            device
                .receive_bytes(&encode_frame(&hello_ack).unwrap())
                .unwrap()
                .is_empty()
        );

        let display = DisplayData {
            seq: 4,
            target: DisplayTarget::Screen(0),
            payload: DisplayPayload::Bytes {
                encoding: ByteEncoding::Utf8Text,
                data: Default::default(),
            },
        };
        let payload = encode_data_packet(&display).unwrap();
        let foreign_display = Frame::new(
            Address::Unicast(0x22),
            0x02,
            FramePayload::Data(payload.clone()),
        );
        assert!(
            device
                .receive_bytes(&encode_frame(&foreign_display).unwrap())
                .unwrap()
                .is_empty()
        );
        assert!(device.next_wire_frame().unwrap().is_none());

        let master_display = Frame::new(Address::Unicast(0x22), 0x01, FramePayload::Data(payload));
        assert_eq!(
            device
                .receive_bytes(&encode_frame(&master_display).unwrap())
                .unwrap(),
            vec![DeviceNotice::DisplayData {
                data: display,
                accepted: true,
            }]
        );

        let request = encode_set_packet(&AppPacketKind::ControlEvent(ControlEvent {
            seq: 1,
            control_id: hcp::CONTROL_ID_REQUEST_DEVICE_HELLO,
            event: ControlValue::RequestDeviceHello,
        }))
        .unwrap();
        let foreign_hello = Frame::with_seq(
            Address::Broadcast,
            0x02,
            40,
            FramePayload::Set(request.clone()),
        );
        assert!(
            device
                .receive_bytes(&encode_frame(&foreign_hello).unwrap())
                .unwrap()
                .is_empty()
        );
        let ack = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        assert_eq!(ack.to_address(), Address::Unicast(0x02));
        assert_eq!(ack.from_address(), 0x22);
        assert_eq!(ack.payload(), &FramePayload::Ack(40));
        assert!(device.next_wire_frame().unwrap().is_none());

        let master_hello =
            Frame::with_seq(Address::Unicast(0x22), 0x01, 42, FramePayload::Set(request));
        assert_eq!(
            device
                .receive_bytes(&encode_frame(&master_hello).unwrap())
                .unwrap(),
            vec![DeviceNotice::DeviceHelloRequested]
        );
        let ack = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        assert_eq!(ack.to_address(), Address::Unicast(0x01));
        assert_eq!(ack.from_address(), 0x22);
        assert_eq!(ack.payload(), &FramePayload::Ack(42));
        let hello = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        assert_eq!(hello.to_address(), Address::Unicast(0x01));
        assert_eq!(hello.from_address(), 0x22);
        assert!(matches!(hello.payload(), FramePayload::Set(_)));
    }

    #[test]
    fn request_device_hello_is_acked_and_replied_to() {
        let mut device = device();
        assign_address(&mut device, 0x02);
        let _assignment_ack = device.next_wire_frame().unwrap().unwrap();
        let hello = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        let hello_ack = master_ack_to(0x02, &hello, 20);
        assert!(
            device
                .receive_bytes(&encode_frame(&hello_ack).unwrap())
                .is_ok()
        );

        let request = encode_set_packet(&AppPacketKind::ControlEvent(ControlEvent {
            seq: 4,
            control_id: hcp::CONTROL_ID_REQUEST_DEVICE_HELLO,
            event: ControlValue::RequestDeviceHello,
        }))
        .unwrap();
        let request = Frame::with_seq(Address::Unicast(0x02), 0x01, 50, FramePayload::Set(request));
        assert_eq!(
            device
                .receive_bytes(&encode_frame(&request).unwrap())
                .unwrap(),
            vec![DeviceNotice::DeviceHelloRequested]
        );

        let ack = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        assert_eq!(ack.to_address(), Address::Unicast(0x01));
        assert_eq!(ack.from_address(), 0x02);
        assert_eq!(ack.payload(), &FramePayload::Ack(50));
        let hello = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        assert!(matches!(hello.payload(), FramePayload::Set(_)));
    }

    #[test]
    fn protocol_responses_fit_when_normal_event_queue_is_full() {
        let mut device = device();
        assign_address(&mut device, 0x02);
        let _assignment_ack = device.next_wire_frame().unwrap().unwrap();
        let hello = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        let hello_ack = master_ack_to(0x02, &hello, 20);
        device
            .receive_bytes(&encode_frame(&hello_ack).unwrap())
            .unwrap();

        for control_id in 0..5 {
            assert!(device.press(control_id).is_ok());
        }
        assert_eq!(
            device.press(5),
            Err(MockError::ChannelUnavailable),
            "normal events must leave two protocol slots available"
        );

        let request = encode_set_packet(&AppPacketKind::ControlEvent(ControlEvent {
            seq: 4,
            control_id: hcp::CONTROL_ID_REQUEST_DEVICE_HELLO,
            event: ControlValue::RequestDeviceHello,
        }))
        .unwrap();
        let request = Frame::with_seq(Address::Broadcast, 0x01, 60, FramePayload::Set(request));
        assert_eq!(
            device
                .receive_bytes(&encode_frame(&request).unwrap())
                .unwrap(),
            vec![DeviceNotice::DeviceHelloRequested]
        );

        // Protocol responses are queued separately and supersede application
        // frames waiting in the normal event queue.
        let request_ack = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        assert_eq!(request_ack.to_address(), Address::Unicast(0x01));
        assert_eq!(request_ack.from_address(), 0x02);
        assert_eq!(request_ack.payload(), &FramePayload::Ack(60));

        for expected_seq in 0u16..5 {
            let event = decode_frame(&device.next_wire_frame().unwrap().unwrap());
            let FramePayload::Set(payload) = event.payload() else {
                panic!("expected button event Set");
            };
            assert!(matches!(
                decode_set_packet(payload.as_slice()),
                Ok(AppPacketKind::ControlEvent(event)) if event.seq == expected_seq
            ));
            let event_ack = master_ack_to(0x02, &event, 21);
            device
                .receive_bytes(&encode_frame(&event_ack).unwrap())
                .unwrap();
        }

        let hello = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        let FramePayload::Set(payload) = hello.payload() else {
            panic!("expected DeviceHello Set");
        };
        assert!(matches!(
            decode_set_packet(payload.as_slice()),
            Ok(AppPacketKind::DeviceHello(hello)) if hello.device_id == DEFAULT_DEVICE_ID
        ));

        let hello_ack = master_ack_to(0x02, &hello, 63);
        device
            .receive_bytes(&encode_frame(&hello_ack).unwrap())
            .unwrap();
        assert!(device.press(5).is_ok());
        let event = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        let FramePayload::Set(payload) = event.payload() else {
            panic!("expected button event Set");
        };
        assert!(matches!(
            decode_set_packet(payload.as_slice()),
            Ok(AppPacketKind::ControlEvent(event)) if event.seq == 5
        ));
    }

    fn establish(device: &mut MockDevice<'_>) {
        assign_address(device, 0x02);
        let _assignment_ack = device.next_wire_frame().unwrap().unwrap();
        let hello = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        let hello_ack = master_ack_to(0x02, &hello, 20);
        device
            .receive_bytes(&encode_frame(&hello_ack).unwrap())
            .unwrap();
    }

    #[test]
    fn receive_bytes_drains_frames_after_unaddressed_frames() {
        let mut device = device();
        establish(&mut device);

        let foreign_ping = Frame::with_seq(Address::Unicast(0x03), 0x01, 40, FramePayload::Ping);
        let own_ping = Frame::with_seq(Address::Unicast(0x02), 0x01, 41, FramePayload::Ping);
        let mut wire = encode_frame(&foreign_ping).unwrap();
        wire.extend(encode_frame(&own_ping).unwrap());

        assert!(device.receive_bytes(&wire).unwrap().is_empty());
        let pong = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        assert_eq!(pong.from_address(), 0x02);
        assert_eq!(pong.to_address(), Address::Unicast(0x01));
        assert_eq!(pong.payload(), &FramePayload::Pong(41));
    }

    #[test]
    fn receive_bytes_reports_every_frame_in_one_buffer() {
        let mut device = device();
        establish(&mut device);

        let first = DisplayData {
            seq: 1,
            target: DisplayTarget::Screen(0),
            payload: DisplayPayload::Bytes {
                encoding: ByteEncoding::Utf8Text,
                data: [0x41].into_iter().collect(),
            },
        };
        let second = DisplayData {
            seq: 2,
            ..first.clone()
        };
        let first_wire = encode_frame(&Frame::new(
            Address::Unicast(0x02),
            0x01,
            FramePayload::Data(encode_data_packet(&first).unwrap()),
        ))
        .unwrap();
        let second_wire = encode_frame(&Frame::new(
            Address::Unicast(0x02),
            0x01,
            FramePayload::Data(encode_data_packet(&second).unwrap()),
        ))
        .unwrap();
        let mut wire = first_wire;
        wire.extend(second_wire);

        assert_eq!(
            device.receive_bytes(&wire).unwrap(),
            vec![
                DeviceNotice::DisplayData {
                    data: first,
                    accepted: true,
                },
                DeviceNotice::DisplayData {
                    data: second,
                    accepted: true,
                },
            ]
        );
    }

    #[test]
    fn receive_bytes_drains_past_a_recoverable_decode_error() {
        let mut device = device();
        establish(&mut device);

        let malformed = Frame::with_seq(Address::Unicast(0x02), 0x01, 39, FramePayload::Ping);
        let mut malformed_wire = encode_frame(&malformed).unwrap();
        malformed_wire[2] ^= 0x01;
        let own_ping = Frame::with_seq(Address::Unicast(0x02), 0x01, 42, FramePayload::Ping);
        let mut with_ping = malformed_wire.clone();
        with_ping.extend(encode_frame(&own_ping).unwrap());

        assert!(device.receive_bytes(&with_ping).is_err());
        let pong = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        assert_eq!(pong.payload(), &FramePayload::Pong(42));

        let display = DisplayData {
            seq: 7,
            target: DisplayTarget::Screen(0),
            payload: DisplayPayload::Bytes {
                encoding: ByteEncoding::Utf8Text,
                data: [0x41].into_iter().collect(),
            },
        };
        let display_frame = Frame::new(
            Address::Unicast(0x02),
            0x01,
            FramePayload::Data(encode_data_packet(&display).unwrap()),
        );
        let mut with_display = malformed_wire;
        with_display.extend(encode_frame(&display_frame).unwrap());

        assert_eq!(
            device.receive_bytes(&with_display).unwrap(),
            vec![DeviceNotice::DisplayData {
                data: display,
                accepted: true,
            }],
            "valid frames after a recoverable decode error must still produce notices"
        );
    }

    #[test]
    fn protocol_backpressure_drains_four_frames_without_losing_responses() {
        let mut device = device();
        establish(&mut device);

        let frames = [
            Frame::with_seq(Address::Unicast(0x02), 0x01, 10, FramePayload::Ping),
            Frame::with_seq(
                Address::Unicast(0x02),
                0x01,
                11,
                FramePayload::Set([0xAA].into_iter().collect()),
            ),
            Frame::with_seq(Address::Unicast(0x02), 0x01, 12, FramePayload::Ping),
            Frame::with_seq(
                Address::Unicast(0x02),
                0x01,
                13,
                FramePayload::Set([0xBB].into_iter().collect()),
            ),
        ];
        let mut wire = Vec::new();
        for frame in &frames {
            wire.extend(encode_frame(frame).unwrap());
        }

        assert!(device.receive_bytes(&wire).unwrap().is_empty());
        assert!(device.has_buffered_frames());

        let mut responses = Vec::new();
        for _ in 0..16 {
            if device.has_buffered_frames() {
                assert!(device.drain_buffered_frames().unwrap().is_empty());
            }
            let Some(bytes) = device.next_wire_frame().unwrap() else {
                if !device.has_buffered_frames() {
                    break;
                }
                continue;
            };
            let frame = decode_frame(&bytes);
            match frame.payload() {
                FramePayload::Pong(sequence) => responses.push(("pong", *sequence)),
                FramePayload::Ack(sequence) => responses.push(("ack", *sequence)),
                other => panic!("unexpected response: {other:?}"),
            }
            if !device.has_buffered_frames() && responses.len() == frames.len() {
                break;
            }
        }

        assert_eq!(
            responses,
            vec![("pong", 10), ("ack", 11), ("pong", 12), ("ack", 13)]
        );
        assert!(!device.has_buffered_frames());
        assert!(device.next_wire_frame().unwrap().is_none());
    }

    #[test]
    fn pending_set_retry_yields_to_urgent_pong_response() {
        let mut device = device();
        establish(&mut device);

        assert!(device.press(7).is_ok());
        let first_set = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        let FramePayload::Set(payload) = first_set.payload() else {
            panic!("expected button event Set");
        };
        assert!(matches!(
            decode_set_packet(payload.as_slice()),
            Ok(AppPacketKind::ControlEvent(event)) if event.control_id == 7 && event.seq == 0
        ));

        let ping = Frame::with_seq(Address::Unicast(0x02), 0x01, 30, FramePayload::Ping);
        assert!(device.receive_bytes(&encode_frame(&ping).unwrap()).is_ok());

        let pong = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        assert_eq!(pong.to_address(), Address::Unicast(0x01));
        assert_eq!(pong.from_address(), 0x02);
        assert_eq!(pong.payload(), &FramePayload::Pong(30));

        let retry = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        assert_eq!(retry.payload(), first_set.payload());
        assert_eq!(retry.sequence(), first_set.sequence());
    }

    #[test]
    fn restart_clears_queues_and_rejoins_after_reconnect() {
        let mut device = device();
        establish(&mut device);
        assert!(device.press(3).is_ok());
        let ping = Frame::with_seq(Address::Unicast(0x02), 0x01, 31, FramePayload::Ping);
        assert!(device.receive_bytes(&encode_frame(&ping).unwrap()).is_ok());

        assert!(device.restart().is_ok());
        assert_eq!(device.address(), None);
        assert_eq!(device.pressed_controls().count(), 0);
        assert!(!device.has_buffered_frames());

        let join = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        assert_eq!(join.from_address(), 0x00);
        assert_eq!(join.to_address(), Address::Unicast(0x01));
        let FramePayload::Join(join_id) = join.payload() else {
            panic!("expected Join after restart");
        };
        assert_eq!(*join_id, super::join_id_from_device_id(DEFAULT_DEVICE_ID));

        let new_address = 0x05;
        let set_address = Frame::with_seq(
            Address::Unicast(0x00),
            0x01,
            10,
            FramePayload::SetAddress {
                address: new_address,
                id: *join_id,
            },
        );
        assert_eq!(
            device
                .receive_bytes(&encode_frame(&set_address).unwrap())
                .unwrap(),
            vec![DeviceNotice::AddressAssigned(new_address)]
        );

        let assignment_ack = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        assert_eq!(assignment_ack.from_address(), new_address);
        assert_eq!(assignment_ack.to_address(), Address::Unicast(0x01));
        assert_eq!(assignment_ack.payload(), &FramePayload::Ack(10));

        let hello = decode_frame(&device.next_wire_frame().unwrap().unwrap());
        assert_eq!(hello.from_address(), new_address);
        assert_eq!(hello.to_address(), Address::Unicast(0x01));
        let FramePayload::Set(payload) = hello.payload() else {
            panic!("expected DeviceHello Set after reconnect");
        };
        assert!(matches!(
            decode_set_packet(payload.as_slice()),
            Ok(AppPacketKind::DeviceHello(hello)) if hello.device_id == DEFAULT_DEVICE_ID
        ));
        let hello_ack = master_ack_to(new_address, &hello, 20);
        assert!(
            device
                .receive_bytes(&encode_frame(&hello_ack).unwrap())
                .unwrap()
                .is_empty()
        );

        assert!(
            device.next_wire_frame().unwrap().is_none(),
            "old ControlEvent from before restart must not be emitted after reconnect"
        );
    }
}
