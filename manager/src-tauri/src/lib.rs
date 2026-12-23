use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use chrono::Utc;
use dcs_bios::{
    import::ImportCommand,
    mem::{MemoryMap, VecMemoryMap},
    DcsBiosMemoryUpdate, DcsBiosStreamDecoder, DcsBiosStreamEvent,
};
use hcp::{
    decode_set_packet, encode_data_packet, encode_set_packet, AppPacketKind, ByteEncoding,
    ControlEvent, ControlValue, DeviceKind, DisplayData, DisplayPayload, DisplayTarget,
    CONTROL_ID_REQUEST_DEVICE_HELLO,
};
use imcp::{
    frame::{Address, Frame, FramePayload, MAX_ENCODED_FRAME_SIZE},
    parser::FrameParser,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use socket2::{Domain, Protocol, Socket, Type};
use tauri::{AppHandle, Emitter, Manager, State};

mod adapter_catalog;
mod mapping;
pub mod mcp;

use adapter_catalog::{
    infer_role_bindings, normalize_aircraft_name, AdapterCatalog, AdapterProfile,
    AdapterProfileConfig,
};
use mapping::{
    control_event_kinds, default_role_definitions, resolve_adapter_actions,
    resolve_logical_input_events, resolve_output_devices, sanitize_adapter_mappings,
    sanitize_device_role_assignments, AdapterActionConfig, AdapterControlMapping,
    AdapterMappingConfig, AdapterOutputMapping, DeviceRoleAssignment, EventKind, LogicalInputEvent,
    LogicalOutputEvent, PhysicalToLogicalBinding, ResolvedAdapterAction, RoleDefinition,
    STATE_SCHEMA_VERSION,
};

const DEFAULT_EXPORT_HOST: &str = "239.255.50.10";
const DEFAULT_EXPORT_PORT: u16 = 5010;
const DEFAULT_COMMAND_HOST: &str = "127.0.0.1";
const DEFAULT_COMMAND_PORT: u16 = 7778;
const MAX_LOG_ENTRIES: usize = 250;
const MAX_PROTOCOL_TRACE_ENTRIES: usize = 128;
const MAX_DCS_PACKET_PREVIEW_BYTES: usize = 256;
const DEFAULT_DEVICE_ENDPOINT_BAUD_RATE: u32 = 115200;
const DCS_BIOS_AIRCRAFT_NAME_ADDRESS: u16 = 0;
const DCS_BIOS_AIRCRAFT_NAME_LENGTH: usize = 24;
const IMCP_MASTER_ADDRESS: u8 = 0x01;

static NEXT_IMCP_SEQUENCE: AtomicU32 = AtomicU32::new(0);
static PERSISTENCE_LOCK: Mutex<()> = Mutex::new(());
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_imcp_sequence() -> u32 {
    NEXT_IMCP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

fn new_frame(to: Address, from: u8, payload: FramePayload) -> Frame {
    Frame::with_seq(to, from, next_imcp_sequence(), payload)
}

fn lock_or_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
const IMCP_SERIAL_READ_BUFFER_SIZE: usize = 512;
const IMCP_PARSER_RX_BUFFER_SIZE: usize = 1024;
const IMCP_PARSER_FRAME_BUFFER_SIZE: usize = 256;
const IMCP_ROOT_PROBE_TIMEOUT: Duration = Duration::from_millis(900);
const IMCP_CHILD_ENUMERATION_TIMEOUT: Duration = Duration::from_millis(600);
const IMCP_READ_TIMEOUT: Duration = Duration::from_millis(50);
const IMCP_DEVICE_HELLO_RETRY_INTERVAL: Duration = Duration::from_millis(100);
const IMCP_DEVICE_HELLO_MAX_ATTEMPTS: usize = 4;
const IMCP_ENDPOINT_RECONNECT_DELAY: Duration = Duration::from_millis(500);
const IMCP_FIRST_DEVICE_ADDRESS: u8 = 0x02;
const IMCP_LAST_DEVICE_ADDRESS: u8 = 0xFE;
const SETTINGS_FILE_NAME: &str = "manager-state.json";

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DcsPacketTrace {
    id: u64,
    received_at: String,
    source: String,
    size: usize,
    hex_preview: String,
    truncated: bool,
    starts_with_sync: bool,
    #[serde(skip)]
    bytes: Arc<[u8]>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ImcpFrameTrace {
    id: u64,
    observed_at: String,
    endpoint_id: String,
    direction: String,
    frame: Option<serde_json::Value>,
    hcp: Option<serde_json::Value>,
    decode_error: Option<String>,
}

fn push_bounded<T>(entries: &mut VecDeque<T>, entry: T) {
    if entries.len() == MAX_PROTOCOL_TRACE_ENTRIES {
        entries.pop_front();
    }
    entries.push_back(entry);
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02X}")).collect()
}

fn frame_json(frame: &Frame) -> Value {
    let (kind, extra) = match frame.payload() {
        FramePayload::Ping => ("ping", json!({})),
        FramePayload::Pong(ping_seq) => ("pong", json!({"pingSeq":ping_seq})),
        FramePayload::Ack(acked_seq) => ("ack", json!({"ackedSeq":acked_seq})),
        FramePayload::Join(id) => ("join", json!({"id":id})),
        FramePayload::SetAddress { address, id } => {
            ("setAddress", json!({"address":address,"id":id}))
        }
        FramePayload::Data(data) => ("data", json!({"payloadHex":hex_encode(data.as_slice())})),
        FramePayload::Set(data) => ("set", json!({"payloadHex":hex_encode(data.as_slice())})),
        FramePayload::ReleaseAddress(address) => ("releaseAddress", json!({"address":address})),
    };
    let mut result = json!({
        "to":frame.to_address().as_byte(),
        "from":frame.from_address(),
        "seq":frame.sequence(),
        "kind":kind
    });
    if let (Some(result), Some(extra)) = (result.as_object_mut(), extra.as_object()) {
        result.extend(extra.clone());
    }
    result
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct McpConfig {
    enabled: bool,
    port: u16,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 8765,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct McpCliOverrides {
    enable: bool,
    port: Option<u16>,
}

fn parse_mcp_cli_overrides<I>(args: I) -> McpCliOverrides
where
    I: IntoIterator<Item = String>,
{
    let mut overrides = McpCliOverrides::default();
    let mut iter = args.into_iter().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--mcp" {
            overrides.enable = true;
            continue;
        }
        if arg == "--mcp-port" {
            if let Some(port) = next_cli_u16(&mut iter) {
                overrides.port = Some(port);
                overrides.enable = true;
            }
            continue;
        }
        if let Some(port_text) = arg.strip_prefix("--mcp-port=") {
            if let Ok(port) = port_text.parse::<u16>() {
                if port != 0 {
                    overrides.port = Some(port);
                    overrides.enable = true;
                }
            }
        }
    }
    overrides
}

fn next_cli_u16<I>(iter: &mut std::iter::Peekable<I>) -> Option<u16>
where
    I: Iterator<Item = String>,
{
    let value = iter.next()?;
    if value.starts_with('-') {
        return None;
    }
    let port = value.parse::<u16>().ok()?;
    if port == 0 {
        None
    } else {
        Some(port)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct McpStatus {
    state: String,
    url: Option<String>,
    error: Option<String>,
}

impl Default for McpStatus {
    fn default() -> Self {
        Self {
            state: "stopped".to_string(),
            url: None,
            error: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum CommandTransport {
    Udp,
    Tcp,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct DcsBiosConnectionConfig {
    export_host: String,
    export_port: u16,
    command_host: String,
    command_port: u16,
    command_transport: CommandTransport,
}

impl Default for DcsBiosConnectionConfig {
    fn default() -> Self {
        Self {
            export_host: DEFAULT_EXPORT_HOST.to_string(),
            export_port: DEFAULT_EXPORT_PORT,
            command_host: DEFAULT_COMMAND_HOST.to_string(),
            command_port: DEFAULT_COMMAND_PORT,
            command_transport: CommandTransport::Udp,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DcsBiosStatus {
    connection_state: String,
    last_seen_at: Option<String>,
    last_packet_at: Option<String>,
    packets_per_second: u32,
    total_packets: u64,
    aircraft_name: Option<String>,
    error: Option<String>,
    diagnostics: Vec<String>,
}

impl Default for DcsBiosStatus {
    fn default() -> Self {
        Self {
            connection_state: "stopped".to_string(),
            last_seen_at: None,
            last_packet_at: None,
            packets_per_second: 0,
            total_packets: 0,
            aircraft_name: None,
            error: None,
            diagnostics: vec!["DCS-BIOS listener is stopped.".to_string()],
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ManagerLogEntry {
    id: u64,
    at: String,
    level: String,
    source: String,
    message: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum DeviceEndpointTransport {
    Serial,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum EndpointRoleHint {
    Auto,
    DirectDevice,
    ImcpHub,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct DeviceEndpointConfig {
    id: String,
    name: String,
    transport: DeviceEndpointTransport,
    address: String,
    enabled: bool,
    baud_rate: u32,
    role_hint: EndpointRoleHint,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct SerialPortCandidate {
    port_name: String,
    device_name: String,
    device_kind: String,
    device_kind_id: String,
    firmware_version: String,
    manufacturer: Option<String>,
    product: Option<String>,
    vid: Option<u16>,
    pid: Option<u16>,
    serial_number: Option<String>,
}

impl Default for DeviceEndpointConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            transport: DeviceEndpointTransport::Serial,
            address: String::new(),
            enabled: true,
            baud_rate: DEFAULT_DEVICE_ENDPOINT_BAUD_RATE,
            role_hint: EndpointRoleHint::Auto,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct ManagedDeviceSummary {
    id: String,
    connection_kind: String,
    gateway_id: Option<String>,
    gateway_display_name: Option<String>,
    endpoint_id: String,
    endpoint_name: String,
    endpoint_transport: String,
    endpoint_address: String,
    display_name: String,
    firmware_version: Option<String>,
    state: String,
    protocol: String,
    assigned_address: Option<u8>,
    device_kind: Option<String>,
    device_kind_id: Option<String>,
    protocol_version: Option<u8>,
    device_id: Option<String>,
    displays: Option<u8>,
    controls: Option<u16>,
    features: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DcsBiosFrameEvent {
    received_at: String,
    size: usize,
    preview: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AppSnapshot {
    mcp_config: McpConfig,
    mcp_status: McpStatus,
    dcsbios_config: DcsBiosConnectionConfig,
    dcsbios_status: DcsBiosStatus,
    adapter_catalog: AdapterCatalog,
    logs: Vec<ManagerLogEntry>,
    devices: Vec<ManagedDeviceSummary>,
    device_endpoints: Vec<DeviceEndpointConfig>,
    device_role_assignments: Vec<DeviceRoleAssignment>,
    adapter_mappings: Vec<AdapterMappingConfig>,
    role_definitions: Vec<RoleDefinition>,
    learn_session: LearnSessionStatus,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DcsBiosCommandRequest {
    raw_command: Option<String>,
    control_id: Option<String>,
    argument: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RoleInputTriggerRequest {
    role_id: String,
    logical_control_id: String,
    event_kind: EventKind,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct LearnSessionStatus {
    active: bool,
    role_id: Option<String>,
    logical_control_id: Option<String>,
    target_device_id: Option<String>,
    expected_event_kind: Option<EventKind>,
    mode: Option<LearnMode>,
    armed_at: Option<String>,
    timeout_ms: u64,
    captured_device_id: Option<String>,
    captured_physical_control_id: Option<u16>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum LearnMode {
    Append,
    Replace,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LearnRequest {
    role_id: String,
    logical_control_id: String,
    target_device_id: Option<String>,
    expected_event_kind: Option<EventKind>,
    mode: LearnMode,
    timeout_ms: Option<u64>,
}

#[derive(Debug, Clone)]
struct ActiveLearnSession {
    request: LearnRequest,
    armed_at: Instant,
    status: LearnSessionStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct PersistedManagerState {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    #[serde(default)]
    dcsbios_config: DcsBiosConnectionConfig,
    #[serde(default)]
    mcp_config: McpConfig,
    #[serde(default)]
    device_endpoints: Vec<DeviceEndpointConfig>,
    #[serde(default)]
    device_role_assignments: Vec<DeviceRoleAssignment>,
    #[serde(default)]
    adapter_mappings: Vec<AdapterMappingConfig>,
    #[serde(default)]
    adapter_profiles: Vec<AdapterProfileConfig>,
}

impl Default for PersistedManagerState {
    fn default() -> Self {
        Self {
            schema_version: STATE_SCHEMA_VERSION,
            dcsbios_config: DcsBiosConnectionConfig::default(),
            mcp_config: McpConfig::default(),
            device_endpoints: Vec::new(),
            device_role_assignments: Vec::new(),
            adapter_mappings: Vec::new(),
            adapter_profiles: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AdapterProfileImportRequest {
    adapter_id: String,
    profile_id: String,
    label: String,
    aircraft_names: Vec<String>,
    source: String,
}

fn default_schema_version() -> u32 {
    STATE_SCHEMA_VERSION
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyDeviceRoleAssignment {
    device_id: String,
    role: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyDcsBiosMappedAction {
    identifier: String,
    argument: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyRoleControlMapping {
    control_id: u16,
    input_event: String,
    action: LegacyDcsBiosMappedAction,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyRoleMappingConfig {
    role: String,
    #[serde(default)]
    mappings: Vec<LegacyRoleControlMapping>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyPersistedManagerState {
    #[serde(default)]
    device_endpoints: Vec<DeviceEndpointConfig>,
    #[serde(default)]
    device_role_assignments: Vec<LegacyDeviceRoleAssignment>,
    #[serde(default)]
    role_mappings: Vec<LegacyRoleMappingConfig>,
}

struct ListenerHandle {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

struct DispatchWorkerHandle {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

#[derive(Debug, Clone)]
struct PhysicalControlEvent {
    endpoint_id: String,
    source_address: u8,
    device_id: String,
    control_count: u16,
    control_event: ControlEvent,
}

#[derive(Debug, Clone)]
struct DisplayCommand {
    device_id: String,
    data: DisplayData,
}

struct EndpointCommand {
    frame: Frame,
    reply: SyncSender<Result<(), String>>,
    cancelled: Arc<AtomicBool>,
}

const DCS_BIOS_ADDRESS_SPACE_BYTES: usize = 1 << 16;
const DCS_BIOS_RECEIVED_WORDS: usize = DCS_BIOS_ADDRESS_SPACE_BYTES / 64;

struct DcsBiosMemoryStore {
    map: VecMemoryMap,
    received: Box<[u64; DCS_BIOS_RECEIVED_WORDS]>,
}

impl Default for DcsBiosMemoryStore {
    fn default() -> Self {
        Self {
            map: VecMemoryMap::default(),
            received: Box::new([0; DCS_BIOS_RECEIVED_WORDS]),
        }
    }
}

impl DcsBiosMemoryStore {
    fn write_update(&mut self, update: &DcsBiosMemoryUpdate) -> Result<(), String> {
        if update.data.is_empty() {
            return Ok(());
        }
        let range = self
            .map
            .write(update.address, &update.data)
            .map_err(|error| format!("Failed to update DCS-BIOS memory map: {error}"))?;
        self.mark_received(range);
        Ok(())
    }

    fn mark_received(&mut self, range: std::ops::RangeInclusive<u16>) {
        for address in range {
            let index = address as usize;
            let word = index / 64;
            let bit = index % 64;
            self.received[word] |= 1u64 << bit;
        }
    }

    fn range_fully_received(&self, range: std::ops::RangeInclusive<u16>) -> bool {
        for address in range {
            let index = address as usize;
            let word = index / 64;
            let bit = index % 64;
            if self.received[word] & (1u64 << bit) == 0 {
                return false;
            }
        }
        true
    }

    fn read_received(&self, range: std::ops::RangeInclusive<u16>) -> Option<&[u8]> {
        if !self.range_fully_received(range.clone()) {
            return None;
        }
        self.map.read(range)
    }
}

trait InputAdapter: Send {
    fn dispatch_input(
        &self,
        config: &DcsBiosConnectionConfig,
        action: &AdapterActionConfig,
        event: &LogicalInputEvent,
    ) -> Result<(), String>;
}

struct DcsBiosAdapter;

impl InputAdapter for DcsBiosAdapter {
    fn dispatch_input(
        &self,
        config: &DcsBiosConnectionConfig,
        action: &AdapterActionConfig,
        event: &LogicalInputEvent,
    ) -> Result<(), String> {
        let payload = encode_dcsbios_action_payload(action, event)?;
        send_command_to_dcsbios(config, &payload)
    }
}

fn encode_dcsbios_action_payload(
    action: &AdapterActionConfig,
    event: &LogicalInputEvent,
) -> Result<String, String> {
    let identifier = action
        .parameters
        .get("identifier")
        .ok_or_else(|| "DCS-BIOS action is missing identifier parameter.".to_string())?;
    match action.action_id.as_str() {
        "control-command" => {
            let argument = resolve_dcsbios_argument(action, event)?;
            encode_import_command(identifier, &argument)
        }
        "control-pulse" => {
            if event.event_kind != EventKind::ButtonPushed {
                return Err("DCS-BIOS control pulse requires a Button Pushed event.".to_string());
            }
            let press_argument = action
                .parameters
                .get("argument")
                .map(String::as_str)
                .unwrap_or("1");
            let release_argument = action
                .parameters
                .get("releaseArgument")
                .map(String::as_str)
                .unwrap_or("0");
            Ok(format!(
                "{}{}",
                encode_import_command(identifier, press_argument)?,
                encode_import_command(identifier, release_argument)?
            ))
        }
        _ => Err(format!(
            "Unsupported DCS-BIOS action '{}'.",
            action.action_id
        )),
    }
}

struct AdapterRegistry {
    adapters: HashMap<&'static str, Box<dyn InputAdapter>>,
}

impl AdapterRegistry {
    fn new() -> Self {
        let mut adapters: HashMap<&'static str, Box<dyn InputAdapter>> = HashMap::new();
        adapters.insert("dcs-bios", Box::new(DcsBiosAdapter));
        Self { adapters }
    }

    fn get(&self, adapter_id: &str) -> Option<&dyn InputAdapter> {
        self.adapters.get(adapter_id).map(Box::as_ref)
    }
}

#[derive(Debug, Clone)]
struct KnownRuntimeDevice {
    device_id: String,
    control_count: u16,
    gateway_id: Option<String>,
    gateway_display_name: Option<String>,
    is_root: bool,
    last_control_seq: Option<u16>,
}

fn should_accept_control_event_seq(last_seq: &mut Option<u16>, incoming_seq: u16) -> bool {
    match *last_seq {
        None => {
            *last_seq = Some(incoming_seq);
            true
        }
        Some(previous) => {
            if incoming_seq != previous && incoming_seq.wrapping_sub(previous) < 0x8000 {
                *last_seq = Some(incoming_seq);
                true
            } else {
                false
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingChildDiscovery {
    join_id: u32,
    assigned_address: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingHubDiscovery {
    gateway_id: String,
    gateway_display_name: String,
    children: Vec<PendingChildDiscovery>,
    accepts_joins_until: Instant,
    retains_correlation_until: Instant,
}

impl PendingHubDiscovery {
    fn with_expiry(gateway_id: String, gateway_display_name: String, expires_at: Instant) -> Self {
        Self {
            gateway_id,
            gateway_display_name,
            children: Vec::new(),
            accepts_joins_until: expires_at,
            retains_correlation_until: expires_at + IMCP_CHILD_ENUMERATION_TIMEOUT,
        }
    }

    fn accepts_joins(&self, now: Instant) -> bool {
        now < self.accepts_joins_until
    }

    fn retains_correlation(&self, now: Instant) -> bool {
        now < self.retains_correlation_until
    }

    fn record_child(&mut self, join_id: u32, assigned_address: u8, now: Instant) {
        if let Some(child) = self
            .children
            .iter_mut()
            .find(|child| child.join_id == join_id)
        {
            child.assigned_address = assigned_address;
        } else {
            self.children.push(PendingChildDiscovery {
                join_id,
                assigned_address,
            });
        }

        self.accepts_joins_until = now + IMCP_CHILD_ENUMERATION_TIMEOUT;
        self.retains_correlation_until = self.accepts_joins_until + IMCP_CHILD_ENUMERATION_TIMEOUT;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QueuedHubDiscovery {
    hub_address: u8,
    gateway_id: String,
    gateway_display_name: String,
}

impl QueuedHubDiscovery {
    fn new(hub_address: u8, gateway_id: String, gateway_display_name: String) -> Self {
        Self {
            hub_address,
            gateway_id,
            gateway_display_name,
        }
    }
}

fn expire_pending_hub_discoveries(
    pending: &mut HashMap<u8, PendingHubDiscovery>,
    now: Instant,
) -> bool {
    let previous_len = pending.len();
    pending.retain(|_, context| context.retains_correlation(now));
    pending.len() != previous_len
}

fn pending_hub_address_for_join(
    pending: &HashMap<u8, PendingHubDiscovery>,
    source_address: u8,
    now: Instant,
) -> Option<u8> {
    if source_address != 0x00 {
        return None;
    }

    let mut active = pending
        .iter()
        .filter(|(_, context)| context.accepts_joins(now));
    let (&hub_address, _) = active.next()?;
    if active.next().is_some() {
        return None;
    }

    Some(hub_address)
}

fn record_pending_child_join(
    pending: &mut HashMap<u8, PendingHubDiscovery>,
    source_address: u8,
    join_id: u32,
    assigned_address: u8,
    now: Instant,
) -> Option<u8> {
    let hub_address = pending_hub_address_for_join(pending, source_address, now)?;
    let context = pending.get_mut(&hub_address)?;
    context.record_child(join_id, assigned_address, now);
    Some(hub_address)
}

fn pending_gateway_for_child_address(
    pending: &HashMap<u8, PendingHubDiscovery>,
    source_address: u8,
    now: Instant,
) -> Option<(String, String)> {
    pending.values().find_map(|context| {
        if !context.retains_correlation(now) {
            return None;
        }

        context
            .children
            .iter()
            .any(|child| child.assigned_address == source_address)
            .then(|| {
                (
                    context.gateway_id.clone(),
                    context.gateway_display_name.clone(),
                )
            })
    })
}

fn gateway_for_device_hello(
    pending: &HashMap<u8, PendingHubDiscovery>,
    previous_gateway: Option<&(String, String)>,
    source_address: u8,
    now: Instant,
) -> Option<(String, String)> {
    let pending_gateway = pending_gateway_for_child_address(pending, source_address, now)?;
    (previous_gateway == Some(&pending_gateway)).then_some(pending_gateway)
}

fn hub_requires_child_discovery(
    observed_hub_addresses: &mut HashMap<String, u8>,
    device_id: &str,
    source_address: u8,
) -> bool {
    observed_hub_addresses.retain(|existing_id, existing_address| {
        *existing_address != source_address || existing_id == device_id
    });
    observed_hub_addresses.insert(device_id.to_string(), source_address) != Some(source_address)
}

fn hub_discovery_can_advance(pending: &mut HashMap<u8, PendingHubDiscovery>, now: Instant) -> bool {
    expire_pending_hub_discoveries(pending, now);
    pending.is_empty()
}

fn queue_hub_discovery(
    observed_hub_addresses: &mut HashMap<String, u8>,
    pending: &mut HashMap<u8, PendingHubDiscovery>,
    queued: &mut VecDeque<QueuedHubDiscovery>,
    request: QueuedHubDiscovery,
) -> bool {
    if !hub_requires_child_discovery(
        observed_hub_addresses,
        &request.gateway_id,
        request.hub_address,
    ) {
        return false;
    }

    pending.retain(|address, context| {
        *address != request.hub_address && context.gateway_id != request.gateway_id
    });
    queued.retain(|queued_request| {
        queued_request.hub_address != request.hub_address
            && queued_request.gateway_id != request.gateway_id
    });
    queued.push_back(request);
    true
}

fn advance_hub_discovery(
    port: &mut dyn serialport::SerialPort,
    pending: &mut HashMap<u8, PendingHubDiscovery>,
    queued: &mut VecDeque<QueuedHubDiscovery>,
    now: Instant,
) -> Result<(), String> {
    if !hub_discovery_can_advance(pending, now) {
        return Ok(());
    }

    let Some(request) = queued.pop_front() else {
        return Ok(());
    };
    request_child_device_hello(port, request.hub_address)?;
    pending.insert(
        request.hub_address,
        PendingHubDiscovery::with_expiry(
            request.gateway_id,
            request.gateway_display_name,
            now + IMCP_CHILD_ENUMERATION_TIMEOUT,
        ),
    );
    Ok(())
}
struct EndpointListenerChannels {
    dispatch_sender: SyncSender<PhysicalControlEvent>,
    display_sender: SyncSender<DisplayCommand>,
    display_receiver: Receiver<DisplayCommand>,
    command_receiver: Receiver<EndpointCommand>,
}

fn known_runtime_devices_for_endpoint(
    devices: &[ManagedDeviceSummary],
    endpoint: &DeviceEndpointConfig,
) -> HashMap<u8, KnownRuntimeDevice> {
    devices
        .iter()
        .filter(|device| {
            device.endpoint_id == endpoint.id && device.endpoint_address == endpoint.address
        })
        .filter_map(|device| {
            Some((
                device.assigned_address?,
                KnownRuntimeDevice {
                    device_id: device.device_id.clone()?,
                    control_count: device.controls?,
                    gateway_id: device.gateway_id.clone(),
                    gateway_display_name: device.gateway_display_name.clone(),
                    is_root: device.connection_kind != "hub-child",
                    last_control_seq: None,
                },
            ))
        })
        .collect()
}

#[derive(Debug)]
struct RuntimeAddressAllocator {
    used_addresses: HashSet<u8>,
    join_addresses: HashMap<u32, u8>,
}

impl RuntimeAddressAllocator {
    fn from_known_devices(known_devices: &HashMap<u8, KnownRuntimeDevice>) -> Self {
        Self {
            used_addresses: known_devices.keys().copied().collect(),
            join_addresses: HashMap::new(),
        }
    }

    fn allocate_for_join(&mut self, join_id: u32) -> Result<u8, String> {
        if let Some(&address) = self.join_addresses.get(&join_id) {
            return Ok(address);
        }

        let address = (IMCP_FIRST_DEVICE_ADDRESS..=IMCP_LAST_DEVICE_ADDRESS)
            .find(|address| !self.used_addresses.contains(address))
            .ok_or_else(|| "IMCP device address pool exhausted.".to_string())?;
        self.used_addresses.insert(address);
        self.join_addresses.insert(join_id, address);
        Ok(address)
    }

    fn observe_device_hello(&mut self, address: u8) {
        self.used_addresses.insert(address);
        self.join_addresses
            .retain(|_, assigned_address| *assigned_address != address);
    }

    fn release_address(&mut self, address: u8) {
        if !self
            .join_addresses
            .values()
            .any(|assigned_address| *assigned_address == address)
        {
            self.used_addresses.remove(&address);
        }
    }
}

fn reconcile_known_runtime_device(
    known_devices: &mut HashMap<u8, KnownRuntimeDevice>,
    allocator: &mut RuntimeAddressAllocator,
    source_address: u8,
    probed: &ProbedImcpDevice,
    gateway: Option<&(String, String)>,
    is_root: bool,
) {
    let stale_addresses = known_devices
        .iter()
        .filter_map(|(&address, device)| {
            (address != source_address && device.device_id == probed.device_id).then_some(address)
        })
        .collect::<Vec<_>>();

    let preserved_last_control_seq = known_devices
        .get(&source_address)
        .filter(|device| device.device_id == probed.device_id)
        .and_then(|device| device.last_control_seq);
    for address in stale_addresses {
        known_devices.remove(&address);
        allocator.release_address(address);
    }

    allocator.observe_device_hello(source_address);
    known_devices.insert(
        source_address,
        KnownRuntimeDevice {
            device_id: probed.device_id.clone(),
            control_count: probed.controls,
            gateway_id: gateway.map(|(id, _)| id.clone()),
            gateway_display_name: gateway.map(|(_, display_name)| display_name.clone()),
            is_root,
            last_control_seq: preserved_last_control_seq,
        },
    );
}

fn known_gateway_for_device(
    known_devices: &HashMap<u8, KnownRuntimeDevice>,
    device_id: &str,
) -> Option<(String, String)> {
    known_devices.values().find_map(|device| {
        if device.device_id != device_id {
            return None;
        }

        Some((
            device.gateway_id.clone()?,
            device.gateway_display_name.clone()?,
        ))
    })
}

pub struct RuntimeState {
    mcp_config: Mutex<McpConfig>,
    mcp_status: Mutex<McpStatus>,
    mcp_server: Mutex<Option<mcp::McpServerHandle>>,
    config: Mutex<DcsBiosConnectionConfig>,
    status: Mutex<DcsBiosStatus>,
    adapter_catalog: AdapterCatalog,
    logs: Mutex<VecDeque<ManagerLogEntry>>,
    dcs_packet_trace: Mutex<VecDeque<DcsPacketTrace>>,
    imcp_frame_trace: Mutex<VecDeque<ImcpFrameTrace>>,
    trace_counter: AtomicU64,
    devices: Mutex<Vec<ManagedDeviceSummary>>,
    device_endpoints: Mutex<Vec<DeviceEndpointConfig>>,
    device_role_assignments: Mutex<Vec<DeviceRoleAssignment>>,
    adapter_mappings: Mutex<Vec<AdapterMappingConfig>>,
    adapter_profiles: Mutex<Vec<AdapterProfileConfig>>,
    learn_session: Mutex<Option<ActiveLearnSession>>,
    log_counter: AtomicU64,
    dispatch_seq: AtomicU64,
    listener: Mutex<Option<ListenerHandle>>,
    dcsbios_lifecycle_lock: Mutex<()>,
    endpoint_listeners: Mutex<Vec<ListenerHandle>>,
    endpoint_lifecycle_lock: Mutex<()>,
    dispatch_worker: Mutex<Option<DispatchWorkerHandle>>,
    display_senders: Mutex<HashMap<String, SyncSender<DisplayCommand>>>,
    endpoint_senders: Mutex<HashMap<String, SyncSender<EndpointCommand>>>,
    display_sequences: Mutex<HashMap<String, u16>>,
    dcsbios_memory: Arc<Mutex<DcsBiosMemoryStore>>,
}

impl Default for RuntimeState {
    fn default() -> Self {
        Self::new()
    }
}

impl RuntimeState {
    pub fn new() -> Self {
        Self {
            mcp_config: Mutex::new(McpConfig::default()),
            mcp_status: Mutex::new(McpStatus::default()),
            mcp_server: Mutex::new(None),
            config: Mutex::new(DcsBiosConnectionConfig::default()),
            status: Mutex::new(DcsBiosStatus::default()),
            adapter_catalog: AdapterCatalog::builtin(),
            logs: Mutex::new(VecDeque::new()),
            dcs_packet_trace: Mutex::new(VecDeque::new()),
            imcp_frame_trace: Mutex::new(VecDeque::new()),
            trace_counter: AtomicU64::new(0),
            devices: Mutex::new(Vec::new()),
            device_endpoints: Mutex::new(Vec::new()),
            device_role_assignments: Mutex::new(Vec::new()),
            adapter_mappings: Mutex::new(Vec::new()),
            adapter_profiles: Mutex::new(Vec::new()),
            learn_session: Mutex::new(None),
            log_counter: AtomicU64::new(0),
            dispatch_seq: AtomicU64::new(0),
            listener: Mutex::new(None),
            dcsbios_lifecycle_lock: Mutex::new(()),
            endpoint_listeners: Mutex::new(Vec::new()),
            endpoint_lifecycle_lock: Mutex::new(()),
            dispatch_worker: Mutex::new(None),
            display_senders: Mutex::new(HashMap::new()),
            endpoint_senders: Mutex::new(HashMap::new()),
            display_sequences: Mutex::new(HashMap::new()),
            dcsbios_memory: Arc::new(Mutex::new(DcsBiosMemoryStore::default())),
        }
    }

    fn record_dcs_packet(&self, source: SocketAddr, bytes: &[u8]) {
        let id = self.trace_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let preview = &bytes[..bytes.len().min(MAX_DCS_PACKET_PREVIEW_BYTES)];
        push_bounded(
            &mut lock_or_recover(&self.dcs_packet_trace),
            DcsPacketTrace {
                id,
                received_at: now_iso8601(),
                source: source.to_string(),
                size: bytes.len(),
                hex_preview: hex_encode(preview),
                truncated: preview.len() != bytes.len(),
                starts_with_sync: bytes.starts_with(&[0x55; 4]),
                bytes: Arc::from(bytes),
            },
        );
    }

    fn record_imcp_frame(&self, endpoint_id: &str, direction: &str, frame: &Frame) {
        let id = self.trace_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let (hcp, decode_error) = match frame.payload() {
            FramePayload::Data(bytes) | FramePayload::Set(bytes) => {
                match hcp::decode_app_packet(bytes.as_slice()) {
                    Ok(packet) => (serde_json::to_value(packet).ok(), None),
                    Err(error) => (None, Some(format!("HCP decode failed: {error:?}"))),
                }
            }
            _ => (None, None),
        };
        push_bounded(
            &mut lock_or_recover(&self.imcp_frame_trace),
            ImcpFrameTrace {
                id,
                observed_at: now_iso8601(),
                endpoint_id: endpoint_id.to_string(),
                direction: direction.to_string(),
                frame: Some(frame_json(frame)),
                hcp,
                decode_error,
            },
        );
    }

    fn record_imcp_decode_error(&self, endpoint_id: &str, error: String) {
        let id = self.trace_counter.fetch_add(1, Ordering::Relaxed) + 1;
        push_bounded(
            &mut lock_or_recover(&self.imcp_frame_trace),
            ImcpFrameTrace {
                id,
                observed_at: now_iso8601(),
                endpoint_id: endpoint_id.to_string(),
                direction: "rx".to_string(),
                frame: None,
                hcp: None,
                decode_error: Some(error),
            },
        );
    }

    fn snapshot(&self) -> AppSnapshot {
        let adapter_profiles = lock_or_recover(&self.adapter_profiles).clone();
        AppSnapshot {
            mcp_config: lock_or_recover(&self.mcp_config).clone(),
            mcp_status: lock_or_recover(&self.mcp_status).clone(),
            dcsbios_config: lock_or_recover(&self.config).clone(),
            dcsbios_status: lock_or_recover(&self.status).clone(),
            adapter_catalog: self.adapter_catalog.with_custom_profiles(&adapter_profiles),
            logs: lock_or_recover(&self.logs).iter().cloned().collect(),
            devices: lock_or_recover(&self.devices).clone(),
            device_endpoints: lock_or_recover(&self.device_endpoints).clone(),
            device_role_assignments: lock_or_recover(&self.device_role_assignments).clone(),
            adapter_mappings: lock_or_recover(&self.adapter_mappings).clone(),
            role_definitions: default_role_definitions(),
            learn_session: lock_or_recover(&self.learn_session)
                .as_ref()
                .map(|session| session.status.clone())
                .unwrap_or_default(),
        }
    }

    fn persisted_state(&self) -> PersistedManagerState {
        PersistedManagerState {
            schema_version: STATE_SCHEMA_VERSION,
            dcsbios_config: lock_or_recover(&self.config).clone(),
            mcp_config: lock_or_recover(&self.mcp_config).clone(),
            device_endpoints: lock_or_recover(&self.device_endpoints).clone(),
            device_role_assignments: lock_or_recover(&self.device_role_assignments).clone(),
            adapter_mappings: lock_or_recover(&self.adapter_mappings).clone(),
            adapter_profiles: lock_or_recover(&self.adapter_profiles).clone(),
        }
    }

    fn set_mcp_status(&self, app: &AppHandle, status: McpStatus) {
        *lock_or_recover(&self.mcp_status) = status.clone();
        let _ = app.emit("mcp-status-changed", status);
    }

    fn apply_mcp_config(
        self: &Arc<Self>,
        app: &AppHandle,
        config: McpConfig,
        persist: bool,
    ) -> Result<(), String> {
        if config.port == 0 {
            return Err("MCP port must be 1..65535.".to_string());
        }
        let previous = lock_or_recover(&self.mcp_config).clone();
        let server_running = lock_or_recover(&self.mcp_server)
            .as_ref()
            .is_some_and(mcp::McpServerHandle::is_running);
        if previous == config && server_running == config.enabled {
            if lock_or_recover(&self.mcp_status).error.is_some() {
                self.set_mcp_status(
                    app,
                    if config.enabled {
                        McpStatus {
                            state: "listening".to_string(),
                            url: Some(format!("http://127.0.0.1:{}/mcp", config.port)),
                            error: None,
                        }
                    } else {
                        McpStatus::default()
                    },
                );
            }
            return Ok(());
        }
        let next_server = if config.enabled {
            match mcp::start(app.clone(), Arc::clone(self), config.port) {
                Ok(server) => Some(server),
                Err(error) => {
                    let current = lock_or_recover(&self.mcp_status).clone();
                    let existing_running = lock_or_recover(&self.mcp_server)
                        .as_ref()
                        .is_some_and(mcp::McpServerHandle::is_running);
                    self.set_mcp_status(
                        app,
                        McpStatus {
                            state: if existing_running {
                                "listening"
                            } else {
                                "error"
                            }
                            .to_string(),
                            url: current.url,
                            error: Some(error.clone()),
                        },
                    );
                    self.push_log(app, "ERROR", "mcp", &error);
                    return Err(error);
                }
            }
        } else {
            None
        };
        if let Err(error) = with_persistence_lock(|| {
            if persist {
                let mut persisted = self.persisted_state();
                persisted.mcp_config = config.clone();
                persist_manager_state(app, &persisted)?;
            }
            *lock_or_recover(&self.mcp_config) = config.clone();
            Ok(())
        }) {
            if let Some(server) = next_server {
                server.cancel.cancel();
            }
            return Err(error);
        }
        let old = std::mem::replace(&mut *lock_or_recover(&self.mcp_server), next_server);
        if let Some(old) = old {
            old.stop();
        }
        self.set_mcp_status(
            app,
            if config.enabled {
                McpStatus {
                    state: "listening".to_string(),
                    url: Some(format!("http://127.0.0.1:{}/mcp", config.port)),
                    error: None,
                }
            } else {
                McpStatus::default()
            },
        );
        self.push_log(
            app,
            "INFO",
            "mcp",
            if config.enabled {
                "MCP server started."
            } else {
                "MCP server stopped."
            },
        );
        Ok(())
    }

    fn set_status(
        &self,
        app: &AppHandle,
        mut status: DcsBiosStatus,
        config_override: Option<&DcsBiosConnectionConfig>,
    ) {
        let config = config_override
            .cloned()
            .unwrap_or_else(|| lock_or_recover(&self.config).clone());
        status.diagnostics = build_diagnostics(&config, &status);
        *lock_or_recover(&self.status) = status.clone();
        let _ = app.emit("dcsbios-status-changed", status);
    }

    fn update_status<F>(&self, app: &AppHandle, mutator: F)
    where
        F: FnOnce(&mut DcsBiosStatus),
    {
        let config = lock_or_recover(&self.config).clone();
        let mut status = lock_or_recover(&self.status).clone();
        mutator(&mut status);
        status.diagnostics = build_diagnostics(&config, &status);
        *lock_or_recover(&self.status) = status.clone();
        let _ = app.emit("dcsbios-status-changed", status);
    }

    fn push_log(&self, app: &AppHandle, level: &str, source: &str, message: impl Into<String>) {
        let entry = ManagerLogEntry {
            id: self.log_counter.fetch_add(1, Ordering::Relaxed) + 1,
            at: now_iso8601(),
            level: level.to_string(),
            source: source.to_string(),
            message: message.into(),
        };

        {
            let mut logs = lock_or_recover(&self.logs);
            logs.push_front(entry.clone());
            while logs.len() > MAX_LOG_ENTRIES {
                logs.pop_back();
            }
        }

        let _ = app.emit("manager-log", entry);
    }

    fn set_devices(
        &self,
        app: &AppHandle,
        devices: Vec<ManagedDeviceSummary>,
    ) -> Vec<ManagedDeviceSummary> {
        *lock_or_recover(&self.devices) = devices.clone();
        let _ = app.emit("devices-changed", devices.clone());
        devices
    }

    fn mark_endpoint_reconnecting(&self, app: &AppHandle, endpoint: &DeviceEndpointConfig) {
        let updated = {
            let mut devices = lock_or_recover(&self.devices);
            mark_endpoint_devices_reconnecting(&mut devices, endpoint).then(|| devices.clone())
        };
        if let Some(devices) = updated {
            let _ = app.emit("devices-changed", devices);
        }
    }

    fn upsert_device_summary(&self, app: &AppHandle, summary: ManagedDeviceSummary) {
        let devices = {
            let mut devices = lock_or_recover(&self.devices);
            let existing_index = devices.iter().position(|existing| {
                let same_device = summary
                    .device_id
                    .as_ref()
                    .is_some_and(|device_id| existing.device_id.as_ref() == Some(device_id));
                let replaces_endpoint_error = existing.device_id.is_none()
                    && existing.endpoint_id == summary.endpoint_id
                    && existing.endpoint_address == summary.endpoint_address;
                same_device || replaces_endpoint_error
            });

            if let Some(index) = existing_index {
                if devices[index] == summary {
                    return;
                }
                devices[index] = summary;
            } else {
                devices.push(summary);
            }

            devices.clone()
        };
        let _ = app.emit("devices-changed", devices);
    }

    fn set_device_endpoints(
        &self,
        app: &AppHandle,
        device_endpoints: Vec<DeviceEndpointConfig>,
    ) -> Vec<DeviceEndpointConfig> {
        *lock_or_recover(&self.device_endpoints) = device_endpoints.clone();
        let _ = app.emit("device-endpoints-changed", device_endpoints.clone());
        device_endpoints
    }

    fn set_device_role_assignments(
        &self,
        app: &AppHandle,
        device_role_assignments: Vec<DeviceRoleAssignment>,
    ) -> Vec<DeviceRoleAssignment> {
        *lock_or_recover(&self.device_role_assignments) = device_role_assignments.clone();
        let _ = app.emit(
            "device-role-assignments-changed",
            device_role_assignments.clone(),
        );
        device_role_assignments
    }

    fn set_adapter_mappings(
        &self,
        app: &AppHandle,
        adapter_mappings: Vec<AdapterMappingConfig>,
    ) -> Vec<AdapterMappingConfig> {
        *lock_or_recover(&self.adapter_mappings) = adapter_mappings.clone();
        let _ = app.emit("adapter-mappings-changed", adapter_mappings.clone());
        adapter_mappings
    }

    fn set_adapter_profiles(
        &self,
        app: &AppHandle,
        adapter_profiles: Vec<AdapterProfileConfig>,
    ) -> Vec<AdapterProfileConfig> {
        *lock_or_recover(&self.adapter_profiles) = adapter_profiles.clone();
        let _ = app.emit("adapter-profiles-changed", adapter_profiles.clone());
        adapter_profiles
    }

    fn effective_adapter_catalog(&self) -> AdapterCatalog {
        let adapter_profiles = lock_or_recover(&self.adapter_profiles).clone();
        self.adapter_catalog.with_custom_profiles(&adapter_profiles)
    }

    fn active_adapter_mappings(&self) -> Vec<AdapterMappingConfig> {
        let aircraft_name = lock_or_recover(&self.status).aircraft_name.clone();
        let catalog = self.effective_adapter_catalog();
        let persisted = lock_or_recover(&self.adapter_mappings).clone();

        if let Some(profile) =
            catalog.find_profile_for_aircraft("dcs-bios", aircraft_name.as_deref())
        {
            let custom = persisted
                .iter()
                .filter(|config| {
                    config.adapter_id == "dcs-bios"
                        && config.profile_id == profile.profile_id
                        && config.aircraft_name.as_deref().is_some_and(|name| {
                            normalize_aircraft_name(name)
                                == normalize_aircraft_name(
                                    aircraft_name.as_deref().unwrap_or_default(),
                                )
                        })
                })
                .cloned()
                .collect::<Vec<_>>();
            if !custom.is_empty() {
                return custom;
            }

            return vec![build_profile_adapter_mapping("dcs-bios", profile)];
        }

        persisted
            .into_iter()
            .filter(|config| {
                config.aircraft_name.as_deref().is_none_or(|name| {
                    aircraft_name.as_deref().is_some_and(|current| {
                        normalize_aircraft_name(name) == normalize_aircraft_name(current)
                    })
                })
            })
            .collect()
    }

    fn register_display_sender(&self, device_id: String, sender: SyncSender<DisplayCommand>) {
        lock_or_recover(&self.display_senders).insert(device_id, sender);
    }

    fn clear_display_senders(&self) {
        lock_or_recover(&self.display_senders).clear();
    }

    fn send_endpoint_frame(&self, endpoint_id: &str, frame: Frame) -> Result<(), String> {
        let sender = lock_or_recover(&self.endpoint_senders)
            .get(endpoint_id)
            .cloned()
            .ok_or_else(|| format!("Endpoint '{endpoint_id}' is not listening."))?;
        let (reply, receiver) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        sender
            .try_send(EndpointCommand {
                frame,
                reply,
                cancelled: cancelled.clone(),
            })
            .map_err(|error| format!("Endpoint command queue failed: {error}"))?;
        match receiver.recv_timeout(Duration::from_secs(2)) {
            Ok(result) => result,
            Err(error) => {
                cancelled.store(true, Ordering::Relaxed);
                Err(format!("Endpoint write confirmation timed out: {error}"))
            }
        }
    }

    fn next_display_sequence(&self, device_id: &str) -> u16 {
        let mut sequences = lock_or_recover(&self.display_sequences);
        let sequence = sequences.entry(device_id.to_string()).or_insert(0);
        *sequence = sequence.wrapping_add(1);
        *sequence
    }

    fn dispatch_logical_output_event(
        &self,
        app: &AppHandle,
        assignments: &[DeviceRoleAssignment],
        event: &LogicalOutputEvent,
    ) {
        let dispatch_seq = self.dispatch_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let senders = lock_or_recover(&self.display_senders).clone();
        for (device_id, physical_display_id) in resolve_output_devices(assignments, event) {
            let Some(sender) = senders.get(&device_id) else {
                self.push_log(
                    app,
                    "DEBUG",
                    "display",
                    format!(
                        "dispatchSeq={dispatch_seq} no display transport for device {}.",
                        device_id
                    ),
                );
                continue;
            };

            let display_data = DisplayData {
                seq: self.next_display_sequence(&device_id),
                target: DisplayTarget::Indicator(physical_display_id),
                payload: event.payload.clone(),
            };
            match sender.try_send(DisplayCommand {
                device_id: device_id.clone(),
                data: display_data,
            }) {
                Ok(()) => self.push_log(
                    app,
                    "SUCCESS",
                    "display",
                    format!(
                        "dispatchSeq={dispatch_seq} queued logical output {}:{} for device {}.",
                        event.role_id, event.logical_control_id, device_id
                    ),
                ),
                Err(TrySendError::Full(_)) => self.push_log(
                    app,
                    "WARN",
                    "display",
                    format!(
                        "dispatchSeq={dispatch_seq} display queue full for device {}.",
                        device_id
                    ),
                ),
                Err(TrySendError::Disconnected(_)) => self.push_log(
                    app,
                    "WARN",
                    "display",
                    format!(
                        "dispatchSeq={dispatch_seq} display transport disconnected for device {}.",
                        device_id
                    ),
                ),
            }
        }
    }

    fn dispatch_dcsbios_memory_update(&self, app: &AppHandle, update: &DcsBiosMemoryUpdate) {
        let adapter_mappings = self.active_adapter_mappings();
        let catalog = self.effective_adapter_catalog();
        let assignments = lock_or_recover(&self.device_role_assignments).clone();
        for config in adapter_mappings
            .iter()
            .filter(|config| config.adapter_id == "dcs-bios")
        {
            for mapping in &config.output_mappings {
                if mapping.source_id != "control-output" && mapping.source_id != "memory-range" {
                    continue;
                }
                let Some((address, length)) =
                    resolve_dcsbios_output_range(&catalog, config, mapping)
                else {
                    self.push_log(
                        app,
                        "WARN",
                        "display",
                        format!(
                            "Ignoring DCS-BIOS output mapping {}:{} because its reference output is unavailable.",
                            mapping.role_id, mapping.logical_control_id
                        ),
                    );
                    continue;
                };
                if update.address != address {
                    continue;
                }
                if let Some(length) = length {
                    if update.data.len() != length {
                        continue;
                    }
                }

                let encoding = match mapping
                    .parameters
                    .get("encoding")
                    .map(|value| value.trim().to_ascii_lowercase())
                    .as_deref()
                {
                    Some("segment-map") => ByteEncoding::SegmentMap,
                    Some("utf8-text") | Some("utf8") => ByteEncoding::Utf8Text,
                    _ => ByteEncoding::MonoBitmap1bpp,
                };
                let mut data = heapless::Vec::new();
                if data.extend_from_slice(&update.data).is_err() {
                    self.push_log(
                        app,
                        "WARN",
                        "display",
                        format!(
                            "DCS-BIOS output mapping {}:{} payload is too large.",
                            mapping.role_id, mapping.logical_control_id
                        ),
                    );
                    continue;
                }
                self.dispatch_logical_output_event(
                    app,
                    &assignments,
                    &LogicalOutputEvent {
                        role_id: mapping.role_id.clone(),
                        logical_control_id: mapping.logical_control_id.clone(),
                        payload: DisplayPayload::Bytes { encoding, data },
                    },
                );
            }
        }
    }

    fn emit_learn_session(&self, app: &AppHandle, status: LearnSessionStatus) {
        let _ = app.emit("learn-session-changed", status);
    }

    fn start_learn(&self, app: &AppHandle, mut request: LearnRequest) -> Result<(), String> {
        request.role_id = request.role_id.trim().to_string();
        request.logical_control_id = request.logical_control_id.trim().to_string();
        request.target_device_id = request
            .target_device_id
            .map(|device_id| device_id.trim().to_string())
            .filter(|device_id| !device_id.is_empty());
        if request.role_id.is_empty() || request.logical_control_id.is_empty() {
            return Err("Learn requires roleId and logicalControlId.".to_string());
        }
        validate_learn_request(&request)?;

        let timeout_ms = request.timeout_ms.unwrap_or(10_000).clamp(500, 60_000);
        request.timeout_ms = Some(timeout_ms);
        let armed_at = Instant::now();
        let status = LearnSessionStatus {
            active: true,
            role_id: Some(request.role_id.clone()),
            logical_control_id: Some(request.logical_control_id.clone()),
            target_device_id: request.target_device_id.clone(),
            expected_event_kind: request.expected_event_kind,
            mode: Some(request.mode),
            armed_at: Some(now_iso8601()),
            timeout_ms,
            captured_device_id: None,
            captured_physical_control_id: None,
        };
        *lock_or_recover(&self.learn_session) = Some(ActiveLearnSession {
            request,
            armed_at,
            status: status.clone(),
        });
        self.emit_learn_session(app, status);
        self.push_log(
            app,
            "INFO",
            "mapping",
            "Started physical control learn session.",
        );
        Ok(())
    }

    fn cancel_learn(&self, app: &AppHandle) {
        let was_active = lock_or_recover(&self.learn_session).take().is_some();
        if was_active {
            self.emit_learn_session(app, LearnSessionStatus::default());
            self.push_log(
                app,
                "INFO",
                "mapping",
                "Cancelled physical control learn session.",
            );
        }
    }

    fn expire_learn(&self, app: &AppHandle) {
        let expired = {
            let mut session = lock_or_recover(&self.learn_session);
            if session.as_ref().is_some_and(|active| {
                active.armed_at.elapsed().as_millis() >= u128::from(active.status.timeout_ms)
            }) {
                session.take()
            } else {
                None
            }
        };

        if expired.is_some() {
            self.emit_learn_session(app, LearnSessionStatus::default());
            self.push_log(
                app,
                "INFO",
                "mapping",
                "Physical control learn session timed out.",
            );
        }
    }

    fn capture_learn(
        &self,
        app: &AppHandle,
        physical_event: &PhysicalControlEvent,
        event_kinds: &[EventKind],
    ) -> Result<bool, String> {
        let Some(mut session) = lock_or_recover(&self.learn_session).take() else {
            return Ok(false);
        };

        let target_matches = session
            .request
            .target_device_id
            .as_ref()
            .is_none_or(|target| target == &physical_event.device_id);
        let event_matches = session
            .request
            .expected_event_kind
            .is_none_or(|expected| event_kinds.contains(&expected));
        if !target_matches || !event_matches {
            *lock_or_recover(&self.learn_session) = Some(session);
            return Ok(false);
        }

        let request = session.request.clone();
        let persist_result = with_persistence_lock(|| {
            let assignments = apply_learn_binding(
                lock_or_recover(&self.device_role_assignments).clone(),
                &request,
                &physical_event.device_id,
                physical_event.control_event.control_id,
            );
            let mut persisted = self.persisted_state();
            persisted.device_role_assignments = assignments.clone();
            persist_manager_state(app, &persisted)?;
            self.set_device_role_assignments(app, assignments);
            Ok(())
        });
        if let Err(error) = persist_result {
            *lock_or_recover(&self.learn_session) = Some(session);
            return Err(error);
        }

        session.status.active = false;
        session.status.captured_device_id = Some(physical_event.device_id.clone());
        session.status.captured_physical_control_id = Some(physical_event.control_event.control_id);
        let status = session.status;
        self.emit_learn_session(app, status);
        self.push_log(
            app,
            "INFO",
            "mapping",
            format!(
                "Learned physical control {} from device {} for {}:{}.",
                physical_event.control_event.control_id,
                physical_event.device_id,
                request.role_id,
                request.logical_control_id
            ),
        );
        Ok(true)
    }

    fn stop_listener(&self, app: &AppHandle) {
        let _guard = lock_or_recover(&self.dcsbios_lifecycle_lock);
        self.stop_listener_locked(app);
    }

    fn stop_listener_locked(&self, app: &AppHandle) {
        let handle = lock_or_recover(&self.listener).take();
        if let Some(mut handle) = handle {
            handle.stop.store(true, Ordering::Relaxed);
            if let Some(join) = handle.join.take() {
                let _ = join.join();
            }
            self.push_log(app, "INFO", "dcsbios", "Stopped DCS-BIOS listener.");
        }
        self.set_status(
            app,
            DcsBiosStatus {
                connection_state: "stopped".to_string(),
                last_seen_at: None,
                last_packet_at: None,
                packets_per_second: 0,
                total_packets: 0,
                aircraft_name: None,
                error: None,
                diagnostics: Vec::new(),
            },
            None,
        );
    }

    fn stop_endpoint_listeners(&self, app: &AppHandle) {
        let _guard = lock_or_recover(&self.endpoint_lifecycle_lock);
        self.stop_endpoint_listeners_locked(app);
    }

    fn stop_endpoint_listeners_locked(&self, app: &AppHandle) {
        let listeners = {
            let mut listeners = lock_or_recover(&self.endpoint_listeners);
            std::mem::take(&mut *listeners)
        };

        for mut handle in listeners {
            handle.stop.store(true, Ordering::Relaxed);
            if let Some(join) = handle.join.take() {
                let _ = join.join();
            }
        }

        let dispatch_worker = lock_or_recover(&self.dispatch_worker).take();
        if let Some(mut worker) = dispatch_worker {
            worker.stop.store(true, Ordering::Relaxed);
            if let Some(join) = worker.join.take() {
                let _ = join.join();
            }
        }
        self.clear_display_senders();
        lock_or_recover(&self.endpoint_senders).clear();

        self.push_log(app, "INFO", "devices", "Stopped device endpoint listeners.");
    }

    fn start_endpoint_listeners(self: &Arc<Self>, app: AppHandle) -> Result<(), String> {
        let _guard = lock_or_recover(&self.endpoint_lifecycle_lock);
        self.start_endpoint_listeners_locked(app)
    }

    fn start_endpoint_listeners_locked(self: &Arc<Self>, app: AppHandle) -> Result<(), String> {
        self.stop_endpoint_listeners_locked(&app);

        let endpoints = sanitize_device_endpoints(lock_or_recover(&self.device_endpoints).clone());
        validate_device_endpoints(&endpoints)?;
        let (dispatch_sender, dispatch_receiver) = mpsc::sync_channel(256);
        let dispatch_stop = Arc::new(AtomicBool::new(false));
        let dispatch_stop_for_thread = dispatch_stop.clone();
        let dispatch_state = Arc::clone(self);
        let dispatch_app = app.clone();
        let dispatch_join = thread::spawn(move || {
            run_dispatch_worker(
                dispatch_state,
                dispatch_app,
                dispatch_receiver,
                dispatch_stop_for_thread,
            );
        });
        *lock_or_recover(&self.dispatch_worker) = Some(DispatchWorkerHandle {
            stop: dispatch_stop,
            join: Some(dispatch_join),
        });

        let mut listeners = Vec::new();
        for endpoint in endpoints.into_iter().filter(|entry| entry.enabled) {
            let initial_known_devices =
                known_runtime_devices_for_endpoint(&lock_or_recover(&self.devices), &endpoint);
            let stop = Arc::new(AtomicBool::new(false));
            let stop_for_thread = stop.clone();
            let app_for_thread = app.clone();
            let state = Arc::clone(self);
            let (display_sender, display_receiver) = mpsc::sync_channel(64);
            let (command_sender, command_receiver) = mpsc::sync_channel(32);
            let channels = EndpointListenerChannels {
                dispatch_sender: dispatch_sender.clone(),
                display_sender,
                display_receiver,
                command_receiver,
            };
            lock_or_recover(&self.endpoint_senders).insert(endpoint.id.clone(), command_sender);
            for device in initial_known_devices.values() {
                self.register_display_sender(
                    device.device_id.clone(),
                    channels.display_sender.clone(),
                );
            }

            let join = thread::spawn(move || {
                let state_for_run = state.clone();
                if let Err(error) = run_endpoint_listener(
                    state_for_run,
                    app_for_thread.clone(),
                    endpoint,
                    channels,
                    initial_known_devices,
                    stop_for_thread,
                ) {
                    state.push_log(&app_for_thread, "ERROR", "devices", error);
                }
            });

            listeners.push(ListenerHandle {
                stop,
                join: Some(join),
            });
        }

        *lock_or_recover(&self.endpoint_listeners) = listeners;
        Ok(())
    }

    fn restart_endpoint_listeners(self: &Arc<Self>, app: &AppHandle) -> Result<(), String> {
        self.start_endpoint_listeners(app.clone())
    }

    fn start_listener(self: &Arc<Self>, app: AppHandle) -> Result<(), String> {
        let _guard = lock_or_recover(&self.dcsbios_lifecycle_lock);
        self.start_listener_locked(app)
    }

    fn rebind_listener(self: &Arc<Self>, app: AppHandle) -> Result<(), String> {
        let _guard = lock_or_recover(&self.dcsbios_lifecycle_lock);
        self.stop_listener_locked(&app);
        self.start_listener_locked(app)
    }

    fn start_listener_locked(self: &Arc<Self>, app: AppHandle) -> Result<(), String> {
        self.stop_listener_locked(&app);

        let config = lock_or_recover(&self.config).clone();
        self.set_status(
            &app,
            DcsBiosStatus {
                connection_state: "connecting".to_string(),
                last_seen_at: None,
                last_packet_at: None,
                packets_per_second: 0,
                total_packets: 0,
                aircraft_name: None,
                error: None,
                diagnostics: Vec::new(),
            },
            Some(&config),
        );
        self.push_log(
            &app,
            "INFO",
            "dcsbios",
            format!(
                "Starting DCS-BIOS export listener: {} for exportHost {}.",
                export_binding_description(&config),
                config.export_host
            ),
        );

        let binding = bind_export_socket(&config).inspect_err(|error| {
            self.set_status(
                &app,
                DcsBiosStatus {
                    connection_state: "error".to_string(),
                    last_seen_at: None,
                    last_packet_at: None,
                    packets_per_second: 0,
                    total_packets: 0,
                    aircraft_name: None,
                    error: Some(error.clone()),
                    diagnostics: Vec::new(),
                },
                Some(&config),
            );
            self.push_log(&app, "ERROR", "dcsbios", error.clone());
        })?;

        let bind_summary = binding.description();
        let socket = binding.socket;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = stop.clone();
        let state = Arc::clone(self);
        let app_for_thread = app.clone();
        let dcsbios_memory = self.dcsbios_memory.clone();

        let join = thread::spawn(move || {
            state.push_log(
                &app_for_thread,
                "INFO",
                "dcsbios",
                format!("DCS-BIOS export socket bound on {bind_summary}."),
            );
            state.update_status(&app_for_thread, |status| {
                status.connection_state = "listening".to_string();
                status.error = None;
            });

            let mut buf = [0_u8; 65535];
            let mut stream_decoder = DcsBiosStreamDecoder::default();
            let mut aircraft_name_dirty = false;
            let mut last_rate_tick = Instant::now();
            let mut packets_in_window = 0_u32;

            while !stop_for_thread.load(Ordering::Relaxed) {
                match socket.recv_from(&mut buf) {
                    Ok((size, source)) => {
                        state.record_dcs_packet(source, &buf[..size]);
                        packets_in_window = packets_in_window.saturating_add(1);
                        let events = stream_decoder.feed(&buf[..size]);
                        let mut aircraft_update = None;
                        for event in events {
                            match event {
                                DcsBiosStreamEvent::FrameBoundary => {
                                    if aircraft_name_dirty {
                                        match extract_aircraft_name_from_memory(&dcsbios_memory) {
                                            Ok(name) => aircraft_update = Some(name),
                                            Err(error) => state.push_log(
                                                &app_for_thread,
                                                "WARN",
                                                "dcsbios",
                                                error,
                                            ),
                                        }
                                        aircraft_name_dirty = false;
                                    }
                                }
                                DcsBiosStreamEvent::MemoryUpdate(update) => {
                                    aircraft_name_dirty |= update_overlaps_aircraft_name(&update);
                                    if let Err(error) = apply_dcsbios_memory_updates(
                                        dcsbios_memory.clone(),
                                        std::slice::from_ref(&update),
                                    ) {
                                        state.push_log(&app_for_thread, "WARN", "dcsbios", error);
                                    }
                                    state.dispatch_dcsbios_memory_update(&app_for_thread, &update);
                                }
                            }
                        }
                        let now = now_iso8601();
                        let preview = extract_ascii_preview(&buf[..size]);
                        state.update_status(&app_for_thread, |status| {
                            status.connection_state = "receiving".to_string();
                            status.last_seen_at = Some(now.clone());
                            status.last_packet_at = Some(now.clone());
                            status.error = None;
                            status.total_packets = status.total_packets.saturating_add(1);
                            if let Some(name) = &aircraft_update {
                                status.aircraft_name = name.clone();
                            }
                        });
                        let _ = app_for_thread.emit(
                            "dcsbios-frame-received",
                            DcsBiosFrameEvent {
                                received_at: now,
                                size,
                                preview,
                            },
                        );

                        if last_rate_tick.elapsed() >= Duration::from_secs(1) {
                            let packets_per_second = packets_in_window;
                            packets_in_window = 0;
                            last_rate_tick = Instant::now();
                            state.update_status(&app_for_thread, |status| {
                                status.packets_per_second = packets_per_second;
                            });
                        }
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        let status = lock_or_recover(&state.status).clone();
                        let stale = status
                            .last_seen_at
                            .as_ref()
                            .and(status.last_packet_at.as_ref())
                            .is_some();
                        if stale && last_rate_tick.elapsed() >= Duration::from_secs(1) {
                            last_rate_tick = Instant::now();
                            packets_in_window = 0;
                            state.update_status(&app_for_thread, |current| {
                                current.packets_per_second = 0;
                                if current.connection_state == "receiving" {
                                    current.connection_state = "listening".to_string();
                                }
                            });
                        }
                    }
                    Err(error) => {
                        let message = format!("Receive failed: {error}");
                        state.push_log(&app_for_thread, "ERROR", "dcsbios", message.clone());
                        state.update_status(&app_for_thread, |status| {
                            status.connection_state = "error".to_string();
                            status.error = Some(message.clone());
                            status.packets_per_second = 0;
                        });
                        break;
                    }
                }
            }
        });

        *lock_or_recover(&self.listener) = Some(ListenerHandle {
            stop,
            join: Some(join),
        });

        Ok(())
    }
}

#[derive(Clone)]
struct AppState {
    inner: Arc<RuntimeState>,
}

impl AppState {
    fn new() -> Self {
        Self {
            inner: Arc::new(RuntimeState::new()),
        }
    }
}

#[tauri::command]
fn get_app_state(state: State<'_, AppState>) -> AppSnapshot {
    state.inner.snapshot()
}

#[tauri::command]
fn update_mcp_config(
    app: AppHandle,
    state: State<'_, AppState>,
    config: McpConfig,
) -> Result<AppSnapshot, String> {
    state.inner.apply_mcp_config(&app, config, true)?;
    Ok(state.inner.snapshot())
}

#[tauri::command]
fn update_dcsbios_config(
    app: AppHandle,
    state: State<'_, AppState>,
    config: DcsBiosConnectionConfig,
) -> Result<AppSnapshot, String> {
    update_dcsbios_config_inner(&app, &state.inner, config)?;
    Ok(state.inner.snapshot())
}

fn validate_dcsbios_config(config: &DcsBiosConnectionConfig) -> Result<(), String> {
    validate_dcsbios_host("exportHost", &config.export_host)?;
    validate_dcsbios_host("commandHost", &config.command_host)?;
    if config.export_port == 0 || config.command_port == 0 {
        return Err("DCS-BIOS port must be 1..65535.".to_string());
    }
    Ok(())
}

fn validate_dcsbios_host(field: &str, host: &str) -> Result<(), String> {
    if host.is_empty() {
        return Err(format!("DCS-BIOS {field} must not be empty."));
    }
    if host
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(format!(
            "DCS-BIOS {field} must not contain whitespace or control characters."
        ));
    }
    if host.contains(':') {
        return Err(format!(
            "DCS-BIOS {field} must be a host name or IPv4 address without a port."
        ));
    }
    if host.parse::<Ipv4Addr>().is_ok() {
        return Ok(());
    }
    let hostname = host.strip_suffix('.').unwrap_or(host);
    let valid_hostname = !hostname.is_empty()
        && hostname.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        });
    if valid_hostname {
        Ok(())
    } else {
        Err(format!(
            "DCS-BIOS {field} must be a valid host name or IPv4 address."
        ))
    }
}

fn export_listener_needs_rebind(
    listener_active: bool,
    previous: &DcsBiosConnectionConfig,
    next: &DcsBiosConnectionConfig,
) -> bool {
    listener_active
        && (previous.export_host != next.export_host || previous.export_port != next.export_port)
}

fn update_dcsbios_config_inner(
    app: &AppHandle,
    state: &Arc<RuntimeState>,
    config: DcsBiosConnectionConfig,
) -> Result<(), String> {
    validate_dcsbios_config(&config)?;
    let listener_active = lock_or_recover(&state.listener).is_some();
    let previous = with_persistence_lock(|| {
        let previous = lock_or_recover(&state.config).clone();
        let mut persisted = state.persisted_state();
        persisted.dcsbios_config = config.clone();
        persist_manager_state(app, &persisted)?;
        *lock_or_recover(&state.config) = config.clone();
        Ok(previous)
    })?;
    state.restart_endpoint_listeners(app)?;
    if export_listener_needs_rebind(listener_active, &previous, &config) {
        state.rebind_listener(app.clone())?;
    } else {
        state.update_status(app, |_| {});
    }
    state.push_log(
        app,
        "INFO",
        "settings",
        format!(
            "Updated DCS-BIOS config: export {}:{}, command {}:{} ({:?}).",
            config.export_host,
            config.export_port,
            config.command_host,
            config.command_port,
            config.command_transport
        ),
    );
    Ok(())
}

#[tauri::command]
fn start_dcsbios(app: AppHandle, state: State<'_, AppState>) -> Result<AppSnapshot, String> {
    state.inner.start_listener(app)?;
    Ok(state.inner.snapshot())
}

#[tauri::command]
fn stop_dcsbios(app: AppHandle, state: State<'_, AppState>) -> AppSnapshot {
    state.inner.stop_listener(&app);
    state.inner.snapshot()
}

#[tauri::command]
fn send_dcsbios_command(
    app: AppHandle,
    state: State<'_, AppState>,
    request: DcsBiosCommandRequest,
) -> Result<(), String> {
    send_dcsbios_command_inner(&app, &state.inner, request).map(|_| ())
}

fn send_dcsbios_command_inner(
    app: &AppHandle,
    state: &Arc<RuntimeState>,
    request: DcsBiosCommandRequest,
) -> Result<CommandTransport, String> {
    let config = lock_or_recover(&state.config).clone();
    let payload = normalize_command_request(request)?;
    send_command_to_dcsbios(&config, &payload)?;
    state.push_log(
        app,
        "SUCCESS",
        "dcsbios",
        format!(
            "Sent DCS-BIOS command to {}:{} via {:?}: {}",
            config.command_host,
            config.command_port,
            config.command_transport,
            payload.trim_end()
        ),
    );
    Ok(config.command_transport)
}

#[tauri::command]
fn trigger_role_input(
    app: AppHandle,
    state: State<'_, AppState>,
    request: RoleInputTriggerRequest,
) -> Result<usize, String> {
    trigger_role_input_inner(&app, &state.inner, request)
}

fn trigger_role_input_inner(
    app: &AppHandle,
    state: &Arc<RuntimeState>,
    request: RoleInputTriggerRequest,
) -> Result<usize, String> {
    let event = build_role_input_event(request)?;
    let mappings = state.active_adapter_mappings();
    let actions = resolve_adapter_actions(&mappings, &event);
    if actions.is_empty() {
        return Err(format!(
            "No Adapter mapping for Role action '{}:{} {:?}'.",
            event.role_id, event.logical_control_id, event.event_kind
        ));
    }

    let config = lock_or_recover(&state.config).clone();
    let registry = AdapterRegistry::new();
    for resolved in &actions {
        let adapter = registry
            .get(&resolved.adapter_id)
            .ok_or_else(|| format!("Adapter '{}' is not registered.", resolved.adapter_id))?;
        adapter.dispatch_input(&config, &resolved.action, &resolved.event)?;
    }
    state.push_log(
        app,
        "SUCCESS",
        "mapping",
        format!(
            "Triggered Role action {}:{} {:?} -> {} Adapter action(s).",
            event.role_id,
            event.logical_control_id,
            event.event_kind,
            actions.len()
        ),
    );
    Ok(actions.len())
}

fn build_role_input_event(request: RoleInputTriggerRequest) -> Result<LogicalInputEvent, String> {
    let role = default_role_definitions()
        .into_iter()
        .find(|role| role.role_id == request.role_id)
        .ok_or_else(|| format!("Unknown Role '{}'.", request.role_id))?;
    let control = role
        .controls
        .into_iter()
        .find(|control| control.logical_control_id == request.logical_control_id)
        .ok_or_else(|| {
            format!(
                "Unknown logical control '{}:{}'.",
                request.role_id, request.logical_control_id
            )
        })?;
    if !control.supported_events.contains(&request.event_kind) {
        return Err(format!(
            "Role action {:?} is not supported by '{}:{}'.",
            request.event_kind, request.role_id, request.logical_control_id
        ));
    }

    let value = match request.event_kind {
        EventKind::ButtonDown => ControlValue::Button { pressed: true },
        EventKind::ButtonUp | EventKind::ButtonPushed => ControlValue::Button { pressed: false },
        EventKind::EncoderDelta => ControlValue::EncoderDelta { steps: 1 },
        EventKind::AbsoluteChanged => ControlValue::Absolute { value: 0 },
        EventKind::ToggleOn => ControlValue::Toggle { state: true },
        EventKind::ToggleOff => ControlValue::Toggle { state: false },
    };
    Ok(LogicalInputEvent {
        device_id: "manager-role-input".to_string(),
        physical_control_id: u16::MAX,
        role_id: request.role_id,
        logical_control_id: request.logical_control_id,
        event_kind: request.event_kind,
        value,
    })
}

#[tauri::command]
fn save_device_endpoints(
    app: AppHandle,
    state: State<'_, AppState>,
    device_endpoints: Vec<DeviceEndpointConfig>,
) -> Result<AppSnapshot, String> {
    save_device_endpoints_inner(&app, &state.inner, device_endpoints)?;
    Ok(state.inner.snapshot())
}

fn save_device_endpoints_inner(
    app: &AppHandle,
    state: &Arc<RuntimeState>,
    device_endpoints: Vec<DeviceEndpointConfig>,
) -> Result<(), String> {
    let device_endpoints = sanitize_device_endpoints(device_endpoints);
    validate_device_endpoints(&device_endpoints)?;
    with_persistence_lock(|| {
        let mut persisted = state.persisted_state();
        persisted.device_endpoints = device_endpoints.clone();
        persist_manager_state(app, &persisted)?;
        state.set_device_endpoints(app, device_endpoints.clone());
        Ok(())
    })?;
    state.restart_endpoint_listeners(app)?;
    state.push_log(
        app,
        "INFO",
        "devices",
        "Saved device endpoints configuration.",
    );
    Ok(())
}

#[tauri::command]
async fn scan_serial_ports(state: State<'_, AppState>) -> Result<Vec<SerialPortCandidate>, String> {
    scan_serial_ports_inner(state.inner.clone()).await
}

async fn scan_serial_ports_inner(
    state: Arc<RuntimeState>,
) -> Result<Vec<SerialPortCandidate>, String> {
    let configured = lock_or_recover(&state.device_endpoints)
        .iter()
        .map(|endpoint| endpoint.address.clone())
        .collect::<HashSet<_>>();

    tauri::async_runtime::spawn_blocking(move || {
        let ports = serialport::available_ports()
            .map_err(|error| format!("Failed to list serial ports: {error}"))?;
        Ok(scan_serial_port_candidates(
            ports,
            &configured,
            |port_name| {
                let endpoint = DeviceEndpointConfig {
                    address: port_name.to_string(),
                    ..DeviceEndpointConfig::default()
                };
                probe_endpoint_root_device(&endpoint).map(|probe| probe.root)
            },
        ))
    })
    .await
    .map_err(|error| format!("Failed to join serial port scan task: {error}"))?
}

fn scan_serial_port_candidates(
    mut ports: Vec<serialport::SerialPortInfo>,
    configured: &HashSet<String>,
    mut probe: impl FnMut(&str) -> Result<ProbedImcpDevice, String>,
) -> Vec<SerialPortCandidate> {
    ports.sort_by(|left, right| left.port_name.cmp(&right.port_name));
    ports
        .into_iter()
        .filter(|port| !configured.contains(&port.port_name))
        .filter_map(|port| {
            let device = probe(&port.port_name).ok()?;
            let (manufacturer, product, vid, pid, serial_number) = match port.port_type {
                serialport::SerialPortType::UsbPort(usb) => (
                    usb.manufacturer,
                    usb.product,
                    Some(usb.vid),
                    Some(usb.pid),
                    usb.serial_number,
                ),
                _ => (None, None, None, None, None),
            };
            Some(SerialPortCandidate {
                port_name: port.port_name,
                device_name: device.display_name,
                device_kind: format_device_kind(device.device_kind).to_string(),
                device_kind_id: format_device_kind_id(device.device_kind).to_string(),
                firmware_version: device.firmware_version,
                manufacturer,
                product,
                vid,
                pid,
                serial_number,
            })
        })
        .collect()
}

async fn refresh_devices(
    app: AppHandle,
    runtime: Arc<RuntimeState>,
) -> Result<Vec<ManagedDeviceSummary>, String> {
    runtime.stop_endpoint_listeners(&app);
    let endpoints = lock_or_recover(&runtime.device_endpoints).clone();
    let endpoints = sanitize_device_endpoints(endpoints);
    let count_endpoints = endpoints.len();
    let (result, warnings) = tauri::async_runtime::spawn_blocking(move || {
        let mut warnings = Vec::new();
        let result = list_devices_for_endpoints(&endpoints, &mut warnings);
        (result, warnings)
    })
    .await
    .map_err(|error| format!("Failed to join device scan task: {error}"))?;
    for warning in warnings {
        runtime.push_log(&app, "WARN", "devices", warning);
    }
    let devices = result?;

    let count_devices = devices.len();
    let devices = runtime.set_devices(&app, devices);
    runtime.restart_endpoint_listeners(&app)?;
    runtime.push_log(
        &app,
        "INFO",
        "devices",
        format!(
            "Refreshed devices from {count_endpoints} configured endpoint(s). {count_devices} device(s) available."
        ),
    );
    Ok(devices)
}

#[tauri::command]
fn save_device_role_assignments(
    app: AppHandle,
    state: State<'_, AppState>,
    device_role_assignments: Vec<DeviceRoleAssignment>,
) -> Result<AppSnapshot, String> {
    save_device_role_assignments_inner(&app, &state.inner, device_role_assignments)?;
    Ok(state.inner.snapshot())
}

fn save_device_role_assignments_inner(
    app: &AppHandle,
    state: &Arc<RuntimeState>,
    device_role_assignments: Vec<DeviceRoleAssignment>,
) -> Result<(), String> {
    let device_role_assignments = sanitize_device_role_assignments(device_role_assignments);
    with_persistence_lock(|| {
        let mut persisted = state.persisted_state();
        persisted.device_role_assignments = device_role_assignments.clone();
        persist_manager_state(app, &persisted)?;
        state.set_device_role_assignments(app, device_role_assignments.clone());
        Ok(())
    })?;
    state.restart_endpoint_listeners(app)?;
    state.push_log(app, "INFO", "devices", "Saved device role assignments.");
    Ok(())
}

#[tauri::command]
fn save_adapter_mappings(
    app: AppHandle,
    state: State<'_, AppState>,
    adapter_mappings: Vec<AdapterMappingConfig>,
) -> Result<AppSnapshot, String> {
    save_adapter_mappings_inner(&app, &state.inner, adapter_mappings)?;
    Ok(state.inner.snapshot())
}

fn save_adapter_mappings_inner(
    app: &AppHandle,
    state: &Arc<RuntimeState>,
    adapter_mappings: Vec<AdapterMappingConfig>,
) -> Result<(), String> {
    let adapter_mappings = sanitize_adapter_mappings(adapter_mappings);
    with_persistence_lock(|| {
        let mut persisted = state.persisted_state();
        persisted.adapter_mappings = adapter_mappings.clone();
        persist_manager_state(app, &persisted)?;
        state.set_adapter_mappings(app, adapter_mappings.clone());
        Ok(())
    })?;
    state.restart_endpoint_listeners(app)?;
    state.push_log(app, "INFO", "mapping", "Saved adapter control mappings.");
    Ok(())
}

fn parse_adapter_profile_request(
    request: AdapterProfileImportRequest,
) -> Result<AdapterProfileConfig, String> {
    let adapter_id = request.adapter_id.trim().to_string();
    let profile_id = request.profile_id.trim().to_string();
    let label = request.label.trim().to_string();
    if adapter_id.is_empty() || profile_id.is_empty() || label.is_empty() {
        return Err("Adapter profile requires adapterId, profileId, and label.".to_string());
    }
    if request.source.trim().is_empty() {
        return Err("Adapter profile source is empty.".to_string());
    }

    let mut profile =
        adapter_catalog::parse_external_profile(&profile_id, &label, request.source.trim())?;
    profile.aircraft_names = request
        .aircraft_names
        .into_iter()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect();
    profile.role_bindings = infer_role_bindings(&adapter_id, &profile);
    if profile.aircraft_names.is_empty() {
        return Err("Adapter profile requires at least one aircraft name.".to_string());
    }
    if profile.role_bindings.is_empty() {
        return Err(
            "Adapter profile does not contain a category supported by the built-in Role bindings."
                .to_string(),
        );
    }

    Ok(AdapterProfileConfig {
        adapter_id,
        profile,
    })
}

#[tauri::command]
fn preview_adapter_profile(request: AdapterProfileImportRequest) -> Result<AdapterProfile, String> {
    parse_adapter_profile_request(request).map(|config| config.profile)
}

#[tauri::command]
fn save_adapter_profile(
    app: AppHandle,
    state: State<'_, AppState>,
    request: AdapterProfileImportRequest,
) -> Result<AppSnapshot, String> {
    save_adapter_profile_inner(&app, &state.inner, request)?;
    Ok(state.inner.snapshot())
}

fn save_adapter_profile_inner(
    app: &AppHandle,
    state: &Arc<RuntimeState>,
    request: AdapterProfileImportRequest,
) -> Result<(), String> {
    let profile = parse_adapter_profile_request(request)?;
    with_persistence_lock(|| {
        let mut adapter_profiles = lock_or_recover(&state.adapter_profiles).clone();
        if let Some(existing) = adapter_profiles.iter_mut().find(|existing| {
            existing.adapter_id == profile.adapter_id
                && existing.profile.profile_id == profile.profile.profile_id
        }) {
            *existing = profile;
        } else {
            adapter_profiles.push(profile);
        }
        let adapter_profiles = sanitize_adapter_profiles(adapter_profiles);
        let mut persisted = state.persisted_state();
        persisted.adapter_profiles = adapter_profiles.clone();
        persist_manager_state(app, &persisted)?;
        state.set_adapter_profiles(app, adapter_profiles);
        Ok(())
    })?;
    state.push_log(app, "INFO", "adapter", "Saved adapter aircraft profile.");
    Ok(())
}

#[tauri::command]
fn start_learn(
    app: AppHandle,
    state: State<'_, AppState>,
    request: LearnRequest,
) -> Result<AppSnapshot, String> {
    state.inner.start_learn(&app, request)?;
    Ok(state.inner.snapshot())
}

#[tauri::command]
fn cancel_learn(app: AppHandle, state: State<'_, AppState>) -> AppSnapshot {
    state.inner.cancel_learn(&app);
    state.inner.snapshot()
}

#[tauri::command]
async fn list_devices(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<ManagedDeviceSummary>, String> {
    refresh_devices(app, state.inner.clone()).await
}

fn sanitize_device_endpoints(
    device_endpoints: Vec<DeviceEndpointConfig>,
) -> Vec<DeviceEndpointConfig> {
    device_endpoints
        .into_iter()
        .map(|mut endpoint| {
            endpoint.id = endpoint.id.trim().to_string();
            endpoint.name = endpoint.name.trim().to_string();
            endpoint.address = endpoint.address.trim().to_string();
            if endpoint.baud_rate == 0 {
                endpoint.baud_rate = DEFAULT_DEVICE_ENDPOINT_BAUD_RATE;
            }
            endpoint
        })
        .collect()
}

const MIN_DEVICE_ENDPOINT_BAUD_RATE: u32 = 1_200;
const MAX_DEVICE_ENDPOINT_BAUD_RATE: u32 = 4_000_000;

fn validate_device_endpoints(device_endpoints: &[DeviceEndpointConfig]) -> Result<(), String> {
    let mut seen_ids = HashSet::new();
    let mut seen_addresses = HashSet::new();
    for endpoint in device_endpoints {
        let id = endpoint.id.trim();
        if id.is_empty() {
            return Err("Device endpoint id must not be empty.".into());
        }
        if !seen_ids.insert(id.to_string()) {
            return Err(format!("Duplicate device endpoint id '{id}'."));
        }
        if endpoint.name.trim().is_empty() {
            return Err(format!(
                "Device endpoint name for '{id}' must not be empty."
            ));
        }
        let address = endpoint.address.trim();
        if address.is_empty() {
            return Err(format!(
                "Device endpoint address for '{id}' must not be empty."
            ));
        }
        if !seen_addresses.insert(address.to_string()) {
            return Err(format!("Duplicate device endpoint address '{address}'."));
        }
        if !(MIN_DEVICE_ENDPOINT_BAUD_RATE..=MAX_DEVICE_ENDPOINT_BAUD_RATE)
            .contains(&endpoint.baud_rate)
        {
            return Err(format!(
                "Device endpoint baudRate {} for '{id}' must be {MIN_DEVICE_ENDPOINT_BAUD_RATE}..={MAX_DEVICE_ENDPOINT_BAUD_RATE}.",
                endpoint.baud_rate
            ));
        }
    }
    Ok(())
}

trait DeviceEndpointProvider {
    fn supports(&self, endpoint: &DeviceEndpointConfig) -> bool;
    fn list_devices(
        &self,
        endpoint: &DeviceEndpointConfig,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<ManagedDeviceSummary>, String>;
}

struct SerialImcpEndpointProvider;

impl DeviceEndpointProvider for SerialImcpEndpointProvider {
    fn supports(&self, endpoint: &DeviceEndpointConfig) -> bool {
        matches!(endpoint.transport, DeviceEndpointTransport::Serial)
    }

    fn list_devices(
        &self,
        endpoint: &DeviceEndpointConfig,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<ManagedDeviceSummary>, String> {
        enumerate_serial_endpoint(endpoint, warnings)
    }
}

fn list_devices_for_endpoints(
    device_endpoints: &[DeviceEndpointConfig],
    warnings: &mut Vec<String>,
) -> Result<Vec<ManagedDeviceSummary>, String> {
    let providers: [&dyn DeviceEndpointProvider; 1] = [&SerialImcpEndpointProvider];
    let mut devices = Vec::new();

    for endpoint in device_endpoints {
        if !endpoint.enabled {
            continue;
        }

        let provider = providers
            .iter()
            .find(|provider| provider.supports(endpoint))
            .ok_or_else(|| format!("No provider found for endpoint '{}'.", endpoint.name))?;

        match provider.list_devices(endpoint, warnings) {
            Ok(mut discovered) => devices.append(&mut discovered),
            Err(error) => {
                devices.push(unavailable_device_summary(endpoint, error));
            }
        }
    }

    Ok(devices)
}

fn enumerate_serial_endpoint(
    endpoint: &DeviceEndpointConfig,
    warnings: &mut Vec<String>,
) -> Result<Vec<ManagedDeviceSummary>, String> {
    let probe = probe_endpoint_root_device(endpoint)?;
    let root_connection_kind = if probe.root.device_kind == DeviceKind::ImcpHub {
        "hub"
    } else {
        "direct"
    };

    let root_summary = probed_device_to_summary(endpoint, &probe.root, root_connection_kind, None);
    let mut devices = vec![root_summary.clone()];

    let should_enumerate_children = match endpoint.role_hint {
        EndpointRoleHint::DirectDevice => false,
        EndpointRoleHint::ImcpHub => true,
        EndpointRoleHint::Auto => probe.root.device_kind == DeviceKind::ImcpHub,
    };

    if should_enumerate_children {
        let mut probe = probe;
        let children =
            enumerate_children_via_hub(&mut *probe.port, endpoint, &probe.root, warnings)?;
        devices.extend(children.into_iter().map(|child| {
            probed_device_to_summary(
                endpoint,
                &child,
                "hub-child",
                Some((&root_summary.id, root_summary.display_name.as_str())),
            )
        }));
    }

    Ok(devices)
}

fn open_serial_endpoint(
    endpoint: &DeviceEndpointConfig,
) -> serialport::Result<Box<dyn serialport::SerialPort>> {
    serialport::new(&endpoint.address, serial_endpoint_open_baud_rate(endpoint))
        .timeout(IMCP_READ_TIMEOUT)
        .open()
}

fn serial_endpoint_open_baud_rate(endpoint: &DeviceEndpointConfig) -> u32 {
    #[cfg(target_os = "macos")]
    if is_macos_pty_path(&endpoint.address) {
        // serialport uses IOSSIOSPEED for every non-zero baud rate on macOS.
        // That ioctl is unsupported by PTYs and fails with ENOTTY. A zero baud
        // rate is the crate's documented way to leave a PTY's speed unchanged.
        return 0;
    }

    endpoint.baud_rate
}

#[cfg(target_os = "macos")]
fn is_macos_pty_path(path: &str) -> bool {
    path.strip_prefix("/dev/ttys").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
    })
}

struct EndpointProbe {
    port: Box<dyn serialport::SerialPort>,
    root: ProbedImcpDevice,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProbedImcpDevice {
    display_name: String,
    firmware_version: String,
    assigned_address: Option<u8>,
    device_kind: DeviceKind,
    protocol_version: u8,
    device_id: String,
    displays: u8,
    controls: u16,
    features: String,
}

#[derive(Debug, Clone, Copy)]
struct DeviceHelloRetryState {
    attempts_sent: usize,
    next_attempt_at: Instant,
    completed: bool,
}

impl DeviceHelloRetryState {
    fn new(now: Instant) -> Self {
        Self {
            attempts_sent: 0,
            next_attempt_at: now,
            completed: false,
        }
    }

    fn should_send(&self, now: Instant) -> bool {
        !self.completed
            && self.attempts_sent < IMCP_DEVICE_HELLO_MAX_ATTEMPTS
            && now >= self.next_attempt_at
    }

    fn record_sent(&mut self, sent_at: Instant) {
        self.attempts_sent += 1;
        self.next_attempt_at = sent_at + IMCP_DEVICE_HELLO_RETRY_INTERVAL;
    }

    fn complete(&mut self) {
        self.completed = true;
    }
}

struct ObservedRuntimeDevice {
    is_root: bool,
    is_duplicate: bool,
}

fn observe_runtime_device_hello(
    known_devices: &HashMap<u8, KnownRuntimeDevice>,
    root_retry: &mut DeviceHelloRetryState,
    source_address: u8,
    probed: &ProbedImcpDevice,
    is_hub_child: bool,
) -> ObservedRuntimeDevice {
    let existing = known_devices.get(&source_address);
    let known_identity = known_devices
        .values()
        .find(|device| device.device_id == probed.device_id);
    let is_root = if is_hub_child {
        false
    } else if let Some(device) = known_identity {
        device.is_root
    } else if probed.device_kind == DeviceKind::ImcpHub {
        true
    } else {
        !known_devices.values().any(|device| device.is_root)
    };
    let is_duplicate = existing.is_some_and(|device| device.device_id == probed.device_id);
    if is_root {
        root_retry.complete();
    }
    ObservedRuntimeDevice {
        is_root,
        is_duplicate,
    }
}

fn request_device_hello_if_due(
    port: &mut dyn serialport::SerialPort,
    retry: &mut DeviceHelloRetryState,
) -> Result<(), String> {
    let now = Instant::now();
    if retry.should_send(now) {
        request_device_hello(port)?;
        retry.record_sent(Instant::now());
    }
    Ok(())
}

fn request_child_device_hello_if_due(
    port: &mut dyn serialport::SerialPort,
    hub_address: u8,
    retry: &mut DeviceHelloRetryState,
) -> Result<(), String> {
    let now = Instant::now();
    if retry.should_send(now) {
        request_child_device_hello(port, hub_address)?;
        retry.record_sent(Instant::now());
    }
    Ok(())
}

fn request_due_child_device_hellos(
    port: &mut dyn serialport::SerialPort,
    retries: &mut HashMap<u8, DeviceHelloRetryState>,
) -> Result<(), String> {
    let now = Instant::now();
    let due_addresses = retries
        .iter()
        .filter_map(|(&address, retry)| retry.should_send(now).then_some(address))
        .collect::<Vec<_>>();

    for address in due_addresses {
        request_child_device_hello(port, address)?;
        if let Some(retry) = retries.get_mut(&address) {
            retry.record_sent(Instant::now());
        }
    }

    Ok(())
}

fn probe_endpoint_root_device(endpoint: &DeviceEndpointConfig) -> Result<EndpointProbe, String> {
    let port = open_serial_endpoint(endpoint)
        .map_err(|error| format!("Failed to open {}: {error}", endpoint.address))?;
    probe_endpoint_root_device_on_port(port, endpoint)
}

fn probe_endpoint_root_device_on_port(
    mut port: Box<dyn serialport::SerialPort>,
    endpoint: &DeviceEndpointConfig,
) -> Result<EndpointProbe, String> {
    let _ = port.clear(serialport::ClearBuffer::All);

    let started_at = Instant::now();
    let mut serial_buffer = [0u8; IMCP_SERIAL_READ_BUFFER_SIZE];
    let mut rx_buffer = [0u8; IMCP_PARSER_RX_BUFFER_SIZE];
    let mut frame_buffer = [0u8; IMCP_PARSER_FRAME_BUFFER_SIZE];
    let mut parser = FrameParser::new(&mut rx_buffer, &mut frame_buffer);
    let mut assigned_address: Option<u8> = None;
    let mut hello_retry = DeviceHelloRetryState::new(started_at);

    while started_at.elapsed() < IMCP_ROOT_PROBE_TIMEOUT {
        request_device_hello_if_due(&mut *port, &mut hello_retry)?;
        match port.read(&mut serial_buffer) {
            Ok(bytes_read) if bytes_read > 0 => {
                parser
                    .write_data(&serial_buffer[..bytes_read])
                    .map_err(|error| {
                        format!(
                            "Failed to parse IMCP frame on {}: {error:?}",
                            endpoint.address
                        )
                    })?;

                while let Some(frame) = parser.next_frame() {
                    let frame = match frame {
                        Ok(frame) => frame,
                        Err(_) => continue,
                    };

                    match frame.payload() {
                        FramePayload::Join(id) => {
                            let next_address = assigned_address.unwrap_or(0x02);
                            assigned_address = Some(next_address);
                            write_frame(
                                &mut *port,
                                &new_frame(
                                    Address::Unicast(0x00),
                                    IMCP_MASTER_ADDRESS,
                                    FramePayload::SetAddress {
                                        address: next_address,
                                        id: *id,
                                    },
                                ),
                            )?;
                        }
                        FramePayload::Set(payload) => {
                            if let Some(probed) = decode_device_hello(
                                payload.as_slice(),
                                assigned_address,
                                frame.from_address(),
                            )? {
                                write_frame(
                                    &mut *port,
                                    &new_frame(
                                        Address::Unicast(frame.from_address()),
                                        IMCP_MASTER_ADDRESS,
                                        FramePayload::Ack(frame.sequence()),
                                    ),
                                )?;
                                return Ok(EndpointProbe { port, root: probed });
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
            Err(error) => return Err(format!("Failed to read {}: {error}", endpoint.address)),
        }
    }

    Err(format!(
        "No IMCP/HCP device responded on configured endpoint {}.",
        endpoint.address
    ))
}

fn enumerate_children_via_hub(
    port: &mut dyn serialport::SerialPort,
    endpoint: &DeviceEndpointConfig,
    hub: &ProbedImcpDevice,
    warnings: &mut Vec<String>,
) -> Result<Vec<ProbedImcpDevice>, String> {
    let started_at = Instant::now();
    let mut serial_buffer = [0u8; IMCP_SERIAL_READ_BUFFER_SIZE];
    let mut rx_buffer = [0u8; IMCP_PARSER_RX_BUFFER_SIZE];
    let mut frame_buffer = [0u8; IMCP_PARSER_FRAME_BUFFER_SIZE];
    let mut parser = FrameParser::new(&mut rx_buffer, &mut frame_buffer);
    let mut children = Vec::new();
    let mut seen_device_ids = HashSet::new();
    let mut hello_retry = DeviceHelloRetryState::new(started_at);
    let hub_address = hub
        .assigned_address
        .ok_or_else(|| "Hub IMCP address is missing.".to_string())?;

    while started_at.elapsed() < IMCP_CHILD_ENUMERATION_TIMEOUT {
        request_child_device_hello_if_due(port, hub_address, &mut hello_retry)?;
        match port.read(&mut serial_buffer) {
            Ok(bytes_read) if bytes_read > 0 => {
                parser
                    .write_data(&serial_buffer[..bytes_read])
                    .map_err(|error| {
                        format!(
                            "Failed to parse IMCP frame on {}: {error:?}",
                            endpoint.address
                        )
                    })?;

                while let Some(frame) = parser.next_frame() {
                    let frame = match frame {
                        Ok(frame) => frame,
                        Err(_) => continue,
                    };

                    if let FramePayload::Set(payload) = frame.payload() {
                        let probed = match decode_device_hello(
                            payload.as_slice(),
                            Some(frame.from_address()),
                            frame.from_address(),
                        ) {
                            Ok(Some(probed)) => probed,
                            Ok(None) => continue,
                            Err(error) => {
                                warnings.push(format!(
                                    "Ignoring HCP packet on {} from IMCP address {}: {error}",
                                    endpoint.address,
                                    frame.from_address()
                                ));
                                continue;
                            }
                        };
                        write_frame(
                            port,
                            &new_frame(
                                Address::Unicast(frame.from_address()),
                                IMCP_MASTER_ADDRESS,
                                FramePayload::Ack(frame.sequence()),
                            ),
                        )?;

                        if probed.device_id != hub.device_id
                            && seen_device_ids.insert(probed.device_id.clone())
                        {
                            children.push(probed);
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
            Err(error) => return Err(format!("Failed to enumerate hub children: {error}")),
        }
    }

    Ok(children)
}

fn unavailable_device_summary(
    endpoint: &DeviceEndpointConfig,
    error: String,
) -> ManagedDeviceSummary {
    ManagedDeviceSummary {
        id: format!("endpoint-error:{}", endpoint.id),
        connection_kind: "direct".to_string(),
        gateway_id: None,
        gateway_display_name: None,
        endpoint_id: endpoint.id.clone(),
        endpoint_name: endpoint.name.clone(),
        endpoint_transport: format_endpoint_transport(endpoint.transport).to_string(),
        endpoint_address: endpoint.address.clone(),
        display_name: endpoint.name.clone(),
        firmware_version: None,
        state: "error".to_string(),
        protocol: "imcp+hcp".to_string(),
        assigned_address: None,
        device_kind: None,
        device_kind_id: None,
        protocol_version: None,
        device_id: None,
        displays: None,
        controls: None,
        features: Some(error),
    }
}

fn probed_device_to_summary(
    endpoint: &DeviceEndpointConfig,
    device: &ProbedImcpDevice,
    connection_kind: &str,
    gateway: Option<(&str, &str)>,
) -> ManagedDeviceSummary {
    let stable_id = match connection_kind {
        "hub" => format!("hub:{}:{}", endpoint.id, device.device_id),
        "hub-child" => {
            let gateway_id = gateway.map(|(id, _)| id).unwrap_or("unknown");
            format!("hub-child:{gateway_id}:{}", device.device_id)
        }
        _ => format!("direct:{}:{}", endpoint.id, device.device_id),
    };

    ManagedDeviceSummary {
        id: stable_id,
        connection_kind: connection_kind.to_string(),
        gateway_id: gateway.map(|(id, _)| id.to_string()),
        gateway_display_name: gateway.map(|(_, display_name)| display_name.to_string()),
        endpoint_id: endpoint.id.clone(),
        endpoint_name: endpoint.name.clone(),
        endpoint_transport: format_endpoint_transport(endpoint.transport).to_string(),
        endpoint_address: endpoint.address.clone(),
        display_name: device.display_name.clone(),
        firmware_version: Some(device.firmware_version.clone()),
        state: "connected".to_string(),
        protocol: "imcp+hcp".to_string(),
        assigned_address: device.assigned_address,
        device_kind: Some(format_device_kind(device.device_kind).to_string()),
        device_kind_id: Some(format_device_kind_id(device.device_kind).to_string()),
        protocol_version: Some(device.protocol_version),
        device_id: Some(device.device_id.clone()),
        displays: Some(device.displays),
        controls: Some(device.controls),
        features: Some(device.features.clone()),
    }
}

fn with_persistence_lock<T>(operation: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let _guard = lock_or_recover(&PERSISTENCE_LOCK);
    operation()
}

fn atomic_write_manager_state(path: &Path, body: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("Manager state path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("Failed to create config directory: {error}"))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("Manager state path has no file name: {}", path.display()))?;

    let (temp_path, mut file) = (0..100)
        .find_map(|_| {
            let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(
                ".{file_name}.{}.{}.tmp",
                std::process::id(),
                counter
            ));
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(file) => Some(Ok((candidate, file))),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(error) => Some(Err(format!(
                    "Failed to create temporary manager state file {}: {error}",
                    candidate.display()
                ))),
            }
        })
        .ok_or_else(|| "Failed to allocate a unique temporary manager state file.".to_string())??;

    let write_result = (|| -> Result<(), String> {
        file.write_all(body)
            .map_err(|error| format!("Failed to write manager state: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("Failed to sync manager state: {error}"))?;
        drop(file);
        match fs::rename(&temp_path, path) {
            Ok(()) => Ok(()),
            Err(rename_error) => {
                if path.exists() {
                    fs::remove_file(path).map_err(|remove_error| {
                        format!(
                            "Failed to replace manager state {}: rename failed ({rename_error}); remove failed ({remove_error})",
                            path.display()
                        )
                    })?;
                    fs::rename(&temp_path, path).map_err(|retry_error| {
                        format!(
                            "Failed to replace manager state {}: {retry_error}",
                            path.display()
                        )
                    })
                } else {
                    Err(format!(
                        "Failed to replace manager state {}: {rename_error}",
                        path.display()
                    ))
                }
            }
        }
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result
}

fn persist_manager_state_to_path(
    path: &Path,
    manager_state: &PersistedManagerState,
) -> Result<(), String> {
    let body = serde_json::to_vec_pretty(manager_state)
        .map_err(|error| format!("Failed to serialize manager state: {error}"))?;
    with_persistence_lock(|| atomic_write_manager_state(path, &body))
}

fn persist_manager_state(
    app: &AppHandle,
    manager_state: &PersistedManagerState,
) -> Result<(), String> {
    let file_path = manager_state_file_path(app)?;
    let body = serde_json::to_vec_pretty(manager_state)
        .map_err(|error| format!("Failed to serialize manager state: {error}"))?;
    atomic_write_manager_state(&file_path, &body)
}

fn corrupt_state_backup_path(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(SETTINGS_FILE_NAME);
    let timestamp = Utc::now().timestamp_millis();
    let mut backup_name = file_name.to_string();
    backup_name.push_str(&format!(".corrupt-{timestamp}.bak"));
    path.with_file_name(backup_name)
}

fn load_manager_state_from_path(path: &Path) -> Result<PersistedManagerState, String> {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PersistedManagerState::default())
        }
        Err(error) => {
            return Err(format!(
                "Failed to read manager state at {}: {error}",
                path.display()
            ))
        }
    };

    if let Err(parse_error) = serde_json::from_str::<serde_json::Value>(&contents) {
        let backup_path = corrupt_state_backup_path(path);
        match fs::rename(path, &backup_path) {
            Ok(()) => {
                return Err(format!(
                    "Failed to parse manager state at {}: {parse_error}. Corrupt file moved to {}.",
                    path.display(),
                    backup_path.display()
                ))
            }
            Err(backup_error) => {
                return Err(format!(
                    "Failed to parse manager state at {}: {parse_error}. Failed to move corrupt file to {}: {backup_error}",
                    path.display(),
                    backup_path.display()
                ))
            }
        }
    }

    let (persisted, migrated) = normalize_manager_state_json(&contents).map_err(|error| {
        format!(
            "Failed to load manager state at {}: {error}",
            path.display()
        )
    })?;
    if migrated {
        persist_manager_state_to_path(path, &persisted)?;
    }
    Ok(persisted)
}

fn load_manager_state(app: &AppHandle) -> Result<PersistedManagerState, String> {
    let file_path = manager_state_file_path(app)?;
    load_manager_state_from_path(&file_path)
}

fn normalize_manager_state_json(contents: &str) -> Result<(PersistedManagerState, bool), String> {
    let value: serde_json::Value = serde_json::from_str(contents)
        .map_err(|error| format!("Failed to parse manager state: {error}"))?;
    let schema_version = match value.get("schemaVersion") {
        None => 1,
        Some(version) => version.as_u64().ok_or_else(|| {
            format!(
                "Invalid manager state schemaVersion {version}; expected a non-negative integer."
            )
        })?,
    };

    if schema_version == STATE_SCHEMA_VERSION as u64 {
        let persisted: PersistedManagerState = serde_json::from_value(value)
            .map_err(|error| format!("Failed to parse manager state v2: {error}"))?;
        return Ok((normalize_persisted_state(persisted), false));
    }
    if schema_version == 1 {
        let legacy: LegacyPersistedManagerState = serde_json::from_value(value)
            .map_err(|error| format!("Failed to parse legacy manager state: {error}"))?;
        return Ok((migrate_legacy_state(legacy), true));
    }
    if schema_version > STATE_SCHEMA_VERSION as u64 {
        return Err(format!(
            "Unsupported manager state schemaVersion {schema_version}; this Manager supports up to v{STATE_SCHEMA_VERSION}."
        ));
    }
    Err(format!(
        "Invalid manager state schemaVersion {schema_version}; expected 1 or {STATE_SCHEMA_VERSION}."
    ))
}

fn normalize_persisted_state(mut persisted: PersistedManagerState) -> PersistedManagerState {
    persisted.schema_version = STATE_SCHEMA_VERSION;
    persisted.device_endpoints = sanitize_device_endpoints(persisted.device_endpoints);
    persisted.device_role_assignments =
        sanitize_device_role_assignments(persisted.device_role_assignments);
    persisted.adapter_mappings = sanitize_adapter_mappings(persisted.adapter_mappings);
    persisted.adapter_profiles = sanitize_adapter_profiles(persisted.adapter_profiles);
    persisted
}

fn sanitize_adapter_profiles(
    adapter_profiles: Vec<AdapterProfileConfig>,
) -> Vec<AdapterProfileConfig> {
    let mut sanitized = Vec::new();
    for mut config in adapter_profiles {
        config.adapter_id = config.adapter_id.trim().to_string();
        config.profile.profile_id = config.profile.profile_id.trim().to_string();
        config.profile.label = config.profile.label.trim().to_string();
        config.profile.aircraft_names = config
            .profile
            .aircraft_names
            .into_iter()
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .collect();
        config.profile.role_bindings = config
            .profile
            .role_bindings
            .into_iter()
            .map(|mut binding| {
                binding.role_id = binding.role_id.trim().to_string();
                binding.category = binding.category.trim().to_string();
                binding
            })
            .filter(|binding| !binding.role_id.is_empty() && !binding.category.is_empty())
            .collect();
        if config.adapter_id.is_empty()
            || config.profile.profile_id.is_empty()
            || config.profile.label.is_empty()
            || config.profile.aircraft_names.is_empty()
        {
            continue;
        }
        if let Some(existing) = sanitized
            .iter_mut()
            .find(|existing: &&mut AdapterProfileConfig| {
                existing.adapter_id == config.adapter_id
                    && existing.profile.profile_id == config.profile.profile_id
            })
        {
            *existing = config;
        } else {
            sanitized.push(config);
        }
    }
    sanitized
}

fn migrate_legacy_state(legacy: LegacyPersistedManagerState) -> PersistedManagerState {
    let mut assignments = legacy
        .device_role_assignments
        .into_iter()
        .filter_map(|assignment| {
            let device_id = assignment.device_id.trim().to_string();
            let role_id = normalize_legacy_role_id(&assignment.role);
            if device_id.is_empty() || role_id.is_empty() {
                return None;
            }

            Some(DeviceRoleAssignment {
                device_id,
                role_id,
                bindings: Vec::new(),
            })
        })
        .collect::<Vec<_>>();
    let mut dcsbios_mappings = Vec::new();

    for role_config in legacy.role_mappings {
        let role_id = normalize_legacy_role_id(&role_config.role);
        if role_id.is_empty() {
            continue;
        }

        for mapping in role_config.mappings {
            let Some(event_kind) = parse_legacy_event_kind(&mapping.input_event) else {
                continue;
            };
            let logical_control_id = format!("button-{}", mapping.control_id);
            let identifier = mapping.action.identifier.trim().to_string();
            let argument = mapping.action.argument.trim().to_string();
            if identifier.is_empty() || argument.is_empty() {
                continue;
            }

            for assignment in assignments
                .iter_mut()
                .filter(|assignment| assignment.role_id == role_id)
            {
                assignment.bindings.push(PhysicalToLogicalBinding {
                    physical_control_id: mapping.control_id,
                    logical_control_id: logical_control_id.clone(),
                });
            }

            let mut parameters = HashMap::new();
            parameters.insert("identifier".to_string(), identifier);
            parameters.insert("argument".to_string(), argument);
            dcsbios_mappings.push(AdapterControlMapping {
                role_id: role_id.clone(),
                logical_control_id,
                event_kind,
                action: AdapterActionConfig {
                    action_id: "control-command".to_string(),
                    parameters,
                },
            });
        }
    }

    normalize_persisted_state(PersistedManagerState {
        schema_version: STATE_SCHEMA_VERSION,
        dcsbios_config: DcsBiosConnectionConfig::default(),
        mcp_config: McpConfig::default(),
        device_endpoints: legacy.device_endpoints,
        device_role_assignments: assignments,
        adapter_mappings: if dcsbios_mappings.is_empty() {
            Vec::new()
        } else {
            vec![AdapterMappingConfig {
                adapter_id: "dcs-bios".to_string(),
                profile_id: "default".to_string(),
                aircraft_name: None,
                profile_label: None,
                output_mappings: Vec::new(),
                mappings: dcsbios_mappings,
            }]
        },
        adapter_profiles: Vec::new(),
    })
}

fn normalize_legacy_role_id(value: &str) -> String {
    let normalized = value.trim().to_ascii_lowercase().replace('_', "-");
    match normalized.as_str() {
        "leftddi" | "left-d-d-i" => "left-ddi".to_string(),
        "rightddi" | "right-d-d-i" => "right-ddi".to_string(),
        _ => normalized,
    }
}

fn apply_learn_binding(
    mut assignments: Vec<DeviceRoleAssignment>,
    request: &LearnRequest,
    device_id: &str,
    physical_control_id: u16,
) -> Vec<DeviceRoleAssignment> {
    if request.mode == LearnMode::Replace {
        for assignment in assignments
            .iter_mut()
            .filter(|assignment| assignment.role_id == request.role_id)
        {
            assignment
                .bindings
                .retain(|binding| binding.logical_control_id != request.logical_control_id);
        }
    }

    let assignment = if let Some(assignment) = assignments.iter_mut().find(|assignment| {
        assignment.device_id == device_id && assignment.role_id == request.role_id
    }) {
        assignment
    } else {
        assignments.push(DeviceRoleAssignment {
            device_id: device_id.to_string(),
            role_id: request.role_id.clone(),
            bindings: Vec::new(),
        });
        let Some(assignment) = assignments.last_mut() else {
            return sanitize_device_role_assignments(assignments);
        };
        assignment
    };

    if !assignment.bindings.iter().any(|binding| {
        binding.physical_control_id == physical_control_id
            && binding.logical_control_id == request.logical_control_id
    }) {
        assignment.bindings.push(PhysicalToLogicalBinding {
            physical_control_id,
            logical_control_id: request.logical_control_id.clone(),
        });
    }

    sanitize_device_role_assignments(assignments)
}

fn parse_legacy_event_kind(value: &str) -> Option<EventKind> {
    match value.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "button-down" => Some(EventKind::ButtonDown),
        "button-up" => Some(EventKind::ButtonUp),
        "button-pushed" => Some(EventKind::ButtonPushed),
        "encoder-delta" => Some(EventKind::EncoderDelta),
        "absolute-changed" => Some(EventKind::AbsoluteChanged),
        "toggle-on" => Some(EventKind::ToggleOn),
        "toggle-off" => Some(EventKind::ToggleOff),
        _ => None,
    }
}

fn manager_state_file_path(app: &AppHandle) -> Result<PathBuf, String> {
    let mut dir = app
        .path()
        .app_config_dir()
        .map_err(|error| format!("Failed to resolve app config directory: {error}"))?;
    dir.push(SETTINGS_FILE_NAME);
    Ok(dir)
}

fn write_frame(port: &mut dyn serialport::SerialPort, frame: &Frame) -> Result<(), String> {
    let mut encoded = [0u8; MAX_ENCODED_FRAME_SIZE];
    let encoded_len = frame
        .encode(&mut encoded)
        .map_err(|error| format!("Failed to encode IMCP frame: {error:?}"))?;
    port.write_all(&encoded[..encoded_len])
        .map_err(|error| format!("Failed to write IMCP frame: {error}"))?;
    port.flush()
        .map_err(|error| format!("Failed to flush IMCP frame: {error}"))?;
    Ok(())
}

fn device_hello_request_frame() -> Result<Frame, String> {
    let request = encode_set_packet(&AppPacketKind::ControlEvent(ControlEvent {
        seq: 0,
        control_id: CONTROL_ID_REQUEST_DEVICE_HELLO,
        event: ControlValue::RequestDeviceHello,
    }))
    .map_err(|error| format!("Failed to encode RequestDeviceHello: {error:?}"))?;

    Ok(new_frame(
        Address::Broadcast,
        IMCP_MASTER_ADDRESS,
        FramePayload::Set(request),
    ))
}

fn request_device_hello(port: &mut dyn serialport::SerialPort) -> Result<(), String> {
    let frame = device_hello_request_frame()?;
    write_frame(port, &frame)
}

fn decode_device_hello(
    payload: &[u8],
    assigned_address: Option<u8>,
    source_address: u8,
) -> Result<Option<ProbedImcpDevice>, String> {
    let kind = match decode_set_packet(payload) {
        Ok(kind) => kind,
        Err(hcp::AppPacketError::UnsupportedVersion(version)) => {
            return Err(format!(
                "Unsupported HCP protocol version {version} (Manager expects HCP v{}).",
                hcp::APP_PROTOCOL_VERSION
            ))
        }
        Err(_) => return Ok(None),
    };

    let AppPacketKind::DeviceHello(hello) = kind else {
        return Ok(None);
    };

    let assigned_address = assigned_address
        .or_else(|| {
            (0x02..=0xFE)
                .contains(&source_address)
                .then_some(source_address)
        })
        .ok_or_else(|| "Received DeviceHello before IMCP address assignment.".to_string())?;

    Ok(Some(ProbedImcpDevice {
        display_name: format_device_kind(hello.device_kind).to_string(),
        firmware_version: format!(
            "{}.{}.{}",
            hello.firmware_version.major,
            hello.firmware_version.minor,
            hello.firmware_version.patch
        ),
        assigned_address: Some(assigned_address),
        device_kind: hello.device_kind,
        protocol_version: hello.protocol_version,
        device_id: format!("{:016X}", hello.device_id),
        displays: hello.capabilities.displays,
        controls: hello.capabilities.controls,
        features: format_capability_flags(hello.capabilities.features),
    }))
}

fn format_device_kind(kind: DeviceKind) -> &'static str {
    match kind {
        DeviceKind::UpperPanelDdi => "Upper Panel DDI",
        DeviceKind::ButtonPanel => "Button Panel",
        DeviceKind::ImcpHub => "IMCP Hub",
        _ => "Unknown Device",
    }
}

fn format_device_kind_id(kind: DeviceKind) -> &'static str {
    match kind {
        DeviceKind::UpperPanelDdi => "upper-panel-ddi",
        DeviceKind::ButtonPanel => "button-panel",
        DeviceKind::ImcpHub => "imcp-hub",
        _ => "unknown",
    }
}

fn format_endpoint_transport(transport: DeviceEndpointTransport) -> &'static str {
    match transport {
        DeviceEndpointTransport::Serial => "serial",
    }
}

fn format_capability_flags(features: u32) -> String {
    if features == 0 {
        return "none".to_string();
    }

    let mut flags = Vec::new();
    if features & (1 << 0) != 0 {
        flags.push("control-events");
    }

    if flags.is_empty() {
        format!("0x{features:08X}")
    } else {
        flags.join(", ")
    }
}

struct BoundExportSocket {
    socket: UdpSocket,
    bind_addr: SocketAddr,
    multicast_group: Option<Ipv4Addr>,
}

impl BoundExportSocket {
    fn description(&self) -> String {
        describe_export_binding(self.bind_addr, self.multicast_group)
    }
}

fn describe_export_binding(bind_addr: SocketAddr, multicast_group: Option<Ipv4Addr>) -> String {
    match multicast_group {
        Some(group) => format!("UDP {bind_addr} (multicast group {group} joined)"),
        None => format!("UDP {bind_addr} (unicast listener)"),
    }
}

fn export_binding_description(config: &DcsBiosConnectionConfig) -> String {
    let bind_addr = SocketAddr::from(([0, 0, 0, 0], config.export_port));
    let multicast_group = config
        .export_host
        .parse::<Ipv4Addr>()
        .ok()
        .filter(|address| address.is_multicast());
    describe_export_binding(bind_addr, multicast_group)
}

fn bind_export_socket(config: &DcsBiosConnectionConfig) -> Result<BoundExportSocket, String> {
    let bind_addr = SocketAddr::from(([0, 0, 0, 0], config.export_port));
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
        .map_err(|error| format!("Failed to create UDP socket: {error}"))?;
    socket
        .set_reuse_address(true)
        .map_err(|error| format!("Failed to set SO_REUSEADDR: {error}"))?;
    socket
        .bind(&bind_addr.into())
        .map_err(|error| format!("Failed to bind UDP socket on {}: {error}", bind_addr))?;

    let mut multicast_group = None;
    if let Ok(multicast_addr) = config.export_host.parse::<Ipv4Addr>() {
        if multicast_addr.is_multicast() {
            socket
                .join_multicast_v4(&multicast_addr, &Ipv4Addr::UNSPECIFIED)
                .map_err(|error| {
                    format!(
                        "Failed to join multicast group {}:{} (local bind {}): {error}",
                        config.export_host, config.export_port, bind_addr
                    )
                })?;
            multicast_group = Some(multicast_addr);
        }
    }

    let udp = UdpSocket::from(socket);
    udp.set_read_timeout(Some(Duration::from_millis(500)))
        .map_err(|error| format!("Failed to set read timeout: {error}"))?;
    let local_addr = udp.local_addr().unwrap_or(bind_addr);
    Ok(BoundExportSocket {
        socket: udp,
        bind_addr: local_addr,
        multicast_group,
    })
}

const COMMAND_TRANSPORT_TIMEOUT: Duration = Duration::from_secs(2);

fn connect_command_tcp(target: &str) -> Result<TcpStream, String> {
    let addresses = target
        .to_socket_addrs()
        .map_err(|error| format!("TCP address resolution failed for {target}: {error}"))?;
    let mut last_error = None;
    let mut connected = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, COMMAND_TRANSPORT_TIMEOUT) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(error) => {
                last_error = Some(format!("TCP connect to {address} failed: {error}"));
            }
        }
    }
    let stream = connected.ok_or_else(|| {
        last_error
            .unwrap_or_else(|| format!("TCP connect failed for {target}: no address resolved"))
    })?;
    stream
        .set_write_timeout(Some(COMMAND_TRANSPORT_TIMEOUT))
        .map_err(|error| format!("TCP write timeout configuration failed: {error}"))?;
    stream
        .set_read_timeout(Some(COMMAND_TRANSPORT_TIMEOUT))
        .map_err(|error| format!("TCP read timeout configuration failed: {error}"))?;
    Ok(stream)
}

fn send_command_to_dcsbios(config: &DcsBiosConnectionConfig, payload: &str) -> Result<(), String> {
    let target = format!("{}:{}", config.command_host, config.command_port);
    match config.command_transport {
        CommandTransport::Udp => {
            let socket = UdpSocket::bind("0.0.0.0:0")
                .map_err(|error| format!("UDP bind failed: {error}"))?;
            socket
                .set_write_timeout(Some(COMMAND_TRANSPORT_TIMEOUT))
                .map_err(|error| format!("UDP write timeout configuration failed: {error}"))?;
            socket
                .send_to(payload.as_bytes(), &target)
                .map_err(|error| format!("UDP send failed: {error}"))?;
            Ok(())
        }
        CommandTransport::Tcp => {
            let mut stream = connect_command_tcp(&target)?;
            stream
                .write_all(payload.as_bytes())
                .map_err(|error| format!("TCP send failed: {error}"))?;
            stream
                .flush()
                .map_err(|error| format!("TCP flush failed: {error}"))?;
            Ok(())
        }
    }
}

fn encode_import_command(identifier: &str, argument: &str) -> Result<String, String> {
    ImportCommand::new(identifier.trim(), argument.trim())
        .map(|command| command.encode())
        .map_err(|error| format!("Invalid DCS-BIOS command: {error}"))
}

fn build_profile_adapter_mapping(
    adapter_id: &str,
    profile: &AdapterProfile,
) -> AdapterMappingConfig {
    let mut mappings = Vec::new();
    for binding in &profile.role_bindings {
        for (index, control) in profile
            .controls
            .iter()
            .filter(|control| control.category == binding.category)
            .enumerate()
        {
            let momentary_input = control.inputs.iter().find(|input| {
                input.interface == "set_state"
                    && input.max_value == Some(1)
                    && input
                        .argument_options
                        .iter()
                        .any(|option| option.value == "0")
                    && input
                        .argument_options
                        .iter()
                        .any(|option| option.value == "1")
            });
            let input = momentary_input.or_else(|| {
                control
                    .inputs
                    .iter()
                    .find(|input| input.interface == "action" && !input.argument_options.is_empty())
                    .or_else(|| {
                        control
                            .inputs
                            .iter()
                            .find(|input| !input.argument_options.is_empty())
                    })
            });
            let Some(input) = input else {
                continue;
            };
            let logical_control_id = format!("button-{index}");
            let event_arguments: Vec<(EventKind, &str, String)> = if momentary_input.is_some() {
                vec![(EventKind::ButtonPushed, "control-pulse", "1".to_string())]
            } else if let Some(argument) = input.argument_options.first() {
                vec![(
                    EventKind::ButtonPushed,
                    "control-command",
                    argument.value.clone(),
                )]
            } else {
                continue;
            };

            for (event_kind, action_id, argument) in event_arguments {
                let mut parameters = HashMap::new();
                parameters.insert("identifier".to_string(), control.control_id.clone());
                parameters.insert("argument".to_string(), argument);
                parameters.insert("argumentMode".to_string(), "fixed".to_string());
                parameters.insert("referenceAdapter".to_string(), adapter_id.to_string());
                parameters.insert("referenceProfile".to_string(), profile.profile_id.clone());
                parameters.insert("referenceCategory".to_string(), control.category.clone());
                parameters.insert("referenceControl".to_string(), control.control_id.clone());
                parameters.insert("referenceInput".to_string(), input.input_id.clone());
                parameters.insert("referenceInterface".to_string(), input.interface.clone());
                if let Some(max_value) = input.max_value {
                    parameters.insert("maxValue".to_string(), max_value.to_string());
                }
                if let Some(suggested_step) = input.suggested_step {
                    parameters.insert("suggestedStep".to_string(), suggested_step.to_string());
                }
                if action_id == "control-pulse" {
                    parameters.insert("releaseArgument".to_string(), "0".to_string());
                }

                mappings.push(AdapterControlMapping {
                    role_id: binding.role_id.clone(),
                    logical_control_id: logical_control_id.clone(),
                    event_kind,
                    action: AdapterActionConfig {
                        action_id: action_id.to_string(),
                        parameters,
                    },
                });
            }
        }
    }

    AdapterMappingConfig {
        adapter_id: adapter_id.to_string(),
        profile_id: profile.profile_id.clone(),
        aircraft_name: profile.aircraft_names.first().cloned(),
        profile_label: Some(profile.label.clone()),
        mappings,
        output_mappings: Vec::new(),
    }
}

fn resolve_dcsbios_argument(
    action: &AdapterActionConfig,
    event: &LogicalInputEvent,
) -> Result<String, String> {
    let argument = action
        .parameters
        .get("argument")
        .ok_or_else(|| "DCS-BIOS action is missing argument parameter.".to_string())?;
    let argument_mode = action
        .parameters
        .get("argumentMode")
        .map(String::as_str)
        .unwrap_or("fixed");

    if argument_mode != "event-value" && argument != "$event-value" {
        return Ok(argument.clone());
    }

    let max_value = action
        .parameters
        .get("maxValue")
        .and_then(|value| value.parse::<i32>().ok());
    let suggested_step = action
        .parameters
        .get("suggestedStep")
        .and_then(|value| value.parse::<i32>().ok())
        .unwrap_or(3200)
        .abs();

    match (&event.value, event.event_kind) {
        (ControlValue::Absolute { value }, EventKind::AbsoluteChanged) => {
            let value = i32::from(*value).max(0);
            Ok(max_value
                .map(|max_value| value.min(max_value))
                .unwrap_or(value)
                .to_string())
        }
        (ControlValue::EncoderDelta { steps }, EventKind::EncoderDelta) => {
            let value = i32::from(*steps) * suggested_step;
            if value == 0 {
                return Err("DCS-BIOS variable-step input received a zero delta.".to_string());
            }
            Ok(format!("{value:+}"))
        }
        (ControlValue::Toggle { state }, EventKind::ToggleOn | EventKind::ToggleOff) => {
            Ok(if *state { "1" } else { "0" }.to_string())
        }
        (ControlValue::Button { pressed }, EventKind::ButtonDown | EventKind::ButtonUp) => {
            Ok(if *pressed { "1" } else { "0" }.to_string())
        }
        _ => Err(format!(
            "DCS-BIOS event-value input is incompatible with {:?}.",
            event.event_kind
        )),
    }
}

fn apply_dcsbios_memory_updates(
    memory_map: Arc<Mutex<DcsBiosMemoryStore>>,
    updates: &[DcsBiosMemoryUpdate],
) -> Result<(), String> {
    let mut memory_map = memory_map
        .lock()
        .map_err(|_| "DCS-BIOS memory map lock is poisoned.".to_string())?;
    for update in updates {
        memory_map.write_update(update)?;
    }
    Ok(())
}

fn parse_u16_value(value: &str) -> Option<u16> {
    let value = value.trim();
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        u16::from_str_radix(hex, 16).ok()
    } else {
        value.parse::<u16>().ok()
    }
}

fn resolve_dcsbios_output_range(
    catalog: &AdapterCatalog,
    config: &AdapterMappingConfig,
    mapping: &AdapterOutputMapping,
) -> Option<(u16, Option<usize>)> {
    if mapping.source_id == "control-output" {
        let profile_id = mapping
            .parameters
            .get("referenceProfile")
            .or_else(|| mapping.parameters.get("referenceModule"));
        let identifier = mapping
            .parameters
            .get("referenceControl")
            .or_else(|| mapping.parameters.get("identifier"));
        let output_id = mapping.parameters.get("referenceOutput");
        return profile_id.zip(identifier).zip(output_id).and_then(
            |((profile_id, identifier), output_id)| {
                catalog
                    .find_output(&config.adapter_id, profile_id, identifier, output_id)
                    .map(|output| (output.address, output.length.map(usize::from)))
            },
        );
    }

    mapping
        .parameters
        .get("address")
        .and_then(|value| parse_u16_value(value))
        .map(|address| {
            (
                address,
                mapping
                    .parameters
                    .get("length")
                    .and_then(|value| value.parse::<usize>().ok()),
            )
        })
}

fn request_child_device_hello(
    port: &mut dyn serialport::SerialPort,
    hub_address: u8,
) -> Result<(), String> {
    let request = encode_set_packet(&AppPacketKind::ControlEvent(ControlEvent {
        seq: 0,
        control_id: CONTROL_ID_REQUEST_DEVICE_HELLO,
        event: ControlValue::RequestDeviceHello,
    }))
    .map_err(|error| format!("Failed to encode RequestDeviceHello: {error:?}"))?;

    write_frame(
        port,
        &new_frame(
            Address::Unicast(hub_address),
            IMCP_MASTER_ADDRESS,
            FramePayload::Set(request),
        ),
    )
}

struct ControlEventContext<'a> {
    state: &'a RuntimeState,
    app: &'a AppHandle,
    config: &'a DcsBiosConnectionConfig,
    device_role_assignments: &'a [DeviceRoleAssignment],
    adapter_mappings: &'a [AdapterMappingConfig],
    adapter_registry: &'a AdapterRegistry,
}

fn process_control_event(
    context: &ControlEventContext<'_>,
    pressed_buttons: &mut HashSet<(String, u16)>,
    physical_event: &PhysicalControlEvent,
) {
    if physical_event.control_event.control_id >= physical_event.control_count {
        context.state.push_log(
            context.app,
            "WARN",
            "devices",
            format!(
                "Ignoring control {} from device {} because the device advertises only {} controls.",
                physical_event.control_event.control_id,
                physical_event.device_id,
                physical_event.control_count
            ),
        );
        return;
    }

    let was_pressed = match &physical_event.control_event.event {
        ControlValue::Button { pressed: true } => {
            let key = (
                physical_event.device_id.clone(),
                physical_event.control_event.control_id,
            );
            let was_pressed = pressed_buttons.contains(&key);
            pressed_buttons.insert(key);
            was_pressed
        }
        ControlValue::Button { pressed: false } => pressed_buttons.remove(&(
            physical_event.device_id.clone(),
            physical_event.control_event.control_id,
        )),
        _ => false,
    };

    let event_kinds = control_event_kinds(&physical_event.control_event.event, was_pressed);
    match context
        .state
        .capture_learn(context.app, physical_event, &event_kinds)
    {
        Ok(true) => return,
        Ok(false) => {}
        Err(error) => {
            context.state.push_log(
                context.app,
                "ERROR",
                "mapping",
                format!("Failed to persist learned physical control: {error}"),
            );
            return;
        }
    }

    let mut matched_logical_event = false;
    for input_event in event_kinds {
        let logical_events = resolve_logical_input_events(
            context.device_role_assignments,
            &physical_event.device_id,
            physical_event.control_event.control_id,
            input_event,
            &physical_event.control_event.event,
        );

        for logical_event in logical_events {
            matched_logical_event = true;
            for action in resolve_adapter_actions(context.adapter_mappings, &logical_event) {
                dispatch_adapter_action(context, &action);
            }
        }
    }

    if !matched_logical_event {
        context.state.push_log(
            context.app,
            "DEBUG",
            "mapping",
            format!(
                "No logical binding for device={} control={} endpoint={} address={}",
                physical_event.device_id,
                physical_event.control_event.control_id,
                physical_event.endpoint_id,
                physical_event.source_address
            ),
        );
    }
}

fn dispatch_adapter_action(context: &ControlEventContext<'_>, resolved: &ResolvedAdapterAction) {
    let dispatch_seq = context.state.dispatch_seq.fetch_add(1, Ordering::Relaxed) + 1;
    match context
        .adapter_registry
        .get(&resolved.adapter_id)
        .ok_or_else(|| format!("Adapter '{}' is not registered.", resolved.adapter_id))
        .and_then(|adapter| {
            adapter.dispatch_input(context.config, &resolved.action, &resolved.event)
        }) {
        Ok(()) => context.state.push_log(
            context.app,
            "SUCCESS",
            "mapping",
            format!(
                "dispatchSeq={dispatch_seq} mapped {}:{} {:?} -> {}:{}.",
                resolved.event.role_id,
                resolved.event.logical_control_id,
                resolved.event.event_kind,
                resolved.adapter_id,
                resolved.profile_id
            ),
        ),
        Err(error) => context.state.push_log(
            context.app,
            "ERROR",
            "mapping",
            format!(
                "dispatchSeq={dispatch_seq} failed adapter dispatch for {}:{}: {error}.",
                resolved.event.role_id, resolved.event.logical_control_id
            ),
        ),
    }
}

fn run_dispatch_worker(
    state: Arc<RuntimeState>,
    app: AppHandle,
    receiver: Receiver<PhysicalControlEvent>,
    stop: Arc<AtomicBool>,
) {
    let registry = AdapterRegistry::new();
    let mut pressed_buttons: HashSet<(String, u16)> = HashSet::new();

    state.push_log(
        &app,
        "INFO",
        "mapping",
        "Started common input dispatch worker.",
    );

    while !stop.load(Ordering::Relaxed) {
        match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(physical_event) => {
                let config = lock_or_recover(&state.config).clone();
                let assignments = lock_or_recover(&state.device_role_assignments).clone();
                let adapter_mappings = state.active_adapter_mappings();
                let context = ControlEventContext {
                    state: state.as_ref(),
                    app: &app,
                    config: &config,
                    device_role_assignments: &assignments,
                    adapter_mappings: &adapter_mappings,
                    adapter_registry: &registry,
                };
                process_control_event(&context, &mut pressed_buttons, &physical_event);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => state.expire_learn(&app),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    state.push_log(
        &app,
        "INFO",
        "mapping",
        "Stopped common input dispatch worker.",
    );
}

fn drain_display_commands(
    port: &mut dyn serialport::SerialPort,
    receiver: &Receiver<DisplayCommand>,
    known_devices: &HashMap<u8, KnownRuntimeDevice>,
    state: &RuntimeState,
    app: &AppHandle,
) -> Result<(), String> {
    loop {
        let command = match receiver.try_recv() {
            Ok(command) => command,
            Err(mpsc::TryRecvError::Empty) => return Ok(()),
            Err(mpsc::TryRecvError::Disconnected) => {
                return Err("Display dispatch queue disconnected.".to_string())
            }
        };
        let Some((&address, _)) = known_devices
            .iter()
            .find(|(_, device)| device.device_id == command.device_id)
        else {
            state.push_log(
                app,
                "DEBUG",
                "display",
                format!(
                    "Skipping display update for unknown device {}.",
                    command.device_id
                ),
            );
            continue;
        };
        let payload = encode_data_packet(&command.data)
            .map_err(|error| format!("Failed to encode HCP DisplayData: {error:?}"))?;
        write_frame(
            port,
            &new_frame(
                Address::Unicast(address),
                IMCP_MASTER_ADDRESS,
                FramePayload::Data(payload),
            ),
        )?;
    }
}

fn mark_endpoint_devices_reconnecting(
    devices: &mut [ManagedDeviceSummary],
    endpoint: &DeviceEndpointConfig,
) -> bool {
    let mut changed = false;
    for device in devices.iter_mut().filter(|device| {
        device.endpoint_id == endpoint.id && device.endpoint_address == endpoint.address
    }) {
        if device.state != "reconnecting" {
            device.state = "reconnecting".to_string();
            changed = true;
        }
    }
    changed
}

fn run_endpoint_listener(
    state: Arc<RuntimeState>,
    app: AppHandle,
    endpoint: DeviceEndpointConfig,
    channels: EndpointListenerChannels,
    mut known_devices: HashMap<u8, KnownRuntimeDevice>,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    let mut failure_logged = false;
    while !stop.load(Ordering::Relaxed) {
        match run_endpoint_listener_session(
            &state,
            &app,
            &endpoint,
            &channels,
            &mut known_devices,
            &stop,
            &mut failure_logged,
        ) {
            Ok(()) => return Ok(()),
            Err(error) => {
                if !failure_logged {
                    state.push_log(
                        &app,
                        "WARN",
                        "devices",
                        format!(
                            "Endpoint {} is unavailable: {error}. Retrying automatically.",
                            endpoint.address
                        ),
                    );
                    failure_logged = true;
                }
                state.mark_endpoint_reconnecting(&app, &endpoint);
                wait_for_endpoint_reconnect(&stop);
            }
        }
    }

    Ok(())
}

fn wait_for_endpoint_reconnect(stop: &AtomicBool) {
    let started_at = Instant::now();
    while started_at.elapsed() < IMCP_ENDPOINT_RECONNECT_DELAY {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn run_endpoint_listener_session(
    state: &RuntimeState,
    app: &AppHandle,
    endpoint: &DeviceEndpointConfig,
    channels: &EndpointListenerChannels,
    known_devices: &mut HashMap<u8, KnownRuntimeDevice>,
    stop: &AtomicBool,
    failure_logged: &mut bool,
) -> Result<(), String> {
    let mut port = open_serial_endpoint(endpoint).map_err(|error| {
        format!(
            "Failed to open endpoint listener {}: {error}",
            endpoint.address
        )
    })?;
    let _ = port.clear(serialport::ClearBuffer::All);
    if *failure_logged {
        *failure_logged = false;
        state.push_log(
            app,
            "INFO",
            "devices",
            format!(
                "Endpoint {} reconnected; listening for HCP events.",
                endpoint.address
            ),
        );
    }

    let mut serial_buffer = [0u8; IMCP_SERIAL_READ_BUFFER_SIZE];
    let mut rx_buffer = [0u8; IMCP_PARSER_RX_BUFFER_SIZE];
    let mut frame_buffer = [0u8; IMCP_PARSER_FRAME_BUFFER_SIZE];
    let mut parser = FrameParser::new(&mut rx_buffer, &mut frame_buffer);
    let mut address_allocator = RuntimeAddressAllocator::from_known_devices(known_devices);
    let mut observed_hub_addresses: HashMap<String, u8> = HashMap::new();
    let mut pending_hub_discoveries: HashMap<u8, PendingHubDiscovery> = HashMap::new();
    let mut queued_hub_discoveries: VecDeque<QueuedHubDiscovery> = VecDeque::new();
    let session_started_at = Instant::now();
    let mut root_hello_retry = DeviceHelloRetryState::new(session_started_at);
    let mut child_hello_retries: HashMap<u8, DeviceHelloRetryState> = HashMap::new();

    state.push_log(
        app,
        "INFO",
        "devices",
        format!("Listening for HCP events on {}.", endpoint.address),
    );

    while !stop.load(Ordering::Relaxed) {
        while let Ok(command) = channels.command_receiver.try_recv() {
            if command.cancelled.load(Ordering::Relaxed) {
                let _ = command
                    .reply
                    .send(Err("Endpoint write was cancelled after timeout.".into()));
                continue;
            }
            let result = write_frame(&mut *port, &command.frame);
            if result.is_ok() {
                state.record_imcp_frame(&endpoint.id, "tx", &command.frame);
            }
            let _ = command.reply.send(result.clone());
            result?;
        }
        request_device_hello_if_due(&mut *port, &mut root_hello_retry)?;
        request_due_child_device_hellos(&mut *port, &mut child_hello_retries)?;
        advance_hub_discovery(
            &mut *port,
            &mut pending_hub_discoveries,
            &mut queued_hub_discoveries,
            Instant::now(),
        )?;
        drain_display_commands(
            &mut *port,
            &channels.display_receiver,
            known_devices,
            state,
            app,
        )?;

        match port.read(&mut serial_buffer) {
            Ok(bytes_read) if bytes_read > 0 => {
                parser
                    .write_data(&serial_buffer[..bytes_read])
                    .map_err(|error| {
                        format!(
                            "Failed to parse IMCP frame on {}: {error:?}",
                            endpoint.address
                        )
                    })?;

                while let Some(frame) = parser.next_frame() {
                    let frame = match frame {
                        Ok(frame) => frame,
                        Err(error) => {
                            state.record_imcp_decode_error(&endpoint.id, format!("{error:?}"));
                            continue;
                        }
                    };
                    state.record_imcp_frame(&endpoint.id, "rx", &frame);

                    let frame_received_at = Instant::now();
                    expire_pending_hub_discoveries(&mut pending_hub_discoveries, frame_received_at);

                    match frame.payload() {
                        FramePayload::Join(join_id) => {
                            if frame.from_address() != 0x00 {
                                continue;
                            }
                            let address = address_allocator.allocate_for_join(*join_id)?;
                            if let Some(known) = known_devices.get_mut(&address) {
                                known.last_control_seq = None;
                            }
                            write_frame(
                                &mut *port,
                                &new_frame(
                                    Address::Unicast(0x00),
                                    IMCP_MASTER_ADDRESS,
                                    FramePayload::SetAddress {
                                        address,
                                        id: *join_id,
                                    },
                                ),
                            )?;
                            record_pending_child_join(
                                &mut pending_hub_discoveries,
                                frame.from_address(),
                                *join_id,
                                address,
                                frame_received_at,
                            );
                        }
                        FramePayload::Set(payload) => {
                            let probed = match decode_device_hello(
                                payload.as_slice(),
                                Some(frame.from_address()),
                                frame.from_address(),
                            ) {
                                Ok(Some(probed)) => Some(probed),
                                Ok(None) => None,
                                Err(error) => {
                                    state.push_log(
                                        app,
                                        "WARN",
                                        "devices",
                                        format!(
                                            "Ignoring HCP packet from IMCP address {} on {}: {error}",
                                            frame.from_address(),
                                            endpoint.address
                                        ),
                                    );
                                    continue;
                                }
                            };
                            if let Some(probed) = probed {
                                write_frame(
                                    &mut *port,
                                    &new_frame(
                                        Address::Unicast(frame.from_address()),
                                        IMCP_MASTER_ADDRESS,
                                        FramePayload::Ack(frame.sequence()),
                                    ),
                                )?;

                                let source_address = frame.from_address();
                                let pending_gateway = if probed.device_kind == DeviceKind::ImcpHub {
                                    None
                                } else {
                                    let previous_gateway =
                                        known_gateway_for_device(known_devices, &probed.device_id);
                                    gateway_for_device_hello(
                                        &pending_hub_discoveries,
                                        previous_gateway.as_ref(),
                                        source_address,
                                        frame_received_at,
                                    )
                                };
                                let observed = observe_runtime_device_hello(
                                    known_devices,
                                    &mut root_hello_retry,
                                    source_address,
                                    &probed,
                                    pending_gateway.is_some(),
                                );
                                let connection_kind = if probed.device_kind == DeviceKind::ImcpHub {
                                    "hub"
                                } else if pending_gateway.is_some() {
                                    "hub-child"
                                } else {
                                    "direct"
                                };
                                let summary = probed_device_to_summary(
                                    endpoint,
                                    &probed,
                                    connection_kind,
                                    pending_gateway.as_ref().map(|(id, display_name)| {
                                        (id.as_str(), display_name.as_str())
                                    }),
                                );
                                state.upsert_device_summary(app, summary.clone());
                                reconcile_known_runtime_device(
                                    known_devices,
                                    &mut address_allocator,
                                    source_address,
                                    &probed,
                                    pending_gateway.as_ref(),
                                    observed.is_root,
                                );
                                if !observed.is_duplicate {
                                    state.register_display_sender(
                                        probed.device_id.clone(),
                                        channels.display_sender.clone(),
                                    );
                                }

                                if observed.is_root && probed.device_kind == DeviceKind::ImcpHub {
                                    let retry =
                                        child_hello_retries.entry(source_address).or_insert_with(
                                            || DeviceHelloRetryState::new(Instant::now()),
                                        );
                                    request_child_device_hello_if_due(
                                        &mut *port,
                                        source_address,
                                        retry,
                                    )?;
                                    let request = QueuedHubDiscovery::new(
                                        source_address,
                                        summary.id,
                                        summary.display_name,
                                    );
                                    if queue_hub_discovery(
                                        &mut observed_hub_addresses,
                                        &mut pending_hub_discoveries,
                                        &mut queued_hub_discoveries,
                                        request,
                                    ) {
                                        advance_hub_discovery(
                                            &mut *port,
                                            &mut pending_hub_discoveries,
                                            &mut queued_hub_discoveries,
                                            frame_received_at,
                                        )?;
                                    }
                                }

                                continue;
                            }

                            let kind = match decode_set_packet(payload.as_slice()) {
                                Ok(kind) => kind,
                                Err(hcp::AppPacketError::UnsupportedVersion(version)) => {
                                    state.push_log(
                                        app,
                                        "WARN",
                                        "devices",
                                        format!(
                                            "Unsupported HCP protocol version {version} from IMCP address {} on {} (Manager expects HCP v{}).",
                                            frame.from_address(),
                                            endpoint.address,
                                            hcp::APP_PROTOCOL_VERSION
                                        ),
                                    );
                                    continue;
                                }
                                Err(_) => continue,
                            };

                            if let AppPacketKind::ControlEvent(control_event) = kind {
                                write_frame(
                                    &mut *port,
                                    &new_frame(
                                        Address::Unicast(frame.from_address()),
                                        IMCP_MASTER_ADDRESS,
                                        FramePayload::Ack(frame.sequence()),
                                    ),
                                )?;
                                let source_address = frame.from_address();
                                let Some(device) = known_devices.get_mut(&source_address) else {
                                    state.push_log(
                                        app,
                                        "WARN",
                                        "devices",
                                        format!(
                                            "Ignoring control event from unknown IMCP address {source_address}."
                                        ),
                                    );
                                    continue;
                                };
                                if !should_accept_control_event_seq(
                                    &mut device.last_control_seq,
                                    control_event.seq,
                                ) {
                                    state.push_log(
                                        app,
                                        "DEBUG",
                                        "devices",
                                        format!(
                                            "Ignoring duplicate or stale control event seq {} from device {}.",
                                            control_event.seq, device.device_id
                                        ),
                                    );
                                    continue;
                                }
                                let physical_event = PhysicalControlEvent {
                                    endpoint_id: endpoint.id.clone(),
                                    source_address,
                                    device_id: device.device_id.clone(),
                                    control_count: device.control_count,
                                    control_event,
                                };
                                match channels.dispatch_sender.try_send(physical_event) {
                                    Ok(()) => {}
                                    Err(TrySendError::Full(_)) => state.push_log(
                                        app,
                                        "WARN",
                                        "mapping",
                                        format!(
                                            "Input dispatch queue is full; dropping control event from {}.",
                                            device.device_id
                                        ),
                                    ),
                                    Err(TrySendError::Disconnected(_)) => {
                                        return Err("Input dispatch worker disconnected.".to_string())
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                advance_hub_discovery(
                    &mut *port,
                    &mut pending_hub_discoveries,
                    &mut queued_hub_discoveries,
                    Instant::now(),
                )?;
            }
            Err(error) => {
                return Err(format!(
                    "Failed to read endpoint {} for control events: {error}",
                    endpoint.address
                ));
            }
        }
    }

    Ok(())
}

fn validate_learn_request(request: &LearnRequest) -> Result<(), String> {
    let roles = default_role_definitions();
    let role = roles
        .iter()
        .find(|role| role.role_id == request.role_id)
        .ok_or_else(|| format!("Unknown Role '{}'.", request.role_id))?;
    let control = role
        .controls
        .iter()
        .find(|control| control.logical_control_id == request.logical_control_id)
        .ok_or_else(|| {
            format!(
                "Unknown logical control '{}:{}'.",
                request.role_id, request.logical_control_id
            )
        })?;
    if let Some(expected_event_kind) = request.expected_event_kind {
        if !control.supported_events.contains(&expected_event_kind) {
            return Err(format!(
                "Role action {:?} is not supported by '{}:{}'.",
                expected_event_kind, request.role_id, request.logical_control_id
            ));
        }
    }
    Ok(())
}

fn normalize_command_request(request: DcsBiosCommandRequest) -> Result<String, String> {
    let raw = request.raw_command.unwrap_or_default();
    let trimmed = raw.trim();
    if !trimmed.is_empty() {
        if trimmed
            .chars()
            .any(|character| character == '\r' || character == '\n' || character.is_control())
        {
            return Err(
                "rawCommand must contain a single line without control characters.".to_string(),
            );
        }
        return Ok(format!("{trimmed}\n"));
    }

    let control_id = request.control_id.unwrap_or_default().trim().to_string();
    let argument = request.argument.unwrap_or_default().trim().to_string();

    if control_id.is_empty() || argument.is_empty() {
        return Err("Provide either rawCommand or both controlId and argument.".to_string());
    }

    encode_import_command(&control_id, &argument)
}

fn build_diagnostics(config: &DcsBiosConnectionConfig, status: &DcsBiosStatus) -> Vec<String> {
    let binding = export_binding_description(config);
    match status.connection_state.as_str() {
        "stopped" => vec!["DCS-BIOS listener is stopped.".to_string()],
        "connecting" => vec![format!(
            "Binding {binding} for exportHost {}.",
            config.export_host
        )],
        "listening" => vec![
            format!(
                "Listening on {binding} for exportHost {} but no fresh export packets are arriving.",
                config.export_host
            ),
            "Check Export.lua / DCS-BIOS installation, firewall rules, and ProtocolIO.lua export target."
                .to_string(),
        ],
        "receiving" => {
            let mut diagnostics = vec![format!(
                "Receiving export packets on {binding} for exportHost {}.",
                config.export_host
            )];
            diagnostics.push(format!(
                "Commands will be sent to {}:{} via {:?}.",
                config.command_host, config.command_port, config.command_transport
            ));
            diagnostics
        }
        "error" => vec![
            status
                .error
                .clone()
                .unwrap_or_else(|| "Unknown DCS-BIOS error.".to_string()),
            "If DCS runs on another PC, confirm multicast routing or switch DCS-BIOS to a reachable unicast address."
                .to_string(),
        ],
        _ => Vec::new(),
    }
}

fn extract_ascii_preview(buf: &[u8]) -> Option<String> {
    let mut current = String::new();
    let mut segments = Vec::new();

    for byte in buf {
        let ch = *byte as char;
        if ch.is_ascii_graphic() || ch == ' ' || ch == '_' || ch == '-' {
            current.push(ch);
        } else if current.len() >= 4 {
            segments.push(current.clone());
            current.clear();
        } else {
            current.clear();
        }
    }

    if current.len() >= 4 {
        segments.push(current);
    }

    segments.into_iter().max_by_key(|segment| segment.len())
}

fn update_overlaps_aircraft_name(update: &DcsBiosMemoryUpdate) -> bool {
    let update_start = usize::from(update.address);
    let update_end = update_start.saturating_add(update.data.len());
    let aircraft_start = usize::from(DCS_BIOS_AIRCRAFT_NAME_ADDRESS);
    let aircraft_end = aircraft_start + DCS_BIOS_AIRCRAFT_NAME_LENGTH;
    update_start < aircraft_end && update_end > aircraft_start
}

fn extract_aircraft_name_from_memory(
    memory_map: &Arc<Mutex<DcsBiosMemoryStore>>,
) -> Result<Option<String>, String> {
    let memory_map = memory_map
        .lock()
        .map_err(|_| "DCS-BIOS memory map lock is poisoned.".to_string())?;
    let end_address = DCS_BIOS_AIRCRAFT_NAME_ADDRESS
        .saturating_add(DCS_BIOS_AIRCRAFT_NAME_LENGTH as u16)
        .saturating_sub(1);
    let bytes = memory_map
        .read_received(DCS_BIOS_AIRCRAFT_NAME_ADDRESS..=end_address)
        .ok_or_else(|| "DCS-BIOS aircraft name is incomplete.".to_string())?
        .iter()
        .copied()
        .take_while(|byte| *byte != 0)
        .collect::<Vec<_>>();
    let name = String::from_utf8_lossy(&bytes).trim().to_string();
    if name.is_empty() || name.eq_ignore_ascii_case("NONE") {
        Ok(None)
    } else {
        Ok(Some(name))
    }
}

fn now_iso8601() -> String {
    Utc::now().to_rfc3339()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let mcp_cli = parse_mcp_cli_overrides(std::env::args().skip(1));
    tauri::Builder::default()
        .manage(AppState::new())
        .setup(move |app| {
            let app_handle = app.handle().clone();
            let state = app.state::<AppState>().inner.clone();

            match load_manager_state(&app_handle) {
                Ok(manager_state) => {
                    *lock_or_recover(&state.config) = manager_state.dcsbios_config.clone();
                    *lock_or_recover(&state.mcp_config) = manager_state.mcp_config.clone();
                    state.set_device_endpoints(&app_handle, manager_state.device_endpoints.clone());
                    state.set_device_role_assignments(
                        &app_handle,
                        manager_state.device_role_assignments.clone(),
                    );
                    state.set_adapter_mappings(&app_handle, manager_state.adapter_mappings.clone());
                    state.set_adapter_profiles(&app_handle, manager_state.adapter_profiles.clone());
                    if !manager_state.device_endpoints.is_empty() {
                        tauri::async_runtime::spawn({
                            let app_handle = app_handle.clone();
                            let state = state.clone();
                            async move {
                                if let Err(error) =
                                    refresh_devices(app_handle.clone(), state.clone()).await
                                {
                                    state.push_log(&app_handle, "WARN", "devices", error);
                                }
                            }
                        });
                    } else if let Err(error) = state.restart_endpoint_listeners(&app_handle) {
                        state.push_log(&app_handle, "WARN", "devices", error);
                    }
                    let mcp_start = if mcp_cli.enable {
                        McpConfig {
                            enabled: true,
                            port: mcp_cli.port.unwrap_or(manager_state.mcp_config.port),
                        }
                    } else if manager_state.mcp_config.enabled {
                        manager_state.mcp_config.clone()
                    } else {
                        McpConfig::default()
                    };
                    if mcp_start.enabled {
                        if let Err(error) = state.apply_mcp_config(&app_handle, mcp_start, false) {
                            state.push_log(&app_handle, "ERROR", "mcp", error);
                        } else if mcp_cli.enable {
                            state.push_log(
                                &app_handle,
                                "INFO",
                                "mcp",
                                "MCP server enabled for this session via command line (not saved).",
                            );
                        }
                    }
                }
                Err(error) => state.push_log(&app_handle, "ERROR", "settings", error),
            }

            if let Err(error) = state.start_listener(app_handle.clone()) {
                state.push_log(&app_handle, "ERROR", "dcsbios", error);
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_app_state,
            update_mcp_config,
            update_dcsbios_config,
            start_dcsbios,
            stop_dcsbios,
            send_dcsbios_command,
            trigger_role_input,
            save_device_endpoints,
            save_device_role_assignments,
            save_adapter_mappings,
            preview_adapter_profile,
            save_adapter_profile,
            start_learn,
            cancel_learn,
            scan_serial_ports,
            list_devices
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                if let Some(server) =
                    lock_or_recover(&app.state::<AppState>().inner.mcp_server).take()
                {
                    server.stop();
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mcp_cli_overrides_accepts_flags() {
        assert_eq!(
            parse_mcp_cli_overrides(["--mcp".to_string()]),
            McpCliOverrides {
                enable: true,
                port: None,
            }
        );
        assert_eq!(
            parse_mcp_cli_overrides(["--mcp-port".to_string(), "9123".to_string()]),
            McpCliOverrides {
                enable: true,
                port: Some(9123),
            }
        );
        assert_eq!(
            parse_mcp_cli_overrides(["--mcp-port=8765".to_string()]),
            McpCliOverrides {
                enable: true,
                port: Some(8765),
            }
        );
        assert_eq!(
            parse_mcp_cli_overrides(Vec::<String>::new()),
            McpCliOverrides::default()
        );
    }

    struct TempTestDir(PathBuf);

    impl TempTestDir {
        fn new(label: &str) -> Self {
            static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(0);
            let unique = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("manager-{label}-{}-{unique}", std::process::id()));
            fs::create_dir_all(&path).expect("create temp test dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn state_with_mcp_port(port: u16) -> PersistedManagerState {
        let mut state = PersistedManagerState::default();
        state.mcp_config = McpConfig {
            enabled: true,
            port,
        };
        state
    }

    #[test]
    fn persist_manager_state_writes_atomically_without_temp_files() {
        let dir = TempTestDir::new("atomic-write");
        let path = dir.path().join(SETTINGS_FILE_NAME);
        let expected = state_with_mcp_port(9123);

        persist_manager_state_to_path(&path, &expected).expect("atomic write");

        let contents = fs::read_to_string(&path).expect("read written state");
        let (loaded, migrated) = normalize_manager_state_json(&contents).expect("valid json");
        assert!(!migrated);
        assert_eq!(loaded, expected);
        let entries = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(entries, vec![std::ffi::OsString::from(SETTINGS_FILE_NAME)]);
        assert!(!entries
            .iter()
            .any(|name| name.to_string_lossy().ends_with(".tmp")));
    }

    #[test]
    fn persist_manager_state_serializes_concurrent_writes() {
        let dir = TempTestDir::new("concurrent-write");
        let path = dir.path().join(SETTINGS_FILE_NAME);
        let writers = (0..8)
            .map(|index| {
                let path = path.clone();
                thread::spawn(move || {
                    for attempt in 0..25_u16 {
                        let state = state_with_mcp_port(9000 + index * 100 + attempt);
                        persist_manager_state_to_path(&path, &state).expect("concurrent write");
                    }
                })
            })
            .collect::<Vec<_>>();
        for writer in writers {
            writer.join().expect("writer thread");
        }

        let contents = fs::read_to_string(&path).expect("read final state");
        let (loaded, migrated) = normalize_manager_state_json(&contents).expect("valid final json");
        assert!(!migrated);
        assert!(loaded.mcp_config.port >= 9000 && loaded.mcp_config.port < 9800);
        let entries = fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(entries, 1);
    }

    #[test]
    fn load_manager_state_rejects_invalid_or_future_schema_without_rewriting() {
        let dir = TempTestDir::new("schema-version");
        for (label, schema_version) in [
            ("future", "3"),
            ("zero", "0"),
            ("string", "\"2\""),
            ("negative", "-1"),
            ("fractional", "2.5"),
        ] {
            let path = dir.path().join(format!("{label}.json"));
            let contents = format!(
                "{{\"schemaVersion\":{schema_version},\"deviceEndpoints\":[],\"deviceRoleAssignments\":[],\"adapterMappings\":[],\"adapterProfiles\":[]}}"
            );
            fs::write(&path, &contents).unwrap();

            let error = load_manager_state_from_path(&path).expect_err("must reject schema");
            assert!(
                error.contains("schemaVersion"),
                "unexpected error for {label}: {error}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), contents);
            assert!(!fs::read_dir(dir.path()).unwrap().any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".corrupt-")));
        }
    }

    #[test]
    fn load_manager_state_backs_up_corrupt_json_and_reports_path() {
        let dir = TempTestDir::new("corrupt-backup");
        let path = dir.path().join(SETTINGS_FILE_NAME);
        let corrupt = "{ this is not valid json";
        fs::write(&path, corrupt).unwrap();

        let error = load_manager_state_from_path(&path).expect_err("corrupt state must fail");
        assert!(error.contains(&path.display().to_string()), "{error}");
        let backups = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|entry| {
                let name = entry.file_name().unwrap().to_string_lossy();
                name.contains(".corrupt-") && name.ends_with(".bak")
            })
            .collect::<Vec<_>>();
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read_to_string(&backups[0]).unwrap(), corrupt);
        assert!(!path.exists());
    }

    #[test]
    fn load_manager_state_migrates_explicit_schema_v1_to_v2() {
        let dir = TempTestDir::new("v1-migration");
        let path = dir.path().join(SETTINGS_FILE_NAME);
        fs::write(
            &path,
            r#"{"schemaVersion":1,"deviceEndpoints":[],"deviceRoleAssignments":[],"roleMappings":[]}"#,
        )
        .unwrap();

        let loaded = load_manager_state_from_path(&path).expect("v1 migration");
        assert_eq!(loaded.schema_version, STATE_SCHEMA_VERSION);
        let rewritten = fs::read_to_string(&path).unwrap();
        let (normalized, migrated) = normalize_manager_state_json(&rewritten).unwrap();
        assert!(!migrated);
        assert_eq!(normalized.schema_version, STATE_SCHEMA_VERSION);
    }

    #[test]
    fn should_accept_control_event_seq_handles_order_duplicates_and_wraparound() {
        let mut last_seq = None;
        assert!(should_accept_control_event_seq(&mut last_seq, 5));
        assert_eq!(last_seq, Some(5));
        assert!(!should_accept_control_event_seq(&mut last_seq, 5));
        assert!(should_accept_control_event_seq(&mut last_seq, 6));
        assert!(!should_accept_control_event_seq(&mut last_seq, 4));
        assert_eq!(last_seq, Some(6));

        let mut wrapped = Some(u16::MAX);
        assert!(should_accept_control_event_seq(&mut wrapped, 0));
        assert_eq!(wrapped, Some(0));
        assert!(should_accept_control_event_seq(&mut wrapped, 1));
        assert!(!should_accept_control_event_seq(&mut wrapped, u16::MAX));

        let mut boundary = Some(0);
        assert!(!should_accept_control_event_seq(&mut boundary, 0x8000));
        assert!(should_accept_control_event_seq(&mut boundary, 0x7FFF));
    }

    #[test]
    fn reconnect_and_duplicate_hello_control_event_seq_reset_rules() {
        let mut known = HashMap::from([(
            2,
            KnownRuntimeDevice {
                device_id: "device-a".to_string(),
                control_count: 20,
                gateway_id: None,
                gateway_display_name: None,
                is_root: true,
                last_control_seq: Some(42),
            },
        )]);
        let mut allocator = RuntimeAddressAllocator::from_known_devices(&known);
        let device = runtime_device("device-a", DeviceKind::UpperPanelDdi);

        reconcile_known_runtime_device(&mut known, &mut allocator, 2, &device, None, true);
        assert_eq!(known[&2].last_control_seq, Some(42));

        let mut new_device = runtime_device("device-a", DeviceKind::UpperPanelDdi);
        new_device.assigned_address = Some(3);
        reconcile_known_runtime_device(&mut known, &mut allocator, 3, &new_device, None, true);
        assert_eq!(known[&3].last_control_seq, None);
        assert!(!known.contains_key(&2));
    }

    #[test]
    fn decode_device_hello_rejects_unsupported_hcp_versions() {
        let hello = hcp::DeviceHello {
            device_id: 1,
            device_kind: DeviceKind::UpperPanelDdi,
            protocol_version: hcp::APP_PROTOCOL_VERSION,
            firmware_version: hcp::Version {
                major: 0,
                minor: 1,
                patch: 0,
            },
            capabilities: hcp::Capabilities {
                displays: 0,
                controls: 1,
                features: 0,
            },
        };
        let encoded = encode_set_packet(&AppPacketKind::DeviceHello(hello.clone()))
            .expect("encode DeviceHello");
        assert!(decode_device_hello(encoded.as_slice(), Some(2), 2)
            .expect("current version")
            .is_some());

        let mut v1_envelope = encoded.clone();
        v1_envelope[0] = 1;
        let error = decode_device_hello(v1_envelope.as_slice(), Some(2), 2)
            .expect_err("v1 envelope must be rejected");
        assert!(
            error.contains("Unsupported HCP protocol version 1")
                && error.contains(&format!("HCP v{}", hcp::APP_PROTOCOL_VERSION)),
            "{error}"
        );

        let mut v1_payload = encoded;
        v1_payload[12] = 1;
        let error = decode_device_hello(v1_payload.as_slice(), Some(2), 2)
            .expect_err("v1 DeviceHello must be rejected");
        assert!(
            error.contains("Unsupported HCP protocol version 1"),
            "{error}"
        );

        assert_eq!(
            decode_device_hello(&[hcp::APP_PROTOCOL_VERSION, 0xFF], Some(2), 2),
            Ok(None)
        );
    }

    #[test]
    fn record_imcp_frame_marks_hcp_v1_packets_as_decode_errors() {
        let state = RuntimeState::new();
        let hello = AppPacketKind::DeviceHello(hcp::DeviceHello {
            device_id: 1,
            device_kind: DeviceKind::UpperPanelDdi,
            protocol_version: hcp::APP_PROTOCOL_VERSION,
            firmware_version: hcp::Version {
                major: 0,
                minor: 1,
                patch: 0,
            },
            capabilities: hcp::Capabilities {
                displays: 0,
                controls: 1,
                features: 0,
            },
        });
        let mut v1_envelope = encode_set_packet(&hello).expect("encode").to_vec();
        v1_envelope[0] = 1;
        let payload = heapless::Vec::from_slice(&v1_envelope).unwrap();
        let frame = Frame::new(Address::Unicast(2), 1, FramePayload::Set(payload));
        state.record_imcp_frame("endpoint-a", "rx", &frame);

        let mut v1_payload = encode_set_packet(&hello).expect("encode").to_vec();
        v1_payload[12] = 1;
        let payload = heapless::Vec::from_slice(&v1_payload).unwrap();
        let frame = Frame::new(Address::Unicast(2), 1, FramePayload::Set(payload));
        state.record_imcp_frame("endpoint-a", "rx", &frame);

        let entries = state.imcp_frame_trace.lock().unwrap();
        assert_eq!(entries.len(), 2);
        for entry in entries.iter() {
            assert!(entry.hcp.is_none());
            assert!(
                entry
                    .decode_error
                    .as_deref()
                    .is_some_and(|error| error.contains("UnsupportedVersion(1)")),
                "{:?}",
                entry.decode_error
            );
        }
    }

    #[test]
    fn lock_or_recover_recovers_from_poisoned_mutex() {
        let mutex = Arc::new(Mutex::new(7_u8));
        let poisoned = mutex.clone();
        let _ = thread::spawn(move || {
            let _guard = poisoned.lock().expect("lock before panic");
            panic!("poison the mutex");
        })
        .join();
        assert!(mutex.is_poisoned());
        assert_eq!(*lock_or_recover(&mutex), 7);
    }

    #[test]
    fn tcp_command_connection_sets_timeouts_and_reports_failures() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("listener");
        let address = listener.local_addr().expect("local addr");
        let stream = connect_command_tcp(&address.to_string()).expect("connect");
        assert_eq!(
            stream.write_timeout().expect("write timeout"),
            Some(COMMAND_TRANSPORT_TIMEOUT)
        );
        assert_eq!(
            stream.read_timeout().expect("read timeout"),
            Some(COMMAND_TRANSPORT_TIMEOUT)
        );
        drop(stream);
        drop(listener);

        let config = DcsBiosConnectionConfig {
            command_host: Ipv4Addr::LOCALHOST.to_string(),
            command_port: address.port(),
            command_transport: CommandTransport::Tcp,
            ..DcsBiosConnectionConfig::default()
        };
        let error =
            send_command_to_dcsbios(&config, "TEST 1\n").expect_err("closed port must fail");
        assert!(error.contains("TCP connect"), "{error}");
    }

    #[test]
    fn mark_endpoint_devices_reconnecting_updates_only_matching_endpoint_devices() {
        let endpoint = test_serial_endpoint();
        let mut matching = unavailable_device_summary(&endpoint, "error".to_string());
        matching.state = "connected".to_string();
        let mut other_address = matching.clone();
        other_address.id = "other-address".to_string();
        other_address.endpoint_address = "COM9".to_string();
        let mut other_endpoint = matching.clone();
        other_endpoint.id = "other-endpoint".to_string();
        other_endpoint.endpoint_id = "serial-other".to_string();
        let mut devices = vec![matching, other_address, other_endpoint];

        assert!(mark_endpoint_devices_reconnecting(&mut devices, &endpoint));
        assert_eq!(devices[0].state, "reconnecting");
        assert_eq!(devices[1].state, "connected");
        assert_eq!(devices[2].state, "connected");
        assert!(!mark_endpoint_devices_reconnecting(&mut devices, &endpoint));
    }

    #[test]
    fn old_manager_state_defaults_to_disabled_mcp() {
        let mut value = serde_json::to_value(PersistedManagerState::default()).unwrap();
        value.as_object_mut().unwrap().remove("mcpConfig");
        let (loaded, migrated) = normalize_manager_state_json(&value.to_string()).unwrap();
        assert!(!migrated);
        assert_eq!(loaded.mcp_config, McpConfig::default());
    }

    #[test]
    fn shared_persisted_state_round_trips_current_settings() {
        let state = RuntimeState::new();
        *state.mcp_config.lock().unwrap() = McpConfig {
            enabled: true,
            port: 9876,
        };
        *state.device_endpoints.lock().unwrap() = vec![DeviceEndpointConfig {
            id: "test-endpoint".to_string(),
            address: "loopback-test".to_string(),
            ..DeviceEndpointConfig::default()
        }];
        let expected = state.persisted_state();
        let json = serde_json::to_string(&expected).unwrap();
        let (loaded, migrated) = normalize_manager_state_json(&json).unwrap();
        assert!(!migrated);
        assert_eq!(loaded, expected);
    }

    #[test]
    fn normalize_uses_raw_command_when_present() {
        let payload = normalize_command_request(DcsBiosCommandRequest {
            raw_command: Some("GEAR_TOGGLE TOGGLE".to_string()),
            control_id: Some("IGNORED".to_string()),
            argument: Some("1".to_string()),
        })
        .expect("payload");

        assert_eq!(payload, "GEAR_TOGGLE TOGGLE\n");
    }

    #[test]
    fn normalize_rejects_missing_arguments() {
        let error = normalize_command_request(DcsBiosCommandRequest {
            raw_command: None,
            control_id: Some("MASTER_ARM".to_string()),
            argument: None,
        })
        .expect_err("must fail");

        assert!(error.contains("Provide either rawCommand"));
    }

    #[test]
    fn normalize_accepts_trailing_newlines_and_rejects_multiline_raw_commands() {
        for raw in [
            "GEAR_TOGGLE TOGGLE\n",
            "GEAR_TOGGLE TOGGLE\r\n",
            "GEAR_TOGGLE TOGGLE\n\n",
        ] {
            assert_eq!(
                normalize_command_request(DcsBiosCommandRequest {
                    raw_command: Some(raw.to_string()),
                    control_id: None,
                    argument: None,
                })
                .expect("trailing newlines are allowed"),
                "GEAR_TOGGLE TOGGLE\n"
            );
        }

        for raw in [
            "GEAR_TOGGLE TOGGLE\nGEAR_TOGGLE TOGGLE",
            "MASTER_ARM_SW 1\rMASTER_ARM_SW 0",
            "MASTER_ARM_SW 1\u{0000}",
            "MASTER_ARM_SW\t1",
        ] {
            let error = normalize_command_request(DcsBiosCommandRequest {
                raw_command: Some(raw.to_string()),
                control_id: None,
                argument: None,
            })
            .expect_err("multiline or control characters must be rejected");
            assert!(error.contains("single line"), "{raw:?}: {error}");
        }
    }

    #[test]
    fn validate_learn_request_checks_role_control_and_event_kind() {
        let mut request = LearnRequest {
            role_id: "left-ddi".to_string(),
            logical_control_id: "button-0".to_string(),
            target_device_id: None,
            expected_event_kind: Some(EventKind::ButtonPushed),
            mode: LearnMode::Append,
            timeout_ms: None,
        };
        assert!(validate_learn_request(&request).is_ok());

        request.role_id = "unknown-role".to_string();
        assert!(validate_learn_request(&request)
            .expect_err("unknown role")
            .contains("Unknown Role"));

        request.role_id = "left-ddi".to_string();
        request.logical_control_id = "button-99".to_string();
        assert!(validate_learn_request(&request)
            .expect_err("unknown control")
            .contains("Unknown logical control"));

        request.logical_control_id = "button-0".to_string();
        request.expected_event_kind = Some(EventKind::EncoderDelta);
        assert!(validate_learn_request(&request)
            .expect_err("unsupported event kind")
            .contains("is not supported"));
    }

    #[test]
    fn diagnostics_reflect_listening_state() {
        let config = DcsBiosConnectionConfig::default();
        let status = DcsBiosStatus {
            connection_state: "listening".to_string(),
            last_seen_at: None,
            last_packet_at: None,
            packets_per_second: 0,
            total_packets: 0,
            aircraft_name: None,
            error: None,
            diagnostics: Vec::new(),
        };

        let diagnostics = build_diagnostics(&config, &status);
        assert!(diagnostics[0].contains("Listening on UDP 0.0.0.0:5010"));
        assert!(diagnostics[0].contains("multicast group 239.255.50.10 joined"));

        let unicast_config = DcsBiosConnectionConfig {
            export_host: "127.0.0.1".to_string(),
            export_port: 5011,
            ..DcsBiosConnectionConfig::default()
        };
        let unicast_diagnostics = build_diagnostics(&unicast_config, &status);
        assert!(unicast_diagnostics[0].contains("UDP 0.0.0.0:5011 (unicast listener)"));
        assert!(unicast_diagnostics[0].contains("exportHost 127.0.0.1"));
    }

    #[test]
    fn validate_dcsbios_config_rejects_invalid_hosts_and_ports() {
        let valid = DcsBiosConnectionConfig::default();
        assert!(validate_dcsbios_config(&valid).is_ok());
        assert!(validate_dcsbios_config(&DcsBiosConnectionConfig {
            command_host: "localhost".to_string(),
            ..valid.clone()
        })
        .is_ok());

        for (label, config) in [
            (
                "empty export host",
                DcsBiosConnectionConfig {
                    export_host: String::new(),
                    ..valid.clone()
                },
            ),
            (
                "empty command host",
                DcsBiosConnectionConfig {
                    command_host: "  ".to_string(),
                    ..valid.clone()
                },
            ),
            (
                "export host with whitespace",
                DcsBiosConnectionConfig {
                    export_host: "239.255.50.10 ".to_string(),
                    ..valid.clone()
                },
            ),
            (
                "command host with control character",
                DcsBiosConnectionConfig {
                    command_host: "127.0.0.1\n".to_string(),
                    ..valid.clone()
                },
            ),
            (
                "export host with port",
                DcsBiosConnectionConfig {
                    export_host: "239.255.50.10:5010".to_string(),
                    ..valid.clone()
                },
            ),
            (
                "command host with port",
                DcsBiosConnectionConfig {
                    command_host: "127.0.0.1:7778".to_string(),
                    ..valid.clone()
                },
            ),
            (
                "invalid host syntax",
                DcsBiosConnectionConfig {
                    command_host: "bad/host".to_string(),
                    ..valid.clone()
                },
            ),
            (
                "zero export port",
                DcsBiosConnectionConfig {
                    export_port: 0,
                    ..valid.clone()
                },
            ),
            (
                "zero command port",
                DcsBiosConnectionConfig {
                    command_port: 0,
                    ..valid
                },
            ),
        ] {
            assert!(
                validate_dcsbios_config(&config).is_err(),
                "{label} must be rejected"
            );
        }
    }

    #[test]
    fn export_listener_rebinds_only_for_active_export_endpoint_changes() {
        let previous = DcsBiosConnectionConfig::default();
        let command_changed = DcsBiosConnectionConfig {
            command_host: "192.168.1.20".to_string(),
            command_port: 7779,
            command_transport: CommandTransport::Tcp,
            ..previous.clone()
        };
        let export_host_changed = DcsBiosConnectionConfig {
            export_host: "127.0.0.1".to_string(),
            ..previous.clone()
        };
        let export_port_changed = DcsBiosConnectionConfig {
            export_port: 5011,
            ..previous.clone()
        };

        assert!(!export_listener_needs_rebind(
            true,
            &previous,
            &command_changed
        ));
        assert!(export_listener_needs_rebind(
            true,
            &previous,
            &export_host_changed
        ));
        assert!(export_listener_needs_rebind(
            true,
            &previous,
            &export_port_changed
        ));
        assert!(!export_listener_needs_rebind(
            false,
            &previous,
            &export_port_changed
        ));
    }

    #[test]
    fn sanitize_endpoints_applies_default_baud_rate_and_trims_fields() {
        let endpoints = sanitize_device_endpoints(vec![DeviceEndpointConfig {
            id: " serial-1 ".to_string(),
            name: " Serial ".to_string(),
            transport: DeviceEndpointTransport::Serial,
            address: " COM3 ".to_string(),
            enabled: true,
            baud_rate: 0,
            role_hint: EndpointRoleHint::Auto,
        }]);

        assert_eq!(endpoints[0].baud_rate, DEFAULT_DEVICE_ENDPOINT_BAUD_RATE);
        assert_eq!(endpoints[0].id, "serial-1");
        assert_eq!(endpoints[0].name, "Serial");
        assert_eq!(endpoints[0].address, "COM3");
    }

    #[test]
    fn listener_seeds_known_devices_from_discovery_results() {
        let endpoint = DeviceEndpointConfig {
            id: "serial-ddi".to_string(),
            name: "DDI".to_string(),
            transport: DeviceEndpointTransport::Serial,
            address: "COM6".to_string(),
            enabled: true,
            baud_rate: DEFAULT_DEVICE_ENDPOINT_BAUD_RATE,
            role_hint: EndpointRoleHint::DirectDevice,
        };
        let devices = vec![ManagedDeviceSummary {
            id: "direct:serial-ddi:0123456789ABCDEF".to_string(),
            connection_kind: "direct".to_string(),
            gateway_id: None,
            gateway_display_name: None,
            endpoint_id: "serial-ddi".to_string(),
            endpoint_name: "DDI".to_string(),
            endpoint_transport: "serial".to_string(),
            endpoint_address: "COM6".to_string(),
            display_name: "Upper Panel DDI".to_string(),
            firmware_version: Some("0.1.0".to_string()),
            state: "available".to_string(),
            protocol: "imcp+hcp".to_string(),
            assigned_address: Some(2),
            device_kind: Some("Upper Panel DDI".to_string()),
            device_kind_id: Some("upper-panel-ddi".to_string()),
            protocol_version: Some(hcp::APP_PROTOCOL_VERSION),
            device_id: Some("0123456789ABCDEF".to_string()),
            displays: Some(0),
            controls: Some(40),
            features: Some("control-events".to_string()),
        }];

        let known = known_runtime_devices_for_endpoint(&devices, &endpoint);

        assert_eq!(known.len(), 1);
        assert_eq!(known[&2].device_id, "0123456789ABCDEF");
        assert_eq!(known[&2].control_count, 40);
        assert_eq!(known[&2].gateway_id, None);
        assert_eq!(known[&2].gateway_display_name, None);

        let mut child = devices[0].clone();
        child.id = "hub-child:hub:serial-ddi:hub-1:0123456789ABCDEF".to_string();
        child.connection_kind = "hub-child".to_string();
        child.gateway_id = Some("hub:serial-ddi:hub-1".to_string());
        child.gateway_display_name = Some("IMCP Hub".to_string());
        child.assigned_address = Some(4);
        let known_child = known_runtime_devices_for_endpoint(&[child], &endpoint);

        assert_eq!(
            known_gateway_for_device(&known_child, "0123456789ABCDEF"),
            Some(("hub:serial-ddi:hub-1".to_string(), "IMCP Hub".to_string()))
        );
    }

    #[test]
    fn direct_hello_clears_previous_hub_topology() {
        let gateway = (
            "hub:serial-hub:0000000000000001".to_string(),
            "IMCP Hub".to_string(),
        );
        let mut known_devices = HashMap::from([(
            0x04,
            KnownRuntimeDevice {
                device_id: "0000000000001234".to_string(),
                control_count: 20,
                gateway_id: Some(gateway.0.clone()),
                gateway_display_name: Some(gateway.1.clone()),
                is_root: false,
                last_control_seq: None,
            },
        )]);
        let mut allocator = RuntimeAddressAllocator::from_known_devices(&known_devices);
        let probed = test_probed_child("0000000000001234", 0x04);

        assert_eq!(
            known_gateway_for_device(&known_devices, &probed.device_id),
            Some(gateway)
        );
        reconcile_known_runtime_device(
            &mut known_devices,
            &mut allocator,
            0x04,
            &probed,
            None,
            true,
        );
        assert_eq!(
            known_gateway_for_device(&known_devices, &probed.device_id),
            None
        );
    }

    #[test]
    fn runtime_address_allocator_reuses_pending_join_address() {
        let known_devices = HashMap::from([
            (
                IMCP_FIRST_DEVICE_ADDRESS,
                KnownRuntimeDevice {
                    device_id: "device-a".to_string(),
                    control_count: 20,
                    gateway_id: None,
                    gateway_display_name: None,
                    is_root: true,
                    last_control_seq: None,
                },
            ),
            (
                IMCP_FIRST_DEVICE_ADDRESS + 2,
                KnownRuntimeDevice {
                    device_id: "device-b".to_string(),
                    control_count: 10,
                    gateway_id: None,
                    gateway_display_name: None,
                    is_root: false,
                    last_control_seq: None,
                },
            ),
        ]);
        let mut allocator = RuntimeAddressAllocator::from_known_devices(&known_devices);

        assert_eq!(allocator.allocate_for_join(0xCAFE_BABE), Ok(3));
        assert_eq!(allocator.allocate_for_join(0xCAFE_BABE), Ok(3));
        assert_eq!(allocator.allocate_for_join(0x1234_ABCD), Ok(5));
    }

    #[test]
    fn reconcile_runtime_device_replaces_stale_addresses_and_releases_them() {
        let mut known_devices = HashMap::from([
            (
                2,
                KnownRuntimeDevice {
                    device_id: "device-a".to_string(),
                    control_count: 20,
                    gateway_id: None,
                    gateway_display_name: None,
                    is_root: true,
                    last_control_seq: None,
                },
            ),
            (
                4,
                KnownRuntimeDevice {
                    device_id: "device-b".to_string(),
                    control_count: 10,
                    gateway_id: None,
                    gateway_display_name: None,
                    is_root: false,
                    last_control_seq: None,
                },
            ),
            (
                6,
                KnownRuntimeDevice {
                    device_id: "device-a".to_string(),
                    control_count: 20,
                    gateway_id: None,
                    gateway_display_name: None,
                    is_root: true,
                    last_control_seq: None,
                },
            ),
        ]);
        let mut allocator = RuntimeAddressAllocator::from_known_devices(&known_devices);
        let probed = ProbedImcpDevice {
            display_name: "Upper Panel DDI".to_string(),
            firmware_version: "0.1.0".to_string(),
            assigned_address: Some(3),
            device_kind: DeviceKind::UpperPanelDdi,
            protocol_version: hcp::APP_PROTOCOL_VERSION,
            device_id: "device-a".to_string(),
            displays: 0,
            controls: 40,
            features: "control-events".to_string(),
        };

        assert_eq!(allocator.allocate_for_join(0xCAFE_BABE), Ok(3));
        reconcile_known_runtime_device(&mut known_devices, &mut allocator, 3, &probed, None, true);

        assert_eq!(known_devices.len(), 2);
        assert!(!known_devices.contains_key(&2));
        assert!(!known_devices.contains_key(&6));
        assert_eq!(known_devices[&3].device_id, "device-a");
        assert_eq!(known_devices[&4].device_id, "device-b");
        assert!(allocator.join_addresses.is_empty());
        assert_eq!(allocator.allocate_for_join(0x1234), Ok(2));
    }

    #[test]
    fn repeated_runtime_reconnects_do_not_accumulate_addresses() {
        let mut known_devices = HashMap::from([(
            2,
            KnownRuntimeDevice {
                device_id: "device-a".to_string(),
                control_count: 20,
                gateway_id: None,
                gateway_display_name: None,
                is_root: true,
                last_control_seq: None,
            },
        )]);
        let mut allocator = RuntimeAddressAllocator::from_known_devices(&known_devices);

        for join_id in 0..16 {
            let source_address = allocator
                .allocate_for_join(join_id)
                .expect("a free address should be available");
            let probed = ProbedImcpDevice {
                display_name: "Upper Panel DDI".to_string(),
                firmware_version: "0.1.0".to_string(),
                assigned_address: Some(source_address),
                device_kind: DeviceKind::UpperPanelDdi,
                protocol_version: hcp::APP_PROTOCOL_VERSION,
                device_id: "device-a".to_string(),
                displays: 0,
                controls: 20,
                features: "control-events".to_string(),
            };

            reconcile_known_runtime_device(
                &mut known_devices,
                &mut allocator,
                source_address,
                &probed,
                None,
                true,
            );

            assert_eq!(known_devices.len(), 1);
            assert_eq!(known_devices[&source_address].device_id, "device-a");
            assert_eq!(
                allocator.used_addresses,
                known_devices.keys().copied().collect()
            );
            assert!(allocator.join_addresses.is_empty());
        }
    }

    #[test]
    fn runtime_address_allocator_rejects_reserved_addresses_when_exhausted() {
        let known_devices: HashMap<u8, KnownRuntimeDevice> = (IMCP_FIRST_DEVICE_ADDRESS
            ..=IMCP_LAST_DEVICE_ADDRESS)
            .map(|address| {
                (
                    address,
                    KnownRuntimeDevice {
                        device_id: format!("device-{address}"),
                        control_count: 1,
                        gateway_id: None,
                        gateway_display_name: None,
                        is_root: false,
                        last_control_seq: None,
                    },
                )
            })
            .collect();
        let mut allocator = RuntimeAddressAllocator::from_known_devices(&known_devices);

        assert_eq!(
            allocator.allocate_for_join(1),
            Err("IMCP device address pool exhausted.".to_string())
        );
        assert!(allocator.join_addresses.is_empty());
    }

    #[test]
    fn device_hello_request_is_broadcast() {
        let frame = device_hello_request_frame().expect("request frame");

        assert_eq!(frame.to_address(), Address::Broadcast);
        assert_eq!(frame.from_address(), IMCP_MASTER_ADDRESS);
        let FramePayload::Set(payload) = frame.payload() else {
            panic!("request must use IMCP Set");
        };
        assert!(matches!(
            decode_set_packet(payload),
            Ok(AppPacketKind::ControlEvent(ControlEvent {
                control_id: CONTROL_ID_REQUEST_DEVICE_HELLO,
                event: ControlValue::RequestDeviceHello,
                ..
            }))
        ));
    }

    #[test]
    fn device_hello_retry_is_limited_and_waits_between_attempts() {
        let started_at = Instant::now();
        let mut retry = DeviceHelloRetryState::new(started_at);

        assert!(retry.should_send(started_at));
        retry.record_sent(started_at);
        assert!(!retry.should_send(started_at + Duration::from_millis(99)));
        assert!(retry.should_send(started_at + IMCP_DEVICE_HELLO_RETRY_INTERVAL));

        retry.record_sent(started_at + IMCP_DEVICE_HELLO_RETRY_INTERVAL);
        retry.record_sent(started_at + Duration::from_millis(200));
        retry.record_sent(started_at + Duration::from_millis(300));

        assert!(!retry.should_send(started_at + Duration::from_millis(400)));
        assert_eq!(retry.attempts_sent, IMCP_DEVICE_HELLO_MAX_ATTEMPTS);
    }

    fn runtime_device(id: &str, kind: DeviceKind) -> ProbedImcpDevice {
        ProbedImcpDevice {
            display_name: format_device_kind(kind).to_string(),
            firmware_version: "0.1.0".to_string(),
            assigned_address: Some(2),
            device_kind: kind,
            protocol_version: hcp::APP_PROTOCOL_VERSION,
            device_id: id.to_string(),
            displays: 0,
            controls: 40,
            features: String::new(),
        }
    }

    #[test]
    fn root_device_hello_stops_retry_after_success() {
        let started_at = Instant::now();
        let mut retry = DeviceHelloRetryState::new(started_at);
        let mut known = HashMap::new();
        let mut allocator = RuntimeAddressAllocator::from_known_devices(&known);
        let root = runtime_device("ROOT", DeviceKind::UpperPanelDdi);

        retry.record_sent(started_at);
        assert!(retry.should_send(started_at + IMCP_DEVICE_HELLO_RETRY_INTERVAL));
        let observed = observe_runtime_device_hello(&known, &mut retry, 2, &root, false);
        assert!(observed.is_root);
        assert!(!observed.is_duplicate);
        reconcile_known_runtime_device(
            &mut known,
            &mut allocator,
            2,
            &root,
            None,
            observed.is_root,
        );
        assert!(!retry.should_send(started_at + Duration::from_secs(1)));
        assert_eq!(retry.attempts_sent, 1);

        let duplicate = observe_runtime_device_hello(&known, &mut retry, 2, &root, false);
        assert!(duplicate.is_duplicate);
        assert_eq!(known.len(), 1);
        assert!(!retry.should_send(started_at + Duration::from_secs(1)));

        let moved = observe_runtime_device_hello(&known, &mut retry, 5, &root, false);
        assert!(moved.is_root);
        assert!(!moved.is_duplicate);
        reconcile_known_runtime_device(&mut known, &mut allocator, 5, &root, None, moved.is_root);
        assert!(!known.contains_key(&2));
        assert_eq!(known[&5].device_id, "ROOT");
    }

    #[test]
    fn hub_child_hello_does_not_stop_root_or_other_child_discovery() {
        let started_at = Instant::now();
        let mut root_retry = DeviceHelloRetryState::new(started_at);
        root_retry.record_sent(started_at);
        let mut child_retry = DeviceHelloRetryState::new(started_at);
        child_retry.record_sent(started_at);
        let mut known = HashMap::from([(
            2,
            KnownRuntimeDevice {
                device_id: "HUB".to_string(),
                control_count: 0,
                gateway_id: None,
                gateway_display_name: None,
                is_root: true,
                last_control_seq: None,
            },
        )]);
        let mut allocator = RuntimeAddressAllocator::from_known_devices(&known);
        let gateway = ("hub:serial-hub:HUB".to_string(), "IMCP Hub".to_string());
        let child_a = runtime_device("CHILD_A", DeviceKind::ButtonPanel);
        let child_b = runtime_device("CHILD_B", DeviceKind::ButtonPanel);

        let first = observe_runtime_device_hello(&known, &mut root_retry, 3, &child_a, true);
        assert!(!first.is_root);
        reconcile_known_runtime_device(
            &mut known,
            &mut allocator,
            3,
            &child_a,
            Some(&gateway),
            first.is_root,
        );
        assert!(root_retry.should_send(started_at + IMCP_DEVICE_HELLO_RETRY_INTERVAL));
        // A hub request may discover several children. One reply cannot finish that search.
        assert!(child_retry.should_send(started_at + IMCP_DEVICE_HELLO_RETRY_INTERVAL));

        let duplicate = observe_runtime_device_hello(&known, &mut root_retry, 3, &child_a, true);
        assert!(duplicate.is_duplicate);
        let second = observe_runtime_device_hello(&known, &mut root_retry, 4, &child_b, true);
        assert!(!second.is_duplicate);
        reconcile_known_runtime_device(
            &mut known,
            &mut allocator,
            4,
            &child_b,
            Some(&gateway),
            second.is_root,
        );
        assert_eq!(known.len(), 3);

        let hub = runtime_device("HUB", DeviceKind::ImcpHub);
        let root = observe_runtime_device_hello(&known, &mut root_retry, 2, &hub, false);
        assert!(root.is_root);
        assert!(root.is_duplicate);
        assert!(!root_retry.should_send(started_at + Duration::from_secs(1)));

        // A newly opened listener session can search the same hub again.
        let fresh_child_retry = DeviceHelloRetryState::new(started_at + Duration::from_secs(2));
        assert!(fresh_child_retry.should_send(started_at + Duration::from_secs(2)));
    }

    #[cfg(unix)]
    #[test]
    fn pty_probe_retries_device_hello_after_first_request_is_ignored() {
        let (mut master, slave) = serialport::TTYPort::pair().expect("PTY pair");
        let path = serialport::SerialPort::name(&slave).expect("PTY slave path");
        serialport::SerialPort::set_timeout(&mut master, Duration::from_millis(100))
            .expect("master timeout");
        drop(slave);

        let endpoint = DeviceEndpointConfig {
            id: "pty-ddi".to_string(),
            name: "PTY DDI".to_string(),
            transport: DeviceEndpointTransport::Serial,
            address: path,
            enabled: true,
            baud_rate: DEFAULT_DEVICE_ENDPOINT_BAUD_RATE,
            role_hint: EndpointRoleHint::DirectDevice,
        };
        let port = open_serial_endpoint(&endpoint).expect("open PTY endpoint");
        let probe_thread =
            thread::spawn(move || probe_endpoint_root_device_on_port(port, &endpoint));

        let mut serial_buffer = [0u8; IMCP_SERIAL_READ_BUFFER_SIZE];
        let mut rx_buffer = [0u8; IMCP_PARSER_RX_BUFFER_SIZE];
        let mut frame_buffer = [0u8; IMCP_PARSER_FRAME_BUFFER_SIZE];
        let mut parser = FrameParser::new(&mut rx_buffer, &mut frame_buffer);
        let mut requests_seen = 0;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut hello_sent = false;

        while Instant::now() < deadline {
            let bytes_read = match master.read(&mut serial_buffer) {
                Ok(bytes_read) if bytes_read > 0 => bytes_read,
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => continue,
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => continue,
                Err(error) => panic!("failed to read PTY master: {error}"),
            };
            parser
                .write_data(&serial_buffer[..bytes_read])
                .expect("manager request should be parseable");

            while let Some(frame) = parser.next_frame() {
                let frame = frame.expect("manager request should decode");
                let is_request = matches!(
                    frame.payload(),
                    FramePayload::Set(payload)
                        if matches!(
                            decode_set_packet(payload.as_slice()),
                            Ok(AppPacketKind::ControlEvent(ControlEvent {
                                control_id: CONTROL_ID_REQUEST_DEVICE_HELLO,
                                event: ControlValue::RequestDeviceHello,
                                ..
                            }))
                        )
                );
                if !is_request {
                    continue;
                }

                requests_seen += 1;
                if requests_seen != 2 {
                    continue;
                }

                let hello = encode_set_packet(&AppPacketKind::DeviceHello(hcp::DeviceHello {
                    device_id: 0x0059,
                    device_kind: DeviceKind::UpperPanelDdi,
                    protocol_version: hcp::APP_PROTOCOL_VERSION,
                    firmware_version: hcp::Version {
                        major: 0,
                        minor: 1,
                        patch: 0,
                    },
                    capabilities: hcp::Capabilities {
                        displays: 0,
                        controls: 40,
                        features: 0,
                    },
                }))
                .expect("DeviceHello should encode");
                let hello_frame = new_frame(
                    Address::Unicast(IMCP_MASTER_ADDRESS),
                    0x02,
                    FramePayload::Set(hello),
                );
                let mut encoded = [0u8; MAX_ENCODED_FRAME_SIZE];
                let encoded_len = hello_frame.encode(&mut encoded).expect("DeviceHello frame");
                master
                    .write_all(&encoded[..encoded_len])
                    .expect("DeviceHello should cross PTY");
                hello_sent = true;
                break;
            }
            if hello_sent {
                break;
            }
        }

        if hello_sent {
            let _ = master.read(&mut serial_buffer);
        }
        let probe = probe_thread
            .join()
            .expect("probe thread")
            .expect("second request should succeed");
        assert!(hello_sent, "manager should send a second request");
        assert_eq!(probe.root.device_id, "0000000000000059");
        assert_eq!(requests_seen, 2);
    }

    fn test_serial_endpoint() -> DeviceEndpointConfig {
        DeviceEndpointConfig {
            id: "serial-hub".to_string(),
            name: "Upper Hub".to_string(),
            transport: DeviceEndpointTransport::Serial,
            address: "COM4".to_string(),
            enabled: true,
            baud_rate: DEFAULT_DEVICE_ENDPOINT_BAUD_RATE,
            role_hint: EndpointRoleHint::Auto,
        }
    }

    #[test]
    fn serial_port_scan_returns_only_unconfigured_responding_ports() {
        let ports = ["COM4", "COM1", "COM3", "COM2"]
            .into_iter()
            .map(|port_name| serialport::SerialPortInfo {
                port_name: port_name.to_string(),
                port_type: serialport::SerialPortType::Unknown,
            })
            .collect();
        let configured = HashSet::from(["COM4".to_string()]);
        let mut probed = Vec::new();

        let candidates = scan_serial_port_candidates(ports, &configured, |port_name| {
            probed.push(port_name.to_string());
            match port_name {
                "COM1" => Ok(ProbedImcpDevice {
                    display_name: "Upper Panel DDI".to_string(),
                    firmware_version: "1.2.3".to_string(),
                    assigned_address: Some(2),
                    device_kind: DeviceKind::UpperPanelDdi,
                    protocol_version: hcp::APP_PROTOCOL_VERSION,
                    device_id: "1234".to_string(),
                    displays: 1,
                    controls: 40,
                    features: String::new(),
                }),
                "COM2" => Err("No IMCP/HCP response".to_string()),
                "COM3" => Err("Port is already in use".to_string()),
                _ => panic!("configured port must not be probed"),
            }
        });

        assert_eq!(probed, ["COM1", "COM2", "COM3"]);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].port_name, "COM1");
        assert_eq!(candidates[0].device_name, "Upper Panel DDI");
        assert_eq!(candidates[0].device_kind, "Upper Panel DDI");
        assert_eq!(candidates[0].device_kind_id, "upper-panel-ddi");
        assert_eq!(candidates[0].firmware_version, "1.2.3");
    }

    fn test_probed_child(device_id: &str, assigned_address: u8) -> ProbedImcpDevice {
        ProbedImcpDevice {
            display_name: "Button Panel".to_string(),
            firmware_version: "1.0.0".to_string(),
            assigned_address: Some(assigned_address),
            device_kind: DeviceKind::ButtonPanel,
            protocol_version: hcp::APP_PROTOCOL_VERSION,
            device_id: device_id.to_string(),
            displays: 0,
            controls: 20,
            features: "control-events".to_string(),
        }
    }

    #[test]
    fn pending_hub_join_only_recorrelates_a_known_child() {
        let endpoint = test_serial_endpoint();
        let gateway_id = "hub:serial-hub:0000000000000001".to_string();
        let mut pending = HashMap::new();
        pending.insert(
            0x02,
            PendingHubDiscovery::with_expiry(
                gateway_id.clone(),
                "IMCP Hub".to_string(),
                Instant::now() + IMCP_CHILD_ENUMERATION_TIMEOUT,
            ),
        );
        let now = Instant::now();

        assert_eq!(
            record_pending_child_join(&mut pending, 0x00, 0xCAFE_BABE, 0x04, now),
            Some(0x02)
        );
        assert_eq!(
            pending[&0x02].children,
            vec![PendingChildDiscovery {
                join_id: 0xCAFE_BABE,
                assigned_address: 0x04,
            }]
        );

        let gateway = pending_gateway_for_child_address(&pending, 0x04, now).expect("gateway");
        assert_eq!(
            gateway_for_device_hello(&pending, None, 0x04, now),
            None,
            "an unrelated direct device must not become a hub child"
        );
        assert_eq!(
            gateway_for_device_hello(&pending, Some(&gateway), 0x04, now),
            Some(gateway.clone())
        );
        let child = test_probed_child("0000000000001234", 0x04);
        let summary = probed_device_to_summary(
            &endpoint,
            &child,
            "hub-child",
            Some((gateway.0.as_str(), gateway.1.as_str())),
        );

        assert_eq!(summary.connection_kind, "hub-child");
        assert_eq!(summary.gateway_id.as_deref(), Some(gateway_id.as_str()));
        assert_eq!(
            summary.id,
            "hub-child:hub:serial-hub:0000000000000001:0000000000001234"
        );
    }

    #[test]
    fn multiple_pending_hub_joins_share_one_gateway() {
        let gateway_id = "hub:serial-hub:0000000000000001".to_string();
        let mut pending = HashMap::new();
        pending.insert(
            0x02,
            PendingHubDiscovery::with_expiry(
                gateway_id.clone(),
                "IMCP Hub".to_string(),
                Instant::now() + IMCP_CHILD_ENUMERATION_TIMEOUT,
            ),
        );
        let now = Instant::now();

        assert_eq!(
            record_pending_child_join(&mut pending, 0x00, 0x1111_2222, 0x04, now),
            Some(0x02)
        );
        assert_eq!(
            record_pending_child_join(&mut pending, 0x00, 0x3333_4444, 0x05, now),
            Some(0x02)
        );
        assert_eq!(pending[&0x02].children.len(), 2);

        for assigned_address in [0x04, 0x05] {
            let gateway = pending_gateway_for_child_address(&pending, assigned_address, now)
                .expect("gateway");
            assert_eq!(gateway.0, gateway_id);
            assert_eq!(gateway.1, "IMCP Hub");
        }
    }

    #[test]
    fn child_join_refreshes_pending_hub_deadline() {
        let now = Instant::now();
        let mut pending = HashMap::from([(
            0x02,
            PendingHubDiscovery::with_expiry(
                "hub:serial-hub:0000000000000001".to_string(),
                "IMCP Hub".to_string(),
                now + Duration::from_millis(1),
            ),
        )]);

        assert_eq!(
            record_pending_child_join(&mut pending, 0x00, 0xCAFE_BABE, 0x04, now),
            Some(0x02)
        );
        assert_eq!(
            pending[&0x02].accepts_joins_until,
            now + IMCP_CHILD_ENUMERATION_TIMEOUT
        );
        assert_eq!(
            pending[&0x02].retains_correlation_until,
            now + IMCP_CHILD_ENUMERATION_TIMEOUT + IMCP_CHILD_ENUMERATION_TIMEOUT
        );
    }

    #[test]
    fn expired_pending_hub_context_does_not_correlate_later_join() {
        let now = Instant::now();
        let mut pending = HashMap::new();
        pending.insert(
            0x02,
            PendingHubDiscovery::with_expiry(
                "hub:serial-hub:0000000000000001".to_string(),
                "IMCP Hub".to_string(),
                now - Duration::from_secs(1),
            ),
        );

        assert_eq!(pending_hub_address_for_join(&pending, 0x00, now), None);
        assert_eq!(
            record_pending_child_join(&mut pending, 0x00, 0xCAFE_BABE, 0x04, now),
            None
        );
        assert!(pending[&0x02].children.is_empty());

        assert!(expire_pending_hub_discoveries(&mut pending, now));
        assert!(pending.is_empty());
    }

    #[test]
    fn expired_hub_context_retains_child_correlation_before_next_hub() {
        let now = Instant::now();
        let expires_at = now - Duration::from_millis(1);
        let mut context = PendingHubDiscovery::with_expiry(
            "hub:serial-hub:0000000000000001".to_string(),
            "IMCP Hub 1".to_string(),
            expires_at,
        );
        context.children.push(PendingChildDiscovery {
            join_id: 0xCAFE_BABE,
            assigned_address: 0x04,
        });
        let expected_gateway = (
            context.gateway_id.clone(),
            context.gateway_display_name.clone(),
        );
        let retain_until = context.retains_correlation_until;
        let mut pending = HashMap::from([(0x02, context)]);

        assert_eq!(pending_hub_address_for_join(&pending, 0x00, now), None);
        assert_eq!(
            gateway_for_device_hello(&pending, Some(&expected_gateway), 0x04, now),
            Some(expected_gateway)
        );
        assert!(!hub_discovery_can_advance(&mut pending, now));
        assert!(hub_discovery_can_advance(&mut pending, retain_until));
    }

    #[test]
    fn hub_child_discovery_restarts_after_address_reuse() {
        let mut observed = HashMap::new();
        let hub_a = "0000000000000001";
        let hub_b = "0000000000000002";

        assert!(hub_requires_child_discovery(&mut observed, hub_a, 0x02));
        assert!(!hub_requires_child_discovery(&mut observed, hub_a, 0x02));
        assert!(hub_requires_child_discovery(&mut observed, hub_a, 0x03));
        assert!(hub_requires_child_discovery(&mut observed, hub_b, 0x02));
        assert!(hub_requires_child_discovery(&mut observed, hub_a, 0x02));
    }

    #[test]
    fn newer_hub_generation_replaces_stale_queue_and_pending_context() {
        let now = Instant::now();
        let gateway_a = "hub:serial-hub:0000000000000001";
        let gateway_b = "hub:serial-hub:0000000000000002";
        let mut observed =
            HashMap::from([(gateway_a.to_string(), 0x02), (gateway_b.to_string(), 0x03)]);
        let mut pending = HashMap::from([(
            0x02,
            PendingHubDiscovery::with_expiry(
                gateway_a.to_string(),
                "Hub A".to_string(),
                now + IMCP_CHILD_ENUMERATION_TIMEOUT,
            ),
        )]);
        let mut queued = VecDeque::from([
            QueuedHubDiscovery::new(0x03, gateway_b.to_string(), "Hub B".to_string()),
            QueuedHubDiscovery::new(0x04, gateway_a.to_string(), "Old Hub A".to_string()),
        ]);

        assert!(queue_hub_discovery(
            &mut observed,
            &mut pending,
            &mut queued,
            QueuedHubDiscovery::new(0x03, gateway_a.to_string(), "Hub A".to_string()),
        ));

        assert!(pending.is_empty());
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].gateway_id, gateway_a);
        assert_eq!(queued[0].hub_address, 0x03);
        assert_eq!(observed.get(gateway_a), Some(&0x03));
        assert!(!observed.contains_key(gateway_b));
    }

    #[test]
    fn ambiguous_pending_hub_context_does_not_correlate_join() {
        let now = Instant::now();
        let mut pending = HashMap::new();
        pending.insert(
            0x02,
            PendingHubDiscovery::with_expiry(
                "hub:serial-hub:0000000000000001".to_string(),
                "IMCP Hub 1".to_string(),
                now + IMCP_CHILD_ENUMERATION_TIMEOUT,
            ),
        );
        pending.insert(
            0x03,
            PendingHubDiscovery::with_expiry(
                "hub:serial-hub:0000000000000002".to_string(),
                "IMCP Hub 2".to_string(),
                now + IMCP_CHILD_ENUMERATION_TIMEOUT,
            ),
        );

        assert_eq!(pending_hub_address_for_join(&pending, 0x00, now), None);
        assert_eq!(
            record_pending_child_join(&mut pending, 0x00, 0xCAFE_BABE, 0x04, now),
            None
        );
        assert!(pending.values().all(|context| context.children.is_empty()));
    }

    #[test]
    fn hello_without_pending_hub_context_stays_direct() {
        let endpoint = test_serial_endpoint();
        let pending = HashMap::new();
        let child = test_probed_child("0000000000001234", 0x04);
        let now = Instant::now();

        assert!(pending_gateway_for_child_address(&pending, 0x04, now).is_none());
        let summary = probed_device_to_summary(&endpoint, &child, "direct", None);

        assert_eq!(summary.connection_kind, "direct");
        assert_eq!(summary.gateway_id, None);
        assert_eq!(summary.id, "direct:serial-hub:0000000000001234");
    }

    #[test]
    fn known_child_without_active_correlation_becomes_direct() {
        let mut pending = HashMap::new();
        let now = Instant::now();
        let previous_gateway = (
            "hub:serial-hub:0000000000000001".to_string(),
            "IMCP Hub".to_string(),
        );

        assert_eq!(
            gateway_for_device_hello(&pending, Some(&previous_gateway), 0x04, now),
            None
        );

        pending.insert(
            0x02,
            PendingHubDiscovery::with_expiry(
                previous_gateway.0.clone(),
                previous_gateway.1.clone(),
                now + IMCP_CHILD_ENUMERATION_TIMEOUT,
            ),
        );
        record_pending_child_join(&mut pending, 0x00, 0xCAFE_BABE, 0x04, now);
        assert_eq!(
            gateway_for_device_hello(&pending, Some(&previous_gateway), 0x04, now),
            Some(previous_gateway)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_pty_endpoint_opens_without_applying_serial_baud_ioctl() {
        let (_master, slave) = serialport::TTYPort::pair().expect("PTY pair");
        let path = serialport::SerialPort::name(&slave).expect("PTY slave path");
        drop(slave);
        let endpoint = DeviceEndpointConfig {
            id: "mock-ddi".to_string(),
            name: "Mock DDI".to_string(),
            transport: DeviceEndpointTransport::Serial,
            address: path.clone(),
            enabled: true,
            baud_rate: DEFAULT_DEVICE_ENDPOINT_BAUD_RATE,
            role_hint: EndpointRoleHint::DirectDevice,
        };

        assert!(is_macos_pty_path(&path));
        assert_eq!(serial_endpoint_open_baud_rate(&endpoint), 0);
        let reopened = open_serial_endpoint(&endpoint).expect("open PTY endpoint");
        assert_eq!(reopened.name().as_deref(), Some(path.as_str()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_physical_serial_endpoint_keeps_configured_baud_rate() {
        let endpoint = DeviceEndpointConfig {
            id: "physical".to_string(),
            name: "Physical device".to_string(),
            transport: DeviceEndpointTransport::Serial,
            address: "/dev/cu.usbmodem1234".to_string(),
            enabled: true,
            baud_rate: DEFAULT_DEVICE_ENDPOINT_BAUD_RATE,
            role_hint: EndpointRoleHint::Auto,
        };

        assert!(!is_macos_pty_path(&endpoint.address));
        assert_eq!(
            serial_endpoint_open_baud_rate(&endpoint),
            DEFAULT_DEVICE_ENDPOINT_BAUD_RATE
        );
    }

    #[test]
    fn hub_child_summary_includes_gateway_metadata() {
        let endpoint = DeviceEndpointConfig {
            id: "serial-hub".to_string(),
            name: "Upper Hub".to_string(),
            transport: DeviceEndpointTransport::Serial,
            address: "COM4".to_string(),
            enabled: true,
            baud_rate: DEFAULT_DEVICE_ENDPOINT_BAUD_RATE,
            role_hint: EndpointRoleHint::Auto,
        };
        let child = ProbedImcpDevice {
            display_name: "Button Panel".to_string(),
            firmware_version: "1.0.0".to_string(),
            assigned_address: Some(4),
            device_kind: DeviceKind::ButtonPanel,
            protocol_version: hcp::APP_PROTOCOL_VERSION,
            device_id: "0000000000001234".to_string(),
            displays: 0,
            controls: 20,
            features: "control-events".to_string(),
        };

        let summary = probed_device_to_summary(
            &endpoint,
            &child,
            "hub-child",
            Some(("hub:serial-hub:0000000000000001", "IMCP Hub")),
        );

        assert_eq!(summary.connection_kind, "hub-child");
        assert_eq!(
            summary.id,
            "hub-child:hub:serial-hub:0000000000000001:0000000000001234"
        );
        assert_eq!(
            summary.gateway_id.as_deref(),
            Some("hub:serial-hub:0000000000000001")
        );
        assert_eq!(summary.gateway_display_name.as_deref(), Some("IMCP Hub"));
        assert_eq!(summary.device_kind_id.as_deref(), Some("button-panel"));
    }

    #[test]
    fn unavailable_summary_marks_endpoint_error() {
        let endpoint = DeviceEndpointConfig {
            id: "serial-error".to_string(),
            name: "Broken".to_string(),
            transport: DeviceEndpointTransport::Serial,
            address: "COM9".to_string(),
            enabled: true,
            baud_rate: DEFAULT_DEVICE_ENDPOINT_BAUD_RATE,
            role_hint: EndpointRoleHint::Auto,
        };

        let summary = unavailable_device_summary(&endpoint, "open failed".to_string());

        assert_eq!(summary.state, "error");
        assert_eq!(summary.endpoint_id, "serial-error");
        assert_eq!(summary.features.as_deref(), Some("open failed"));
    }

    #[test]
    fn sanitize_role_assignments_keeps_many_devices_roles_and_bindings() {
        let assignments = sanitize_device_role_assignments(vec![
            DeviceRoleAssignment {
                device_id: "A".to_string(),
                role_id: "left-ddi".to_string(),
                bindings: vec![PhysicalToLogicalBinding {
                    physical_control_id: 3,
                    logical_control_id: "button-1".to_string(),
                }],
            },
            DeviceRoleAssignment {
                device_id: " A ".to_string(),
                role_id: "left-ddi".to_string(),
                bindings: vec![
                    PhysicalToLogicalBinding {
                        physical_control_id: 3,
                        logical_control_id: "button-1".to_string(),
                    },
                    PhysicalToLogicalBinding {
                        physical_control_id: 4,
                        logical_control_id: "button-2".to_string(),
                    },
                ],
            },
            DeviceRoleAssignment {
                device_id: "B".to_string(),
                role_id: "left-ddi".to_string(),
                bindings: vec![PhysicalToLogicalBinding {
                    physical_control_id: 3,
                    logical_control_id: "button-1".to_string(),
                }],
            },
        ]);

        assert_eq!(assignments.len(), 2);
        assert_eq!(assignments[0].bindings.len(), 2);
        assert_eq!(assignments[1].device_id, "B");
    }

    #[test]
    fn learn_append_creates_a_new_device_role_binding() {
        let request = LearnRequest {
            role_id: "left-ddi".to_string(),
            logical_control_id: "button-4".to_string(),
            target_device_id: None,
            expected_event_kind: None,
            mode: LearnMode::Append,
            timeout_ms: Some(10_000),
        };

        let assignments = apply_learn_binding(Vec::new(), &request, "device-new", 12);

        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].device_id, "device-new");
        assert_eq!(assignments[0].role_id, "left-ddi");
        assert_eq!(
            assignments[0].bindings,
            vec![PhysicalToLogicalBinding {
                physical_control_id: 12,
                logical_control_id: "button-4".to_string(),
            }]
        );
    }

    #[test]
    fn learn_replace_removes_only_the_selected_logical_route() {
        let request = LearnRequest {
            role_id: "left-ddi".to_string(),
            logical_control_id: "button-1".to_string(),
            target_device_id: None,
            expected_event_kind: None,
            mode: LearnMode::Replace,
            timeout_ms: Some(10_000),
        };
        let assignments = vec![
            DeviceRoleAssignment {
                device_id: "device-a".to_string(),
                role_id: "left-ddi".to_string(),
                bindings: vec![
                    PhysicalToLogicalBinding {
                        physical_control_id: 1,
                        logical_control_id: "button-1".to_string(),
                    },
                    PhysicalToLogicalBinding {
                        physical_control_id: 2,
                        logical_control_id: "button-2".to_string(),
                    },
                ],
            },
            DeviceRoleAssignment {
                device_id: "device-a".to_string(),
                role_id: "right-ddi".to_string(),
                bindings: vec![PhysicalToLogicalBinding {
                    physical_control_id: 1,
                    logical_control_id: "button-1".to_string(),
                }],
            },
        ];

        let assignments = apply_learn_binding(assignments, &request, "device-b", 9);

        assert_eq!(
            assignments[0].bindings,
            vec![PhysicalToLogicalBinding {
                physical_control_id: 2,
                logical_control_id: "button-2".to_string(),
            }]
        );
        assert_eq!(assignments[1].bindings.len(), 1);
        assert_eq!(assignments[2].device_id, "device-b");
        assert_eq!(assignments[2].bindings[0].physical_control_id, 9);
    }

    #[test]
    fn sanitize_adapter_mappings_keeps_multiple_actions_for_one_logical_input() {
        let mappings = sanitize_adapter_mappings(vec![AdapterMappingConfig {
            adapter_id: "dcs-bios".to_string(),
            profile_id: "default".to_string(),
            aircraft_name: None,
            profile_label: None,
            output_mappings: Vec::new(),
            mappings: vec![
                AdapterControlMapping {
                    role_id: "left-ddi".to_string(),
                    logical_control_id: "button-3".to_string(),
                    event_kind: EventKind::ButtonPushed,
                    action: AdapterActionConfig {
                        action_id: "control-command".to_string(),
                        parameters: HashMap::from([
                            ("identifier".to_string(), "AAA".to_string()),
                            ("argument".to_string(), "1".to_string()),
                        ]),
                    },
                },
                AdapterControlMapping {
                    role_id: "left-ddi".to_string(),
                    logical_control_id: "button-3".to_string(),
                    event_kind: EventKind::ButtonPushed,
                    action: AdapterActionConfig {
                        action_id: "control-command".to_string(),
                        parameters: HashMap::from([
                            ("identifier".to_string(), "BBB".to_string()),
                            ("argument".to_string(), "2".to_string()),
                        ]),
                    },
                },
            ],
        }]);

        assert_eq!(mappings.len(), 1);
        assert_eq!(mappings[0].mappings.len(), 2);
    }

    #[test]
    fn legacy_state_migrates_to_schema_v2_and_identity_bindings() {
        let (state, migrated) = normalize_manager_state_json(
            r#"{
                "deviceEndpoints": [],
                "deviceRoleAssignments": [{"deviceId":"device-a","role":"LEFT_DDI"}],
                "roleMappings": [{"role":"LEFT_DDI","mappings":[
                    {"id":"old-1","controlId":3,"inputEvent":"BUTTON_PUSHED",
                     "action":{"identifier":"MASTER_ARM_SW","argument":"1"}}
                ]}]
            }"#,
        )
        .expect("legacy state");

        assert!(migrated);
        assert_eq!(state.schema_version, STATE_SCHEMA_VERSION);
        assert_eq!(
            state.device_role_assignments[0].bindings[0].physical_control_id,
            3
        );
        assert_eq!(
            state.device_role_assignments[0].bindings[0].logical_control_id,
            "button-3"
        );
        assert_eq!(state.adapter_mappings[0].adapter_id, "dcs-bios");
        assert_eq!(
            state.adapter_mappings[0].mappings[0].action.parameters["identifier"],
            "MASTER_ARM_SW"
        );
    }

    #[test]
    fn current_state_preserves_remote_dcsbios_command_destination() {
        let (state, migrated) = normalize_manager_state_json(
            r#"{
                "schemaVersion": 2,
                "dcsbiosConfig": {
                    "exportHost": "239.255.50.10",
                    "exportPort": 5010,
                    "commandHost": "192.168.1.97",
                    "commandPort": 7778,
                    "commandTransport": "udp"
                },
                "deviceEndpoints": [],
                "deviceRoleAssignments": [],
                "adapterMappings": [],
                "adapterProfiles": []
            }"#,
        )
        .expect("current state");

        assert!(!migrated);
        assert_eq!(state.dcsbios_config.command_host, "192.168.1.97");
        assert_eq!(state.dcsbios_config.command_port, 7778);
        assert!(matches!(
            state.dcsbios_config.command_transport,
            CommandTransport::Udp
        ));
    }

    struct FakeAdapter {
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl InputAdapter for FakeAdapter {
        fn dispatch_input(
            &self,
            _config: &DcsBiosConnectionConfig,
            action: &AdapterActionConfig,
            _event: &LogicalInputEvent,
        ) -> Result<(), String> {
            self.calls.lock().unwrap().push(action.action_id.clone());
            Ok(())
        }
    }

    #[test]
    fn fake_adapters_receive_all_resolved_actions_without_game_io() {
        let event = mapping::LogicalInputEvent {
            device_id: "device-a".to_string(),
            physical_control_id: 3,
            role_id: "left-ddi".to_string(),
            logical_control_id: "button-1".to_string(),
            event_kind: EventKind::ButtonPushed,
            value: ControlValue::Button { pressed: false },
        };
        let mappings = vec![
            AdapterMappingConfig {
                adapter_id: "fake-a".to_string(),
                profile_id: "default".to_string(),
                aircraft_name: None,
                profile_label: None,
                output_mappings: Vec::new(),
                mappings: vec![AdapterControlMapping {
                    role_id: "left-ddi".to_string(),
                    logical_control_id: "button-1".to_string(),
                    event_kind: EventKind::ButtonPushed,
                    action: AdapterActionConfig {
                        action_id: "fake-a-action".to_string(),
                        parameters: HashMap::new(),
                    },
                }],
            },
            AdapterMappingConfig {
                adapter_id: "fake-b".to_string(),
                profile_id: "default".to_string(),
                aircraft_name: None,
                profile_label: None,
                output_mappings: Vec::new(),
                mappings: vec![AdapterControlMapping {
                    role_id: "left-ddi".to_string(),
                    logical_control_id: "button-1".to_string(),
                    event_kind: EventKind::ButtonPushed,
                    action: AdapterActionConfig {
                        action_id: "fake-b-action".to_string(),
                        parameters: HashMap::new(),
                    },
                }],
            },
        ];
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut registry = AdapterRegistry {
            adapters: HashMap::new(),
        };
        registry.adapters.insert(
            "fake-a",
            Box::new(FakeAdapter {
                calls: calls.clone(),
            }),
        );
        registry.adapters.insert(
            "fake-b",
            Box::new(FakeAdapter {
                calls: calls.clone(),
            }),
        );

        for resolved in resolve_adapter_actions(&mappings, &event) {
            registry
                .get(&resolved.adapter_id)
                .expect("fake adapter is registered")
                .dispatch_input(
                    &DcsBiosConnectionConfig::default(),
                    &resolved.action,
                    &resolved.event,
                )
                .expect("fake adapter dispatch must succeed");
        }

        assert_eq!(
            *calls.lock().unwrap(),
            vec!["fake-a-action".to_string(), "fake-b-action".to_string()]
        );
    }

    #[test]
    fn import_command_rejects_invalid_identifier() {
        let error = encode_import_command("BAD IDENT", "1").expect_err("must fail");
        assert!(error.contains("Invalid DCS-BIOS command"));
    }

    #[test]
    fn dcsbios_event_value_argument_uses_reference_step_for_encoder_delta() {
        let action = AdapterActionConfig {
            action_id: "control-command".to_string(),
            parameters: HashMap::from([
                ("argument".to_string(), "$event-value".to_string()),
                ("argumentMode".to_string(), "event-value".to_string()),
                ("suggestedStep".to_string(), "3200".to_string()),
            ]),
        };
        let event = LogicalInputEvent {
            device_id: "device-a".to_string(),
            physical_control_id: 1,
            role_id: "left-ddi".to_string(),
            logical_control_id: "button-1".to_string(),
            event_kind: EventKind::EncoderDelta,
            value: ControlValue::EncoderDelta { steps: -2 },
        };

        assert_eq!(
            resolve_dcsbios_argument(&action, &event).expect("argument"),
            "-6400"
        );
    }

    #[test]
    fn dcsbios_event_value_argument_clamps_absolute_value_to_reference_maximum() {
        let action = AdapterActionConfig {
            action_id: "control-command".to_string(),
            parameters: HashMap::from([
                ("argument".to_string(), "$event-value".to_string()),
                ("argumentMode".to_string(), "event-value".to_string()),
                ("maxValue".to_string(), "5".to_string()),
            ]),
        };
        let event = LogicalInputEvent {
            device_id: "device-a".to_string(),
            physical_control_id: 1,
            role_id: "left-ddi".to_string(),
            logical_control_id: "button-1".to_string(),
            event_kind: EventKind::AbsoluteChanged,
            value: ControlValue::Absolute { value: 9 },
        };

        assert_eq!(
            resolve_dcsbios_argument(&action, &event).expect("argument"),
            "5"
        );
    }

    #[test]
    fn dcsbios_memory_updates_write_memory_map() {
        let memory = Arc::new(Mutex::new(DcsBiosMemoryStore::default()));
        let packet = vec![0x55, 0x55, 0x55, 0x55, 0x00, 0x10, 0x02, 0x00, 0x34, 0x12];
        let mut decoder = DcsBiosStreamDecoder::default();
        let updates = decoder
            .feed(&packet)
            .into_iter()
            .filter_map(|event| match event {
                DcsBiosStreamEvent::MemoryUpdate(update) => Some(update),
                DcsBiosStreamEvent::FrameBoundary => None,
            })
            .collect::<Vec<_>>();

        apply_dcsbios_memory_updates(memory.clone(), &updates).expect("packet must decode");

        let binding = memory.lock().unwrap();
        let bytes = binding
            .read_received(0x1000..=0x1001)
            .expect("bytes must exist");
        assert_eq!(bytes, &[0x34, 0x12]);
    }

    #[test]
    fn dcsbios_memory_store_ignores_empty_updates() {
        let memory = Arc::new(Mutex::new(DcsBiosMemoryStore::default()));
        apply_dcsbios_memory_updates(
            memory.clone(),
            &[DcsBiosMemoryUpdate {
                address: 0x1000,
                data: Vec::new(),
            }],
        )
        .expect("empty update must be a no-op");

        let binding = memory.lock().unwrap();
        assert!(binding.read_received(0x1000..=0x1000).is_none());
    }

    #[test]
    fn dcs_bios_stream_decoder_reassembles_cross_datagram_records_into_memory() {
        let mut decoder = dcs_bios::DcsBiosStreamDecoder::new();
        let first = [0x55, 0x55, 0x55, 0x55, 0x00, 0x10, 0x04, 0x00, 0xAA, 0xBB];
        let second = [0xCC, 0xDD];
        let mut updates = decoder
            .feed(&first)
            .into_iter()
            .filter_map(|event| match event {
                DcsBiosStreamEvent::MemoryUpdate(update) => Some(update),
                DcsBiosStreamEvent::FrameBoundary => None,
            })
            .collect::<Vec<_>>();
        assert!(updates.is_empty());
        updates.extend(
            decoder
                .feed(&second)
                .into_iter()
                .filter_map(|event| match event {
                    DcsBiosStreamEvent::MemoryUpdate(update) => Some(update),
                    DcsBiosStreamEvent::FrameBoundary => None,
                }),
        );

        let memory = Arc::new(Mutex::new(DcsBiosMemoryStore::default()));
        apply_dcsbios_memory_updates(memory.clone(), &updates).expect("cross-datagram update");
        let binding = memory.lock().unwrap();
        assert_eq!(
            binding.read_received(0x1000..=0x1003).expect("bytes"),
            &[0xAA, 0xBB, 0xCC, 0xDD]
        );
    }

    #[test]
    fn dcsbios_memory_read_rejects_unreceived_gap_bytes() {
        let memory = Arc::new(Mutex::new(DcsBiosMemoryStore::default()));
        apply_dcsbios_memory_updates(
            memory.clone(),
            &[DcsBiosMemoryUpdate {
                address: 0x2000,
                data: vec![0x01],
            }],
        )
        .expect("write");
        apply_dcsbios_memory_updates(
            memory.clone(),
            &[DcsBiosMemoryUpdate {
                address: 0x2002,
                data: vec![0x03],
            }],
        )
        .expect("write");

        let binding = memory.lock().unwrap();
        assert!(binding.read_received(0x2000..=0x2000).is_some());
        assert!(binding.read_received(0x2000..=0x2002).is_none());
    }

    fn endpoint_for_validation(
        id: &str,
        name: &str,
        address: &str,
        baud_rate: u32,
    ) -> DeviceEndpointConfig {
        DeviceEndpointConfig {
            id: id.to_string(),
            name: name.to_string(),
            transport: DeviceEndpointTransport::Serial,
            address: address.to_string(),
            enabled: true,
            baud_rate,
            role_hint: EndpointRoleHint::Auto,
        }
    }

    #[test]
    fn validate_device_endpoints_rejects_invalid_identity_address_and_baud_rate() {
        let duplicate_trimmed_ids = vec![
            endpoint_for_validation(" serial-a ", "A", "COM1", 115_200),
            endpoint_for_validation("serial-a", "B", "COM2", 115_200),
        ];
        assert!(validate_device_endpoints(&duplicate_trimmed_ids)
            .expect_err("trimmed duplicate id")
            .contains("Duplicate device endpoint id"));

        for (label, endpoint) in [
            (
                "empty id",
                endpoint_for_validation("  ", "A", "COM1", 115_200),
            ),
            (
                "empty name",
                endpoint_for_validation("serial-a", "  ", "COM1", 115_200),
            ),
            (
                "empty address",
                endpoint_for_validation("serial-a", "A", "  ", 115_200),
            ),
            (
                "baud too low",
                endpoint_for_validation("serial-a", "A", "COM1", 1_199),
            ),
            (
                "baud too high",
                endpoint_for_validation("serial-a", "A", "COM1", 4_000_001),
            ),
        ] {
            assert!(
                validate_device_endpoints(std::slice::from_ref(&endpoint)).is_err(),
                "{label} must be rejected"
            );
        }

        let duplicate_addresses = vec![
            endpoint_for_validation("serial-a", "A", "COM1", 115_200),
            endpoint_for_validation("serial-b", "B", " COM1 ", 115_200),
        ];
        assert!(validate_device_endpoints(&duplicate_addresses)
            .expect_err("trimmed duplicate address")
            .contains("Duplicate device endpoint address"));

        let boundaries = vec![
            endpoint_for_validation("serial-low", "Low", "COM1", 1_200),
            endpoint_for_validation("serial-high", "High", "COM2", 4_000_000),
        ];
        assert!(validate_device_endpoints(&boundaries).is_ok());
    }

    #[test]
    fn aircraft_name_is_reassembled_from_split_memory_updates() {
        let memory = Arc::new(Mutex::new(DcsBiosMemoryStore::default()));
        let fa18_updates = [
            DcsBiosMemoryUpdate {
                address: DCS_BIOS_AIRCRAFT_NAME_ADDRESS,
                data: b"FA-18C_h".to_vec(),
            },
            DcsBiosMemoryUpdate {
                address: DCS_BIOS_AIRCRAFT_NAME_ADDRESS + 8,
                data: b"ornet\0\0\0\0\0\0\0\0\0\0\0".to_vec(),
            },
        ];
        assert!(fa18_updates.iter().all(update_overlaps_aircraft_name));
        apply_dcsbios_memory_updates(memory.clone(), &fa18_updates).expect("FA-18 update");
        assert_eq!(
            extract_aircraft_name_from_memory(&memory).expect("aircraft name"),
            Some("FA-18C_hornet".to_string())
        );

        let f16_updates = [
            DcsBiosMemoryUpdate {
                address: DCS_BIOS_AIRCRAFT_NAME_ADDRESS,
                data: b"F-16".to_vec(),
            },
            DcsBiosMemoryUpdate {
                address: DCS_BIOS_AIRCRAFT_NAME_ADDRESS + 4,
                data: b"C_50\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0".to_vec(),
            },
        ];
        apply_dcsbios_memory_updates(memory.clone(), &f16_updates).expect("F-16 update");
        assert_eq!(
            extract_aircraft_name_from_memory(&memory).expect("aircraft name"),
            Some("F-16C_50".to_string())
        );

        assert!(!update_overlaps_aircraft_name(&DcsBiosMemoryUpdate {
            address: DCS_BIOS_AIRCRAFT_NAME_ADDRESS + DCS_BIOS_AIRCRAFT_NAME_LENGTH as u16,
            data: vec![0],
        }));
    }

    #[test]
    fn built_in_profile_generates_logical_button_actions_in_catalog_order() {
        let profile = AdapterCatalog::builtin().adapters[0].profiles[0].clone();
        let mapping = build_profile_adapter_mapping("dcs-bios", &profile);

        assert_eq!(mapping.mappings.len(), 40);
        assert_eq!(
            mapping.mappings[0]
                .action
                .parameters
                .get("referenceControl")
                .map(String::as_str),
            Some("MFD_L_1")
        );
        assert_eq!(
            mapping.mappings[1]
                .action
                .parameters
                .get("referenceControl")
                .map(String::as_str),
            Some("MFD_L_2")
        );
        assert_eq!(
            mapping.mappings[20]
                .action
                .parameters
                .get("referenceControl")
                .map(String::as_str),
            Some("MFD_R_1")
        );
        assert_eq!(mapping.mappings[0].event_kind, EventKind::ButtonPushed);
        assert_eq!(mapping.mappings[0].action.action_id, "control-pulse");
        assert_eq!(
            mapping.mappings[0]
                .action
                .parameters
                .get("argument")
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(
            mapping.mappings[0]
                .action
                .parameters
                .get("releaseArgument")
                .map(String::as_str),
            Some("0")
        );
    }

    #[test]
    fn button_pushed_pulse_encodes_press_and_release_commands() {
        let action = AdapterActionConfig {
            action_id: "control-pulse".to_string(),
            parameters: HashMap::from([
                ("identifier".to_string(), "LEFT_DDI_PB_01".to_string()),
                ("argument".to_string(), "1".to_string()),
                ("releaseArgument".to_string(), "0".to_string()),
            ]),
        };
        let event = LogicalInputEvent {
            device_id: "device-a".to_string(),
            physical_control_id: 0,
            role_id: "left-ddi".to_string(),
            logical_control_id: "button-0".to_string(),
            event_kind: EventKind::ButtonPushed,
            value: ControlValue::Button { pressed: false },
        };

        assert_eq!(
            encode_dcsbios_action_payload(&action, &event).expect("pulse payload"),
            "LEFT_DDI_PB_01 1\nLEFT_DDI_PB_01 0\n"
        );
    }

    #[test]
    fn manual_role_button_pushed_uses_the_role_event_path() {
        let event = build_role_input_event(RoleInputTriggerRequest {
            role_id: "left-ddi".to_string(),
            logical_control_id: "button-0".to_string(),
            event_kind: EventKind::ButtonPushed,
        })
        .expect("built-in Role action");

        assert_eq!(event.device_id, "manager-role-input");
        assert_eq!(event.event_kind, EventKind::ButtonPushed);
        assert_eq!(event.value, ControlValue::Button { pressed: false });
    }

    #[test]
    fn manual_role_input_rejects_an_unsupported_action() {
        let error = build_role_input_event(RoleInputTriggerRequest {
            role_id: "left-ddi".to_string(),
            logical_control_id: "button-0".to_string(),
            event_kind: EventKind::EncoderDelta,
        })
        .expect_err("DDI pushbutton does not support encoder actions");

        assert!(error.contains("is not supported"));
    }

    #[test]
    fn dcsbios_output_mapping_resolves_address_from_adapter_identity() {
        let catalog = AdapterCatalog::builtin();
        let config = AdapterMappingConfig {
            adapter_id: "dcs-bios".to_string(),
            profile_id: "F-16C_50".to_string(),
            aircraft_name: None,
            profile_label: None,
            mappings: Vec::new(),
            output_mappings: Vec::new(),
        };
        let mapping = AdapterOutputMapping {
            role_id: "left-ddi".to_string(),
            logical_control_id: "button-0".to_string(),
            source_id: "control-output".to_string(),
            parameters: HashMap::from([
                ("referenceProfile".to_string(), "F-16C_50".to_string()),
                ("referenceControl".to_string(), "MFD_L_1".to_string()),
                (
                    "referenceOutput".to_string(),
                    "F_16C_50_MFD_L_1".to_string(),
                ),
            ]),
        };

        assert_eq!(
            resolve_dcsbios_output_range(&catalog, &config, &mapping),
            Some((17_502, Some(2)))
        );
    }

    #[test]
    fn dcsbios_stream_decoder_skips_noise_and_recovers_from_bad_length() {
        let packet = [
            0x01, 0x02, 0x03, 0x55, 0x55, 0x55, 0x55, 0x00, 0x10, 0xFF, 0xFF, 0x55, 0x55, 0x55,
            0x55, 0x00, 0x20, 0x01, 0x00, 0x7F,
        ];
        let mut decoder = DcsBiosStreamDecoder::default();

        assert_eq!(
            decoder.feed(&packet),
            vec![DcsBiosStreamEvent::MemoryUpdate(DcsBiosMemoryUpdate {
                address: 0x2000,
                data: vec![0x7F],
            })]
        );
    }

    #[test]
    fn dcsbios_stream_decoder_reassembles_datagram_boundaries() {
        let packet = [0x55, 0x55, 0x55, 0x55, 0x00, 0x10, 0x02, 0x00, 0x34, 0x12];
        let mut decoder = DcsBiosStreamDecoder::default();

        assert!(decoder.feed(&packet[..7]).is_empty());
        assert_eq!(
            decoder.feed(&packet[7..]),
            vec![DcsBiosStreamEvent::MemoryUpdate(DcsBiosMemoryUpdate {
                address: 0x1000,
                data: vec![0x34, 0x12],
            })]
        );
    }

    #[test]
    fn dcsbios_stream_decoder_handles_multiple_writes_and_frames() {
        let bytes = [
            0x55, 0x55, 0x55, 0x55, 0x00, 0x10, 0x01, 0x00, 0xAA, 0x10, 0x10, 0x01, 0x00, 0xBB,
            0x55, 0x55, 0x55, 0x55, 0x20, 0x10, 0x01, 0x00, 0xCC,
        ];
        let mut decoder = DcsBiosStreamDecoder::default();

        assert_eq!(
            decoder.feed(&bytes),
            vec![
                DcsBiosStreamEvent::MemoryUpdate(DcsBiosMemoryUpdate {
                    address: 0x1000,
                    data: vec![0xAA],
                }),
                DcsBiosStreamEvent::MemoryUpdate(DcsBiosMemoryUpdate {
                    address: 0x1010,
                    data: vec![0xBB],
                }),
                DcsBiosStreamEvent::FrameBoundary,
                DcsBiosStreamEvent::MemoryUpdate(DcsBiosMemoryUpdate {
                    address: 0x1020,
                    data: vec![0xCC],
                }),
            ]
        );
    }

    #[test]
    fn button_release_after_press_generates_pushed_event() {
        let mut pressed_buttons = HashSet::new();
        let device_id = "DEVICE-1".to_string();

        pressed_buttons.insert((device_id.clone(), 5));
        let released = pressed_buttons.remove(&(device_id, 5));

        assert!(released);
        let events = control_event_kinds(&ControlValue::Button { pressed: false }, released);
        assert_eq!(events, [EventKind::ButtonUp, EventKind::ButtonPushed]);
    }

    #[test]
    fn display_sequence_is_monotonic_per_device() {
        let state = RuntimeState::new();

        assert_eq!(state.next_display_sequence("device-a"), 1);
        assert_eq!(state.next_display_sequence("device-b"), 1);
        assert_eq!(state.next_display_sequence("device-a"), 2);
    }
}
