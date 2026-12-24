use super::*;

pub(crate) const DEFAULT_EXPORT_HOST: &str = "239.255.50.10";

pub(crate) const DEFAULT_EXPORT_PORT: u16 = 5010;

pub(crate) const DEFAULT_COMMAND_HOST: &str = "127.0.0.1";

pub(crate) const DEFAULT_COMMAND_PORT: u16 = 7778;

pub(crate) const DCS_BIOS_AIRCRAFT_NAME_ADDRESS: u16 = 0;

pub(crate) const DCS_BIOS_AIRCRAFT_NAME_LENGTH: usize = 24;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum CommandTransport {
    Udp,
    Tcp,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DcsBiosConnectionConfig {
    pub(crate) export_host: String,
    pub(crate) export_port: u16,
    pub(crate) command_host: String,
    pub(crate) command_port: u16,
    pub(crate) command_transport: CommandTransport,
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
pub(crate) struct DcsBiosStatus {
    pub(crate) connection_state: String,
    pub(crate) last_seen_at: Option<String>,
    pub(crate) last_packet_at: Option<String>,
    pub(crate) packets_per_second: u32,
    pub(crate) total_packets: u64,
    pub(crate) aircraft_name: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) diagnostics: Vec<String>,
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

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DcsBiosCommandRequest {
    pub(crate) raw_command: Option<String>,
    pub(crate) control_id: Option<String>,
    pub(crate) argument: Option<String>,
}

pub(crate) const DCS_BIOS_ADDRESS_SPACE_BYTES: usize = 1 << 16;

pub(crate) const DCS_BIOS_RECEIVED_WORDS: usize = DCS_BIOS_ADDRESS_SPACE_BYTES / 64;

pub(crate) struct DcsBiosMemoryStore {
    pub(crate) map: VecMemoryMap,
    pub(crate) received: Box<[u64; DCS_BIOS_RECEIVED_WORDS]>,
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
    pub(crate) fn write_update(&mut self, update: &DcsBiosMemoryUpdate) -> Result<(), String> {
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

    pub(crate) fn mark_received(&mut self, range: std::ops::RangeInclusive<u16>) {
        for address in range {
            let index = address as usize;
            let word = index / 64;
            let bit = index % 64;
            self.received[word] |= 1u64 << bit;
        }
    }

    pub(crate) fn range_fully_received(&self, range: std::ops::RangeInclusive<u16>) -> bool {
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

    pub(crate) fn read_received(&self, range: std::ops::RangeInclusive<u16>) -> Option<&[u8]> {
        if !self.range_fully_received(range.clone()) {
            return None;
        }
        self.map.read(range)
    }
}

pub(crate) struct DcsBiosAdapter;

impl InputAdapter for DcsBiosAdapter {
    fn dispatch_input(
        &self,
        config: &AdapterRuntimeConfig,
        action: &AdapterActionConfig,
        event: &LogicalInputEvent,
    ) -> Result<(), String> {
        let payload = encode_dcsbios_action_payload(action, event)?;
        send_command_to_dcsbios(&config.dcsbios, &payload)
    }
}

pub(crate) fn encode_dcsbios_action_payload(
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

pub(crate) fn validate_dcsbios_config(config: &DcsBiosConnectionConfig) -> Result<(), String> {
    validate_dcsbios_host("exportHost", &config.export_host)?;
    validate_dcsbios_host("commandHost", &config.command_host)?;
    if config.export_port == 0 || config.command_port == 0 {
        return Err("DCS-BIOS port must be 1..65535.".to_string());
    }
    Ok(())
}

pub(crate) fn validate_dcsbios_host(field: &str, host: &str) -> Result<(), String> {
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
    let all_numeric_labels = !hostname.is_empty()
        && hostname
            .split('.')
            .all(|label| !label.is_empty() && label.bytes().all(|byte| byte.is_ascii_digit()));
    if all_numeric_labels {
        return Err(format!(
            "DCS-BIOS {field} must be a valid IPv4 address or host name."
        ));
    }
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

pub(crate) fn export_listener_needs_rebind(
    listener_active: bool,
    previous: &DcsBiosConnectionConfig,
    next: &DcsBiosConnectionConfig,
) -> bool {
    listener_active
        && (previous.export_host != next.export_host || previous.export_port != next.export_port)
}

pub(crate) fn prepare_export_listener_rebind(
    state: &RuntimeState,
    config: &DcsBiosConnectionConfig,
) -> Result<Option<BoundExportSocket>, String> {
    let listener_active = lock_or_recover(&state.listener).is_some();
    let previous = lock_or_recover(&state.config).clone();
    if !export_listener_needs_rebind(listener_active, &previous, config)
        || previous.export_port == config.export_port
    {
        return Ok(None);
    }
    bind_export_socket(config)
        .map(Some)
        .map_err(|error| format!("Failed to rebind DCS-BIOS export listener: {error}"))
}

fn restore_after_failed_rebind<T>(
    previous: &DcsBiosConnectionConfig,
    original_error: String,
    restore_previous: impl FnOnce(&DcsBiosConnectionConfig) -> Result<(), String>,
) -> Result<T, String> {
    match restore_previous(previous) {
        Ok(()) => Err(original_error),
        Err(restore_error) => Err(format!(
            "{original_error} Failed to restore previous DCS-BIOS export listener: {restore_error}"
        )),
    }
}

pub(crate) fn rebind_export_socket_same_port<T>(
    previous: &DcsBiosConnectionConfig,
    next: &DcsBiosConnectionConfig,
    stop_existing: impl FnOnce(),
    persist_and_commit: impl FnOnce() -> Result<T, String>,
    restore_previous: impl FnOnce(&DcsBiosConnectionConfig) -> Result<(), String>,
) -> Result<(BoundExportSocket, T), String> {
    stop_existing();
    let binding = match bind_export_socket(next) {
        Ok(binding) => binding,
        Err(error) => {
            return restore_after_failed_rebind(
                previous,
                format!("Failed to rebind DCS-BIOS export listener: {error}"),
                restore_previous,
            );
        }
    };
    match persist_and_commit() {
        Ok(value) => Ok((binding, value)),
        Err(error) => {
            drop(binding);
            restore_after_failed_rebind(previous, error, restore_previous)
        }
    }
}

pub(crate) fn update_dcsbios_config_inner(
    app: &AppHandle,
    state: &Arc<RuntimeState>,
    config: DcsBiosConnectionConfig,
) -> Result<(), String> {
    validate_dcsbios_config(&config)?;
    let rebound = {
        let _lifecycle_guard = lock_or_recover(&state.dcsbios_lifecycle_lock);
        let listener_active = lock_or_recover(&state.listener).is_some();
        let previous = lock_or_recover(&state.config).clone();
        let needs_rebind = export_listener_needs_rebind(listener_active, &previous, &config);
        if needs_rebind && previous.export_port == config.export_port {
            state.ensure_persistence_allowed()?;
            let (binding, ()) = rebind_export_socket_same_port(
                &previous,
                &config,
                || state.stop_listener_silently_locked(),
                || {
                    with_persistence_lock(|| {
                        let mut persisted = state.persisted_state();
                        persisted.dcsbios_config = config.clone();
                        state.persist_state(app, &persisted)?;
                        *lock_or_recover(&state.config) = config.clone();
                        Ok(())
                    })
                },
                |previous| state.restore_previous_export_listener_locked(app, previous),
            )?;
            state.prepare_listener_start_locked(app, &config);
            state.spawn_listener_with_binding_locked(app.clone(), binding);
            true
        } else {
            let binding = prepare_export_listener_rebind(state, &config)?;
            with_persistence_lock(|| {
                let mut persisted = state.persisted_state();
                persisted.dcsbios_config = config.clone();
                state.persist_state(app, &persisted)?;
                *lock_or_recover(&state.config) = config.clone();
                Ok(())
            })?;
            if let Some(binding) = binding {
                state.stop_listener_silently_locked();
                state.prepare_listener_start_locked(app, &config);
                state.spawn_listener_with_binding_locked(app.clone(), binding);
                true
            } else {
                false
            }
        }
    };
    state.restart_endpoint_listeners(app)?;
    if !rebound {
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

pub(crate) fn send_dcsbios_command_inner(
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

#[derive(Debug)]
pub(crate) struct BoundExportSocket {
    pub(crate) socket: UdpSocket,
    pub(crate) bind_addr: SocketAddr,
    pub(crate) multicast_group: Option<Ipv4Addr>,
}

impl BoundExportSocket {
    pub(crate) fn description(&self) -> String {
        describe_export_binding(self.bind_addr, self.multicast_group)
    }
}

pub(crate) fn describe_export_binding(
    bind_addr: SocketAddr,
    multicast_group: Option<Ipv4Addr>,
) -> String {
    match multicast_group {
        Some(group) => format!("UDP {bind_addr} (multicast group {group} joined)"),
        None => format!("UDP {bind_addr} (unicast listener)"),
    }
}

fn describe_pending_export_binding(
    bind_addr: SocketAddr,
    multicast_group: Option<Ipv4Addr>,
) -> String {
    match multicast_group {
        Some(group) => format!("UDP {bind_addr} (joining multicast group {group})"),
        None => format!("UDP {bind_addr} (unicast listener)"),
    }
}

fn export_multicast_group(config: &DcsBiosConnectionConfig) -> Option<Ipv4Addr> {
    config
        .export_host
        .parse::<Ipv4Addr>()
        .ok()
        .filter(|address| address.is_multicast())
}

pub(crate) fn export_binding_description(config: &DcsBiosConnectionConfig) -> String {
    let bind_addr = SocketAddr::from(([0, 0, 0, 0], config.export_port));
    describe_export_binding(bind_addr, export_multicast_group(config))
}

pub(crate) fn export_binding_target_description(config: &DcsBiosConnectionConfig) -> String {
    let bind_addr = SocketAddr::from(([0, 0, 0, 0], config.export_port));
    describe_pending_export_binding(bind_addr, export_multicast_group(config))
}

pub(crate) fn bind_export_socket(
    config: &DcsBiosConnectionConfig,
) -> Result<BoundExportSocket, String> {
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

pub(crate) const COMMAND_TRANSPORT_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) fn connect_command_tcp(target: &str) -> Result<TcpStream, String> {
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

pub(crate) fn send_command_to_dcsbios(
    config: &DcsBiosConnectionConfig,
    payload: &str,
) -> Result<(), String> {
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

pub(crate) fn encode_import_command(identifier: &str, argument: &str) -> Result<String, String> {
    ImportCommand::new(identifier.trim(), argument.trim())
        .map(|command| command.encode())
        .map_err(|error| format!("Invalid DCS-BIOS command: {error}"))
}

pub(crate) fn build_profile_adapter_mapping(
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

pub(crate) fn resolve_dcsbios_argument(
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

pub(crate) fn apply_dcsbios_memory_updates(
    memory_map: Arc<Mutex<DcsBiosMemoryStore>>,
    updates: &[DcsBiosMemoryUpdate],
) -> Result<(), String> {
    let mut memory_map = lock_or_recover(&memory_map);
    for update in updates {
        memory_map.write_update(update)?;
    }
    Ok(())
}

pub(crate) fn parse_u16_value(value: &str) -> Option<u16> {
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

pub(crate) fn resolve_adapter_output_range(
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

pub(crate) fn resolve_falcon_bms_output_encoding(
    catalog: &AdapterCatalog,
    config: &AdapterMappingConfig,
    mapping: &AdapterOutputMapping,
) -> ByteEncoding {
    if let Some(encoding) = mapping
        .parameters
        .get("encoding")
        .map(|value| value.trim().to_ascii_lowercase())
    {
        return match encoding.as_str() {
            "segment-map" => ByteEncoding::SegmentMap,
            "utf8-text" | "utf8" => ByteEncoding::Utf8Text,
            _ => ByteEncoding::MonoBitmap1bpp,
        };
    }

    let output_type = mapping
        .parameters
        .get("referenceProfile")
        .or_else(|| mapping.parameters.get("referenceModule"))
        .zip(
            mapping
                .parameters
                .get("referenceControl")
                .or_else(|| mapping.parameters.get("identifier")),
        )
        .zip(mapping.parameters.get("referenceOutput"))
        .and_then(|((profile_id, control_id), output_id)| {
            catalog.find_output(&config.adapter_id, profile_id, control_id, output_id)
        })
        .map(|output| output.output_type.as_str());
    if output_type == Some("string") {
        ByteEncoding::Utf8Text
    } else {
        ByteEncoding::MonoBitmap1bpp
    }
}

pub(crate) fn normalize_command_request(request: DcsBiosCommandRequest) -> Result<String, String> {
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

pub(crate) fn build_diagnostics(
    config: &DcsBiosConnectionConfig,
    status: &DcsBiosStatus,
) -> Vec<String> {
    let binding = export_binding_description(config);
    match status.connection_state.as_str() {
        "stopped" => vec!["DCS-BIOS listener is stopped.".to_string()],
        "connecting" => vec![format!(
            "Binding {} for exportHost {}.",
            export_binding_target_description(config),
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

pub(crate) fn update_overlaps_aircraft_name(update: &DcsBiosMemoryUpdate) -> bool {
    let update_start = usize::from(update.address);
    let update_end = update_start.saturating_add(update.data.len());
    let aircraft_start = usize::from(DCS_BIOS_AIRCRAFT_NAME_ADDRESS);
    let aircraft_end = aircraft_start + DCS_BIOS_AIRCRAFT_NAME_LENGTH;
    update_start < aircraft_end && update_end > aircraft_start
}

pub(crate) fn extract_aircraft_name_from_memory(
    memory_map: &Arc<Mutex<DcsBiosMemoryStore>>,
) -> Result<Option<String>, String> {
    let memory_map = lock_or_recover(memory_map);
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
