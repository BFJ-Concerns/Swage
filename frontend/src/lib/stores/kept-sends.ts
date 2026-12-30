// Kept sends — the one place that decides whose a message the person sent is:
// the page's, the gateway's, or the person's again.
//
// Every message sent from the page enters this ledger on Send. It has one
// owner at a time, and `state` says which:
//
//   `waiting`      the page's: not yet written to a connection.
//   `written`      on its way: written to a connection, with no word from the
//                  gateway since.
//   `held`         the gateway's, for a later turn. It stays kept here all the
//                  same, pictures included, since a plugin may still refuse it
//                  when that turn begins.
//   `returned`     the person's: refused, or never sent, for `reason`.
//   `unconfirmed`  the person's: the gateway was asked, and has no record
//                  of it.
//
// It stays in the ledger, and in the browser's shelf, until one of three
// explicit endings happens:
//
//   1. `accountedFor` or `turnAnswered`: the agent has the message, pictures
//      included. The conversation's record shows it on a turn that began with
//      it, or that turn has answered.
//   2. `takenByPerson`: the person took a given-back message into their
//      draft, cleared it, or explicitly sent it again (here or in another tab).
//   3. `conversationDeleted`: the conversation itself is confirmed gone
//      (optionally rescuing unsent messages into a draft first when deleted
//      elsewhere).
//
// Nothing else — not the end of its turn, not a shutdown frame, not another
// turn replaying, not a stream resetting, not the gateway taking it into its
// queue — can ever drop a kept send from memory or from storage.
//
// Nor is one ever called lost while it may still arrive. While it is on a
// connection that stands, the gateway answers for it there. Once it is
// `adrift` (that connection has gone, or its turn ended without a word of it)
// only the conversation's record can say, and `stillComing` is what the
// record says of a message that the gateway has yet to finish taking in.
//
// The sending page alone answers for a frame still on its way. A queued
// or refused message can be checked by any page. Once delivery checking
// has found no record, the original page also releases its claim.
//
// Notices are tracked per message (`clientId`) and per thread (`threadId`),
// never collapsed to one per conversation.

import { derived, get, writable, type Readable } from "svelte/store";

import { keepTogether } from "./drafts";
import type { MessageAttachment } from "../protocol/MessageAttachment";

/** A message sent while a turn runs (or waiting to be confirmed), kept in view
 *  until the gateway says it holds it for the next turn or runs it. */
export interface WaitingSend {
  /** Waiting for the conversation record, with no new send in progress. */
  readonly checkingDelivery?: boolean;
  /** The page that sent this may be frozen and still able to send. */
  readonly mayHaveArrived?: boolean;
  readonly client_id: string;
  readonly content: string;
  readonly attachments?: MessageAttachment[];
  /** The failed turn this message is another try at, where it is one. */
  readonly retry_of?: string;
  /** The question card on screen when the person pressed Send: a string id,
   *  null when no card was showing, or absent for retries and older saves. */
  readonly answering_approval_id?: string | null;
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
  /** The question card on screen when the person pressed Send: a string id,
   *  null when no card was showing, or absent for retries and older saves. */
  readonly answering_approval_id?: string | null;
  readonly timestamp: string;
  /**
   * The last state the browser saved, which can lag behind the connection.
   * `waiting`: not yet written to a connection. `written`: written to
   * one, with no word from the gateway since. `held`: the gateway holds it
   * for a later turn, which may yet refuse it. `returned`: given back to
   * the person, for `reason`.
   */
  readonly state: "waiting" | "written" | "held" | "returned";
  readonly reason?: string;
  /** The open page that sent it, which answers for it while it is on its way. */
  readonly page?: string;
  /** What the browser had no room to keep of it before the page was reloaded. */
  readonly left_out?: readonly string[];
}

/** Until a page takes over, only positive gateway evidence can settle
 *  another page's outstanding socket write. */
export type SendingPage = "open" | "closed" | "silent";

