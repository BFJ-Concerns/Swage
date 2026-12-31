// Board writing belongs to one run and one discussion or direct exchange.
// Keep a retry's identity with its text, including across a reload with the send in flight.
import { SvelteMap } from "svelte/reactivity";
import type { Shelf } from "../kept-in-browser";
import type { BoardTarget } from "../protocol/BoardTarget";

export interface BoardDraft {
  title: string;
  body: string;
  requestId?: string;
  addressed?: BoardTarget[];
  /** The question this will answer. */
  answers?: string;
  /** Whether a private message asks its reader for an answer. */
  needsAnswer?: boolean;
}

const prefix = "board-draft:";
const drafts = new SvelteMap<string, BoardDraft>();
let shelf: Shelf | null = null;
const changes = new Map<string, symbol>();

export function boardDraft(run: string, slot: string) {
  return drafts.get(prefix + run + ":" + slot);
}

function hasContent(draft: BoardDraft) {
  return !!(
    draft.title ||
    draft.body ||
    draft.addressed?.length ||
    draft.answers ||
    draft.needsAnswer
  );
}

export function writeBoardDraft(run: string, slot: string, draft: BoardDraft) {
  const key = prefix + run + ":" + slot;
  changes.set(key, Symbol());
  if (hasContent(draft)) {
    drafts.set(key, draft);
    shelf?.put(key, draft);
  } else {
    drafts.delete(key);
    shelf?.remove(key);
  }
}

function isTarget(value: unknown): value is BoardTarget {
  if (!value || typeof value !== "object" || !("kind" in value) || !("member_id" in value)) {
    return false;
  }
  const target = value as { kind: unknown; member_id: unknown; task?: unknown };
  if (typeof target.member_id !== "string") return false;
  if (target.kind === "mention" || target.kind === "question") return true;
  return target.kind === "specialist" && typeof target.task === "string";
}

function isDraft(value: unknown): value is BoardDraft {
  return (
    !!value &&
    typeof value === "object" &&
    "title" in value &&
    typeof value.title === "string" &&
    "body" in value &&
    typeof value.body === "string" &&
    (!("requestId" in value) || value.requestId === undefined || typeof value.requestId === "string") &&
    (!("addressed" in value) ||
      value.addressed === undefined ||
      (Array.isArray(value.addressed) && value.addressed.every(isTarget))) &&
    (!("answers" in value) || value.answers === undefined || typeof value.answers === "string") &&
    (!("needsAnswer" in value) || value.needsAnswer === undefined || typeof value.needsAnswer === "boolean")
  );
}

// A receipt may reach this tab before news of a newer draft. Clear
// only the matching send, both here and in the shared browser record.
export function confirmBoardDraft(run: string, slot: string, requestId: string) {
  const key = prefix + run + ":" + slot;
  if (drafts.get(key)?.requestId !== requestId) return false;
  const on = shelf;
  changes.set(key, Symbol());
  drafts.delete(key);
  if (on?.removeIf) {
    void on.removeIf(key, value => isDraft(value) && value.requestId === requestId)
      .then(removed => {
        if (!removed && shelf === on && !drafts.has(key)) readChange(on, key);
      })
      .catch(error => console.warn("Could not clear a posted draft:", error));
  } else {
    on?.remove(key);
  }
  return true;
}

function readChange(on: Shelf, key: string) {
  const change = Symbol();
  changes.set(key, change);
  void on.get(key).then((value) => {
    if (changes.get(key) !== change) return;
    if (isDraft(value)) drafts.set(key, value);
    else if (value === undefined) drafts.delete(key);
  }).catch((error) => console.warn("Could not read a discussion draft:", error));
}

// Share the sign-in's existing draft read. A change while a read is in
// flight takes precedence over the older text, including a deletion.
export function keepBoardDrafts(on: Shelf) {
  if (shelf && shelf !== on) forgetBoardDrafts();
  shelf = on;
  on.onChangedElsewhere((key) => {
    if (shelf !== on || !key.startsWith(prefix)) return;
    readChange(on, key);
  });
  return (entries: Map<string, unknown>) => {
    if (shelf !== on) return;
    for (const [key, value] of entries) {
      if (key.startsWith(prefix) && !changes.has(key) && isDraft(value)) drafts.set(key, value);
    }
  };
}

export function forgetBoardDrafts() {
  drafts.clear();
  changes.clear();
  shelf = null;
}
