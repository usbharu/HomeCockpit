use super::*;

pub(crate) static PERSISTENCE_LOCK: Mutex<()> = Mutex::new(());

pub(crate) static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) const SETTINGS_FILE_NAME: &str = "manager-state.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersistedManagerState {
    #[serde(default = "default_schema_version")]
    pub(crate) schema_version: u32,
    #[serde(default)]
    pub(crate) dcsbios_config: DcsBiosConnectionConfig,
    #[serde(default)]
    pub(crate) falcon_bms_config: FalconBmsConnectionConfig,
    #[serde(default)]
    pub(crate) mcp_config: McpConfig,
    #[serde(default)]
    pub(crate) device_endpoints: Vec<DeviceEndpointConfig>,
    #[serde(default)]
    pub(crate) device_role_assignments: Vec<DeviceRoleAssignment>,
    #[serde(default)]
    pub(crate) adapter_mappings: Vec<AdapterMappingConfig>,
    #[serde(default)]
    pub(crate) adapter_profiles: Vec<AdapterProfileConfig>,
}

impl Default for PersistedManagerState {
    fn default() -> Self {
        Self {
            schema_version: STATE_SCHEMA_VERSION,
            dcsbios_config: DcsBiosConnectionConfig::default(),
            falcon_bms_config: FalconBmsConnectionConfig::default(),
            mcp_config: McpConfig::default(),
            device_endpoints: Vec::new(),
            device_role_assignments: Vec::new(),
            adapter_mappings: Vec::new(),
            adapter_profiles: Vec::new(),
        }
    }
}

