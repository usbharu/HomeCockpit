import assert from "node:assert/strict";
import test from "node:test";

import {
  buildControlMappings,
  buildDefaultConfig,
  buildInputParameters,
  isMomentaryInput,
  preferredInput,
} from "@/lib/adapter-mapping-helpers";
import type {
  AdapterControlDefinition,
  AdapterInputDefinition,
  AdapterProfile,
} from "@/lib/manager-types";

function makeInput(overrides: Partial<AdapterInputDefinition> = {}): AdapterInputDefinition {
  return {
    inputId: "input",
    interface: "action",
    description: "input",
    maxValue: null,
    suggestedStep: null,
    argumentOptions: [{ value: "1", label: "On" }],
    supportsEventValue: false,
    ...overrides,
  };
}

function makeControl(
  controlId: string,
  category: string,
  inputs: AdapterInputDefinition[],
): AdapterControlDefinition {
  return {
    category,
    controlId,
    controlType: "button",
    description: `${controlId} description`,
    positions: ["0", "1"],
    inputs,
    outputs: [],
  };
}

function makeProfile(
  controls: AdapterControlDefinition[],
  roleBindings: AdapterProfile["roleBindings"] = [{ roleId: "left-ddi", category: "mfd" }],
): AdapterProfile {
  return {
    profileId: "test-profile",
    label: "Test Profile",
    controlCount: controls.length,
    aircraftNames: ["F-16C_50"],
    roleBindings,
    controls,
  };
}

test("isMomentaryInput requires set_state maxValue 1 and both 0 and 1 options", () => {
  const momentary = makeInput({
    interface: "set_state",
    maxValue: 1,
    argumentOptions: [
      { value: "1", label: "On" },
      { value: "0", label: "Off" },
    ],
  });
  assert.equal(isMomentaryInput(momentary), true);
  assert.equal(isMomentaryInput({ ...momentary, maxValue: 2 }), false);
  assert.equal(isMomentaryInput({ ...momentary, interface: "action" }), false);
  assert.equal(
    isMomentaryInput({
      ...momentary,
      argumentOptions: [{ value: "1", label: "On" }],
    }),
    false,
  );
});

test("buildDefaultConfig preserves category-relative button index when controls without inputs are skipped", () => {
  const profile = makeProfile([
    makeControl("no-input", "mfd", []),
    makeControl("action-control", "mfd", [
      makeInput({
        inputId: "action-input",
        interface: "action",
        argumentOptions: [{ value: "1", label: "On" }],
      }),
    ]),
    makeControl("momentary-control", "mfd", [
      makeInput({
        inputId: "momentary-input",
        interface: "set_state",
        maxValue: 1,
        argumentOptions: [
          { value: "0", label: "Off" },
          { value: "1", label: "On" },
        ],
      }),
    ]),
    makeControl("empty-options", "mfd", [
      makeInput({ inputId: "empty", argumentOptions: [] }),
    ]),
    makeControl("other-category", "other", [
      makeInput({ inputId: "other-input", argumentOptions: [{ value: "1", label: "On" }] }),
    ]),
  ]);

  const config = buildDefaultConfig("dcs-bios", profile, "F-16C_50");

  assert.equal(config.adapterId, "dcs-bios");
  assert.equal(config.profileId, "test-profile");
  assert.equal(config.aircraftName, "F-16C_50");
  assert.equal(config.profileLabel, "Test Profile");
  assert.deepEqual(config.outputMappings, []);
  assert.deepEqual(
    config.mappings.map((mapping) => mapping.logicalControlId),
    ["button-1", "button-2"],
  );
});

test("buildDefaultConfig prefers momentary input, then action input with options, then any non-empty options", () => {
  const momentary = makeInput({
    inputId: "momentary",
    interface: "set_state",
    maxValue: 1,
    argumentOptions: [
      { value: "0", label: "Off" },
      { value: "1", label: "On" },
    ],
  });
  const action = makeInput({
    inputId: "action",
    interface: "action",
    argumentOptions: [{ value: "action-value", label: "Action" }],
  });
  const generic = makeInput({
    inputId: "generic",
    interface: "set_state",
    argumentOptions: [{ value: "generic-value", label: "Generic" }],
  });
  const empty = makeInput({
    inputId: "empty",
    interface: "action",
    argumentOptions: [],
  });

  const momentaryControl = makeControl("momentary-control", "mfd", [empty, action, momentary]);
  const actionControl = makeControl("action-control", "mfd", [empty, generic, action]);
  const fallbackControl = makeControl("fallback-control", "mfd", [empty, generic]);
  const noInputControl = makeControl("no-input-control", "mfd", [empty]);

  assert.equal(preferredInput(momentaryControl), momentary);
  assert.equal(preferredInput(actionControl), action);
  assert.equal(preferredInput(fallbackControl), generic);
  assert.equal(preferredInput(noInputControl), empty);

  const profile = makeProfile([momentaryControl, actionControl, fallbackControl, noInputControl]);
  const config = buildDefaultConfig("dcs-bios", profile, "F-16C_50");

  const byControl = (controlId: string) =>
    config.mappings.find((mapping) => mapping.logicalControlId === controlId);

  const momentaryMapping = byControl("button-0");
  assert.equal(momentaryMapping?.eventKind, "button-pushed");
  assert.equal(momentaryMapping?.action.actionId, "control-pulse");
  assert.equal(momentaryMapping?.action.parameters.argument, "1");
  assert.equal(momentaryMapping?.action.parameters.releaseArgument, "0");
  assert.equal(momentaryMapping?.action.parameters.referenceInput, "momentary");

  const actionMapping = byControl("button-1");
  assert.equal(actionMapping?.action.actionId, "control-command");
  assert.equal(actionMapping?.action.parameters.argument, "action-value");
  assert.equal(actionMapping?.action.parameters.referenceInput, "action");

  const fallbackMapping = byControl("button-2");
  assert.equal(fallbackMapping?.action.actionId, "control-command");
  assert.equal(fallbackMapping?.action.parameters.argument, "generic-value");
  assert.equal(fallbackMapping?.action.parameters.referenceInput, "generic");

  assert.equal(byControl("button-3"), undefined);
});

