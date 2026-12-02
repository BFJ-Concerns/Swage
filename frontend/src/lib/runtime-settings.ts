import { settingsControls } from "./protocol/settings-controls";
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

type Field = FieldLabels & (
  | { type: "integer"; minimum: number; maximum: number; default: number }
  | { type: "string"; enum: readonly string[]; default: string }
);

export const runtimeControls = settingsControls.flatMap(({ section, panel, fields }) =>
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
    if (schema.type === "integer") {
      if (typeof value !== "number" || !Number.isInteger(value) || value < schema.minimum || value > schema.maximum) {
        const quantity = schema["x-quantity"] ?? schema.title;
        refusals[path] = `${quantity} must be a whole number from ${schema.minimum} to ${schema.maximum}.`;
      }
    } else if (typeof value !== "string" || !schema.enum.includes(value)) {
      refusals[path] = `${schema.title} must be one of ${schema.enum.join(", ")}.`;
    }
  }
  return refusals;
}

// Each refused draft keeps its last saved value in the request. Copy only
// declared sections, since the response also carries read-only information.
export function runtimeSettingsForSave(current: RuntimeSettings, last: RuntimeSettings, refusals: RuntimeRefusals) {
  const update: Partial<RuntimeSettings> = {};
  for (const { section, fields } of settingsControls) {
    const saved: Record<string, unknown> = last[section];
    const accepted = { ...current[section] };
    for (const name of Object.keys(fields)) {
      if (refusals[`${section}.${name}`]) Object.assign(accepted, { [name]: saved[name] });
    }
    Object.assign(update, { [section]: accepted });
  }
  return update;
}
