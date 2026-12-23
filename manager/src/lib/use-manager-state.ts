"use client";

import { listen } from "@tauri-apps/api/event";
import { invoke } from "@tauri-apps/api/core";
import { useCallback, useEffect, useRef, useState } from "react";

import { isTauri } from "@/lib/is-tauri";
import {
  bumpSnapshotSliceVersion,
  beginSnapshotRefresh,
  createSnapshotSyncState,
  isLatestSnapshotRefresh,
  mergeSnapshotResponse,
  snapshotSliceVersions,
  subscribeTauriListeners,
  type SnapshotSyncState,
} from "@/lib/snapshot-sync";
import {
  defaultSnapshot,
  type AppSnapshot,
  type DcsBiosCommandRequest,
  type DcsBiosConnectionConfig,
  type DcsBiosStatus,
  type FalconBmsConnectionConfig,
  type FalconBmsStatus,
  type DeviceRoleAssignment,
  type DeviceEndpointConfig,
  type AdapterMappingConfig,
  type AdapterProfile,
  type AdapterProfileImportRequest,
  type LearnRequest,
  type LearnSessionStatus,
  type ManagerLogEntry,
  type ManagedDeviceSummary,
  type McpConfig,
  type McpStatus,
  type RoleInputTriggerRequest,
  type SerialPortCandidate,
} from "@/lib/manager-types";