pub(crate) fn default_schema_version() -> u32 {
    STATE_SCHEMA_VERSION
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyDeviceRoleAssignment {
    pub(crate) device_id: String,
    pub(crate) role: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyDcsBiosMappedAction {
    pub(crate) identifier: String,
    pub(crate) argument: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyRoleControlMapping {
    pub(crate) control_id: u16,
    pub(crate) input_event: String,
    pub(crate) action: LegacyDcsBiosMappedAction,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyRoleMappingConfig {
    pub(crate) role: String,
    #[serde(default)]
    pub(crate) mappings: Vec<LegacyRoleControlMapping>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyPersistedManagerState {
    #[serde(default)]
    pub(crate) device_endpoints: Vec<DeviceEndpointConfig>,
    #[serde(default)]
    pub(crate) device_role_assignments: Vec<LegacyDeviceRoleAssignment>,
    #[serde(default)]
    pub(crate) role_mappings: Vec<LegacyRoleMappingConfig>,
}

pub(crate) fn with_persistence_lock<T>(
    operation: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let _guard = lock_or_recover(&PERSISTENCE_LOCK);
    operation()
}

pub(crate) fn atomic_write_manager_state(path: &Path, body: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("Manager state path has no parent: {}", path.display()))?;
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Failed to create config directory: {error}"))?;
    }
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
        fs::rename(&temp_path, path).map_err(|error| {
            format!(
                "Failed to replace manager state {}: {error}",
                path.display()
            )
        })
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result
}

pub(crate) fn persist_manager_state_to_path(
    path: &Path,
    manager_state: &PersistedManagerState,
) -> Result<(), String> {
    let body = serde_json::to_vec_pretty(manager_state)
        .map_err(|error| format!("Failed to serialize manager state: {error}"))?;
    with_persistence_lock(|| atomic_write_manager_state(path, &body))
}

/// Writes manager state to the app config directory.
///
/// Callers must hold [`PERSISTENCE_LOCK`] (for example via
/// [`with_persistence_lock`]) across the read-modify-write sequence and this
/// call so concurrent saves cannot interleave.
pub(crate) fn persist_manager_state(
    app: &AppHandle,
    manager_state: &PersistedManagerState,
) -> Result<(), String> {
    let file_path = manager_state_file_path(app)?;
    let body = serde_json::to_vec_pretty(manager_state)
        .map_err(|error| format!("Failed to serialize manager state: {error}"))?;
    atomic_write_manager_state(&file_path, &body)
}

pub(crate) fn corrupt_state_backup_path(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(SETTINGS_FILE_NAME);
    let timestamp = Utc::now().timestamp_millis();
    let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut backup_name = file_name.to_string();
    backup_name.push_str(&format!(".corrupt-{timestamp}-{counter}.bak"));
    path.with_file_name(backup_name)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ManagerStateLoadError {
    pub(crate) message: String,
    pub(crate) preserve_existing_file: bool,
}

impl std::fmt::Display for ManagerStateLoadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ManagerStateLoadError {}

impl ManagerStateLoadError {
    fn preserve(message: String) -> Self {
        Self {
            message,
            preserve_existing_file: true,
        }
    }

    fn replaced(message: String) -> Self {
        Self {
            message,
            preserve_existing_file: false,
        }
    }
}

pub(crate) fn load_manager_state_from_path(
    path: &Path,
) -> Result<PersistedManagerState, ManagerStateLoadError> {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PersistedManagerState::default())
        }
        Err(error) => {
            return Err(ManagerStateLoadError::preserve(format!(
                "Failed to read manager state at {}: {error}",
                path.display()
            )))
        }
    };

    if let Err(parse_error) = serde_json::from_str::<serde_json::Value>(&contents) {
        let backup_path = corrupt_state_backup_path(path);
        match fs::rename(path, &backup_path) {
            Ok(()) => {
                return Err(ManagerStateLoadError::replaced(format!(
                    "Failed to parse manager state at {}: {parse_error}. Corrupt file moved to {}.",
                    path.display(),
                    backup_path.display()
                )))
            }
            Err(backup_error) => {
                return Err(ManagerStateLoadError::preserve(format!(
                    "Failed to parse manager state at {}: {parse_error}. Failed to move corrupt file to {}: {backup_error}",
                    path.display(),
                    backup_path.display()
                )))
            }
        }
    }

    let (persisted, migrated) = normalize_manager_state_json(&contents).map_err(|error| {
        ManagerStateLoadError::preserve(format!(
            "Failed to load manager state at {}: {error}",
            path.display()
        ))
    })?;
    if migrated {
        persist_manager_state_to_path(path, &persisted).map_err(|error| {
            ManagerStateLoadError::preserve(format!(
                "Failed to persist migrated manager state at {}: {error}",
                path.display()
            ))
        })?;
    }
    Ok(persisted)
}

pub(crate) fn load_manager_state(
    app: &AppHandle,
) -> Result<PersistedManagerState, ManagerStateLoadError> {
    let file_path = manager_state_file_path(app).map_err(ManagerStateLoadError::preserve)?;
    load_manager_state_from_path(&file_path)
}

pub(crate) fn normalize_manager_state_json(
    contents: &str,
) -> Result<(PersistedManagerState, bool), String> {
    let value: serde_json::Value = serde_json::from_str(contents)
        .map_err(|error| format!("Failed to parse manager state: {error}"))?;
    if !value.is_object() {
        return Err("Manager state root must be a JSON object.".to_string());
    }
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

pub(crate) fn normalize_persisted_state(
    mut persisted: PersistedManagerState,
) -> PersistedManagerState {
    persisted.schema_version = STATE_SCHEMA_VERSION;
    persisted.device_endpoints = sanitize_device_endpoints(persisted.device_endpoints);
    persisted.device_role_assignments =
        sanitize_device_role_assignments(persisted.device_role_assignments);
    persisted.adapter_mappings = sanitize_adapter_mappings(persisted.adapter_mappings);
    persisted.adapter_profiles = sanitize_adapter_profiles(persisted.adapter_profiles);
    persisted
}

pub(crate) fn sanitize_adapter_profiles(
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

pub(crate) fn migrate_legacy_state(legacy: LegacyPersistedManagerState) -> PersistedManagerState {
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
        falcon_bms_config: FalconBmsConnectionConfig::default(),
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

pub(crate) fn normalize_legacy_role_id(value: &str) -> String {
    let normalized = value.trim().to_ascii_lowercase().replace('_', "-");
    match normalized.as_str() {
        "leftddi" | "left-d-d-i" => "left-ddi".to_string(),
        "rightddi" | "right-d-d-i" => "right-ddi".to_string(),
        _ => normalized,
    }
}

pub(crate) fn parse_legacy_event_kind(value: &str) -> Option<EventKind> {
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

pub(crate) fn manager_state_file_path(app: &AppHandle) -> Result<PathBuf, String> {
    let mut dir = app
        .path()
        .app_config_dir()
        .map_err(|error| format!("Failed to resolve app config directory: {error}"))?;
    dir.push(SETTINGS_FILE_NAME);
    Ok(dir)
}
