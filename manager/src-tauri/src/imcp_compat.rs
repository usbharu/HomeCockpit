//! IMCP wire-format compatibility for serial endpoints.
//!
//! Firmware built before the sequenced IMCP framing change uses the legacy
//! frame layout (no Seq field and a one-byte address ACK). Manager speaks the
//! current sequenced format by default and falls back to the legacy layout
//! when an endpoint only emits legacy frames.

use heapless::Vec as HeaplessVec;
use imcp::frame::{Address, Frame, FramePayload, MAX_ENCODED_FRAME_SIZE, MAX_PAYLOAD_SIZE};

pub const SOF: u8 = 0xFE;
pub const EOF: u8 = 0xFF;
pub const ESC: u8 = 0xFD;
pub const ESC_XOR: u8 = 0x20;

const MODERN_HEADER_LEN: usize = 9;
const LEGACY_HEADER_LEN: usize = 5;
const CHECKSUM_LEN: usize = 1;
const MAX_LOGICAL_FRAME_LEN: usize = MODERN_HEADER_LEN + MAX_PAYLOAD_SIZE + CHECKSUM_LEN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImcpWireFormat {
    Modern,
    Legacy,
}

#[derive(Debug, Default)]
pub struct CompatFrameParser {
    in_frame: bool,
    escaping: bool,
    logical_bytes: Vec<u8>,
}

impl CompatFrameParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, data: &[u8]) -> Vec<Result<(ImcpWireFormat, Frame), String>> {
        let mut results = Vec::new();
        for &byte in data {
            if !self.in_frame {
                if byte == SOF {
                    self.in_frame = true;
                    self.escaping = false;
                    self.logical_bytes.clear();
                }
                continue;
            }

            if self.escaping {
                self.escaping = false;
                let valid_escape =
                    byte == (SOF ^ ESC_XOR) || byte == (EOF ^ ESC_XOR) || byte == (ESC ^ ESC_XOR);
                if !valid_escape {
                    results.push(Err(format!("Invalid escape sequence 0x{byte:02X}")));
                    self.logical_bytes.clear();
                    self.in_frame = byte == SOF;
                    continue;
                }
                self.push_decoded_byte(byte ^ ESC_XOR, &mut results);
                continue;
            }

            match byte {
                SOF => {
                    self.logical_bytes.clear();
                }
                EOF => {
                    self.in_frame = false;
                    let logical_bytes = std::mem::take(&mut self.logical_bytes);
                    if logical_bytes.is_empty() {
                        results.push(Err("Empty IMCP frame".to_string()));
                    } else {
                        results.push(decode_logical_frame(&logical_bytes));
                    }
                }
                ESC => self.escaping = true,
                _ => self.push_decoded_byte(byte, &mut results),
            }
        }
        results
    }

    fn push_decoded_byte(
        &mut self,
        byte: u8,
        results: &mut Vec<Result<(ImcpWireFormat, Frame), String>>,
    ) {
        if self.logical_bytes.len() >= MAX_LOGICAL_FRAME_LEN {
            self.in_frame = false;
            self.escaping = false;
            self.logical_bytes.clear();
            results.push(Err("IMCP frame buffer too small".to_string()));
            return;
        }
        self.logical_bytes.push(byte);
    }
}

pub fn encode_frame(frame: &Frame, format: ImcpWireFormat) -> Result<Vec<u8>, String> {
    match format {
        ImcpWireFormat::Modern => {
            let mut encoded = [0u8; MAX_ENCODED_FRAME_SIZE];
            let encoded_len = frame
                .encode(&mut encoded)
                .map_err(|error| format!("Failed to encode IMCP frame: {error:?}"))?;
            Ok(encoded[..encoded_len].to_vec())
        }
        ImcpWireFormat::Legacy => encode_legacy_frame(frame),
    }
}

fn decode_logical_frame(logical: &[u8]) -> Result<(ImcpWireFormat, Frame), String> {
    if let Ok(frame) = Frame::decode(logical) {
        return Ok((ImcpWireFormat::Modern, frame));
    }
    decode_legacy_frame(logical)
        .map(|frame| (ImcpWireFormat::Legacy, frame))
        .map_err(|legacy_error| format!("Invalid IMCP frame: {legacy_error}"))
}

fn leg_tuple(payload: Vec<u8>) -> Result<HeaplessVec<u8, MAX_PAYLOAD_SIZE>, String> {
    HeaplessVec::from_slice(&payload).map_err(|_| "IMCP payload is too large".to_string())
}

