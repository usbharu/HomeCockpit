"use client";

import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { invoke } from "@tauri-apps/api/core";
import { useCallback, useEffect, useRef, useState } from "react";

import { isTauri } from "@/lib/is-tauri";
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
  const learnStateEventVersion = useRef(0);

  const replaceSnapshot = useCallback((next: AppSnapshot) => {
    setSnapshot(next);
    setRuntimeError(null);
  }, []);

  const mergeStatus = useCallback((status: DcsBiosStatus) => {
    setSnapshot((current) => ({ ...current, dcsbiosStatus: status }));
  }, []);

  const mergeFalconBmsStatus = useCallback((status: FalconBmsStatus) => {
    setSnapshot((current) => ({ ...current, falconBmsStatus: status }));
  }, []);

  const mergeMcpStatus = useCallback((status: McpStatus) => {
    setSnapshot((current) => ({ ...current, mcpStatus: status }));
  }, []);

  const mergeLog = useCallback((entry: ManagerLogEntry) => {
    setSnapshot((current) => ({
      ...current,
      logs: [entry, ...current.logs.filter((log) => log.id !== entry.id)].slice(0, 250),
    }));
  }, []);

  const mergeDevices = useCallback((devices: ManagedDeviceSummary[]) => {
    setSnapshot((current) => ({ ...current, devices }));
  }, []);

  const mergeDeviceEndpoints = useCallback((deviceEndpoints: DeviceEndpointConfig[]) => {
    setSnapshot((current) => ({ ...current, deviceEndpoints }));
  }, []);

  const mergeDeviceRoleAssignments = useCallback((deviceRoleAssignments: DeviceRoleAssignment[]) => {
    learnStateEventVersion.current += 1;
    setSnapshot((current) => ({ ...current, deviceRoleAssignments }));
  }, []);

  const mergeAdapterMappings = useCallback((adapterMappings: AdapterMappingConfig[]) => {
    setSnapshot((current) => ({ ...current, adapterMappings }));
  }, []);

  const mergeLearnSession = useCallback((learnSession: LearnSessionStatus) => {
    learnStateEventVersion.current += 1;
    setSnapshot((current) => ({ ...current, learnSession }));
  }, []);

  const replaceSnapshotAfterLearnAction = useCallback(
    (next: AppSnapshot, eventVersionBeforeInvoke: number) => {
      if (learnStateEventVersion.current === eventVersionBeforeInvoke) {
        replaceSnapshot(next);
      } else {
        // A learn-related event already delivered a newer partial snapshot.
        // Do not overwrite it with the command response, which may have been
        // captured before the event was emitted.
        setRuntimeError(null);
      }
    },
    [replaceSnapshot],
  );

  const refreshSnapshot = useCallback(async () => {
    if (!isTauri()) {
      return;
    }

    try {
      const next = await invoke<AppSnapshot>("get_app_state");
      replaceSnapshot(next);
    } catch (error) {
      setRuntimeError(String(error));
    }
  }, [replaceSnapshot]);

  const runAction = useCallback(
    async <T,>(label: string, action: () => Promise<T>) => {
      setBusyAction(label);
      try {
        return await action();
      } finally {
        setBusyAction(null);
      }
    },
    [],
  );

  const saveMcpConfig = useCallback(async (config: McpConfig) => {
    if (!isTauri()) {
      setSnapshot((current) => ({ ...current, mcpConfig: config }));
      return;
    }
    try {
      const next = await runAction("save-mcp-config", () =>
        invoke<AppSnapshot>("update_mcp_config", { config }),
      );
      replaceSnapshot(next);
    } catch (error) {
      setRuntimeError(String(error));
    }
  }, [replaceSnapshot, runAction]);

  const saveConfig = useCallback(
    async (config: DcsBiosConnectionConfig) => {
      if (!isTauri()) {
        setSnapshot((current) => ({ ...current, dcsbiosConfig: config }));
        return;
      }

      try {
        const next = await runAction("save-config", () =>
          invoke<AppSnapshot>("update_dcsbios_config", { config }),
        );
        replaceSnapshot(next);
      } catch (error) {
        setRuntimeError(String(error));
      }
    },
    [replaceSnapshot, runAction],
  );

  const startDcsBios = useCallback(async () => {
    if (!isTauri()) {
      return;
    }

    try {
      const next = await runAction("start-dcsbios", () =>
        invoke<AppSnapshot>("start_dcsbios"),
      );
      replaceSnapshot(next);
    } catch (error) {
      setRuntimeError(String(error));
    }
  }, [replaceSnapshot, runAction]);

  const stopDcsBios = useCallback(async () => {
    if (!isTauri()) {
      return;
    }

    try {
      const next = await runAction("stop-dcsbios", () =>
        invoke<AppSnapshot>("stop_dcsbios"),
      );
      replaceSnapshot(next);
    } catch (error) {
      setRuntimeError(String(error));
    }
  }, [replaceSnapshot, runAction]);

  const saveFalconBmsConfig = useCallback(
    async (config: FalconBmsConnectionConfig) => {
      if (!isTauri()) {
        setSnapshot((current) => ({ ...current, falconBmsConfig: config }));
        return;
      }

      try {
        const next = await runAction("save-falcon-bms-config", () =>
          invoke<AppSnapshot>("update_falcon_bms_config", { config }),
        );
        replaceSnapshot(next);
      } catch (error) {
        setRuntimeError(String(error));
      }
    },
    [replaceSnapshot, runAction],
  );

  const startFalconBms = useCallback(async () => {
    if (!isTauri()) {
      return;
    }

    try {
      const next = await runAction("start-falcon-bms", () =>
        invoke<AppSnapshot>("start_falcon_bms"),
      );
      replaceSnapshot(next);
    } catch (error) {
      setRuntimeError(String(error));
    }
  }, [replaceSnapshot, runAction]);

  const stopFalconBms = useCallback(async () => {
    if (!isTauri()) {
      return;
    }

    try {
      const next = await runAction("stop-falcon-bms", () =>
        invoke<AppSnapshot>("stop_falcon_bms"),
      );
      replaceSnapshot(next);
    } catch (error) {
      setRuntimeError(String(error));
    }
  }, [replaceSnapshot, runAction]);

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
    async (deviceEndpoints: DeviceEndpointConfig[]) => {
      if (!isTauri()) {
        setSnapshot((current) => ({ ...current, deviceEndpoints }));
        return;
      }

      try {
        const next = await runAction("save-device-endpoints", () =>
          invoke<AppSnapshot>("save_device_endpoints", { deviceEndpoints }),
        );
        replaceSnapshot(next);
      } catch (error) {
        setRuntimeError(String(error));
      }
    },
    [replaceSnapshot, runAction],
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

      try {
        const next = await runAction("save-device-role-assignments", () =>
          invoke<AppSnapshot>("save_device_role_assignments", { deviceRoleAssignments }),
        );
        replaceSnapshot(next);
        return true;
      } catch (error) {
        setRuntimeError(String(error));
        return false;
      }
    },
    [replaceSnapshot, runAction],
  );

  const saveAdapterMappings = useCallback(
    async (adapterMappings: AdapterMappingConfig[]) => {
      if (!isTauri()) {
        setSnapshot((current) => ({ ...current, adapterMappings }));
        return;
      }

      try {
        const next = await runAction("save-adapter-mappings", () =>
          invoke<AppSnapshot>("save_adapter_mappings", { adapterMappings }),
        );
        replaceSnapshot(next);
      } catch (error) {
        setRuntimeError(String(error));
      }
    },
    [replaceSnapshot, runAction],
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

      try {
        const next = await runAction("save-adapter-profile", () =>
          invoke<AppSnapshot>("save_adapter_profile", { request }),
        );
        replaceSnapshot(next);
      } catch (error) {
        setRuntimeError(String(error));
        throw error;
      }
    },
    [replaceSnapshot, runAction],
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

      try {
        const eventVersionBeforeInvoke = learnStateEventVersion.current;
        const next = await runAction("start-learn", () =>
          invoke<AppSnapshot>("start_learn", { request }),
        );
        replaceSnapshotAfterLearnAction(next, eventVersionBeforeInvoke);
      } catch (error) {
        setRuntimeError(String(error));
        throw error;
      }
    },
    [replaceSnapshotAfterLearnAction, runAction],
  );

  const cancelLearn = useCallback(async () => {
    if (!isTauri()) {
      setSnapshot((current) => ({
        ...current,
        learnSession: defaultSnapshot.learnSession,
      }));
      return;
    }

    try {
      const eventVersionBeforeInvoke = learnStateEventVersion.current;
      const next = await runAction("cancel-learn", () =>
        invoke<AppSnapshot>("cancel_learn"),
      );
      replaceSnapshotAfterLearnAction(next, eventVersionBeforeInvoke);
    } catch (error) {
      setRuntimeError(String(error));
      throw error;
    }
  }, [replaceSnapshotAfterLearnAction, runAction]);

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
    let unlistenFns: UnlistenFn[] = [];

    const bindListeners = async () => {
      const listeners = await Promise.all([
        listen<McpStatus>("mcp-status-changed", (event) => {
          if (!disposed) mergeMcpStatus(event.payload);
        }),
        listen<DcsBiosStatus>("dcsbios-status-changed", (event) => {
          if (!disposed) {
            mergeStatus(event.payload);
          }
        }),
        listen<FalconBmsStatus>("falcon-bms-status-changed", (event) => {
          if (!disposed) {
            mergeFalconBmsStatus(event.payload);
          }
        }),
        listen<ManagerLogEntry>("manager-log", (event) => {
          if (!disposed) {
            mergeLog(event.payload);
          }
        }),
        listen<ManagedDeviceSummary[]>("devices-changed", (event) => {
          if (!disposed) {
            mergeDevices(event.payload);
          }
        }),
        listen<DeviceEndpointConfig[]>("device-endpoints-changed", (event) => {
          if (!disposed) {
            mergeDeviceEndpoints(event.payload);
          }
        }),
        listen<DeviceRoleAssignment[]>("device-role-assignments-changed", (event) => {
          if (!disposed) {
            mergeDeviceRoleAssignments(event.payload);
          }
        }),
        listen<AdapterMappingConfig[]>("adapter-mappings-changed", (event) => {
          if (!disposed) {
            mergeAdapterMappings(event.payload);
          }
        }),
        listen<LearnSessionStatus>("learn-session-changed", (event) => {
          if (!disposed) {
            mergeLearnSession(event.payload);
          }
        }),
      ]);

      unlistenFns = listeners;
    };

    void bindListeners();

    return () => {
      disposed = true;
      for (const unlisten of unlistenFns) {
        void unlisten();
      }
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