test("buildDefaultConfig parameters match Rust build_profile_adapter_mapping", () => {
  const profile: AdapterProfile = {
    profileId: "custom-profile",
    label: "Custom Profile",
    controlCount: 2,
    aircraftNames: ["F-16C_50"],
    roleBindings: [{ roleId: "left-ddi", category: "mfd" }],
    controls: [
      makeControl("momentary-button", "mfd", [
        makeInput({
          inputId: "momentary-input",
          interface: "set_state",
          description: "Momentary",
          maxValue: 1,
          suggestedStep: 3200,
          argumentOptions: [
            { value: "0", label: "Off" },
            { value: "1", label: "On" },
          ],
        }),
      ]),
      makeControl("action-button", "mfd", [
        makeInput({
          inputId: "action-input",
          interface: "action",
          description: "Action",
          maxValue: 65535,
          suggestedStep: 100,
          argumentOptions: [{ value: "$event-value", label: "Event Value" }],
          supportsEventValue: true,
        }),
      ]),
    ],
  };

  const config = buildDefaultConfig("dcs-bios", profile, "F-16C_50");

  assert.deepEqual(config.mappings, [
    {
      roleId: "left-ddi",
      logicalControlId: "button-0",
      eventKind: "button-pushed",
      action: {
        actionId: "control-pulse",
        parameters: {
          identifier: "momentary-button",
          argument: "1",
          argumentMode: "fixed",
          referenceAdapter: "dcs-bios",
          referenceProfile: "custom-profile",
          referenceCategory: "mfd",
          referenceControl: "momentary-button",
          referenceInput: "momentary-input",
          referenceInterface: "set_state",
          maxValue: "1",
          suggestedStep: "3200",
          releaseArgument: "0",
        },
      },
    },
    {
      roleId: "left-ddi",
      logicalControlId: "button-1",
      eventKind: "button-pushed",
      action: {
        actionId: "control-command",
        parameters: {
          identifier: "action-button",
          argument: "$event-value",
          argumentMode: "fixed",
          referenceAdapter: "dcs-bios",
          referenceProfile: "custom-profile",
          referenceCategory: "mfd",
          referenceControl: "action-button",
          referenceInput: "action-input",
          referenceInterface: "action",
          maxValue: "65535",
          suggestedStep: "100",
        },
      },
    },
  ]);
});

test("buildControlMappings supports momentary hold mode and buildInputParameters supports event-value", () => {
  const control = makeControl("encoder", "mfd", []);
  const momentary = makeInput({
    inputId: "momentary",
    interface: "set_state",
    maxValue: 1,
    argumentOptions: [
      { value: "0", label: "Off" },
      { value: "1", label: "On" },
    ],
  });

  const holdMappings = buildControlMappings(
    "left-ddi",
    "button-0",
    "dcs-bios",
    "test-profile",
    control,
    momentary,
    "hold",
  );
  assert.deepEqual(
    holdMappings.map((mapping) => [mapping.eventKind, mapping.action.actionId, mapping.action.parameters.argument]),
    [
      ["button-down", "control-command", "1"],
      ["button-up", "control-command", "0"],
    ],
  );

  const eventParameters = buildInputParameters(
    "dcs-bios",
    "test-profile",
    control,
    makeInput({
      inputId: "event-input",
      interface: "action",
      maxValue: 3,
      suggestedStep: null,
      supportsEventValue: true,
    }),
    "$event-value",
  );
  assert.equal(eventParameters.argumentMode, "event-value");
  assert.equal(eventParameters.maxValue, "3");
  assert.equal("suggestedStep" in eventParameters, false);
});
