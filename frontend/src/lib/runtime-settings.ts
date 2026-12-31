import { settingsControls } from "./protocol/settings-controls";
import type { SaveSettingsRequest } from "./protocol/SaveSettingsRequest";
import type { RuntimeSettings } from "./protocol/RuntimeSettings";
import type { SettingsCatalogue } from "./protocol/SettingsCatalogue";

// A renderer handles only schema shapes it understands. A new kind of field
// needs a matching editor and draft check before it joins the Settings panel.
interface FieldLabels {
  title: string;
  description: string;
  "x-input-label"?: string;
  "x-quantity"?: string;
  /** What one step of a whole-number field counts, such as "days". */
  "x-unit"?: string;
  /** What each entry of a list field must be, in words, for its refusal. */
  "x-item-rule"?: string;
  /** The catalogue of the installation's own things the field's values name. */
  "x-settings-offers"?: SettingsCatalogue;
  "x-settings-levels": readonly string[];
}

// JSON Schema includes "null" in a scalar's types when clearing its input unsets it.
type ScalarType<T extends string> = T | readonly (T | "null")[];
type IntegerField = FieldLabels & {
  type: ScalarType<"integer">; minimum?: number; maximum?: number; default: number | null;
};
type TextField = FieldLabels & {
  type: ScalarType<"string">; enum?: readonly (string | null)[]; minLength?: number; default: string | null;
};
type ListField = FieldLabels & {
  type: "array"; items: { type: "string"; pattern?: string }; minItems?: number; default: readonly string[];
};
type BooleanField = FieldLabels & { type: "boolean"; default: boolean };
type Field = IntegerField | TextField | ListField | BooleanField;

export function isIntegerField(field: Field): field is IntegerField {
  return field.type === "integer" || (Array.isArray(field.type) && field.type.includes("integer"));
}

function canClear(field: Field): boolean {
  return Array.isArray(field.type) && field.type.includes("null");
}

export function scalarInputValue(field: Field, input: HTMLInputElement | HTMLSelectElement) {
  // Text that is only spaces names nothing, so it clears a nullable field too.
  if (input.value.trim() === "" && !input.validity.badInput && canClear(field)) return null;
  if (input instanceof HTMLInputElement && input.type === "number") return input.valueAsNumber;
  // Declared text settings name things (models, schemes, choices), so the
  // spaces around a name are not part of it.
  return input.value.trim();
}

// Only tables have fields. A top-level choice has its own control.
const sectionControls = settingsControls.filter(
  (control): control is Extract<typeof control, { fields: object }> => control.fields !== null,
);
const generalSections = sectionControls
  .filter(({ saveRoute }) => saveRoute === "general")
  .map(({ section, panel, fields }) => ({
    section, panel,
    fields: Object.fromEntries(Object.entries(fields).filter(([, field]) =>
      !("x-settings-save-route" in field) || field["x-settings-save-route"] === "general",
    )),
  }));

// A field the declaration leaves unlabelled, and every field of a section on
// no panel, has no Settings control: the file sets it and a save carries it
// (an unlabelled field) or leaves it as the gateway holds it (a section).
const isControl = (schema: object): schema is Field => "x-settings-levels" in schema;

export const runtimeControls = generalSections
  .filter(({ panel }) => panel !== "none")
  .flatMap(({ section, panel, fields }) =>
    Object.entries<object>(fields).filter((entry): entry is [string, Field] => isControl(entry[1])).map(([name, schema]) => ({
      section, panel, name, schema, path: `${section}.${name}` as const,
    })),
  );

/** The search backends the declaration accepts for `tools.search.provider_type`. */
export const searchProviders = settingsControls
  .filter((control): control is Extract<typeof control, { section: "tools" }> => control.section === "tools")
  .flatMap(({ fields }) => fields.search.properties.provider_type.enum);

// What a choice of a declared setting is called on the page. A choice with
// no words here is shown as it is declared.
const CHOICE_WORDS: Record<string, Record<string, string>> = {
  "hitl.timeout_policy": {
    reject: "Deny request and continue",
    interrupt: "Stop the turn",
  },
};

export function choiceWords(path: string, choice: string | null): string {
  if (choice === null) return "Not set";
  return CHOICE_WORDS[path]?.[choice] ?? choice;
}

// What an empty field means, for a setting chosen from what the installation
// offers. One with no words here is shown as not set.
const EMPTY_WORDS: Record<string, string> = {
  "voice.provider": "The one provider that serves audio",
  "voice.transcription_model": "Off",
  "voice.speech_model": "Off",
};

