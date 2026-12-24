"use client";

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Cable, Cpu, Plus, RefreshCw, Trash2, Waypoints } from "lucide-react";

import { ManagerHelpTip, LabelWithHelp } from "@/components/help-tip";
import { deviceRoleLabels } from "@/lib/control-catalog";
import type {
  DeviceRoleAssignment,
  DeviceEndpointConfig,
  EndpointRoleHint,
  ManagedDeviceSummary,
  RoleDefinition,
  SerialPortCandidate,
} from "@/lib/manager-types";

type DeviceSettingsProps = {
  devices: ManagedDeviceSummary[];
  deviceEndpoints: DeviceEndpointConfig[];
  deviceRoleAssignments: DeviceRoleAssignment[];
  roleDefinitions: RoleDefinition[];
  serialPortCandidates: SerialPortCandidate[];
  serialPortScanError: string | null;
  isScanningSerialPorts: boolean;
  busyAction: string | null;
  onRefresh: () => Promise<void>;
  onScanSerialPorts: () => Promise<void>;
  onSaveEndpoints: (deviceEndpoints: DeviceEndpointConfig[]) => Promise<string | null>;
  onSaveDeviceRoleAssignments: (deviceRoleAssignments: DeviceRoleAssignment[]) => Promise<boolean>;
};

type EndpointDraft = DeviceEndpointConfig;

const defaultDraft = (): EndpointDraft => ({
  id: "",
  name: "",
  transport: "serial",
  address: "",
  enabled: true,
  baudRate: 115200,
  roleHint: "auto",
});

const roleHintLabels: Record<EndpointRoleHint, string> = {
  auto: "自動",
  "direct-device": "直結デバイス",
  "imcp-hub": "IMCP Hub",
};

const baudRateOptions = [9600, 19200, 38400, 57600, 115200, 230400, 460800, 921600];

function serializeCanonicalEndpoints(endpoints: DeviceEndpointConfig[]): string {
  return JSON.stringify(
    endpoints.map((endpoint) => ({
      id: endpoint.id.trim(),
      name: endpoint.name.trim(),
      transport: endpoint.transport,
      address: endpoint.address.trim(),
      enabled: endpoint.enabled,
      baudRate: endpoint.baudRate === 0 ? 115200 : endpoint.baudRate,
      roleHint: endpoint.roleHint,
    })),
  );
}

function deviceStateBadgeClass(state: string): string {
  switch (state) {
    case "connected":
      return "border-emerald-200 bg-emerald-50 text-emerald-700";
    case "reconnecting":
      return "border-amber-200 bg-amber-50 text-amber-700";
    case "error":
      return "border-red-200 bg-red-50 text-red-700";
    default:
      return "border-gray-200 bg-gray-100 text-gray-700";
  }
}

