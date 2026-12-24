use std::vec::Vec;

/// DCS-BIOS frame synchronization marker.
pub const DCS_BIOS_SYNC: [u8; 4] = [0x55; 4];
const ADDRESS_SPACE_SIZE: usize = 1 << 16;

/// One decoded DCS-BIOS memory update record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DcsBiosMemoryUpdate {
    pub address: u16,
    pub data: Vec<u8>,
}

/// Event produced while reassembling a DCS-BIOS byte stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DcsBiosStreamEvent {
    /// A new synchronization marker was seen after a frame had started.
    FrameBoundary,
    MemoryUpdate(DcsBiosMemoryUpdate),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum DecoderState {
    #[default]
    WaitingForSync,
    InFrame,
}

/// Reassembles DCS-BIOS updates from arbitrary UDP datagram boundaries.
///
/// The decoder only searches for a new synchronization marker at record
/// boundaries. While a record declared by a header is still incomplete, its
/// payload bytes (including `0x55 0x55 0x55 0x55`) are never treated as a
/// resynchronization point.
#[derive(Debug, Default)]
pub struct DcsBiosStreamDecoder {
    buffer: Vec<u8>,
    state: DecoderState,
}

impl DcsBiosStreamDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<DcsBiosStreamEvent> {
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        let mut offset = 0usize;

        loop {
            match self.state {
                DecoderState::WaitingForSync => {
                    let Some(relative_index) = self.buffer[offset..]
                        .windows(DCS_BIOS_SYNC.len())
                        .position(|window| window == DCS_BIOS_SYNC)
                    else {
                        // Keep a partial sync marker that may be completed by
                        // the next datagram chunk. Everything before the
                        // retained tail is discarded in the single drain below.
                        let available = self.buffer.len() - offset;
                        let keep = available.min(DCS_BIOS_SYNC.len() - 1);
                        offset = self.buffer.len() - keep;
                        break;
                    };
                    offset += relative_index + DCS_BIOS_SYNC.len();
                    self.state = DecoderState::InFrame;
                }
                DecoderState::InFrame => {
                    let remaining = &self.buffer[offset..];
                    if remaining.len() < 4 {
                        break;
                    }

                    if remaining[..4] == DCS_BIOS_SYNC {
                        offset += 4;
                        events.push(DcsBiosStreamEvent::FrameBoundary);
                        continue;
                    }

                    let address = u16::from_le_bytes([remaining[0], remaining[1]]);
                    let length = u16::from_le_bytes([remaining[2], remaining[3]]);
                    let length_usize = usize::from(length);

                    // A record must fit in the 16-bit DCS-BIOS address space.
                    // This rejects corrupt length fields without rejecting valid
                    // boundary records such as address 0xFFFF with length 1.
                    if usize::from(address) + length_usize > ADDRESS_SPACE_SIZE {
                        // Advance by one byte, not the whole header: a short
                        // corrupt residue may be followed immediately by a sync
                        // marker that starts within these four bytes.
                        offset += 1;
                        self.state = DecoderState::WaitingForSync;
                        continue;
                    }

                    let total = 4 + length_usize;
                    if remaining.len() < total {
                        break;
                    }

                    let data = remaining[4..total].to_vec();
                    offset += total;
                    events.push(DcsBiosStreamEvent::MemoryUpdate(DcsBiosMemoryUpdate {
                        address,
                        data,
                    }));
                }
            }
        }

        if offset > 0 {
            self.buffer.drain(..offset);
        }
        events
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn record(address: u16, payload: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&address.to_le_bytes());
        bytes.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_le_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    fn update(address: u16, data: &[u8]) -> DcsBiosStreamEvent {
        DcsBiosStreamEvent::MemoryUpdate(DcsBiosMemoryUpdate {
            address,
            data: data.to_vec(),
        })
    }

    #[test]
    fn decoder_reassembles_updates_split_across_datagrams() {
        let mut stream = DCS_BIOS_SYNC.to_vec();
        stream.extend_from_slice(&record(0x1000, &[0x34, 0x12]));
        let mut decoder = DcsBiosStreamDecoder::new();
        let mut events = Vec::new();

        for chunk in stream.chunks(1) {
            events.extend(decoder.feed(chunk));
        }

        assert_eq!(events, vec![update(0x1000, &[0x34, 0x12])]);
    }

    #[test]
    fn decoder_waits_for_an_incomplete_record_before_emitting() {
        let mut bytes = DCS_BIOS_SYNC.to_vec();
        bytes.extend_from_slice(&record(0x1000, &[0x01, 0x02, 0x03, 0x04]));
        let mut decoder = DcsBiosStreamDecoder::new();

        assert!(decoder.feed(&bytes[..9]).is_empty());
        assert!(decoder.feed(&bytes[9..11]).is_empty());
        assert_eq!(
            decoder.feed(&bytes[11..]),
            vec![update(0x1000, &[0x01, 0x02, 0x03, 0x04])]
        );
    }

    #[test]
    fn decoder_accepts_zero_length_records() {
        let mut stream = DCS_BIOS_SYNC.to_vec();
        stream.extend_from_slice(&record(0x1234, &[]));
        stream.extend_from_slice(&record(0xffff, &[]));
        let mut decoder = DcsBiosStreamDecoder::new();

        assert_eq!(
            decoder.feed(&stream),
            vec![update(0x1234, &[]), update(0xffff, &[])]
        );
    }

