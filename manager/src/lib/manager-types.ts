export type CommandTransport = "udp" | "tcp";

export type DcsBiosConnectionConfig = {
  exportHost: string;
  exportPort: number;
  commandHost: string;
  commandPort: number;
  commandTransport: CommandTransport;
};

export type DcsBiosStatus = {
  connectionState: string;
  lastSeenAt: string | null;
  lastPacketAt: string | null;
  packetsPerSecond: number;
  totalPackets: number;
  aircraftName: string | null;
  error: string | null;
  diagnostics: string[];
};

export type FalconBmsConnectionConfig = {
  callbackHost: string;
  callbackPort: number;
};

export type FalconBmsStatus = {
  connectionState: string;
  lastSeenAt: string | null;
  lastUpdateAt: string | null;
  updatesPerSecond: number;
  totalUpdates: number;
  aircraftName: string | null;
  vehicleAcd: number | null;
  flightState: string | null;
  bmsVersion: string | null;
  keyFile: string | null;
  flightDataVersion: number | null;
  flightData2Version: number | null;
  lightBits: number;
  lightBits2: number;
  lightBits3: number;
  blinkBits: number;
  powerBits: number;
  hsiBits: number;
  activeLamps: string[];
  error: string | null;
  diagnostics: string[];
};

export type McpConfig = { enabled: boolean; port: number };
export type McpStatus = { state: string; url: string | null; error: string | null };

export type AdapterCatalogState = "loaded" | "error";

export type AdapterArgumentOption = {
  value: string;
  label: string;
};

export type AdapterInputDefinition = {
  inputId: string;
  interface: string;
  description: string;
  maxValue: number | null;
  suggestedStep: number | null;
  argumentOptions: AdapterArgumentOption[];
  supportsEventValue: boolean;
};

export type AdapterOutputDefinition = {
  outputId: string;
  outputType: string;
  description: string;
  address: number;
  length: number | null;
  mask: number | null;
  shiftBy: number | null;
  maxValue: number | null;
  suffix: string;
};

export type AdapterControlDefinition = {
  category: string;
  controlId: string;
  controlType: string;
  description: string;
  positions: string[];
  inputs: AdapterInputDefinition[];
  outputs: AdapterOutputDefinition[];
};

export type AdapterRoleBinding = {
  roleId: string;
  category: string;
};

export type AdapterProfile = {
  profileId: string;
  label: string;
  controlCount: number;
  aircraftNames: string[];
  roleBindings: AdapterRoleBinding[];
  controls: AdapterControlDefinition[];
};

export type AdapterDefinition = {
  adapterId: string;
  label: string;
  profiles: AdapterProfile[];
};

export type AdapterCatalog = {
  state: AdapterCatalogState;
  adapters: AdapterDefinition[];
  error: string | null;
};

export type ManagerLogEntry = {
  id: number;
  at: string;
  level: "INFO" | "WARN" | "ERROR" | "SUCCESS" | string;
  source: string;
  message: string;
};

export type DeviceEndpointTransport = "serial";

export type EndpointRoleHint = "auto" | "direct-device" | "imcp-hub";

export type DeviceEndpointConfig = {
  id: string;
  name: string;
  transport: DeviceEndpointTransport;
  address: string;
  enabled: boolean;
  baudRate: number;
  roleHint: EndpointRoleHint;
};

export type SerialPortCandidate = {
  portName: string;
  deviceName: string;
  deviceKind: string;
  deviceKindId: string;
  firmwareVersion: string;
  manufacturer: string | null;
  product: string | null;
  vid: number | null;
  pid: number | null;
  serialNumber: string | null;
};

export type ManagedDeviceSummary = {
  id: string;
  connectionKind: "direct" | "hub" | "hub-child" | string;
  gatewayId: string | null;
  gatewayDisplayName: string | null;
  endpointId: string;
  endpointName: string;
  endpointTransport: string;
  endpointAddress: string;
  displayName: string;
  firmwareVersion: string | null;
  state: string;
  protocol: string;
  assignedAddress: number | null;
  deviceKind: string | null;
  protocolVersion: number | null;
  deviceId: string | null;
  displays: number | null;
  controls: number | null;
  features: string | null;
  deviceKindId: string | null;
};

export type EventKind =
  | "button-down"
  | "button-up"
  | "button-pushed"
  | "encoder-delta"
  | "absolute-changed"
  | "toggle-on"
  | "toggle-off";

export type RoleControlDefinition = {
  logicalControlId: string;
  label: string;
  supportedEvents: EventKind[];
};

export type RoleDefinition = {
  roleId: string;
  version: number;
  controls: RoleControlDefinition[];
};

export type PhysicalToLogicalBinding = {
  physicalControlId: number;
  logicalControlId: string;
};

export type DeviceRoleAssignment = {
  deviceId: string;
  roleId: string;
  bindings: PhysicalToLogicalBinding[];
};

