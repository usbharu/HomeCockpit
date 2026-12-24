import type {
  AdapterControlDefinition,
  AdapterControlMapping,
  AdapterInputDefinition,
  AdapterMappingConfig,
  AdapterProfile,
  EventKind,
} from "@/lib/manager-types";

export function isMomentaryInput(input: AdapterInputDefinition): boolean {
  return (
    input.interface === "set_state" &&
    input.maxValue === 1 &&
    input.argumentOptions.some((option) => option.value === "0") &&
    input.argumentOptions.some((option) => option.value === "1")
  );
}

export function preferredInput(control: AdapterControlDefinition): AdapterInputDefinition | null {
  return (
    control.inputs.find(isMomentaryInput) ??
    control.inputs.find(
      (input) => input.interface === "action" && input.argumentOptions.length > 0,
    ) ??
    control.inputs.find((input) => input.argumentOptions.length > 0) ??
    control.inputs[0] ??
    null
  );
}

export function buildInputParameters(
  adapterId: string,
  profileId: string,
  control: AdapterControlDefinition,
  input: AdapterInputDefinition,
  argument: string,
): Record<string, string> {
  const parameters: Record<string, string> = {
    identifier: control.controlId,
    argument,
    argumentMode: argument === "$event-value" ? "event-value" : "fixed",
    referenceAdapter: adapterId,
    referenceProfile: profileId,
    referenceCategory: control.category,
    referenceControl: control.controlId,
    referenceInput: input.inputId,
    referenceInterface: input.interface,
  };
  if (input.maxValue !== null) {
    parameters.maxValue = String(input.maxValue);
  }
  if (input.suggestedStep !== null) {
    parameters.suggestedStep = String(input.suggestedStep);
  }
  return parameters;
}

export function buildControlMappings(
  roleId: string,
  logicalControlId: string,
  adapterId: string,
  profileId: string,
  control: AdapterControlDefinition,
  input: AdapterInputDefinition,
  momentaryMode: "pulse" | "hold" = "pulse",
): AdapterControlMapping[] {
  if (isMomentaryInput(input)) {
    if (momentaryMode === "pulse") {
      const parameters = buildInputParameters(adapterId, profileId, control, input, "1");
      parameters.releaseArgument = "0";
      return [{
        roleId,
        logicalControlId,
        eventKind: "button-pushed",
        action: {
          actionId: "control-pulse",
          parameters,
        },
      }];
    }
    return [
      { eventKind: "button-down" as EventKind, argument: "1" },
      { eventKind: "button-up" as EventKind, argument: "0" },
    ].map(({ eventKind, argument }) => ({
      roleId,
      logicalControlId,
      eventKind,
      action: {
        actionId: "control-command",
        parameters: buildInputParameters(adapterId, profileId, control, input, argument),
      },
    }));
  }

  const firstOption = input.argumentOptions[0];
  if (!firstOption) {
    return [];
  }
  const parameters = buildInputParameters(adapterId, profileId, control, input, firstOption.value);
  parameters.argumentMode = "fixed";
  return [{
    roleId,
    logicalControlId,
    eventKind: "button-pushed",
    action: {
      actionId: "control-command",
      parameters,
    },
  }];
}

export function buildDefaultConfig(
  adapterId: string,
  profile: AdapterProfile,
  aircraftName: string,
): AdapterMappingConfig {
  const mappings = profile.roleBindings.flatMap((binding) =>
    profile.controls
      .filter((control) => control.category === binding.category)
      .map((control, index) => ({ control, input: preferredInput(control), index }))
      .filter(
        (entry): entry is {
          control: AdapterControlDefinition;
          input: AdapterInputDefinition;
          index: number;
        } => entry.input !== null && entry.input.argumentOptions.length > 0,
      )
      .flatMap(({ control, input, index }) =>
        buildControlMappings(
          binding.roleId,
          `button-${index}`,
          adapterId,
          profile.profileId,
          control,
          input,
        ),
      ),
  );

  return {
    adapterId,
    profileId: profile.profileId,
    aircraftName,
    profileLabel: profile.label,
    mappings,
    outputMappings: [],
  };
}
