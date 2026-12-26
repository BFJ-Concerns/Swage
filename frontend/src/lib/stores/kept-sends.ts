// Kept sends — the one place that decides when a message the person sent may
// be forgotten.
//
// Every message sent from the page enters this ledger on Send and stays here,
// and in the browser's shelf, until one of three explicit endings happens:
//
//   1. `accountedFor`: the gateway confirmed the message is durably stored by
//      `client_id` (request_recorded, message_queued, queued_message_sent,
//      message_appended, live turn output, or a read conversation/thread record).
//   2. `takenByPerson`: the person took a given-back message into their
//      draft, cleared it, or explicitly sent it again (here or in another tab).
//   3. `conversationDeleted`: the conversation itself is confirmed gone
//      (optionally rescuing unsent messages into a draft first when deleted
//      elsewhere).
//
// Nothing else — not the end of its turn, not a shutdown frame, not another
// turn replaying, not a stream resetting — can ever drop a kept send from
// memory or from storage.
// Notices are tracked per message (`clientId`) and per thread (`threadId`),
// never collapsed to one per conversation.

import { derived, get, writable, type Readable } from "svelte/store";

import type { MessageAttachment } from "../protocol/MessageAttachment";

/** A message sent while a turn runs (or waiting to be confirmed), kept in view
 *  until the gateway says it holds it for the next turn or runs it. */
export interface WaitingSend {
  readonly client_id: string;
  readonly content: string;
  readonly attachments?: MessageAttachment[];
  /** The failed turn this message is another try at, where it is one. */
  readonly retry_of?: string;
  /** The thread it was sent on; null is the root thread. */
  readonly thread_id: string | null;
  readonly timestamp: string;
  /** Why the page cannot tell that the gateway received it, once it cannot. */
  readonly unconfirmed?: string;
  /** Its turn ended with no word that the gateway holds it: its thread's
   *  record says whether it does. */
  readonly turnEnded?: boolean;
}

export interface RefusedSend extends WaitingSend {
  readonly reason: string;
}

/**
 * A message the person sent, kept in the browser from the moment it is
 * sent until the gateway has answered for it or it is back in the draft,
 * so that a reload of the page does not lose it without a word.
 */
export interface KeptSend {
  readonly client_id: string;
  readonly conversation_id: string;
  /** The thread it was sent on; null is the root thread. */
  readonly thread_id: string | null;
  readonly content: string;
  readonly attachments?: MessageAttachment[];
  /** The failed turn this message is another try at, where it is one. */
  readonly retry_of?: string;
  readonly timestamp: string;
  /**
   * `waiting`: not yet written to a connection. `written`: written to
   * one, with no word from the gateway since. `returned`: given back to
   * the person, for `reason`.
   */
  readonly state: "waiting" | "written" | "returned";
  readonly reason?: string;
  /** What the browser had no room to keep of it before the page was reloaded. */
  readonly left_out?: readonly string[];
}

/** Whether `value`, as read back from the browser, is a kept send. */
export function isKeptSend(value: unknown): value is KeptSend {
  if (typeof value !== "object" || value === null) return false;
  const send = value as Record<string, unknown>;
  return typeof send.client_id === "string" && typeof send.conversation_id === "string" &&
    (send.thread_id === null || typeof send.thread_id === "string") &&
    typeof send.content === "string" && typeof send.timestamp === "string" &&
    (send.attachments === undefined || Array.isArray(send.attachments)) &&
    (send.retry_of === undefined || typeof send.retry_of === "string") &&
    (send.state === "waiting" || send.state === "written" || send.state === "returned") &&
    (send.reason === undefined || typeof send.reason === "string") &&
    (send.left_out === undefined || Array.isArray(send.left_out));
}

/** One message that did not go, waiting for the person to act on it. */
export interface GivenBack {
  readonly clientId: string;
  readonly conversationId: string;
  /** The thread it was sent on; null is the root thread. */
  readonly threadId: string | null;
}

export interface TrackedSend {
  readonly client_id: string;
  readonly conversation_id: string;
  readonly thread_id: string | null;
  readonly content: string;
  readonly attachments?: MessageAttachment[];
  readonly retry_of?: string;
  readonly timestamp: string;
  readonly state: "waiting" | "written" | "unconfirmed" | "returned";
  readonly reason?: string;
  /** Why it did not arrive if the gateway proves not to hold it, once its
   *  turn has ended with no word that it does. */
  readonly endedBecause?: string;
  readonly left_out?: readonly string[];
}

export interface KeptSendStorage {
  put(send: KeptSend): void;
  remove(clientId: string): void;
}