/** Whether `value`, as read back from the browser, is a kept send. */
export function isKeptSend(value: unknown): value is KeptSend {
  if (typeof value !== "object" || value === null) return false;
  const send = value as Record<string, unknown>;
  return typeof send.client_id === "string" && typeof send.conversation_id === "string" &&
    (send.thread_id === null || typeof send.thread_id === "string") &&
    typeof send.content === "string" && typeof send.timestamp === "string" &&
    (send.attachments === undefined || Array.isArray(send.attachments)) &&
    (send.retry_of === undefined || typeof send.retry_of === "string") &&
    (send.answering_approval_id === undefined || send.answering_approval_id === null || typeof send.answering_approval_id === "string") &&
    (send.state === "waiting" || send.state === "written" || send.state === "held" || send.state === "returned") &&
    (send.reason === undefined || typeof send.reason === "string") &&
    (send.page === undefined || typeof send.page === "string") &&
    (send.left_out === undefined || Array.isArray(send.left_out));
}

/** What a conversation's record says of messages it does not show yet. */
export interface OnTheWay {
  /** A branch may already be working before its first row appears. */
  readonly processing?: boolean;
  /** The client ids of the messages the gateway is taking in. */
  readonly arriving?: readonly string[];
  /** The page whose connection the gateway holds for the conversation. */
  readonly view?: string | null;
}

/** The client ids of the sends a read of the record is to settle. */
export interface SendsLookedFor extends ReadonlySet<string> {
  /** How many changes the ledger had seen when the read began: one changed
   *  since is no longer what the read was made for. */
  readonly asOf?: number;
}

/** Where a send is that only the conversation's record can settle. */
export interface AdriftSend {
  readonly conversationId: string;
  readonly clientId: string;
  readonly threadId: string | null;
}

/** A message the gateway says it holds, and the turn it holds it on, if any. */
export interface HeldMessage {
  readonly clientId: string;
  readonly turnId?: string;
}

/** One message that did not go, waiting for the person to act on it. */
export interface GivenBack {
  /** The page that sent this may be frozen and still able to send. */
  readonly mayHaveArrived?: boolean;
  readonly clientId: string;
  readonly conversationId: string;
  /** The thread it was sent on; null is the root thread. */
  readonly threadId: string | null;
}

export interface TrackedSend {
  /** The page that sent this may be frozen and still able to send. */
  readonly mayHaveArrived?: boolean;
  readonly client_id: string;
  readonly conversation_id: string;
  readonly thread_id: string | null;
  readonly content: string;
  readonly attachments?: MessageAttachment[];
  readonly retry_of?: string;
  readonly answering_approval_id?: string | null;
  readonly timestamp: string;
  readonly state: "waiting" | "written" | "held" | "unconfirmed" | "returned";
  /** Why the send came back. For an inherited send still being checked,
   *  restore it with this reason only if a fresh record lacks it. */
  readonly reason?: string;
  readonly page?: string;
  /** Written to a connection now gone, or left without a word when its turn
   *  ended: only the conversation's record can say whether it arrived. */
  readonly adrift?: boolean;
  /** A turn we have watched continuously since this input left the queue.
   *  Only then does its answer prove we did not miss a refusal. */
  readonly turn_id?: string;
  /** What was last known of it before the record proved to lack it. */
  readonly was?: "written" | "held";
  /** Why it did not arrive if the gateway proves not to hold it, once its
   *  turn has ended with no word that it does. */
  readonly endedBecause?: string;
  /** The sending page has heard a refusal, so its socket can no longer
   *  deliver this frame. The record must still be checked. */
  readonly reportedRefused?: boolean;
  readonly left_out?: readonly string[];
}

export interface KeptSendStorage {
  put(send: KeptSend): void;
  remove(clientId: string): void;
}

