#![cfg_attr(not(test), no_std)]

use heapless::{String, Vec};
use serde::{Deserialize, Serialize};

pub const APP_PROTOCOL_VERSION: u8 = 2;
pub const MAX_PAYLOAD_SIZE: usize = 128;
pub const MAX_TEXT_LEN: usize = MAX_PAYLOAD_SIZE;
pub const MAX_BINARY_LEN: usize = MAX_PAYLOAD_SIZE;
pub const CONTROL_ID_REQUEST_DEVICE_HELLO: u16 = 0xFF00;

/// Envelope (version + kind: 2), seq (2), target (max 3), payload tag (1),
/// content tag and length (2) = 10 bytes.
const DISPLAY_DATA_MAX_OVERHEAD: usize = 10;
/// Largest `DisplayPayload::Text` content that fits in `MAX_PAYLOAD_SIZE` for
/// every `DisplayTarget`.
pub const MAX_DISPLAY_TEXT_BYTES: usize = MAX_PAYLOAD_SIZE - DISPLAY_DATA_MAX_OVERHEAD;
/// Largest `DisplayPayload::Bytes` content that fits in `MAX_PAYLOAD_SIZE` for
/// every `DisplayTarget`.
pub const MAX_DISPLAY_BINARY_BYTES: usize = MAX_PAYLOAD_SIZE - DISPLAY_DATA_MAX_OVERHEAD;
const _: () = assert!(MAX_DISPLAY_TEXT_BYTES + DISPLAY_DATA_MAX_OVERHEAD <= MAX_PAYLOAD_SIZE);
const _: () = assert!(MAX_DISPLAY_BINARY_BYTES + DISPLAY_DATA_MAX_OVERHEAD <= MAX_PAYLOAD_SIZE);
const _: () = assert!(MAX_DISPLAY_TEXT_BYTES <= MAX_TEXT_LEN);
const _: () = assert!(MAX_DISPLAY_BINARY_BYTES <= MAX_BINARY_LEN);
const _: () = assert!(MAX_DISPLAY_TEXT_BYTES <= u8::MAX as usize);
const _: () = assert!(MAX_DISPLAY_BINARY_BYTES <= u8::MAX as usize);

const KIND_DISPLAY_DATA: u8 = 0x01;
const KIND_DEVICE_HELLO: u8 = 0x02;
const KIND_CONTROL_EVENT: u8 = 0x03;

const TARGET_SCREEN: u8 = 0x01;
const TARGET_INDICATOR: u8 = 0x02;

const PAYLOAD_TEXT: u8 = 0x01;
const PAYLOAD_BYTES: u8 = 0x02;

const TEXT_FORMAT_PLAIN: u8 = 0x01;

const ENCODING_MONO_BITMAP_1BPP: u8 = 0x01;
const ENCODING_SEGMENT_MAP: u8 = 0x02;
const ENCODING_UTF8_TEXT: u8 = 0x03;