const DeviceSettings = ({
  devices,
  deviceEndpoints,
  deviceRoleAssignments,
  serialPortCandidates,
  serialPortScanError,
  isScanningSerialPorts,
  busyAction,
  onRefresh,
  onScanSerialPorts,
  onSaveEndpoints,
  onSaveDeviceRoleAssignments,
  roleDefinitions,
}: DeviceSettingsProps) => {
  const [draftEndpoints, setDraftEndpoints] = useState<DeviceEndpointConfig[]>(deviceEndpoints);
  const [newEndpoint, setNewEndpoint] = useState<EndpointDraft>(defaultDraft);
  const [autoSaveError, setAutoSaveError] = useState<string | null>(null);
  const [isSavingEndpoints, setIsSavingEndpoints] = useState(false);
  const lastSyncedEndpointsRef = useRef(serializeCanonicalEndpoints(deviceEndpoints));
  const draftEndpointsRef = useRef(serializeCanonicalEndpoints(deviceEndpoints));
  const saveRequestIdRef = useRef(0);
  const inFlightSavesRef = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const runSaveEndpoints = useCallback(
    async (endpoints: DeviceEndpointConfig[]) => {
      const requestId = ++saveRequestIdRef.current;
      inFlightSavesRef.current += 1;
      setIsSavingEndpoints(true);
      try {
        let error: string | null;
        try {
          error = await onSaveEndpoints(endpoints);
        } catch (saveError) {
          error = String(saveError);
        }
        if (!mountedRef.current || saveRequestIdRef.current !== requestId) {
          return;
        }
        if (error) {
          setAutoSaveError(error);
        } else {
          setAutoSaveError(null);
        }
      } finally {
        inFlightSavesRef.current = Math.max(0, inFlightSavesRef.current - 1);
        if (mountedRef.current) {
          setIsSavingEndpoints(inFlightSavesRef.current > 0);
        }
      }
    },
    [onSaveEndpoints],
  );

  useEffect(() => {
    draftEndpointsRef.current = serializeCanonicalEndpoints(draftEndpoints);
  }, [draftEndpoints]);

  useEffect(() => {
    const serialized = serializeCanonicalEndpoints(deviceEndpoints);
    if (serialized === lastSyncedEndpointsRef.current) {
      return;
    }
    lastSyncedEndpointsRef.current = serialized;
    const currentDraftSerialized = draftEndpointsRef.current;
    if (serialized !== currentDraftSerialized) {
      saveRequestIdRef.current += 1;
      setAutoSaveError(null);
      setDraftEndpoints(deviceEndpoints);
    } else if (inFlightSavesRef.current === 0) {
      setAutoSaveError(null);
    }
  }, [deviceEndpoints]);

  useEffect(() => {
    void onScanSerialPorts();
  }, [onScanSerialPorts]);

  const hasUnsavedChanges = useMemo(
    () =>
      serializeCanonicalEndpoints(draftEndpoints) !== serializeCanonicalEndpoints(deviceEndpoints),
    [deviceEndpoints, draftEndpoints],
  );
  const registeredAddresses = useMemo(
    () => new Set(draftEndpoints.map((endpoint) => endpoint.address.trim())),
    [draftEndpoints],
  );
  const availableCandidates = useMemo(
    () => serialPortCandidates.filter((candidate) => !registeredAddresses.has(candidate.portName)),
    [registeredAddresses, serialPortCandidates],
  );
  const isNewEndpointDuplicate = registeredAddresses.has(newEndpoint.address.trim());

  useEffect(() => {
    if (!hasUnsavedChanges || autoSaveError) {
      return;
    }

    let cancelled = false;
    const timeoutId = window.setTimeout(() => {
      if (cancelled) {
        return;
      }
      void runSaveEndpoints(draftEndpoints);
    }, 400);

    return () => {
      cancelled = true;
      window.clearTimeout(timeoutId);
    };
  }, [autoSaveError, draftEndpoints, hasUnsavedChanges, runSaveEndpoints]);

  const updateEndpoint = (
    endpointId: string,
    updater: (endpoint: DeviceEndpointConfig) => DeviceEndpointConfig,
  ) => {
    saveRequestIdRef.current += 1;
    setAutoSaveError(null);
    setDraftEndpoints((current) =>
      current.map((endpoint) => (endpoint.id === endpointId ? updater(endpoint) : endpoint)),
    );
  };

  const removeEndpoint = (endpointId: string) => {
    saveRequestIdRef.current += 1;
    setAutoSaveError(null);
    setDraftEndpoints((current) => current.filter((endpoint) => endpoint.id !== endpointId));
  };

  const addRole = async (deviceId: string | null, roleId: string) => {
    if (!deviceId || !roleId) {
      return;
    }

    if (deviceRoleAssignments.some((entry) => entry.deviceId === deviceId && entry.roleId === roleId)) {
      return;
    }

    await onSaveDeviceRoleAssignments([
      ...deviceRoleAssignments,
      { deviceId, roleId, bindings: [] },
    ]);
  };

  const removeRole = async (deviceId: string, roleId: string) => {
    await onSaveDeviceRoleAssignments(
      deviceRoleAssignments.filter(
        (entry) => !(entry.deviceId === deviceId && entry.roleId === roleId),
      ),
    );
  };

  const addEndpoint = () => {
    if (!newEndpoint.name.trim() || !newEndpoint.address.trim() || isNewEndpointDuplicate) {
      return;
    }

    saveRequestIdRef.current += 1;
    setAutoSaveError(null);
    setDraftEndpoints((current) => [
      ...current,
      {
        ...newEndpoint,
        id: crypto.randomUUID(),
        name: newEndpoint.name.trim(),
        address: newEndpoint.address.trim(),
      },
    ]);
    setNewEndpoint(defaultDraft());
  };

  const selectCandidate = (candidate: SerialPortCandidate) => {
    setNewEndpoint((current) => ({
      ...current,
      name: candidate.deviceName,
      address: candidate.portName,
      baudRate: 115200,
      roleHint: candidate.deviceKindId === "imcp-hub" ? "imcp-hub" : "auto",
    }));
  };

  return (
    <div className="h-full overflow-y-auto p-8">
      <div className="mx-auto flex max-w-7xl flex-col gap-6">
        <datalist id="serial-port-options">
          {availableCandidates.map((candidate) => (
            <option key={candidate.portName} value={candidate.portName} />
          ))}
        </datalist>
        <section className="rounded-lg border border-gray-200 bg-white p-6 shadow-sm">
          <div className="flex flex-col gap-4 lg:flex-row lg:items-start lg:justify-between">
            <div>
              <h2 className="text-2xl font-semibold text-gray-800">デバイス接続先</h2>
              <div className="mt-1 text-xs text-gray-400">
                <LabelWithHelp label="自動保存" tipKey="deviceAutoSave" className="text-xs text-gray-400" />
              </div>
            </div>

            <div className="flex flex-wrap gap-3">
              <button
                type="button"
                onClick={() => void onScanSerialPorts()}
                disabled={isScanningSerialPorts}
                className="inline-flex items-center gap-2 rounded-md border border-blue-300 bg-blue-50 px-5 py-2.5 text-sm font-medium text-blue-700 transition hover:bg-blue-100 disabled:cursor-not-allowed disabled:opacity-60 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
              >
                <RefreshCw size={16} />
                {isScanningSerialPorts ? "走査中…" : "COM ポートを再走査"}
              </button>
              <button
                type="button"
                onClick={() => void onRefresh()}
                disabled={busyAction !== null}
                className="inline-flex items-center gap-2 rounded-md bg-blue-600 px-5 py-2.5 text-sm font-medium text-white transition hover:bg-blue-700 disabled:cursor-not-allowed disabled:opacity-60 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
              >
                <RefreshCw size={16} />
                登録済みデバイスを再読込
              </button>
            </div>
          </div>

          {autoSaveError && (
            <div
              role="alert"
              aria-live="assertive"
              className="mt-4 flex flex-col gap-3 rounded-md border border-red-200 bg-red-50 px-4 py-3 text-sm text-red-800 sm:flex-row sm:items-center sm:justify-between"
            >
              <span>自動保存に失敗しました: {autoSaveError}</span>
              <button
                type="button"
                onClick={() => void runSaveEndpoints(draftEndpoints)}
                disabled={isSavingEndpoints || busyAction === "save-device-endpoints"}
                className="self-start rounded-md border border-red-300 bg-white px-3 py-1.5 text-sm font-medium text-red-700 transition hover:bg-red-100 disabled:cursor-not-allowed disabled:opacity-60 sm:self-auto focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
              >
                再試行
              </button>
            </div>
          )}

          <div className="mt-6 border-t border-gray-200 pt-6">
            <h3 className="inline-flex items-center gap-1.5 text-sm font-semibold text-gray-800">
              接続候補
              <ManagerHelpTip tipKey="deviceCandidates" />
            </h3>
            {serialPortScanError ? (
              <p role="alert" className="mt-3 text-sm text-red-700">走査できませんでした: {serialPortScanError}</p>
            ) : isScanningSerialPorts ? (
              <p role="status" className="mt-3 text-sm text-gray-500">COM ポートを確認しています…</p>
            ) : availableCandidates.length === 0 ? (
              <p className="mt-3 text-sm text-gray-500">未登録のポートはありません。</p>
            ) : (
              <div className="mt-3 grid gap-3 md:grid-cols-2">
                {availableCandidates.map((candidate) => (
                  <button
                    key={candidate.portName}
                    type="button"
                    onClick={() => selectCandidate(candidate)}
                    className="rounded-md border border-gray-200 bg-gray-50 p-4 text-left text-sm transition hover:border-blue-400 hover:bg-blue-50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
                    aria-label={`${candidate.deviceName} (${candidate.portName}) を接続先に入力`}
                  >
                    <span className="block font-medium text-gray-800">{candidate.deviceName}</span>
                    <span className="block text-gray-600">{candidate.portName} · {candidate.deviceKind} · firmware {candidate.firmwareVersion}</span>
                    {(candidate.product || candidate.manufacturer) && (
                      <span className="block text-gray-500">{[candidate.manufacturer, candidate.product].filter(Boolean).join(" · ")}</span>
                    )}
                    {candidate.vid !== null && candidate.pid !== null && (
                      <span className="block text-gray-500">USB VID:PID {candidate.vid.toString(16).padStart(4, "0")}:{candidate.pid.toString(16).padStart(4, "0")}</span>
                    )}
                    {candidate.serialNumber && <span className="block text-gray-500">Serial: {candidate.serialNumber}</span>}
                  </button>
                ))}
              </div>
            )}
          </div>

          <div className="mt-6 grid gap-4 border-t border-gray-200 pt-6 lg:grid-cols-[minmax(0,1fr)_280px_160px_160px_140px_120px]">
            <label className="flex flex-col gap-2 text-sm text-gray-700">
              <span>表示名</span>
              <input
                value={newEndpoint.name}
                onChange={(event) =>
                  setNewEndpoint((current) => ({ ...current, name: event.target.value }))
                }
                placeholder="Upper hub"
                className="rounded-md border border-gray-300 px-3 py-2 outline-none transition focus:border-blue-500 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
              />
            </label>
            <label className="flex flex-col gap-2 text-sm text-gray-700">
              <span>COM ポート</span>
              <input
                list="serial-port-options"
                value={newEndpoint.address}
                onChange={(event) =>
                  setNewEndpoint((current) => ({ ...current, address: event.target.value }))
                }
                placeholder="/dev/ttys001 または COM3"
                className="rounded-md border border-gray-300 px-3 py-2 outline-none transition focus:border-blue-500 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
              />
              {isNewEndpointDuplicate && (
                <span className="text-xs text-red-700">この COM ポートは登録済みです。</span>
              )}
            </label>
            <label className="flex flex-col gap-2 text-sm text-gray-700">
              <span>Baud Rate</span>
              <select
                value={newEndpoint.baudRate}
                onChange={(event) =>
                  setNewEndpoint((current) => ({
                    ...current,
                    baudRate: Number(event.target.value) || 115200,
                  }))
                }
                className="rounded-md border border-gray-300 px-3 py-2 outline-none transition focus:border-blue-500 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
              >
                {baudRateOptions.map((baudRate) => (
                  <option key={baudRate} value={baudRate}>
                    {baudRate}
                  </option>
                ))}
              </select>
            </label>
            <label className="flex flex-col gap-2 text-sm text-gray-700">
              <LabelWithHelp label="Role Hint" tipKey="endpointRoleHint" />
              <select
                value={newEndpoint.roleHint}
                onChange={(event) =>
                  setNewEndpoint((current) => ({
                    ...current,
                    roleHint: event.target.value as EndpointRoleHint,
                  }))
                }
                className="rounded-md border border-gray-300 px-3 py-2 outline-none transition focus:border-blue-500 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
              >
                <option value="auto">自動</option>
                <option value="direct-device">直結デバイス</option>
                <option value="imcp-hub">IMCP Hub</option>
              </select>
            </label>
            <label className="flex items-end gap-2 pb-2 text-sm text-gray-700">
              <input
                type="checkbox"
                checked={newEndpoint.enabled}
                onChange={(event) =>
                  setNewEndpoint((current) => ({ ...current, enabled: event.target.checked }))
                }
                className="focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
              />
              有効
            </label>
            <button
              type="button"
              onClick={addEndpoint}
              disabled={isNewEndpointDuplicate}
              className="inline-flex h-11 items-center justify-center gap-2 self-end rounded-md border border-dashed border-blue-300 bg-blue-50 px-4 text-sm font-medium text-blue-700 transition hover:bg-blue-100 disabled:cursor-not-allowed disabled:opacity-60 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
            >
              <Plus size={16} />
              追加
            </button>
          </div>

          <div className="mt-6 space-y-3">
            {draftEndpoints.length === 0 ? (
              <div className="rounded-lg border border-dashed border-gray-300 bg-gray-50 p-6 text-sm text-gray-500">
                endpoint がありません。
              </div>
            ) : (
              draftEndpoints.map((endpoint) => (
                <div
                  key={endpoint.id}
                  className="grid gap-4 rounded-lg border border-gray-200 bg-gray-50 p-4 lg:grid-cols-[minmax(0,1fr)_280px_160px_160px_120px_48px]"
                >
                  <input
                    value={endpoint.name}
                    onChange={(event) =>
                      updateEndpoint(endpoint.id, (current) => ({
                        ...current,
                        name: event.target.value,
                      }))
                    }
                    aria-label={`${endpoint.name || endpoint.id} の表示名`}
                    className="rounded-md border border-gray-300 bg-white px-3 py-2 text-sm outline-none transition focus:border-blue-500 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
                  />
                  <input
                    list="serial-port-options"
                    value={endpoint.address}
                    onChange={(event) =>
                      updateEndpoint(endpoint.id, (current) => ({
                        ...current,
                        address: event.target.value,
                      }))
                    }
                    aria-label={`${endpoint.name || endpoint.id} の COM ポート`}
                    placeholder="/dev/ttys001 または COM3"
                    className="rounded-md border border-gray-300 bg-white px-3 py-2 text-sm outline-none transition focus:border-blue-500 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
                  />
                  <select
                    value={endpoint.baudRate}
                    onChange={(event) =>
                      updateEndpoint(endpoint.id, (current) => ({
                        ...current,
                        baudRate: Number(event.target.value) || 115200,
                      }))
                    }
                    aria-label={`${endpoint.name || endpoint.id} の Baud Rate`}
                    className="rounded-md border border-gray-300 bg-white px-3 py-2 text-sm outline-none transition focus:border-blue-500 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
                  >
                    {baudRateOptions.map((baudRate) => (
                      <option key={baudRate} value={baudRate}>
                        {baudRate}
                      </option>
                    ))}
                  </select>
                  <select
                    value={endpoint.roleHint}
                    onChange={(event) =>
                      updateEndpoint(endpoint.id, (current) => ({
                        ...current,
                        roleHint: event.target.value as EndpointRoleHint,
                      }))
                    }
                    aria-label={`${endpoint.name || endpoint.id} の Role Hint`}
                    className="rounded-md border border-gray-300 bg-white px-3 py-2 text-sm outline-none transition focus:border-blue-500 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
                  >
                    <option value="auto">自動</option>
                    <option value="direct-device">直結デバイス</option>
                    <option value="imcp-hub">IMCP Hub</option>
                  </select>
                  <label className="flex items-center gap-2 rounded-md border border-gray-300 bg-white px-3 py-2 text-sm text-gray-700">
                    <input
                      type="checkbox"
                      checked={endpoint.enabled}
                      onChange={(event) =>
                        updateEndpoint(endpoint.id, (current) => ({
                          ...current,
                          enabled: event.target.checked,
                        }))
                      }
                      className="focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
                    />
                    有効
                  </label>
                  <button
                    type="button"
                    onClick={() => removeEndpoint(endpoint.id)}
                    className="inline-flex h-10 items-center justify-center rounded-md border border-red-200 bg-red-50 text-red-700 transition hover:bg-red-100 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
                    aria-label={`${endpoint.name} を削除`}
                  >
                    <Trash2 size={16} />
                  </button>
                </div>
              ))
            )}
          </div>
        </section>

        <section className="rounded-lg border border-gray-200 bg-white p-6 shadow-sm">
          <div>
            <h3 className="text-xl font-semibold text-gray-800">Role 割当</h3>
          </div>
          <div className="mt-6 space-y-3">
            {devices.length === 0 ? (
              <div className="rounded-lg border border-dashed border-gray-300 bg-gray-50 p-6 text-sm text-gray-500">
                検出されたデバイスがありません。
              </div>
            ) : (
              devices.map((device) => (
                <div
                  key={`role:${device.id}`}
                  className="rounded-lg border border-gray-200 bg-gray-50 p-4"
                >
                  <div className="flex flex-col gap-4 lg:flex-row lg:items-start lg:justify-between">
                    <div>
                      <p className="font-medium text-gray-900">{device.displayName}</p>
                      <p className="mt-1 text-sm text-gray-500">
                        {device.endpointName} · {device.endpointAddress}
                      </p>
                      <p className="mt-1 text-xs text-gray-500">
                        {device.deviceKind ?? "Unknown"} ·{" "}
                        <span
                          className={`inline-flex rounded-full border px-2 py-0.5 text-xs font-medium ${deviceStateBadgeClass(device.state)}`}
                        >
                          {device.state}
                        </span>
                      </p>
                    </div>
                    <div className="min-w-[min(100%,20rem)] space-y-3">
                      <select
                        value=""
                        disabled={!device.deviceId || busyAction !== null}
                        onChange={(event) => void addRole(device.deviceId, event.target.value)}
                        aria-label={`${device.displayName} に Role を追加`}
                        className="w-full rounded-md border border-gray-300 bg-white px-3 py-2 text-sm outline-none transition focus:border-blue-500 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 disabled:bg-gray-100"
                      >
                        <option value="">Role を追加</option>
                        {roleDefinitions
                          .filter(
                            (definition) =>
                              !deviceRoleAssignments.some(
                                (entry) =>
                                  entry.deviceId === device.deviceId &&
                                  entry.roleId === definition.roleId,
                              ),
                          )
                          .map((definition) => (
                            <option key={definition.roleId} value={definition.roleId}>
                              {deviceRoleLabels[definition.roleId] ?? definition.roleId}
                            </option>
                          ))}
                      </select>
                      <div className="flex flex-wrap gap-2">
                        {deviceRoleAssignments
                          .filter((entry) => entry.deviceId === device.deviceId)
                          .map((entry) => (
                            <span
                              key={`${entry.deviceId}:${entry.roleId}`}
                              className="inline-flex items-center gap-2 rounded-full border border-blue-200 bg-blue-50 px-3 py-1 text-xs font-medium text-blue-800"
                            >
                              {deviceRoleLabels[entry.roleId] ?? entry.roleId}
                              <button
                                type="button"
                                onClick={() => void removeRole(entry.deviceId, entry.roleId)}
                                disabled={busyAction !== null}
                                className="rounded-sm text-blue-500 hover:text-red-600 disabled:opacity-50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
                                aria-label={`${entry.roleId} の割当を削除`}
                              >
                                ×
                              </button>
                            </span>
                          ))}
                        {deviceRoleAssignments.every((entry) => entry.deviceId !== device.deviceId) && (
                          <span className="text-xs text-gray-500">未割当</span>
                        )}
                      </div>
                    </div>
                  </div>
                </div>
              ))
            )}
          </div>
        </section>

        <section className="rounded-lg border border-gray-200 bg-white p-6 shadow-sm">
          <div className="flex items-center justify-between gap-4">
            <div>
              <h3 className="text-xl font-semibold text-gray-800">検出されたデバイス</h3>
            </div>
            <div className="rounded-full border border-gray-200 bg-gray-100 px-4 py-2 text-sm text-gray-700">
              {devices.length} デバイス
            </div>
          </div>

          <div className="mt-6 grid gap-4 md:grid-cols-2 xl:grid-cols-3">
            {devices.length === 0 ? (
              <div className="rounded-lg border border-dashed border-gray-300 bg-gray-50 p-8 text-sm text-gray-500">
                登録済み endpoint から応答した IMCP/HCP デバイスはありません。
              </div>
            ) : (
              devices.map((device) => (
                <section
                  key={device.id}
                  className="rounded-lg border border-gray-200 bg-white p-6 text-gray-900 shadow-sm"
                >
                  <div className="flex items-start justify-between gap-4">
                    <div className="flex items-center gap-3">
                      <div className="rounded-lg bg-gray-100 p-3 text-blue-600">
                        {device.connectionKind === "hub-child" ? (
                          <Waypoints size={20} />
                        ) : (
                          <Cpu size={20} />
                        )}
                      </div>
                      <div>
                        <h4 className="font-semibold text-gray-800">{device.displayName}</h4>
                        <p className="text-sm text-gray-500">
                          {device.endpointName} · {device.endpointAddress}
                        </p>
                        {device.gatewayDisplayName && (
                          <p className="mt-1 text-xs font-medium text-blue-600">
                            経由: {device.gatewayDisplayName}
                          </p>
                        )}
                      </div>
                    </div>
                    <span
                      className={`rounded-full border px-3 py-1 text-xs font-medium ${deviceStateBadgeClass(device.state)}`}
                    >
                      {device.state}
                    </span>
                  </div>

                  <div className="mt-5 grid gap-3 text-sm text-gray-700">
                    <div className="flex items-center justify-between rounded-lg border border-gray-200 bg-gray-50 px-4 py-3">
                      <span>接続</span>
                      <span className="capitalize">{device.connectionKind}</span>
                    </div>
                    <div className="flex items-center justify-between rounded-lg border border-gray-200 bg-gray-50 px-4 py-3">
                      <span>プロトコル</span>
                      <span className="inline-flex items-center gap-2">
                        <Cable size={14} />
                        {device.protocol}
                      </span>
                    </div>
                    <div className="flex items-center justify-between rounded-lg border border-gray-200 bg-gray-50 px-4 py-3">
                      <span>デバイス種別</span>
                      <span>{device.deviceKind ?? "不明"}</span>
                    </div>
                    <div className="flex items-center justify-between rounded-lg border border-gray-200 bg-gray-50 px-4 py-3">
                      <span>ファームウェア</span>
                      <span>{device.firmwareVersion ?? "不明"}</span>
                    </div>
                    <details className="rounded-lg border border-gray-200 bg-gray-50 px-4 py-3">
                      <summary className="cursor-pointer font-medium text-gray-800">技術詳細</summary>
                      <div className="mt-3 grid gap-3">
                        <div className="flex items-center justify-between rounded-lg border border-gray-200 bg-white px-4 py-3">
                          <span>トランスポート</span>
                          <span>{device.endpointTransport}</span>
                        </div>
                        <div className="flex items-center justify-between rounded-lg border border-gray-200 bg-white px-4 py-3">
                          <span>Role Hint</span>
                          <span>{roleHintLabels[(draftEndpoints.find((entry) => entry.id === device.endpointId)?.roleHint ?? "auto") as EndpointRoleHint]}</span>
                        </div>
                        <div className="flex items-center justify-between rounded-lg border border-gray-200 bg-white px-4 py-3">
                          <span>識別子</span>
                          <span className="truncate pl-4 text-right">{device.id}</span>
                        </div>
                        <div className="flex items-center justify-between rounded-lg border border-gray-200 bg-white px-4 py-3">
                          <span>Device ID</span>
                          <span className="truncate pl-4 text-right">{device.deviceId ?? "不明"}</span>
                        </div>
                        <div className="flex items-center justify-between rounded-lg border border-gray-200 bg-white px-4 py-3">
                          <span>IMCP アドレス</span>
                          <span>{device.assignedAddress ?? "—"}</span>
                        </div>
                        <div className="flex items-center justify-between rounded-lg border border-gray-200 bg-white px-4 py-3">
                          <span>HCP バージョン</span>
                          <span>{device.protocolVersion ?? "—"}</span>
                        </div>
                        <div className="flex items-center justify-between rounded-lg border border-gray-200 bg-white px-4 py-3">
                          <span>能力</span>
                          <span className="pl-4 text-right">
                            {device.displays !== null && device.controls !== null
                              ? `表示 ${device.displays} / 操作 ${device.controls}`
                              : "不明"}
                          </span>
                        </div>
                        <div className="flex items-center justify-between rounded-lg border border-gray-200 bg-white px-4 py-3">
                          <span>機能</span>
                          <span className="truncate pl-4 text-right">{device.features ?? "不明"}</span>
                        </div>
                      </div>
                    </details>
                  </div>
                </section>
              ))
            )}
          </div>
        </section>
      </div>
    </div>
  );
};

export default DeviceSettings;