/** Stage the storage change and return the action that updates the live box. */
export type PrepareDraft = () => () => void;
/** Send relinquishes a draft. Send again replaces an unconfirmed message. */
export type SendSource = PrepareDraft | { replaces: string };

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
  /** Messages to check against the record. Another tab's outstanding
   *  writes are checked only for evidence that the gateway has them. */
  adrift(conversationId?: string): AdriftSend[];
  /** Snapshot the sends to check before a read. Omit the thread to cover
   *  the whole conversation, or pass null for just the main thread. */
  lookedFor(conversationId: string, threadId?: string | null): SendsLookedFor;
  /** Whether the gateway may still be taking `send` in, by a record without it. */
  stillComing(send: TrackedSend, record: OnTheWay | undefined): boolean;
  /** How many changes this ledger has seen, for `takeUp`. */
  readonly changes: number;
  /** Only dispatch once the browser has the message and its source has
   *  relinquished it. A full journal makes this wait for IndexedDB. */
  record(send: Omit<TrackedSend, "reason" | "page" | "state">, source?: SendSource): boolean | Promise<boolean>;
  markWaiting(conversationId: string, clientId: string): void;
  /** Transition `waiting` sends to `written` once flushed onto an admitted socket. */
  markWritten(conversationId: string, clientIds: readonly string[]): void;
  /** Transition a tracked send to `returned` with `reason`. */
  refuse(conversationId: string, clientId: string, reason: string): RefusedSend | undefined;
  /**
   * The connection `conversationId`'s messages were written to has gone, and
   * only those named in `stillWritten` are on the one that took its place.
   */
  connectionLost(conversationId: string, stillWritten: ReadonlySet<string>): void;
  /** On a new socket even an answer from the same turn may be for a
   *  different member of a batch. Check each held message by client id. */
  attached(conversationId: string): void;
  /**
   * The gateway holds these messages, in its queue or on a turn that has not
   * answered. Each stays kept, for the gateway may still refuse it. One the
   * record was thought to lack is no longer offered back.
   */
  heldByGateway(conversationId: string, held: Iterable<HeldMessage>, asOf?: number): void;
  /** `turnId` has answered, so the agent has every message it began with. */
  turnAnswered(conversationId: string, turnId: string): void;
  /**
   * The turn a send started has ended with no word that the gateway holds
   * the message. It stays kept, and is given back for `reason` where its
   * thread's record lacks it.
   */
  turnEnded(conversationId: string, clientId: string, reason: string): void;
  /**
   * An idle record lacks these sends. Restore a saved refusal or a message
   * left waiting, and mark the others unconfirmed. Leave any send that
   * changed after the read began, by `asOf`, as it is.
   */
  markUnconfirmed(conversationId: string, clientIds: SendsLookedFor, reason: string, heldReason?: string): void;
  /** Forget sends the gateway has confirmed by `client_id`. */
  accountedFor(conversationId: string, clientIds: Iterable<string>): TrackedSend[];
  /** Forget one send that the person took back into their draft, cleared, or resent. */
  takenByPerson(conversationId: string, clientId: string, receive?: PrepareDraft): boolean | Promise<boolean>;
  /**
   * Forget every send of a deleted conversation, marking it gone so late
   * events from its closing socket cannot add or resurrect sends.
   * When `rescue` is provided, unsent/given-back sends are handed to it
   * before being forgotten.
   */
  conversationDeleted(conversationId: string, rescue?: (sends: readonly TrackedSend[]) => () => void): boolean | Promise<boolean>;
  /**
   * Check sends kept by this browser, leaving outstanding writes with
   * their sending page until takeover. A message that has
   * changed on this page or in another tab since `kept` was read, when this
   * ledger had seen `readAt` changes, is left as that change made it.
   */
  takeUp(kept: readonly KeptSend[], missingReason: string, readAt?: number, sender?: SendingPage): WaitingSend[];
  /**
   * This page's connection heard `reason` for refusing a message another
   * page sent, read from the browser as `kept`. The reason is saved with the
   * message, for the page that sent it may never hear one, and the record is
   * still checked before the message is given back.
   */
  refusedElsewhere(kept: KeptSend, reason: string, readAt?: number): void;
  /**
   * Synchronise one kept send after another tab changed or removed its
   * browser record. Returns true when this ledger removed `clientId`.
   */
  syncFromStorage(clientId: string, read: () => Promise<unknown>): Promise<boolean>;
}

/** Refused by the gateway, with the conversation's record still to be checked. */
function heardRefused(send: TrackedSend): boolean {
  return send.state === "written" && send.reportedRefused === true;
}

