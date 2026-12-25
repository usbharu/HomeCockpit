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
    AppPacketKind, ByteEncoding, ControlEvent, ControlValue, DeviceKind, DisplayData,
    DisplayPayload, DisplayTarget, CONTROL_ID_REQUEST_DEVICE_HELLO,
};

use hcp_compat::{
    decode_app_packet_compat, decode_set_packet_compat, encode_data_packet_compat,
    encode_set_packet_compat, HcpCompatError, HcpWireFormat,
};

use imcp::frame::{Address, Frame, FramePayload, MAX_ENCODED_FRAME_SIZE};
use imcp_compat::{CompatFrameParser, ImcpWireFormat};

use serde::{Deserialize, Serialize};

use serde_json::{json, Value};

use socket2::{Domain, Protocol, Socket, Type};

use tauri::{AppHandle, Emitter, Manager, State};

mod adapter_catalog;

mod mapping;

mod dcsbios;
mod device_runtime;
mod falcon_bms;
mod hcp_compat;
mod imcp_compat;
pub mod mcp;
mod persistence;

use dcsbios::*;
use device_runtime::*;
use persistence::*;

use adapter_catalog::{
    infer_role_bindings, normalize_aircraft_name, order_profile_controls_for_role_slots,
    AdapterCatalog, AdapterProfile, AdapterProfileConfig,
};

use mapping::{
    control_event_kinds, default_role_definitions, resolve_adapter_actions,
    resolve_logical_input_events, resolve_output_devices, sanitize_adapter_mappings,
    sanitize_device_role_assignments, AdapterActionConfig, AdapterControlMapping,
    AdapterMappingConfig, AdapterOutputMapping, DeviceRoleAssignment, EventKind, LogicalInputEvent,
    LogicalOutputEvent, PhysicalToLogicalBinding, ResolvedAdapterAction, RoleDefinition,
    STATE_SCHEMA_VERSION,
};

const MAX_LOG_ENTRIES: usize = 250;

const MAX_PROTOCOL_TRACE_ENTRIES: usize = 128;

const MAX_DCS_PACKET_PREVIEW_BYTES: usize = 256;

const DEFAULT_FALCON_BMS_CALLBACK_HOST: &str = "127.0.0.1";

const DEFAULT_FALCON_BMS_CALLBACK_PORT: u16 = 9027;

const FALCON_BMS_POLL_INTERVAL: Duration = Duration::from_millis(50);

const IMCP_MASTER_ADDRESS: u8 = 0x01;

