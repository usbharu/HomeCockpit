//! Falcon BMS 4.38 shared-memory reader and decoders.
//!
//! The layout constants mirror `Tools/SharedMem/FlightData.h` from Falcon BMS
//! 4.38 (FlightData v118, FlightData2 v22/v23). Only the stable prefix of each
//! structure is read. Shared-memory access is Windows-only; parsing helpers are
//! platform independent so they can be unit tested on every host.

#[cfg(windows)]
pub const FLIGHT_DATA_AREA_NAME: &str = "FalconSharedMemoryArea";
#[cfg(windows)]
pub const FLIGHT_DATA2_AREA_NAME: &str = "FalconSharedMemoryArea2";
#[cfg(windows)]
pub const OSB_DATA_AREA_NAME: &str = "FalconSharedOsbMemoryArea";
#[cfg(windows)]
pub const STRING_DATA_AREA_NAME: &str = "FalconSharedMemoryAreaString";

#[cfg(any(windows, test))]
pub const FLIGHT_DATA_SIZE: usize = 1920;
#[cfg(any(windows, test))]
pub const FLIGHT_DATA_PREFIX_LEN: usize = 236;
#[cfg(any(windows, test))]
pub const FLIGHT_DATA_VERSION_OFFSET: usize = 1900;

#[cfg(any(windows, test))]
pub const LIGHT_BITS_OFFSET: usize = 108;
#[cfg(any(windows, test))]
pub const LIGHT_BITS2_OFFSET: usize = 124;
#[cfg(any(windows, test))]
pub const LIGHT_BITS3_OFFSET: usize = 128;
#[cfg(any(windows, test))]
pub const HSI_BITS_OFFSET: usize = 232;

#[cfg(any(windows, test))]
pub const FLIGHT_DATA2_VERSION_OFFSET: usize = 76;
#[cfg(any(windows, test))]
pub const FLIGHT_DATA2_VEHICLE_ACD_OFFSET: usize = 72;
#[cfg(any(windows, test))]
pub const POWER_BITS_OFFSET: usize = 36;
#[cfg(any(windows, test))]
pub const BLINK_BITS_OFFSET: usize = 40;
#[cfg(any(windows, test))]
pub const BMS_VERSION_MAJOR_OFFSET: usize = 1136;
#[cfg(any(windows, test))]
pub const FLIGHT_DATA2_READ_LEN: usize = 1164;

pub const OSB_LABEL_STRIDE: usize = 17;
pub const OSB_LABELS_PER_MFD: usize = 20;
pub const OSB_DATA_LENGTH: usize = OSB_LABEL_STRIDE * OSB_LABELS_PER_MFD * 2;
pub const OSB_VIRTUAL_ADDRESS_BASE: u16 = 0x1000;

#[cfg(any(windows, test))]
pub const STRING_ID_KEYFILE: u32 = 1;
#[cfg(any(windows, test))]
pub const STRING_ID_AC_NAME: u32 = 29;
#[cfg(any(windows, test))]
const STRING_AREA_MAX_SIZE: usize = 1024 * 1024;
#[cfg(any(windows, test))]
const HSI_BIT_FLYING: u32 = 0x8000_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FalconBmsSharedSnapshot {
    pub light_bits: u32,
    pub light_bits2: u32,
    pub light_bits3: u32,
    pub hsi_bits: u32,
    pub blink_bits: u32,
    pub power_bits: u32,
    pub flight_data_version: Option<u32>,
    pub flight_data2_version: Option<u32>,
    pub vehicle_acd: Option<i16>,
    pub aircraft_name: Option<String>,
    pub key_file: Option<String>,
    pub bms_version: Option<String>,
    pub flying: bool,
    pub osb_data: Option<Vec<u8>>,
}

#[cfg(any(windows, test))]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct FlightDataPrefix {
    light_bits: u32,
    light_bits2: u32,
    light_bits3: u32,
    hsi_bits: u32,
    version: Option<u32>,
}

#[cfg(any(windows, test))]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct FlightData2Prefix {
    blink_bits: u32,
    power_bits: u32,
    vehicle_acd: i16,
    version: u32,
    bms_version: Option<String>,
}