const VALUE_BUTTON: u8 = 0x01;
const VALUE_ENCODER_DELTA: u8 = 0x02;
const VALUE_ABSOLUTE: u8 = 0x03;
const VALUE_TOGGLE: u8 = 0x04;
const VALUE_REQUEST_DEVICE_HELLO: u8 = 0x05;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
pub enum AppPacketError {
    BufferTooSmall,
    Serialize,
    Deserialize,
    UnsupportedVersion(u8),
    InvalidDataPacketKind,
    InvalidSetPacketKind,
    TrailingBytes,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct AppPacket {
    pub version: u8,
    pub kind: AppPacketKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
pub enum AppPacketKind {
    DisplayData(DisplayData),
    DeviceHello(DeviceHello),
    ControlEvent(ControlEvent),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct DisplayData {
    pub seq: u16,
    pub target: DisplayTarget,
    pub payload: DisplayPayload,
}

impl DisplayData {
    pub fn supersedes(&self, previous_seq: u16) -> bool {
        self.seq != previous_seq && self.seq.wrapping_sub(previous_seq) < 0x8000
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
pub enum DisplayTarget {
    Screen(u8),
    Indicator(u16),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
pub enum DisplayPayload {
    Text {
        format: TextFormat,
        content: String<MAX_TEXT_LEN>,
    },
    Bytes {
        encoding: ByteEncoding,
        data: Vec<u8, MAX_BINARY_LEN>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
pub enum TextFormat {
    Plain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
pub enum ByteEncoding {
    MonoBitmap1bpp,
    SegmentMap,
    Utf8Text,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct DeviceHello {
    pub device_id: u64,
    pub device_kind: DeviceKind,
    pub protocol_version: u8,
    pub firmware_version: Version,
    pub capabilities: Capabilities,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
pub enum DeviceKind {
    UpperPanelDdi,
    ButtonPanel,
    ImcpHub,
    Unknown(u16),
}

impl DeviceKind {
    pub const fn to_wire_id(self) -> u16 {
        match self {
            Self::UpperPanelDdi => 0x0000,
            Self::ButtonPanel => 0x0001,
            Self::ImcpHub => 0x0002,
            Self::Unknown(id) => id,
        }
    }

    /// Wire ID for encoding, rejecting reserved IDs hidden in `Unknown`.
    pub const fn try_to_wire_id(self) -> Result<u16, AppPacketError> {
        match self {
            Self::Unknown(id) if id <= 0x0002 => Err(AppPacketError::Serialize),
            other => Ok(other.to_wire_id()),
        }
    }

    pub const fn from_wire_id(id: u16) -> Self {
        match id {
            0x0000 => Self::UpperPanelDdi,
            0x0001 => Self::ButtonPanel,
            0x0002 => Self::ImcpHub,
            other => Self::Unknown(other),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Version {
    pub major: u8,
    pub minor: u8,
    pub patch: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Capabilities {
    pub displays: u8,
    pub controls: u16,
    pub features: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ControlEvent {
    pub seq: u16,
    pub control_id: u16,
    pub event: ControlValue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
pub enum ControlValue {
    Button { pressed: bool },
    EncoderDelta { steps: i8 },
    Absolute { value: i16 },
    Toggle { state: bool },
    RequestDeviceHello,
}

pub fn encode_data_packet(
    display: &DisplayData,
) -> Result<Vec<u8, MAX_PAYLOAD_SIZE>, AppPacketError> {
    let mut encoder = Encoder::new();
    encoder.byte(APP_PROTOCOL_VERSION)?;
    encoder.byte(KIND_DISPLAY_DATA)?;
    encode_display_data(&mut encoder, display)?;
    Ok(encoder.finish())
}

pub fn encode_set_packet(
    kind: &AppPacketKind,
) -> Result<Vec<u8, MAX_PAYLOAD_SIZE>, AppPacketError> {
    let mut encoder = Encoder::new();
    encoder.byte(APP_PROTOCOL_VERSION)?;
    match kind {
        AppPacketKind::DisplayData(_) => return Err(AppPacketError::InvalidSetPacketKind),
        AppPacketKind::DeviceHello(hello) => {
            encoder.byte(KIND_DEVICE_HELLO)?;
            encode_device_hello(&mut encoder, hello)?;
        }
        AppPacketKind::ControlEvent(event) => {
            encoder.byte(KIND_CONTROL_EVENT)?;
            encode_control_event(&mut encoder, event)?;
        }
    }
    Ok(encoder.finish())
}

pub fn decode_app_packet(bytes: &[u8]) -> Result<AppPacket, AppPacketError> {
    if bytes.is_empty() {
        return Err(AppPacketError::Deserialize);
    }
    if bytes.len() > MAX_PAYLOAD_SIZE {
        return Err(AppPacketError::Deserialize);
    }
    let version = bytes[0];
    if version != APP_PROTOCOL_VERSION {
        return Err(AppPacketError::UnsupportedVersion(version));
    }

    let mut decoder = Decoder::new(&bytes[1..]);
    let kind = match decoder.byte()? {
        KIND_DISPLAY_DATA => AppPacketKind::DisplayData(decode_display_data(&mut decoder)?),
        KIND_DEVICE_HELLO => AppPacketKind::DeviceHello(decode_device_hello(&mut decoder)?),
        KIND_CONTROL_EVENT => AppPacketKind::ControlEvent(decode_control_event(&mut decoder)?),
        _ => return Err(AppPacketError::Deserialize),
    };
    decoder.finish()?;
    Ok(AppPacket { version, kind })
}

pub fn decode_data_packet(bytes: &[u8]) -> Result<DisplayData, AppPacketError> {
    match decode_app_packet(bytes)?.kind {
        AppPacketKind::DisplayData(data) => Ok(data),
        _ => Err(AppPacketError::InvalidDataPacketKind),
    }
}

pub fn decode_set_packet(bytes: &[u8]) -> Result<AppPacketKind, AppPacketError> {
    let packet = decode_app_packet(bytes)?;
    if matches!(packet.kind, AppPacketKind::DisplayData(_)) {
        return Err(AppPacketError::InvalidSetPacketKind);
    }
    Ok(packet.kind)
}

struct Encoder {
    bytes: Vec<u8, MAX_PAYLOAD_SIZE>,
}

impl Encoder {
    fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    fn finish(self) -> Vec<u8, MAX_PAYLOAD_SIZE> {
        self.bytes
    }

    fn byte(&mut self, byte: u8) -> Result<(), AppPacketError> {
        self.bytes
            .push(byte)
            .map_err(|_| AppPacketError::BufferTooSmall)
    }

    fn slice(&mut self, bytes: &[u8]) -> Result<(), AppPacketError> {
        self.bytes
            .extend_from_slice(bytes)
            .map_err(|_| AppPacketError::BufferTooSmall)
    }

    fn u16_le(&mut self, value: u16) -> Result<(), AppPacketError> {
        self.slice(&value.to_le_bytes())
    }

    fn u32_le(&mut self, value: u32) -> Result<(), AppPacketError> {
        self.slice(&value.to_le_bytes())
    }

    fn u64_le(&mut self, value: u64) -> Result<(), AppPacketError> {
        self.slice(&value.to_le_bytes())
    }
}

fn encode_bool(encoder: &mut Encoder, value: bool) -> Result<(), AppPacketError> {
    encoder.byte(u8::from(value))
}

fn encode_display_data(encoder: &mut Encoder, display: &DisplayData) -> Result<(), AppPacketError> {
    encoder.u16_le(display.seq)?;
    match &display.target {
        DisplayTarget::Screen(screen) => {
            encoder.byte(TARGET_SCREEN)?;
            encoder.byte(*screen)?;
        }
        DisplayTarget::Indicator(indicator) => {
            encoder.byte(TARGET_INDICATOR)?;
            encoder.u16_le(*indicator)?;
        }
    }
    match &display.payload {
        DisplayPayload::Text { format, content } => {
            encoder.byte(PAYLOAD_TEXT)?;
            match format {
                TextFormat::Plain => encoder.byte(TEXT_FORMAT_PLAIN)?,
            }
            let bytes = content.as_bytes();
            let len = encode_content_len(bytes.len(), MAX_DISPLAY_TEXT_BYTES)?;
            encoder.byte(len)?;
            encoder.slice(bytes)?;
        }
        DisplayPayload::Bytes { encoding, data } => {
            encoder.byte(PAYLOAD_BYTES)?;
            match encoding {
                ByteEncoding::MonoBitmap1bpp => encoder.byte(ENCODING_MONO_BITMAP_1BPP)?,
                ByteEncoding::SegmentMap => encoder.byte(ENCODING_SEGMENT_MAP)?,
                ByteEncoding::Utf8Text => encoder.byte(ENCODING_UTF8_TEXT)?,
            }
            let bytes = data.as_slice();
            let len = encode_content_len(bytes.len(), MAX_DISPLAY_BINARY_BYTES)?;
            encoder.byte(len)?;
            encoder.slice(bytes)?;
        }
    }
    Ok(())
}

fn encode_content_len(len: usize, max: usize) -> Result<u8, AppPacketError> {
    if len > max {
        return Err(AppPacketError::BufferTooSmall);
    }
    u8::try_from(len).map_err(|_| AppPacketError::BufferTooSmall)
}

fn encode_device_hello(encoder: &mut Encoder, hello: &DeviceHello) -> Result<(), AppPacketError> {
    if hello.protocol_version != APP_PROTOCOL_VERSION {
        return Err(AppPacketError::UnsupportedVersion(hello.protocol_version));
    }
    encoder.u64_le(hello.device_id)?;
    encoder.u16_le(hello.device_kind.try_to_wire_id()?)?;
    encoder.byte(hello.protocol_version)?;
    encoder.byte(hello.firmware_version.major)?;
    encoder.byte(hello.firmware_version.minor)?;
    encoder.byte(hello.firmware_version.patch)?;
    encoder.byte(hello.capabilities.displays)?;
    encoder.u16_le(hello.capabilities.controls)?;
    encoder.u32_le(hello.capabilities.features)?;
    Ok(())
}

fn encode_control_event(encoder: &mut Encoder, event: &ControlEvent) -> Result<(), AppPacketError> {
    encoder.u16_le(event.seq)?;
    encoder.u16_le(event.control_id)?;
    match &event.event {
        ControlValue::Button { pressed } => {
            encoder.byte(VALUE_BUTTON)?;
            encode_bool(encoder, *pressed)?;
        }
        ControlValue::EncoderDelta { steps } => {
            encoder.byte(VALUE_ENCODER_DELTA)?;
            encoder.slice(&steps.to_le_bytes())?;
        }
        ControlValue::Absolute { value } => {
            encoder.byte(VALUE_ABSOLUTE)?;
            encoder.slice(&value.to_le_bytes())?;
        }
        ControlValue::Toggle { state } => {
            encoder.byte(VALUE_TOGGLE)?;
            encode_bool(encoder, *state)?;
        }
        ControlValue::RequestDeviceHello => {
            encoder.byte(VALUE_REQUEST_DEVICE_HELLO)?;
        }
    }
    Ok(())
}

struct Decoder<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Decoder<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn finish(self) -> Result<(), AppPacketError> {
        if self.offset == self.bytes.len() {
            Ok(())
        } else {
            Err(AppPacketError::TrailingBytes)
        }
    }

    fn byte(&mut self) -> Result<u8, AppPacketError> {
        let byte = *self
            .bytes
            .get(self.offset)
            .ok_or(AppPacketError::Deserialize)?;
        self.offset += 1;
        Ok(byte)
    }

    fn slice(&mut self, len: usize) -> Result<&'a [u8], AppPacketError> {
        let end = self
            .offset
            .checked_add(len)
            .ok_or(AppPacketError::Deserialize)?;
        let slice = self
            .bytes
            .get(self.offset..end)
            .ok_or(AppPacketError::Deserialize)?;
        self.offset = end;
        Ok(slice)
    }

    fn u16_le(&mut self) -> Result<u16, AppPacketError> {
        let bytes = self.slice(2)?;
        let array = [bytes[0], bytes[1]];
        Ok(u16::from_le_bytes(array))
    }

    fn u32_le(&mut self) -> Result<u32, AppPacketError> {
        let bytes = self.slice(4)?;
        let array = [bytes[0], bytes[1], bytes[2], bytes[3]];
        Ok(u32::from_le_bytes(array))
    }

    fn u64_le(&mut self) -> Result<u64, AppPacketError> {
        let bytes = self.slice(8)?;
        let array = [
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ];
        Ok(u64::from_le_bytes(array))
    }

    fn bool(&mut self) -> Result<bool, AppPacketError> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(AppPacketError::Deserialize),
        }
    }
}

fn decode_display_data(decoder: &mut Decoder<'_>) -> Result<DisplayData, AppPacketError> {
    let seq = decoder.u16_le()?;
    let target = match decoder.byte()? {
        TARGET_SCREEN => DisplayTarget::Screen(decoder.byte()?),
        TARGET_INDICATOR => DisplayTarget::Indicator(decoder.u16_le()?),
        _ => return Err(AppPacketError::Deserialize),
    };
    let payload = match decoder.byte()? {
        PAYLOAD_TEXT => {
            let format = match decoder.byte()? {
                TEXT_FORMAT_PLAIN => TextFormat::Plain,
                _ => return Err(AppPacketError::Deserialize),
            };
            let len = usize::from(decoder.byte()?);
            if len > MAX_DISPLAY_TEXT_BYTES {
                return Err(AppPacketError::Deserialize);
            }
            let bytes = decoder.slice(len)?;
            let text = core::str::from_utf8(bytes).map_err(|_| AppPacketError::Deserialize)?;
            let content = String::try_from(text).map_err(|_| AppPacketError::Deserialize)?;
            DisplayPayload::Text { format, content }
        }
        PAYLOAD_BYTES => {
            let encoding = match decoder.byte()? {
                ENCODING_MONO_BITMAP_1BPP => ByteEncoding::MonoBitmap1bpp,
                ENCODING_SEGMENT_MAP => ByteEncoding::SegmentMap,
                ENCODING_UTF8_TEXT => ByteEncoding::Utf8Text,
                _ => return Err(AppPacketError::Deserialize),
            };
            let len = usize::from(decoder.byte()?);
            if len > MAX_DISPLAY_BINARY_BYTES {
                return Err(AppPacketError::Deserialize);
            }
            let bytes = decoder.slice(len)?;
            let data = Vec::from_slice(bytes).map_err(|_| AppPacketError::Deserialize)?;
            DisplayPayload::Bytes { encoding, data }
        }
        _ => return Err(AppPacketError::Deserialize),
    };
    Ok(DisplayData {
        seq,
        target,
        payload,
    })
}

fn decode_device_hello(decoder: &mut Decoder<'_>) -> Result<DeviceHello, AppPacketError> {
    let device_id = decoder.u64_le()?;
    let device_kind = DeviceKind::from_wire_id(decoder.u16_le()?);
    let protocol_version = decoder.byte()?;
    if protocol_version != APP_PROTOCOL_VERSION {
        return Err(AppPacketError::UnsupportedVersion(protocol_version));
    }
    let firmware_version = Version {
        major: decoder.byte()?,
        minor: decoder.byte()?,
        patch: decoder.byte()?,
    };
    let capabilities = Capabilities {
        displays: decoder.byte()?,
        controls: decoder.u16_le()?,
        features: decoder.u32_le()?,
    };
    Ok(DeviceHello {
        device_id,
        device_kind,
        protocol_version,
        firmware_version,
        capabilities,
    })
}

fn decode_control_event(decoder: &mut Decoder<'_>) -> Result<ControlEvent, AppPacketError> {
    let seq = decoder.u16_le()?;
    let control_id = decoder.u16_le()?;
    let event = match decoder.byte()? {
        VALUE_BUTTON => ControlValue::Button {
            pressed: decoder.bool()?,
        },
        VALUE_ENCODER_DELTA => {
            let bytes = decoder.slice(1)?;
            ControlValue::EncoderDelta {
                steps: i8::from_le_bytes([bytes[0]]),
            }
        }
        VALUE_ABSOLUTE => {
            let bytes = decoder.slice(2)?;
            ControlValue::Absolute {
                value: i16::from_le_bytes([bytes[0], bytes[1]]),
            }
        }
        VALUE_TOGGLE => ControlValue::Toggle {
            state: decoder.bool()?,
        },
        VALUE_REQUEST_DEVICE_HELLO => ControlValue::RequestDeviceHello,
        _ => return Err(AppPacketError::Deserialize),
    };
    Ok(ControlEvent {
        seq,
        control_id,
        event,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn text_display(seq: u16, target: DisplayTarget, content: &str) -> DisplayData {
        DisplayData {
            seq,
            target,
            payload: DisplayPayload::Text {
                format: TextFormat::Plain,
                content: String::try_from(content).unwrap(),
            },
        }
    }

    fn bytes_display(seq: u16, target: DisplayTarget, data: &[u8]) -> DisplayData {
        DisplayData {
            seq,
            target,
            payload: DisplayPayload::Bytes {
                encoding: ByteEncoding::MonoBitmap1bpp,
                data: Vec::from_slice(data).unwrap(),
            },
        }
    }

    #[test]
    fn display_data_roundtrip_works() {
        let payload = DisplayData {
            seq: 42,
            target: DisplayTarget::Screen(1),
            payload: DisplayPayload::Bytes {
                encoding: ByteEncoding::MonoBitmap1bpp,
                data: Vec::from_slice(&[0xAA, 0x55, 0xF0]).unwrap(),
            },
        };

        let encoded = encode_data_packet(&payload).unwrap();
        let decoded = decode_data_packet(&encoded).unwrap();

        assert_eq!(decoded, payload);
    }

    #[test]
    fn set_device_hello_roundtrip_works() {
        let packet = AppPacketKind::DeviceHello(DeviceHello {
            device_id: 0x0123_4567_89AB_CDEF,
            device_kind: DeviceKind::UpperPanelDdi,
            protocol_version: APP_PROTOCOL_VERSION,
            firmware_version: Version {
                major: 0,
                minor: 1,
                patch: 0,
            },
            capabilities: Capabilities {
                displays: 2,
                controls: 20,
                features: 0x03,
            },
        });

        let encoded = encode_set_packet(&packet).unwrap();
        let decoded = decode_set_packet(&encoded).unwrap();

        assert_eq!(decoded, packet);
    }

    #[test]
    fn set_imcp_hub_device_hello_roundtrip_works() {
        let packet = AppPacketKind::DeviceHello(DeviceHello {
            device_id: 0x0BAD_F00D_CAFE_BEEF,
            device_kind: DeviceKind::ImcpHub,
            protocol_version: APP_PROTOCOL_VERSION,
            firmware_version: Version {
                major: 1,
                minor: 2,
                patch: 3,
            },
            capabilities: Capabilities {
                displays: 0,
                controls: 1,
                features: 0x01,
            },
        });

        let encoded = encode_set_packet(&packet).unwrap();
        let decoded = decode_set_packet(&encoded).unwrap();

        assert_eq!(decoded, packet);
    }

    #[test]
    fn set_control_event_roundtrip_works() {
        let button = AppPacketKind::ControlEvent(ControlEvent {
            seq: 7,
            control_id: 12,
            event: ControlValue::Button { pressed: true },
        });
        let encoded = encode_set_packet(&button).unwrap();
        let decoded = decode_set_packet(&encoded).unwrap();
        assert_eq!(decoded, button);

        let encoder = AppPacketKind::ControlEvent(ControlEvent {
            seq: 8,
            control_id: 14,
            event: ControlValue::EncoderDelta { steps: -2 },
        });
        let encoded = encode_set_packet(&encoder).unwrap();
        let decoded = decode_set_packet(&encoded).unwrap();
        assert_eq!(decoded, encoder);

        let absolute = AppPacketKind::ControlEvent(ControlEvent {
            seq: 9,
            control_id: 15,
            event: ControlValue::Absolute { value: -1234 },
        });
        let encoded = encode_set_packet(&absolute).unwrap();
        let decoded = decode_set_packet(&encoded).unwrap();
        assert_eq!(decoded, absolute);

        let toggle = AppPacketKind::ControlEvent(ControlEvent {
            seq: 10,
            control_id: 16,
            event: ControlValue::Toggle { state: false },
        });
        let encoded = encode_set_packet(&toggle).unwrap();
        let decoded = decode_set_packet(&encoded).unwrap();
        assert_eq!(decoded, toggle);

        let request = AppPacketKind::ControlEvent(ControlEvent {
            seq: 11,
            control_id: CONTROL_ID_REQUEST_DEVICE_HELLO,
            event: ControlValue::RequestDeviceHello,
        });
        let encoded = encode_set_packet(&request).unwrap();
        let decoded = decode_set_packet(&encoded).unwrap();
        assert_eq!(decoded, request);
    }

    #[test]
    fn oversized_payload_is_rejected() {
        let data = Vec::from_slice(&[0xAB; MAX_BINARY_LEN]).unwrap();
        let packet = DisplayData {
            seq: 1,
            target: DisplayTarget::Screen(0),
            payload: DisplayPayload::Bytes {
                encoding: ByteEncoding::MonoBitmap1bpp,
                data,
            },
        };

        let result = encode_data_packet(&packet);
        assert_eq!(result, Err(AppPacketError::BufferTooSmall));
    }

    #[test]
    fn unsupported_version_is_rejected_before_payload_parsing() {
        let packet = AppPacket {
            version: APP_PROTOCOL_VERSION.saturating_add(1),
            kind: AppPacketKind::ControlEvent(ControlEvent {
                seq: 1,
                control_id: 1,
                event: ControlValue::Toggle { state: true },
            }),
        };
        // A valid v2 payload whose envelope version byte is from the future.
        let mut encoded = encode_set_packet(&packet.kind).unwrap();
        encoded[0] = APP_PROTOCOL_VERSION.saturating_add(1);
        assert_eq!(
            decode_app_packet(&encoded),
            Err(AppPacketError::UnsupportedVersion(
                APP_PROTOCOL_VERSION.saturating_add(1)
            ))
        );

        // Unparseable payload must still report the version first.
        assert_eq!(
            decode_app_packet(&[APP_PROTOCOL_VERSION.saturating_add(1), 0xFF, 0xFF]),
            Err(AppPacketError::UnsupportedVersion(
                APP_PROTOCOL_VERSION.saturating_add(1)
            ))
        );
        assert_eq!(
            decode_app_packet(&[APP_PROTOCOL_VERSION.saturating_add(1)]),
            Err(AppPacketError::UnsupportedVersion(
                APP_PROTOCOL_VERSION.saturating_add(1)
            ))
        );
    }

    #[test]
    fn set_packet_cannot_encode_display_data() {
        let result = encode_set_packet(&AppPacketKind::DisplayData(DisplayData {
            seq: 1,
            target: DisplayTarget::Screen(0),
            payload: DisplayPayload::Bytes {
                encoding: ByteEncoding::Utf8Text,
                data: Vec::new(),
            },
        }));

        assert_eq!(result, Err(AppPacketError::InvalidSetPacketKind));
    }

    #[test]
    fn display_sequence_can_reject_older_packets() {
        let newer = DisplayData {
            seq: 10,
            target: DisplayTarget::Screen(0),
            payload: DisplayPayload::Bytes {
                encoding: ByteEncoding::SegmentMap,
                data: Vec::new(),
            },
        };

        assert!(newer.supersedes(9));
        assert!(!newer.supersedes(10));
        assert!(
            !DisplayData {
                seq: 9,
                ..newer.clone()
            }
            .supersedes(10)
        );
    }

    #[test]
    fn fixed_display_text_vector() {
        let display = text_display(0x1234, DisplayTarget::Screen(1), "Hi");
        let encoded = encode_data_packet(&display).unwrap();
        assert_eq!(
            encoded.as_slice(),
            &[
                0x02, 0x01, 0x34, 0x12, 0x01, 0x01, 0x01, 0x01, 0x02, 0x48, 0x69
            ]
        );
        assert_eq!(decode_data_packet(&encoded).unwrap(), display);
    }

    #[test]
    fn fixed_display_bytes_vector() {
        let display = bytes_display(1, DisplayTarget::Indicator(0x0102), &[0xAA, 0x55, 0xF0]);
        let encoded = encode_data_packet(&display).unwrap();
        assert_eq!(
            encoded.as_slice(),
            &[
                0x02, 0x01, 0x01, 0x00, 0x02, 0x02, 0x01, 0x02, 0x01, 0x03, 0xAA, 0x55, 0xF0
            ]
        );
        assert_eq!(decode_data_packet(&encoded).unwrap(), display);
    }

    #[test]
    fn fixed_device_hello_vector() {
        let hello = AppPacketKind::DeviceHello(DeviceHello {
            device_id: 0x0123_4567_89AB_CDEF,
            device_kind: DeviceKind::ButtonPanel,
            protocol_version: APP_PROTOCOL_VERSION,
            firmware_version: Version {
                major: 1,
                minor: 2,
                patch: 3,
            },
            capabilities: Capabilities {
                displays: 2,
                controls: 20,
                features: 3,
            },
        });
        let encoded = encode_set_packet(&hello).unwrap();
        assert_eq!(
            encoded.as_slice(),
            &[
                0x02, 0x02, 0xEF, 0xCD, 0xAB, 0x89, 0x67, 0x45, 0x23, 0x01, 0x01, 0x00, 0x02, 0x01,
                0x02, 0x03, 0x02, 0x14, 0x00, 0x03, 0x00, 0x00, 0x00
            ]
        );
        assert_eq!(decode_set_packet(&encoded).unwrap(), hello);
    }

    #[test]
    fn fixed_control_event_vectors() {
        let button = AppPacketKind::ControlEvent(ControlEvent {
            seq: 7,
            control_id: 12,
            event: ControlValue::Button { pressed: true },
        });
        let encoded = encode_set_packet(&button).unwrap();
        assert_eq!(
            encoded.as_slice(),
            &[0x02, 0x03, 0x07, 0x00, 0x0C, 0x00, 0x01, 0x01]
        );
        assert_eq!(decode_set_packet(&encoded).unwrap(), button);

        let encoder = AppPacketKind::ControlEvent(ControlEvent {
            seq: 8,
            control_id: 14,
            event: ControlValue::EncoderDelta { steps: -2 },
        });
        let encoded = encode_set_packet(&encoder).unwrap();
        assert_eq!(
            encoded.as_slice(),
            &[0x02, 0x03, 0x08, 0x00, 0x0E, 0x00, 0x02, 0xFE]
        );
        assert_eq!(decode_set_packet(&encoded).unwrap(), encoder);

        let request = AppPacketKind::ControlEvent(ControlEvent {
            seq: 9,
            control_id: CONTROL_ID_REQUEST_DEVICE_HELLO,
            event: ControlValue::RequestDeviceHello,
        });
        let encoded = encode_set_packet(&request).unwrap();
        assert_eq!(
            encoded.as_slice(),
            &[0x02, 0x03, 0x09, 0x00, 0x00, 0xFF, 0x05]
        );
        assert_eq!(decode_set_packet(&encoded).unwrap(), request);
    }

    #[test]
    fn empty_and_truncated_packets_are_rejected() {
        assert_eq!(decode_app_packet(&[]), Err(AppPacketError::Deserialize));

        let encoded = encode_data_packet(&text_display(1, DisplayTarget::Screen(0), "Hi")).unwrap();
        for len in 0..encoded.len() {
            assert_eq!(
                decode_app_packet(&encoded[..len]),
                Err(AppPacketError::Deserialize),
                "prefix of {len} bytes must be rejected"
            );
        }
    }

    #[test]
    fn encoded_payload_length_boundaries_are_enforced() {
        let max_text = "a".repeat(MAX_DISPLAY_TEXT_BYTES);
        let text = text_display(1, DisplayTarget::Indicator(0xFFFF), &max_text);
        let encoded = encode_data_packet(&text).unwrap();
        assert_eq!(encoded.len(), MAX_PAYLOAD_SIZE);
        assert_eq!(decode_data_packet(&encoded).unwrap(), text);

        let max_bytes = [0x5A; MAX_DISPLAY_BINARY_BYTES];
        let bytes = bytes_display(1, DisplayTarget::Indicator(0xFFFF), &max_bytes);
        let encoded = encode_data_packet(&bytes).unwrap();
        assert_eq!(encoded.len(), MAX_PAYLOAD_SIZE);
        assert_eq!(decode_data_packet(&encoded).unwrap(), bytes);

        let under_max = text_display(
            1,
            DisplayTarget::Indicator(0xFFFF),
            &"a".repeat(MAX_DISPLAY_TEXT_BYTES - 1),
        );
        assert_eq!(
            encode_data_packet(&under_max).unwrap().len(),
            MAX_PAYLOAD_SIZE - 1
        );

        let too_long_text = text_display(
            1,
            DisplayTarget::Screen(0),
            &"a".repeat(MAX_DISPLAY_TEXT_BYTES + 1),
        );
        assert_eq!(
            encode_data_packet(&too_long_text),
            Err(AppPacketError::BufferTooSmall)
        );

        let too_long_bytes = bytes_display(
            1,
            DisplayTarget::Screen(0),
            &[0x11; MAX_DISPLAY_BINARY_BYTES + 1],
        );
        assert_eq!(
            encode_data_packet(&too_long_bytes),
            Err(AppPacketError::BufferTooSmall)
        );

        let mut over_limit = [0u8; MAX_PAYLOAD_SIZE + 1];
        over_limit[..encoded.len()].copy_from_slice(&encoded);
        assert_eq!(
            decode_app_packet(&over_limit),
            Err(AppPacketError::Deserialize)
        );

        assert_eq!(
            decode_app_packet(&[0u8; MAX_PAYLOAD_SIZE + 1]),
            Err(AppPacketError::Deserialize)
        );
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let mut encoded =
            encode_data_packet(&text_display(1, DisplayTarget::Screen(0), "ok")).unwrap();
        encoded.push(0x00).unwrap();
        assert_eq!(
            decode_app_packet(&encoded),
            Err(AppPacketError::TrailingBytes)
        );

        let mut encoded = encode_set_packet(&AppPacketKind::DeviceHello(DeviceHello {
            device_id: 1,
            device_kind: DeviceKind::UpperPanelDdi,
            protocol_version: APP_PROTOCOL_VERSION,
            firmware_version: Version {
                major: 0,
                minor: 1,
                patch: 0,
            },
            capabilities: Capabilities {
                displays: 0,
                controls: 1,
                features: 0,
            },
        }))
        .unwrap();
        encoded.push(0xFF).unwrap();
        assert_eq!(
            decode_set_packet(&encoded),
            Err(AppPacketError::TrailingBytes)
        );
    }

    #[test]
    fn device_kind_unknown_ids_roundtrip_losslessly() {
        let hello = AppPacketKind::DeviceHello(DeviceHello {
            device_id: 0x1111_2222_3333_4444,
            device_kind: DeviceKind::Unknown(0x1234),
            protocol_version: APP_PROTOCOL_VERSION,
            firmware_version: Version {
                major: 0,
                minor: 1,
                patch: 0,
            },
            capabilities: Capabilities {
                displays: 0,
                controls: 0,
                features: 0,
            },
        });
        let encoded = encode_set_packet(&hello).unwrap();
        assert_eq!(decode_set_packet(&encoded).unwrap(), hello);

        assert_eq!(DeviceKind::UpperPanelDdi.to_wire_id(), 0x0000);
        assert_eq!(DeviceKind::ButtonPanel.to_wire_id(), 0x0001);
        assert_eq!(DeviceKind::ImcpHub.to_wire_id(), 0x0002);
        assert_eq!(DeviceKind::Unknown(0x1234).to_wire_id(), 0x1234);
        assert_eq!(DeviceKind::from_wire_id(0x0000), DeviceKind::UpperPanelDdi);
        assert_eq!(DeviceKind::from_wire_id(0x0001), DeviceKind::ButtonPanel);
        assert_eq!(DeviceKind::from_wire_id(0x0002), DeviceKind::ImcpHub);
        assert_eq!(
            DeviceKind::from_wire_id(0x1234),
            DeviceKind::Unknown(0x1234)
        );
    }

    #[test]
    fn device_hello_protocol_version_mismatch_is_rejected() {
        let hello = AppPacketKind::DeviceHello(DeviceHello {
            device_id: 1,
            device_kind: DeviceKind::UpperPanelDdi,
            protocol_version: APP_PROTOCOL_VERSION,
            firmware_version: Version {
                major: 0,
                minor: 1,
                patch: 0,
            },
            capabilities: Capabilities {
                displays: 0,
                controls: 1,
                features: 0,
            },
        });
        let mut encoded = encode_set_packet(&hello).unwrap();
        // version(0), kind(1), device_id(2..10), device_kind(10..12), protocol_version(12)
        assert_eq!(encoded[12], APP_PROTOCOL_VERSION);
        encoded[12] = APP_PROTOCOL_VERSION.saturating_sub(1);
        assert_eq!(
            decode_set_packet(&encoded),
            Err(AppPacketError::UnsupportedVersion(
                APP_PROTOCOL_VERSION.saturating_sub(1)
            ))
        );

        let stale = AppPacketKind::DeviceHello(DeviceHello {
            device_id: 1,
            device_kind: DeviceKind::UpperPanelDdi,
            protocol_version: APP_PROTOCOL_VERSION.saturating_sub(1),
            firmware_version: Version {
                major: 0,
                minor: 1,
                patch: 0,
            },
            capabilities: Capabilities {
                displays: 0,
                controls: 1,
                features: 0,
            },
        });
        assert_eq!(
            encode_set_packet(&stale),
            Err(AppPacketError::UnsupportedVersion(
                APP_PROTOCOL_VERSION.saturating_sub(1)
            ))
        );
    }

    #[test]
    fn reserved_device_kind_unknown_ids_are_rejected() {
        for reserved in [0u16, 1, 2] {
            let hello = AppPacketKind::DeviceHello(DeviceHello {
                device_id: 1,
                device_kind: DeviceKind::Unknown(reserved),
                protocol_version: APP_PROTOCOL_VERSION,
                firmware_version: Version {
                    major: 0,
                    minor: 1,
                    patch: 0,
                },
                capabilities: Capabilities {
                    displays: 0,
                    controls: 1,
                    features: 0,
                },
            });
            assert_eq!(
                DeviceKind::Unknown(reserved).try_to_wire_id(),
                Err(AppPacketError::Serialize)
            );
            assert_eq!(
                encode_set_packet(&hello),
                Err(AppPacketError::Serialize),
                "reserved wire ID {reserved} must not encode as DeviceKind::Unknown"
            );
        }
        assert_eq!(DeviceKind::Unknown(3).try_to_wire_id(), Ok(3));
        assert_eq!(DeviceKind::UpperPanelDdi.try_to_wire_id(), Ok(0));
    }

    #[test]
    fn control_bool_values_other_than_zero_or_one_are_rejected() {
        let button = AppPacketKind::ControlEvent(ControlEvent {
            seq: 7,
            control_id: 12,
            event: ControlValue::Button { pressed: true },
        });
        let encoded = encode_set_packet(&button).unwrap();
        for invalid in [2u8, 0xFF] {
            let mut corrupted = encoded.clone();
            let last = corrupted.len() - 1;
            corrupted[last] = invalid;
            assert_eq!(
                decode_set_packet(&corrupted),
                Err(AppPacketError::Deserialize)
            );
        }

        let mut corrupted = encoded;
        let last = corrupted.len() - 1;
        corrupted[last] = 0;
        assert_eq!(
            decode_set_packet(&corrupted).unwrap(),
            AppPacketKind::ControlEvent(ControlEvent {
                seq: 7,
                control_id: 12,
                event: ControlValue::Button { pressed: false },
            })
        );

        let toggle = AppPacketKind::ControlEvent(ControlEvent {
            seq: 8,
            control_id: 13,
            event: ControlValue::Toggle { state: true },
        });
        let mut corrupted = encode_set_packet(&toggle).unwrap();
        let last = corrupted.len() - 1;
        corrupted[last] = 2;
        assert_eq!(
            decode_set_packet(&corrupted),
            Err(AppPacketError::Deserialize)
        );
    }

    #[test]
    fn invalid_utf8_text_payload_is_rejected() {
        let wire = [
            0x02, // version
            0x01, // DisplayData
            0x00, 0x00, // seq
            0x01, 0x00, // Screen(0)
            0x01, // Text
            0x01, // Plain
            0x01, // len
            0xFF, // invalid UTF-8
        ];
        assert_eq!(decode_data_packet(&wire), Err(AppPacketError::Deserialize));

        let display = text_display(0, DisplayTarget::Screen(0), "ok");
        let encoded = encode_data_packet(&display).unwrap();
        let mut corrupted = encoded;
        // version(0), kind(1), seq(2..4), target tag(4), screen(5),
        // payload tag(6), format(7), len(8), content(9..)
        corrupted[9] = 0xFF;
        assert_eq!(
            decode_data_packet(&corrupted),
            Err(AppPacketError::Deserialize)
        );
    }

    #[test]
    fn unknown_tags_and_lengths_are_rejected() {
        assert_eq!(
            decode_app_packet(&[0x02, 0x00]),
            Err(AppPacketError::Deserialize)
        );
        assert_eq!(
            decode_app_packet(&[0x02, 0x04]),
            Err(AppPacketError::Deserialize)
        );

        let encoded =
            encode_data_packet(&bytes_display(1, DisplayTarget::Screen(0), &[1])).unwrap();
        let mut mut_target = encoded.clone();
        mut_target[4] = 0x7F;
        assert_eq!(
            decode_data_packet(&mut_target),
            Err(AppPacketError::Deserialize)
        );

        let mut mut_payload = encoded.clone();
        mut_payload[6] = 0x7F;
        assert_eq!(
            decode_data_packet(&mut_payload),
            Err(AppPacketError::Deserialize)
        );

        let mut mut_encoding = encoded;
        mut_encoding[7] = 0x7F;
        assert_eq!(
            decode_data_packet(&mut_encoding),
            Err(AppPacketError::Deserialize)
        );

        let oversized_len = u8::try_from(MAX_DISPLAY_BINARY_BYTES + 1).unwrap();
        let mut binary_wire = std::vec![
            0x02,
            0x01,
            0x01,
            0x00,
            0x01,
            0x00,
            0x02,
            0x01,
            oversized_len
        ];
        binary_wire.resize(MAX_PAYLOAD_SIZE, 0xAB);
        assert_eq!(binary_wire.len(), MAX_PAYLOAD_SIZE);
        assert_eq!(
            decode_data_packet(&binary_wire),
            Err(AppPacketError::Deserialize),
            "119-byte Bytes payload in a 128-byte Screen packet must hit the explicit guard"
        );

        let oversized_text_len = u8::try_from(MAX_DISPLAY_TEXT_BYTES + 1).unwrap();
        let mut text_wire = std::vec![
            0x02,
            0x01,
            0x01,
            0x00,
            0x01,
            0x00,
            0x01,
            0x01,
            oversized_text_len
        ];
        text_wire.resize(MAX_PAYLOAD_SIZE, b'x');
        assert_eq!(text_wire.len(), MAX_PAYLOAD_SIZE);
        assert_eq!(
            decode_data_packet(&text_wire),
            Err(AppPacketError::Deserialize),
            "119-byte Text payload in a 128-byte Screen packet must hit the explicit guard"
        );
    }

    #[test]
    fn display_data_payload_limits_match_ten_byte_overhead() {
        assert_eq!(DISPLAY_DATA_MAX_OVERHEAD, 10);
        assert_eq!(MAX_DISPLAY_TEXT_BYTES, 118);
        assert_eq!(MAX_DISPLAY_BINARY_BYTES, 118);
    }

    #[test]
    fn display_data_bytes_roundtrips_all_byte_encodings() {
        for encoding in [
            ByteEncoding::MonoBitmap1bpp,
            ByteEncoding::SegmentMap,
            ByteEncoding::Utf8Text,
        ] {
            let display = DisplayData {
                seq: 1,
                target: DisplayTarget::Screen(1),
                payload: DisplayPayload::Bytes {
                    encoding,
                    data: Vec::from_slice(&[0x12, 0x34]).unwrap(),
                },
            };

            let encoded = encode_data_packet(&display).unwrap();
            let decoded = decode_data_packet(&encoded).unwrap();

            assert_eq!(decoded, display);
        }
    }
}

#[cfg(any(test, kani))]
fn display_at(seq: u16) -> DisplayData {
    DisplayData {
        seq,
        target: DisplayTarget::Screen(0),
        payload: DisplayPayload::Bytes {
            encoding: ByteEncoding::Utf8Text,
            data: Vec::new(),
        },
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod properties {
    use super::*;
    use proptest::prelude::*;

    fn arb_text() -> impl Strategy<Value = String<MAX_TEXT_LEN>> {
        prop::collection::vec(0x20u8..0x7F, 0..=32).prop_map(|bytes| {
            let text = core::str::from_utf8(&bytes).expect("ascii is utf-8");
            String::try_from(text).expect("text fits")
        })
    }

    fn arb_bytes() -> impl Strategy<Value = Vec<u8, MAX_BINARY_LEN>> {
        prop::collection::vec(any::<u8>(), 0..=32)
            .prop_map(|bytes| Vec::from_slice(&bytes).expect("bytes fit"))
    }

    fn arb_display() -> impl Strategy<Value = DisplayData> {
        (
            any::<u16>(),
            any::<bool>(),
            any::<u8>(),
            any::<u16>(),
            any::<bool>(),
            arb_text(),
            arb_bytes(),
        )
            .prop_map(|(seq, screen, screen_id, indicator, text, content, data)| {
                DisplayData {
                    seq,
                    target: if screen {
                        DisplayTarget::Screen(screen_id)
                    } else {
                        DisplayTarget::Indicator(indicator)
                    },
                    payload: if text {
                        DisplayPayload::Text {
                            format: TextFormat::Plain,
                            content,
                        }
                    } else {
                        DisplayPayload::Bytes {
                            encoding: ByteEncoding::MonoBitmap1bpp,
                            data,
                        }
                    },
                }
            })
    }

    fn arb_control_value() -> impl Strategy<Value = ControlValue> {
        prop_oneof![
            any::<bool>().prop_map(|pressed| ControlValue::Button { pressed }),
            any::<i8>().prop_map(|steps| ControlValue::EncoderDelta { steps }),
            any::<i16>().prop_map(|value| ControlValue::Absolute { value }),
            any::<bool>().prop_map(|state| ControlValue::Toggle { state }),
            Just(ControlValue::RequestDeviceHello),
        ]
    }

    fn arb_device_kind() -> impl Strategy<Value = DeviceKind> {
        prop_oneof![
            Just(DeviceKind::UpperPanelDdi),
            Just(DeviceKind::ButtonPanel),
            Just(DeviceKind::ImcpHub),
            (3u16..=u16::MAX).prop_map(DeviceKind::Unknown),
        ]
    }

    fn arb_set_kind() -> impl Strategy<Value = AppPacketKind> {
        prop_oneof![
            (
                any::<u64>(),
                arb_device_kind(),
                any::<u8>(),
                any::<u8>(),
                any::<u8>(),
                any::<u8>(),
                any::<u16>(),
                any::<u32>(),
            )
                .prop_map(
                    |(
                        device_id,
                        device_kind,
                        major,
                        minor,
                        patch,
                        displays,
                        controls,
                        features,
                    )| {
                        AppPacketKind::DeviceHello(DeviceHello {
                            device_id,
                            device_kind,
                            protocol_version: APP_PROTOCOL_VERSION,
                            firmware_version: Version {
                                major,
                                minor,
                                patch,
                            },
                            capabilities: Capabilities {
                                displays,
                                controls,
                                features,
                            },
                        })
                    },
                ),
            (any::<u16>(), any::<u16>(), arb_control_value()).prop_map(
                |(seq, control_id, event)| {
                    AppPacketKind::ControlEvent(ControlEvent {
                        seq,
                        control_id,
                        event,
                    })
                }
            ),
        ]
    }

    proptest! {
        #[test]
        fn display_and_set_packets_roundtrip_within_the_size_limit(
            display in arb_display(),
            set_kind in arb_set_kind(),
        ) {
            let encoded = encode_data_packet(&display).unwrap();
            prop_assert!(encoded.len() <= MAX_PAYLOAD_SIZE);
            prop_assert_eq!(decode_data_packet(&encoded).unwrap(), display);
            prop_assert!(decode_set_packet(&encoded).is_err());

            let encoded = encode_set_packet(&set_kind).unwrap();
            prop_assert!(encoded.len() <= MAX_PAYLOAD_SIZE);
            prop_assert_eq!(decode_set_packet(&encoded).unwrap(), set_kind);
            prop_assert!(decode_data_packet(&encoded).is_err());
        }

        #[test]
        fn set_packets_reject_display_data(display in arb_display()) {
            let result = encode_set_packet(&AppPacketKind::DisplayData(display));
            prop_assert!(result.is_err());
        }

        #[test]
        fn supersedes_is_antisymmetric_except_on_the_half_turn(
            seq in any::<u16>(),
            previous in any::<u16>(),
        ) {
            let forward = display_at(seq).supersedes(previous);
            let backward = display_at(previous).supersedes(seq);
            if seq == previous || seq.wrapping_sub(previous) == 0x8000 {
                prop_assert!(!forward);
                prop_assert!(!backward);
            } else {
                prop_assert!(forward != backward);
            }
        }
    }

    #[test]
    fn supersedes_rejects_the_half_circle_boundary() {
        assert!(!display_at(0).supersedes(0));
        assert!(!display_at(0x8000).supersedes(0));
        assert!(!display_at(0).supersedes(0x8000));
        assert!(!display_at(1).supersedes(1u16.wrapping_add(0x8000)));
        assert!(display_at(1).supersedes(0));
        assert!(!display_at(0).supersedes(1));
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    #[kani::proof]
    fn supersedes_partitions_the_sequence_space() {
        let seq: u16 = kani::any();
        let previous: u16 = kani::any();
        let forward = display_at(seq).supersedes(previous);
        let backward = display_at(previous).supersedes(seq);

        if seq == previous {
            assert!(!forward);
            assert!(!backward);
        } else if seq.wrapping_sub(previous) == 0x8000 {
            assert!(!forward);
            assert!(!backward);
        } else {
            assert!(forward != backward);
            assert!(forward || backward);
        }
    }
}