export interface KeptSendsLedger {
  /** Every message given back (refused or unconfirmed), one entry per message. */
  readonly givenBack: Readable<readonly GivenBack[]>;
  /** All tracked sends for `conversationId`, in send order. */
  forConversation(conversationId: string): Readable<readonly TrackedSend[]>;
  /** Current snapshot of tracked sends for `conversationId`. */
  snapshotFor(conversationId: string): readonly TrackedSend[];
  /** Look up one tracked send by conversation and client id. */
  get(conversationId: string, clientId: string): TrackedSend | undefined;
  /** Whether `conversationId` has any send still awaiting the gateway's word. */
  hasUnanswered(conversationId: string): boolean;
  /** Every conversation currently holding at least one tracked send. */
  conversationIds(): string[];
  /** Every `"written"` send awaiting confirmation from its thread's record. */
  unansweredWritten(conversationId?: string): { conversationId: string; send: WaitingSend }[];
  /** Record a newly sent message (`waiting` or `written`). */
  record(send: Omit<TrackedSend, "reason"> & { state: "waiting" | "written" }): boolean;
  /** Transition `waiting` sends to `written` once flushed onto an admitted socket. */
  markWritten(conversationId: string, clientIds: readonly string[]): void;
  /** Transition a tracked send to `returned` with `reason`. */
  refuse(conversationId: string, clientId: string, reason: string): RefusedSend | undefined;
  /**
   * The turn a send started has ended with no word that the gateway holds
   * the message. It stays kept, and is given back for `reason` where its
   * thread's record lacks it.
   */
  turnEnded(conversationId: string, clientId: string, reason: string): void;
  /** Transition `written` sends missing from an idle record to `unconfirmed`. */
  markUnconfirmed(conversationId: string, clientIds: ReadonlySet<string>, reason: string): void;
  /** Forget sends the gateway has confirmed by `client_id`. */
  accountedFor(conversationId: string, clientIds: Iterable<string>): TrackedSend[];
  /** Forget one send that the person took back into their draft, cleared, or resent. */
  takenByPerson(conversationId: string, clientId: string): TrackedSend | undefined;
  /**
   * Forget every send of a deleted conversation, marking it gone so late
   * events from its closing socket cannot add or resurrect sends.
   * When `rescue` is provided, unsent/given-back sends are handed to it
   * before being forgotten.
   */
  conversationDeleted(conversationId: string, rescue?: (sends: readonly TrackedSend[]) => void): void;
  /**
   * Take up sends kept by this browser from before a reload. One that has
   * changed on this page or in another tab since `kept` was read is left as
   * that change made it.
   */
  takeUp(kept: readonly KeptSend[], pageClosedReason: string): WaitingSend[];
  /**
   * Synchronise one kept send after another tab changed or removed its
   * browser record. Returns true when this ledger removed `clientId`.
   */
  syncFromStorage(clientId: string, read: () => Promise<unknown>): Promise<boolean>;
}

function toKeptSend(send: TrackedSend): KeptSend {
  return {
    client_id: send.client_id,
    conversation_id: send.conversation_id,
    thread_id: send.thread_id,
    content: send.content,
    ...(send.attachments?.length ? { attachments: send.attachments } : {}),
    ...(send.retry_of ? { retry_of: send.retry_of } : {}),
    timestamp: send.timestamp,
    state: send.state === "returned" ? "returned" : send.state === "waiting" ? "waiting" : "written",
    ...(send.state === "returned" && send.reason !== undefined ? { reason: send.reason } : {}),
    ...(send.left_out ? { left_out: send.left_out } : {}),
  };
}

/** What is said beside a message given back without the pictures sent with it. */
export const PICTURES_LOST =
  "Its pictures did not come back, because the page was reloaded before the browser had kept them. Attach them again.";

/** Why a message is given back, and what of it could not be. */
function givenBackBecause(send: TrackedSend): string {
  return [send.reason, send.left_out?.includes("attachments") ? PICTURES_LOST : ""].filter(Boolean).join(" ");
}

function toWaitingSend(send: TrackedSend): WaitingSend {
  return {
    client_id: send.client_id,
    content: send.content,
    ...(send.attachments?.length ? { attachments: send.attachments } : {}),
    ...(send.retry_of ? { retry_of: send.retry_of } : {}),
    thread_id: send.thread_id,
    timestamp: send.timestamp,
    ...(send.state === "unconfirmed" && send.reason ? { unconfirmed: givenBackBecause(send) } : {}),
    ...(send.state === "written" && send.endedBecause ? { turnEnded: true } : {}),
  };
}

function toRefusedSend(send: TrackedSend): RefusedSend {
  return {
    client_id: send.client_id,
    content: send.content,
    ...(send.attachments?.length ? { attachments: send.attachments } : {}),
    ...(send.retry_of ? { retry_of: send.retry_of } : {}),
    thread_id: send.thread_id,
    timestamp: send.timestamp,
    reason: givenBackBecause(send),
  };
}