#[cfg(any(windows, test))]
pub fn string_area_required_len(header: &[u8]) -> Option<usize> {
    if header.len() < 12 {
        return None;
    }
    let data_size = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    if data_size > STRING_AREA_MAX_SIZE {
        return None;
    }
    Some(12 + data_size)
}

#[cfg(any(windows, test))]
fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[cfg(any(windows, test))]
fn read_i16_le(bytes: &[u8], offset: usize) -> Option<i16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    Some(i16::from_le_bytes([slice[0], slice[1]]))
}

#[cfg(any(windows, test))]
fn parse_flight_data_prefix(bytes: &[u8]) -> Option<FlightDataPrefix> {
    if bytes.len() < FLIGHT_DATA_PREFIX_LEN {
        return None;
    }
    Some(FlightDataPrefix {
        light_bits: read_u32_le(bytes, LIGHT_BITS_OFFSET)?,
        light_bits2: read_u32_le(bytes, LIGHT_BITS2_OFFSET)?,
        light_bits3: read_u32_le(bytes, LIGHT_BITS3_OFFSET)?,
        hsi_bits: read_u32_le(bytes, HSI_BITS_OFFSET)?,
        version: read_u32_le(bytes, FLIGHT_DATA_VERSION_OFFSET),
    })
}

#[cfg(any(windows, test))]
fn parse_flight_data2_prefix(bytes: &[u8]) -> Option<FlightData2Prefix> {
    if bytes.len() < FLIGHT_DATA2_VERSION_OFFSET + 4 {
        return None;
    }
    let version = read_u32_le(bytes, FLIGHT_DATA2_VERSION_OFFSET)?;
    let bms_version = if bytes.len() >= BMS_VERSION_MAJOR_OFFSET + 16 {
        let major = read_u32_le(bytes, BMS_VERSION_MAJOR_OFFSET)?;
        let minor = read_u32_le(bytes, BMS_VERSION_MAJOR_OFFSET + 4)?;
        let micro = read_u32_le(bytes, BMS_VERSION_MAJOR_OFFSET + 8)?;
        let build = read_u32_le(bytes, BMS_VERSION_MAJOR_OFFSET + 12)?;
        if (1..=99).contains(&major) && (0..=99).contains(&minor) {
            Some(format!("{major}.{minor}.{micro}.{build}"))
        } else {
            None
        }
    } else {
        None
    };
    Some(FlightData2Prefix {
        power_bits: read_u32_le(bytes, POWER_BITS_OFFSET)?,
        blink_bits: read_u32_le(bytes, BLINK_BITS_OFFSET)?,
        vehicle_acd: read_i16_le(bytes, FLIGHT_DATA2_VEHICLE_ACD_OFFSET)?,
        version,
        bms_version,
    })
}

#[cfg(any(windows, test))]
struct DecodedStringArea {
    aircraft_name: Option<String>,
    key_file: Option<String>,
}

#[cfg(any(windows, test))]
fn decode_string_area(bytes: &[u8]) -> Option<DecodedStringArea> {
    if bytes.len() < 12 {
        return None;
    }
    let string_count = read_u32_le(bytes, 4)? as usize;
    let required = string_area_required_len(bytes)?;
    if bytes.len() < required {
        return None;
    }
    let end = required;
    let mut offset = 12;
    let mut decoded = DecodedStringArea {
        aircraft_name: None,
        key_file: None,
    };
    for _ in 0..string_count.min(128) {
        if offset + 8 > end {
            break;
        }
        let id = u32::from_le_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]);
        let length = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        offset += 8;
        let Some(next_offset) = offset
            .checked_add(length)
            .and_then(|value| value.checked_add(1))
        else {
            break;
        };
        if next_offset > end {
            break;
        }
        let data = &bytes[offset..offset + length];
        offset = next_offset;
        let value = String::from_utf8_lossy(data).trim().to_string();
        if value.is_empty() {
            continue;
        }
        match id {
            STRING_ID_AC_NAME => decoded.aircraft_name = Some(value),
            STRING_ID_KEYFILE => decoded.key_file = Some(value),
            _ => {}
        }
    }
    Some(decoded)
}