static NEXT_IMCP_SEQUENCE: AtomicU32 = AtomicU32::new(0);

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

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ManagerLogEntry {
    id: u64,
    at: String,
    level: String,
    source: String,
    message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct FalconBmsConnectionConfig {
    #[serde(default = "default_falcon_bms_callback_host")]
    callback_host: String,
    #[serde(default = "default_falcon_bms_callback_port")]
    callback_port: u16,
}

fn default_falcon_bms_callback_host() -> String {
    DEFAULT_FALCON_BMS_CALLBACK_HOST.to_string()
}

fn default_falcon_bms_callback_port() -> u16 {
    DEFAULT_FALCON_BMS_CALLBACK_PORT
}

impl Default for FalconBmsConnectionConfig {
    fn default() -> Self {
        Self {
            callback_host: DEFAULT_FALCON_BMS_CALLBACK_HOST.to_string(),
            callback_port: DEFAULT_FALCON_BMS_CALLBACK_PORT,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct FalconBmsStatus {
    connection_state: String,
    last_seen_at: Option<String>,
    last_update_at: Option<String>,
    updates_per_second: u32,
    total_updates: u64,
    aircraft_name: Option<String>,
    vehicle_acd: Option<i16>,
    flight_state: Option<String>,
    bms_version: Option<String>,
    key_file: Option<String>,
    flight_data_version: Option<u32>,
    flight_data2_version: Option<u32>,
    light_bits: u32,
    light_bits2: u32,
    light_bits3: u32,
    blink_bits: u32,
    power_bits: u32,
    hsi_bits: u32,
    active_lamps: Vec<String>,
    error: Option<String>,
    diagnostics: Vec<String>,
}

impl Default for FalconBmsStatus {
    fn default() -> Self {
        Self {
            connection_state: "stopped".to_string(),
            last_seen_at: None,
            last_update_at: None,
            updates_per_second: 0,
            total_updates: 0,
            aircraft_name: None,
            vehicle_acd: None,
            flight_state: None,
            bms_version: None,
            key_file: None,
            flight_data_version: None,
            flight_data2_version: None,
            light_bits: 0,
            light_bits2: 0,
            light_bits3: 0,
            blink_bits: 0,
            power_bits: 0,
            hsi_bits: 0,
            active_lamps: Vec::new(),
            error: None,
            diagnostics: vec!["Falcon BMS shared memory listener is stopped.".to_string()],
        }
    }
}

impl FalconBmsStatus {
    fn clear_runtime_state(&mut self) {
        self.last_seen_at = None;
        self.last_update_at = None;
        self.updates_per_second = 0;
        self.aircraft_name = None;
        self.vehicle_acd = None;
        self.flight_state = None;
        self.bms_version = None;
        self.key_file = None;
        self.flight_data_version = None;
        self.flight_data2_version = None;
        self.light_bits = 0;
        self.light_bits2 = 0;
        self.light_bits3 = 0;
        self.blink_bits = 0;
        self.power_bits = 0;
        self.hsi_bits = 0;
        self.active_lamps.clear();
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AppSnapshot {
    mcp_config: McpConfig,
    mcp_status: McpStatus,
    dcsbios_config: DcsBiosConnectionConfig,
    dcsbios_status: DcsBiosStatus,
    falcon_bms_config: FalconBmsConnectionConfig,
    falcon_bms_status: FalconBmsStatus,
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

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AdapterProfileImportRequest {
    adapter_id: String,
    profile_id: String,
    label: String,
    aircraft_names: Vec<String>,
    source: String,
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

#[derive(Debug, Clone)]
struct AdapterRuntimeConfig {
    dcsbios: DcsBiosConnectionConfig,
    falcon_bms: FalconBmsConnectionConfig,
}

trait InputAdapter: Send + Sync {
    fn dispatch_input(
        &self,
        config: &AdapterRuntimeConfig,
        action: &AdapterActionConfig,
        event: &LogicalInputEvent,
    ) -> Result<(), String>;
}

struct FalconBmsAdapter;

impl InputAdapter for FalconBmsAdapter {
    fn dispatch_input(
        &self,
        config: &AdapterRuntimeConfig,
        action: &AdapterActionConfig,
        _event: &LogicalInputEvent,
    ) -> Result<(), String> {
        let callback = encode_falcon_bms_action_callback(action)?;
        send_falcon_bms_callback(&config.falcon_bms, &callback)
    }
}

fn encode_falcon_bms_action_callback(action: &AdapterActionConfig) -> Result<String, String> {
    match action.action_id.as_str() {
        "callback" | "control-command" | "control-pulse" => {
            let callback = action
                .parameters
                .get("identifier")
                .or_else(|| action.parameters.get("callback"))
                .map(String::as_str)
                .ok_or_else(|| {
                    "Falcon BMS action is missing identifier/callback parameter.".to_string()
                })?
                .trim();
            validate_falcon_bms_callback_name(callback)?;
            Ok(callback.to_string())
        }
        _ => Err(format!(
            "Unsupported Falcon BMS action '{}'.",
            action.action_id
        )),
    }
}

fn validate_falcon_bms_callback_name(callback: &str) -> Result<(), String> {
    if callback.is_empty() {
        return Err("Falcon BMS callback name must not be empty.".to_string());
    }
    if callback.len() > 128 {
        return Err("Falcon BMS callback name is too long.".to_string());
    }
    if !callback
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(format!(
            "Falcon BMS callback '{callback}' contains unsupported characters."
        ));
    }
    Ok(())
}

fn validate_falcon_bms_config(config: &FalconBmsConnectionConfig) -> Result<(), String> {
    if config.callback_host.trim().is_empty() {
        return Err("Falcon BMS callback host must not be empty.".to_string());
    }
    if config.callback_port == 0 {
        return Err("Falcon BMS callback port must be 1..65535.".to_string());
    }
    Ok(())
}

fn send_falcon_bms_callback(
    config: &FalconBmsConnectionConfig,
    callback: &str,
) -> Result<(), String> {
    validate_falcon_bms_config(config)?;
    let callback = callback.trim();
    validate_falcon_bms_callback_name(callback)?;
    let socket = UdpSocket::bind("0.0.0.0:0")
        .map_err(|error| format!("Falcon BMS callback socket bind failed: {error}"))?;
    socket
        .set_write_timeout(Some(COMMAND_TRANSPORT_TIMEOUT))
        .map_err(|error| format!("Falcon BMS callback write timeout failed: {error}"))?;
    let target = format!("{}:{}", config.callback_host.trim(), config.callback_port);
    let payload = format!("{callback}\n");
    socket
        .send_to(payload.as_bytes(), target.as_str())
        .map_err(|error| format!("Falcon BMS callback send to {target} failed: {error}"))?;
    Ok(())
}

fn build_falcon_bms_diagnostics(
    config: &FalconBmsConnectionConfig,
    status: &FalconBmsStatus,
) -> Vec<String> {
    match status.connection_state.as_str() {
        "stopped" => vec!["Falcon BMS shared memory listener is stopped.".to_string()],
        "connecting" => vec![
            "Waiting for Falcon BMS shared memory (FalconSharedMemoryArea).".to_string(),
            "Start Falcon BMS 4.38 on this Windows PC; shared memory is read-only and local to this machine."
                .to_string(),
        ],
        "receiving" => {
            let flight_data_version = status
                .flight_data_version
                .map_or_else(|| "unknown".to_string(), |version| version.to_string());
            let flight_data2_version = status
                .flight_data2_version
                .map_or_else(|| "unknown".to_string(), |version| version.to_string());
            let mut diagnostics = vec![format!(
                "Receiving Falcon BMS shared memory (FlightData v{flight_data_version}, FlightData2 v{flight_data2_version})."
            )];
            diagnostics.push(format!(
                "Buttons invoke BMS callbacks via UDP {}:{} (falcon-bms-callbacker).",
                config.callback_host.trim(),
                config.callback_port
            ));
            if let Some(name) = &status.aircraft_name {
                diagnostics.push(format!("Current aircraft: {name}."));
            } else {
                diagnostics.push(
                    "Aircraft name is not available yet (FalconSharedMemoryAreaString / AcName)."
                        .to_string(),
                );
            }
            diagnostics
        }
        "error" => vec![status
            .error
            .clone()
            .unwrap_or_else(|| "Unknown Falcon BMS error.".to_string())],
        _ => Vec::new(),
    }
}

struct AdapterRegistry {
    adapters: HashMap<&'static str, Box<dyn InputAdapter>>,
}

impl AdapterRegistry {
    fn new() -> Self {
        let mut adapters: HashMap<&'static str, Box<dyn InputAdapter>> = HashMap::new();
        adapters.insert("dcs-bios", Box::new(DcsBiosAdapter));
        adapters.insert("falcon-bms", Box::new(FalconBmsAdapter));
        Self { adapters }
    }

    fn get(&self, adapter_id: &str) -> Option<&dyn InputAdapter> {
        self.adapters.get(adapter_id).map(Box::as_ref)
    }
}

pub struct RuntimeState {
    mcp_config: Mutex<McpConfig>,
    mcp_status: Mutex<McpStatus>,
    mcp_server: Mutex<Option<mcp::McpServerHandle>>,
    mcp_lifecycle_lock: Mutex<()>,
    config: Mutex<DcsBiosConnectionConfig>,
    status: Mutex<DcsBiosStatus>,
    falcon_bms_config: Mutex<FalconBmsConnectionConfig>,
    falcon_bms_status: Mutex<FalconBmsStatus>,
    falcon_bms_listener: Mutex<Option<ListenerHandle>>,
    falcon_bms_lifecycle_lock: Mutex<()>,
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
    persistence_blocked_reason: Mutex<Option<String>>,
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
            mcp_lifecycle_lock: Mutex::new(()),
            config: Mutex::new(DcsBiosConnectionConfig::default()),
            status: Mutex::new(DcsBiosStatus::default()),
            falcon_bms_config: Mutex::new(FalconBmsConnectionConfig::default()),
            falcon_bms_status: Mutex::new(FalconBmsStatus::default()),
            falcon_bms_listener: Mutex::new(None),
            falcon_bms_lifecycle_lock: Mutex::new(()),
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
            persistence_blocked_reason: Mutex::new(None),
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
                match decode_app_packet_compat(bytes.as_slice()) {
                    Ok((_format, packet)) => (serde_json::to_value(packet).ok(), None),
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
            falcon_bms_config: lock_or_recover(&self.falcon_bms_config).clone(),
            falcon_bms_status: lock_or_recover(&self.falcon_bms_status).clone(),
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
            falcon_bms_config: lock_or_recover(&self.falcon_bms_config).clone(),
            mcp_config: lock_or_recover(&self.mcp_config).clone(),
            device_endpoints: lock_or_recover(&self.device_endpoints).clone(),
            device_role_assignments: lock_or_recover(&self.device_role_assignments).clone(),
            adapter_mappings: lock_or_recover(&self.adapter_mappings).clone(),
            adapter_profiles: lock_or_recover(&self.adapter_profiles).clone(),
        }
    }

    fn block_persistence(&self, reason: String) {
        *lock_or_recover(&self.persistence_blocked_reason) = Some(reason);
    }

    fn ensure_persistence_allowed(&self) -> Result<(), String> {
        check_persistence_not_blocked(&self.persistence_blocked_reason)
    }

    fn persist_state(
        &self,
        app: &AppHandle,
        persisted: &PersistedManagerState,
    ) -> Result<(), String> {
        persist_state_with_guard(&self.persistence_blocked_reason, || {
            persist_manager_state(app, persisted)
        })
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
        let _mcp_lifecycle_guard = lock_or_recover(&self.mcp_lifecycle_lock);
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
                self.persist_state(app, &persisted)?;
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

    fn set_falcon_bms_status(&self, app: &AppHandle, mut status: FalconBmsStatus) {
        let config = lock_or_recover(&self.falcon_bms_config).clone();
        status.diagnostics = build_falcon_bms_diagnostics(&config, &status);
        *lock_or_recover(&self.falcon_bms_status) = status.clone();
        let _ = app.emit("falcon-bms-status-changed", status);
    }

    fn update_falcon_bms_status<F>(&self, app: &AppHandle, mutator: F)
    where
        F: FnOnce(&mut FalconBmsStatus),
    {
        let config = lock_or_recover(&self.falcon_bms_config).clone();
        let mut status = lock_or_recover(&self.falcon_bms_status).clone();
        mutator(&mut status);
        status.diagnostics = build_falcon_bms_diagnostics(&config, &status);
        *lock_or_recover(&self.falcon_bms_status) = status.clone();
        let _ = app.emit("falcon-bms-status-changed", status);
    }

    fn adapter_runtime_config(&self) -> AdapterRuntimeConfig {
        AdapterRuntimeConfig {
            dcsbios: lock_or_recover(&self.config).clone(),
            falcon_bms: lock_or_recover(&self.falcon_bms_config).clone(),
        }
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
        let dcs_aircraft = lock_or_recover(&self.status).aircraft_name.clone();
        let bms_aircraft = lock_or_recover(&self.falcon_bms_status)
            .aircraft_name
            .clone();
        let catalog = self.effective_adapter_catalog();
        let persisted = lock_or_recover(&self.adapter_mappings).clone();

        let mut active = Vec::new();
        for (adapter_id, aircraft_name) in
            [("dcs-bios", dcs_aircraft), ("falcon-bms", bms_aircraft)]
        {
            if let Some(profile) =
                catalog.find_profile_for_aircraft(adapter_id, aircraft_name.as_deref())
            {
                let custom = persisted
                    .iter()
                    .filter(|config| {
                        config.adapter_id == adapter_id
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
                    active.extend(custom);
                } else {
                    active.push(build_profile_adapter_mapping(adapter_id, profile));
                }
                continue;
            }

            active.extend(
                persisted
                    .iter()
                    .filter(|config| {
                        config.adapter_id == adapter_id
                            && config.aircraft_name.as_deref().is_none_or(|name| {
                                aircraft_name.as_deref().is_some_and(|current| {
                                    normalize_aircraft_name(name)
                                        == normalize_aircraft_name(current)
                                })
                            })
                    })
                    .cloned(),
            );
        }
        active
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
                    resolve_adapter_output_range(&catalog, config, mapping)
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

    fn dispatch_falcon_bms_osb_update(
        &self,
        app: &AppHandle,
        previous: Option<&[u8]>,
        current: &[u8],
    ) {
        let adapter_mappings = self.active_adapter_mappings();
        let catalog = self.effective_adapter_catalog();
        let assignments = lock_or_recover(&self.device_role_assignments).clone();
        for config in adapter_mappings
            .iter()
            .filter(|config| config.adapter_id == "falcon-bms")
        {
            for mapping in &config.output_mappings {
                if mapping.source_id != "control-output" && mapping.source_id != "memory-range" {
                    continue;
                }
                let Some((address, length)) =
                    resolve_adapter_output_range(&catalog, config, mapping)
                else {
                    self.push_log(
                        app,
                        "WARN",
                        "display",
                        format!(
                            "Ignoring Falcon BMS output mapping {}:{} because its reference output is unavailable.",
                            mapping.role_id, mapping.logical_control_id
                        ),
                    );
                    continue;
                };
                let Some(length) = length else {
                    continue;
                };
                let Some(current_slice) = falcon_bms::osb_virtual_slice(current, address, length)
                else {
                    continue;
                };
                let previous_slice =
                    previous.and_then(|data| falcon_bms::osb_virtual_slice(data, address, length));
                if previous_slice == Some(current_slice) {
                    continue;
                }

                let encoding = resolve_falcon_bms_output_encoding(&catalog, config, mapping);
                let mut data = heapless::Vec::new();
                if data.extend_from_slice(current_slice).is_err() {
                    self.push_log(
                        app,
                        "WARN",
                        "display",
                        format!(
                            "Falcon BMS output mapping {}:{} payload is too large.",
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
            self.persist_state(app, &persisted)?;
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

    fn take_and_join_listener_locked(&self) -> bool {
        let handle = lock_or_recover(&self.listener).take();
        if let Some(mut handle) = handle {
            handle.stop.store(true, Ordering::Relaxed);
            if let Some(join) = handle.join.take() {
                let _ = join.join();
            }
            true
        } else {
            false
        }
    }

    fn stop_listener_silently_locked(&self) {
        let _ = self.take_and_join_listener_locked();
    }

    fn stop_listener_locked(&self, app: &AppHandle) {
        if self.take_and_join_listener_locked() {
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

    fn prepare_listener_start_locked(&self, app: &AppHandle, config: &DcsBiosConnectionConfig) {
        self.set_status(
            app,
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
            Some(config),
        );
        self.push_log(
            app,
            "INFO",
            "dcsbios",
            format!(
                "Starting DCS-BIOS export listener: {} for exportHost {}.",
                export_binding_target_description(config),
                config.export_host
            ),
        );
    }

    fn spawn_listener_with_binding_locked(
        self: &Arc<Self>,
        app: AppHandle,
        binding: BoundExportSocket,
    ) {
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
    }

    fn restore_previous_export_listener_locked(
        self: &Arc<Self>,
        app: &AppHandle,
        previous: &DcsBiosConnectionConfig,
    ) -> Result<(), String> {
        match bind_export_socket(previous) {
            Ok(binding) => {
                self.prepare_listener_start_locked(app, previous);
                self.spawn_listener_with_binding_locked(app.clone(), binding);
                Ok(())
            }
            Err(error) => {
                let message = format!(
                    "Failed to restore DCS-BIOS export listener for {}:{}: {error}",
                    previous.export_host, previous.export_port
                );
                self.set_status(
                    app,
                    DcsBiosStatus {
                        connection_state: "error".to_string(),
                        last_seen_at: None,
                        last_packet_at: None,
                        packets_per_second: 0,
                        total_packets: 0,
                        aircraft_name: None,
                        error: Some(message.clone()),
                        diagnostics: Vec::new(),
                    },
                    Some(previous),
                );
                self.push_log(app, "ERROR", "dcsbios", message.clone());
                Err(message)
            }
        }
    }

    fn start_listener_locked(self: &Arc<Self>, app: AppHandle) -> Result<(), String> {
        self.stop_listener_locked(&app);

        let config = lock_or_recover(&self.config).clone();
        self.prepare_listener_start_locked(&app, &config);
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
        self.spawn_listener_with_binding_locked(app, binding);
        Ok(())
    }

    fn stop_falcon_bms_listener(&self, app: &AppHandle) {
        let _guard = lock_or_recover(&self.falcon_bms_lifecycle_lock);
        self.stop_falcon_bms_listener_locked(app);
    }

    fn stop_falcon_bms_listener_locked(&self, app: &AppHandle) {
        let handle = lock_or_recover(&self.falcon_bms_listener).take();
        if let Some(mut handle) = handle {
            handle.stop.store(true, Ordering::Relaxed);
            if let Some(join) = handle.join.take() {
                let _ = join.join();
            }
            self.push_log(
                app,
                "INFO",
                "falconbms",
                "Stopped Falcon BMS shared memory listener.",
            );
        }
        self.set_falcon_bms_status(app, FalconBmsStatus::default());
    }

    fn start_falcon_bms_listener(self: &Arc<Self>, app: AppHandle) -> Result<(), String> {
        let _guard = lock_or_recover(&self.falcon_bms_lifecycle_lock);
        self.stop_falcon_bms_listener_locked(&app);

        if !cfg!(windows) {
            let message = "Falcon BMS shared memory is only available on Windows.".to_string();
            self.set_falcon_bms_status(
                &app,
                FalconBmsStatus {
                    connection_state: "error".to_string(),
                    error: Some(message.clone()),
                    ..FalconBmsStatus::default()
                },
            );
            self.push_log(&app, "ERROR", "falconbms", message);
            return Ok(());
        }

        let config = lock_or_recover(&self.falcon_bms_config).clone();
        self.set_falcon_bms_status(
            &app,
            FalconBmsStatus {
                connection_state: "connecting".to_string(),
                ..FalconBmsStatus::default()
            },
        );
        self.push_log(
            &app,
            "INFO",
            "falconbms",
            format!(
                "Starting Falcon BMS shared memory listener (callbacks -> {}:{}).",
                config.callback_host.trim(),
                config.callback_port
            ),
        );

        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = stop.clone();
        let state = Arc::clone(self);
        let app_for_thread = app.clone();

        let join = thread::spawn(move || {
            let mut last_rate_tick = Instant::now();
            let mut reads_in_window = 0_u32;
            let mut previous_osb: Option<Vec<u8>> = None;
            let mut last_connected = false;
            let mut last_aircraft: Option<String> = None;

            while !stop_for_thread.load(Ordering::Relaxed) {
                match falcon_bms::read_shared_memory_snapshot() {
                    Some(snapshot) => {
                        reads_in_window = reads_in_window.saturating_add(1);
                        if !last_connected {
                            last_connected = true;
                            let flight_data_version = snapshot.flight_data_version.map_or_else(
                                || "unknown".to_string(),
                                |version| version.to_string(),
                            );
                            let flight_data2_version = snapshot.flight_data2_version.map_or_else(
                                || "unknown".to_string(),
                                |version| version.to_string(),
                            );
                            state.push_log(
                                &app_for_thread,
                                "INFO",
                                "falconbms",
                                format!(
                                    "Connected to Falcon BMS shared memory (FlightData v{flight_data_version}, FlightData2 v{flight_data2_version})."
                                ),
                            );
                        }
                        if snapshot.aircraft_name != last_aircraft {
                            if let Some(name) = &snapshot.aircraft_name {
                                state.push_log(
                                    &app_for_thread,
                                    "INFO",
                                    "falconbms",
                                    format!("Falcon BMS aircraft: {name}"),
                                );
                            }
                            last_aircraft = snapshot.aircraft_name.clone();
                        }

                        if let Some(osb_data) = snapshot.osb_data.as_deref() {
                            if previous_osb.as_deref() != Some(osb_data) {
                                state.dispatch_falcon_bms_osb_update(
                                    &app_for_thread,
                                    previous_osb.as_deref(),
                                    osb_data,
                                );
                                previous_osb = Some(osb_data.to_vec());
                            }
                        } else {
                            previous_osb = None;
                        }

                        let now = now_iso8601();
                        let active_lamps = falcon_bms::active_lamp_names(
                            snapshot.light_bits,
                            snapshot.light_bits2,
                            snapshot.light_bits3,
                        );
                        let flight_state =
                            falcon_bms::flight_state_label(snapshot.flying).to_string();
                        state.update_falcon_bms_status(&app_for_thread, |status| {
                            status.connection_state = "receiving".to_string();
                            status.last_seen_at = Some(now.clone());
                            status.last_update_at = Some(now);
                            status.error = None;
                            status.total_updates = status.total_updates.saturating_add(1);
                            status.aircraft_name = snapshot.aircraft_name.clone();
                            status.vehicle_acd = snapshot.vehicle_acd;
                            status.flight_state = Some(flight_state);
                            status.bms_version = snapshot.bms_version.clone();
                            status.key_file = snapshot.key_file.clone();
                            status.flight_data_version = snapshot.flight_data_version;
                            status.flight_data2_version = snapshot.flight_data2_version;
                            status.light_bits = snapshot.light_bits;
                            status.light_bits2 = snapshot.light_bits2;
                            status.light_bits3 = snapshot.light_bits3;
                            status.blink_bits = snapshot.blink_bits;
                            status.power_bits = snapshot.power_bits;
                            status.hsi_bits = snapshot.hsi_bits;
                            status.active_lamps = active_lamps;
                        });
                    }
                    None => {
                        previous_osb = None;
                        if last_connected {
                            last_connected = false;
                            last_aircraft = None;
                            state.push_log(
                                &app_for_thread,
                                "WARN",
                                "falconbms",
                                "Falcon BMS shared memory is unavailable; waiting for BMS.",
                            );
                            state.update_falcon_bms_status(&app_for_thread, |status| {
                                status.connection_state = "connecting".to_string();
                                status.clear_runtime_state();
                            });
                        }
                    }
                }

                if last_rate_tick.elapsed() >= Duration::from_secs(1) {
                    last_rate_tick = Instant::now();
                    let reads_per_second = reads_in_window;
                    reads_in_window = 0;
                    let receiving =
                        lock_or_recover(&state.falcon_bms_status).connection_state == "receiving";
                    if receiving {
                        state.update_falcon_bms_status(&app_for_thread, |status| {
                            status.updates_per_second = reads_per_second;
                        });
                    }
                }

                let sleep_started = Instant::now();
                while !stop_for_thread.load(Ordering::Relaxed)
                    && sleep_started.elapsed() < FALCON_BMS_POLL_INTERVAL
                {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        });

        *lock_or_recover(&self.falcon_bms_listener) = Some(ListenerHandle {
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
fn update_falcon_bms_config(
    app: AppHandle,
    state: State<'_, AppState>,
    config: FalconBmsConnectionConfig,
) -> Result<AppSnapshot, String> {
    update_falcon_bms_config_inner(&app, &state.inner, config)?;
    Ok(state.inner.snapshot())
}

fn update_falcon_bms_config_inner(
    app: &AppHandle,
    state: &Arc<RuntimeState>,
    config: FalconBmsConnectionConfig,
) -> Result<(), String> {
    validate_falcon_bms_config(&config)?;
    with_persistence_lock(|| {
        let mut persisted = state.persisted_state();
        persisted.falcon_bms_config = config.clone();
        state.persist_state(app, &persisted)?;
        *lock_or_recover(&state.falcon_bms_config) = config.clone();
        Ok(())
    })?;
    state.update_falcon_bms_status(app, |_| {});
    state.push_log(
        app,
        "INFO",
        "settings",
        format!(
            "Updated Falcon BMS config: callbacks -> {}:{}.",
            config.callback_host.trim(),
            config.callback_port
        ),
    );
    Ok(())
}

#[tauri::command]
fn start_falcon_bms(app: AppHandle, state: State<'_, AppState>) -> Result<AppSnapshot, String> {
    state.inner.start_falcon_bms_listener(app)?;
    Ok(state.inner.snapshot())
}

#[tauri::command]
fn stop_falcon_bms(app: AppHandle, state: State<'_, AppState>) -> AppSnapshot {
    state.inner.stop_falcon_bms_listener(&app);
    state.inner.snapshot()
}

fn send_falcon_bms_callback_inner(
    app: &AppHandle,
    state: &Arc<RuntimeState>,
    callback: String,
) -> Result<String, String> {
    let config = lock_or_recover(&state.falcon_bms_config).clone();
    let callback = callback.trim().to_string();
    send_falcon_bms_callback(&config, &callback)?;
    state.push_log(
        app,
        "SUCCESS",
        "falconbms",
        format!(
            "Sent Falcon BMS callback to {}:{}: {}",
            config.callback_host.trim(),
            config.callback_port,
            callback
        ),
    );
    Ok(callback)
}

#[tauri::command]
fn send_dcsbios_command(
    app: AppHandle,
    state: State<'_, AppState>,
    request: DcsBiosCommandRequest,
) -> Result<(), String> {
    send_dcsbios_command_inner(&app, &state.inner, request).map(|_| ())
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

    let config = state.adapter_runtime_config();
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
        state.persist_state(app, &persisted)?;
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

async fn refresh_devices(
    app: AppHandle,
    runtime: Arc<RuntimeState>,
) -> Result<Vec<ManagedDeviceSummary>, String> {
    {
        let stop_runtime = runtime.clone();
        let stop_app = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            stop_runtime.stop_endpoint_listeners(&stop_app)
        })
        .await
        .map_err(|error| format!("Failed to join endpoint stop task: {error}"))?;
    }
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
    {
        let restart_runtime = runtime.clone();
        let restart_app = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            restart_runtime.restart_endpoint_listeners(&restart_app)
        })
        .await
        .map_err(|error| format!("Failed to join endpoint restart task: {error}"))??;
    }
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
        state.persist_state(app, &persisted)?;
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
        state.persist_state(app, &persisted)?;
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
    order_profile_controls_for_role_slots(&mut profile);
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
        state.persist_state(app, &persisted)?;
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

fn check_persistence_not_blocked(blocked_reason: &Mutex<Option<String>>) -> Result<(), String> {
    if let Some(reason) = lock_or_recover(blocked_reason).clone() {
        return Err(format!(
            "Refusing to overwrite manager state because the existing file is protected: {reason}"
        ));
    }
    Ok(())
}

fn persist_state_with_guard(
    blocked_reason: &Mutex<Option<String>>,
    write: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    check_persistence_not_blocked(blocked_reason)?;
    write()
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
                    *lock_or_recover(&state.falcon_bms_config) =
                        manager_state.falcon_bms_config.clone();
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
                Err(error) => {
                    if error.preserve_existing_file {
                        state.block_persistence(error.message.clone());
                    }
                    state.push_log(&app_handle, "ERROR", "settings", error.message);
                }
            }

            if let Err(error) = state.start_listener(app_handle.clone()) {
                state.push_log(&app_handle, "ERROR", "dcsbios", error);
            }
            if let Err(error) = state.start_falcon_bms_listener(app_handle.clone()) {
                state.push_log(&app_handle, "ERROR", "falconbms", error);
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
            update_falcon_bms_config,
            start_falcon_bms,
            stop_falcon_bms,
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
    use hcp::{decode_set_packet, encode_set_packet};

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
            assert!(error.preserve_existing_file);
            assert!(
                error.message.contains("schemaVersion"),
                "unexpected error for {label}: {}",
                error.message
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), contents);
            assert!(!fs::read_dir(dir.path()).unwrap().any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".corrupt-")));
        }

        let non_object_path = dir.path().join("non-object.json");
        let non_object = "[]";
        fs::write(&non_object_path, non_object).unwrap();
        let error =
            load_manager_state_from_path(&non_object_path).expect_err("non-object must reject");
        assert!(error.preserve_existing_file);
        assert_eq!(fs::read_to_string(&non_object_path).unwrap(), non_object);
    }

    #[test]
    fn load_manager_state_backs_up_corrupt_json_and_reports_path() {
        let dir = TempTestDir::new("corrupt-backup");
        let path = dir.path().join(SETTINGS_FILE_NAME);
        let corrupt = "{ this is not valid json";
        fs::write(&path, corrupt).unwrap();

        let error = load_manager_state_from_path(&path).expect_err("corrupt state must fail");
        assert!(!error.preserve_existing_file);
        assert!(
            error.message.contains(&path.display().to_string()),
            "{}",
            error.message
        );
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
    fn corrupt_manager_state_backups_do_not_collide_within_same_millisecond() {
        let dir = TempTestDir::new("corrupt-backup-repeat");
        let path = dir.path().join(SETTINGS_FILE_NAME);
        assert_ne!(
            corrupt_state_backup_path(&path),
            corrupt_state_backup_path(&path)
        );
        for round in 0..2 {
            let corrupt = format!("{{ corrupt {round}");
            fs::write(&path, &corrupt).unwrap();
            let error = load_manager_state_from_path(&path).expect_err("corrupt state must fail");
            assert!(!error.preserve_existing_file);
        }
        let mut backups = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|entry| {
                let name = entry.file_name().unwrap().to_string_lossy();
                name.contains(".corrupt-") && name.ends_with(".bak")
            })
            .collect::<Vec<_>>();
        backups.sort();
        assert_eq!(backups.len(), 2);
        let mut contents = backups
            .iter()
            .map(|path| fs::read_to_string(path).unwrap())
            .collect::<Vec<_>>();
        contents.sort();
        assert_eq!(contents, vec!["{ corrupt 0", "{ corrupt 1"]);
    }

    #[test]
    fn future_schema_load_preserves_file_and_blocks_subsequent_saves() {
        let dir = TempTestDir::new("future-schema-blocked");
        let path = dir.path().join(SETTINGS_FILE_NAME);
        let contents = r#"{"schemaVersion":3,"deviceEndpoints":[]}"#;
        fs::write(&path, contents).unwrap();

        let error = load_manager_state_from_path(&path).expect_err("future schema must fail");
        assert!(error.preserve_existing_file);
        assert!(error.message.contains("schemaVersion"), "{}", error.message);

        let state = RuntimeState::new();
        state.block_persistence(error.message.clone());
        let save_error = persist_state_with_guard(&state.persistence_blocked_reason, || {
            persist_manager_state_to_path(&path, &PersistedManagerState::default())
        })
        .expect_err("blocked state must refuse writes");
        assert!(save_error.contains("Refusing to overwrite"), "{save_error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), contents);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn atomic_write_failure_removes_temp_file_and_preserves_destination() {
        let dir = TempTestDir::new("atomic-write-failure");
        let destination = dir.path().join("occupied");
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("marker"), "keep").unwrap();

        let error = atomic_write_manager_state(&destination, b"{}")
            .expect_err("renaming a file over a directory must fail");
        assert!(error.contains("Failed to replace manager state"), "{error}");
        assert!(destination.is_dir());
        assert_eq!(
            fs::read_to_string(destination.join("marker")).unwrap(),
            "keep"
        );
        let entries = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect::<Vec<_>>();
        assert_eq!(entries, vec!["occupied".to_string()]);
        assert!(!entries.iter().any(|name| name.ends_with(".tmp")));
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
    fn decode_device_hello_accepts_legacy_v1_and_rejects_unsupported_versions() {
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

        let legacy_hello = hcp::DeviceHello {
            protocol_version: 1,
            ..hello.clone()
        };
        let legacy = encode_set_packet_compat(
            &AppPacketKind::DeviceHello(legacy_hello),
            HcpWireFormat::LegacyV1,
        )
        .expect("encode legacy DeviceHello");
        let probed = decode_device_hello(legacy.as_slice(), Some(2), 2)
            .expect("legacy version")
            .expect("legacy DeviceHello");
        assert_eq!(probed.protocol_version, 1);

        let mut v1_payload = encoded;
        v1_payload[12] = 1;
        let error = decode_device_hello(v1_payload.as_slice(), Some(2), 2)
            .expect_err("v2 envelope with v1 payload version must be rejected");
        assert!(
            error.contains("Unsupported HCP protocol version 1"),
            "{error}"
        );

        let error = decode_device_hello(&[0x7F, 0x00], Some(2), 2)
            .expect_err("unknown HCP version must be rejected");
        assert!(
            error.contains("Unsupported HCP protocol version 127"),
            "{error}"
        );

        assert_eq!(
            decode_device_hello(&[hcp::APP_PROTOCOL_VERSION, 0xFF], Some(2), 2),
            Ok(None)
        );
    }

    #[test]
    fn record_imcp_frame_decodes_legacy_hcp_v1_packets() {
        let state = RuntimeState::new();
        let hello = AppPacketKind::DeviceHello(hcp::DeviceHello {
            device_id: 1,
            device_kind: DeviceKind::UpperPanelDdi,
            protocol_version: 1,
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
        let payload = encode_set_packet_compat(&hello, HcpWireFormat::LegacyV1)
            .expect("encode legacy")
            .to_vec();
        let payload = heapless::Vec::from_slice(&payload).unwrap();
        let frame = Frame::new(Address::Unicast(2), 1, FramePayload::Set(payload));
        state.record_imcp_frame("endpoint-a", "rx", &frame);

        let entries = state.imcp_frame_trace.lock().unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].hcp.is_some());
        assert!(entries[0].decode_error.is_none());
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
        value.as_object_mut().unwrap().remove("falconBmsConfig");
        let (loaded, migrated) = normalize_manager_state_json(&value.to_string()).unwrap();
        assert!(!migrated);
        assert_eq!(loaded.mcp_config, McpConfig::default());
        assert_eq!(
            loaded.falcon_bms_config,
            FalconBmsConnectionConfig::default()
        );
    }

    #[test]
    fn shared_persisted_state_round_trips_current_settings() {
        let state = RuntimeState::new();
        *state.mcp_config.lock().unwrap() = McpConfig {
            enabled: true,
            port: 9876,
        };
        *state.falcon_bms_config.lock().unwrap() = FalconBmsConnectionConfig {
            callback_host: "192.168.1.50".to_string(),
            callback_port: 9028,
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

        let connecting_status = DcsBiosStatus {
            connection_state: "connecting".to_string(),
            ..status
        };
        let connecting_diagnostics = build_diagnostics(&config, &connecting_status);
        assert!(
            connecting_diagnostics[0].contains("joining multicast group 239.255.50.10"),
            "{}",
            connecting_diagnostics[0]
        );
        assert!(
            !connecting_diagnostics[0].contains("joined"),
            "{}",
            connecting_diagnostics[0]
        );
    }

    #[test]
    fn validate_dcsbios_host_rejects_ipv6_and_invalid_dotted_quads() {
        for host in ["::1", "[::1]", "999.999.999.999", "127.0.0.1.5"] {
            let error = validate_dcsbios_host("commandHost", host)
                .expect_err("invalid host must be rejected");
            assert!(error.contains("commandHost"), "{host}: {error}");
        }
        for host in ["localhost", "127.0.0.1", "239.255.50.10", "dcs-1.local"] {
            assert!(validate_dcsbios_host("commandHost", host).is_ok(), "{host}");
        }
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
    fn prebind_failure_preserves_existing_dcsbios_config_and_listener() {
        let blocker = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("occupy UDP port");
        let occupied_port = blocker.local_addr().expect("local addr").port();
        let previous = DcsBiosConnectionConfig {
            export_host: "127.0.0.1".to_string(),
            export_port: 5010,
            ..DcsBiosConnectionConfig::default()
        };
        let next = DcsBiosConnectionConfig {
            export_port: occupied_port,
            ..previous.clone()
        };
        let state = RuntimeState::new();
        *lock_or_recover(&state.config) = previous.clone();
        *lock_or_recover(&state.listener) = Some(ListenerHandle {
            stop: Arc::new(AtomicBool::new(false)),
            join: None,
        });

        let error = prepare_export_listener_rebind(&state, &next)
            .expect_err("pre-bind on an occupied port must fail");
        assert!(error.contains("Failed to rebind"), "{error}");
        assert_eq!(*lock_or_recover(&state.config), previous);
        assert!(lock_or_recover(&state.listener).is_some());

        let command_only = DcsBiosConnectionConfig {
            command_port: 7779,
            ..previous.clone()
        };
        assert!(prepare_export_listener_rebind(&state, &command_only)
            .expect("command-only changes must not rebind")
            .is_none());
        assert_eq!(*lock_or_recover(&state.config), previous);
        drop(blocker);
    }

    #[test]
    fn same_port_export_host_rebind_succeeds_after_closing_previous_socket() {
        let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("reserve UDP port");
        let port = probe.local_addr().expect("local addr").port();
        drop(probe);
        let previous = DcsBiosConnectionConfig {
            export_host: "127.0.0.1".to_string(),
            export_port: port,
            ..DcsBiosConnectionConfig::default()
        };
        let multicast = DcsBiosConnectionConfig {
            export_host: "239.255.50.10".to_string(),
            ..previous.clone()
        };
        let active = bind_export_socket(&previous).expect("bind active socket");
        let restore_called = Arc::new(AtomicBool::new(false));
        let restore_called_for_closure = restore_called.clone();
        let (binding, ()) = rebind_export_socket_same_port(
            &previous,
            &multicast,
            move || drop(active),
            || Ok(()),
            move |_| {
                restore_called_for_closure.store(true, Ordering::Relaxed);
                Ok(())
            },
        )
        .expect("same-port unicast to multicast switch must succeed");
        assert!(!restore_called.load(Ordering::Relaxed));
        assert_eq!(binding.bind_addr.port(), port);
        assert_eq!(
            binding.multicast_group,
            Some("239.255.50.10".parse::<Ipv4Addr>().unwrap())
        );

        let second_multicast = DcsBiosConnectionConfig {
            export_host: "239.255.50.11".to_string(),
            ..multicast.clone()
        };
        let (binding, ()) = rebind_export_socket_same_port(
            &multicast,
            &second_multicast,
            move || drop(binding),
            || Ok(()),
            |_| Err("previous listener must not be restored on success".to_string()),
        )
        .expect("same-port multicast group switch must succeed");
        assert_eq!(
            binding.multicast_group,
            Some("239.255.50.11".parse::<Ipv4Addr>().unwrap())
        );
        assert_eq!(binding.bind_addr.port(), port);
    }

    #[test]
    fn same_port_rebind_bind_failure_restores_previous_config_and_listener() {
        let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("reserve UDP port");
        let port = probe.local_addr().expect("local addr").port();
        drop(probe);
        let previous = DcsBiosConnectionConfig {
            export_host: "127.0.0.1".to_string(),
            export_port: port,
            ..DcsBiosConnectionConfig::default()
        };
        let next = DcsBiosConnectionConfig {
            export_host: "239.255.50.10".to_string(),
            ..previous.clone()
        };
        let state = Arc::new(RuntimeState::new());
        *lock_or_recover(&state.config) = previous.clone();
        let active = bind_export_socket(&previous).expect("bind active socket");
        let blocker_slot = Arc::new(Mutex::new(None));
        let restore_slot = Arc::new(Mutex::new(None));
        let blocker_for_stop = blocker_slot.clone();
        let blocker_for_restore = blocker_slot.clone();
        let restore_slot_for_closure = restore_slot.clone();
        let persist_called = Arc::new(AtomicBool::new(false));
        let persist_called_for_closure = persist_called.clone();
        let state_for_persist = state.clone();
        let next_for_persist = next.clone();

        let result: Result<(BoundExportSocket, ()), String> = rebind_export_socket_same_port(
            &previous,
            &next,
            move || {
                drop(active);
                *lock_or_recover(&blocker_for_stop) =
                    Some(UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).expect("block port"));
            },
            move || {
                persist_called_for_closure.store(true, Ordering::Relaxed);
                *lock_or_recover(&state_for_persist.config) = next_for_persist.clone();
                Ok(())
            },
            move |previous_config| {
                *lock_or_recover(&blocker_for_restore) = None;
                let restored = bind_export_socket(previous_config)?;
                *lock_or_recover(&restore_slot_for_closure) = Some(restored);
                Ok(())
            },
        );
        let error = result.expect_err("new bind failure must restore old config");
        assert!(error.contains("Failed to rebind"), "{error}");
        assert!(!persist_called.load(Ordering::Relaxed));
        assert_eq!(*lock_or_recover(&state.config), previous);
        let restored = lock_or_recover(&restore_slot);
        assert_eq!(
            restored.as_ref().map(|binding| binding.bind_addr.port()),
            Some(port)
        );
    }

    #[test]
    fn same_port_rebind_persistence_failure_restores_previous_config_and_listener() {
        let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("reserve UDP port");
        let port = probe.local_addr().expect("local addr").port();
        drop(probe);
        let previous = DcsBiosConnectionConfig {
            export_host: "127.0.0.1".to_string(),
            export_port: port,
            ..DcsBiosConnectionConfig::default()
        };
        let next = DcsBiosConnectionConfig {
            export_host: "239.255.50.10".to_string(),
            ..previous.clone()
        };
        let state = RuntimeState::new();
        *lock_or_recover(&state.config) = previous.clone();
        let active = bind_export_socket(&previous).expect("bind active socket");
        let restore_slot = Arc::new(Mutex::new(None));
        let restore_slot_for_closure = restore_slot.clone();

        let result: Result<(BoundExportSocket, ()), String> = rebind_export_socket_same_port(
            &previous,
            &next,
            move || drop(active),
            || Err("disk full".to_string()),
            move |previous_config| {
                let restored = bind_export_socket(previous_config)?;
                *lock_or_recover(&restore_slot_for_closure) = Some(restored);
                Ok(())
            },
        );
        let error = result.expect_err("persistence failure must roll back");
        assert!(error.contains("disk full"), "{error}");
        assert_eq!(*lock_or_recover(&state.config), previous);
        let restored = lock_or_recover(&restore_slot);
        assert_eq!(
            restored.as_ref().map(|binding| binding.bind_addr.port()),
            Some(port)
        );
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
        let mut parser = CompatFrameParser::new();
        let mut requests_seen = 0;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut hello_sent = false;
        let mut response_format = None;

        while Instant::now() < deadline {
            let bytes_read = match master.read(&mut serial_buffer) {
                Ok(bytes_read) if bytes_read > 0 => bytes_read,
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => continue,
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => continue,
                Err(error) => panic!("failed to read PTY master: {error}"),
            };

            for parsed in parser.feed(&serial_buffer[..bytes_read]) {
                let (frame_format, frame) = parsed.expect("manager request should decode");
                let (hcp_format, kind) = match frame.payload() {
                    FramePayload::Set(payload) => {
                        decode_set_packet_compat(payload.as_slice()).expect("manager request HCP")
                    }
                    _ => continue,
                };
                let is_request = matches!(
                    kind,
                    AppPacketKind::ControlEvent(ControlEvent {
                        control_id: CONTROL_ID_REQUEST_DEVICE_HELLO,
                        event: ControlValue::RequestDeviceHello,
                        ..
                    })
                );
                if !is_request {
                    continue;
                }

                requests_seen += 1;
                if requests_seen == 1 {
                    assert_eq!(frame_format, ImcpWireFormat::Modern);
                    assert_eq!(hcp_format, HcpWireFormat::CurrentV2);
                    continue;
                }
                assert_eq!(frame_format, ImcpWireFormat::Legacy);
                assert_eq!(hcp_format, HcpWireFormat::LegacyV1);

                let hello = encode_set_packet_compat(
                    &AppPacketKind::DeviceHello(hcp::DeviceHello {
                        device_id: 0x0059,
                        device_kind: DeviceKind::UpperPanelDdi,
                        protocol_version: 1,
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
                    }),
                    HcpWireFormat::LegacyV1,
                )
                .expect("DeviceHello should encode");
                let hello_frame = new_frame(
                    Address::Unicast(IMCP_MASTER_ADDRESS),
                    0x02,
                    FramePayload::Set(hello),
                );
                let encoded = crate::imcp_compat::encode_frame(&hello_frame, frame_format)
                    .expect("DeviceHello should encode for the probed format");
                master
                    .write_all(&encoded)
                    .expect("DeviceHello should cross PTY");
                response_format = Some(frame_format);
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
            .expect("legacy fallback request should succeed");
        assert!(hello_sent, "manager should send a second request");
        assert_eq!(probe.root.device_id, "0000000000000059");
        assert_eq!(probe.root.protocol_version, 1);
        assert_eq!(
            probe.wire_format,
            response_format.expect("legacy response format")
        );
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
            _config: &AdapterRuntimeConfig,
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
        let state = RuntimeState::new();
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
                    &state.adapter_runtime_config(),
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
    fn falcon_bms_profile_maps_ddi_button_slots_to_osb_callbacks() {
        let catalog = AdapterCatalog::builtin();
        let profile = catalog
            .adapters
            .iter()
            .find(|adapter| adapter.adapter_id == "falcon-bms")
            .and_then(|adapter| adapter.profiles.first())
            .expect("falcon-bms F-16C profile")
            .clone();
        let mapping = build_profile_adapter_mapping("falcon-bms", &profile);

        assert_eq!(mapping.mappings.len(), 40);
        let left_expected = [
            "SimCBEOSB_16L",
            "SimCBEOSB_17L",
            "SimCBEOSB_18L",
            "SimCBEOSB_19L",
            "SimCBEOSB_20L",
            "SimCBEOSB_1L",
            "SimCBEOSB_2L",
            "SimCBEOSB_3L",
            "SimCBEOSB_4L",
            "SimCBEOSB_5L",
            "SimCBEOSB_6L",
            "SimCBEOSB_7L",
            "SimCBEOSB_8L",
            "SimCBEOSB_9L",
            "SimCBEOSB_10L",
            "SimCBEOSB_11L",
            "SimCBEOSB_12L",
            "SimCBEOSB_13L",
            "SimCBEOSB_14L",
            "SimCBEOSB_15L",
        ];
        for (index, expected) in left_expected.iter().enumerate() {
            assert_eq!(
                mapping.mappings[index].logical_control_id,
                format!("button-{index}")
            );
            assert_eq!(
                mapping.mappings[index]
                    .action
                    .parameters
                    .get("identifier")
                    .map(String::as_str),
                Some(*expected)
            );
        }
        assert_eq!(
            mapping.mappings[20].logical_control_id,
            "button-0".to_string()
        );
        assert_eq!(
            mapping.mappings[20]
                .action
                .parameters
                .get("identifier")
                .map(String::as_str),
            Some("SimCBEOSB_16R")
        );
        assert_eq!(
            mapping.mappings[25].logical_control_id,
            "button-5".to_string()
        );
        assert_eq!(
            mapping.mappings[25]
                .action
                .parameters
                .get("identifier")
                .map(String::as_str),
            Some("SimCBEOSB_1R")
        );
        assert_eq!(
            mapping.mappings[39]
                .action
                .parameters
                .get("identifier")
                .map(String::as_str),
            Some("SimCBEOSB_15R")
        );
        assert_eq!(mapping.mappings[0].event_kind, EventKind::ButtonPushed);
        assert_eq!(mapping.mappings[0].action.action_id, "control-command");

        let action = &mapping.mappings[5].action;
        assert_eq!(
            encode_falcon_bms_action_callback(action).expect("callback"),
            "SimCBEOSB_1L"
        );
    }

    #[test]
    fn falcon_bms_callback_rejects_invalid_names() {
        assert!(validate_falcon_bms_callback_name("SimCBEOSB_1L").is_ok());
        assert!(validate_falcon_bms_callback_name("  ").is_err());
        assert!(validate_falcon_bms_callback_name("SimDropFlare\n").is_err());
        assert!(validate_falcon_bms_callback_name("Sim Drop Flare").is_err());
        assert!(validate_falcon_bms_callback_name(&"A".repeat(129)).is_err());
        assert!(encode_falcon_bms_action_callback(&AdapterActionConfig {
            action_id: "unknown".to_string(),
            parameters: HashMap::new(),
        })
        .is_err());
    }

    #[test]
    fn falcon_bms_callback_sends_udp_datagram() {
        let receiver = UdpSocket::bind("127.0.0.1:0").expect("bind receiver");
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set read timeout");
        let port = receiver.local_addr().expect("receiver addr").port();
        let config = FalconBmsConnectionConfig {
            callback_host: "127.0.0.1".to_string(),
            callback_port: port,
        };

        send_falcon_bms_callback(&config, "SimCBEOSB_1L").expect("send callback");

        let mut buffer = [0_u8; 64];
        let (size, _) = receiver.recv_from(&mut buffer).expect("receive callback");
        assert_eq!(&buffer[..size], b"SimCBEOSB_1L\n");
    }

    #[test]
    fn active_adapter_mappings_include_falcon_bms_profile_when_aircraft_detected() {
        let state = RuntimeState::new();
        state.falcon_bms_status.lock().unwrap().aircraft_name = Some("F-16C-50".to_string());

        let mappings = state.active_adapter_mappings();
        let bms = mappings
            .iter()
            .find(|mapping| mapping.adapter_id == "falcon-bms")
            .expect("falcon-bms automatic mapping");
        assert_eq!(bms.profile_id, "F-16C_50");
        assert_eq!(bms.mappings.len(), 40);
        assert_eq!(
            bms.mappings[0]
                .action
                .parameters
                .get("identifier")
                .map(String::as_str),
            Some("SimCBEOSB_16L")
        );
        assert_eq!(
            bms.mappings[5]
                .action
                .parameters
                .get("identifier")
                .map(String::as_str),
            Some("SimCBEOSB_1L")
        );
        assert_eq!(
            bms.mappings[25]
                .action
                .parameters
                .get("identifier")
                .map(String::as_str),
            Some("SimCBEOSB_1R")
        );
        assert!(mappings
            .iter()
            .all(|mapping| mapping.adapter_id != "dcs-bios"));

        state.falcon_bms_status.lock().unwrap().aircraft_name = Some("F-15C".to_string());
        assert!(state
            .active_adapter_mappings()
            .iter()
            .all(|mapping| mapping.adapter_id != "falcon-bms"));
    }

    #[test]
    fn falcon_bms_status_diagnostics_name_callback_endpoint() {
        let config = FalconBmsConnectionConfig {
            callback_host: "127.0.0.1".to_string(),
            callback_port: 9027,
        };
        let status = FalconBmsStatus {
            connection_state: "receiving".to_string(),
            aircraft_name: Some("F-16C-50".to_string()),
            flight_data_version: Some(118),
            flight_data2_version: Some(22),
            ..FalconBmsStatus::default()
        };
        let diagnostics = build_falcon_bms_diagnostics(&config, &status);
        assert!(diagnostics
            .iter()
            .any(|line| line.contains("127.0.0.1:9027")));
        assert!(diagnostics.iter().any(|line| line.contains("F-16C-50")));
        assert!(diagnostics
            .iter()
            .any(|line| line.contains("FlightData v118")));

        let connecting = FalconBmsStatus {
            connection_state: "connecting".to_string(),
            ..FalconBmsStatus::default()
        };
        assert!(build_falcon_bms_diagnostics(&config, &connecting)
            .iter()
            .any(|line| line.contains("Waiting for Falcon BMS shared memory")));
    }

    #[test]
    fn built_in_profile_generates_logical_button_actions_in_ddi_role_slot_order() {
        let catalog = AdapterCatalog::builtin();
        let profile = catalog.adapters[0].profiles[0].clone();
        let mapping = build_profile_adapter_mapping("dcs-bios", &profile);

        assert_eq!(mapping.mappings.len(), 40);
        assert_eq!(
            mapping.mappings[0]
                .action
                .parameters
                .get("referenceControl")
                .map(String::as_str),
            Some("MFD_L_16")
        );
        assert_eq!(
            mapping.mappings[5]
                .action
                .parameters
                .get("referenceControl")
                .map(String::as_str),
            Some("MFD_L_1")
        );
        assert_eq!(
            mapping.mappings[6]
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
            Some("MFD_R_16")
        );
        assert_eq!(
            mapping.mappings[25]
                .action
                .parameters
                .get("referenceControl")
                .map(String::as_str),
            Some("MFD_R_1")
        );
        assert_eq!(mapping.mappings[5].event_kind, EventKind::ButtonPushed);
        assert_eq!(mapping.mappings[5].action.action_id, "control-pulse");
        assert_eq!(
            mapping.mappings[5]
                .action
                .parameters
                .get("argument")
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(
            mapping.mappings[5]
                .action
                .parameters
                .get("releaseArgument")
                .map(String::as_str),
            Some("0")
        );

        let fa18_profile = catalog.adapters[0].profiles[1].clone();
        let fa18_mapping = build_profile_adapter_mapping("dcs-bios", &fa18_profile);
        assert_eq!(
            fa18_mapping.mappings[0]
                .action
                .parameters
                .get("referenceControl")
                .map(String::as_str),
            Some("LEFT_DDI_PB_01")
        );
        assert_eq!(
            fa18_mapping.mappings[20]
                .action
                .parameters
                .get("referenceControl")
                .map(String::as_str),
            Some("RIGHT_DDI_PB_01")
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
    fn adapter_output_mapping_resolves_address_from_adapter_identity() {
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
            resolve_adapter_output_range(&catalog, &config, &mapping),
            Some((17_502, Some(2)))
        );

        let bms_config = AdapterMappingConfig {
            adapter_id: "falcon-bms".to_string(),
            profile_id: "F-16C_50".to_string(),
            aircraft_name: None,
            profile_label: None,
            mappings: Vec::new(),
            output_mappings: Vec::new(),
        };
        let bms_mapping = AdapterOutputMapping {
            role_id: "left-ddi".to_string(),
            logical_control_id: "button-0".to_string(),
            source_id: "control-output".to_string(),
            parameters: HashMap::from([
                ("referenceProfile".to_string(), "F-16C_50".to_string()),
                ("referenceControl".to_string(), "SimCBEOSB_1L".to_string()),
                (
                    "referenceOutput".to_string(),
                    "SimCBEOSB_1L_line1".to_string(),
                ),
            ]),
        };
        assert_eq!(
            resolve_adapter_output_range(&catalog, &bms_config, &bms_mapping),
            Some((0x1000, Some(8)))
        );
        assert_eq!(
            resolve_falcon_bms_output_encoding(&catalog, &bms_config, &bms_mapping),
            ByteEncoding::Utf8Text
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
