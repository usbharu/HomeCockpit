import assert from "node:assert/strict";
import test from "node:test";

import { defaultSnapshot } from "@/lib/manager-types";
import {
  beginSnapshotRefresh,
  bumpSnapshotSliceVersion,
  createSnapshotSyncState,
  isLatestSnapshotRefresh,
  mergeSnapshotResponse,
  snapshotSliceVersions,
  subscribeTauriListeners,
  type Unlisten,
} from "@/lib/snapshot-sync";

function cloneSnapshot() {
  return structuredClone(defaultSnapshot);
}

test("mergeSnapshotResponse keeps slices updated by partial events during a request", () => {
  const state = createSnapshotSyncState();
  const versionsBeforeRequest = snapshotSliceVersions(state);

  const current = cloneSnapshot();
  current.devices = [
    {
      id: "device-new",
      connectionKind: "direct",
      gatewayId: null,
      gatewayDisplayName: null,
      endpointId: "endpoint-1",
      endpointName: "Upper hub",
      endpointTransport: "serial",
      endpointAddress: "/dev/ttys001",
      displayName: "Upper hub device",
      firmwareVersion: "1.0.0",
      state: "connected",
      protocol: "HCP",
      assignedAddress: 2,
      deviceKind: "upper-panel-ddi",
      protocolVersion: 2,
      deviceId: "device-new",
      displays: 1,
      controls: 2,
      features: "lights",
      deviceKindId: "upper-panel-ddi",
    },
  ];
  current.dcsbiosStatus = {
    ...current.dcsbiosStatus,
    connectionState: "receiving",
    totalPackets: 42,
  };
  current.falconBmsStatus = {
    ...current.falconBmsStatus,
    connectionState: "receiving",
    totalUpdates: 12,
  };

  bumpSnapshotSliceVersion(state, "devices");
  bumpSnapshotSliceVersion(state, "dcsbiosStatus");
  bumpSnapshotSliceVersion(state, "falconBmsStatus");

  const incoming = cloneSnapshot();
  incoming.adapterCatalog = {
    state: "loaded",
    adapters: [
      {
        adapterId: "dcs-bios",
        label: "DCS-BIOS",
        profiles: [],
      },
    ],
    error: null,
  };
  incoming.dcsbiosConfig = {
    ...incoming.dcsbiosConfig,
    exportHost: "10.0.0.5",
    exportPort: 5011,
  };
  incoming.mcpConfig = { enabled: true, port: 9000 };
  incoming.logs = [
    { id: 1, at: "2026-01-01T00:00:00Z", level: "INFO", source: "test", message: "stale" },
  ];
  incoming.devices = [];
  incoming.dcsbiosStatus = { ...defaultSnapshot.dcsbiosStatus, connectionState: "stopped" };
  incoming.falconBmsStatus = { ...defaultSnapshot.falconBmsStatus, connectionState: "stopped" };

  const merged = mergeSnapshotResponse(
    current,
    incoming,
    versionsBeforeRequest,
    snapshotSliceVersions(state),
  );

  assert.deepEqual(merged.devices, current.devices);
  assert.deepEqual(merged.dcsbiosStatus, current.dcsbiosStatus);
  assert.deepEqual(merged.falconBmsStatus, current.falconBmsStatus);
  assert.deepEqual(merged.adapterCatalog, incoming.adapterCatalog);
  assert.deepEqual(merged.dcsbiosConfig, incoming.dcsbiosConfig);
  assert.deepEqual(merged.mcpConfig, incoming.mcpConfig);
  assert.deepEqual(merged.logs, incoming.logs);
});

test("mergeSnapshotResponse applies incoming values for slices without newer events", () => {
  const state = createSnapshotSyncState();
  const versionsBeforeRequest = snapshotSliceVersions(state);
  const current = cloneSnapshot();
  current.logs = [
    { id: 1, at: "2026-01-01T00:00:00Z", level: "INFO", source: "event", message: "new" },
  ];
  const incoming = cloneSnapshot();
  incoming.logs = [
    { id: 2, at: "2026-01-01T00:00:00Z", level: "INFO", source: "snapshot", message: "from snapshot" },
  ];
  incoming.deviceEndpoints = [
    {
      id: "endpoint-1",
      name: "Upper hub",
      transport: "serial",
      address: "/dev/ttys001",
      enabled: true,
      baudRate: 115200,
      roleHint: "auto",
    },
  ];

  const merged = mergeSnapshotResponse(
    current,
    incoming,
    versionsBeforeRequest,
    snapshotSliceVersions(state),
  );

  assert.deepEqual(merged.logs, incoming.logs);
  assert.deepEqual(merged.deviceEndpoints, incoming.deviceEndpoints);
});

test("beginSnapshotRefresh discards stale refresh ids", () => {
  const state = createSnapshotSyncState();
  const firstRefreshId = beginSnapshotRefresh(state);
  const secondRefreshId = beginSnapshotRefresh(state);

  assert.equal(isLatestSnapshotRefresh(state, firstRefreshId), false);
  assert.equal(isLatestSnapshotRefresh(state, secondRefreshId), true);
});

test("subscribeTauriListeners unlistens subscriptions that resolve after disposal", async () => {
  const unlistened: string[] = [];
  let resolveLate!: (unlisten: Unlisten) => void;
  const lateRegistration = new Promise<Unlisten>((resolve) => {
    resolveLate = resolve;
  });

  const dispose = subscribeTauriListeners([
    () =>
      Promise.resolve(() => {
        unlistened.push("resolved-before-dispose");
      }),
    () => lateRegistration,
  ]);

  await new Promise((resolve) => setImmediate(resolve));
  dispose();
  assert.deepEqual(unlistened, ["resolved-before-dispose"]);

  resolveLate(() => {
    unlistened.push("resolved-after-dispose");
  });
  await new Promise((resolve) => setImmediate(resolve));

  assert.deepEqual(unlistened, ["resolved-before-dispose", "resolved-after-dispose"]);
});

test("subscribeTauriListeners keeps tracking other listeners when one registration fails", async () => {
  const unlistened: string[] = [];
  const dispose = subscribeTauriListeners([
    () => Promise.reject(new Error("listen failed")),
    () =>
      Promise.resolve(() => {
        unlistened.push("second");
      }),
    () => {
      throw new Error("sync failure");
    },
    () =>
      Promise.resolve(() => {
        unlistened.push("third");
      }),
  ]);

  await new Promise((resolve) => setImmediate(resolve));
  dispose();

  assert.deepEqual(unlistened.sort(), ["second", "third"]);
});
