import assert from "node:assert/strict";
import test from "node:test";

import {
  findAdapterProfileForAdapterAircraft,
  findAdapterProfileForAircraft,
  getImplementedRoleControls,
  getPhysicalControlCatalog,
  normalizeAircraftName,
} from "@/lib/control-catalog";
import type { AdapterCatalog, RoleDefinition } from "@/lib/manager-types";

test("normalizeAircraftName matches Rust normalization boundaries", () => {
  assert.equal(normalizeAircraftName("  F-16C_50  "), "f16c50");
  assert.equal(normalizeAircraftName("F/A-18C hornet"), "fa18chornet");
  assert.equal(normalizeAircraftName("F-16C\tbl.50"), "f16c\tbl.50");
  assert.equal(normalizeAircraftName("  F-16C \n"), "f16c");
  assert.equal(normalizeAircraftName("ÄBC"), "Äbc");
  assert.equal(normalizeAircraftName(""), "");
});

test("findAdapterProfileForAircraft normalizes names from both sides", () => {
  const catalog: AdapterCatalog = {
    state: "loaded",
    error: null,
    adapters: [
      {
        adapterId: "dcs-bios",
        label: "DCS-BIOS",
        profiles: [
          {
            profileId: "fa-18c",
            label: "FA-18C Hornet",
            controlCount: 1,
            aircraftNames: ["F/A-18C hornet"],
            roleBindings: [{ roleId: "left-ddi", category: "mfd" }],
            controls: [],
          },
          {
            profileId: "f-16c-50",
            label: "F-16C_50",
            controlCount: 1,
            aircraftNames: ["F-16C_50", "F-16C"],
            roleBindings: [{ roleId: "right-ddi", category: "mfd" }],
            controls: [],
          },
        ],
      },
    ],
  };

  const matched = findAdapterProfileForAircraft(catalog, "f-16c-50");
  assert.equal(matched?.adapter.adapterId, "dcs-bios");
  assert.equal(matched?.profile.profileId, "f-16c-50");

  assert.equal(findAdapterProfileForAircraft(catalog, "F/A-18C_HORNET")?.profile.profileId, "fa-18c");
  assert.equal(findAdapterProfileForAircraft(catalog, null), null);
  assert.equal(findAdapterProfileForAircraft(catalog, "unknown-aircraft"), null);
});

test("findAdapterProfileForAdapterAircraft prefers explicit matches over Falcon BMS F-16 fallback", () => {
  const catalog: AdapterCatalog = {
    state: "loaded",
    error: null,
    adapters: [
      {
        adapterId: "falcon-bms",
        label: "Falcon BMS",
        profiles: [
          {
            profileId: "F-16C_50",
            label: "F-16C Block 50 MFD",
            controlCount: 1,
            aircraftNames: ["F-16C-50"],
            roleBindings: [{ roleId: "left-ddi", category: "MFD Left" }],
            controls: [],
          },
          {
            profileId: "f-16c-custom",
            label: "Custom F-16C",
            controlCount: 1,
            aircraftNames: ["F-16C-52 ROKAF"],
            roleBindings: [{ roleId: "left-ddi", category: "MFD Left" }],
            controls: [],
          },
        ],
      },
      {
        adapterId: "dcs-bios",
        label: "DCS-BIOS",
        profiles: [
          {
            profileId: "F-16C_50",
            label: "DCS F-16C",
            controlCount: 1,
            aircraftNames: ["F-16C_50"],
            roleBindings: [{ roleId: "left-ddi", category: "MFD Left" }],
            controls: [],
          },
        ],
      },
    ],
  };

  assert.equal(
    findAdapterProfileForAdapterAircraft(catalog, "falcon-bms", "F-16C-52 ROKAF")?.profile.profileId,
    "f-16c-custom",
  );
  assert.equal(
    findAdapterProfileForAdapterAircraft(catalog, "falcon-bms", "F-16C-40")?.profile.profileId,
    "F-16C_50",
  );
  assert.equal(
    findAdapterProfileForAdapterAircraft(catalog, "dcs-bios", "F-16C-40"),
    null,
  );
});

test("getPhysicalControlCatalog builds fixed catalogs only for known device kinds", () => {
  assert.deepEqual(getPhysicalControlCatalog(null, 4), []);
  assert.deepEqual(getPhysicalControlCatalog("upper-panel-ddi", null), []);
  assert.deepEqual(getPhysicalControlCatalog("upper-panel-ddi", 0), []);
  assert.deepEqual(getPhysicalControlCatalog("unknown", 4), []);

  const upperPanel = getPhysicalControlCatalog("upper-panel-ddi", 6);
  assert.equal(upperPanel.length, 6);
  assert.deepEqual(upperPanel[0], {
    physicalControlId: 0,
    label: "Button 1",
    description: "Matrix row 1, column 1",
    supportedEvents: ["button-down", "button-up", "button-pushed"],
  });
  assert.deepEqual(upperPanel[5], {
    physicalControlId: 5,
    label: "Button 6",
    description: "Matrix row 2, column 1",
    supportedEvents: ["button-down", "button-up", "button-pushed"],
  });

  const buttonPanel = getPhysicalControlCatalog("button-panel", 2);
  assert.equal(buttonPanel.length, 2);
  assert.equal(buttonPanel[1].label, "Control 2");
  assert.ok(buttonPanel[1].supportedEvents.includes("encoder-delta"));
  assert.ok(buttonPanel[1].supportedEvents.includes("toggle-on"));
});

test("getImplementedRoleControls preserves explicit controls or derives from control count", () => {
  assert.deepEqual(getImplementedRoleControls(null, 4), []);

  const explicitRole: RoleDefinition = {
    roleId: "left-ddi",
    version: 1,
    controls: [
      {
        logicalControlId: "custom",
        label: "Custom",
        supportedEvents: ["button-pushed"],
      },
    ],
  };
  assert.deepEqual(getImplementedRoleControls(explicitRole, 4), explicitRole.controls);

  const derivedRole: RoleDefinition = {
    roleId: "right-ddi",
    version: 1,
    controls: [],
  };
  assert.deepEqual(getImplementedRoleControls(derivedRole, 0), []);
  assert.deepEqual(getImplementedRoleControls(derivedRole, 2), [
    {
      logicalControlId: "button-0",
      label: "Button 1",
      supportedEvents: ["button-down", "button-up", "button-pushed"],
    },
    {
      logicalControlId: "button-1",
      label: "Button 2",
      supportedEvents: ["button-down", "button-up", "button-pushed"],
    },
  ]);
});
