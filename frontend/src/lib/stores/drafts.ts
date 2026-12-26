// Drafts — what a person has written in the composer and not sent.
//
// A draft is its conversation's, or the unstarted session's, and it is the
// person's: it stays until they send it or clear it, whatever becomes of
// the composer that showed it. So it is held here and not in the composer,
// which goes whenever the person looks at another page, the conversation
// is opened afresh, or its branch is set aside. Once the page has opened
// what this browser keeps (`keepDrafts`), each change is kept there too,
// and a reload, or the browser closing, leaves the draft where it was.
//
// One draft serves a conversation's every thread, as the composer does: a
// message begun on one branch is still in hand on the next.

import { get, writable, type Readable } from "svelte/store";

import type { Shelf } from "../kept-in-browser";
import { randomUuid } from "../random-uuid";

/** A picture that goes with the next message. */
export interface DraftPicture {
  readonly id: string;
  readonly name: string;
  /** The picture itself, as a data address. */
  readonly url: string;
}

export interface Draft {
  readonly text: string;
  readonly pictures: readonly DraftPicture[];
}

/** The draft of a session that has not started. */
export const UNSTARTED_SESSION = "unstarted";

const NOTHING: Draft = { text: "", pictures: [] };

const TEXT = "draft-text:";
const PICTURES = "draft-pictures:";

const all = writable<ReadonlyMap<string, Draft>>(new Map());
let shelf: Shelf | null = null;
// Conversations changed (written or discarded) on this page before
// `keepDrafts` finished reading storage: their local state wins over
// whatever was on disk before.
const touchedLocally = new Set<string>();
// Monotonic per-conversation revision: prevents an older async cross-tab
// read from overwriting a newer local or remote change (such as a delete).
const revisions = new Map<string, number>();

function bumpRevision(conversation: string): number {
  const next = (revisions.get(conversation) ?? 0) + 1;
  revisions.set(conversation, next);
  return next;
}

/** Every draft in hand, by the conversation it belongs to. */
export const drafts: Readable<ReadonlyMap<string, Draft>> = { subscribe: all.subscribe };

/** The draft of `conversation`, empty where nothing is written. */
export function draftOf(held: ReadonlyMap<string, Draft>, conversation: string): Draft {
  return held.get(conversation) ?? NOTHING;
}

/** Conversation IDs currently holding a draft (excluding the unstarted session). */
export function draftConversationIds(): string[] {
  return [...get(all).keys()].filter((id) => id !== UNSTARTED_SESSION);
}

function hasNothing(draft: Draft): boolean {
  return draft.text === "" && draft.pictures.length === 0;
}

// The text and the pictures are kept apart, so that a keystroke does not
// write the pictures again. Clearing both removes both in one transaction
// where the shelf supports it, so another tab never sees a half-deleted draft.
function change(conversation: string, next: Draft): void {
  const before = draftOf(get(all), conversation);
  touchedLocally.add(conversation);
  bumpRevision(conversation);
  all.update((held) => {
    const updated = new Map(held);
    if (hasNothing(next)) updated.delete(conversation);
    else updated.set(conversation, next);
    return updated;
  });
  const textChanged = next.text !== before.text;
  const picturesChanged = next.pictures !== before.pictures;
  if (textChanged && picturesChanged && !next.text && !next.pictures.length && shelf?.removeMany) {
    shelf.removeMany([TEXT + conversation, PICTURES + conversation]);
    return;
  }
  if (textChanged) {
    if (next.text) shelf?.put(TEXT + conversation, next.text);
    else shelf?.remove(TEXT + conversation);
  }
  if (picturesChanged) {
    if (next.pictures.length) shelf?.put(PICTURES + conversation, next.pictures);
    else shelf?.remove(PICTURES + conversation);
  }
}

export function writeDraftText(conversation: string, text: string): void {
  const draft = draftOf(get(all), conversation);
  if (draft.text !== text) change(conversation, { ...draft, text });
}

/** Add pictures to the draft, each under a name of its own. */
export function addDraftPictures(conversation: string, pictures: { name: string; url: string }[]): void {
  if (!pictures.length) return;
  const draft = draftOf(get(all), conversation);
  change(conversation, {
    ...draft,
    pictures: [...draft.pictures, ...pictures.map((picture) => ({ id: randomUuid(), ...picture }))],
  });
}

export function removeDraftPictures(conversation: string, ids: readonly string[]): void {
  const draft = draftOf(get(all), conversation);
  const pictures = draft.pictures.filter((picture) => !ids.includes(picture.id));
  if (pictures.length !== draft.pictures.length) change(conversation, { ...draft, pictures });
}

/**
 * Append text and pictures to `conversation`'s draft, after what is already
 * written there.
 */
