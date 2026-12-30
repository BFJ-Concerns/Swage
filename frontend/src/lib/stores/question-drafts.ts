// Draft text stays in the signed-in browser. The gateway only needs to
// know that somebody is answering so it can suspend the timer.
import { SvelteMap } from "svelte/reactivity";
import type { Shelf } from "../kept-in-browser";

type Draft = { text: string; indices: number[]; revision: number };
const prefix = "agent-answer:";
const drafts = new SvelteMap<string, Draft>();
let shelf: Shelf | null = null;
const touched = new Map<string, symbol>();

export function questionDraft(id: string): Draft | undefined {
  return drafts.get(id);
}

export function writeAnswer(id: string, draft?: Draft) {
  touched.set(id, Symbol());
  if (draft) {
    drafts.set(id, draft);
    shelf?.put(prefix + id, draft);
  } else {
    drafts.delete(id);
    shelf?.remove(prefix + id);
  }
}

export function forgetAnswers() {
  drafts.clear();
  touched.clear();
  shelf = null;
}

function isDraft(value: unknown): value is Draft {
  return !!value && typeof value === "object" &&
    "text" in value && typeof value.text === "string" &&
    "revision" in value && typeof value.revision === "number" &&
    "indices" in value && Array.isArray(value.indices) && value.indices.every(Number.isInteger);
}

export function keepAnswers(on: Shelf) {
  if (shelf && shelf !== on) forgetAnswers();
  shelf = on;
  on.onChangedElsewhere(key => {
    if (shelf !== on || !key.startsWith(prefix)) return;
    const id = key.slice(prefix.length);
    const read = Symbol();
    touched.set(id, read);
    void on.get(key).then(value => {
      if (shelf !== on || touched.get(id) !== read) return;
      if (isDraft(value)) drafts.set(id, value);
      else if (value === undefined) drafts.delete(id);
    }).catch(error => console.warn("Could not read an answer draft", error));
  });
  return (entries: Map<string, unknown>) => {
    if (shelf !== on) return;
    for (const [key, value] of entries) {
      if (!key.startsWith(prefix)) continue;
      const id = key.slice(prefix.length);
      if (!touched.has(id) && isDraft(value)) drafts.set(id, value);
    }
  };
}
