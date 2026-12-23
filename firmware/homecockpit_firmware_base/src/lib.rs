#![cfg_attr(not(test), no_std)]

use hcp::{
    APP_PROTOCOL_VERSION, AppPacketError, AppPacketKind, Capabilities, ControlEvent, ControlValue,
    DeviceHello, DeviceKind, DisplayData, Version, decode_data_packet, decode_set_packet,
    encode_set_packet,
};
use imcp::frame::{Address, Frame, FramePayload};

pub const IMCP_MASTER_ADDRESS: u8 = 0x01;
// `1 << 0` and `1 >> 0` are both 1. That operator mutant is excluded in
// `.cargo/mutants.toml`.
pub const FEATURE_CONTROL_EVENTS: u32 = 1 << 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum FirmwareBaseError {
    Packet(AppPacketError),
    DeviceAddressUnassigned,
    InvalidAddress(u8),
}

/// Per-device runtime state for IMCP addressing and HCP sequencing.
///
/// `last_display_seq` is a single sequence value for the whole device, not one
/// value per `DisplayTarget`; all `Screen` and `Indicator` updates share the
/// same monotonic sequence space and stale-filter state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct DeviceRuntimeState {
    address: Option<u8>,
    next_control_seq: u16,
    /// Last accepted `DisplayData.seq` for this device (shared across all
    /// `DisplayTarget` values). Reset to `None` on assign and release.
    last_display_seq: Option<u16>,
}

impl DeviceRuntimeState {
    pub const fn new() -> Self {
        Self {
            address: None,
            next_control_seq: 0,
            last_display_seq: None,
        }
    }

    pub fn address(&self) -> Option<u8> {
        self.address
    }

    /// Assign a client address in `0x02..=0xFE`.
    ///
    /// Reserved values (`0x00`, `0x01`, `0xFF`) return
    /// `FirmwareBaseError::InvalidAddress` without changing state. A successful
    /// assignment resets both `next_control_seq` and the device-wide
    /// `last_display_seq`.
    pub fn assign_address(&mut self, address: u8) -> Result<(), FirmwareBaseError> {
        if !is_client_address(address) {
            return Err(FirmwareBaseError::InvalidAddress(address));
        }
        self.address = Some(address);
        self.next_control_seq = 0;
        self.last_display_seq = None;
        Ok(())
    }

    /// Release the assigned address and reset both sequence states.
    ///
    /// Returns `None` when the device is not assigned. The device-wide
    /// `last_display_seq` is cleared whenever an address is released.
    pub fn release_address(&mut self) -> Option<u8> {
        let address = self.address.take()?;
        self.next_control_seq = 0;
        self.last_display_seq = None;
        Some(address)
    }

    pub fn take_next_control_seq(&mut self) -> Result<u16, FirmwareBaseError> {
        if self.address.is_none() {
            return Err(FirmwareBaseError::DeviceAddressUnassigned);
        }

        let seq = self.next_control_seq;
        self.next_control_seq = self.next_control_seq.wrapping_add(1);
        Ok(seq)
    }

    /// Apply the device-wide display sequence check.
    ///
    /// All `DisplayTarget` variants (`Screen` and `Indicator`) share this one
    /// `last_display_seq`; a newer sequence supersedes the previous accepted
    /// sequence for the device as a whole, and only an accepted update advances
    /// it.
    pub fn accept_display_data(&mut self, display: &DisplayData) -> bool {
        let accepted = self
            .last_display_seq
            .is_none_or(|previous| display.supersedes(previous));
        if accepted {
            self.last_display_seq = Some(display.seq);
        }
        accepted
    }
}

