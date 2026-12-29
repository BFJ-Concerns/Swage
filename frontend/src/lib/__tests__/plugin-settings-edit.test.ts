import { expect, it } from "vitest";
import {
  acceptedSave, chooseValue, editSection, prepareReset, prepareSave, refreshed, refusedSave, shownValues, type SectionEdit,
} from "../stores/plugin-settings-edit";
import type { SavePluginSettingsSection } from "../protocol/SavePluginSettingsSection";

// A section of two fields, edited by a person and by another editor. The
// reference tracks what the person last chose for each field, whether a
// write of it is uncertain, and every value that has been on their screen.
// The gateway applies each request by its contract, independently.
const FIELDS = ["first", "second"] as const;
type Field = typeof FIELDS[number];
type PerField<T> = Record<Field, T>;
const each = <T>(of: (field: Field) => T) => ({ first: of("first"), second: of("second") });

interface Held { values: PerField<string>; overridden?: boolean }
const AS_READ = each(() => "as read");
const reading = (held: Held) => ({ revision: 1, values: { ...held.values }, overridden: held.overridden });

/** What the gateway holds once it has acted on a request, or null where it refuses. */
function gatewayTakes(held: Held, request: SavePluginSettingsSection): Held | null {
  const baseline = request.baseline!;
  if (baseline.overridden === true && held.overridden !== true) return null;
  if (request.values === null) {
    const unchanged = baseline.overridden === held.overridden && FIELDS.every(field => baseline.values[field] === held.values[field]);
    return unchanged ? { values: AS_READ, overridden: false } : null;
  }
  const values = { ...held.values };
  for (const field of FIELDS) {
    const sent = request.values[field];
    if (sent !== undefined && (request.store_as_sent?.includes(field) || sent !== baseline.values[field])) values[field] = String(sent);
  }
  return { values, overridden: held.overridden === undefined ? undefined : true };
}

interface State {
  gateway: Held;
  /** The last reading the form was given. */
  catalogue: Held;
  edit: SectionEdit;
  /** The person's last choice for a field, where it is not simply the reading. */
  want: Partial<PerField<string>>;
  /** A write of the field has gone out with no answer to say what became of it. */
  uncertain: PerField<boolean>;
  /** Every value the field has shown. */
  shown: PerField<string[]>;
  pending?: {
    before: SectionEdit;
    previouslyUncertain: PerField<boolean>;
    /** What the gateway held once it had written, where it wrote. */
    committed?: Held;
    changedSince: PerField<boolean>;
  };
}

// A choice equal to the reading is no choice, unless a write that may have
// changed the field is unsettled.
function choices(want: State["want"], uncertain: PerField<boolean>, catalogue: Held): State["want"] {
  return each(field => uncertain[field] || want[field] !== catalogue.values[field] ? want[field] : undefined);
}