export type AdapterActionConfig = {
  actionId: string;
  parameters: Record<string, string>;
};

export type AdapterControlMapping = {
  roleId: string;
  logicalControlId: string;
  eventKind: EventKind;
  action: AdapterActionConfig;
};

export type AdapterOutputMapping = {
  roleId: string;
  logicalControlId: string;
  sourceId: string;
  parameters: Record<string, string>;
};

export type AdapterMappingConfig = {
  adapterId: string;
  profileId: string;
  aircraftName?: string | null;
  profileLabel?: string | null;
  mappings: AdapterControlMapping[];
  outputMappings?: AdapterOutputMapping[];
};

export type AdapterProfileImportRequest = {
  adapterId: string;
  profileId: string;
  label: string;
  aircraftNames: string[];
  source: string;
};

export type LearnSessionStatus = {
  active: boolean;
  roleId: string | null;
  logicalControlId: string | null;
  targetDeviceId: string | null;
  expectedEventKind: EventKind | null;
  mode: "append" | "replace" | null;
  armedAt: string | null;
  timeoutMs: number;
  capturedDeviceId: string | null;
  capturedPhysicalControlId: number | null;
};

export type AppSnapshot = {
  mcpConfig: McpConfig;
  mcpStatus: McpStatus;
  dcsbiosConfig: DcsBiosConnectionConfig;
  dcsbiosStatus: DcsBiosStatus;
  falconBmsConfig: FalconBmsConnectionConfig;
  falconBmsStatus: FalconBmsStatus;
  adapterCatalog: AdapterCatalog;
  logs: ManagerLogEntry[];
  devices: ManagedDeviceSummary[];
  deviceEndpoints: DeviceEndpointConfig[];
  deviceRoleAssignments: DeviceRoleAssignment[];
  adapterMappings: AdapterMappingConfig[];
  roleDefinitions: RoleDefinition[];
  learnSession: LearnSessionStatus;
};

export type DcsBiosCommandRequest = {
  rawCommand?: string | null;
  controlId?: string | null;
  argument?: string | null;
};

export type RoleInputTriggerRequest = {
  roleId: string;
  logicalControlId: string;
  eventKind: EventKind;
};

export type LearnRequest = {
  roleId: string;
  logicalControlId: string;
  targetDeviceId?: string | null;
  expectedEventKind?: EventKind | null;
  mode: "append" | "replace";
  timeoutMs?: number;
};

export function defaultRoleDefinitions(): RoleDefinition[] {
  return ["left-ddi", "right-ddi"].map((roleId) => ({
    roleId,
    version: 1,
    controls: Array.from({ length: 20 }, (_, index) => ({
      logicalControlId: `button-${index}`,
      label: `Button ${index + 1}`,
      supportedEvents: ["button-down", "button-up", "button-pushed"],
    })),
  }));
}

export const defaultSnapshot: AppSnapshot = {
  mcpConfig: { enabled: false, port: 8765 },
  mcpStatus: { state: "stopped", url: null, error: null },
  dcsbiosConfig: {
    exportHost: "239.255.50.10",
    exportPort: 5010,
    commandHost: "127.0.0.1",
    commandPort: 7778,
    commandTransport: "udp",
  },
  dcsbiosStatus: {
    connectionState: "stopped",
    lastSeenAt: null,
    lastPacketAt: null,
    packetsPerSecond: 0,
    totalPackets: 0,
    aircraftName: null,
    error: null,
    diagnostics: ["DCS-BIOS listener is stopped."],
  },
  falconBmsConfig: {
    callbackHost: "127.0.0.1",
    callbackPort: 9027,
  },
  falconBmsStatus: {
    connectionState: "stopped",
    lastSeenAt: null,
    lastUpdateAt: null,
    updatesPerSecond: 0,
    totalUpdates: 0,
    aircraftName: null,
    vehicleAcd: null,
    flightState: null,
    bmsVersion: null,
    keyFile: null,
    flightDataVersion: null,
    flightData2Version: null,
    lightBits: 0,
    lightBits2: 0,
    lightBits3: 0,
    blinkBits: 0,
    powerBits: 0,
    hsiBits: 0,
    activeLamps: [],
    error: null,
    diagnostics: ["Falcon BMS shared memory listener is stopped."],
  },
  adapterCatalog: {
    state: "error",
    adapters: [],
    error: "Adapter catalog is not available.",
  },
  logs: [],
  devices: [],
  deviceEndpoints: [],
  deviceRoleAssignments: [],
  adapterMappings: [],
  roleDefinitions: defaultRoleDefinitions(),
  learnSession: {
    active: false,
    roleId: null,
    logicalControlId: null,
    targetDeviceId: null,
    expectedEventKind: null,
    mode: null,
    armedAt: null,
    timeoutMs: 0,
    capturedDeviceId: null,
    capturedPhysicalControlId: null,
  },
};