#[cfg(any(windows, test))]
pub fn build_snapshot(
    primary: &[u8],
    secondary: Option<&[u8]>,
    strings: Option<&[u8]>,
    osb: Option<&[u8]>,
) -> Option<FalconBmsSharedSnapshot> {
    let primary = parse_flight_data_prefix(primary)?;
    let secondary = secondary.and_then(parse_flight_data2_prefix);
    let decoded_strings = strings.and_then(decode_string_area);
    let osb_data = osb
        .filter(|bytes| bytes.len() >= OSB_DATA_LENGTH)
        .map(|bytes| bytes[..OSB_DATA_LENGTH].to_vec());

    Some(FalconBmsSharedSnapshot {
        light_bits: primary.light_bits,
        light_bits2: primary.light_bits2,
        light_bits3: primary.light_bits3,
        hsi_bits: primary.hsi_bits,
        blink_bits: secondary.as_ref().map_or(0, |data| data.blink_bits),
        power_bits: secondary.as_ref().map_or(0, |data| data.power_bits),
        flight_data_version: primary.version,
        flight_data2_version: secondary.as_ref().map(|data| data.version),
        vehicle_acd: secondary.as_ref().map(|data| data.vehicle_acd),
        aircraft_name: decoded_strings
            .as_ref()
            .and_then(|data| data.aircraft_name.clone()),
        key_file: decoded_strings.and_then(|data| data.key_file),
        bms_version: secondary.and_then(|data| data.bms_version),
        flying: primary.hsi_bits & HSI_BIT_FLYING != 0,
        osb_data,
    })
}