export function appendToDraft(
  conversation: string,
  text: string,
  pictures: readonly { name: string; url: string }[] = [],
): void {
  if (!text && pictures.length === 0) return;
  const standing = draftOf(get(all), conversation);
  const nextText = [standing.text, text].filter(Boolean).join("\n\n");
  const nextPictures = pictures.length
    ? [...standing.pictures, ...pictures.map((picture) => ({ id: randomUuid(), ...picture }))]
    : standing.pictures;
  change(conversation, { text: nextText, pictures: nextPictures });
}

/**
 * Put what `from` holds after what `to` holds, and leave `from` empty: the
 * person's words go where the person now is.
 */
export function moveDraft(from: string, to: string): void {
  if (from === to) return;
  const held = get(all);
  const moving = draftOf(held, from);
  if (hasNothing(moving)) return;
  const standing = draftOf(held, to);
  change(to, {
    text: [standing.text, moving.text].filter(Boolean).join("\n\n"),
    pictures: [...standing.pictures, ...moving.pictures],
  });
  change(from, NOTHING);
}

export function discardDraft(conversation: string): void {
  const before = draftOf(get(all), conversation);
  if (hasNothing(before)) {
    // Still record local touch & bump revision so a pending storage load or
    // stale cross-tab read cannot resurrect what was just discarded.
    touchedLocally.add(conversation);
    bumpRevision(conversation);
    if (shelf?.removeMany) shelf.removeMany([TEXT + conversation, PICTURES + conversation]);
    else {
      shelf?.remove(TEXT + conversation);
      shelf?.remove(PICTURES + conversation);
    }
    return;
  }
  change(conversation, NOTHING);
}

function keptText(value: unknown): string {
  return typeof value === "string" ? value : "";
}

function keptPictures(value: unknown): DraftPicture[] {
  if (!Array.isArray(value)) return [];
  return value.filter((picture): picture is DraftPicture =>
    typeof picture === "object" && picture !== null &&
    typeof (picture as DraftPicture).id === "string" &&
    typeof (picture as DraftPicture).name === "string" &&
    typeof (picture as DraftPicture).url === "string");
}

function conversationOf(key: string): string | null {
  if (key.startsWith(TEXT)) return key.slice(TEXT.length);
  if (key.startsWith(PICTURES)) return key.slice(PICTURES.length);
  return null;
}

/**
 * Take up the drafts this browser kept, and keep every change from now on.
 * A draft begun or discarded on the page before they were read stays as it is.
 * One that another tab changes afterwards is read again, so that a tab opened
 * beside this one has what was written here, without an older read ever
 * overwriting a newer change or deletion.
 */
export async function keepDrafts(on: Shelf): Promise<void> {
  const kept = await on.entries();
  const read = new Map<string, Draft>();
  for (const [key, value] of kept) {
    const conversation = conversationOf(key);
    if (conversation === null) continue;
    const draft = read.get(conversation) ?? NOTHING;
    read.set(conversation, key.startsWith(TEXT)
      ? { ...draft, text: keptText(value) }
      : { ...draft, pictures: keptPictures(value) });
  }
  all.update((held) => {
    const merged = new Map(held);
    for (const [conversation, draft] of read) {
      if (!touchedLocally.has(conversation) && !merged.has(conversation) && !hasNothing(draft)) {
        merged.set(conversation, draft);
      }
    }
    return merged;
  });
  shelf = on;
  // Flush any drafts discarded before `shelf` was attached so they do not
  // survive on disk.
  for (const conversation of touchedLocally) {
    const current = draftOf(get(all), conversation);
    if (hasNothing(current)) {
      if (on.removeMany) on.removeMany([TEXT + conversation, PICTURES + conversation]);
      else {
        on.remove(TEXT + conversation);
        on.remove(PICTURES + conversation);
      }
    } else {
      if (current.text) on.put(TEXT + conversation, current.text);
      if (current.pictures.length) on.put(PICTURES + conversation, current.pictures);
    }
  }
  on.onChangedElsewhere((key) => {
    const conversation = conversationOf(key);
    if (conversation === null) return;
    const revision = bumpRevision(conversation);
    void Promise.all([on.get(TEXT + conversation), on.get(PICTURES + conversation)]).then(([text, pictures]) => {
      if (revisions.get(conversation) !== revision) return;
      const draft = { text: keptText(text), pictures: keptPictures(pictures) };
      all.update((held) => {
        const updated = new Map(held);
        if (hasNothing(draft)) updated.delete(conversation);
        else updated.set(conversation, draft);
        return updated;
      });
    }, () => {
      // The draft on this page stands where the other tab's cannot be read.
    });
  });
}

/** Forget every draft and stop keeping them: for a test's clean start. */
export function forgetDraftsForTest(): void {
  all.set(new Map());
  touchedLocally.clear();
  revisions.clear();
  shelf = null;
}
