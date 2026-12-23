use crate::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParserState {
    /// SOF (0xFE) を探している
    WaitingForSof,
    /// SOF を受信し、データ (と EOF) を待っている
    Receiving,
}

impl<'rx_buf, 'frame_buf> FrameParser<'rx_buf, 'frame_buf> {
    /// 新しいパーサーを作成する
    ///
    /// # 引数
    /// * `rx_buffer` - UARTなどからの生データを蓄積するバッファ
    /// * `frame_buffer` - スタッフィング解除後のフレームを格納するバッファ
    pub fn new(rx_buffer: &'rx_buf mut [u8], frame_buffer: &'frame_buf mut [u8]) -> Self {
        Self {
            rx_buffer,
            rx_len: 0,
            rx_scan_pos: 0,
            frame_buffer,
            frame_len: 0,
            state: ParserState::WaitingForSof,
            is_escaping: false,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.rx_len = 0;
        self.rx_scan_pos = 0;
        self.frame_len = 0;
        self.state = ParserState::WaitingForSof;
        self.is_escaping = false;
    }

    /// rx_buffer の末尾に新しいデータを追加（書き込み）する
    pub fn write_data(&mut self, new_data: &[u8]) -> Result<usize, DecodeError> {
        // 1. バッファを整理 (もし rx_scan_pos > 0 ならデータを詰める)
        self.consume_rx_buffer();

        // 2. 空き容量を計算
        let free_space = self.rx_buffer.len() - self.rx_len;
        if new_data.len() > free_space {
            // A malformed or indefinitely incomplete frame must not pin the
            // parser forever. Discard the partial frame and retain the newest
            // input so a later SOF can resynchronize the stream.
            self.reset();
            let kept_len = new_data.len().min(self.rx_buffer.len());
            let kept_start = new_data.len() - kept_len;
            self.rx_buffer[..kept_len].copy_from_slice(&new_data[kept_start..]);
            self.rx_len = kept_len;
            return Err(DecodeError::FrameBufferTooSmall);
        }

        // 3. データをバッファの末尾にコピー
        self.rx_buffer[self.rx_len..self.rx_len + new_data.len()].copy_from_slice(new_data);
        self.rx_len += new_data.len();
        Ok(new_data.len())
    }

    /// rx_buffer を解析し、次の有効なフレームを返す
    /// (ライフタイム 'b は 'frame_buf に依存)
    pub fn next_frame<'b>(&'b mut self) -> Option<Result<Frame, DecodeError>>
    where
        'frame_buf: 'b,
    {
        while self.rx_scan_pos < self.rx_len {
            let byte = self.rx_buffer[self.rx_scan_pos];
            self.rx_scan_pos += 1; // バイトを消費

            match self.state {
                ParserState::WaitingForSof => {
                    if byte == SOF {
                        // SOF受信。受信モードへ移行
                        self.state = ParserState::Receiving;
                        self.frame_len = 0;
                        self.is_escaping = false;
                    }
                    // SOF以外は無視 (同期ズレ)
                }

                ParserState::Receiving => {
                    if self.is_escaping {
                        // ESC の後に現れるのは、予約バイトを XOR した3種類だけ。
                        // それ以外を受け入れると、壊れたフレームを別の内容として
                        // 正常扱いしてしまう。
                        let is_valid_escape = byte == (SOF ^ ESC_XOR)
                            || byte == (EOF ^ ESC_XOR)
                            || byte == (ESC ^ ESC_XOR);
                        self.is_escaping = false;

                        if !is_valid_escape {
                            // SOF は現在の壊れたフレームを破棄し、次のフレームの
                            // 開始として再利用する。EOF/通常バイトの場合は、次の
                            // SOF まで待機する。
                            if byte == SOF {
                                self.state = ParserState::Receiving;
                                self.frame_len = 0;
                            } else {
                                self.reset_frame_state();
                            }
                            return Some(Err(DecodeError::InvalidEscapeSequence));
                        }

                        if let Err(error) = self.push_frame_byte(Self::unstuff(byte)) {
                            return Some(Err(error));
                        }
                        continue;
                    }

                    match byte {
                        SOF => {
                            // 予期せぬ SOF。破損したフレームを破棄し、ここから
                            // 新しいフレームとして再同期する。
                            self.frame_len = 0;
                        }
                        EOF => {
                            // EOF受信。フレーム終端
                            self.state = ParserState::WaitingForSof;

                            // frame_buffer (アンスタッフィング済み) をデコード
                            let decode_slice = &self.frame_buffer[..self.frame_len];

                            // 'b のライフタイムで返す
                            return Some(Frame::decode(decode_slice));
                        }
                        ESC => {
                            self.is_escaping = true;
                        }
                        _ => {
                            if let Err(error) = self.push_frame_byte(byte) {
                                return Some(Err(error));
                            }
                        }
                    }
                }
            }
        }

        // データ不足 (ループを抜けた)
        None
    }

