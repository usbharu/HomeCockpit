//! HCP wire-format compatibility for devices flashed with HCP v1.
//!
//! HCP v2 uses an explicit version/tag little-endian layout. Firmware built
//! before the HCP v2 migration used postcard serialization of the same Rust
//! message types with `protocol_version = 1`. Manager remains on HCP v2 by
//! default, but decodes and emits HCP v1 for serial endpoints negotiated as
//! legacy IMCP so already-flashed devices keep working.

use hcp::{AppPacket, AppPacketKind, DisplayData, MAX_PAYLOAD_SIZE};
use heapless::Vec as HeaplessVec;
use serde::{Deserialize, Serialize};

use crate::imcp_compat::ImcpWireFormat;

pub(crate) const LEGACY_HCP_PROTOCOL_VERSION: u8 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HcpWireFormat {
    LegacyV1,
    CurrentV2,
}

impl HcpWireFormat {
    pub(crate) fn for_imcp(format: ImcpWireFormat) -> Self {
        match format {
            ImcpWireFormat::Legacy => Self::LegacyV1,
            ImcpWireFormat::Modern => Self::CurrentV2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HcpCompatError {
    UnsupportedVersion(u8),
    Invalid,
}

#[derive(Debug, Serialize, Deserialize)]
struct LegacyV1Packet {
    version: u8,
    kind: AppPacketKind,
}

pub(crate) fn decode_app_packet_compat(
    bytes: &[u8],
) -> Result<(HcpWireFormat, AppPacket), HcpCompatError> {
    if bytes.is_empty() || bytes.len() > MAX_PAYLOAD_SIZE {
        return Err(HcpCompatError::Invalid);
    }
    if bytes[0] == LEGACY_HCP_PROTOCOL_VERSION {
        let packet: LegacyV1Packet =
            postcard::from_bytes(bytes).map_err(|_| HcpCompatError::Invalid)?;
        if packet.version != LEGACY_HCP_PROTOCOL_VERSION {
            return Err(HcpCompatError::UnsupportedVersion(packet.version));
        }
        return Ok((
            HcpWireFormat::LegacyV1,
            AppPacket {
                version: packet.version,
                kind: packet.kind,
            },
        ));
    }

    hcp::decode_app_packet(bytes)
        .map(|packet| (HcpWireFormat::CurrentV2, packet))
        .map_err(|error| match error {
            hcp::AppPacketError::UnsupportedVersion(version) => {
                HcpCompatError::UnsupportedVersion(version)
            }
            _ => HcpCompatError::Invalid,
        })
}

pub(crate) fn decode_set_packet_compat(
    bytes: &[u8],
) -> Result<(HcpWireFormat, AppPacketKind), HcpCompatError> {
    let (format, packet) = decode_app_packet_compat(bytes)?;
    match packet.kind {
        AppPacketKind::DisplayData(_) => Err(HcpCompatError::Invalid),
        kind => Ok((format, kind)),
    }
}

pub(crate) fn encode_set_packet_compat(
    kind: &AppPacketKind,
    format: HcpWireFormat,
) -> Result<HeaplessVec<u8, MAX_PAYLOAD_SIZE>, String> {
    if matches!(kind, AppPacketKind::DisplayData(_)) {
        return Err("DisplayData cannot be encoded as an HCP Set packet.".to_string());
    }
    encode_packet_compat(kind, format)
}

pub(crate) fn encode_data_packet_compat(
    display: &DisplayData,
    format: HcpWireFormat,
) -> Result<HeaplessVec<u8, MAX_PAYLOAD_SIZE>, String> {
    encode_packet_compat(&AppPacketKind::DisplayData(display.clone()), format)
}

fn encode_packet_compat(
    kind: &AppPacketKind,
    format: HcpWireFormat,
) -> Result<HeaplessVec<u8, MAX_PAYLOAD_SIZE>, String> {
    match format {
        HcpWireFormat::CurrentV2 => match kind {
            AppPacketKind::DisplayData(display) => {
                hcp::encode_data_packet(display).map_err(|error| format!("{error:?}"))
            }
            kind => hcp::encode_set_packet(kind).map_err(|error| format!("{error:?}")),
        },
        HcpWireFormat::LegacyV1 => {
            let packet = LegacyV1Packet {
                version: LEGACY_HCP_PROTOCOL_VERSION,
                kind: kind.clone(),
            };
            let mut buffer = [0u8; MAX_PAYLOAD_SIZE];
            let encoded = postcard::to_slice(&packet, &mut buffer)
                .map_err(|error| format!("Failed to encode legacy HCP packet: {error:?}"))?;
            HeaplessVec::from_slice(encoded)
                .map_err(|_| "Failed to encode legacy HCP packet: payload too large".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcp::{
        ControlEvent, ControlValue, DeviceHello, DeviceKind, Version,
        CONTROL_ID_REQUEST_DEVICE_HELLO,
    };

    #[test]
    fn decodes_observed_legacy_v1_control_event() {
        // Observed on an Upper Panel DDI running legacy firmware:
        // seq=270, control_id=32, Button { pressed: true }.
        let payload = [0x01, 0x02, 0x8E, 0x02, 0x20, 0x00, 0x01];
        let (format, kind) = decode_set_packet_compat(&payload).expect("legacy control event");
        assert_eq!(format, HcpWireFormat::LegacyV1);
        assert_eq!(
            kind,
            AppPacketKind::ControlEvent(ControlEvent {
                seq: 270,
                control_id: 32,
                event: ControlValue::Button { pressed: true },
            })
        );
    }

    #[test]
    fn legacy_v1_device_hello_roundtrips_through_compat_codec() {
        let hello = DeviceHello {
            device_id: 0x0123_4567_89AB_CDEF,
            device_kind: DeviceKind::UpperPanelDdi,
            protocol_version: LEGACY_HCP_PROTOCOL_VERSION,
            firmware_version: Version {
                major: 0,
                minor: 1,
                patch: 0,
            },
            capabilities: hcp::Capabilities {
                displays: 0,
                controls: 40,
                features: 1,
            },
        };
        let kind = AppPacketKind::DeviceHello(hello.clone());
        let encoded = encode_set_packet_compat(&kind, HcpWireFormat::LegacyV1).expect("encode v1");
        assert_eq!(encoded[0], LEGACY_HCP_PROTOCOL_VERSION);
        let (format, decoded) = decode_set_packet_compat(&encoded).expect("decode v1");
        assert_eq!(format, HcpWireFormat::LegacyV1);
        assert_eq!(decoded, kind);
    }

    #[test]
    fn legacy_v1_request_device_hello_bytes_are_stable() {
        let request = AppPacketKind::ControlEvent(ControlEvent {
            seq: 0,
            control_id: CONTROL_ID_REQUEST_DEVICE_HELLO,
            event: ControlValue::RequestDeviceHello,
        });
        let encoded = encode_set_packet_compat(&request, HcpWireFormat::LegacyV1).expect("encode");
        assert_eq!(
            encoded.as_slice(),
            &[0x01, 0x02, 0x00, 0x80, 0xFE, 0x03, 0x04]
        );
        let (format, decoded) = decode_set_packet_compat(&encoded).expect("decode");
        assert_eq!(format, HcpWireFormat::LegacyV1);
        assert_eq!(decoded, request);
    }

    #[test]
    fn current_v2_packets_still_roundtrip_and_unknown_version_is_rejected() {
        let request = AppPacketKind::ControlEvent(ControlEvent {
            seq: 0,
            control_id: CONTROL_ID_REQUEST_DEVICE_HELLO,
            event: ControlValue::RequestDeviceHello,
        });
        let encoded = encode_set_packet_compat(&request, HcpWireFormat::CurrentV2).expect("encode");
        assert_eq!(encoded[0], hcp::APP_PROTOCOL_VERSION);
        let (format, decoded) = decode_set_packet_compat(&encoded).expect("decode");
        assert_eq!(format, HcpWireFormat::CurrentV2);
        assert_eq!(decoded, request);

        assert_eq!(
            decode_set_packet_compat(&[0x7F, 0x00]),
            Err(HcpCompatError::UnsupportedVersion(0x7F))
        );
    }
}
