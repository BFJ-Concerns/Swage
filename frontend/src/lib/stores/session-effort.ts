import { writable, type Readable } from "svelte/store";
import { getConversationEffort, setConversationEffort } from "../api/conversations";
import type { Effort } from "../protocol/Effort";

/**
 * What this browser knows of one session's effort, shared by every composer
 * that shows the session, so the outcome of a change reaches whichever
 * composer is showing the session when the change ends.
 */
export interface SessionEffort {
  /** The effort the gateway last said the session holds; absent until it has said. */
  readonly held?: Effort | null;
  /** How many changes are on their way to the gateway. */
  readonly changing: number;
  /** Why the last change to end was refused; null where it landed, or none has ended. */
  readonly failure: string | null;
}

const efforts = writable<ReadonlyMap<string, SessionEffort>>(new Map());
const lastChange = new Map<string, Promise<void>>();
// Counts the changes that have landed for each session, so a read begun
// before one landed is not taken over the effort that change left.
const landed = new Map<string, number>();
// Numbers each session's reads in the order they were asked, and records
// the latest whose answer was kept, so an answer that arrives after a
// later read's does not replace it.
const readsAsked = new Map<string, number>();
const readKept = new Map<string, number>();

/** Each session's effort as this browser knows it. */
export const sessionEfforts: Readable<ReadonlyMap<string, SessionEffort>> = { subscribe: efforts.subscribe };

function update(sessionId: string, change: (effort: SessionEffort) => SessionEffort): void {
  efforts.update((all) => {
    const next = new Map(all);
    next.set(sessionId, change(all.get(sessionId) ?? { changing: 0, failure: null }));
    return next;
  });
}

/**
 * Change a session's effort once every change already on its way to it has
 * ended, so the session ends at the change made last. A change that lands
 * records the effort the gateway then holds and clears an earlier failure;
 * one refused leaves the effort as it was and records why.
 */
export function changeSessionEffort(sessionId: string, effort: Effort | null): Promise<void> {
  update(sessionId, (known) => ({ ...known, changing: known.changing + 1 }));
  // A request that fails before it is sent is refused like one the gateway
  // refuses.
  const request = () => new Promise<Effort | null>((resolve) => resolve(setConversationEffort(sessionId, effort)));
  const send = () => request().then(
    (held) => {
      landed.set(sessionId, (landed.get(sessionId) ?? 0) + 1);
      update(sessionId, (known) => ({ ...known, held, failure: null, changing: known.changing - 1 }));
    },
    (error: unknown) => {
      const failure = error instanceof Error ? error.message : "The effort could not be changed.";
      update(sessionId, (known) => ({ ...known, failure, changing: known.changing - 1 }));
    },
  );
  const before = lastChange.get(sessionId);
  const change = before ? before.then(send) : send();
  lastChange.set(sessionId, change);
  void change.then(() => {
    if (lastChange.get(sessionId) === change) lastChange.delete(sessionId);
  });
  return change;
}

/**
 * Ask the gateway which effort the session holds and record it, unless a
 * change has landed, or a read asked later has been answered, since the
 * question was asked. A failed read records nothing.
 */
export async function readSessionEffort(sessionId: string): Promise<void> {
  const landedBefore = landed.get(sessionId) ?? 0;
  const read = (readsAsked.get(sessionId) ?? 0) + 1;
  readsAsked.set(sessionId, read);
  try {
    const held = await getConversationEffort(sessionId);
    if ((landed.get(sessionId) ?? 0) !== landedBefore || (readKept.get(sessionId) ?? 0) > read) return;
    readKept.set(sessionId, read);
    update(sessionId, (known) => ({ ...known, held }));
  } catch {
    // A failed read leaves the effort as it was known.
  }
}

/** Drop what is known of a session's effort, as when the session is deleted. */
export function forgetSessionEffort(sessionId: string): void {
  if (lastChange.has(sessionId)) return;
  landed.delete(sessionId);
  readsAsked.delete(sessionId);
  readKept.delete(sessionId);
  efforts.update((all) => {
    if (!all.has(sessionId)) return all;
    const next = new Map(all);
    next.delete(sessionId);
    return next;
  });
}