function toKeptSend(send: TrackedSend): KeptSend {
  return {
    client_id: send.client_id,
    conversation_id: send.conversation_id,
    thread_id: send.thread_id,
    content: send.content,
    ...(send.attachments?.length ? { attachments: send.attachments } : {}),
    ...(send.retry_of ? { retry_of: send.retry_of } : {}),
    ...(send.answering_approval_id !== undefined ? { answering_approval_id: send.answering_approval_id } : {}),
    timestamp: send.timestamp,
    // What the record lacked is looked for again when the page next opens.
    state: send.state === "unconfirmed" ? send.was ?? "written" : heardRefused(send) ? "returned" : send.state,
    ...((send.state === "returned" || heardRefused(send)) && send.reason !== undefined ? { reason: send.reason } : {}),
    ...(send.page && !(send.state === "unconfirmed" && send.was === "written") ? { page: send.page } : {}),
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
    ...(send.answering_approval_id !== undefined ? { answering_approval_id: send.answering_approval_id } : {}),
    thread_id: send.thread_id,
    timestamp: send.timestamp,
    ...(send.mayHaveArrived ? { mayHaveArrived: true } : {}),
    ...(send.state === "written" && send.adrift ? { checkingDelivery: true } : {}),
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
    ...(send.answering_approval_id !== undefined ? { answering_approval_id: send.answering_approval_id } : {}),
    thread_id: send.thread_id,
    timestamp: send.timestamp,
    reason: givenBackBecause(send),
  };
}

function shelfSignature(send: KeptSend): string {
  const card = send.answering_approval_id === undefined
    ? ""
    : send.answering_approval_id === null
      ? "\0"
      : send.answering_approval_id;
  return `${send.state}\n${send.reason ?? ""}\n${send.retry_of ?? ""}\n${send.page ?? ""}\n${card}`;
}

