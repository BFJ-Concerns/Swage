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
 * Begin a read of the effort a session holds, from any answer of the
 * gateway's that carries it, and return what records the answer. The answer
 * is kept unless a read asked later has been kept, or a change has landed,
 * since this one was asked.
 */
export function askSessionEffort(sessionId: string): (held: Effort | null) => void {
  const read = (readsAsked.get(sessionId) ?? 0) + 1;
  readsAsked.set(sessionId, read);
  return (held) => {
    if ((readKept.get(sessionId) ?? 0) >= read) return;
    readKept.set(sessionId, read);
    update(sessionId, (known) => ({ ...known, held }));
  };
}

/**
 * Ask the gateway which effort the session holds and record it, as
 * `askSessionEffort` keeps answers. A failed read records nothing.
 */
export async function readSessionEffort(sessionId: string): Promise<void> {
  const record = askSessionEffort(sessionId);
  try {
    record(await getConversationEffort(sessionId));
  } catch {
    // A failed read leaves the effort as it was known.
  }
}

/**
 * Change a session's effort once every change already on its way to it has
 * ended, so the session ends at the change made last. A change that lands
 * records the effort the gateway answered with and clears an earlier
 * failure; one refused records why. Either way the change ends only once a
 * read asked after its answer has been answered: the gateway answered the
 * change at a moment this browser cannot place among other clients'
 * changes, and a read asked afterwards sees every change before it.
 */
export function changeSessionEffort(sessionId: string, effort: Effort | null): Promise<void> {
  update(sessionId, (known) => ({ ...known, changing: known.changing + 1 }));
  // A request that fails before it is sent is refused like one the gateway
  // refuses.
  const request = () => new Promise<Effort | null>((resolve) => resolve(setConversationEffort(sessionId, effort)));
  const send = () => request()
    .then(
      (held) => {
        // Reads asked before the change landed may have been answered
        // before it, so none of them is kept over the change.
        readKept.set(sessionId, readsAsked.get(sessionId) ?? 0);
        update(sessionId, (known) => ({ ...known, held, failure: null }));
      },
      (error: unknown) => {
        const failure = error instanceof Error ? error.message : "The effort could not be changed.";
        update(sessionId, (known) => ({ ...known, failure }));
      },
    )
    .then(() => readSessionEffort(sessionId))
    .then(() => update(sessionId, (known) => ({ ...known, changing: known.changing - 1 })));
  const before = lastChange.get(sessionId);
  const change = before ? before.then(send) : send();
  lastChange.set(sessionId, change);
  void change.then(() => {
    if (lastChange.get(sessionId) === change) lastChange.delete(sessionId);
  });
  return change;
}

/** Drop what is known of a session's effort, as when the session is deleted. */
export function forgetSessionEffort(sessionId: string): void {
  if (lastChange.has(sessionId)) return;
  readsAsked.delete(sessionId);
  readKept.delete(sessionId);
  efforts.update((all) => {
    if (!all.has(sessionId)) return all;
    const next = new Map(all);
    next.delete(sessionId);
    return next;
  });
}
