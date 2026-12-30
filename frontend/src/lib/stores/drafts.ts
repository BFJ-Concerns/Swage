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
import { forgetAnswers, keepAnswers } from "./question-drafts";
import { forgetBoardDrafts, keepBoardDrafts } from "./board-drafts";

/** A picture that goes with the next message. */
export interface DraftPicture {
  readonly id: string;
  readonly name: string;
  /** The picture itself, as a data address. */
  readonly url: string;
}

/** The failed turn a restored draft is another try at, and the thread it ran on. */
export interface DraftRetry {
  readonly turnId: string;
  /** The thread the failed turn ran on; null is the root thread. */
  readonly threadId: string | null;
}

export interface Draft {
  readonly text: string;
  readonly pictures: readonly DraftPicture[];
  readonly retry?: DraftRetry;
}

/** The draft of a session that has not started. */
export const UNSTARTED_SESSION = "unstarted";

const NOTHING: Draft = { text: "", pictures: [] };

const TEXT = "draft-text:";
const PICTURES = "draft-pictures:";
const RETRY = "draft-retry:";

const all = writable<ReadonlyMap<string, Draft>>(new Map());
let shelf: Shelf | null = null;
// Conversations changed (written or discarded) on this page before
// `keepDrafts` finished reading storage, whose state is kept once it has.
const touchedLocally = new Set<string>();
// Monotonic per-conversation revision: prevents an older async read, of the
// whole of storage or of one draft, from overwriting a newer local or remote
// change (such as a delete).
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

function sameRetry(a: DraftRetry | undefined, b: DraftRetry | undefined): boolean {
  return a?.turnId === b?.turnId && a?.threadId === b?.threadId;
}

/**
 * Keep every change `change` makes, to a draft and to what else this browser
 * keeps, as one. What goes from one place to another is then never kept in
 * neither, as where the page is reloaded with a draft's picture not yet
 * written and the message it came from already removed.
 */
export function keepTogether(change: () => void): void | Promise<boolean> {
  if (shelf?.together) return shelf.together(change);
  change();
}

/** Put a draft's text, pictures and retry link under their own keys, or
 *  remove those it has none of, for each of `parts`. */
function keepParts(on: Shelf | null, conversation: string, draft: Draft, parts = { text: true, pictures: true, retry: true }): void {
  const keep = (key: string, value: unknown): void => {
    if (value) on?.put(key + conversation, value);
    else on?.remove(key + conversation);
  };
  if (parts.text) keep(TEXT, draft.text);
  if (parts.pictures) keep(PICTURES, draft.pictures.length > 0 && draft.pictures);
  if (parts.retry) keep(RETRY, draft.retry);
}

// The text, pictures and retry link are kept apart, so that a keystroke does
// not write the pictures again. What does change is written as one, so another
// tab never sees a half-deleted draft.
function change(conversation: string, next: Draft): void {
  const before = draftOf(get(all), conversation);
  const cleaned: Draft = hasNothing(next) ? NOTHING : next;
  showDraft(conversation, cleaned);
  keepTogether(() => keepChanges(conversation, before, cleaned));
}

function showDraft(conversation: string, cleaned: Draft): void {
  touchedLocally.add(conversation);
  bumpRevision(conversation);
  all.update((held) => {
    const updated = new Map(held);
    if (hasNothing(cleaned)) updated.delete(conversation);
    else updated.set(conversation, cleaned);
    return updated;
  });
}

function keepChanges(conversation: string, before: Draft, cleaned: Draft): void {
  keepParts(shelf, conversation, cleaned, {
    text: cleaned.text !== before.text,
    pictures: cleaned.pictures !== before.pictures,
    retry: !sameRetry(cleaned.retry, before.retry),
  });
}

/** Transfer the stored draft with the send. Change the live box once
 *  the transfer is safe, preserving edits made while the browser wrote. */
function prepareChange(conversation: string, edit: (draft: Draft) => Draft): () => void {
  const before = draftOf(get(all), conversation);
  const next = edit(before);
  keepChanges(conversation, before, next);
  return () => {
    const current = draftOf(get(all), conversation);
    if (current === before) showDraft(conversation, next);
    else change(conversation, edit(current));
  };
}