it("keeps the person's choices and the other editor's values through every short sequence of edits, saves, replies and reads", () => {
  // Breadth first, so two identical states have identical continuations
  // and any failure reports a shortest sequence. Include the entire edit
  // when comparing states, without asserting anything about its layout.
  const seen = new Set<string>();
  const queue: { state: State; path: string[] }[] = [];
  const LENGTH = 9; // Initial state and eight actions.
  function visit(state: State, path: string[]) {
    const fail = (why: string) => { throw new Error(path.join(" → ") + ": " + why); };
    const { edit, catalogue, want } = state;
    const screen = shownValues(edit);
    for (const field of FIELDS) {
      if (screen[field] !== (want[field] ?? catalogue.values[field])) fail(`wrong value on screen in ${field}`);
    }
    if (edit.reading.overridden !== catalogue.overridden) fail("wrong override state on screen");
    state.shown = each(field => [...new Set([...state.shown[field], String(screen[field])])].sort());
    if (path.length === LENGTH) return;
    const key = JSON.stringify(state, (_, value: unknown) =>
      value && typeof value === "object" && !Array.isArray(value)
        ? Object.fromEntries(Object.entries(value).sort(([a], [b]) => a < b ? -1 : 1)) : value);
    if (seen.has(key)) return;
    seen.add(key);
    queue.push({ state, path });
  }

  const none = each(() => false);
  for (const overridden of [undefined, false, true]) {
    const initial: Held = { values: AS_READ, overridden };
    visit({ gateway: initial, catalogue: initial, edit: editSection(reading(initial)), want: {}, uncertain: none, shown: each(() => []) },
      [overridden === undefined ? "shared section" : overridden ? "model with an override" : "model on the default"]);
  }

  for (const { state, path } of queue) {
    const { edit, gateway, catalogue, pending, want, uncertain, shown } = state;
    const step = (label: string, patch: Partial<State>) => visit({ ...state, ...patch }, [...path, label]);
    const fail = (label: string, why: string) => { throw new Error([...path, label].join(" → ") + ": " + why); };

    for (const field of FIELDS) {
      const theirs = gateway.values[field] === "theirs" ? "as read" : "theirs";
      step(`other editor sets ${field}`, {
        gateway: { values: { ...gateway.values, [field]: theirs }, overridden: gateway.overridden === undefined ? undefined : true },
      });
      for (const value of ["as read", "mine"]) {
        if (value === (want[field] ?? catalogue.values[field])) continue;
        step(`${field} = ${value}`, {
          edit: chooseValue(edit, field, value),
          want: choices({ ...want, [field]: value }, uncertain, catalogue),
          pending: pending && { ...pending, changedSince: { ...pending.changedSince, [field]: true } },
        });
      }
    }

    // A read may be answered while a save is out, before the save's own answer.
    step("refresh", { catalogue: gateway, edit: refreshed(edit, reading(gateway)), want: choices(want, uncertain, gateway) });

    if (!pending) {
      // Whether a request was written is unknown until it is answered, so
      // every choice it left with is uncertain from here.
      const sent = (label: string, request: SavePluginSettingsSection, draft: SectionEdit) => {
        const committed = gatewayTakes(gateway, request) ?? undefined;
        for (const written of committed ? [committed, undefined] : [undefined]) {
          step(written ? `${label} (written)` : `${label} (not written)`, {
            edit: draft, gateway: written ?? gateway, uncertain: each(field => uncertain[field] || want[field] !== undefined),
            pending: { before: edit, previouslyUncertain: uncertain, committed: written, changedSince: none },
          });
        }
        return committed;
      };

      const save = prepareSave(edit);
      for (const field of FIELDS) {
        if (save.request.values?.[field] !== want[field]) {
          fail("save", `sent ${JSON.stringify(save.request.values)} where the person chose ${JSON.stringify(want)}`);
        }
      }
      const stored = sent("save", save.request, save.draft);
      for (const field of FIELDS) {
        if (stored && stored.values[field] !== (want[field] ?? gateway.values[field])) {
          fail("save (written)", want[field] === undefined
            ? `changed ${field}, which the person did not edit` : `did not store the person's choice for ${field}`);
        }
      }

      if (catalogue.overridden) {
        const reset = prepareReset(edit);
        for (const field of FIELDS) {
          const claimed = String(reset.request.baseline!.values[field]);
          if (reset.request.values !== null || !shown[field].includes(claimed)) {
            fail("use default", `claimed to have read "${claimed}" in ${field}, which was never on screen`);
          }
        }
        sent("use default", reset.request, reset.draft);
      }
      continue;
    }

    step("lost", { pending: undefined });
    if (pending.committed) {
      step("taken", {
        edit: acceptedSave(edit, reading(pending.committed)), catalogue: pending.committed, pending: undefined, uncertain: none,
        want: choices(each(field => pending.changedSince[field] ? want[field] : undefined), none, pending.committed),
      });
    } else {
      step("refused", {
        edit: refusedSave(pending.before, edit), pending: undefined, uncertain: pending.previouslyUncertain,
        want: choices(want, pending.previouslyUncertain, catalogue),
      });
    }
  }
  expect(queue.at(-1)?.path.length).toBe(LENGTH - 1);
});