fn decode_legacy_frame(logical: &[u8]) -> Result<Frame, String> {
    if logical.len() < LEGACY_HEADER_LEN + CHECKSUM_LEN {
        return Err("frame is shorter than the legacy header".to_string());
    }
    let data_len = logical.len() - CHECKSUM_LEN;
    let checksum = logical[data_len];
    let expected_checksum = logical[..data_len]
        .iter()
        .fold(0_u8, |acc, byte| acc ^ byte);
    if checksum != expected_checksum {
        return Err("legacy checksum mismatch".to_string());
    }
    let data = &logical[..data_len];
    let to = Address::from_byte(data[0]);
    let from = data[1];
    let frame_type = data[2];
    let payload_len = usize::from(u16::from_le_bytes([data[3], data[4]]));
    if payload_len != data.len() - LEGACY_HEADER_LEN {
        return Err("legacy payload length mismatch".to_string());
    }
    let payload_bytes = &data[LEGACY_HEADER_LEN..];
    let payload = match frame_type {
        0 if payload_bytes.is_empty() => FramePayload::Ping,
        1 if payload_bytes.is_empty() => FramePayload::Pong(0),
        2 if payload_bytes.len() == 1 => FramePayload::Ack(u32::from(payload_bytes[0])),
        3 if payload_bytes.len() == 4 => FramePayload::Join(u32::from_le_bytes([
            payload_bytes[0],
            payload_bytes[1],
            payload_bytes[2],
            payload_bytes[3],
        ])),
        4 if payload_bytes.len() == 5 => FramePayload::SetAddress {
            address: payload_bytes[0],
            id: u32::from_le_bytes([
                payload_bytes[1],
                payload_bytes[2],
                payload_bytes[3],
                payload_bytes[4],
            ]),
        },
        5 => FramePayload::Data(leg_tuple(payload_bytes.to_vec())?),
        6 => FramePayload::Set(leg_tuple(payload_bytes.to_vec())?),
        _ => return Err(format!("unsupported legacy frame type {frame_type}")),
    };
    // Legacy ACK carries the destination address of the acknowledged frame.
    // The caller builds ACK responses from `frame.sequence()`, so store that
    // address in the sequence slot for legacy frames.
    let sequence = u32::from(to.as_byte());
    Ok(Frame::with_seq(to, from, sequence, payload))
}

fn encode_legacy_frame(frame: &Frame) -> Result<Vec<u8>, String> {
    let payload_bytes: Vec<u8> = match frame.payload() {
        FramePayload::Ping => Vec::new(),
        FramePayload::Pong(_) => Vec::new(),
        FramePayload::Ack(acked_seq) => vec![*acked_seq as u8],
        FramePayload::Join(id) => id.to_le_bytes().to_vec(),
        FramePayload::SetAddress { address, id } => {
            let mut bytes = Vec::with_capacity(5);
            bytes.push(*address);
            bytes.extend_from_slice(&id.to_le_bytes());
            bytes
        }
        FramePayload::Data(data) => data.as_slice().to_vec(),
        FramePayload::Set(data) => data.as_slice().to_vec(),
        FramePayload::ReleaseAddress(_) => {
            return Err("Legacy IMCP does not support ReleaseAddress.".to_string());
        }
    };
    if payload_bytes.len() > MAX_PAYLOAD_SIZE {
        return Err("Legacy IMCP payload is too large.".to_string());
    }

    let frame_type = match frame.payload() {
        FramePayload::Ping => 0,
        FramePayload::Pong(_) => 1,
        FramePayload::Ack(_) => 2,
        FramePayload::Join(_) => 3,
        FramePayload::SetAddress { .. } => 4,
        FramePayload::Data(_) => 5,
        FramePayload::Set(_) => 6,
        FramePayload::ReleaseAddress(_) => unreachable!(),
    };
    let mut logical = Vec::with_capacity(LEGACY_HEADER_LEN + payload_bytes.len() + 1);
    logical.push(frame.to_address().as_byte());
    logical.push(frame.from_address());
    logical.push(frame_type);
    let len_bytes = (payload_bytes.len() as u16).to_le_bytes();
    logical.extend_from_slice(&len_bytes);
    logical.extend_from_slice(&payload_bytes);
    let checksum = logical.iter().fold(0_u8, |acc, byte| acc ^ byte);
    logical.push(checksum);

    let mut wire = Vec::with_capacity(2 + logical.len() * 2);
    wire.push(SOF);
    for byte in logical {
        if matches!(byte, SOF | EOF | ESC) {
            wire.push(ESC);
            wire.push(byte ^ ESC_XOR);
        } else {
            wire.push(byte);
        }
    }
    wire.push(EOF);
    Ok(wire)
}