/**
 * What a chosen text setting holds when nothing is chosen, and what the page
 * calls that: null clears a setting that can be unset, and an empty string
 * one that takes it. A setting that must name something has neither.
 */
export function emptyChoice(path: string, field: Field): { value: string | null; words: string } | null {
  if (field.type === "array" || field.type === "boolean" || isIntegerField(field)) return null;
  const words = EMPTY_WORDS[path] ?? "Not set";
  if (canClear(field)) return { value: null, words };
  return (field.minLength ?? 0) > 0 ? null : { value: "", words };
}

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
        const unit = schema["x-unit"] ? ` of ${schema["x-unit"]}` : "";
        const bounds = minimum != null && maximum != null ? ` from ${minimum} to ${maximum}`
          : minimum != null ? `${unit ? "," : " of"} at least ${minimum}` : maximum != null ? ` of at most ${maximum}` : "";
        refusals[path] = `${quantity} must be a whole number${unit}${bounds}.`;
      }
    } else if (schema.type === "boolean") {
      if (typeof value !== "boolean") refusals[path] = `${schema.title} must be on or off.`;
    } else if (schema.type === "array") {
      const entries = Array.isArray(value) ? value : [];
      const pattern = schema.items.pattern ? new RegExp(schema.items.pattern) : null;
      const refused = entries.find((entry) => typeof entry !== "string" || (pattern && !pattern.test(entry)));
      if (entries.length < (schema.minItems ?? 0)) {
        refusals[path] = `${schema.title} needs at least ${schema.minItems} ${schema.minItems === 1 ? "entry" : "entries"}.`;
      } else if (refused !== undefined) {
        const rule = schema["x-item-rule"] ? `: use ${schema["x-item-rule"]}` : "";
        refusals[path] = `${schema.title} cannot include “${String(refused)}”${rule}.`;
      }
    } else if (typeof value !== "string") {
      refusals[path] = `${schema.title} must be text.`;
    } else if (value.length < (schema.minLength ?? 0)) {
      refusals[path] = `${schema.title} needs a value.`;
    } else if (schema.enum && !schema.enum.includes(value)) {
      refusals[path] = `${schema.title} must be one of ${schema.enum.join(", ")}.`;
    }
  }
  // The gateway takes the three commands together or none of them, so the
  // section waits here until it is whole.
  const commands = runtimeControls.filter(({ section }) => section === "logins");
  const given = commands.filter(({ name }) => (current.logins as Record<string, string>)[name]?.trim());
  if (given.length > 0 && given.length < commands.length) {
    for (const { path } of commands) refusals[path] = "Not saved yet. Your own password store needs all three commands.";
  }
  return refusals;
}

// A reading from before the choice was introduced has the initial default.
function sendingPreferences(settings: RuntimeSettings) {
  return { busy_send: settings.busy_send ?? "steer" };
}

// Each refused draft keeps its last saved value in the request. Copy only
// declared sections, since the response also carries read-only information.
// A section on no panel is left out: the gateway keeps a section a save
// does not name as it holds it, so a value the file set, or one a page of
// its own saved since this page was read (Appearance, Accessibility), is
// never sent back as this page last read it.
export function runtimeSettingsForSave(current: RuntimeSettings, last: RuntimeSettings, refusals: RuntimeRefusals) {
  const update: Pick<SaveSettingsRequest, keyof RuntimeSettings & keyof SaveSettingsRequest> = sendingPreferences(current);
  for (const { section, panel, fields } of generalSections) {
    if (panel === "none") continue;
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

/** Every runtime setting of a settings answer or draft, by name. */
export function runtimeSections(settings: RuntimeSettings): Record<string, unknown> {
  return {
    ...sendingPreferences(settings),
    ...Object.fromEntries(sectionControls.map(({ section }) => [section, settings[section]])),
  };
}

/** The accepted range a field's hint opens with, where it declares a unit. */
export function rangeHint(schema: Field): string {
  if (!isIntegerField(schema) || schema.maximum == null || !schema["x-unit"]) return "";
  return `From ${schema.minimum} to ${schema.maximum} ${schema["x-unit"]}. `;
}

// A number input exposes incomplete text (such as 2e) as an empty value.
// Assigning even that empty string loses both the text and badInput. Let
// the native control keep the draft until the person corrects or clears it.
export function showNumber(input: HTMLInputElement, value: number | null | undefined) {
  function update(next: number | null | undefined): void {
    if (!input.validity.badInput) input.value = next == null ? "" : String(next);
  }
  update(value);
  return { update };
}