pub fn active_lamp_names(light_bits: u32, light_bits2: u32, light_bits3: u32) -> Vec<String> {
    const LIGHT_BITS_NAMES: &[(u32, &str)] = &[
        (0x0000_0001, "MasterCaution"),
        (0x0000_0002, "TF"),
        (0x0000_0004, "OXY_BROW"),
        (0x0000_0008, "EQUIP_HOT"),
        (0x0000_0010, "ONGROUND"),
        (0x0000_0020, "ENG_FIRE"),
        (0x0000_0040, "CONFIG"),
        (0x0000_0080, "HYD"),
        (0x0000_0100, "Flcs_ABCD"),
        (0x0000_0200, "FLCS"),
        (0x0000_0400, "CAN"),
        (0x0000_0800, "T_L_CFG"),
        (0x0000_1000, "AOAAbove"),
        (0x0000_2000, "AOAOn"),
        (0x0000_4000, "AOABelow"),
        (0x0000_8000, "RefuelRDY"),
        (0x0001_0000, "RefuelAR"),
        (0x0002_0000, "RefuelDSC"),
        (0x0004_0000, "FltControlSys"),
        (0x0008_0000, "LEFlaps"),
        (0x0010_0000, "EngineFault"),
        (0x0020_0000, "Overheat"),
        (0x0040_0000, "FuelLow"),
        (0x0080_0000, "Avionics"),
        (0x0100_0000, "RadarAlt"),
        (0x0200_0000, "IFF"),
        (0x0400_0000, "ECM"),
        (0x0800_0000, "Hook"),
        (0x1000_0000, "NWSFail"),
        (0x2000_0000, "CabinPress"),
        (0x4000_0000, "AutoPilotOn"),
        (0x8000_0000, "TFR_STBY"),
    ];
    const LIGHT_BITS2_NAMES: &[(u32, &str)] = &[
        (0x0000_0001, "HandOff"),
        (0x0000_0002, "Launch"),
        (0x0000_0004, "PriMode"),
        (0x0000_0008, "Naval"),
        (0x0000_0010, "Unk"),
        (0x0000_0020, "TgtSep"),
        (0x0000_0040, "Go"),
        (0x0000_0080, "NoGo"),
        (0x0000_0100, "Degr"),
        (0x0000_0200, "Rdy"),
        (0x0000_0400, "ChaffLo"),
        (0x0000_0800, "FlareLo"),
        (0x0000_1000, "AuxSrch"),
        (0x0000_2000, "AuxAct"),
        (0x0000_4000, "AuxLow"),
        (0x0000_8000, "AuxPwr"),
        (0x0001_0000, "EcmPwr"),
        (0x0002_0000, "EcmFail"),
        (0x0004_0000, "FwdFuelLow"),
        (0x0008_0000, "AftFuelLow"),
        (0x0010_0000, "EPUOn"),
        (0x0020_0000, "JFSOn"),
        (0x0040_0000, "SEC"),
        (0x0080_0000, "OXY_LOW"),
        (0x0100_0000, "PROBEHEAT"),
        (0x0200_0000, "SEAT_ARM"),
        (0x0400_0000, "BUC"),
        (0x0800_0000, "FUEL_OIL_HOT"),
        (0x1000_0000, "ANTI_SKID"),
        (0x2000_0000, "TFR_ENGAGED"),
        (0x4000_0000, "GEARHANDLE"),
        (0x8000_0000, "ENGINE"),
    ];
    const LIGHT_BITS3_NAMES: &[(u32, &str)] = &[
        (0x0000_0001, "FlcsPmg"),
        (0x0000_0002, "MainGen"),
        (0x0000_0004, "StbyGen"),
        (0x0000_0008, "EpuGen"),
        (0x0000_0010, "EpuPmg"),
        (0x0000_0020, "ToFlcs"),
        (0x0000_0040, "FlcsRly"),
        (0x0000_0080, "BatFail"),
        (0x0000_0100, "Hydrazine"),
        (0x0000_0200, "Air"),
        (0x0000_0400, "Elec_Fault"),
        (0x0000_0800, "Lef_Fault"),
        (0x0000_1000, "OnGround"),
        (0x0000_2000, "FlcsBitRun"),
        (0x0000_4000, "FlcsBitFail"),
        (0x0000_8000, "DbuWarn"),
        (0x0001_0000, "NoseGearDown"),
        (0x0002_0000, "LeftGearDown"),
        (0x0004_0000, "RightGearDown"),
        (0x0010_0000, "ParkBrakeOn"),
        (0x0020_0000, "Power_Off"),
        (0x0040_0000, "cadc"),
        (0x0080_0000, "SpeedBrake"),
        (0x0100_0000, "SysTest"),
        (0x0200_0000, "MCAnnounced"),
        (0x0400_0000, "MLGWOW"),
        (0x0800_0000, "NLGWOW"),
        (0x1000_0000, "ATF_Not_Engaged"),
        (0x2000_0000, "Inlet_Icing"),
    ];

    let mut names = Vec::new();
    for (bits, table) in [
        (light_bits, LIGHT_BITS_NAMES),
        (light_bits2, LIGHT_BITS2_NAMES),
        (light_bits3, LIGHT_BITS3_NAMES),
    ] {
        for (mask, name) in table {
            if bits & mask != 0 {
                names.push((*name).to_string());
            }
        }
    }
    names
}

pub fn flight_state_label(flying: bool) -> &'static str {
    if flying {
        "flying"
    } else {
        "in-ui"
    }
}

pub fn osb_virtual_slice(buffer: &[u8], address: u16, length: usize) -> Option<&[u8]> {
    let offset = usize::from(address.checked_sub(OSB_VIRTUAL_ADDRESS_BASE)?);
    let end = offset.checked_add(length)?;
    if end > OSB_DATA_LENGTH {
        return None;
    }
    buffer.get(offset..end)
}

#[cfg(windows)]
pub fn read_shared_memory_snapshot() -> Option<FalconBmsSharedSnapshot> {
    let primary = read_shared_section(FLIGHT_DATA_AREA_NAME, FLIGHT_DATA_SIZE)?;
    let secondary = read_shared_section(FLIGHT_DATA2_AREA_NAME, FLIGHT_DATA2_READ_LEN);
    let strings = read_shared_section(STRING_DATA_AREA_NAME, 12).and_then(|header| {
        let required = string_area_required_len(&header)?;
        read_shared_section(STRING_DATA_AREA_NAME, required)
    });
    let osb = read_shared_section(OSB_DATA_AREA_NAME, OSB_DATA_LENGTH);
    build_snapshot(
        &primary,
        secondary.as_deref(),
        strings.as_deref(),
        osb.as_deref(),
    )
}

