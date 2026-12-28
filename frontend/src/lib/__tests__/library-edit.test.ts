import { expect, it } from "vitest";
import { acceptedSave, chooseTag, editEntry, newest, prepareSave, refusedSave, shownTags, type EntryEdit } from "../stores/library-edit";

// One contested tag, plus one only the other editor ever changes. The
// reference tracks the person's last decision and whether a write for that
// tag is uncertain. The gateway applies the actual request, independently.
function row(version: number, daily: boolean, north: boolean) {
  return {
    name: "Plan", description: "A plan", updated_at: String(version).padStart(2, "0"),
    tags: [...(daily ? ["daily"] : []), ...(north ? ["north"] : [])],
  };
}
type Row = ReturnType<typeof row>;
const daily = (entry: Row) => entry.tags.includes("daily");

interface State {
  gateway: Row;
  catalogue: Row;
  north: boolean;
  edit: EntryEdit;
  typed: boolean;
  want?: boolean;
  uncertain: boolean;
  pending?: {
    before: EntryEdit;
    previouslyUncertain: boolean;
    committed?: Row;
    changedSince: boolean;
    expected?: boolean;
  };
}

it("preserves choices and other editors' tags through every short sequence of edits, reads and replies", () => {
  // Breadth first, so two identical states have identical continuations
  // and any failure reports a shortest sequence. Include the entire draft
  // when comparing states, without asserting anything about its layout.
  const seen = new Set<string>();
  const queue: { state: State; path: string[] }[] = [];
  function visit(state: State, path: string[]) {
    const fail = (why: string) => { throw new Error(path.join(" → ") + ": " + why); };
    const { edit, gateway, catalogue, want, north, typed } = state;
    const visible = shownTags(edit, catalogue);
    if (visible.includes("daily") !== (want ?? daily(catalogue))) fail("wrong choice on screen");
    if (edit.newTag !== (typed ? "daily" : "")) fail("wrong text in the input");
    if (gateway.tags.includes("north") !== north || visible.includes("north") !== catalogue.tags.includes("north")) {
      fail("changed the other editor's tag");
    }
    if (path.length === 11) return; // Initial state and ten actions.
    const key = JSON.stringify(state, (_, value) => value instanceof Map ? [...value] : value);
    if (seen.has(key)) return;
    seen.add(key);
    queue.push({ state, path });
  }

  for (const present of [false, true]) {
    const initial = row(0, present, false);
    visit({ gateway: initial, catalogue: initial, edit: editEntry(initial), north: false, typed: false, uncertain: false },
      [present ? "initially present" : "initially absent"]);
  }

  for (const { state, path } of queue) {
    const { edit, gateway, catalogue, pending, want, uncertain, north, typed } = state;
    const step = (label: string, patch: Partial<State>) => visit({ ...state, ...patch }, [...path, label]);
    const version = Number(gateway.updated_at) + 1;
    step("other editor", { gateway: row(version, !daily(gateway), !north), north: !north });
    step("refresh", { catalogue: gateway });
    step(typed ? "clear" : "type", { edit: { ...edit, newTag: typed ? "" : "daily" }, typed: !typed });
    for (const keep of [true, false]) {
      if (!keep && !(want ?? daily(catalogue))) continue;
      step(keep ? "add" : "remove", {
        edit: chooseTag(edit, catalogue, "daily", keep), typed: !keep && typed,
        want: uncertain || keep !== daily(catalogue) ? keep : undefined,
        pending: pending && { ...pending, changedSince: true },
      });
    }

    if (!pending) {
      const { request, draft } = prepareSave(edit, catalogue);
      const choice = typed ? true : want;
      const expected = uncertain || choice !== daily(catalogue) ? choice : undefined;
      const add = request.add_tags ?? [];
      const remove = request.remove_tags ?? [];
      if (request.tags || add.length !== Number(expected === true) || remove.length !== Number(expected === false)
        || [...add, ...remove].some(tag => tag !== "daily")) {
        throw new Error([...path, "save"].join(" → ") + " sent " + JSON.stringify(request) + ", expected " + expected);
      }
      const tags = new Set([...gateway.tags.filter(tag => !remove.includes(tag)), ...add]);
      const committed = { ...gateway, tags: [...tags], updated_at: String(version).padStart(2, "0") };
      // A lost reply is possible both with and without a committed write.
      for (const written of [true, false]) {
        step(written ? "save (written)" : "save (not written)", {
          edit: draft, typed: false, gateway: written ? committed : gateway,
          uncertain: expected !== undefined, want: expected,
          pending: { before: edit, previouslyUncertain: uncertain, changedSince: false,
            committed: written ? committed : undefined, expected },
        });
      }
      continue;
    }

    step("lost", { pending: undefined });
    if (pending.committed) {
      const latest = newest(pending.committed, catalogue);
      const current = catalogue.updated_at > pending.committed.updated_at ? catalogue : pending.committed;
      if (latest.updated_at !== current.updated_at) throw new Error(path.join(" → ") + " lost a newer row");
      if (gateway.updated_at === pending.committed.updated_at && pending.expected !== undefined && daily(gateway) !== pending.expected) {
        throw new Error(path.join(" → ") + " did not save the last choice");
      }
      step("taken", {
        edit: acceptedSave(pending.before, edit, latest) ?? editEntry(latest),
        catalogue: current, pending: undefined, uncertain: false,
        want: pending.changedSince && want !== daily(current) ? want : undefined,
      });
    } else {
      step("refused", {
        edit: refusedSave(pending.before, edit, catalogue), pending: undefined,
        uncertain: pending.previouslyUncertain,
        want: pending.previouslyUncertain || want !== daily(catalogue) ? want : undefined,
      });
    }
  }
  expect(queue.at(-1)?.path.length).toBe(10);
});