export function prepareSentDraft(conversation: string, text: string, ids: readonly string[]): () => void {
  return prepareChange(conversation, (draft) => {
    const next = {
      text: draft.text === text ? "" : draft.text,
      pictures: ids.length ? draft.pictures.filter((picture) => !ids.includes(picture.id)) : draft.pictures,
    };
    return hasNothing(next) ? NOTHING : next;
  });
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
 * written there. When `retry` is given and the draft was empty, keep the link
 * to the failed turn so reloading or leaving the conversation preserves it.
 */
export function appendToDraft(
  conversation: string,
  text: string,
  pictures: readonly { name: string; url: string }[] = [],
  retry?: DraftRetry,
): void {
  if (!text && pictures.length === 0) return;
  keepTogether(() => {
    const append = prepareAppendToDraft(conversation, text, pictures, retry);
    append();
  });
}

export function prepareAppendToDraft(
  conversation: string,
  text: string,
  pictures: readonly { name: string; url: string }[],
  retry?: DraftRetry,
): () => void {
  return prepareChange(conversation, (standing) => {
    const nextRetry = hasNothing(standing) ? retry : standing.retry;
    return {
      text: [standing.text, text].filter(Boolean).join("\n\n"),
      pictures: pictures.length
        ? [...standing.pictures, ...pictures.map((picture) => ({ id: randomUuid(), ...picture }))]
        : standing.pictures,
      ...(nextRetry ? { retry: nextRetry } : {}),
    };
  });
}

/** Move a deleted session's draft and the messages still kept for it
 *  in one transfer. Leave both boxes alone until the move is safe. */
export function prepareRescue(
  session: string,
  sends: readonly { content: string; attachments?: readonly { url: string }[] }[],
): () => void {
  const draft = draftOf(get(all), session);
  const text = [draft.text, ...sends.map((send) => send.content)].filter(Boolean).join("\n\n");
  const pictures = [...draft.pictures, ...sends.flatMap((send) => send.attachments ?? []).map(
    ({ url }, index) => ({ name: `Attachment ${index + 1}`, url }),
  )];
  const append = prepareAppendToDraft(UNSTARTED_SESSION, text, pictures);
  const clear = prepareSentDraft(session, draft.text, draft.pictures.map(({ id }) => id));
  return () => { append(); clear(); };
}

/** Clear any retry link held on `conversation`'s draft without touching its text. */
export function clearDraftRetry(conversation: string): void {
  const draft = draftOf(get(all), conversation);
  if (!draft.retry) return;
  const { retry: _retry, ...rest } = draft;
  change(conversation, rest);
}

/**
 * Put what `from` holds after what `to` holds, and leave `from` empty: the
 * person's words go where the person now is. A retry link belongs to its
 * original conversation's failed turn and does not cross to another session.
 * Returns whether there was anything to move.
 */
export function moveDraft(from: string, to: string): boolean {
  if (from === to) return false;
  const held = get(all);
  const moving = draftOf(held, from);
  if (hasNothing(moving)) return false;
  const standing = draftOf(held, to);
  keepTogether(() => {
    change(to, {
      text: [standing.text, moving.text].filter(Boolean).join("\n\n"),
      pictures: [...standing.pictures, ...moving.pictures],
    });
    change(from, NOTHING);
  });
  return true;
}

export function discardDraft(conversation: string): void {
  const before = draftOf(get(all), conversation);
  if (hasNothing(before)) {
    // Still record local touch & bump revision so a pending storage load or
    // stale cross-tab read cannot resurrect what was just discarded.
    touchedLocally.add(conversation);
    bumpRevision(conversation);
    keepTogether(() => keepParts(shelf, conversation, NOTHING));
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

function keptRetry(value: unknown): DraftRetry | undefined {
  if (typeof value !== "object" || value === null) return undefined;
  const retry = value as Record<string, unknown>;
  if (typeof retry.turnId !== "string") return undefined;
  if (retry.threadId !== null && typeof retry.threadId !== "string") return undefined;
  return { turnId: retry.turnId, threadId: retry.threadId };
}

function conversationOf(key: string): string | null {
  if (key.startsWith(TEXT)) return key.slice(TEXT.length);
  if (key.startsWith(PICTURES)) return key.slice(PICTURES.length);
  if (key.startsWith(RETRY)) return key.slice(RETRY.length);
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
  // Listened to before anything is read, so that no change is missed between.
  on.onChangedElsewhere((key) => {
    const conversation = conversationOf(key);
    if (conversation === null) return;
    const revision = bumpRevision(conversation);
    void Promise.all([
      on.get(TEXT + conversation),
      on.get(PICTURES + conversation),
      on.get(RETRY + conversation),
    ]).then(([text, pictures, retryValue]) => {
      if (revisions.get(conversation) !== revision) return;
      const retry = keptRetry(retryValue);
      const draft: Draft = {
        text: keptText(text),
        pictures: keptPictures(pictures),
        ...(retry ? { retry } : {}),
      };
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
  const restoreAnswers = keepAnswers(on);
  const restoreBoardDrafts = keepBoardDrafts(on);
  const kept = await on.entries();
  restoreAnswers(kept);
  restoreBoardDrafts(kept);
  const read = new Map<string, Draft>();
  for (const [key, value] of kept) {
    const conversation = conversationOf(key);
    if (conversation === null) continue;
    const draft = read.get(conversation) ?? NOTHING;
    if (key.startsWith(TEXT)) {
      read.set(conversation, { ...draft, text: keptText(value) });
    } else if (key.startsWith(PICTURES)) {
      read.set(conversation, { ...draft, pictures: keptPictures(value) });
    } else {
      const retry = keptRetry(value);
      read.set(conversation, retry ? { ...draft, retry } : draft);
    }
  }
  all.update((held) => {
    const merged = new Map(held);
    for (const [conversation, draft] of read) {
      if (!revisions.has(conversation) && !merged.has(conversation) && !hasNothing(draft)) {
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
    if (hasNothing(current)) keepTogether(() => keepParts(on, conversation, NOTHING));
    else {
      if (current.text) on.put(TEXT + conversation, current.text);
      if (current.pictures.length) on.put(PICTURES + conversation, current.pictures);
      if (current.retry) on.put(RETRY + conversation, current.retry);
    }
  }
}

/** Forget every draft and stop keeping them: for a test's clean start. */
export function forgetDraftsForTest(): void {
  forgetAnswers();
  forgetBoardDrafts();
  all.set(new Map());
  touchedLocally.clear();
  revisions.clear();
  shelf = null;
}