#[cfg(not(windows))]
pub fn read_shared_memory_snapshot() -> Option<FalconBmsSharedSnapshot> {
    None
}

#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;

    const FILE_MAP_READ: u32 = 0x0004;

    #[repr(C)]
    struct MemoryBasicInformation {
        base_address: *mut c_void,
        allocation_base: *mut c_void,
        allocation_protect: u32,
        region_size: usize,
        state: u32,
        protect: u32,
        memory_type: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenFileMappingW(
            desired_access: u32,
            inherit_handle: i32,
            name: *const u16,
        ) -> *mut c_void;
        fn MapViewOfFile(
            file_mapping_object: *mut c_void,
            desired_access: u32,
            file_offset_high: u32,
            file_offset_low: u32,
            number_of_bytes_to_map: usize,
        ) -> *mut c_void;
        fn UnmapViewOfFile(base_address: *const c_void) -> i32;
        fn CloseHandle(object: *mut c_void) -> i32;
        fn VirtualQuery(
            address: *const c_void,
            buffer: *mut MemoryBasicInformation,
            length: usize,
        ) -> usize;
    }

    struct MappingView {
        handle: *mut c_void,
        base: *mut c_void,
    }

    impl Drop for MappingView {
        fn drop(&mut self) {
            unsafe {
                if !self.base.is_null() {
                    UnmapViewOfFile(self.base);
                }
                if !self.handle.is_null() {
                    CloseHandle(self.handle);
                }
            }
        }
    }

    pub fn read_section(name: &str, max_len: usize) -> Option<Vec<u8>> {
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        wide.push(0);
        let view = unsafe {
            let handle = OpenFileMappingW(FILE_MAP_READ, 0, wide.as_ptr());
            if handle.is_null() {
                return None;
            }
            let base = MapViewOfFile(handle, FILE_MAP_READ, 0, 0, 0);
            if base.is_null() {
                CloseHandle(handle);
                return None;
            }
            MappingView { handle, base }
        };

        let mut info = MemoryBasicInformation {
            base_address: std::ptr::null_mut(),
            allocation_base: std::ptr::null_mut(),
            allocation_protect: 0,
            region_size: 0,
            state: 0,
            protect: 0,
            memory_type: 0,
        };
        let queried = unsafe {
            VirtualQuery(
                view.base,
                &mut info,
                std::mem::size_of::<MemoryBasicInformation>(),
            )
        };
        if queried == 0 || info.region_size == 0 {
            return None;
        }
        let len = max_len.min(info.region_size);
        let mut bytes = vec![0_u8; len];
        unsafe {
            std::ptr::copy_nonoverlapping(view.base.cast::<u8>(), bytes.as_mut_ptr(), len);
        }
        Some(bytes)
    }
}