#[cfg(test)]
mod tests {
    use super::*;
    use heapless::Vec as HeaplessVec;

    fn decode_single(bytes: &[u8]) -> (ImcpWireFormat, Frame) {
        let mut parser = CompatFrameParser::new();
        let mut results = parser.feed(bytes);
        assert_eq!(results.len(), 1, "expected exactly one frame");
        results.pop().unwrap().expect("valid frame")
    }

    #[test]
    fn decodes_observed_legacy_device_frame() {
        let bytes = [
            0xFE, 0x01, 0x02, 0x06, 0x07, 0x00, 0x01, 0x02, 0x8E, 0x02, 0x20, 0x00, 0x01, 0xAC,
            0xFF,
        ];
        let (format, frame) = decode_single(&bytes);
        assert_eq!(format, ImcpWireFormat::Legacy);
        assert_eq!(frame.to_address(), Address::Unicast(0x01));
        assert_eq!(frame.from_address(), 0x02);
        assert_eq!(frame.sequence(), 0x01);
        let FramePayload::Set(payload) = frame.payload() else {
            panic!("expected Set frame");
        };
        assert_eq!(
            payload.as_slice(),
            &[0x01, 0x02, 0x8E, 0x02, 0x20, 0x00, 0x01]
        );
    }

    #[test]
    fn legacy_ack_encodes_destination_address_and_roundtrips() {
        let mut parser = CompatFrameParser::new();
        let results = parser.feed(&[0xFE, 0x01, 0x02, 0x06, 0x01, 0x00, 0xAA, 0xAE, 0xFF]);
        let (format, frame) = results.into_iter().next().unwrap().unwrap();
        assert_eq!(format, ImcpWireFormat::Legacy);
        assert_eq!(frame.from_address(), 0x02);
        assert_eq!(frame.sequence(), 0x01);

        // Manager's response construction uses frame.sequence() as the ACK value.
        let ack = Frame::with_seq(
            Address::Unicast(frame.from_address()),
            0x01,
            frame.sequence(),
            FramePayload::Ack(frame.sequence()),
        );
        let wire = encode_frame(&ack, ImcpWireFormat::Legacy).expect("encode ack");
        assert_eq!(wire[0], 0xFE);
        assert_eq!(*wire.last().unwrap(), 0xFF);
        let (decoded_format, decoded) = decode_single(&wire);
        assert_eq!(decoded_format, ImcpWireFormat::Legacy);
        assert_eq!(decoded.to_address(), Address::Unicast(0x02));
        assert_eq!(decoded.from_address(), 0x01);
        assert_eq!(decoded.payload(), &FramePayload::Ack(0x01));
    }

    #[test]
    fn modern_frames_still_roundtrip_through_compat_parser() {
        let frame = Frame::with_seq(
            Address::Unicast(0x02),
            0x01,
            0xDEAD_BEEF,
            FramePayload::Pong(0x0102_0304),
        );
        let wire = encode_frame(&frame, ImcpWireFormat::Modern).expect("encode modern");
        let (format, decoded) = decode_single(&wire);
        assert_eq!(format, ImcpWireFormat::Modern);
        assert_eq!(decoded, frame);
    }

    #[test]
    fn parser_recovers_after_noise_and_invalid_escape() {
        let frame = Frame::with_seq(
            Address::Broadcast,
            0x01,
            7,
            FramePayload::Set(HeaplessVec::from_slice(&[0xFE, 0xFF, 0xFD]).unwrap()),
        );
        let mut wire = vec![0x00, 0x11];
        wire.extend_from_slice(&encode_frame(&frame, ImcpWireFormat::Modern).unwrap());
        let mut parser = CompatFrameParser::new();
        let results = parser.feed(&wire);
        let (format, decoded) = results.last().unwrap().as_ref().unwrap();
        assert_eq!(*format, ImcpWireFormat::Modern);
        assert_eq!(decoded, &frame);

        let mut parser = CompatFrameParser::new();
        let results = parser.feed(&[0xFE, 0x01, 0xFD, 0x00, 0xFE, 0x01, 0x02, 0x00]);
        assert!(results.iter().any(Result::is_err));
    }

    #[test]
    fn legacy_rejects_release_address() {
        let frame = Frame::with_seq(
            Address::Unicast(0x02),
            0x01,
            9,
            FramePayload::ReleaseAddress(0x02),
        );
        assert!(encode_frame(&frame, ImcpWireFormat::Legacy).is_err());
        assert!(encode_frame(&frame, ImcpWireFormat::Modern).is_ok());
    }
}
