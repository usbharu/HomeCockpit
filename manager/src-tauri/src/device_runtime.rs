use super::*;

pub(crate) const DEFAULT_DEVICE_ENDPOINT_BAUD_RATE: u32 = 115200;

pub(crate) const IMCP_SERIAL_READ_BUFFER_SIZE: usize = 512;

pub(crate) const IMCP_ROOT_PROBE_TIMEOUT: Duration = Duration::from_millis(900);

pub(crate) const IMCP_CHILD_ENUMERATION_TIMEOUT: Duration = Duration::from_millis(600);

pub(crate) const IMCP_READ_TIMEOUT: Duration = Duration::from_millis(50);

pub(crate) const IMCP_DEVICE_HELLO_RETRY_INTERVAL: Duration = Duration::from_millis(100);

pub(crate) const IMCP_DEVICE_HELLO_MAX_ATTEMPTS: usize = 4;

pub(crate) const IMCP_ENDPOINT_RECONNECT_DELAY: Duration = Duration::from_millis(500);

pub(crate) const IMCP_FIRST_DEVICE_ADDRESS: u8 = 0x02;

pub(crate) const IMCP_LAST_DEVICE_ADDRESS: u8 = 0xFE;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum DeviceEndpointTransport {
    Serial,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum EndpointRoleHint {
    Auto,
    DirectDevice,
    ImcpHub,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeviceEndpointConfig {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) transport: DeviceEndpointTransport,
    pub(crate) address: String,
    pub(crate) enabled: bool,
    pub(crate) baud_rate: u32,
    pub(crate) role_hint: EndpointRoleHint,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SerialPortCandidate {
    pub(crate) port_name: String,
    pub(crate) device_name: String,
    pub(crate) device_kind: String,
    pub(crate) device_kind_id: String,
    pub(crate) firmware_version: String,
    pub(crate) manufacturer: Option<String>,
    pub(crate) product: Option<String>,
    pub(crate) vid: Option<u16>,
    pub(crate) pid: Option<u16>,
    pub(crate) serial_number: Option<String>,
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
pub(crate) struct ManagedDeviceSummary {
    pub(crate) id: String,
    pub(crate) connection_kind: String,
    pub(crate) gateway_id: Option<String>,
    pub(crate) gateway_display_name: Option<String>,
    pub(crate) endpoint_id: String,
    pub(crate) endpoint_name: String,
    pub(crate) endpoint_transport: String,
    pub(crate) endpoint_address: String,
    pub(crate) display_name: String,
    pub(crate) firmware_version: Option<String>,
    pub(crate) state: String,
    pub(crate) protocol: String,
    pub(crate) assigned_address: Option<u8>,
    pub(crate) device_kind: Option<String>,
    pub(crate) device_kind_id: Option<String>,
    pub(crate) protocol_version: Option<u8>,
    pub(crate) device_id: Option<String>,
    pub(crate) displays: Option<u8>,
    pub(crate) controls: Option<u16>,
    pub(crate) features: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct KnownRuntimeDevice {
    pub(crate) device_id: String,
    pub(crate) control_count: u16,
    pub(crate) gateway_id: Option<String>,
    pub(crate) gateway_display_name: Option<String>,
    pub(crate) is_root: bool,
    pub(crate) last_control_seq: Option<u16>,
}

pub(crate) fn should_accept_control_event_seq(
    last_seq: &mut Option<u16>,
    incoming_seq: u16,
) -> bool {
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
pub(crate) struct PendingChildDiscovery {
    pub(crate) join_id: u32,
    pub(crate) assigned_address: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingHubDiscovery {
    pub(crate) gateway_id: String,
    pub(crate) gateway_display_name: String,
    pub(crate) children: Vec<PendingChildDiscovery>,
    pub(crate) accepts_joins_until: Instant,
    pub(crate) retains_correlation_until: Instant,
}

impl PendingHubDiscovery {
    pub(crate) fn with_expiry(
        gateway_id: String,
        gateway_display_name: String,
        expires_at: Instant,
    ) -> Self {
        Self {
            gateway_id,
            gateway_display_name,
            children: Vec::new(),
            accepts_joins_until: expires_at,
            retains_correlation_until: expires_at + IMCP_CHILD_ENUMERATION_TIMEOUT,
        }
    }

    pub(crate) fn accepts_joins(&self, now: Instant) -> bool {
        now < self.accepts_joins_until
    }

    pub(crate) fn retains_correlation(&self, now: Instant) -> bool {
        now < self.retains_correlation_until
    }

    pub(crate) fn record_child(&mut self, join_id: u32, assigned_address: u8, now: Instant) {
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
pub(crate) struct QueuedHubDiscovery {
    pub(crate) hub_address: u8,
    pub(crate) gateway_id: String,
    pub(crate) gateway_display_name: String,
}

impl QueuedHubDiscovery {
    pub(crate) fn new(hub_address: u8, gateway_id: String, gateway_display_name: String) -> Self {
        Self {
            hub_address,
            gateway_id,
            gateway_display_name,
        }
    }
}

pub(crate) fn expire_pending_hub_discoveries(
    pending: &mut HashMap<u8, PendingHubDiscovery>,
    now: Instant,
) -> bool {
    let previous_len = pending.len();
    pending.retain(|_, context| context.retains_correlation(now));
    pending.len() != previous_len
}

pub(crate) fn pending_hub_address_for_join(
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

pub(crate) fn record_pending_child_join(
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

pub(crate) fn pending_gateway_for_child_address(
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

pub(crate) fn gateway_for_device_hello(
    pending: &HashMap<u8, PendingHubDiscovery>,
    previous_gateway: Option<&(String, String)>,
    source_address: u8,
    now: Instant,
) -> Option<(String, String)> {
    let pending_gateway = pending_gateway_for_child_address(pending, source_address, now)?;
    (previous_gateway == Some(&pending_gateway)).then_some(pending_gateway)
}

pub(crate) fn hub_requires_child_discovery(
    observed_hub_addresses: &mut HashMap<String, u8>,
    device_id: &str,
    source_address: u8,
) -> bool {
    observed_hub_addresses.retain(|existing_id, existing_address| {
        *existing_address != source_address || existing_id == device_id
    });
    observed_hub_addresses.insert(device_id.to_string(), source_address) != Some(source_address)
}

pub(crate) fn hub_discovery_can_advance(
    pending: &mut HashMap<u8, PendingHubDiscovery>,
    now: Instant,
) -> bool {
    expire_pending_hub_discoveries(pending, now);
    pending.is_empty()
}

pub(crate) fn queue_hub_discovery(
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

pub(crate) fn advance_hub_discovery(
    port: &mut dyn serialport::SerialPort,
    pending: &mut HashMap<u8, PendingHubDiscovery>,
    queued: &mut VecDeque<QueuedHubDiscovery>,
    now: Instant,
    format: ImcpWireFormat,
) -> Result<(), String> {
    if !hub_discovery_can_advance(pending, now) {
        return Ok(());
    }

    let Some(request) = queued.pop_front() else {
        return Ok(());
    };
    request_child_device_hello(port, request.hub_address, format)?;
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

pub(crate) struct EndpointListenerChannels {
    pub(crate) dispatch_sender: SyncSender<PhysicalControlEvent>,
    pub(crate) display_sender: SyncSender<DisplayCommand>,
    pub(crate) display_receiver: Receiver<DisplayCommand>,
    pub(crate) command_receiver: Receiver<EndpointCommand>,
}

pub(crate) fn known_runtime_devices_for_endpoint(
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
pub(crate) struct RuntimeAddressAllocator {
    pub(crate) used_addresses: HashSet<u8>,
    pub(crate) join_addresses: HashMap<u32, u8>,
}

impl RuntimeAddressAllocator {
    pub(crate) fn from_known_devices(known_devices: &HashMap<u8, KnownRuntimeDevice>) -> Self {
        Self {
            used_addresses: known_devices.keys().copied().collect(),
            join_addresses: HashMap::new(),
        }
    }

    pub(crate) fn allocate_for_join(&mut self, join_id: u32) -> Result<u8, String> {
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

    pub(crate) fn observe_device_hello(&mut self, address: u8) {
        self.used_addresses.insert(address);
        self.join_addresses
            .retain(|_, assigned_address| *assigned_address != address);
    }

    pub(crate) fn release_address(&mut self, address: u8) {
        if !self
            .join_addresses
            .values()
            .any(|assigned_address| *assigned_address == address)
        {
            self.used_addresses.remove(&address);
        }
    }
}

pub(crate) fn reconcile_known_runtime_device(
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

pub(crate) fn known_gateway_for_device(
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

pub(crate) fn scan_serial_port_candidates(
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

pub(crate) fn sanitize_device_endpoints(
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

pub(crate) const MIN_DEVICE_ENDPOINT_BAUD_RATE: u32 = 1_200;

pub(crate) const MAX_DEVICE_ENDPOINT_BAUD_RATE: u32 = 4_000_000;

pub(crate) fn validate_device_endpoints(
    device_endpoints: &[DeviceEndpointConfig],
) -> Result<(), String> {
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

pub(crate) trait DeviceEndpointProvider {
    fn supports(&self, endpoint: &DeviceEndpointConfig) -> bool;
    fn list_devices(
        &self,
        endpoint: &DeviceEndpointConfig,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<ManagedDeviceSummary>, String>;
}

pub(crate) struct SerialImcpEndpointProvider;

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

pub(crate) fn list_devices_for_endpoints(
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

pub(crate) fn enumerate_serial_endpoint(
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
        let children = enumerate_children_via_hub(
            &mut *probe.port,
            endpoint,
            &probe.root,
            warnings,
            probe.wire_format,
        )?;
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

pub(crate) fn open_serial_endpoint(
    endpoint: &DeviceEndpointConfig,
) -> serialport::Result<Box<dyn serialport::SerialPort>> {
    serialport::new(&endpoint.address, serial_endpoint_open_baud_rate(endpoint))
        .timeout(IMCP_READ_TIMEOUT)
        .open()
}

pub(crate) fn serial_endpoint_open_baud_rate(endpoint: &DeviceEndpointConfig) -> u32 {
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
pub(crate) fn is_macos_pty_path(path: &str) -> bool {
    path.strip_prefix("/dev/ttys").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
    })
}

pub(crate) struct EndpointProbe {
    pub(crate) port: Box<dyn serialport::SerialPort>,
    pub(crate) root: ProbedImcpDevice,
    pub(crate) wire_format: ImcpWireFormat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProbedImcpDevice {
    pub(crate) display_name: String,
    pub(crate) firmware_version: String,
    pub(crate) assigned_address: Option<u8>,
    pub(crate) device_kind: DeviceKind,
    pub(crate) protocol_version: u8,
    pub(crate) device_id: String,
    pub(crate) displays: u8,
    pub(crate) controls: u16,
    pub(crate) features: String,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DeviceHelloRetryState {
    pub(crate) attempts_sent: usize,
    pub(crate) next_attempt_at: Instant,
    pub(crate) completed: bool,
}

impl DeviceHelloRetryState {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            attempts_sent: 0,
            next_attempt_at: now,
            completed: false,
        }
    }

    pub(crate) fn should_send(&self, now: Instant) -> bool {
        !self.completed
            && self.attempts_sent < IMCP_DEVICE_HELLO_MAX_ATTEMPTS
            && now >= self.next_attempt_at
    }

    pub(crate) fn record_sent(&mut self, sent_at: Instant) {
        self.attempts_sent += 1;
        self.next_attempt_at = sent_at + IMCP_DEVICE_HELLO_RETRY_INTERVAL;
    }

    pub(crate) fn complete(&mut self) {
        self.completed = true;
    }
}

pub(crate) struct ObservedRuntimeDevice {
    pub(crate) is_root: bool,
    pub(crate) is_duplicate: bool,
}

pub(crate) fn request_device_hello_if_due(
    port: &mut dyn serialport::SerialPort,
    retry: &mut DeviceHelloRetryState,
    format: ImcpWireFormat,
) -> Result<(), String> {
    let now = Instant::now();
    if retry.should_send(now) {
        request_device_hello(port, format)?;
        retry.record_sent(Instant::now());
    }
    Ok(())
}

pub(crate) fn request_child_device_hello_if_due(
    port: &mut dyn serialport::SerialPort,
    hub_address: u8,
    retry: &mut DeviceHelloRetryState,
    format: ImcpWireFormat,
) -> Result<(), String> {
    let now = Instant::now();
    if retry.should_send(now) {
        request_child_device_hello(port, hub_address, format)?;
        retry.record_sent(Instant::now());
    }
    Ok(())
}

pub(crate) fn request_due_child_device_hellos(
    port: &mut dyn serialport::SerialPort,
    retries: &mut HashMap<u8, DeviceHelloRetryState>,
    format: ImcpWireFormat,
) -> Result<(), String> {
    let now = Instant::now();
    let due_addresses = retries
        .iter()
        .filter_map(|(&address, retry)| retry.should_send(now).then_some(address))
        .collect::<Vec<_>>();

    for address in due_addresses {
        request_child_device_hello(port, address, format)?;
        if let Some(retry) = retries.get_mut(&address) {
            retry.record_sent(Instant::now());
        }
    }

    Ok(())
}

pub(crate) fn probe_endpoint_root_device(
    endpoint: &DeviceEndpointConfig,
) -> Result<EndpointProbe, String> {
    let port = open_serial_endpoint(endpoint)
        .map_err(|error| format!("Failed to open {}: {error}", endpoint.address))?;
    probe_endpoint_root_device_on_port(port, endpoint)
}

pub(crate) fn probe_endpoint_root_device_on_port(
    mut port: Box<dyn serialport::SerialPort>,
    endpoint: &DeviceEndpointConfig,
) -> Result<EndpointProbe, String> {
    let _ = port.clear(serialport::ClearBuffer::All);

    let started_at = Instant::now();
    let mut serial_buffer = [0u8; IMCP_SERIAL_READ_BUFFER_SIZE];
    let mut parser = CompatFrameParser::new();
    let mut assigned_address: Option<u8> = None;
    let mut wire_format: Option<ImcpWireFormat> = None;
    let mut hello_retry: Option<DeviceHelloRetryState> = None;
    let mut next_unknown_request_at = started_at;
    let mut unknown_request_uses_legacy = false;

    while started_at.elapsed() < IMCP_ROOT_PROBE_TIMEOUT {
        if let Some(format) = wire_format {
            let retry =
                hello_retry.get_or_insert_with(|| DeviceHelloRetryState::new(Instant::now()));
            request_device_hello_if_due(&mut *port, retry, format)?;
        } else if Instant::now() >= next_unknown_request_at {
            let format = if unknown_request_uses_legacy {
                ImcpWireFormat::Legacy
            } else {
                ImcpWireFormat::Modern
            };
            request_device_hello(&mut *port, format)?;
            unknown_request_uses_legacy = !unknown_request_uses_legacy;
            next_unknown_request_at = Instant::now() + Duration::from_millis(150);
        }

        match port.read(&mut serial_buffer) {
            Ok(bytes_read) if bytes_read > 0 => {
                for parsed in parser.feed(&serial_buffer[..bytes_read]) {
                    let (frame_format, frame) = match parsed {
                        Ok(parsed) => parsed,
                        Err(_) => continue,
                    };
                    if wire_format.is_none() {
                        wire_format = Some(frame_format);
                    }

                    match frame.payload() {
                        FramePayload::Join(id) => {
                            let next_address = assigned_address.unwrap_or(0x02);
                            assigned_address = Some(next_address);
                            write_frame_with_format(
                                &mut *port,
                                &new_frame(
                                    Address::Unicast(0x00),
                                    IMCP_MASTER_ADDRESS,
                                    FramePayload::SetAddress {
                                        address: next_address,
                                        id: *id,
                                    },
                                ),
                                frame_format,
                            )?;
                        }
                        FramePayload::Set(payload) => {
                            if let Some(probed) = decode_device_hello(
                                payload.as_slice(),
                                assigned_address,
                                frame.from_address(),
                            )? {
                                write_frame_with_format(
                                    &mut *port,
                                    &new_frame(
                                        Address::Unicast(frame.from_address()),
                                        IMCP_MASTER_ADDRESS,
                                        FramePayload::Ack(frame.sequence()),
                                    ),
                                    frame_format,
                                )?;
                                return Ok(EndpointProbe {
                                    port,
                                    root: probed,
                                    wire_format: frame_format,
                                });
                            }
                            // A device may already have a pending button/control
                            // frame while we probe. ACK it so legacy firmware can
                            // clear its pending frame and answer our request.
                            write_frame_with_format(
                                &mut *port,
                                &new_frame(
                                    Address::Unicast(frame.from_address()),
                                    IMCP_MASTER_ADDRESS,
                                    FramePayload::Ack(frame.sequence()),
                                ),
                                frame_format,
                            )?;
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

pub(crate) fn enumerate_children_via_hub(
    port: &mut dyn serialport::SerialPort,
    endpoint: &DeviceEndpointConfig,
    hub: &ProbedImcpDevice,
    warnings: &mut Vec<String>,
    format: ImcpWireFormat,
) -> Result<Vec<ProbedImcpDevice>, String> {
    let started_at = Instant::now();
    let mut serial_buffer = [0u8; IMCP_SERIAL_READ_BUFFER_SIZE];
    let mut parser = CompatFrameParser::new();
    let mut children = Vec::new();
    let mut seen_device_ids = HashSet::new();
    let mut hello_retry = DeviceHelloRetryState::new(started_at);
    let hub_address = hub
        .assigned_address
        .ok_or_else(|| "Hub IMCP address is missing.".to_string())?;

    while started_at.elapsed() < IMCP_CHILD_ENUMERATION_TIMEOUT {
        request_child_device_hello_if_due(port, hub_address, &mut hello_retry, format)?;
        match port.read(&mut serial_buffer) {
            Ok(bytes_read) if bytes_read > 0 => {
                for parsed in parser.feed(&serial_buffer[..bytes_read]) {
                    let (frame_format, frame) = match parsed {
                        Ok(parsed) => parsed,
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
                        write_frame_with_format(
                            port,
                            &new_frame(
                                Address::Unicast(frame.from_address()),
                                IMCP_MASTER_ADDRESS,
                                FramePayload::Ack(frame.sequence()),
                            ),
                            frame_format,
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

pub(crate) fn unavailable_device_summary(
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

pub(crate) fn probed_device_to_summary(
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

pub(crate) fn write_frame_with_format(
    port: &mut dyn serialport::SerialPort,
    frame: &Frame,
    format: ImcpWireFormat,
) -> Result<(), String> {
    let encoded = imcp_compat::encode_frame(frame, format)?;
    port.write_all(&encoded)
        .map_err(|error| format!("Failed to write IMCP frame: {error}"))?;
    port.flush()
        .map_err(|error| format!("Failed to flush IMCP frame: {error}"))?;
    Ok(())
}

fn device_hello_request_packet(hcp_format: HcpWireFormat) -> Result<Frame, String> {
    let request = encode_set_packet_compat(
        &AppPacketKind::ControlEvent(ControlEvent {
            seq: 0,
            control_id: CONTROL_ID_REQUEST_DEVICE_HELLO,
            event: ControlValue::RequestDeviceHello,
        }),
        hcp_format,
    )
    .map_err(|error| format!("Failed to encode RequestDeviceHello: {error}"))?;

    Ok(new_frame(
        Address::Broadcast,
        IMCP_MASTER_ADDRESS,
        FramePayload::Set(request),
    ))
}

#[cfg(test)]
pub(crate) fn device_hello_request_frame() -> Result<Frame, String> {
    device_hello_request_packet(HcpWireFormat::CurrentV2)
}

pub(crate) fn request_device_hello(
    port: &mut dyn serialport::SerialPort,
    format: ImcpWireFormat,
) -> Result<(), String> {
    let frame = device_hello_request_packet(HcpWireFormat::for_imcp(format))?;
    write_frame_with_format(port, &frame, format)
}

pub(crate) fn decode_device_hello(
    payload: &[u8],
    assigned_address: Option<u8>,
    source_address: u8,
) -> Result<Option<ProbedImcpDevice>, String> {
    let (_hcp_format, kind) = match decode_set_packet_compat(payload) {
        Ok(decoded) => decoded,
        Err(HcpCompatError::UnsupportedVersion(version)) => {
            return Err(format!(
            "Unsupported HCP protocol version {version} (Manager supports HCP v{} and legacy v1).",
            hcp::APP_PROTOCOL_VERSION
        ))
        }
        Err(HcpCompatError::Invalid) => return Ok(None),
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

pub(crate) fn format_device_kind(kind: DeviceKind) -> &'static str {
    match kind {
        DeviceKind::UpperPanelDdi => "Upper Panel DDI",
        DeviceKind::ButtonPanel => "Button Panel",
        DeviceKind::ImcpHub => "IMCP Hub",
        _ => "Unknown Device",
    }
}

pub(crate) fn format_device_kind_id(kind: DeviceKind) -> &'static str {
    match kind {
        DeviceKind::UpperPanelDdi => "upper-panel-ddi",
        DeviceKind::ButtonPanel => "button-panel",
        DeviceKind::ImcpHub => "imcp-hub",
        _ => "unknown",
    }
}

pub(crate) fn format_endpoint_transport(transport: DeviceEndpointTransport) -> &'static str {
    match transport {
        DeviceEndpointTransport::Serial => "serial",
    }
}

pub(crate) fn format_capability_flags(features: u32) -> String {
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

pub(crate) fn request_child_device_hello(
    port: &mut dyn serialport::SerialPort,
    hub_address: u8,
    format: ImcpWireFormat,
) -> Result<(), String> {
    let request = encode_set_packet_compat(
        &AppPacketKind::ControlEvent(ControlEvent {
            seq: 0,
            control_id: CONTROL_ID_REQUEST_DEVICE_HELLO,
            event: ControlValue::RequestDeviceHello,
        }),
        HcpWireFormat::for_imcp(format),
    )
    .map_err(|error| format!("Failed to encode RequestDeviceHello: {error}"))?;

    write_frame_with_format(
        port,
        &new_frame(
            Address::Unicast(hub_address),
            IMCP_MASTER_ADDRESS,
            FramePayload::Set(request),
        ),
        format,
    )
}

pub(crate) struct ControlEventContext<'a> {
    pub(crate) state: &'a RuntimeState,
    pub(crate) app: &'a AppHandle,
    pub(crate) config: &'a AdapterRuntimeConfig,
    pub(crate) device_role_assignments: &'a [DeviceRoleAssignment],
    pub(crate) adapter_mappings: &'a [AdapterMappingConfig],
    pub(crate) adapter_registry: &'a AdapterRegistry,
}

pub(crate) fn process_control_event(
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

pub(crate) fn dispatch_adapter_action(
    context: &ControlEventContext<'_>,
    resolved: &ResolvedAdapterAction,
) {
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

pub(crate) fn run_dispatch_worker(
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
                let config = state.adapter_runtime_config();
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

pub(crate) fn drain_display_commands(
    port: &mut dyn serialport::SerialPort,
    receiver: &Receiver<DisplayCommand>,
    known_devices: &HashMap<u8, KnownRuntimeDevice>,
    state: &RuntimeState,
    app: &AppHandle,
    format: ImcpWireFormat,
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
        let payload = encode_data_packet_compat(&command.data, HcpWireFormat::for_imcp(format))
            .map_err(|error| format!("Failed to encode HCP DisplayData: {error}"))?;
        write_frame_with_format(
            port,
            &new_frame(
                Address::Unicast(address),
                IMCP_MASTER_ADDRESS,
                FramePayload::Data(payload),
            ),
            format,
        )?;
    }
}

pub(crate) fn mark_endpoint_devices_reconnecting(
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

pub(crate) fn run_endpoint_listener(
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

pub(crate) fn wait_for_endpoint_reconnect(stop: &AtomicBool) {
    let started_at = Instant::now();
    while started_at.elapsed() < IMCP_ENDPOINT_RECONNECT_DELAY {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

pub(crate) fn run_endpoint_listener_session(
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
    let reconnected = *failure_logged;
    if reconnected {
        *failure_logged = false;
    }

    let mut serial_buffer = [0u8; IMCP_SERIAL_READ_BUFFER_SIZE];
    let mut parser = CompatFrameParser::new();
    let mut address_allocator = RuntimeAddressAllocator::from_known_devices(known_devices);
    let mut observed_hub_addresses: HashMap<String, u8> = HashMap::new();
    let mut pending_hub_discoveries: HashMap<u8, PendingHubDiscovery> = HashMap::new();
    let mut queued_hub_discoveries: VecDeque<QueuedHubDiscovery> = VecDeque::new();
    let session_started_at = Instant::now();
    let mut root_hello_retry = DeviceHelloRetryState::new(session_started_at);
    root_hello_retry.complete();
    let mut wire_format: Option<ImcpWireFormat> = None;
    let mut next_unknown_request_at = session_started_at;
    let mut unknown_request_uses_legacy = false;
    let mut child_hello_retries: HashMap<u8, DeviceHelloRetryState> = HashMap::new();

    state.push_log(
        app,
        "INFO",
        "devices",
        if reconnected {
            format!(
                "Endpoint {} reconnected; listening for HCP events.",
                endpoint.address
            )
        } else {
            format!("Listening for HCP events on {}.", endpoint.address)
        },
    );

    while !stop.load(Ordering::Relaxed) {
        while let Ok(command) = channels.command_receiver.try_recv() {
            if command.cancelled.load(Ordering::Relaxed) {
                let _ = command
                    .reply
                    .send(Err("Endpoint write was cancelled after timeout.".into()));
                continue;
            }
            let result = write_frame_with_format(
                &mut *port,
                &command.frame,
                wire_format.unwrap_or(ImcpWireFormat::Modern),
            );
            if result.is_ok() {
                state.record_imcp_frame(&endpoint.id, "tx", &command.frame);
            }
            let _ = command.reply.send(result.clone());
            result?;
        }
        if let Some(format) = wire_format {
            request_device_hello_if_due(&mut *port, &mut root_hello_retry, format)?;
        } else if Instant::now() >= next_unknown_request_at {
            let format = if unknown_request_uses_legacy {
                ImcpWireFormat::Legacy
            } else {
                ImcpWireFormat::Modern
            };
            request_device_hello(&mut *port, format)?;
            unknown_request_uses_legacy = !unknown_request_uses_legacy;
            next_unknown_request_at = Instant::now() + Duration::from_millis(150);
        }
        let active_format = wire_format.unwrap_or(ImcpWireFormat::Modern);
        request_due_child_device_hellos(&mut *port, &mut child_hello_retries, active_format)?;
        advance_hub_discovery(
            &mut *port,
            &mut pending_hub_discoveries,
            &mut queued_hub_discoveries,
            Instant::now(),
            active_format,
        )?;
        drain_display_commands(
            &mut *port,
            &channels.display_receiver,
            known_devices,
            state,
            app,
            active_format,
        )?;

        match port.read(&mut serial_buffer) {
            Ok(bytes_read) if bytes_read > 0 => {
                for parsed in parser.feed(&serial_buffer[..bytes_read]) {
                    let (frame_format, frame) = match parsed {
                        Ok(parsed) => parsed,
                        Err(error) => {
                            state.record_imcp_decode_error(&endpoint.id, error);
                            continue;
                        }
                    };
                    if wire_format.is_none() {
                        wire_format = Some(frame_format);
                        root_hello_retry = DeviceHelloRetryState::new(Instant::now());
                    }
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
                            write_frame_with_format(
                                &mut *port,
                                &new_frame(
                                    Address::Unicast(0x00),
                                    IMCP_MASTER_ADDRESS,
                                    FramePayload::SetAddress {
                                        address,
                                        id: *join_id,
                                    },
                                ),
                                frame_format,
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
                                write_frame_with_format(
                                    &mut *port,
                                    &new_frame(
                                        Address::Unicast(frame.from_address()),
                                        IMCP_MASTER_ADDRESS,
                                        FramePayload::Ack(frame.sequence()),
                                    ),
                                    frame_format,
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
                                        frame_format,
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
                                            frame_format,
                                        )?;
                                    }
                                }

                                continue;
                            }

                            let (_hcp_format, kind) = match decode_set_packet_compat(
                                payload.as_slice(),
                            ) {
                                Ok(decoded) => decoded,
                                Err(HcpCompatError::UnsupportedVersion(version)) => {
                                    state.push_log(
                                        app,
                                        "WARN",
                                        "devices",
                                        format!(
                                            "Unsupported HCP protocol version {version} from IMCP address {} on {} (Manager supports HCP v{} and legacy v1).",
                                            frame.from_address(),
                                            endpoint.address,
                                            hcp::APP_PROTOCOL_VERSION
                                        ),
                                    );
                                    continue;
                                }
                                Err(HcpCompatError::Invalid) => continue,
                            };

                            if let AppPacketKind::ControlEvent(control_event) = kind {
                                write_frame_with_format(
                                    &mut *port,
                                    &new_frame(
                                        Address::Unicast(frame.from_address()),
                                        IMCP_MASTER_ADDRESS,
                                        FramePayload::Ack(frame.sequence()),
                                    ),
                                    frame_format,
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
                    active_format,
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
