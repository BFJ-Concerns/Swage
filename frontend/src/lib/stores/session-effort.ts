import { writable, type Readable } from "svelte/store";
import { setConversationEffort } from "../api/conversations";
import type { Effort } from "../protocol/Effort";

// The effort changes on their way to the gateway, shared by every composer
// that shows a session, so one mounted after a change was made still knows
// of it.
const inFlight = writable<ReadonlyMap<string, number>>(new Map());
const lastChange = new Map<string, Promise<unknown>>();

/** How many effort changes each session has on their way to the gateway. */
export const effortChangesInFlight: Readable<ReadonlyMap<string, number>> = { subscribe: inFlight.subscribe };

function count(sessionId: string, step: 1 | -1): void {
  inFlight.update((counts) => {
    const next = new Map(counts);
    const remaining = (next.get(sessionId) ?? 0) + step;
    if (remaining > 0) next.set(sessionId, remaining);
    else next.delete(sessionId);
    return next;
  });
}

/**
 * Change a session's effort once every change already on its way to it has
 * landed, so the session ends at the change made last. Resolves with the
 * effort the gateway then holds; rejects where this change was refused.
 */
export function changeSessionEffort(sessionId: string, effort: Effort | null): Promise<Effort | null> {
  count(sessionId, 1);
  const before = lastChange.get(sessionId);
  const change = before
    ? before.catch(() => undefined).then(() => setConversationEffort(sessionId, effort))
    : setConversationEffort(sessionId, effort);
  lastChange.set(sessionId, change);
  return change.finally(() => {
    if (lastChange.get(sessionId) === change) lastChange.delete(sessionId);
    count(sessionId, -1);
  });
}