    /// Returns whether the buffered input contains a complete frame.
    ///
    /// This is intentionally a read-only lookahead. It lets a transport
    /// consumer drain frames that arrived in the same read without confusing
    /// an incomplete frame with an empty parser.
    pub fn has_complete_frame(&self) -> bool {
        let mut state = self.state;
        let mut is_escaping = self.is_escaping;

        for &byte in &self.rx_buffer[self.rx_scan_pos..self.rx_len] {
            match state {
                ParserState::WaitingForSof => {
                    if byte == SOF {
                        state = ParserState::Receiving;
                        is_escaping = false;
                    }
                }
                ParserState::Receiving => {
                    if is_escaping {
                        is_escaping = false;
                        continue;
                    }

                    match byte {
                        SOF => {}
                        EOF => return true,
                        ESC => is_escaping = true,
                        _ => {}
                    }
                }
            }
        }

        false
    }

    /// Valid escaped bytes are `reserved ^ ESC_XOR`, which clears bit 0x20.
    /// Replacing `^` with `|` sets that same bit, so the mutant is excluded.
    fn unstuff(byte: u8) -> u8 {
        byte ^ ESC_XOR
    }

    fn push_frame_byte(&mut self, byte: u8) -> Result<(), DecodeError> {
        if self.frame_len >= self.frame_buffer.len() {
            // アンスタッフィング後バッファが溢れた
            // フレームが長すぎる (破損)
            self.reset_frame_state();
            return Err(DecodeError::FrameBufferTooSmall);
        }

        self.frame_buffer[self.frame_len] = byte;
        self.frame_len += 1;
        Ok(())
    }

    fn reset_frame_state(&mut self) {
        self.state = ParserState::WaitingForSof;
        self.frame_len = 0;
        self.is_escaping = false;
    }

    /// rx_buffer の消費済み領域 (0..rx_scan_pos) を破棄し、
    /// 有効なデータ (rx_scan_pos..rx_len) をバッファの先頭に移動する
    pub fn consume_rx_buffer(&mut self) {
        if self.rx_scan_pos > 0 {
            self.rx_buffer.copy_within(self.rx_scan_pos..self.rx_len, 0);
            self.rx_len -= self.rx_scan_pos;
            self.rx_scan_pos = 0;
        }
    }
}

/// ストリーミングデコード用のパーサー (SOF/EOF/スタッフィング対応)
///
/// 2つのバッファ (生受信用, フレーム解析用) を使って動作します
pub struct FrameParser<'rx_buf, 'frame_buf> {
    // --- 生データ (スタッフィング済み) 用 ---
    rx_buffer: &'rx_buf mut [u8],
    rx_len: usize,
    /// rx_buffer 内の、次に解析を開始する位置
    rx_scan_pos: usize,

    // --- 解析データ (アンスタッフィング後) 用 ---
    frame_buffer: &'frame_buf mut [u8],
    /// frame_buffer 内の有効なデータ長
    frame_len: usize,

    state: ParserState,
    /// ESC (0xFD) を受信した直後か
    is_escaping: bool,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::frame::{Address, Frame, FramePayload, MAX_ENCODED_FRAME_SIZE, MAX_FRAME_SIZE};

    fn encode(frame: &Frame) -> std::vec::Vec<u8> {
        let mut buffer = [0u8; MAX_ENCODED_FRAME_SIZE];
        let len = frame.encode(&mut buffer).unwrap();
        buffer[..len].to_vec()
    }

    fn raw_wire(frame_type: u8, payload: &[u8]) -> std::vec::Vec<u8> {
        let mut logical = std::vec::Vec::new();
        logical.extend_from_slice(&[0x02, 0x01, frame_type, 0, 0, 0, 0]);
        let length = u16::try_from(payload.len()).unwrap();
        logical.extend_from_slice(&length.to_le_bytes());
        logical.extend_from_slice(payload);
        let checksum = logical.iter().fold(0u8, |acc, &byte| acc ^ byte);
        logical.push(checksum);

        let mut wire = std::vec::Vec::new();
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
        wire
    }

    fn parse_all(bytes: &[u8]) -> std::vec::Vec<Result<Frame, DecodeError>> {
        let mut rx = [0u8; MAX_ENCODED_FRAME_SIZE * 2];
        let mut frame_buffer = [0u8; MAX_FRAME_SIZE];
        let mut parser = FrameParser::new(&mut rx, &mut frame_buffer);
        parser.write_data(bytes).unwrap();
        let mut results = std::vec::Vec::new();
        while let Some(result) = parser.next_frame() {
            results.push(result);
        }
        results
    }

    fn valid_data_frame() -> Frame {
        Frame::with_seq(
            Address::Unicast(0x02),
            0x01,
            7,
            FramePayload::Data(heapless::Vec::from_slice(&[0x42]).unwrap()),
        )
    }

    #[test]
    fn unknown_frame_type_is_rejected_and_following_frame_resyncs() {
        let valid = valid_data_frame();
        let mut stream = raw_wire(0x7F, &[]);
        stream.extend(encode(&valid));

        assert_eq!(
            parse_all(&stream),
            std::vec![Err(DecodeError::UnknownFrameType(0x7F)), Ok(valid),]
        );
    }

