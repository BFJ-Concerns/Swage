import { settingsControls } from "./protocol/settings-controls";
import type { SaveSettingsRequest } from "./protocol/SaveSettingsRequest";
import type { RuntimeSettings } from "./protocol/RuntimeSettings";

// A renderer handles only schema shapes it understands. A new kind of field
// needs a matching editor and draft check before it joins the Settings panel.
interface FieldLabels {
  title: string;
  description: string;
  "x-input-label"?: string;
  "x-quantity"?: string;
  "x-settings-levels": readonly string[];
}

// JSON Schema includes "null" in a scalar's types when clearing its input unsets it.
type ScalarType<T extends string> = T | readonly (T | "null")[];
type IntegerField = FieldLabels & {
  type: ScalarType<"integer">; minimum?: number; maximum?: number; default: number | null;
};
type TextField = FieldLabels & {
  type: ScalarType<"string">; enum?: readonly (string | null)[]; default: string | null;
};
type Field = IntegerField | TextField;

export function isIntegerField(field: Field): field is IntegerField {
  return field.type === "integer" || (Array.isArray(field.type) && field.type.includes("integer"));
}

function canClear(field: Field): boolean {
  return Array.isArray(field.type) && field.type.includes("null");
}

export function scalarInputValue(field: Field, input: HTMLInputElement | HTMLSelectElement) {
  if (input.value === "" && !input.validity.badInput && canClear(field)) return null;
  return input instanceof HTMLInputElement && input.type === "number" ? input.valueAsNumber : input.value;
}

const generalSections = settingsControls
  .filter(({ saveRoute }) => saveRoute === "general")
  .map(({ section, panel, fields }) => ({
    section, panel,
    fields: Object.fromEntries(Object.entries(fields).filter(([, field]) =>
      !("x-settings-save-route" in field) || field["x-settings-save-route"] === "general",
    )),
  }));

export const runtimeControls = generalSections.flatMap(({ section, panel, fields }) =>
  Object.entries<Field>(fields).map(([name, schema]) => ({
    section, panel, name, schema, path: `${section}.${name}` as const,
  })),
);

export type RuntimeFieldPath = `${keyof RuntimeSettings}.${string}`;
export type RuntimeRefusals = Partial<Record<RuntimeFieldPath, string>>;

export function runtimeFieldRefusals(current: RuntimeSettings): RuntimeRefusals {
  const refusals: RuntimeRefusals = {};
  for (const { section, name, schema, path } of runtimeControls) {
    const values: Record<string, unknown> = current[section];
    const value = values[name];
    if (value == null && canClear(schema)) continue;
    if (isIntegerField(schema)) {
      const { minimum, maximum } = schema;
      if (typeof value !== "number" || !Number.isInteger(value) ||
          (minimum != null && value < minimum) || (maximum != null && value > maximum)) {
        const quantity = schema["x-quantity"] ?? schema.title;
        const bounds = minimum != null && maximum != null ? ` from ${minimum} to ${maximum}`
          : minimum != null ? ` of at least ${minimum}` : maximum != null ? ` of at most ${maximum}` : "";
        refusals[path] = `${quantity} must be a whole number${bounds}.`;
      }
    } else if (typeof value !== "string") {
      refusals[path] = `${schema.title} must be text.`;
    } else if (schema.enum && !schema.enum.includes(value)) {
      refusals[path] = `${schema.title} must be one of ${schema.enum.join(", ")}.`;
    }
  }
  return refusals;
}

// Each refused draft keeps its last saved value in the request. Copy only
// declared sections, since the response also carries read-only information.
export function runtimeSettingsForSave(current: RuntimeSettings, last: RuntimeSettings, refusals: RuntimeRefusals) {
  const update: Pick<SaveSettingsRequest, keyof RuntimeSettings & keyof SaveSettingsRequest> = {};
  for (const { section, fields } of generalSections) {
    const saved: Record<string, unknown> = last[section];
    const draft: Record<string, unknown> = current[section];
    const accepted: Record<string, unknown> = {};
    for (const name of Object.keys(fields)) {
      accepted[name] = refusals[`${section}.${name}`] ? saved[name] : draft[name];
    }
    Object.assign(update, { [section]: accepted });
  }
  return update;
}
