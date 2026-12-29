// One plugin settings section as a person is editing it. What they chose
// since the last save and what a save has carried with no answer yet have
// different lifetimes: a refusal settles a save, and a lost reply leaves
// what it carried outstanding until a save is answered.
import type { PluginSettingValue } from "../protocol/PluginSettingValue";
import type { PluginSettingsSectionValues } from "../protocol/PluginSettingsSectionValues";
import type { SavePluginSettingsSection } from "../protocol/SavePluginSettingsSection";

type Values = Record<string, PluginSettingValue>;
type Reading = PluginSettingsSectionValues;
type Source = Pick<Reading, "revision" | "overridden">;

export interface SectionEdit {
  /** What the gateway last said the section holds. */
  reading: Reading;
  /** What the person chose since the last save was sent. */
  choices: Values;
  /** What a save carried that no answer has settled. */
  unanswered: Values;
  /**
   * For each field with a choice or an unanswered write, the reading its
   * edit started from: the value on screen when the person began.
   */
  seen: Values;
  /** The revision and override the standing edits were made against. */
  source?: Source;
}

export function editSection(reading: Reading): SectionEdit {
  return { reading, choices: {}, unanswered: {}, seen: {} };
}

/** Each field as the screen shows it: the person's last choice over the reading. */
export function shownValues(edit: SectionEdit): Values {
  return { ...edit.reading.values, ...edit.unanswered, ...edit.choices };
}

/** Whether anything the person chose is not known to be stored. */
export function hasEdits(edit: SectionEdit): boolean {
  return Object.keys(edit.choices).length + Object.keys(edit.unanswered).length > 0;
}

function sourceOf({ revision, overridden }: Reading): Source {
  return { revision, overridden };
}

function only(values: Values, keep: (field: string, value: PluginSettingValue) => boolean): Values {
  return Object.fromEntries(Object.entries(values).filter(([field, value]) => keep(field, value)));
}

// A choice equal to the reading is no edit, unless a write still
// outstanding could have changed what the section holds for the field.
function settled(edit: SectionEdit): SectionEdit {
  const choices = only(edit.choices, (field, value) => field in edit.unanswered || value !== edit.reading.values[field]);
  const standing = { ...edit.unanswered, ...choices };
  const seen = only(edit.seen, (field) => field in standing);
  return { ...edit, choices, seen, source: Object.keys(standing).length ? edit.source : undefined };
}

export function chooseValue(edit: SectionEdit, field: string, value: PluginSettingValue): SectionEdit {
  const standing = field in edit.choices || field in edit.unanswered;
  return settled({
    ...edit,
    choices: { ...edit.choices, [field]: value },
    seen: standing ? edit.seen : { ...edit.seen, [field]: edit.reading.values[field] },
    source: edit.source ?? sourceOf(edit.reading),
  });
}

/** A newer reading under the edits. It is on screen only where no edit covers it. */
export function refreshed(edit: SectionEdit, reading: Reading): SectionEdit {
  return settled({ ...edit, reading });
}

// The reading the edits started from. A field under an edit is given as it
// was when that edit began, since nothing read since has been on screen.
function addressed(edit: SectionEdit) {
  const { revision, overridden } = edit.source ?? edit.reading;
  return { revision, baseline: { revision, values: { ...edit.reading.values, ...edit.seen }, overridden } };
}

type Prepared = { request: SavePluginSettingsSection; draft: SectionEdit };

// Whatever the person had chosen goes out of their hands with the request:
// it is theirs again if the request is refused, and outstanding until then.
function sent(edit: SectionEdit): SectionEdit {
  return { ...edit, choices: {}, unanswered: { ...edit.unanswered, ...edit.choices } };
}

export function prepareSave(edit: SectionEdit): Prepared {
  const draft = sent(edit);
  const { revision, baseline } = addressed(edit);
  // A value equal to the reading would be taken as unchanged. Here it is
  // the person's choice, to be stored: an edit is only kept at such a
  // value when an earlier save may have changed the field since.
  const asRead = Object.keys(draft.unanswered).filter((field) => draft.unanswered[field] === baseline.values[field]);
  return {
    request: { revision, baseline, values: draft.unanswered, ...(asRead.length ? { store_as_sent: asRead } : {}) },
    draft,
  };
}

/** Return a catalogue key to the section default, giving up the choices made for it. */
export function prepareReset(edit: SectionEdit): Prepared {
  return { request: { ...addressed(edit), values: null }, draft: sent(edit) };
}

/** Nothing was written: what the save carried is the person's to send again. */
export function refusedSave(before: SectionEdit, held: SectionEdit): SectionEdit {
  return settled({ ...held, unanswered: before.unanswered, choices: { ...before.choices, ...held.choices } });
}

/** The gateway's answer to a save or a reset, under whatever was chosen while it was out. */
export function acceptedSave(held: SectionEdit, reading: Reading): SectionEdit {
  // A field the save carried now holds the person's own earlier choice,
  // which was on screen. Any other field's answer was not.
  const seen = Object.fromEntries(Object.entries(held.seen).map(([field, value]) =>
    [field, field in held.unanswered && held.unanswered[field] === reading.values[field] ? reading.values[field] : value]));
  return settled({ reading, choices: held.choices, unanswered: {}, seen, source: sourceOf(reading) });
}