    #[test]
    fn invalid_payload_length_is_rejected_and_following_frame_resyncs() {
        let valid = valid_data_frame();
        let mut stream = raw_wire(0, &[0x01]);
        stream.extend(encode(&valid));

        assert_eq!(
            parse_all(&stream),
            std::vec![Err(DecodeError::InvalidPayloadLength), Ok(valid)]
        );
    }

    #[test]
    fn frame_buffer_overflow_is_rejected_and_following_frame_resyncs() {
        let ping = Frame::with_seq(Address::Unicast(0x02), 0x01, 1, FramePayload::Ping);
        let mut rx = [0u8; 64];
        let mut frame_buffer = [0u8; 10];
        let mut parser = FrameParser::new(&mut rx, &mut frame_buffer);

        let mut stream = raw_wire(5, &[0x41]);
        stream.extend(encode(&ping));
        parser.write_data(&stream).unwrap();

        assert_eq!(
            parser.next_frame(),
            Some(Err(DecodeError::FrameBufferTooSmall))
        );
        assert_eq!(parser.next_frame(), Some(Ok(ping)));
    }

    #[test]
    fn oversized_payload_is_rejected_and_following_frame_resyncs() {
        let valid = valid_data_frame();
        let oversized = [0x41u8; MAX_PAYLOAD_SIZE + 1];
        let mut stream = raw_wire(5, &oversized);
        stream.extend(encode(&valid));

        assert_eq!(
            parse_all(&stream),
            std::vec![Err(DecodeError::FrameBufferTooSmall), Ok(valid)]
        );
    }

    #[test]
    fn invalid_escape_sequence_is_rejected_and_following_frame_resyncs() {
        let valid = valid_data_frame();
        let mut stream = std::vec![SOF, 0x02, ESC, 0x00];
        stream.extend(encode(&valid));

        assert_eq!(
            parse_all(&stream),
            std::vec![Err(DecodeError::InvalidEscapeSequence), Ok(valid)]
        );
    }

    #[test]
    fn invalid_escape_sequence_followed_by_sof_restarts_at_that_sof() {
        let valid = valid_data_frame();
        let mut stream = std::vec![SOF, ESC];
        stream.extend(encode(&valid));

        assert_eq!(
            parse_all(&stream),
            std::vec![Err(DecodeError::InvalidEscapeSequence), Ok(valid)]
        );
    }

    #[test]
    fn rx_buffer_overflow_retains_the_newest_bytes_for_resync() {
        let valid = valid_data_frame();
        let encoded = encode(&valid);
        let mut rx = std::vec![0u8; encoded.len()];
        let mut frame_buffer = [0u8; MAX_FRAME_SIZE];
        let mut parser = FrameParser::new(&mut rx, &mut frame_buffer);

        let mut input = std::vec![0xAA; 4];
        input.extend_from_slice(&encoded);
        assert_eq!(
            parser.write_data(&input),
            Err(DecodeError::FrameBufferTooSmall)
        );
        assert!(parser.has_complete_frame());
        assert_eq!(parser.next_frame(), Some(Ok(valid)));
        assert!(!parser.has_complete_frame());
        assert_eq!(parser.next_frame(), None);
    }

    #[test]
    fn has_complete_frame_stays_consistent_with_next_frame() {
        let first = Frame::with_seq(Address::Unicast(0x02), 0x01, 10, FramePayload::Ping);
        let second = valid_data_frame();
        let first_bytes = encode(&first);
        let second_bytes = encode(&second);
        let mut rx = [0u8; MAX_ENCODED_FRAME_SIZE * 2];
        let mut frame_buffer = [0u8; MAX_FRAME_SIZE];
        let mut parser = FrameParser::new(&mut rx, &mut frame_buffer);

        parser
            .write_data(&first_bytes[..first_bytes.len() - 1])
            .unwrap();
        assert!(!parser.has_complete_frame());
        assert_eq!(parser.next_frame(), None);

        parser
            .write_data(&first_bytes[first_bytes.len() - 1..])
            .unwrap();
        assert!(parser.has_complete_frame());
        assert_eq!(parser.next_frame(), Some(Ok(first)));
        assert!(!parser.has_complete_frame());
        assert_eq!(parser.next_frame(), None);

        parser
            .write_data(&second_bytes[..second_bytes.len() - 1])
            .unwrap();
        assert!(!parser.has_complete_frame());
        assert_eq!(parser.next_frame(), None);

        parser
            .write_data(&second_bytes[second_bytes.len() - 1..])
            .unwrap();
        assert!(parser.has_complete_frame());
        assert_eq!(parser.next_frame(), Some(Ok(second)));
        assert!(!parser.has_complete_frame());
        assert_eq!(parser.next_frame(), None);

        let mut corrupted = encode(&valid_data_frame());
        let checksum_index = corrupted.len() - 2;
        corrupted[checksum_index] ^= 0x01;
        parser.write_data(&corrupted).unwrap();
        assert!(parser.has_complete_frame());
        assert_eq!(parser.next_frame(), Some(Err(DecodeError::InvalidChecksum)));
        assert!(!parser.has_complete_frame());
        assert_eq!(parser.next_frame(), None);
    }
}