function shelfSignature(send: KeptSend): string {
  return `${send.state}\n${send.reason ?? ""}\n${send.retry_of ?? ""}`;
}

export function createKeptSends(storage?: KeptSendStorage): KeptSendsLedger {
  const byConversation = writable<ReadonlyMap<string, readonly TrackedSend[]>>(new Map());
  // What was last persisted to `storage` by client id, so unchanged records
  // are not rewritten and forgotten records are always removed.
  const persisted = new Map<string, string>();
  // Conversations confirmed deleted: nothing further is kept for them.
  const gone = new Set<string>();
  // Monotonic per-clientId revision so an older async cross-tab storage read
  // can never overwrite a newer local change.
  const revisions = new Map<string, number>();

  function bumpRevision(clientId: string): number {
    const next = (revisions.get(clientId) ?? 0) + 1;
    revisions.set(clientId, next);
    return next;
  }

  function syncPut(send: TrackedSend): void {
    bumpRevision(send.client_id);
    if (!storage) return;
    const record = toKeptSend(send);
    const sig = shelfSignature(record);
    if (persisted.get(send.client_id) === sig) return;
    persisted.set(send.client_id, sig);
    storage.put(record);
  }

  function syncRemove(clientId: string): void {
    bumpRevision(clientId);
    persisted.delete(clientId);
    storage?.remove(clientId);
  }

  function updateConversation(
    conversationId: string,
    change: (current: readonly TrackedSend[]) => readonly TrackedSend[],
  ): void {
    byConversation.update((all) => {
      const current = all.get(conversationId) ?? [];
      const next = change(current);
      if (next === current) return all;
      const updated = new Map(all);
      if (next.length === 0) updated.delete(conversationId);
      else updated.set(conversationId, next);
      return updated;
    });
  }

  const givenBack: Readable<readonly GivenBack[]> = derived(byConversation, (all) => {
    const places: GivenBack[] = [];
    for (const sends of all.values()) {
      for (const send of sends) {
        if (send.state === "returned" || send.state === "unconfirmed") {
          places.push({
            clientId: send.client_id,
            conversationId: send.conversation_id,
            threadId: send.thread_id,
          });
        }
      }
    }
    return places;
  });

  const conversationStores = new Map<string, Readable<readonly TrackedSend[]>>();

  return {
    givenBack,

    forConversation(conversationId) {
      let store = conversationStores.get(conversationId);
      if (!store) {
        store = derived(byConversation, (all) => all.get(conversationId) ?? []);
        conversationStores.set(conversationId, store);
      }
      return store;
    },

    snapshotFor(conversationId) {
      return get(byConversation).get(conversationId) ?? [];
    },

    get(conversationId, clientId) {
      return (get(byConversation).get(conversationId) ?? []).find((send) => send.client_id === clientId);
    },

    hasUnanswered(conversationId) {
      return (get(byConversation).get(conversationId) ?? []).some(
        (send) => send.state === "waiting" || send.state === "written",
      );
    },

    conversationIds() {
      return [...get(byConversation).keys()];
    },

    unansweredWritten(conversationId) {
      const all = get(byConversation);
      const result: { conversationId: string; send: WaitingSend }[] = [];
      const entries = conversationId !== undefined
        ? [[conversationId, all.get(conversationId) ?? []] as const]
        : [...all.entries()];
      for (const [id, sends] of entries) {
        for (const send of sends) {
          if (send.state === "written") result.push({ conversationId: id, send: toWaitingSend(send) });
        }
      }
      return result;
    },

    record(send) {
      if (gone.has(send.conversation_id)) return false;
      const tracked: TrackedSend = { ...send };
      updateConversation(send.conversation_id, (current) => {
        if (current.some((existing) => existing.client_id === send.client_id)) return current;
        return [...current, tracked];
      });
      syncPut(tracked);
      return true;
    },

    markWritten(conversationId, clientIds) {
      if (gone.has(conversationId) || clientIds.length === 0) return;
      const ids = new Set(clientIds);
      const changed: TrackedSend[] = [];
      updateConversation(conversationId, (current) => {
        let modified = false;
        const next = current.map((send) => {
          if (send.state === "waiting" && ids.has(send.client_id)) {
            modified = true;
            const updated: TrackedSend = { ...send, state: "written" };
            changed.push(updated);
            return updated;
          }
          return send;
        });
        return modified ? next : current;
      });
      for (const send of changed) syncPut(send);
    },

    refuse(conversationId, clientId, reason) {
      if (gone.has(conversationId)) return undefined;
      let refused: TrackedSend | undefined;
      updateConversation(conversationId, (current) => {
        const index = current.findIndex((send) => send.client_id === clientId);
        if (index < 0) return current;
        const updated: TrackedSend = { ...current[index], state: "returned", reason };
        refused = updated;
        return current.map((send, i) => (i === index ? updated : send));
      });
      if (refused) {
        syncPut(refused);
        return toRefusedSend(refused);
      }
      return undefined;
    },

    turnEnded(conversationId, clientId, reason) {
      updateConversation(conversationId, (current) => current.map((send) =>
        send.client_id === clientId ? { ...send, endedBecause: reason } : send));
    },

    markUnconfirmed(conversationId, clientIds, reason) {
      if (gone.has(conversationId) || clientIds.size === 0) return;
      const changed: TrackedSend[] = [];
      updateConversation(conversationId, (current) => {
        let modified = false;
        const next = current.map((send) => {
          if (send.state === "written" && clientIds.has(send.client_id)) {
            modified = true;
            const updated: TrackedSend = { ...send, state: "unconfirmed", reason: send.endedBecause ?? reason };
            changed.push(updated);
            return updated;
          }
          return send;
        });
        return modified ? next : current;
      });
      for (const send of changed) syncPut(send);
    },

    accountedFor(conversationId, clientIds) {
      const ids = new Set(clientIds);
      if (ids.size === 0) return [];
      const removed: TrackedSend[] = [];
      updateConversation(conversationId, (current) => {
        const remaining = current.filter((send) => {
          if (ids.has(send.client_id)) {
            removed.push(send);
            return false;
          }
          return true;
        });
        return removed.length > 0 ? remaining : current;
      });
      for (const send of removed) syncRemove(send.client_id);
      return removed;
    },

    takenByPerson(conversationId, clientId) {
      let removed: TrackedSend | undefined;
      updateConversation(conversationId, (current) => {
        const index = current.findIndex((send) => send.client_id === clientId);
        if (index < 0) return current;
        removed = current[index];
        return current.filter((_, i) => i !== index);
      });
      if (removed) syncRemove(removed.client_id);
      return removed;
    },

    conversationDeleted(conversationId, rescue) {
      gone.add(conversationId);
      const standing = get(byConversation).get(conversationId) ?? [];
      if (rescue && standing.length > 0) rescue(standing);
      updateConversation(conversationId, () => []);
      for (const send of standing) syncRemove(send.client_id);
    },

    takeUp(kept, pageClosedReason) {
      const waiting: WaitingSend[] = [];
      for (const send of kept) {
        if (gone.has(send.conversation_id)) {
          syncRemove(send.client_id);
          continue;
        }
        // `kept` was read before this change to the message was heard of.
        if (revisions.has(send.client_id)) continue;
        // Record what was already on disk so unchanged entries are not
        // rewritten, while `"waiting"` -> `"returned"` updates storage.
        persisted.set(send.client_id, shelfSignature(send));
        const { state, reason, ...message } = send;
        const tracked: TrackedSend = state === "written"
          ? { ...message, state }
          : { ...message, state: "returned", reason: reason ?? pageClosedReason };
        let added = false;
        updateConversation(send.conversation_id, (current) => {
          if (current.some((existing) => existing.client_id === send.client_id)) return current;
          added = true;
          return [...current, tracked];
        });
        if (!added) continue;
        bumpRevision(tracked.client_id);
        if (tracked.state === "written") {
          waiting.push(toWaitingSend(tracked));
        } else {
          syncPut(tracked);
        }
      }
      return waiting;
    },

    async syncFromStorage(clientId, read) {
      const revision = bumpRevision(clientId);
      let value: unknown;
      try {
        value = await read();
      } catch {
        return false;
      }
      if (revisions.get(clientId) !== revision) return false;
      if (value === undefined) {
        let removed = false;
        byConversation.update((all) => {
          for (const [conversationId, sends] of all) {
            if (!sends.some((send) => send.client_id === clientId)) continue;
            removed = true;
            const remaining = sends.filter((send) => send.client_id !== clientId);
            const updated = new Map(all);
            if (remaining.length === 0) updated.delete(conversationId);
            else updated.set(conversationId, remaining);
            return updated;
          }
          return all;
        });
        if (removed) persisted.delete(clientId);
        return removed;
      }
      if (isKeptSend(value) && value.state === "returned") {
        byConversation.update((all) => {
          const current = all.get(value.conversation_id);
          if (!current) return all;
          const index = current.findIndex((send) => send.client_id === clientId);
          if (index < 0) return all;
          const existing = current[index]!;
          if (existing.state === "returned" && existing.reason === value.reason) return all;
          const next: TrackedSend = {
            ...existing,
            state: "returned",
            reason: value.reason ?? existing.reason,
          };
          const updated = new Map(all);
          updated.set(value.conversation_id, current.map((send, i) => (i === index ? next : send)));
          persisted.set(clientId, shelfSignature(value));
          return updated;
        });
      }
      return false;
    },
  };
}

export { toRefusedSend, toWaitingSend };