/** `page` names this open page, which owns what is sent from it until it goes. */
export function createKeptSends(storage?: KeptSendStorage, page?: string): KeptSendsLedger {
  const byConversation = writable<ReadonlyMap<string, readonly TrackedSend[]>>(new Map());
  // Other tabs may have missed the acknowledgement. Look for their
  // writes by client id, but keep them out of this page's composer,
  // connection and recovery offers until the gateway confirms receipt.
  const elsewhere = new Map<string, KeptSend>();
  // What was last persisted to `storage` by client id, so unchanged records
  // are not rewritten and forgotten records are always removed.
  const persisted = new Map<string, string>();
  // For each deleted conversation, remember the sends this page
  // discarded or rescued. It may still inherit others on takeover.
  const gone = new Map<string, Set<string>>();
  const transferring = new Set<string>();
  // The change at which each send was last changed or heard of, counted over
  // the whole ledger, so that an older read of the browser's storage or of a
  // conversation's record can never overwrite a newer change.
  let changes = 0;
  const revisions = new Map<string, number>();

  function bumpRevision(clientId: string): number {
    changes += 1;
    revisions.set(clientId, changes);
    return changes;
  }

  function takeFromOtherPage(conversationId: string, clientId: string): KeptSend | undefined {
    const send = elsewhere.get(clientId);
    if (send?.conversation_id !== conversationId) return;
    elsewhere.delete(clientId);
    return send;
  }

  /** Make `change` to each of a conversation's sends, and keep what changed. */
  function changeSends(conversationId: string, change: (send: TrackedSend) => TrackedSend): void {
    if (gone.has(conversationId)) return;
    const changed: TrackedSend[] = [];
    updateConversation(conversationId, (current) => {
      const next = current.map((send) => {
        // The person is clearing or replacing this one. Saving it now would
        // put it back in the browser after its removal.
        if (transferring.has(send.client_id)) return send;
        const updated = change(send);
        if (updated !== send) changed.push(updated);
        return updated;
      });
      return changed.length > 0 ? next : current;
    });
    for (const send of changed) syncPut(send);
  }

  function isAdrift(send: TrackedSend): boolean {
    return send.state === "held" || (send.state === "written" && send.adrift === true);
  }

  function syncPut(send: TrackedSend): void {
    const revision = bumpRevision(send.client_id);
    if (!storage || send.mayHaveArrived) return;
    const record = toKeptSend(send);
    const sig = shelfSignature(record);
    if (persisted.get(send.client_id) === sig) return;
    persisted.delete(send.client_id);
    const saved = keepTogether(() => storage.put(record));
    if (!saved) persisted.set(send.client_id, sig);
    else {
      void saved.then((ok) => {
        if (ok && revisions.get(send.client_id) === revision) persisted.set(send.client_id, sig);
      });
    }
  }

  // When the journal was full, the old message stays visible while the
  // transaction runs. Do not let a second click transfer it twice.
  function finishTransfer(
    previous: string | undefined,
    saved: void | Promise<boolean>,
    commit: () => boolean,
  ): boolean | Promise<boolean> {
    if (!saved) return commit();
    if (previous) transferring.add(previous);
    return saved.then((ok) => {
      if (previous) transferring.delete(previous);
      return ok && commit();
    });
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
            ...(send.mayHaveArrived ? { mayHaveArrived: true } : {}),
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

    adrift(conversationId) {
      const all = get(byConversation);
      const sends = conversationId !== undefined ? all.get(conversationId) ?? [] : [...all.values()].flat();
      const checking = [...elsewhere.values()].filter((send) =>
        conversationId === undefined || send.conversation_id === conversationId);
      return [...sends.filter(isAdrift), ...checking].map((send) => ({
        conversationId: send.conversation_id,
        clientId: send.client_id,
        threadId: send.thread_id,
      }));
    },

    lookedFor(conversationId, threadId) {
      const sends = this.adrift(conversationId).filter((send) => threadId === undefined || send.threadId === threadId);
      return Object.assign(new Set(sends.map((send) => send.clientId)), { asOf: changes });
    },

    stillComing(send, record) {
      if (!record) return false;
      if (record.arriving?.includes(send.client_id)) return true;
      // The page that sent it has gone, and the gateway has yet to notice: it
      // may not have read all that the page wrote to it.
      // Once queued, the frame has already been read. The sender may
      // still hold the socket long after the gateway refused that input.
      return send.state !== "held" && !send.reportedRefused &&
        send.page !== undefined && send.page !== page && record.view === send.page;
    },

    get changes() {
      return changes;
    },

    record(send, source) {
      const { conversation_id: conversation, client_id: id } = send;
      if (gone.has(conversation)) return false;
      const replaces = typeof source === "object" ? source.replaces : undefined;
      if (replaces) {
        const previous = this.get(conversation, replaces);
        if (previous?.state !== "unconfirmed" || previous.thread_id !== send.thread_id || transferring.has(replaces)) return false;
      }
      // If the page closes between saving and dispatching, recovery must
      // check the record before offering the message again.
      const tracked: TrackedSend = { ...send, state: "written", ...(page ? { page } : {}) };
      const record = toKeptSend(tracked);
      let clearDraft: (() => void) | undefined;
      const saved = keepTogether(() => {
        storage?.put(record);
        if (replaces) storage?.remove(replaces);
        if (typeof source === "function") clearDraft = source();
      });
      return finishTransfer(replaces, saved, () => {
        if (gone.has(conversation)) {
          storage?.remove(id);
          return false;
        }
        bumpRevision(id);
        persisted.set(id, shelfSignature(record));
        if (replaces) {
          bumpRevision(replaces);
          persisted.delete(replaces);
        }
        updateConversation(conversation, (current) => [
          ...current.filter((item) => item.client_id !== replaces), tracked,
        ]);
        clearDraft?.();
        return true;
      });
    },

    markWaiting(conversationId, clientId) {
      changeSends(conversationId, (send) =>
        send.state === "written" && send.client_id === clientId ? { ...send, state: "waiting" } : send);
    },

    markWritten(conversationId, clientIds) {
      const ids = new Set(clientIds);
      changeSends(conversationId, (send) =>
        send.state === "waiting" && ids.has(send.client_id) ? { ...send, state: "written" } : send);
    },

    connectionLost(conversationId, stillWritten) {
      // Nothing of this is kept in the browser: whoever opens it there next
      // finds the connection gone in any case.
      updateConversation(conversationId, (current) => current.map((send) =>
        send.state === "written" && !stillWritten.has(send.client_id) ? { ...send, adrift: true } : send));
    },

    attached(conversationId) {
      changeSends(conversationId, (send) => {
        if (send.state !== "held" || !send.turn_id) return send;
        const { turn_id: _turn, ...held } = send;
        return held;
      });
    },

    heldByGateway(conversationId, held, asOf = Infinity) {
      const turns = new Map(Array.from(held, ({ clientId, turnId }) => [clientId, turnId]));
      if (turns.size === 0) return;
      for (const [clientId, turnId] of turns) {
        const other = takeFromOtherPage(conversationId, clientId);
        if (!other) continue;
        const send: TrackedSend = { ...other, state: "held", turn_id: turnId };
        updateConversation(conversationId, (current) => [...current, send]);
        syncPut(send);
      }
      changeSends(conversationId, (send) => {
        // One given back is the person's, whatever an older read says.
        if (!turns.has(send.client_id) || send.state === "returned") return send;
        // A read begun before the refusal can still show the row it removed.
        const toldRefused = send.state === "unconfirmed" || heardRefused(send) || (send.state === "held" && send.reason !== undefined);
        if (toldRefused && (revisions.get(send.client_id) ?? 0) > asOf) return send;
        const turnId = turns.get(send.client_id);
        if (send.state === "held" && send.turn_id === turnId) return send;
        const { mayHaveArrived: _uncertain, reason: _reason, was: _was, adrift: _adrift, turn_id: _turn, endedBecause: _because, reportedRefused: _refused, ...message } = send;
        return { ...message, state: "held", ...(turnId ? { turn_id: turnId } : {}) };
      });
    },

    turnAnswered(conversationId, turnId) {
      const begunWith = (get(byConversation).get(conversationId) ?? [])
        .filter((send) => send.state === "held" && send.turn_id === turnId);
      if (begunWith.length > 0) this.accountedFor(conversationId, begunWith.map((send) => send.client_id));
    },

    refuse(conversationId, clientId, reason) {
      if (gone.has(conversationId)) return undefined;
      let refused: TrackedSend | undefined;
      updateConversation(conversationId, (current) => {
        const index = current.findIndex((send) => send.client_id === clientId);
        if (index < 0) return current;
        const updated: TrackedSend = { ...current[index], state: "returned", reason, mayHaveArrived: false };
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
        send.client_id === clientId ? { ...send, endedBecause: reason, adrift: true } : send));
    },

    markUnconfirmed(conversationId, clientIds, reason, heldReason = reason) {
      const asOf = clientIds.asOf ?? Infinity;
      changeSends(conversationId, (send) => {
        if (!clientIds.has(send.client_id) || (revisions.get(send.client_id) ?? 0) > asOf) return send;
        if (send.state === "held") {
          // Another page heard why Swage refused it, and saved that.
          if (send.reason !== undefined) return { ...send, state: "returned" };
          return { ...send, state: "unconfirmed", was: "held", reason: heldReason };
        }
        if (send.state === "written") {
          if (send.reason !== undefined && !send.mayHaveArrived) return { ...send, state: "returned" };
          const explanation = send.mayHaveArrived
            ? "The other tab did not answer. Your message may have arrived. Check the conversation before sending it again."
            : send.endedBecause ?? reason;
          return { ...send, state: "unconfirmed", was: "written", reason: explanation };
        }
        return send;
      });
    },

    accountedFor(conversationId, clientIds) {
      const ids = new Set(clientIds);
      if (ids.size === 0) return [];
      const removed: TrackedSend[] = [];
      for (const id of ids) {
        const other = takeFromOtherPage(conversationId, id);
        if (other) removed.push(other);
      }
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

    takenByPerson(conversationId, clientId, receive) {
      const send = this.get(conversationId, clientId);
      if (transferring.has(clientId)) return false;
      if (send?.state !== "returned" && (receive || send?.state !== "unconfirmed")) return false;
      let showDraft: (() => void) | undefined;
      const saved = keepTogether(() => {
        showDraft = receive?.();
        storage?.remove(clientId);
      });
      return finishTransfer(clientId, saved, () => {
        bumpRevision(clientId);
        persisted.delete(clientId);
        updateConversation(conversationId, (current) => current.filter((send) => send.client_id !== clientId));
        showDraft?.();
        return true;
      });
    },

    conversationDeleted(conversationId, rescue) {
      // Stop watching other pages' writes. Their shared copies still
      // belong to the sender or the page that takes over when it closes.
      for (const [id, other] of elsewhere) {
        if (other.conversation_id === conversationId) elsewhere.delete(id);
      }
      const finished = gone.get(conversationId) ?? new Set<string>();
      gone.set(conversationId, finished);
      const standing = this.snapshotFor(conversationId);
      if (!rescue) {
        updateConversation(conversationId, () => []);
        for (const send of standing) {
          finished.add(send.client_id);
          syncRemove(send.client_id);
        }
        return true;
      }
      let showDraft: () => void;
      const saved = keepTogether(() => {
        showDraft = rescue(standing);
        for (const send of standing) storage?.remove(send.client_id);
      });
      return finishTransfer(undefined, saved, () => {
        for (const { client_id } of standing) {
          finished.add(client_id);
          bumpRevision(client_id);
          persisted.delete(client_id);
        }
        updateConversation(conversationId, (current) => current.filter((send) => !finished.has(send.client_id)));
        showDraft();
        return true;
      });
    },

    takeUp(kept, missingReason, readAt = 0, sender) {
      const waiting: WaitingSend[] = [];
      for (const send of kept) {
        const finished = gone.get(send.conversation_id);
        if (finished?.has(send.client_id)) continue;
        // `kept` was read before this change to the message was heard of.
        if ((revisions.get(send.client_id) ?? 0) > readAt) continue;
        const tracked = get(byConversation).get(send.conversation_id) ?? [];
        if (tracked.some((existing) => existing.client_id === send.client_id)) continue;
        if (sender === "open" && (send.state === "waiting" || send.state === "written")) {
          if (!finished) elsewhere.set(send.client_id, send);
          continue;
        }
        elsewhere.delete(send.client_id);
        persisted.set(send.client_id, shelfSignature(send));
        const { state, reason, ...message } = send;
        // The socket can flush before the browser saves that it did. Even
        // a saved waiting message needs the same check as a written one.
        // Keep any reason for giving it back until the record settles it.
        const taken: TrackedSend = state === "held" ? send : {
          ...message, state: "written", adrift: true,
          mayHaveArrived: sender === "silent" && send.page !== undefined && state !== "returned",
          reportedRefused: state === "returned",
          reason: state === "written" ? undefined : reason ?? missingReason,
        };
        updateConversation(send.conversation_id, (current) => [...current, taken]);
        bumpRevision(taken.client_id);
        if (taken.state === "written") waiting.push(toWaitingSend(taken));
      }
      return waiting;
    },

    refusedElsewhere(kept, reason, readAt) {
      const { client_id: id, conversation_id: conversation } = kept;
      this.takeUp([{ ...kept, state: "returned", reason }], reason, readAt);
      const send = this.get(conversation, id);
      if (!send || !heardRefused(send) || send.reason !== reason) return;
      // The browser still has it as it was before the refusal.
      persisted.delete(id);
      syncPut(send);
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
        let removed = elsewhere.delete(clientId);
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
      if (!isKeptSend(value) || value.client_id !== clientId) return false;
      // Another page may have seen the acknowledgement this socket
      // missed. Keep the message for a fresh check here as well.
      if (value.state === "held" && this.get(value.conversation_id, clientId)?.state === "written") {
        persisted.set(clientId, shelfSignature(value));
        this.heldByGateway(value.conversation_id, [{ clientId }]);
      }
      if (value.state === "returned") {
        byConversation.update((all) => {
          const current = all.get(value.conversation_id);
          if (!current) return all;
          const index = current.findIndex((send) => send.client_id === clientId);
          if (index < 0) return all;
          const existing = current[index]!;
          // Another tab's saved reason cannot by itself settle a delivery.
          // The page sending on a live connection still owns its message.
          // It is kept for the day this page finds the message gone too.
          const reason = value.reason ?? existing.reason;
          const held = existing.state === "held";
          if (!(held || (existing.state === "written" && existing.adrift)) || existing.reason === reason) return all;
          const next: TrackedSend = held ? { ...existing, reason } : { ...existing, reason, reportedRefused: true };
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