export function useManagerState() {
  const [snapshot, setSnapshot] = useState<AppSnapshot>(defaultSnapshot);
  const [runtimeError, setRuntimeError] = useState<string | null>(null);
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [serialPortCandidates, setSerialPortCandidates] = useState<SerialPortCandidate[]>([]);
  const [serialPortScanError, setSerialPortScanError] = useState<string | null>(null);
  const [isScanningSerialPorts, setIsScanningSerialPorts] = useState(false);
  const serialPortScanInProgress = useRef(false);
  const syncState = useRef<SnapshotSyncState>(createSnapshotSyncState());
  const activeActions = useRef<Map<number, string>>(new Map());
  const actionSequence = useRef(0);

  const applySnapshotResponse = useCallback(
    (
      next: AppSnapshot,
      versionsBeforeRequest: ReturnType<typeof snapshotSliceVersions>,
    ) => {
      setSnapshot((current) =>
        mergeSnapshotResponse(
          current,
          next,
          versionsBeforeRequest,
          snapshotSliceVersions(syncState.current),
        ),
      );
      setRuntimeError(null);
    },
    [],
  );

  const mergeStatus = useCallback((status: DcsBiosStatus) => {
    bumpSnapshotSliceVersion(syncState.current, "dcsbiosStatus");
    setSnapshot((current) => ({ ...current, dcsbiosStatus: status }));
  }, []);

  const mergeFalconBmsStatus = useCallback((status: FalconBmsStatus) => {
    bumpSnapshotSliceVersion(syncState.current, "falconBmsStatus");
    setSnapshot((current) => ({ ...current, falconBmsStatus: status }));
  }, []);

  const mergeMcpStatus = useCallback((status: McpStatus) => {
    bumpSnapshotSliceVersion(syncState.current, "mcpStatus");
    setSnapshot((current) => ({ ...current, mcpStatus: status }));
  }, []);

  const mergeLog = useCallback((entry: ManagerLogEntry) => {
    bumpSnapshotSliceVersion(syncState.current, "logs");
    setSnapshot((current) => ({
      ...current,
      logs: [entry, ...current.logs.filter((log) => log.id !== entry.id)].slice(0, 250),
    }));
  }, []);

  const mergeDevices = useCallback((devices: ManagedDeviceSummary[]) => {
    bumpSnapshotSliceVersion(syncState.current, "devices");
    setSnapshot((current) => ({ ...current, devices }));
  }, []);

  const mergeDeviceEndpoints = useCallback((deviceEndpoints: DeviceEndpointConfig[]) => {
    bumpSnapshotSliceVersion(syncState.current, "deviceEndpoints");
    setSnapshot((current) => ({ ...current, deviceEndpoints }));
  }, []);

  const mergeDeviceRoleAssignments = useCallback((deviceRoleAssignments: DeviceRoleAssignment[]) => {
    bumpSnapshotSliceVersion(syncState.current, "deviceRoleAssignments");
    setSnapshot((current) => ({ ...current, deviceRoleAssignments }));
  }, []);

  const mergeAdapterMappings = useCallback((adapterMappings: AdapterMappingConfig[]) => {
    bumpSnapshotSliceVersion(syncState.current, "adapterMappings");
    setSnapshot((current) => ({ ...current, adapterMappings }));
  }, []);

  const mergeLearnSession = useCallback((learnSession: LearnSessionStatus) => {
    bumpSnapshotSliceVersion(syncState.current, "learnSession");
    setSnapshot((current) => ({ ...current, learnSession }));
  }, []);

  const refreshSnapshot = useCallback(async () => {
    if (!isTauri()) {
      return;
    }

    const refreshId = beginSnapshotRefresh(syncState.current);
    const versionsBeforeRequest = snapshotSliceVersions(syncState.current);
    try {
      const next = await invoke<AppSnapshot>("get_app_state");
      if (!isLatestSnapshotRefresh(syncState.current, refreshId)) {
        return;
      }
      applySnapshotResponse(next, versionsBeforeRequest);
    } catch (error) {
      if (!isLatestSnapshotRefresh(syncState.current, refreshId)) {
        return;
      }
      setRuntimeError(String(error));
    }
  }, [applySnapshotResponse]);

  const runAction = useCallback(
    async <T,>(label: string, action: () => Promise<T>) => {
      const actionId = ++actionSequence.current;
      activeActions.current.set(actionId, label);
      setBusyAction(label);
      try {
        return await action();
      } finally {
        activeActions.current.delete(actionId);
        const remaining = Array.from(activeActions.current.values());
        setBusyAction(remaining.length > 0 ? remaining[remaining.length - 1] : null);
      }
    },
    [],
  );

  const saveMcpConfig = useCallback(async (config: McpConfig) => {
    if (!isTauri()) {
      setSnapshot((current) => ({ ...current, mcpConfig: config }));
      return;
    }
    const versionsBeforeRequest = snapshotSliceVersions(syncState.current);
    try {
      const next = await runAction("save-mcp-config", () =>
        invoke<AppSnapshot>("update_mcp_config", { config }),
      );
      applySnapshotResponse(next, versionsBeforeRequest);
    } catch (error) {
      setRuntimeError(String(error));
    }
  }, [applySnapshotResponse, runAction]);

  const saveConfig = useCallback(
    async (config: DcsBiosConnectionConfig): Promise<boolean> => {
      if (!isTauri()) {
        setSnapshot((current) => ({ ...current, dcsbiosConfig: config }));
        return true;
      }

      const versionsBeforeRequest = snapshotSliceVersions(syncState.current);
      try {
        const next = await runAction("save-config", () =>
          invoke<AppSnapshot>("update_dcsbios_config", { config }),
        );
        applySnapshotResponse(next, versionsBeforeRequest);
        return true;
      } catch (error) {
        setRuntimeError(String(error));
        return false;
      }
    },
    [applySnapshotResponse, runAction],
  );

  const startDcsBios = useCallback(async () => {
    if (!isTauri()) {
      return;
    }

    const versionsBeforeRequest = snapshotSliceVersions(syncState.current);
    try {
      const next = await runAction("start-dcsbios", () =>
        invoke<AppSnapshot>("start_dcsbios"),
      );
      applySnapshotResponse(next, versionsBeforeRequest);
    } catch (error) {
      setRuntimeError(String(error));
    }
  }, [applySnapshotResponse, runAction]);

  const stopDcsBios = useCallback(async () => {
    if (!isTauri()) {
      return;
    }

    const versionsBeforeRequest = snapshotSliceVersions(syncState.current);
    try {
      const next = await runAction("stop-dcsbios", () =>
        invoke<AppSnapshot>("stop_dcsbios"),
      );
      applySnapshotResponse(next, versionsBeforeRequest);
    } catch (error) {
      setRuntimeError(String(error));
    }
  }, [applySnapshotResponse, runAction]);

  const saveFalconBmsConfig = useCallback(
    async (config: FalconBmsConnectionConfig): Promise<boolean> => {
      if (!isTauri()) {
        setSnapshot((current) => ({ ...current, falconBmsConfig: config }));
        return true;
      }

      const versionsBeforeRequest = snapshotSliceVersions(syncState.current);
      try {
        const next = await runAction("save-falcon-bms-config", () =>
          invoke<AppSnapshot>("update_falcon_bms_config", { config }),
        );
        applySnapshotResponse(next, versionsBeforeRequest);
        return true;
      } catch (error) {
        setRuntimeError(String(error));
        return false;
      }
    },
    [applySnapshotResponse, runAction],
  );

  const startFalconBms = useCallback(async () => {
    if (!isTauri()) {
      return;
    }

    const versionsBeforeRequest = snapshotSliceVersions(syncState.current);
    try {
      const next = await runAction("start-falcon-bms", () =>
        invoke<AppSnapshot>("start_falcon_bms"),
      );
      applySnapshotResponse(next, versionsBeforeRequest);
    } catch (error) {
      setRuntimeError(String(error));
    }
  }, [applySnapshotResponse, runAction]);

  const stopFalconBms = useCallback(async () => {
    if (!isTauri()) {
      return;
    }

    const versionsBeforeRequest = snapshotSliceVersions(syncState.current);
    try {
      const next = await runAction("stop-falcon-bms", () =>
        invoke<AppSnapshot>("stop_falcon_bms"),
      );
      applySnapshotResponse(next, versionsBeforeRequest);
    } catch (error) {
      setRuntimeError(String(error));
    }
  }, [applySnapshotResponse, runAction]);

  const refreshDevices = useCallback(async () => {
    if (!isTauri()) {
      return;
    }

    try {
      const devices = await runAction("refresh-devices", () =>
        invoke<ManagedDeviceSummary[]>("list_devices"),
      );
      mergeDevices(devices);
    } catch (error) {
      setRuntimeError(String(error));
    }
  }, [mergeDevices, runAction]);

  const saveDeviceEndpoints = useCallback(
    async (deviceEndpoints: DeviceEndpointConfig[]): Promise<string | null> => {
      if (!isTauri()) {
        setSnapshot((current) => ({ ...current, deviceEndpoints }));
        return null;
      }

      const versionsBeforeRequest = snapshotSliceVersions(syncState.current);
      try {
        const next = await runAction("save-device-endpoints", () =>
          invoke<AppSnapshot>("save_device_endpoints", { deviceEndpoints }),
        );
        applySnapshotResponse(next, versionsBeforeRequest);
        return null;
      } catch (error) {
        const message = String(error);
        setRuntimeError(message);
        return message;
      }
    },
    [applySnapshotResponse, runAction],
  );

  const scanSerialPorts = useCallback(async () => {
    if (serialPortScanInProgress.current) {
      return;
    }
    if (!isTauri()) {
      setSerialPortScanError("COM ポートの走査には Tauri アプリが必要です。");
      return;
    }

    serialPortScanInProgress.current = true;
    setIsScanningSerialPorts(true);
    setSerialPortScanError(null);
    setSerialPortCandidates([]);
    try {
      const candidates = await invoke<SerialPortCandidate[]>("scan_serial_ports");
      setSerialPortCandidates(candidates);
    } catch (error) {
      setSerialPortScanError(String(error));
    } finally {
      serialPortScanInProgress.current = false;
      setIsScanningSerialPorts(false);
    }
  }, []);

  const saveDeviceRoleAssignments = useCallback(
    async (deviceRoleAssignments: DeviceRoleAssignment[]) => {
      if (!isTauri()) {
        setSnapshot((current) => ({ ...current, deviceRoleAssignments }));
        return true;
      }

      const versionsBeforeRequest = snapshotSliceVersions(syncState.current);
      try {
        const next = await runAction("save-device-role-assignments", () =>
          invoke<AppSnapshot>("save_device_role_assignments", { deviceRoleAssignments }),
        );
        applySnapshotResponse(next, versionsBeforeRequest);
        return true;
      } catch (error) {
        setRuntimeError(String(error));
        return false;
      }
    },
    [applySnapshotResponse, runAction],
  );

  const saveAdapterMappings = useCallback(
    async (adapterMappings: AdapterMappingConfig[]) => {
      if (!isTauri()) {
        setSnapshot((current) => ({ ...current, adapterMappings }));
        return;
      }

      const versionsBeforeRequest = snapshotSliceVersions(syncState.current);
      try {
        const next = await runAction("save-adapter-mappings", () =>
          invoke<AppSnapshot>("save_adapter_mappings", { adapterMappings }),
        );
        applySnapshotResponse(next, versionsBeforeRequest);
      } catch (error) {
        setRuntimeError(String(error));
      }
    },
    [applySnapshotResponse, runAction],
  );

  const previewAdapterProfile = useCallback(
    async (request: AdapterProfileImportRequest) => {
      if (!isTauri()) {
        throw new Error("Adapter profile preview requires the Tauri Manager runtime.");
      }

      try {
        return await invoke<AdapterProfile>("preview_adapter_profile", { request });
      } catch (error) {
        setRuntimeError(String(error));
        throw error;
      }
    },
    [],
  );

  const saveAdapterProfile = useCallback(
    async (request: AdapterProfileImportRequest) => {
      if (!isTauri()) {
        return;
      }

      const versionsBeforeRequest = snapshotSliceVersions(syncState.current);
      try {
        const next = await runAction("save-adapter-profile", () =>
          invoke<AppSnapshot>("save_adapter_profile", { request }),
        );
        applySnapshotResponse(next, versionsBeforeRequest);
      } catch (error) {
        setRuntimeError(String(error));
        throw error;
      }
    },
    [applySnapshotResponse, runAction],
  );

  const startLearn = useCallback(
    async (request: LearnRequest) => {
      if (!isTauri()) {
        setSnapshot((current) => ({
          ...current,
          learnSession: {
            active: true,
            roleId: request.roleId,
            logicalControlId: request.logicalControlId,
            targetDeviceId: request.targetDeviceId ?? null,
            expectedEventKind: request.expectedEventKind ?? null,
            mode: request.mode,
            armedAt: new Date().toISOString(),
            timeoutMs: request.timeoutMs ?? 10_000,
            capturedDeviceId: null,
            capturedPhysicalControlId: null,
          },
        }));
        return;
      }

      const versionsBeforeRequest = snapshotSliceVersions(syncState.current);
      try {
        const next = await runAction("start-learn", () =>
          invoke<AppSnapshot>("start_learn", { request }),
        );
        applySnapshotResponse(next, versionsBeforeRequest);
      } catch (error) {
        setRuntimeError(String(error));
        throw error;
      }
    },
    [applySnapshotResponse, runAction],
  );

  const cancelLearn = useCallback(async () => {
    if (!isTauri()) {
      setSnapshot((current) => ({
        ...current,
        learnSession: defaultSnapshot.learnSession,
      }));
      return;
    }

    const versionsBeforeRequest = snapshotSliceVersions(syncState.current);
    try {
      const next = await runAction("cancel-learn", () =>
        invoke<AppSnapshot>("cancel_learn"),
      );
      applySnapshotResponse(next, versionsBeforeRequest);
    } catch (error) {
      setRuntimeError(String(error));
      throw error;
    }
  }, [applySnapshotResponse, runAction]);

  const sendCommand = useCallback(
    async (request: DcsBiosCommandRequest) => {
      if (!isTauri()) {
        return;
      }

      try {
        await runAction("send-command", () =>
          invoke("send_dcsbios_command", { request }),
        );
      } catch (error) {
        setRuntimeError(String(error));
        throw error;
      }
    },
    [runAction],
  );

  const triggerRoleInput = useCallback(
    async (request: RoleInputTriggerRequest) => {
      if (!isTauri()) {
        return 0;
      }

      try {
        return await runAction("trigger-role-input", () =>
          invoke<number>("trigger_role_input", { request }),
        );
      } catch (error) {
        setRuntimeError(String(error));
        throw error;
      }
    },
    [runAction],
  );

  useEffect(() => {
    if (!isTauri()) {
      setRuntimeError("Tauri runtime not detected. The web build only shows the shell UI.");
      return;
    }

    void refreshSnapshot();

    let disposed = false;
    const unsubscribe = subscribeTauriListeners([
      () =>
        listen<McpStatus>("mcp-status-changed", (event) => {
          if (!disposed) mergeMcpStatus(event.payload);
        }),
      () =>
        listen<DcsBiosStatus>("dcsbios-status-changed", (event) => {
          if (!disposed) mergeStatus(event.payload);
        }),
      () =>
        listen<FalconBmsStatus>("falcon-bms-status-changed", (event) => {
          if (!disposed) mergeFalconBmsStatus(event.payload);
        }),
      () =>
        listen<ManagerLogEntry>("manager-log", (event) => {
          if (!disposed) mergeLog(event.payload);
        }),
      () =>
        listen<ManagedDeviceSummary[]>("devices-changed", (event) => {
          if (!disposed) mergeDevices(event.payload);
        }),
      () =>
        listen<DeviceEndpointConfig[]>("device-endpoints-changed", (event) => {
          if (!disposed) mergeDeviceEndpoints(event.payload);
        }),
      () =>
        listen<DeviceRoleAssignment[]>("device-role-assignments-changed", (event) => {
          if (!disposed) mergeDeviceRoleAssignments(event.payload);
        }),
      () =>
        listen<AdapterMappingConfig[]>("adapter-mappings-changed", (event) => {
          if (!disposed) mergeAdapterMappings(event.payload);
        }),
      () =>
        listen<LearnSessionStatus>("learn-session-changed", (event) => {
          if (!disposed) mergeLearnSession(event.payload);
        }),
      () =>
        listen<unknown>("adapter-profiles-changed", () => {
          if (!disposed) void refreshSnapshot();
        }),
    ]);

    return () => {
      disposed = true;
      unsubscribe();
    };
  }, [
    mergeDeviceEndpoints,
    mergeDeviceRoleAssignments,
    mergeDevices,
    mergeLog,
    mergeAdapterMappings,
    mergeLearnSession,
    mergeFalconBmsStatus,
    mergeStatus,
    mergeMcpStatus,
    refreshSnapshot,
  ]);

  return {
    snapshot,
    runtimeError,
    busyAction,
    serialPortCandidates,
    serialPortScanError,
    isScanningSerialPorts,
    saveConfig,
    saveMcpConfig,
    startDcsBios,
    stopDcsBios,
    saveFalconBmsConfig,
    startFalconBms,
    stopFalconBms,
    refreshDevices,
    saveDeviceEndpoints,
    saveDeviceRoleAssignments,
    saveAdapterMappings,
    previewAdapterProfile,
    saveAdapterProfile,
    startLearn,
    cancelLearn,
    scanSerialPorts,
    sendCommand,
    triggerRoleInput,
    refreshSnapshot,
  };
}