    #[test]
    fn decoder_handles_address_space_boundary_records() {
        let mut stream = DCS_BIOS_SYNC.to_vec();
        stream.extend_from_slice(&record(0xfffe, &[0x10, 0x20]));
        stream.extend_from_slice(&record(0xffff, &[0x30]));
        let mut decoder = DcsBiosStreamDecoder::new();

        assert_eq!(
            decoder.feed(&stream),
            vec![update(0xfffe, &[0x10, 0x20]), update(0xffff, &[0x30]),]
        );

        // A record crossing past 0xFFFF is corrupt and is skipped once the
        // next sync marker appears.
        let mut corrupt = DCS_BIOS_SYNC.to_vec();
        corrupt.extend_from_slice(&[0xff, 0xff, 0x02, 0x00]);
        corrupt.extend_from_slice(&DCS_BIOS_SYNC);
        corrupt.extend_from_slice(&record(0x2000, &[0xaa]));
        let mut decoder = DcsBiosStreamDecoder::new();
        assert_eq!(decoder.feed(&corrupt), vec![update(0x2000, &[0xaa])]);
    }

    #[test]
    fn decoder_handles_max_u16_length_without_overflow() {
        let payload = vec![0x5a; usize::from(u16::MAX)];
        let mut stream = DCS_BIOS_SYNC.to_vec();
        stream.extend_from_slice(&record(0x0000, &payload));
        let mut decoder = DcsBiosStreamDecoder::new();

        assert_eq!(decoder.feed(&stream), vec![update(0x0000, &payload)]);
    }

    #[test]
    fn decoder_does_not_resync_inside_an_incomplete_payload_containing_sync_bytes() {
        let payload = [0x55, 0x55, 0x55, 0x55, 0xaa, 0x55, 0x55, 0x55, 0x55, 0xbb];
        let mut stream = DCS_BIOS_SYNC.to_vec();
        stream.extend_from_slice(&record(0x1000, &payload));
        let mut decoder = DcsBiosStreamDecoder::new();

        // The first chunk ends right after the payload's sync-looking bytes.
        assert!(decoder.feed(&stream[..12]).is_empty());
        assert!(decoder.feed(&stream[12..17]).is_empty());
        assert_eq!(decoder.feed(&stream[17..]), vec![update(0x1000, &payload)]);
    }

    #[test]
    fn decoder_skips_noise_and_recovers_from_a_corrupt_length() {
        let mut bytes = vec![0x01, 0x02, 0x03];
        bytes.extend_from_slice(&DCS_BIOS_SYNC);
        bytes.extend_from_slice(&[0x00, 0x10, 0xff, 0xff]);
        bytes.extend_from_slice(&DCS_BIOS_SYNC);
        bytes.extend_from_slice(&record(0x2000, &[0x7f]));
        let mut decoder = DcsBiosStreamDecoder::default();

        assert_eq!(decoder.feed(&bytes), vec![update(0x2000, &[0x7f])]);
    }

    #[test]
    fn decoder_preserves_sync_after_a_two_byte_corrupt_residue() {
        let mut bytes = DCS_BIOS_SYNC.to_vec();
        bytes.extend_from_slice(&[0x00, 0xff]);
        bytes.extend_from_slice(&DCS_BIOS_SYNC);
        bytes.extend_from_slice(&record(0x2000, &[0x7f]));
        let mut decoder = DcsBiosStreamDecoder::new();

        assert_eq!(decoder.feed(&bytes), vec![update(0x2000, &[0x7f])]);
    }

    #[test]
    fn decoder_preserves_sync_after_a_three_byte_corrupt_residue() {
        let mut bytes = DCS_BIOS_SYNC.to_vec();
        bytes.extend_from_slice(&[0x00, 0xff, 0x02]);
        bytes.extend_from_slice(&DCS_BIOS_SYNC);
        bytes.extend_from_slice(&record(0x2000, &[0x7f]));
        let mut decoder = DcsBiosStreamDecoder::new();

        assert_eq!(decoder.feed(&bytes), vec![update(0x2000, &[0x7f])]);
    }

    #[test]
    fn decoder_accepts_and_rejects_the_u16_length_boundary_by_address() {
        let payload = vec![0x5a; usize::from(u16::MAX)];
        let mut accepted = DCS_BIOS_SYNC.to_vec();
        accepted.extend_from_slice(&record(0x0001, &payload));
        let mut decoder = DcsBiosStreamDecoder::new();
        assert_eq!(
            decoder.feed(&accepted),
            vec![DcsBiosStreamEvent::MemoryUpdate(DcsBiosMemoryUpdate {
                address: 0x0001,
                data: payload,
            })]
        );

        let mut rejected = DCS_BIOS_SYNC.to_vec();
        rejected.extend_from_slice(&[0x02, 0x00, 0xff, 0xff]);
        rejected.extend_from_slice(&DCS_BIOS_SYNC);
        rejected.extend_from_slice(&record(0x2000, &[0x7f]));
        let mut decoder = DcsBiosStreamDecoder::new();
        assert_eq!(decoder.feed(&rejected), vec![update(0x2000, &[0x7f])]);
    }

    #[test]
    fn decoder_emits_frame_boundaries_between_sync_markers() {
        let mut bytes = DCS_BIOS_SYNC.to_vec();
        bytes.extend_from_slice(&record(0x1000, &[0xaa]));
        bytes.extend_from_slice(&record(0x1010, &[0xbb]));
        bytes.extend_from_slice(&DCS_BIOS_SYNC);
        bytes.extend_from_slice(&record(0x1020, &[0xcc]));
        let mut decoder = DcsBiosStreamDecoder::new();

        assert_eq!(
            decoder.feed(&bytes),
            vec![
                update(0x1000, &[0xaa]),
                update(0x1010, &[0xbb]),
                DcsBiosStreamEvent::FrameBoundary,
                update(0x1020, &[0xcc]),
            ]
        );
    }
}