impl Default for DeviceRuntimeState {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct DeviceDescriptor {
    pub device_id: u64,
    pub device_kind: DeviceKind,
    pub firmware_version: Version,
    pub capabilities: Capabilities,
}

impl DeviceDescriptor {
    pub fn protocol_version(&self) -> u8 {
        // Keep this tied to APP_PROTOCOL_VERSION (currently HCP v2).
        APP_PROTOCOL_VERSION
    }
}

const IMCP_UNASSIGNED_ADDRESS: u8 = 0x00;
const IMCP_CLIENT_ADDRESS_START: u8 = 0x02;
const IMCP_CLIENT_ADDRESS_END: u8 = 0xFE;

fn is_client_address(address: u8) -> bool {
    (IMCP_CLIENT_ADDRESS_START..=IMCP_CLIENT_ADDRESS_END).contains(&address)
}

pub fn control_id_from_matrix_position(row: u8, column: u8, columns: u8) -> Option<u16> {
    if column >= columns {
        return None;
    }
    u16::from(row)
        .checked_mul(u16::from(columns))?
        .checked_add(u16::from(column))
}

/// Assign the runtime address from a `SetAddress` frame.
///
/// Precondition: callers pass only frames that have already been accepted by
/// `imcp::ImcpClient::read_tick` for the current client state (`NotReady`,
/// `Joining(own_id)`, or `Ready`) and whose `SetAddress.id` matched the
/// expected join/session id. This helper keeps the existing API compatible
/// while re-validating the master source, unassigned destination
/// (`Address::Unicast(0x00)`), payload kind, and the `0x02..=0xFE` client
/// address range. Frames failing those checks return `None` unchanged.
pub fn try_assign_address_from_frame(state: &mut DeviceRuntimeState, frame: &Frame) -> Option<u8> {
    if frame.from_address() != IMCP_MASTER_ADDRESS {
        return None;
    }
    if frame.to_address() != Address::Unicast(IMCP_UNASSIGNED_ADDRESS) {
        return None;
    }
    match frame.payload() {
        FramePayload::SetAddress { address, .. } => {
            state.assign_address(*address).ok()?;
            Some(*address)
        }
        _ => None,
    }
}

pub fn try_release_address_from_frame(state: &mut DeviceRuntimeState, frame: &Frame) -> Option<u8> {
    if frame.from_address() != IMCP_MASTER_ADDRESS {
        return None;
    }
    let current = state.address()?;
    if frame.to_address() != Address::Unicast(current) {
        return None;
    }
    match frame.payload() {
        FramePayload::ReleaseAddress(address) if *address == current => state.release_address(),
        _ => None,
    }
}

pub fn build_device_hello_packet(descriptor: DeviceDescriptor) -> AppPacketKind {
    AppPacketKind::DeviceHello(DeviceHello {
        device_id: descriptor.device_id,
        device_kind: descriptor.device_kind,
        protocol_version: descriptor.protocol_version(),
        firmware_version: descriptor.firmware_version,
        capabilities: descriptor.capabilities,
    })
}

pub fn build_button_control_event(
    state: &mut DeviceRuntimeState,
    control_id: u16,
    pressed: bool,
) -> Result<AppPacketKind, FirmwareBaseError> {
    let seq = state.take_next_control_seq()?;
    Ok(AppPacketKind::ControlEvent(ControlEvent {
        seq,
        control_id,
        event: ControlValue::Button { pressed },
    }))
}

pub fn encode_set_frame(
    from_address: u8,
    kind: &AppPacketKind,
) -> Result<Frame, FirmwareBaseError> {
    let payload = encode_set_packet(kind).map_err(FirmwareBaseError::Packet)?;
    Ok(Frame::new(
        Address::Unicast(IMCP_MASTER_ADDRESS),
        from_address,
        FramePayload::Set(payload),
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct AppliedDisplay {
    pub data: DisplayData,
    pub accepted: bool,
}

/// Result of applying a display update or `RequestDeviceHello` from one frame.
///
/// Direct connections have no hub that rewrites the source address, so these
/// application commands apply only when the frame comes from the IMCP master.
/// IMCP itself still delivers `Data` and `Set` from other stations.
///
/// Destination filtering (broadcast or unicast to this device's assigned
/// address) is performed before calling by `ImcpClient::read_tick`; this
/// effect type only records master-originated application commands for an
/// already-addressed device.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct MasterApplicationEffect {
    pub display: Option<AppliedDisplay>,
    pub queue_device_hello: bool,
}

impl MasterApplicationEffect {
    pub const fn none() -> Self {
        Self {
            display: None,
            queue_device_hello: false,
        }
    }
}

/// Apply master-originated application commands to an assigned device.
///
/// Destination filtering (broadcast or unicast to the assigned address) is
/// expected to have been performed by `ImcpClient::read_tick` before this call.
/// This function early-returns when the source is not the IMCP master or when
/// no address is assigned, avoiding HCP payload decoding in that case.
pub fn apply_master_application_frame(
    state: &mut DeviceRuntimeState,
    frame: &Frame,
) -> MasterApplicationEffect {
    if frame.from_address() != IMCP_MASTER_ADDRESS || state.address().is_none() {
        return MasterApplicationEffect::none();
    }

    let mut effect = MasterApplicationEffect::none();
    if let FramePayload::Set(payload) = frame.payload()
        && let Ok(AppPacketKind::ControlEvent(ControlEvent {
            control_id: hcp::CONTROL_ID_REQUEST_DEVICE_HELLO,
            event: ControlValue::RequestDeviceHello,
            ..
        })) = decode_set_packet(payload.as_slice())
    {
        effect.queue_device_hello = true;
    }

    if let FramePayload::Data(payload) = frame.payload()
        && let Ok(data) = decode_data_packet(payload.as_slice())
    {
        let accepted = state.accept_display_data(&data);
        effect.display = Some(AppliedDisplay { data, accepted });
    }

    effect
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn device_runtime_state_resets_sequence_on_address_assignment() {
        let mut state = DeviceRuntimeState::new();
        state.assign_address(0x20).unwrap();
        assert_eq!(state.take_next_control_seq().unwrap(), 0);
        assert_eq!(state.take_next_control_seq().unwrap(), 1);

        state.assign_address(0x21).unwrap();
        assert_eq!(state.address(), Some(0x21));
        assert_eq!(state.take_next_control_seq().unwrap(), 0);
    }

    #[test]
    fn release_address_clears_the_runtime_address_and_sequences() {
        let mut state = DeviceRuntimeState::new();
        state.assign_address(0x22).unwrap();
        assert_eq!(state.take_next_control_seq().unwrap(), 0);

        let release = Frame::new(
            Address::Unicast(0x22),
            IMCP_MASTER_ADDRESS,
            FramePayload::ReleaseAddress(0x22),
        );
        let wrong_address = Frame::new(
            Address::Unicast(0x22),
            IMCP_MASTER_ADDRESS,
            FramePayload::ReleaseAddress(0x23),
        );
        assert_eq!(
            try_release_address_from_frame(&mut state, &wrong_address),
            None
        );
        assert_eq!(state.address(), Some(0x22));
        assert_eq!(state.take_next_control_seq().unwrap(), 1);

        assert_eq!(
            try_release_address_from_frame(&mut state, &release),
            Some(0x22)
        );
        assert_eq!(state.address(), None);
        assert!(state.take_next_control_seq().is_err());
        assert_eq!(try_release_address_from_frame(&mut state, &release), None);
    }

    #[test]
    fn button_control_event_uses_runtime_sequence() {
        let mut state = DeviceRuntimeState::new();
        state.assign_address(0x02).unwrap();

        let packet = build_button_control_event(&mut state, 7, true).unwrap();
        assert_eq!(
            packet,
            AppPacketKind::ControlEvent(ControlEvent {
                seq: 0,
                control_id: 7,
                event: ControlValue::Button { pressed: true },
            })
        );
    }

    #[test]
    fn display_sequence_accepts_newer_and_rejects_older_packets() {
        let mut state = DeviceRuntimeState::new();
        let newer = hcp::DisplayData {
            seq: 4,
            target: hcp::DisplayTarget::Screen(0),
            payload: hcp::DisplayPayload::Bytes {
                encoding: hcp::ByteEncoding::Utf8Text,
                data: Default::default(),
            },
        };
        let older = hcp::DisplayData {
            seq: 3,
            ..newer.clone()
        };

        assert!(state.accept_display_data(&newer));
        assert!(!state.accept_display_data(&older));
    }

    #[test]
    fn encode_set_frame_targets_master() {
        let frame = encode_set_frame(
            0x22,
            &build_device_hello_packet(DeviceDescriptor {
                device_id: 0x0123_4567_89AB_CDEF,
                device_kind: DeviceKind::ButtonPanel,
                firmware_version: Version {
                    major: 1,
                    minor: 0,
                    patch: 0,
                },
                capabilities: Capabilities {
                    displays: 1,
                    controls: 8,
                    features: FEATURE_CONTROL_EVENTS,
                },
            }),
        )
        .unwrap();

        assert_eq!(frame.to_address(), Address::Unicast(IMCP_MASTER_ADDRESS));
        assert_eq!(frame.from_address(), 0x22);
        assert!(matches!(frame.payload(), FramePayload::Set(_)));
    }

    fn display_frame(to: Address, from: u8, seq: u16) -> Frame {
        let display = hcp::DisplayData {
            seq,
            target: hcp::DisplayTarget::Screen(0),
            payload: hcp::DisplayPayload::Bytes {
                encoding: hcp::ByteEncoding::Utf8Text,
                data: Default::default(),
            },
        };
        let payload = hcp::encode_data_packet(&display).unwrap();
        Frame::new(to, from, FramePayload::Data(payload))
    }

    fn hello_request_frame(to: Address, from: u8, control_id: u16) -> Frame {
        let payload = encode_set_packet(&AppPacketKind::ControlEvent(ControlEvent {
            seq: 1,
            control_id,
            event: ControlValue::RequestDeviceHello,
        }))
        .unwrap();
        Frame::new(to, from, FramePayload::Set(payload))
    }

    #[test]
    fn non_master_frames_do_not_update_display_or_queue_hello() {
        let mut state = DeviceRuntimeState::new();
        state.assign_address(0x22).unwrap();
        let assigned = Address::Unicast(0x22);

        assert_eq!(
            apply_master_application_frame(&mut state, &display_frame(assigned, 0x02, 4)),
            MasterApplicationEffect::none()
        );
        let accepted =
            apply_master_application_frame(&mut state, &display_frame(assigned, 0x01, 4));
        assert_eq!(
            accepted.display.as_ref().map(|display| display.accepted),
            Some(true)
        );
        assert!(!accepted.queue_device_hello);

        let repeated =
            apply_master_application_frame(&mut state, &display_frame(assigned, 0x01, 4));
        assert_eq!(
            repeated.display.as_ref().map(|display| display.accepted),
            Some(false)
        );

        assert_eq!(
            apply_master_application_frame(&mut state, &display_frame(Address::Broadcast, 0x02, 5)),
            MasterApplicationEffect::none()
        );
        let newer = apply_master_application_frame(
            &mut state,
            &display_frame(Address::Broadcast, IMCP_MASTER_ADDRESS, 5),
        );
        assert_eq!(
            newer.display.as_ref().map(|display| display.accepted),
            Some(true)
        );

        assert_eq!(
            apply_master_application_frame(
                &mut state,
                &hello_request_frame(assigned, 0x02, hcp::CONTROL_ID_REQUEST_DEVICE_HELLO)
            ),
            MasterApplicationEffect::none()
        );
        let hello = apply_master_application_frame(
            &mut state,
            &hello_request_frame(
                assigned,
                IMCP_MASTER_ADDRESS,
                hcp::CONTROL_ID_REQUEST_DEVICE_HELLO,
            ),
        );
        assert!(hello.queue_device_hello);
        assert!(hello.display.is_none());
        assert_eq!(
            apply_master_application_frame(
                &mut state,
                &hello_request_frame(assigned, 0x01, 0x0001)
            ),
            MasterApplicationEffect::none()
        );
    }

    #[test]
    fn request_device_hello_without_address_does_not_queue() {
        let mut state = DeviceRuntimeState::new();
        let effect = apply_master_application_frame(
            &mut state,
            &hello_request_frame(
                Address::Unicast(0x22),
                IMCP_MASTER_ADDRESS,
                hcp::CONTROL_ID_REQUEST_DEVICE_HELLO,
            ),
        );
        assert_eq!(effect, MasterApplicationEffect::none());
    }

    #[test]
    fn assign_address_rejects_reserved_addresses() {
        let mut state = DeviceRuntimeState::new();
        for invalid in [0x00, 0x01, 0xFF] {
            assert_eq!(
                state.assign_address(invalid),
                Err(FirmwareBaseError::InvalidAddress(invalid))
            );
            assert_eq!(state.address(), None);
        }

        state.assign_address(0x02).unwrap();
        assert_eq!(state.take_next_control_seq().unwrap(), 0);
        let display = hcp::DisplayData {
            seq: 9,
            target: hcp::DisplayTarget::Screen(0),
            payload: hcp::DisplayPayload::Bytes {
                encoding: hcp::ByteEncoding::Utf8Text,
                data: Default::default(),
            },
        };
        assert!(state.accept_display_data(&display));
        assert_eq!(state.next_control_seq, 1);
        assert_eq!(state.last_display_seq, Some(9));

        assert_eq!(
            state.assign_address(0x00),
            Err(FirmwareBaseError::InvalidAddress(0x00))
        );
        assert_eq!(
            state.assign_address(0x01),
            Err(FirmwareBaseError::InvalidAddress(0x01))
        );
        assert_eq!(
            state.assign_address(0xFF),
            Err(FirmwareBaseError::InvalidAddress(0xFF))
        );
        assert_eq!(state.address(), Some(0x02));
        assert_eq!(state.next_control_seq, 1);
        assert_eq!(state.last_display_seq, Some(9));

        assert_eq!(state.assign_address(0xFE), Ok(()));
        assert_eq!(state.address(), Some(0xFE));
        assert_eq!(state.next_control_seq, 0);
        assert_eq!(state.last_display_seq, None);
    }

    #[test]
    fn try_assign_address_from_frame_rejects_invalid_sources_targets_and_addresses() {
        let mut state = DeviceRuntimeState::new();
        let wrong_source = Frame::new(
            Address::Unicast(0x00),
            0x02,
            FramePayload::SetAddress {
                address: 0x05,
                id: 1,
            },
        );
        assert_eq!(
            try_assign_address_from_frame(&mut state, &wrong_source),
            None
        );
        assert_eq!(state.address(), None);

        let non_set_address = Frame::new(
            Address::Unicast(0x00),
            IMCP_MASTER_ADDRESS,
            FramePayload::Ping,
        );
        assert_eq!(
            try_assign_address_from_frame(&mut state, &non_set_address),
            None
        );
        assert_eq!(state.address(), None);

        for to in [Address::Unicast(0x05), Address::Broadcast] {
            let wrong_target = Frame::new(
                to,
                IMCP_MASTER_ADDRESS,
                FramePayload::SetAddress {
                    address: 0x05,
                    id: 2,
                },
            );
            assert_eq!(
                try_assign_address_from_frame(&mut state, &wrong_target),
                None
            );
            assert_eq!(state.address(), None);
        }

        for invalid in [0x00u8, 0x01, 0xFF] {
            let reserved = Frame::new(
                Address::Unicast(0x00),
                IMCP_MASTER_ADDRESS,
                FramePayload::SetAddress {
                    address: invalid,
                    id: 3,
                },
            );
            assert_eq!(try_assign_address_from_frame(&mut state, &reserved), None);
            assert_eq!(state.address(), None);
        }

        let valid = Frame::new(
            Address::Unicast(0x00),
            IMCP_MASTER_ADDRESS,
            FramePayload::SetAddress {
                address: 0xFE,
                id: 4,
            },
        );
        assert_eq!(
            try_assign_address_from_frame(&mut state, &valid),
            Some(0xFE)
        );
        assert_eq!(state.address(), Some(0xFE));
    }

    #[test]
    fn release_address_requires_matching_unicast_destination() {
        let mut unassigned = DeviceRuntimeState::new();
        let unassigned_release = Frame::new(
            Address::Unicast(0x00),
            IMCP_MASTER_ADDRESS,
            FramePayload::ReleaseAddress(0x00),
        );
        assert_eq!(
            try_release_address_from_frame(&mut unassigned, &unassigned_release),
            None
        );
        assert_eq!(unassigned.address(), None);

        let mut state = DeviceRuntimeState::new();
        state.assign_address(0x22).unwrap();

        let broadcast = Frame::new(
            Address::Broadcast,
            IMCP_MASTER_ADDRESS,
            FramePayload::ReleaseAddress(0x22),
        );
        let wrong_destination = Frame::new(
            Address::Unicast(0x23),
            IMCP_MASTER_ADDRESS,
            FramePayload::ReleaseAddress(0x22),
        );
        let wrong_source = Frame::new(
            Address::Unicast(0x22),
            0x02,
            FramePayload::ReleaseAddress(0x22),
        );
        for frame in [&broadcast, &wrong_destination, &wrong_source] {
            assert_eq!(try_release_address_from_frame(&mut state, frame), None);
            assert_eq!(state.address(), Some(0x22));
        }

        let release = Frame::new(
            Address::Unicast(0x22),
            IMCP_MASTER_ADDRESS,
            FramePayload::ReleaseAddress(0x22),
        );
        assert_eq!(
            try_release_address_from_frame(&mut state, &release),
            Some(0x22)
        );
        assert_eq!(state.address(), None);
    }

    #[test]
    fn display_data_requires_an_assigned_address() {
        let mut state = DeviceRuntimeState::new();
        assert_eq!(
            apply_master_application_frame(
                &mut state,
                &display_frame(Address::Unicast(0x22), 0x01, 4)
            ),
            MasterApplicationEffect::none()
        );
        assert_eq!(state.last_display_seq, None);

        state.assign_address(0x22).unwrap();
        let accepted = apply_master_application_frame(
            &mut state,
            &display_frame(Address::Unicast(0x22), 0x01, 4),
        );
        assert_eq!(
            accepted.display.as_ref().map(|display| display.accepted),
            Some(true)
        );
        assert_eq!(state.last_display_seq, Some(4));

        let release = Frame::new(
            Address::Unicast(0x22),
            IMCP_MASTER_ADDRESS,
            FramePayload::ReleaseAddress(0x22),
        );
        assert_eq!(
            try_release_address_from_frame(&mut state, &release),
            Some(0x22)
        );
        assert_eq!(
            apply_master_application_frame(
                &mut state,
                &display_frame(Address::Unicast(0x22), 0x01, 5)
            ),
            MasterApplicationEffect::none()
        );
        assert_eq!(state.last_display_seq, None);
    }

    #[test]
    fn control_id_matrix_position_validates_column_bounds() {
        assert_eq!(control_id_from_matrix_position(0, 4, 5), Some(4));
        assert_eq!(control_id_from_matrix_position(1, 2, 5), Some(7));
        assert_eq!(control_id_from_matrix_position(7, 4, 5), Some(39));
        assert_eq!(control_id_from_matrix_position(0, 5, 5), None);
        assert_eq!(control_id_from_matrix_position(1, 6, 5), None);
        assert_eq!(control_id_from_matrix_position(0, 1, 1), None);
        assert_eq!(control_id_from_matrix_position(0, 0, 0), None);
        assert_eq!(control_id_from_matrix_position(255, 254, 255), Some(65_279));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod properties {
    use super::*;
    use proptest::prelude::*;

    fn display(seq: u16) -> hcp::DisplayData {
        hcp::DisplayData {
            seq,
            target: hcp::DisplayTarget::Screen(0),
            payload: hcp::DisplayPayload::Bytes {
                encoding: hcp::ByteEncoding::Utf8Text,
                data: Default::default(),
            },
        }
    }

    proptest! {
        #[test]
        fn control_sequence_restarts_when_the_address_is_assigned(
            first_steps in 0u16..64,
            second_steps in 0u16..64,
            first_address in 0x02u8..=0xFE,
            second_address in 0x02u8..=0xFE,
        ) {
            let mut state = DeviceRuntimeState::new();
            prop_assert!(state.take_next_control_seq().is_err());

            state.assign_address(first_address).unwrap();
            prop_assert_eq!(state.address(), Some(first_address));
            for expected in 0..first_steps {
                prop_assert_eq!(state.take_next_control_seq().unwrap(), expected);
            }

            state.assign_address(second_address).unwrap();
            prop_assert_eq!(state.address(), Some(second_address));
            for expected in 0..second_steps {
                prop_assert_eq!(state.take_next_control_seq().unwrap(), expected);
            }
        }

        #[test]
        fn accepted_display_updates_match_sequence_supersedes(
            first in any::<u16>(),
            later in prop::collection::vec(any::<u16>(), 0..8),
        ) {
            let mut state = DeviceRuntimeState::new();
            let mut last = None;
            for seq in std::iter::once(first).chain(later) {
                let packet = display(seq);
                let expected = last.is_none_or(|previous| packet.supersedes(previous));
                prop_assert_eq!(state.accept_display_data(&packet), expected);
                if expected {
                    last = Some(seq);
                }
            }
        }

        #[test]
        fn control_ids_are_row_major(
            row in 0u8..=40,
            column in 0u8..=40,
            columns in 1u8..=40,
        ) {
            prop_assume!(u16::from(column) < u16::from(columns));
            let expected = u32::from(row) * u32::from(columns) + u32::from(column);
            prop_assume!(expected <= u32::from(u16::MAX));
            prop_assert_eq!(
                u32::from(control_id_from_matrix_position(row, column, columns).unwrap()),
                expected
            );
        }

        #[test]
        fn only_set_address_frames_assign_a_runtime_address(
            address in 0x02u8..=0xFE,
            id in any::<u32>(),
            other_address in any::<u8>(),
        ) {
            let mut state = DeviceRuntimeState::new();
            let ping = Frame::new(
                Address::Unicast(0x01),
                other_address,
                FramePayload::Ping,
            );
            prop_assert_eq!(try_assign_address_from_frame(&mut state, &ping), None);
            prop_assert_eq!(state.address(), None);

            let set_address = Frame::new(
                Address::Unicast(0x00),
                0x01,
                FramePayload::SetAddress { address, id },
            );
            prop_assert_eq!(
                try_assign_address_from_frame(&mut state, &set_address),
                Some(address)
            );
            prop_assert_eq!(state.address(), Some(address));
            prop_assert_eq!(state.take_next_control_seq().unwrap(), 0);
        }
    }

    #[test]
    fn control_sequence_wraps_to_zero() {
        let mut state = DeviceRuntimeState::new();
        state.assign_address(0x02).unwrap();
        for expected in 0..=u16::MAX {
            assert_eq!(state.take_next_control_seq().unwrap(), expected);
        }
        assert_eq!(state.take_next_control_seq().unwrap(), 0);
    }

    #[test]
    fn device_hello_frame_preserves_the_descriptor() {
        let descriptor = DeviceDescriptor {
            device_id: 0x0123_4567_89AB_CDEF,
            device_kind: DeviceKind::ButtonPanel,
            firmware_version: Version {
                major: 1,
                minor: 2,
                patch: 3,
            },
            capabilities: Capabilities {
                displays: 1,
                controls: 8,
                features: FEATURE_CONTROL_EVENTS,
            },
        };
        assert_eq!(descriptor.protocol_version(), hcp::APP_PROTOCOL_VERSION);

        let frame = encode_set_frame(0x22, &build_device_hello_packet(descriptor)).unwrap();
        let FramePayload::Set(payload) = frame.payload() else {
            panic!("device hello is a Set frame");
        };
        assert_eq!(
            hcp::decode_set_packet(payload).unwrap(),
            hcp::AppPacketKind::DeviceHello(hcp::DeviceHello {
                device_id: descriptor.device_id,
                device_kind: descriptor.device_kind,
                protocol_version: descriptor.protocol_version(),
                firmware_version: descriptor.firmware_version,
                capabilities: descriptor.capabilities,
            })
        );
    }
}