#[cfg(windows)]
fn read_shared_section(name: &str, max_len: usize) -> Option<Vec<u8>> {
    win32::read_section(name, max_len)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_u32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn flight_data_bytes() -> Vec<u8> {
        let mut bytes = vec![0_u8; FLIGHT_DATA_SIZE];
        write_u32(&mut bytes, LIGHT_BITS_OFFSET, 0x0000_0021);
        write_u32(&mut bytes, LIGHT_BITS2_OFFSET, 0x0000_0002);
        write_u32(&mut bytes, LIGHT_BITS3_OFFSET, 0x0000_0002);
        write_u32(&mut bytes, HSI_BITS_OFFSET, HSI_BIT_FLYING | 0x0000_0001);
        write_u32(&mut bytes, FLIGHT_DATA_VERSION_OFFSET, 118);
        bytes
    }

    fn flight_data2_bytes() -> Vec<u8> {
        let mut bytes = vec![0_u8; FLIGHT_DATA2_READ_LEN];
        write_u32(&mut bytes, POWER_BITS_OFFSET, 0x0000_0060);
        write_u32(&mut bytes, BLINK_BITS_OFFSET, 0x0000_0004);
        bytes[FLIGHT_DATA2_VEHICLE_ACD_OFFSET..FLIGHT_DATA2_VEHICLE_ACD_OFFSET + 2]
            .copy_from_slice(&6_i16.to_le_bytes());
        write_u32(&mut bytes, FLIGHT_DATA2_VERSION_OFFSET, 22);
        write_u32(&mut bytes, BMS_VERSION_MAJOR_OFFSET, 4);
        write_u32(&mut bytes, BMS_VERSION_MAJOR_OFFSET + 4, 38);
        write_u32(&mut bytes, BMS_VERSION_MAJOR_OFFSET + 8, 0);
        write_u32(&mut bytes, BMS_VERSION_MAJOR_OFFSET + 12, 20250);
        bytes
    }

    fn string_area_bytes(entries: &[(u32, &str)]) -> Vec<u8> {
        let mut data = Vec::new();
        for (id, value) in entries {
            data.extend_from_slice(&id.to_le_bytes());
            data.extend_from_slice(&(value.len() as u32).to_le_bytes());
            data.extend_from_slice(value.as_bytes());
            data.push(0);
        }
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&5_u32.to_le_bytes());
        bytes.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&data);
        bytes
    }

    #[test]
    fn parses_flight_data_and_light_bits_from_bms_layout() {
        let primary = flight_data_bytes();
        let snapshot = build_snapshot(&primary, None, None, None).expect("snapshot");

        assert_eq!(snapshot.light_bits, 0x0000_0021);
        assert_eq!(snapshot.light_bits2, 0x0000_0002);
        assert_eq!(snapshot.light_bits3, 0x0000_0002);
        assert_eq!(snapshot.hsi_bits, HSI_BIT_FLYING | 1);
        assert_eq!(snapshot.flight_data_version, Some(118));
        assert!(snapshot.flying);
        assert!(snapshot.aircraft_name.is_none());
        assert!(snapshot.osb_data.is_none());
        assert_eq!(
            active_lamp_names(
                snapshot.light_bits,
                snapshot.light_bits2,
                snapshot.light_bits3
            ),
            vec![
                "MasterCaution".to_string(),
                "ENG_FIRE".to_string(),
                "Launch".to_string(),
                "MainGen".to_string(),
            ]
        );
    }

    #[test]
    fn rejects_truncated_flight_data() {
        assert!(build_snapshot(&[0_u8; 16], None, None, None).is_none());
    }

    #[test]
    fn parses_flight_data2_prefix_and_bms_version() {
        let primary = flight_data_bytes();
        let secondary = flight_data2_bytes();
        let snapshot = build_snapshot(&primary, Some(&secondary), None, None).expect("snapshot");

        assert_eq!(snapshot.flight_data2_version, Some(22));
        assert_eq!(snapshot.vehicle_acd, Some(6));
        assert_eq!(snapshot.power_bits, 0x0000_0060);
        assert_eq!(snapshot.blink_bits, 0x0000_0004);
        assert_eq!(snapshot.bms_version.as_deref(), Some("4.38.0.20250"));
    }

    #[test]
    fn parses_string_area_ac_name_and_keyfile() {
        let primary = flight_data_bytes();
        let strings = string_area_bytes(&[
            (STRING_ID_KEYFILE, "C:\\BMS\\User\\Config\\BMS.key"),
            (STRING_ID_AC_NAME, "F-16C-50"),
            (30, "F16"),
        ]);
        let snapshot = build_snapshot(&primary, None, Some(&strings), None).expect("snapshot");

        assert_eq!(snapshot.aircraft_name.as_deref(), Some("F-16C-50"));
        assert_eq!(
            snapshot.key_file.as_deref(),
            Some("C:\\BMS\\User\\Config\\BMS.key")
        );
        assert!(snapshot.flying);
    }

    #[test]
    fn ignores_malformed_string_area_entries() {
        let mut strings = string_area_bytes(&[(STRING_ID_AC_NAME, "F-16C-50")]);
        // Claim a huge string count and truncate the data blob.
        write_u32(&mut strings, 4, 100);
        strings.truncate(strings.len() - 2);
        assert!(decode_string_area(&strings).is_none());
    }

    #[test]
    fn maps_osb_labels_to_virtual_addresses() {
        let mut osb = vec![0_u8; OSB_DATA_LENGTH];
        osb[0..8].copy_from_slice(b"TGP     ");
        osb[8..16].copy_from_slice(b"A-A     ");
        osb[20 * OSB_LABEL_STRIDE..20 * OSB_LABEL_STRIDE + 8].copy_from_slice(b"FCR     ");

        let primary = flight_data_bytes();
        let snapshot = build_snapshot(&primary, None, None, Some(&osb)).expect("snapshot");
        let osb_data = snapshot.osb_data.expect("osb");
        assert_eq!(
            osb_virtual_slice(&osb_data, OSB_VIRTUAL_ADDRESS_BASE, 8),
            Some(&b"TGP     "[..])
        );
        assert_eq!(
            osb_virtual_slice(&osb_data, OSB_VIRTUAL_ADDRESS_BASE + 8, 8),
            Some(&b"A-A     "[..])
        );
        let right_base = OSB_VIRTUAL_ADDRESS_BASE + (20 * OSB_LABEL_STRIDE) as u16;
        assert_eq!(
            osb_virtual_slice(&osb_data, right_base, 8),
            Some(&b"FCR     "[..])
        );
        assert!(osb_virtual_slice(&osb_data, 0x0fff, 8).is_none());
        assert!(osb_virtual_slice(
            &osb_data,
            right_base + (19 * OSB_LABEL_STRIDE) as u16 + 10,
            8
        )
        .is_none());
    }

    #[test]
    fn string_header_rejects_oversized_data() {
        let mut header = vec![0_u8; 12];
        write_u32(&mut header, 8, (STRING_AREA_MAX_SIZE + 1) as u32);
        assert!(string_area_required_len(&header).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn reads_named_windows_shared_section() {
        use std::ffi::c_void;

        const INVALID_HANDLE_VALUE: *mut c_void = -1_isize as *mut c_void;
        const PAGE_READWRITE: u32 = 0x04;
        const FILE_MAP_ALL_ACCESS: u32 = 0x000F_001F;

        #[link(name = "kernel32")]
        extern "system" {
            fn CreateFileMappingW(
                file: *mut c_void,
                file_mapping_attributes: *mut c_void,
                protect: u32,
                maximum_size_high: u32,
                maximum_size_low: u32,
                name: *const u16,
            ) -> *mut c_void;
            fn MapViewOfFile(
                file_mapping_object: *mut c_void,
                desired_access: u32,
                file_offset_high: u32,
                file_offset_low: u32,
                number_of_bytes_to_map: usize,
            ) -> *mut c_void;
            fn UnmapViewOfFile(base_address: *const c_void) -> i32;
            fn CloseHandle(object: *mut c_void) -> i32;
        }

        let name = format!(
            "HomeCockpitTestSection_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time")
                .as_nanos()
        );
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        wide.push(0);
        let payload = b"FalconSharedMemoryArea";

        unsafe {
            let handle = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                std::ptr::null_mut(),
                PAGE_READWRITE,
                0,
                4096,
                wide.as_ptr(),
            );
            assert!(!handle.is_null(), "CreateFileMappingW failed");
            let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, 4096);
            assert!(!view.is_null(), "MapViewOfFile failed");
            std::ptr::copy_nonoverlapping(payload.as_ptr(), view.cast::<u8>(), payload.len());
            UnmapViewOfFile(view);

            let bytes = win32::read_section(&name, 64).expect("read named section");
            assert!(bytes.len() >= payload.len());
            assert_eq!(&bytes[..payload.len()], payload);
            CloseHandle(handle);
        }
    }
}
