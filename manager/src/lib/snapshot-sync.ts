import type { AppSnapshot } from "@/lib/manager-types";

export const SNAPSHOT_VERSIONED_SLICES = [
  "dcsbiosStatus",
  "falconBmsStatus",
  "mcpStatus",
  "logs",
  "devices",
  "deviceEndpoints",
  "deviceRoleAssignments",
  "adapterMappings",
  "learnSession",
] as const;

export type SnapshotVersionedSlice = (typeof SNAPSHOT_VERSIONED_SLICES)[number];

export type SnapshotSliceVersions = Record<SnapshotVersionedSlice, number>;

export type SnapshotSyncState = {
  versions: SnapshotSliceVersions;
  latestRefreshId: number;
};

export function createSnapshotSyncState(): SnapshotSyncState {
  return {
    versions: {
      dcsbiosStatus: 0,
      falconBmsStatus: 0,
      mcpStatus: 0,
      logs: 0,
      devices: 0,
      deviceEndpoints: 0,
      deviceRoleAssignments: 0,
      adapterMappings: 0,
      learnSession: 0,
    },
    latestRefreshId: 0,
  };
}

export function bumpSnapshotSliceVersion(
  state: SnapshotSyncState,
  slice: SnapshotVersionedSlice,
): void {
  state.versions[slice] += 1;
}

export function snapshotSliceVersions(state: SnapshotSyncState): SnapshotSliceVersions {
  return { ...state.versions };
}

export function beginSnapshotRefresh(state: SnapshotSyncState): number {
  state.latestRefreshId += 1;
  return state.latestRefreshId;
}

export function isLatestSnapshotRefresh(state: SnapshotSyncState, refreshId: number): boolean {
  return state.latestRefreshId === refreshId;
}

/**
 * Merge a full snapshot response while preserving slices that already received a
 * newer partial event after the request started.
 */
export function mergeSnapshotResponse(
  current: AppSnapshot,
  incoming: AppSnapshot,
  versionsBeforeRequest: SnapshotSliceVersions,
  versionsNow: SnapshotSliceVersions,
): AppSnapshot {
  const updated = (slice: SnapshotVersionedSlice) =>
    versionsNow[slice] !== versionsBeforeRequest[slice];

  return {
    ...incoming,
    dcsbiosStatus: updated("dcsbiosStatus") ? current.dcsbiosStatus : incoming.dcsbiosStatus,
    falconBmsStatus: updated("falconBmsStatus")
      ? current.falconBmsStatus
      : incoming.falconBmsStatus,
    mcpStatus: updated("mcpStatus") ? current.mcpStatus : incoming.mcpStatus,
    logs: updated("logs") ? current.logs : incoming.logs,
    devices: updated("devices") ? current.devices : incoming.devices,
    deviceEndpoints: updated("deviceEndpoints")
      ? current.deviceEndpoints
      : incoming.deviceEndpoints,
    deviceRoleAssignments: updated("deviceRoleAssignments")
      ? current.deviceRoleAssignments
      : incoming.deviceRoleAssignments,
    adapterMappings: updated("adapterMappings")
      ? current.adapterMappings
      : incoming.adapterMappings,
    learnSession: updated("learnSession") ? current.learnSession : incoming.learnSession,
  };
}

export type Unlisten = () => void | Promise<void>;

export type ListenerSubscription = () => Promise<Unlisten>;

function safeUnlisten(unlisten: Unlisten): void {
  try {
    void Promise.resolve(unlisten()).catch(() => undefined);
  } catch {
    // Cleanup failures must not leak other listener registrations.
  }
}

/**
 * Track each asynchronous listen() registration individually. A registration that
 * resolves after disposal is unlistened immediately, and one rejected registration
 * does not prevent the remaining listeners from being cleaned up.
 */
export function subscribeTauriListeners(
  subscriptions: readonly ListenerSubscription[],
): () => void {
  let disposed = false;
  const activeUnlisteners: Unlisten[] = [];

  for (const subscription of subscriptions) {
    let pending: Promise<Unlisten>;
    try {
      pending = subscription();
    } catch {
      continue;
    }
    void pending.then(
      (unlisten) => {
        if (disposed) {
          safeUnlisten(unlisten);
        } else {
          activeUnlisteners.push(unlisten);
        }
      },
      () => {
        // Registration failed; keep the remaining subscriptions tracked.
      },
    );
  }

  return () => {
    if (disposed) {
      return;
    }
    disposed = true;
    for (const unlisten of activeUnlisteners.splice(0)) {
      safeUnlisten(unlisten);
    }
  };
}
