use heapless::Vec;

use crate::*;
#[cfg(feature = "defmt")]
use defmt::Format;

pub const MAX_PAYLOAD_SIZE: usize = 128;
const _: () = assert!(MAX_PAYLOAD_SIZE <= 65_535);
/// フレーム境界を除いた、スタッフィング前の最大フレーム長。
pub const MAX_FRAME_SIZE: usize = 9 + MAX_PAYLOAD_SIZE + 1;
/// SOF/EOF と、全バイトがスタッフィングされた場合の最大フレーム長。
pub const MAX_ENCODED_FRAME_SIZE: usize = 2 + (MAX_FRAME_SIZE * 2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Address {
    Unicast(u8),
    Broadcast,
}

#[cfg(feature = "defmt")]
impl Format for Address {
    fn format(&self, fmt: defmt::Formatter) {
        match self {
            Address::Unicast(address) => defmt::write!(fmt, "{}", address),
            Address::Broadcast => defmt::write!(fmt, "Broadcast(0xFF)"),
        }
    }
}

impl Address {
    pub fn as_byte(&self) -> u8 {
        match self {
            Address::Unicast(addr) => *addr,
            Address::Broadcast => 0xFF,
        }
    }

    pub fn from_byte(byte: u8) -> Self {
        if byte == 0xFF {
            Address::Broadcast
        } else {
            Address::Unicast(byte)
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum FrameType {
    Ping = 0,
    Pong = 1,
    Ack = 2,
    Join = 3,
    SetAddress = 4,
    Data = 5,
    Set = 6,
    ReleaseAddress = 7,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FramePayload {
    Ping,
    /// Pong carries the sequence number of the Ping it answers.
    Pong(u32),
    /// Ack carries the sequence number of the frame it acknowledges.
    Ack(u32),
    Join(u32),
    SetAddress {
        address: u8,
        id: u32,
    },
    Data(Vec<u8, MAX_PAYLOAD_SIZE>),
    Set(Vec<u8, MAX_PAYLOAD_SIZE>),
    ReleaseAddress(u8),
}

#[cfg(feature = "defmt")]
impl Format for FramePayload {
    fn format(&self, fmt: defmt::Formatter) {
        match self {
            FramePayload::Ping => defmt::write!(fmt, "Ping"),
            FramePayload::Pong(seq) => defmt::write!(fmt, "Pong ping_seq: {0}", seq),
            FramePayload::Ack(seq) => defmt::write!(fmt, "Ack acked_seq: {0}", seq),
            FramePayload::Join(a) => defmt::write!(fmt, "Join id: {0}", a),
            FramePayload::SetAddress { address, id } => {
                defmt::write!(fmt, "SetAddress address: {0} id: {1} ", address, id)
            }
            FramePayload::Data(vec_inner) => {
                defmt::write!(fmt, "Data vec: {0}", vec_inner.as_slice())
            }
            FramePayload::Set(vec_inner) => {
                defmt::write!(fmt, "Set vec: {0}", vec_inner.as_slice())
            }
            FramePayload::ReleaseAddress(address) => {
                defmt::write!(fmt, "ReleaseAddress address: {0}", address)
            }
        }
    }
}

impl FrameType {
    /// u8 から FrameType への変換
    /// 不明なタイプの場合はエラーを返す
    fn from_byte(byte: u8) -> Result<Self, DecodeError> {
        match byte {
            0 => Ok(FrameType::Ping),
            1 => Ok(FrameType::Pong),
            2 => Ok(FrameType::Ack),
            3 => Ok(FrameType::Join),
            4 => Ok(FrameType::SetAddress),
            5 => Ok(FrameType::Data),
            6 => Ok(FrameType::Set),
            7 => Ok(FrameType::ReleaseAddress),
            // 一致しない場合は UnknownFrameType エラー
            _ => Err(DecodeError::UnknownFrameType(byte)),
        }
    }
}

impl FramePayload {
    pub fn frame_type(&self) -> FrameType {
        match self {
            FramePayload::Ping => FrameType::Ping,
            FramePayload::Pong(_) => FrameType::Pong,
            FramePayload::Ack(_) => FrameType::Ack,
            FramePayload::Join(_) => FrameType::Join,
            FramePayload::SetAddress { .. } => FrameType::SetAddress,
            FramePayload::Data(_) => FrameType::Data,
            FramePayload::Set(_) => FrameType::Set,
            FramePayload::ReleaseAddress(_) => FrameType::ReleaseAddress,
        }
    }
    pub fn len(&self) -> u16 {
        match self {
            FramePayload::Ping => 0,
            FramePayload::Pong(_) | FramePayload::Join(_) | FramePayload::Ack(_) => 4,
            // MAX_PAYLOAD_SIZE is checked against u16::MAX at compile time,
            // so the saturating fallback is unreachable for valid payloads.
            FramePayload::Set(data) | FramePayload::Data(data) => {
                u16::try_from(data.len()).unwrap_or(u16::MAX)
            }
            FramePayload::SetAddress { .. } => 5,
            FramePayload::ReleaseAddress(_) => 1,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// バイトスライスとフレームタイプからペイロードをデコードする
    ///
    /// # 引数
    /// * `frame_type` - ヘッダーから読み取ったフレームタイプ
    /// * `payload_slice` - ペイロード部分のみを切り出したスライス
    ///
    /// # 戻り値
    /// * `Ok(FramePayload)` - デコードされたペイロード
    /// * `Err(CorruptionError)` - ペイロード長がタイプと矛盾する場合
    fn decode(frame_type: FrameType, payload_slice: &[u8]) -> Result<Self, DecodeError> {
        let payload_len = payload_slice.len();

        match frame_type {
            // --- ペイロード長が 0 であるべきタイプ ---
            FrameType::Ping => {
                if payload_len != 0 {
                    return Err(DecodeError::InvalidPayloadLength);
                }
                Ok(FramePayload::Ping)
            }
            FrameType::Pong => {
                if payload_len != 4 {
                    return Err(DecodeError::InvalidPayloadLength);
                }
                let mut bytes = [0u8; 4];
                bytes.copy_from_slice(payload_slice);
                Ok(FramePayload::Pong(u32::from_le_bytes(bytes)))
            }
            FrameType::Ack => {
                if payload_len != 4 {
                    return Err(DecodeError::InvalidPayloadLength);
                }
                let mut bytes = [0u8; 4];
                bytes.copy_from_slice(payload_slice);
                Ok(FramePayload::Ack(u32::from_le_bytes(bytes)))
            }
            FrameType::Join => {
                if payload_len != 4 {
                    return Err(DecodeError::InvalidPayloadLength);
                }
                let mut bytes = [0u8; 4];
                bytes.copy_from_slice(payload_slice);
                Ok(FramePayload::Join(u32::from_le_bytes(bytes)))
            }
            FrameType::Set => heapless::Vec::from_slice(payload_slice)
                .map_err(|_| DecodeError::FrameBufferTooSmall)
                .map(FramePayload::Set),

            FrameType::SetAddress => {
                if payload_len != 5 {
                    return Err(DecodeError::InvalidPayloadLength);
                }
                let mut bytes = [0u8; 4];
                bytes.copy_from_slice(&payload_slice[1..5]);
                Ok(FramePayload::SetAddress {
                    address: payload_slice[0],
                    id: u32::from_le_bytes(bytes),
                })
            }

            FrameType::ReleaseAddress => {
                if payload_len != 1 {
                    return Err(DecodeError::InvalidPayloadLength);
                }
                Ok(FramePayload::ReleaseAddress(payload_slice[0]))
            }

            // --- 任意のペイロード長を許可するタイプ ---
            FrameType::Data => heapless::Vec::from_slice(payload_slice)
                .map_err(|_| DecodeError::FrameBufferTooSmall)
                .map(FramePayload::Data),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    to_address: Address,
    from_address: u8,
    sequence: u32,
    payload: FramePayload,
}

#[cfg(feature = "defmt")]
impl Format for Frame {
    fn format(&self, fmt: defmt::Formatter) {
        defmt::write!(
            fmt,
            "Frame to: {} from: {} seq: {} payload: {}",
            self.to_address,
            self.from_address,
            self.sequence,
            self.payload
        )
    }
}

trait FrameByteSink {
    type Error;

    fn write_unstuffed(&mut self, byte: u8) -> Result<(), Self::Error>;

    fn write_stuffed(&mut self, byte: u8) -> Result<(), Self::Error> {
        match byte {
            SOF | EOF | ESC => {
                self.write_unstuffed(ESC)?;
                self.write_unstuffed(byte ^ ESC_XOR)
            }
            _ => self.write_unstuffed(byte),
        }
    }
}

fn write_checksummed<S: FrameByteSink>(
    sink: &mut S,
    checksum: &mut u8,
    byte: u8,
) -> Result<(), S::Error> {
    *checksum ^= byte;
    sink.write_stuffed(byte)
}

struct SliceSink<'a> {
    buffer: &'a mut [u8],
    position: usize,
}

impl FrameByteSink for SliceSink<'_> {
    type Error = error::EncodeError;

    fn write_unstuffed(&mut self, byte: u8) -> Result<(), Self::Error> {
        if self.position >= self.buffer.len() {
            return Err(EncodeError::BufferTooSmall);
        }
        self.buffer[self.position] = byte;
        self.position += 1;
        Ok(())
    }
}

struct EncodedFrameSink {
    buffer: EncodedFrame,
}

impl FrameByteSink for EncodedFrameSink {
    type Error = error::EncodeError;

    fn write_unstuffed(&mut self, byte: u8) -> Result<(), Self::Error> {
        self.buffer
            .push(byte)
            .map_err(|_| EncodeError::BufferTooSmall)
    }
}

struct LengthSink {
    length: usize,
}

impl FrameByteSink for LengthSink {
    type Error = core::convert::Infallible;

    fn write_unstuffed(&mut self, _byte: u8) -> Result<(), Self::Error> {
        self.length += 1;
        Ok(())
    }
}

impl Frame {
    /// Creates a frame whose sequence number is assigned by `Imcp::write_tick`
    /// before it is transmitted. Use [`Frame::with_seq`] when encoding a frame
    /// outside the IMCP state machine.
    pub fn new(to: Address, from: u8, payload: FramePayload) -> Self {
        Self {
            to_address: to,
            from_address: from,
            sequence: 0,
            payload,
        }
    }

    /// Creates a frame with an explicit management sequence number.
    ///
    /// Use this for frames encoded outside [`crate::Imcp`]. Frames sent through
    /// `Imcp::write_tick` are renumbered with the sender's next sequence.
    pub fn with_seq(to: Address, from: u8, sequence: u32, payload: FramePayload) -> Self {
        Self {
            to_address: to,
            from_address: from,
            sequence,
            payload,
        }
    }

    pub fn to_address(&self) -> Address {
        self.to_address
    }

    pub fn from_address(&self) -> u8 {
        self.from_address
    }

    pub fn sequence(&self) -> u32 {
        self.sequence
    }

    pub(crate) fn assign_sequence(&mut self, sequence: u32) {
        self.sequence = sequence;
    }

    pub fn payload(&self) -> &FramePayload {
        &self.payload
    }

    pub fn payload_mut(&mut self) -> &mut FramePayload {
        &mut self.payload
    }

    pub fn into_payload(self) -> FramePayload {
        self.payload
    }

    pub const HEADER_LEN: usize = 1 + 1 + 1 + 4 + 2; // 9 bytes
    /// チェックサムの長さ
    pub const CHECKSUM_LEN: usize = 1;

    /// エンコード後のワイヤ上の長さ（SOF/EOF とスタッフィングを含む）。
    pub fn encoded_len(&self) -> usize {
        let mut sink = LengthSink { length: 0 };
        match self.encode_with(&mut sink) {
            Ok(()) => sink.length,
            Err(infallible) => match infallible {},
        }
    }

    fn calculate_xor_checksum(data: &[u8]) -> u8 {
        data.iter().fold(0, |acc, &byte| acc ^ byte)
    }

    /// Writes header and payload logical bytes through `sink`, returning the XOR
    /// checksum over those bytes.
    fn write_logical_bytes<S: FrameByteSink>(&self, sink: &mut S) -> Result<u8, S::Error> {
        let payload_len = self.payload.len();
        let mut checksum: u8 = 0;

        let mut header_bytes = [0u8; Self::HEADER_LEN];
        header_bytes[0] = self.to_address.as_byte();
        header_bytes[1] = self.from_address;
        header_bytes[2] = self.payload.frame_type() as u8;
        let sequence_bytes = self.sequence.to_le_bytes();
        header_bytes[3] = sequence_bytes[0];
        header_bytes[4] = sequence_bytes[1];
        header_bytes[5] = sequence_bytes[2];
        header_bytes[6] = sequence_bytes[3];
        let len_bytes = payload_len.to_le_bytes();
        header_bytes[7] = len_bytes[0];
        header_bytes[8] = len_bytes[1];

        for &byte in &header_bytes {
            write_checksummed(sink, &mut checksum, byte)?;
        }

        match &self.payload {
            FramePayload::Join(id) => {
                for &byte in &id.to_le_bytes() {
                    write_checksummed(sink, &mut checksum, byte)?;
                }
            }
            FramePayload::SetAddress { address, id } => {
                write_checksummed(sink, &mut checksum, *address)?;
                for &byte in &id.to_le_bytes() {
                    write_checksummed(sink, &mut checksum, byte)?;
                }
            }
            FramePayload::Data(slice) | FramePayload::Set(slice) => {
                for &byte in slice {
                    write_checksummed(sink, &mut checksum, byte)?;
                }
            }
            FramePayload::Ack(sequence) | FramePayload::Pong(sequence) => {
                for &byte in &sequence.to_le_bytes() {
                    write_checksummed(sink, &mut checksum, byte)?;
                }
            }
            FramePayload::ReleaseAddress(address) => {
                write_checksummed(sink, &mut checksum, *address)?;
            }
            FramePayload::Ping => {}
        }

        Ok(checksum)
    }

    fn encode_with<S: FrameByteSink>(&self, sink: &mut S) -> Result<(), S::Error> {
        sink.write_unstuffed(SOF)?;
        let checksum = self.write_logical_bytes(sink)?;
        sink.write_stuffed(checksum)?;
        sink.write_unstuffed(EOF)?;
        Ok(())
    }

    pub fn encode(&self, buffer: &mut [u8]) -> Result<usize, error::EncodeError> {
        let mut sink = SliceSink {
            buffer,
            position: 0,
        };
        self.encode_with(&mut sink)?;
        Ok(sink.position)
    }

    /// Encode directly into the bounded `EncodedFrame` storage.
    pub fn encode_to_encoded_frame(&self) -> Result<EncodedFrame, error::EncodeError> {
        let mut sink = EncodedFrameSink {
            buffer: EncodedFrame::new(),
        };
        self.encode_with(&mut sink)?;
        Ok(sink.buffer)
    }

    /// バイトスライス（スタッフィング解除済み）からフレームをデコードする
    /// (戻り値から消費バイト数 usize を削除)
    pub fn decode(buffer: &[u8]) -> Result<Frame, DecodeError> {
        // 1. 最小長チェック (Header + Checksum)
        let min_len = Self::HEADER_LEN + Self::CHECKSUM_LEN;
        if buffer.len() < min_len {
            // EOFを受け取ったのに純粋なフレームが短すぎる = 破損
            return Err(DecodeError::InvalidPayloadLength);
        }

        // 2. チェックサム検証
        let data_len = buffer.len() - Self::CHECKSUM_LEN;
        let data_slice = &buffer[..data_len];
        let checksum_byte = buffer[data_len];

        let expected_checksum = Self::calculate_xor_checksum(data_slice);

        if checksum_byte != expected_checksum {
            return Err(DecodeError::InvalidChecksum);
        }

        // 3. ヘッダーフィールドの抽出
        let to_address = Address::from_byte(buffer[0]);
        let from_address = buffer[1];
        let frame_type_byte = buffer[2];
        let sequence = u32::from_le_bytes([buffer[3], buffer[4], buffer[5], buffer[6]]);
        let payload_len = u16::from_le_bytes([buffer[7], buffer[8]]);

        // 4. ヘッダーのペイロード長と実際のペイロード長が一致するか検証
        let actual_payload_len = data_len - Self::HEADER_LEN;
        if (payload_len as usize) != actual_payload_len {
            return Err(DecodeError::InvalidPayloadLength);
        }

        // 5. フレームタイプを解析
        let frame_type = FrameType::from_byte(frame_type_byte)?;

        // 6. ペイロードを解析
        let payload_slice = &data_slice[Self::HEADER_LEN..];
        let payload = FramePayload::decode(frame_type, payload_slice)?;

        // 7. フレームを構築
        Ok(Frame {
            to_address,
            from_address,
            sequence,
            payload,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{
        Address, Frame, FramePayload, MAX_ENCODED_FRAME_SIZE, MAX_FRAME_SIZE, MAX_PAYLOAD_SIZE,
    };
    use crate::SOF;
    use heapless::Vec;

    #[test]
    fn test_checksum_calculation() {
        assert_eq!(Frame::calculate_xor_checksum(&[0x01, 0x02, 0x03]), 0x00);
        assert_eq!(Frame::calculate_xor_checksum(&[0xFF, 0x01]), 0xFE);
        assert_eq!(Frame::calculate_xor_checksum(&[]), 0x00);
    }

    #[test]
    fn address_bytes_roundtrip_for_every_u8() {
        for byte in 0u8..=255 {
            let address = Address::from_byte(byte);
            assert_eq!(address.as_byte(), byte);
            if byte == 0xFF {
                assert_eq!(address, Address::Broadcast);
            } else {
                assert_eq!(address, Address::Unicast(byte));
            }
        }
    }

    #[test]
    fn encoded_size_limits_match_the_worst_case_stuffed_frame() {
        assert_eq!(MAX_FRAME_SIZE, 9 + MAX_PAYLOAD_SIZE + 1);
        assert_eq!(MAX_ENCODED_FRAME_SIZE, 2 + (MAX_FRAME_SIZE * 2));

        let payload = [SOF; MAX_PAYLOAD_SIZE];
        let frame = Frame::with_seq(
            Address::Broadcast,
            SOF,
            u32::MAX,
            FramePayload::Data(Vec::from_slice(&payload).unwrap()),
        );
        let mut buffer = [0u8; MAX_ENCODED_FRAME_SIZE];
        let encoded_len = frame.encode(&mut buffer).unwrap();
        assert_eq!(encoded_len, frame.encoded_len());
        assert!(encoded_len <= MAX_ENCODED_FRAME_SIZE);
    }

    #[test]
    fn encode_to_encoded_frame_matches_slice_encoding() {
        let payload = [SOF; MAX_PAYLOAD_SIZE];
        let frame = Frame::with_seq(
            Address::Broadcast,
            SOF,
            u32::MAX,
            FramePayload::Data(Vec::from_slice(&payload).unwrap()),
        );
        let mut slice_buffer = [0u8; MAX_ENCODED_FRAME_SIZE];
        let slice_len = frame.encode(&mut slice_buffer).unwrap();
        let encoded = frame.encode_to_encoded_frame().unwrap();

        assert_eq!(encoded.as_slice(), &slice_buffer[..slice_len]);
        assert_eq!(encoded.len(), frame.encoded_len());
    }

    #[test]
    fn payload_length_saturates_without_panicking_only_beyond_u16() {
        assert_eq!(FramePayload::Ping.len(), 0);
        assert_eq!(FramePayload::Pong(1).len(), 4);
        assert_eq!(FramePayload::Join(1).len(), 4);
        assert_eq!(FramePayload::Ack(1).len(), 4);
        assert_eq!(FramePayload::SetAddress { address: 2, id: 1 }.len(), 5);
        assert_eq!(FramePayload::ReleaseAddress(2).len(), 1);
        assert_eq!(FramePayload::Data(Vec::new()).len(), 0);
        assert_eq!(
            FramePayload::Data(Vec::from_slice(&[0; MAX_PAYLOAD_SIZE]).unwrap()).len(),
            128
        );
    }

    #[test]
    fn payload_is_empty_only_when_the_length_is_zero() {
        assert!(FramePayload::Ping.is_empty());
        assert!(!FramePayload::Pong(0).is_empty());
        assert!(!FramePayload::Ack(0x02).is_empty());
        assert!(!FramePayload::ReleaseAddress(0x02).is_empty());
        assert!(!FramePayload::Data(Vec::from_slice(&[0x01]).unwrap()).is_empty());
    }

    #[test]
    fn sequence_and_new_payloads_roundtrip() {
        let frames = [
            Frame::with_seq(
                Address::Unicast(0x02),
                0x01,
                0xDEAD_BEEF,
                FramePayload::Pong(0x0102_0304),
            ),
            Frame::with_seq(
                Address::Unicast(0x01),
                0x02,
                0x1020_3040,
                FramePayload::Ack(0x5566_7788),
            ),
            Frame::with_seq(
                Address::Unicast(0x02),
                0x01,
                0x9988_7766,
                FramePayload::ReleaseAddress(0x02),
            ),
        ];

        for frame in frames {
            let mut buffer = [0u8; MAX_ENCODED_FRAME_SIZE];
            let encoded_len = frame.encode(&mut buffer).unwrap();
            let decoded = Frame::decode(&buffer[1..encoded_len - 1]).unwrap();
            assert_eq!(decoded, frame);
        }
    }

    #[test]
    fn decode_rejects_a_buffer_shorter_than_header_plus_checksum() {
        let buffer = [0u8; Frame::HEADER_LEN + Frame::CHECKSUM_LEN - 1];
        assert_eq!(
            Frame::decode(&buffer),
            Err(crate::DecodeError::InvalidPayloadLength)
        );
    }
}
