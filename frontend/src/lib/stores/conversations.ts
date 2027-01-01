// Conversation store — owns the conversation list, active conversation, and CRUD state.
//
// Components read from this store and emit events that trigger updates.
// The store calls the HTTP API client to persist changes and fetch data.

import { fromStore, get, writable } from "svelte/store";

import type {
  ChosenPermissions,
  ConversationBranch,
  ConversationSummary,
  ConversationDetail,
  ConversationThreadDetail,
  MessageView,
  ToolCallView,
} from "../types";
import type { ActiveHelperView as WireActiveHelperView } from "../protocol/ActiveHelperView";
import type { MessageView as WireMessageView } from "../protocol/MessageView";
import type { QueuedMessageView as WireQueuedMessageView } from "../protocol/QueuedMessageView";
import type { ConversationDeletionResponse } from "../protocol/ConversationDeletionResponse";
import type { Effort } from "../protocol/Effort";
import * as api from "../api/conversations";
import { askSessionEffort, forgetSessionEffort } from "./session-effort";
import { isPersonsMessage } from "../message-authorship";
import { textThenCalls, type MessagePart, type RunEntry } from "../message-parts";
import type { SendsLookedFor } from "./kept-sends";

type RecordRefresh = {
  /** A newer event can retire the read while it is in flight. */
  isCurrent?: () => boolean;
  /** A terminal event needs a record that actually contains its ending. */
  accepts?: (record: ConversationDetail) => boolean;
  reportFailure?: boolean;
  /** A branch switch reads its transcript and keeps the conversation's shared queue. */
  refreshQueue?: boolean;
  /** Local rows present when this ending was first observed, including on retries. */
  before?: MessageView[];
};

function conversationViewKey(id: string, threadId: string | null): string {
  return threadId ?? id;
}

export interface ConversationStore {
  readonly conversations: ConversationSummary[];
  readonly activeConversation: ConversationDetail | null;
  /** The conversation being opened, until its first read is in view. */
  readonly openingConversationId?: string | null;
  readonly isLoading: boolean;
  readonly historyRecoveryIncomplete?: boolean;
  loadConversations(topicId: string | null): Promise<void>;
  refreshConversations?(): Promise<void>;
  /**
   * Open a conversation on `thread`: a branch by its id, the main thread for
   * null. Left out, it opens on the thread something last happened on, which
   * the gateway names, and never on a branch that was set aside.
   * `onSelected` is given the conversation's record, whose messages are the
   * main thread's whichever thread is shown.
   */
  selectConversation(
    id: string,
    shouldInstall?: () => boolean,
    onSelected?: (record: ConversationDetail) => void,
    thread?: string | null,
  ): Promise<void>;
  // topicId is required by the underlying store but optional here so that
  // the router-aware proxy in App.svelte can satisfy this interface without
  // threading topicId through every intermediate component. `shouldInstall`
  // is asked once the gateway has answered: when it says no, the created
  // session is neither listed nor activated here — the caller has moved on,
  // and the session waits in its own scope's records. Resolves with the id
  // of the session the gateway made, brought into view or not, where the
  // store that made it says.
  createConversation(
    topicId?: string | null,
    selectedModelId?: string | null,
    agentId?: string | null,
    effort?: Effort | null,
    shouldInstall?: () => boolean,
    permissions?: ChosenPermissions | null,
  ): Promise<string | void>;
  /**
   * Deletes the conversation, resolving once it is gone. What the gateway
   * says went with it or was kept is for whoever provides this store to
   * tell the person; a component that asks for the deletion reads nothing
   * from the answer.
   */
  deleteConversation(id: string): Promise<unknown>;
  // Drops the active conversation without touching the server — used when the
  // selected topic changes so a conversation from the old topic can't linger
  // as the target of the composer.
  clearActiveConversation(): void;
  appendOptimisticUserMessage(message: {
    attachments?: MessageView["attachments"];
    client_id?: string;
    content: string;
    timestamp: string;
    thread_id?: string;
    failure_message?: string;
    provider_failure?: MessageView["provider_failure"];
  }, conversationId?: string | null): void;
  appendAssistantMessage(message: {
    content: string;
    timestamp: string;
    turn_state: Extract<
      MessageView["turn_state"],
      "completed" | "refused" | "incomplete" | "failed" | "interrupted" | "cancelled"
    > | null;
    /** The thread the reply belongs to; absent means the thread in view. */
    thread_id?: string;
    turn_id?: string;
    /** The reply as it was drawn while it ran; absent, its text alone. */
    parts?: MessageView["parts"];
    failure_message?: string;
    provider_failure?: MessageView["provider_failure"];
  }, conversationId?: string | null): void;
  /**
   * Install a message the gateway recorded and announced — a row nobody at
   * this client typed, such as a schedule's brief or a delegation's notice —
   * on the conversation it names, exactly as the gateway holds it.
   */
  appendRecordedMessage(message: WireMessageView, conversationId: string, queuedId?: string): void;
  /** Show a message the gateway is holding for the conversation's next turn. */
  appendQueuedMessage(queued: WireQueuedMessageView, conversationId: string): void;
  restoreQueuedMessages?(inputs: WireQueuedMessageView[], conversationId: string): void;
  /** Drop the held messages a drain took, by id; later arrivals stay held. */
  clearQueuedMessages(conversationId: string, queuedIds: string[]): void;
  /** Update the running detached helpers shown for the active conversation. */
  setActiveHelpers?(conversationId: string, helpers: WireActiveHelperView[]): void;
  /**
   * Settle the person's request as a turn that ended without a reply, with
   * its terminal state and the tool calls it issued: the request the turn
   * names, else the one sent with the client id, else the latest waiting.
   */
  settleUnansweredRequest?(
    settlement: {
      turn_state: Extract<MessageView["turn_state"], "completed" | "refused" | "incomplete" | "failed" | "interrupted" | "cancelled">;
      tool_calls: ToolCallView[];
      /** Reasoning and calls recorded before the unanswered turn ended. */
      entries?: RunEntry[];
      turn_id?: string;
      thread_id?: string | null;
      /** The client id the request was sent with, while no row names its turn. */
      client_id?: string;
      failure_message?: string;
      provider_failure?: MessageView["provider_failure"];
      step_failure_notices?: MessageView["step_failure_notices"];
    },
    conversationId?: string | null,
  ): void;
  /**
   * Put the gateway's record of a person's message in place of the copy the
   * view shows: found by the client id it was sent with, when there is one,
   * else by the recorded id; a request the view does not show joins its
   * thread. Carries its text, turn and, for a turn that ended without a
   * reply, why.
   */
  adoptRecordedRequest?(message: WireMessageView, conversationId: string): void;
  /** Drop messages the conversation no longer holds, by id. */
  discardOptimisticRequest?(clientId: string, conversationId: string): void;
  removeMessages?(messageIds: string[], conversationId: string): void;
  /** Install a fetched snapshot only when its owner is still selected. */
  replaceActiveConversationIfCurrent?(conversation: ConversationDetail): void;
  /** Re-read the selected thread, allowing the caller to reject an obsolete read. */
  refreshActiveConversation(shouldInstall?: () => boolean): Promise<void>;

  // ---- Threads and branches ------------------------------------------------
  // A conversation starts on its root thread. Branching at an earlier message
  // opens a sibling thread that carries the history up to that message and
  // diverges after it; the history and the composer follow whichever thread
  // is active, and the root is never overwritten by exploring a branch.

  /** The thread the history and composer show; null is the root thread. */
  readonly activeThreadId?: string | null;
  /** The active conversation's branches, oldest first. */
  readonly branches?: ConversationBranch[];
  /** Show `threadId`'s messages, or the root thread's for null. */
  selectThread?(threadId: string | null): Promise<void>;
  /** Branch at the anchor and return the child ID once it is in view. */
  branchFrom?(messageId: string, before?: boolean, signal?: AbortSignal): Promise<string | null>;
  /**
   * Show a branch of `conversationId` made elsewhere, such as by a reply
   * control, and list it among its branches; nothing while another
   * conversation is active.
   */
  openBranch?(conversationId: string, branch: ConversationBranch): Promise<void>;
  /** Set the active branch aside and return to the root thread. */
  abandonActiveBranch?(): Promise<void>;
  /**
   * Read the active conversation's branches again, for one made or set
   * aside somewhere else: another tab, or an agent the person allowed.
   */
  refreshBranches?(): Promise<void>;
}

// Sort conversations by last_activity, newest first.
function sortByRecency(list: ConversationSummary[]): ConversationSummary[] {
  return [...list].sort(
    (a, b) =>
      new Date(b.last_activity).getTime() - new Date(a.last_activity).getTime(),
  );
}

/** The states of a turn that has not yet ended. */
const liveTurnStates: ReadonlySet<string> = new Set(["pending", "processing", "awaiting_approval", "delegating"]);

export function createConversationStore(
  onRecordRead?: (record: ConversationDetail, threadId: string | null, checkMissing?: SendsLookedFor) => void,
  waitingSendsToCheck?: (id: string, threadId?: string | null) => SendsLookedFor,
  onThreadSwitch?: (conversationId: string, threadId: string | null) => void,
): Omit<ConversationStore, "deleteConversation"> & {
  /** Deletes the conversation and gives the gateway's account of what went with it. */
  deleteConversation(id: string): Promise<ConversationDeletionResponse>;
  refreshConversationRecord(id: string, threadId: string | null, options?: RecordRefresh): Promise<ConversationDetail | undefined>;
  branchIdFor(id: string, threadId: string | null): string | null;
  identifyRoot(id: string, threadId: string): void;
  /** Resolves once no conversation is being opened: each first read is in view or was given up. */
  whenOpened(): Promise<void>;
} {
  const drainedQueueIds = new Map<string, Map<string, number>>();
  // Rows the gateway has deleted. A deleted row never returns, so a record
  // that still shows one was read before it went.
  const deletedRows = new Set<string>();

  // Back the custom API with real Svelte stores so async updates re-render
  // mounted components instead of leaving them stuck on initial state.
  const conversationsStore = writable<ConversationSummary[]>([]);
  const activeConversationStore = writable<ConversationDetail | null>(null);
  const isLoadingStore = writable(false);
  const isSelectingStore = writable(false);
  let selectionRequest = 0;
  let threadSelection = 0;
  const activeThreadIdStore = writable<string | null>(null);
  const branchesStore = writable<ConversationBranch[]>([]);
  const incompleteRecords = writable<ReadonlySet<string>>(new Set());
  const incompleteRecordsState = fromStore(incompleteRecords);
  let nextRecordRead = 0;
  const installedTranscriptReads = new Map<string, number>();
  const installedQueueReads = new Map<string, number>();
  const rootThreads = new Map<string, string>();

  function rememberRoot(detail: ConversationDetail): void {
    if (detail.root_thread_id !== undefined) rootThreads.set(detail.id, detail.root_thread_id);
  }

  function branchIdFor(id: string, threadId: string | null): string | null {
    return threadId === rootThreads.get(id) ? null : threadId;
  }

  function markIncomplete(key: string, incomplete: boolean): void {
    incompleteRecords.update((current) => {
      if (current.has(key) === incomplete) return current;
      const updated = new Set(current);
      if (incomplete) updated.add(key);
      else updated.delete(key);
      return updated;
    });
  }

  const conversationsState = fromStore(conversationsStore);
  const activeConversationState = fromStore(activeConversationStore);
  const isLoadingState = fromStore(isLoadingStore);
  const isSelectingState = fromStore(isSelectingStore);
  const activeThreadIdState = fromStore(activeThreadIdStore);
  const branchesState = fromStore(branchesStore);
  // Counts each change to the list, so that a read of the branches begun
  // before one made here is known to be older than it.
  // The conversation being opened and the end of its first read, kept or
  // not.
  let opening: { id: string; settled: Promise<void> } | null = null;
  let branchChanges = 0;
  branchesStore.subscribe(() => { branchChanges += 1; });

  // Read a conversation, recording the effort it holds for every composer
  // that shows it.
  function readConversation(id: string): Promise<ConversationDetail> {
    const recordEffort = askSessionEffort(id);
    return api.getConversation(id).then((detail) => {
      recordEffort(detail.effort ?? null);
      return detail;
    });
  }

  function withoutDeletedRows<T extends { messages: MessageView[] }>(record: T): T {
    return record.messages.some((row) => row.id && deletedRows.has(row.id))
      ? { ...record, messages: record.messages.filter((row) => !row.id || !deletedRows.has(row.id)) }
      : record;
  }

  // The summary and the account at each compaction belong to the same
  // thread as the messages. Never carry them across from another thread.
  function onBranch(detail: ConversationDetail, branch: ConversationThreadDetail): ConversationDetail {
    return {
      ...detail,
      messages: branch.messages,
      compactions: branch.compactions,
      queued: branch.queued,
      processing: branch.state === "processing",
    };
  }

  function withoutTranscript(detail: ConversationDetail): ConversationDetail {
    return { ...detail, messages: [], compactions: undefined };
  }

  // A thread still working can show that a message arrived, never that one
  // did not. What it shows is as fresh as the read.
  function arrivalsOnly(checkMissing: SendsLookedFor | undefined): SendsLookedFor | undefined {
    return checkMissing && Object.assign(new Set<string>(), { asOf: checkMissing.asOf });
  }

  // The branch a conversation opens on, or null for its main thread. A
  // thread the caller names is the one, set aside or not, where it is the
  // main thread or one of the conversation's branches. With none named it is
  // the thread the gateway says something last happened on, which is never
  // one set aside. A branch the list read beside the record does not hold
  // gives the main thread, which is always there to open: it belongs to
  // another conversation, or was made or closed between the two reads.
  function branchToOpenOn(
    detail: ConversationDetail, branches: ConversationBranch[], thread: string | null | undefined,
  ): string | null {
    const wanted = thread === undefined ? detail.most_recent_thread_id : thread;
    if (wanted === undefined || wanted === null || wanted === detail.root_thread_id) return null;
    const listed = branches.find((branch) => branch.child_thread_id === wanted);
    return listed && (thread !== undefined || listed.state !== "abandoned") ? wanted : null;
  }

  // Load a conversation's record and its branches together, so the thread
  // switcher never shows a stale set beside a fresh history, and with them
  // the branch it opens on, so the main thread is never shown on the way to
  // another.
  async function loadConversationDetail(
    id: string,
    shouldInstall: () => boolean,
    onSelected?: (record: ConversationDetail) => void,
    thread?: string | null,
  ): Promise<void> {
    // The root read supplies arrivals and the sending socket for every
    // thread. Capture the sends before that read, even though we don't yet
    // know which branch will open. A later takeover needs a fresher read.
    const checkMissing = waitingSendsToCheck?.(id);
    const [root, branches] = await Promise.all([
      readConversation(id),
      api.listBranches(id),
    ]);
    if (!shouldInstall()) return;
    rememberRoot(root);
    const branchId = branchToOpenOn(root, branches, thread);
    // A branch that cannot be read is still the one shown, empty and with
    // the offer to read it again, as when a switch to it fails.
    const branch = branchId === null ? undefined : await api.getThread(branchId).then(withoutDeletedRows, () => null);
    if (!shouldInstall()) return;
    const detail = withoutDeletedRows(root);
    threadSelection += 1;
    // Stop may have put a message back after the root was read. Always
    // pair a transcript with the queue from its own snapshot.
    const selected = branch ? onBranch(detail, branch) : branch === null ? withoutTranscript(detail) : detail;
    activeConversationStore.set(selected);
    activeThreadIdStore.set(branchId);
    branchesStore.set(branches);
    markIncomplete(conversationViewKey(id, null), false);
    onRecordRead?.(detail, null, checkMissing);
    if (branchId !== null) {
      markIncomplete(conversationViewKey(id, branchId), branch === null);
      // A send is reported missing only by the record of an idle thread.
      if (branch) {
        onRecordRead?.(
          selected, branchId,
          branch.state === "processing" ? arrivalsOnly(checkMissing) : checkMissing,
        );
      }
    }
    onSelected?.(detail);
  }

  async function showThread(threadId: string | null): Promise<void> {
    const active = get(activeConversationStore);
    if (!active) return;
    const selection = ++threadSelection;
    // Install the destination before reading it so live rows can arrive
    // while its snapshot is in flight. The refresh merges those rows.
    if (get(activeThreadIdStore) !== threadId) {
      activeThreadIdStore.set(threadId);
      activeConversationStore.set(withoutTranscript(active));
      onThreadSwitch?.(active.id, threadId);
    }
    await refreshConversationRecord(active.id, threadId, {
      // A pending conversation navigation can fail. Until a new view is
      // installed, this thread still owns its transcript read.
      isCurrent: () => threadSelection === selection &&
        get(activeConversationStore)?.id === active.id,
      reportFailure: true,
      refreshQueue: get(incompleteRecords).has(conversationViewKey(active.id, threadId)),
    });
  }

  async function whenOpened(): Promise<void> {
    for (let waited: typeof opening = null; opening && opening !== waited;) {
      waited = opening;
      await waited.settled;
    }
  }

  function listBranch(branch: ConversationBranch): void {
    branchesStore.update((branches) =>
      branches.some((listed) => listed.child_thread_id === branch.child_thread_id)
        ? branches
        : [...branches, branch],
    );
  }

  function replaceActiveConversationIfCurrent(conversation: ConversationDetail): void {
    if (get(activeConversationStore)?.id === conversation.id) {
      activeConversationStore.set(conversation);
    }
  }

  // Keep the record's ordering and supplement it with local rows the read
  // hasn't accounted for. The submission ID follows a send into the queue
  // and transcript; the gateway's message ID identifies a recorded row.
  function reconcileMessages(
    recorded: MessageView[],
    current: MessageView[],
    before: MessageView[],
    recordedBefore: ReadonlySet<string>,
    confirmedClients: Set<string>,
  ): MessageView[] {
    const recordedPositions = new Map(recorded.map((message, index) => [message.id, index] as const));
    const replies = new Set(recorded.filter((message) => message.role === "assistant")
      .map((message) => message.turn_id).filter(Boolean));
    const previous = new Set(before);
    const submissions = new Map<string, number>();
    recorded.forEach((message, index) => {
      if (message.client_id) submissions.set(message.client_id, index);
    });
    const merged = [...recorded];
    const localRows: MessageView[] = [];
    for (const row of current) {
      const position = row.id !== undefined ? recordedPositions.get(row.id) :
        row.client_id ? submissions.get(row.client_id) : undefined;
      if (position !== undefined) {
        if (row.id !== undefined || !previous.has(row)) {
          merged[position] = preferSettledMessage(row, merged[position]);
        }
        continue;
      }
      if (row.id !== undefined) {
        // A complete read can omit a request the gateway removed while
        // the socket was away. Keep rows first seen during the read.
        if (recordedBefore.has(row.id)) continue;
      } else if (row.client_id) {
        if (confirmedClients.has(row.client_id)) continue;
      } else if (previous.has(row) || (row.role === "assistant" && row.turn_id && replies.has(row.turn_id))) {
        continue;
      }
      localRows.push(row);
    }
    for (const row of localRows) {
      const timestamp = Date.parse(row.timestamp);
      const later = merged.findIndex((message) => Date.parse(message.timestamp) > timestamp);
      merged.splice(later < 0 ? merged.length : later, 0, row);
    }
    return merged;
  }

  function preferSettledMessage(current: MessageView, incoming: MessageView): MessageView {
    if (current.turn_state && !liveTurnStates.has(current.turn_state) &&
        (!incoming.turn_state || liveTurnStates.has(incoming.turn_state))) {
      return {
        ...incoming,
        turn_state: current.turn_state,
        parts: current.parts ?? incoming.parts,
        failure_message: current.failure_message ?? incoming.failure_message,
        provider_failure: current.provider_failure ?? incoming.provider_failure,
        refused_because: current.refused_because ?? incoming.refused_because,
        step_failure_notices: current.step_failure_notices ?? incoming.step_failure_notices,
      };
    }
    return incoming;
  }

  async function refreshConversationRecord(
    id: string,
    threadId: string | null,
    {
      isCurrent = () => true, accepts = () => true, reportFailure = false,
      refreshQueue = true, before,
    }: RecordRefresh = {},
  ): Promise<ConversationDetail | undefined> {
    const read = ++nextRecordRead;
    const initial = get(activeConversationStore);
    const initialThread = get(activeThreadIdStore);
    const heldBefore = new Set(initial?.id === id ? initial.queued?.map((input) => input.id) : []);
    let branchId = branchIdFor(id, threadId);
    const canInstall = (key: string) => isCurrent() && read > (installedTranscriptReads.get(key) ?? 0);
    const checkMissing = waitingSendsToCheck?.(id, branchId);
    const checkingMissing = Boolean(checkMissing?.size);
    const knownConversation = !refreshQueue && !checkingMissing && branchId !== null && initial?.id === id
      ? initial : undefined;

    let record: ConversationDetail;
    try {
      const [root, thread] = await Promise.all([
        knownConversation ?? readConversation(id),
        // Check arrivals and the sending socket before reading the branch
        // snapshot, so a message entering storage cannot fall between reads.
        !checkingMissing && branchId !== null && (knownConversation || rootThreads.has(id))
          ? api.getThread(branchId) : undefined,
      ]);
      rememberRoot(root);
      // The first read of a newly created conversation may be the one
      // that resolves a queued turn's explicit thread id to the root.
      branchId = branchIdFor(id, threadId);
      if (!isCurrent()) return;
      const branch = branchId === null ? undefined : thread ?? await api.getThread(branchId);
      record = withoutDeletedRows(branch ? onBranch(root, branch) : root);
    } catch (error) {
      if (!reportFailure) throw error;
      const key = conversationViewKey(id, branchId);
      if (canInstall(key)) markIncomplete(key, true);
      return;
    }

    const key = conversationViewKey(id, branchId);
    if (!isCurrent()) return;
    if (!accepts(record)) {
      if (reportFailure && canInstall(key)) markIncomplete(key, true);
      return;
    }

    // A superseded read can still confirm a send, but cannot report one missing.
    onRecordRead?.(record, branchId, !canInstall(key) ? undefined
      : record.processing ? arrivalsOnly(checkMissing) : checkMissing);
    if (!canInstall(key)) return;
    installedTranscriptReads.set(key, read);
    markIncomplete(key, false);
    const current = get(activeConversationStore);
    if (current?.id !== id) return record;

    // Each thread shares the session's queue. Do not let an older read on a
    // different thread overwrite it, or put a drained input back in it.
    let queued = current.queued;
    if (!knownConversation && read > (installedQueueReads.get(id) ?? 0)) {
      const drained = drainedQueueIds.get(id);
      // A drain only invalidates reads already under way. A later read
      // can show the same input restored by Stop while we were away.
      const held = (record.queued ?? []).filter((input) => {
        if ((drained?.get(input.id) ?? -1) >= read) return false;
        drained?.delete(input.id);
        return true;
      });
      const ids = new Set(held.map((input) => input.id));
      queued = sortQueued([
        ...held,
        ...(queued ?? []).filter((input) => !heldBefore.has(input.id) && !ids.has(input.id)),
      ]);
      installedQueueReads.set(id, read);
    }
    const confirmedClients = new Set((queued ?? []).flatMap((input) => input.client_id ? [input.client_id] : []));
    const inView = get(activeThreadIdStore) === branchId;
    const messagesAtReadStart = initial?.id === id && initialThread === branchId ? initial.messages : [];
    const recordedBefore = new Set(messagesAtReadStart.flatMap((row) => row.id === undefined ? [] : [row.id]));
    activeConversationStore.set({
      ...(inView ? record : current),
      queued,
      messages: inView
        ? reconcileMessages(record.messages, current.messages, before ?? messagesAtReadStart, recordedBefore, confirmedClients)
        : current.messages,
    });
    return record;
  }

  function sortQueued(items: WireQueuedMessageView[]): WireQueuedMessageView[] {
    return [...items].sort((a, b) => {
      if (!!a.interrupt_turn_id !== !!b.interrupt_turn_id) return a.interrupt_turn_id ? -1 : 1;
      const diff = Date.parse(a.queued_at) - Date.parse(b.queued_at);
      return Number.isNaN(diff) ? 0 : a.interrupt_turn_id ? -diff : diff;
    });
  }

  function rememberDrained(conversationId: string, ids: string[]): void {
    const seen = drainedQueueIds.get(conversationId) ?? new Map<string, number>();
    for (const id of ids) seen.set(id, nextRecordRead);
    drainedQueueIds.set(conversationId, seen);
  }

  function belongsToView(conversation: ConversationDetail, threadId: string | null | undefined): boolean {
    if (threadId === undefined) return true;
    const selected = get(activeThreadIdStore);
    if (threadId === null) return selected === null;
    const current = selected ?? conversation.root_thread_id ?? rootThreads.get(conversation.id);
    return threadId === current;
  }

  /** Where a correction was addressed, and the program that took it unconfirmed. */
  function steeringOf(message: Pick<MessageView, "steer_turn_id" | "steering_sent_to" | "helper_result">) {
    return {
      ...(message.steer_turn_id == null ? {} : { steer_turn_id: message.steer_turn_id }),
      ...(message.helper_result == null ? {} : { helper_result: message.helper_result }),
      ...(message.steering_sent_to == null ? {} : { steering_sent_to: message.steering_sent_to }),
    };
  }

  function appendMessage(
    message: {
      attachments?: MessageView["attachments"];
      id?: string;
      position?: number;
      client_id?: string;
      role: MessageView["role"];
      origin?: MessageView["origin"];
      workflow_run_id?: MessageView["workflow_run_id"];
      content: string;
      submitted_content?: MessageView["submitted_content"];
      steer_turn_id?: MessageView["steer_turn_id"];
      steering_sent_to?: MessageView["steering_sent_to"];
      helper_result?: MessageView["helper_result"];
      timestamp: string;
      turn_state: MessageView["turn_state"];
      thread_id?: string;
      turn_id?: string;
      parts?: MessageView["parts"];
      failure_message?: string;
      provider_failure?: MessageView["provider_failure"];
      refused_because?: MessageView["refused_because"];
      step_failure_notices?: MessageView["step_failure_notices"];
    },
    conversationId?: string | null,
    queuedId?: string,
  ): void {
    if (queuedId && conversationId) rememberDrained(conversationId, [queuedId]);
    const activeConversation = get(activeConversationStore);
    if (!activeConversation || (conversationId != null && activeConversation.id !== conversationId)) return;

    // A message belongs to the thread it names, else to the thread in view.
    // It joins the visible list only when that is the thread in view: a
    // reply to a turn sent on a branch the person has since left waits
    // on its own thread.
    const threadId = message.thread_id ?? get(activeThreadIdStore) ?? activeConversation.root_thread_id;
    const pending = queuedId
      ? (activeConversation.queued ?? []).filter((item) => item.id !== queuedId)
      : activeConversation.queued;
    if (!belongsToView(activeConversation, message.thread_id)) {
      if (queuedId) activeConversationStore.set({ ...activeConversation, queued: pending });
      return;
    }
    const appendedMessage: MessageView = {
      ...(message.attachments?.length ? { attachments: message.attachments } : {}),
      role: message.role,
      content: message.content,
      ...(message.submitted_content == null ? {} : { submitted_content: message.submitted_content }),
      ...steeringOf(message),
      timestamp: message.timestamp,
      turn_state: message.turn_state,
      ...(message.id === undefined ? {} : { id: message.id }),
      ...(message.position === undefined ? {} : { position: message.position }),
      ...(message.client_id === undefined ? {} : { client_id: message.client_id }),
      ...(message.origin === undefined ? {} : { origin: message.origin }),
      ...(message.workflow_run_id == null ? {} : { workflow_run_id: message.workflow_run_id }),
      ...(threadId === undefined ? {} : { thread_id: threadId }),
      ...(message.turn_id === undefined ? {} : { turn_id: message.turn_id }),
      ...(message.parts === undefined ? {} : { parts: message.parts }),
      ...(message.failure_message === undefined ? {} : { failure_message: message.failure_message }),
      ...(message.provider_failure ? { provider_failure: message.provider_failure } : {}),
      ...(message.refused_because ? { refused_because: message.refused_because } : {}),
      ...(message.step_failure_notices?.length ? { step_failure_notices: message.step_failure_notices } : {}),
    };

    const clientId = message.client_id;
    const sameSubmission = (existing: MessageView) => clientId !== undefined && existing.client_id === clientId;
    if (message.id === undefined && activeConversation.messages.some((existing) =>
      existing.id !== undefined && sameSubmission(existing)
    )) return;

    const messages = [...activeConversation.messages];
    const recordedIndex = message.id === undefined ? -1 : messages.findIndex((existing) => existing.id === message.id);
    const optimisticIndex = clientId === undefined ? -1 : messages.findIndex((existing) =>
      existing.id === undefined && sameSubmission(existing),
    );
    const assistantIndex = message.role === "assistant" && message.turn_id != null
      ? messages.findIndex((existing) =>
        existing.role === "assistant" && existing.turn_id === message.turn_id &&
        (existing.id === undefined || message.id === undefined))
      : -1;
    const existingIndex = recordedIndex >= 0 ? recordedIndex : (optimisticIndex >= 0 ? optimisticIndex : assistantIndex);
    if (existingIndex < 0) {
      // A reopened view can finish a reply before the gateway announces
      // the request that began its turn.
      const replyIndex = message.id !== undefined && message.turn_id != null && isPersonsMessage(message)
        ? messages.findIndex((existing) => existing.role === "assistant" && existing.turn_id === message.turn_id)
        : -1;
      if (replyIndex < 0) messages.push(appendedMessage);
      else messages.splice(replyIndex, 0, appendedMessage);
    } else if (message.id !== undefined || messages[existingIndex].id === undefined) {
      messages[existingIndex] = preferSettledMessage(messages[existingIndex], appendedMessage);
    }
    if (recordedIndex >= 0 && optimisticIndex >= 0) messages.splice(optimisticIndex, 1);

    activeConversationStore.set({
      ...activeConversation,
      last_activity: message.origin === "platform" ? activeConversation.last_activity : message.timestamp,
      queued: pending,
      messages,
    });
  }

  function appendRecordedMessage(message: WireMessageView, conversationId: string, queuedId?: string): void {
    // The gateway's own view of the row, installed as recorded: its
    // identity (so it can be branched from), its origin (so it is labelled
    // by its author), and the thread it belongs to.
    appendMessage({
      ...(message.attachments?.length ? { attachments: message.attachments } : {}),
      id: message.id,
      position: message.position,
      ...(message.client_id == null ? {} : { client_id: message.client_id }),
      role: message.role === "assistant" ? "assistant" : "user",
      origin: message.origin,
      workflow_run_id: message.workflow_run_id,
      content: message.content,
      ...(message.submitted_content == null ? {} : { submitted_content: message.submitted_content }),
      ...steeringOf(message),
      timestamp: message.timestamp,
      turn_state: message.turn_state,
      thread_id: message.thread_id,
      ...(message.turn_id === undefined || message.turn_id === null
        ? {}
        : { turn_id: message.turn_id }),
      ...(message.failure_message == null ? {} : { failure_message: message.failure_message }),
      ...(message.provider_failure ? { provider_failure: message.provider_failure } : {}),
      ...(message.refused_because ? { refused_because: message.refused_because } : {}),
      step_failure_notices: message.step_failure_notices,
      // The wire parts narrow to the display view the same way the
      // conversation API's fetch does.
      parts: message.parts as unknown as MessageView["parts"],
    }, conversationId, queuedId);
  }

  function clearActiveConversation(): void {
    activeConversationStore.set(null);
    activeThreadIdStore.set(null);
    branchesStore.set([]);
  }

  let listGeneration = 0;
  let currentScope: { topicId: string | null; initial: Promise<void> } | undefined;

  async function readConversationList(topicId: string | null): Promise<void> {
    const generation = ++listGeneration;
    const opened = get(activeConversationStore);
    const list = await api.listConversations(topicId);
    if (generation !== listGeneration) return;
    conversationsStore.set(sortByRecency(list));

    // The list receives the session's pin even while the socket owns the
    // open transcript. Keep its model in step without replacing its messages.
    const summary = list.find((row) => row.id === opened?.id);
    const active = get(activeConversationStore);
    if (summary && active && active.id === summary.id &&
        active.selected_model_id === opened?.selected_model_id &&
        active.unmatched_model_choice === opened?.unmatched_model_choice &&
        ((active.selected_model_id ?? null) !== (summary.selected_model_id ?? null) ||
         (active.unmatched_model_choice ?? null) !== (summary.unmatched_model_choice ?? null))) {
      activeConversationStore.set({
        ...active,
        selected_model_id: summary.selected_model_id ?? null,
        unmatched_model_choice: summary.unmatched_model_choice ?? null,
      });
    }
  }

  return {
    // ---------------------------------------------------------------------------
    // Reactive state (read-only to callers via readonly interface)
    // ---------------------------------------------------------------------------

    get conversations() {
      return conversationsState.current;
    },

    get activeConversation() {
      return activeConversationState.current;
    },

    get isLoading() {
      return isLoadingState.current || isSelectingState.current;
    },

    get historyRecoveryIncomplete() {
      const id = activeConversationState.current?.id;
      return id !== undefined && incompleteRecordsState.current.has(
        conversationViewKey(id, activeThreadIdState.current),
      );
    },

    get openingConversationId() {
      return opening?.id ?? null;
    },
    get activeThreadId() {
      return activeThreadIdState.current;
    },

    get branches() {
      return branchesState.current;
    },

    // ---------------------------------------------------------------------------
    // Actions
    // ---------------------------------------------------------------------------

    async loadConversations(topicId) {
      conversationsStore.set([]);
      isLoadingStore.set(true);
      const scope = { topicId, initial: readConversationList(topicId) };
      currentScope = scope;
      try {
        await scope.initial;
      } finally {
        if (currentScope === scope) isLoadingStore.set(false);
      }
    },

    async refreshConversations() {
      const scope = currentScope;
      if (!scope) return;
      await scope.initial.catch(() => {});
      if (currentScope !== scope) return;
      try {
        await readConversationList(scope.topicId);
      } catch {
        // A transient refresh failure leaves the current list visible.
      }
    },

    async selectConversation(id, shouldInstall, onSelected, thread) {
      const request = ++selectionRequest;
      isSelectingStore.set(true);
      const read = loadConversationDetail(
        id, () => request === selectionRequest && (shouldInstall?.() ?? true), onSelected, thread,
      );
      const mine = { id, settled: read.then(() => undefined, () => undefined) };
      opening = mine;
      try {
        await read;
      } finally {
        if (opening === mine) opening = null;
        if (request === selectionRequest) isSelectingStore.set(false);
      }
    },

    async createConversation(topicId, selectedModelId, agentId, effort, shouldInstall, permissions) {
      // No topic means the general scope: the gateway creates the session
      // there and reports no topic on it.
      const resp = await api.createConversation(topicId ?? null, selectedModelId, agentId, effort, permissions);
      askSessionEffort(resp.id)(resp.effort ?? null);
      if (shouldInstall && !shouldInstall()) return resp.id;

      // Creation omits the root thread ID. Resolve Main before joining
      // the socket, where even a turn from another tab names its thread.
      // Failure to read the transcript does not undo creation. Keep the
      // session selected and offer the usual history retry in that case.
      const detail = await readConversation(resp.id).catch(() => {
        markIncomplete(conversationViewKey(resp.id, null), true);
        return { ...resp, topic_id: resp.topic_id ?? undefined, messages: [] };
      });
      if (shouldInstall && !shouldInstall()) return resp.id;
      rememberRoot(detail);

      // Build the summary for the list. The new conversation has no messages yet.
      const summary: ConversationSummary = {
        id: resp.id,
        agent_id: resp.agent_id,
        agent_display_name: detail.agent_display_name,
        selected_model_id: resp.selected_model_id ?? null,
        created_at: resp.created_at,
        last_activity: resp.last_activity,
        message_preview: null,
        has_interrupted_turn: false,
      };

      // A live refresh can already have installed the gateway's summary.
      conversationsStore.update((conversations) =>
        conversations.some((conversation) => conversation.id === summary.id)
          ? conversations
          : [summary, ...conversations],
      );
      activeConversationStore.set(detail);
      activeThreadIdStore.set(null);
      branchesStore.set([]);
      return resp.id;
    },

    async deleteConversation(id) {
      const answer = await api.deleteConversation(id);
      forgetSessionEffort(id);

      conversationsStore.update((conversations) => conversations.filter((conversation) => conversation.id !== id));
      if (get(activeConversationStore)?.id === id) clearActiveConversation();
      return answer;
    },

    clearActiveConversation,

    appendOptimisticUserMessage(message, conversationId) {
      appendMessage({
        ...(message.attachments?.length ? { attachments: message.attachments } : {}),
        client_id: message.client_id,
        role: "user",
        content: message.content,
        timestamp: message.timestamp,
        turn_state: message.failure_message ? "failed" : "pending",
        ...(message.thread_id === undefined ? {} : { thread_id: message.thread_id }),
        ...(message.failure_message === undefined ? {} : { failure_message: message.failure_message }),
        ...(message.provider_failure ? { provider_failure: message.provider_failure } : {}),
      }, conversationId);
    },

    appendAssistantMessage(message, conversationId) {
      appendMessage({
        role: "assistant",
        content: message.content,
        timestamp: message.timestamp,
        turn_state: message.turn_state,
        ...(message.thread_id === undefined ? {} : { thread_id: message.thread_id }),
        ...(message.turn_id === undefined ? {} : { turn_id: message.turn_id }),
        ...(message.parts === undefined ? {} : { parts: message.parts }),
        ...(message.failure_message === undefined ? {} : { failure_message: message.failure_message }),
        ...(message.provider_failure ? { provider_failure: message.provider_failure } : {}),
      }, conversationId);
    },

    settleUnansweredRequest(settlement, conversationId) {
      const activeConversation = get(activeConversationStore);
      if (!activeConversation || (conversationId && activeConversation.id !== conversationId)) return;
      if (!belongsToView(activeConversation, settlement.thread_id)) return;
      // The request is the one its turn names; before the turn is known
      // on any row, the one sent with the client id; with neither given,
      // the latest still waiting.
      const byTurn = settlement.turn_id
        ? activeConversation.messages.findLastIndex(
          (message) => message.role === "user" && message.turn_id === settlement.turn_id,
        )
        : -1;
      const index = byTurn >= 0 || settlement.turn_id && !settlement.client_id
        ? byTurn
        : settlement.client_id
        ? activeConversation.messages.findLastIndex(
          (message) => message.role === "user" && message.client_id === settlement.client_id &&
            (message.turn_id === undefined || message.turn_id === settlement.turn_id),
        )
        : activeConversation.messages.findLastIndex(
          (message) => message.role === "user" &&
            liveTurnStates.has(message.turn_state ?? ""),
        );
      if (index < 0) return;
      const messages = [...activeConversation.messages];
      const extraParts: MessagePart[] | undefined =
        settlement.entries && settlement.entries.length > 0
          ? [
              ...(messages[index].content ? [{ type: "text" as const, text: messages[index].content }] : []),
              ...settlement.entries,
            ]
          : settlement.tool_calls && settlement.tool_calls.length > 0
            ? textThenCalls(messages[index].content, settlement.tool_calls)
            : undefined;
      const settledMessage = {
        ...messages[index],
        turn_state: settlement.turn_state,
        ...(settlement.failure_message ? { failure_message: settlement.failure_message } : {}),
        ...(settlement.provider_failure ? { provider_failure: settlement.provider_failure } : {}),
        // The request was written before any reasoning or call its turn made.
        ...(extraParts ? { parts: extraParts } : {}),
      };
      messages[index] = settledMessage;
      activeConversationStore.set({ ...activeConversation, messages });
    },

    discardOptimisticRequest(clientId, conversationId) {
      const active = get(activeConversationStore);
      if (active?.id !== conversationId) return;
      const messages = active.messages.filter((message) =>
        message.id !== undefined || message.client_id !== clientId || !isPersonsMessage(message));
      if (messages.length !== active.messages.length) activeConversationStore.set({ ...active, messages });
    },

    removeMessages(messageIds, conversationId) {
      // A read begun before the removal must not bring a queued one back.
      rememberDrained(conversationId, messageIds);
      for (const id of messageIds) deletedRows.add(id);
      const activeConversation = get(activeConversationStore);
      if (!activeConversation || activeConversation.id !== conversationId) return;
      const removed = new Set(messageIds);
      const messages = activeConversation.messages.filter((message) => !message.id || !removed.has(message.id));
      const waiting = activeConversation.queued ?? [];
      const queued = waiting.filter((item) => !removed.has(item.id));
      if (messages.length !== activeConversation.messages.length || queued.length !== waiting.length) {
        activeConversationStore.set({ ...activeConversation, messages, queued });
      }
    },

    setActiveHelpers(conversationId, helpers) {
      const activeConversation = get(activeConversationStore);
      if (!activeConversation || activeConversation.id !== conversationId) return;
      activeConversationStore.set({ ...activeConversation, active_helpers: helpers });
    },

    adoptRecordedRequest(message, conversationId) {
      const activeConversation = get(activeConversationStore);
      if (!activeConversation || activeConversation.id !== conversationId) return;
      if (!belongsToView(activeConversation, message.thread_id)) return;
      const clientId = message.client_id;
      // A saved row keeps its own identity. The client ID only replaces
      // an optimistic request that has yet to receive a recorded ID.
      const byId = activeConversation.messages.findIndex((shown) => shown.id === message.id);
      const index = byId >= 0 || !clientId
        ? byId
        : activeConversation.messages.findIndex((shown) =>
          shown.id === undefined && shown.client_id === clientId && isPersonsMessage(shown));
      if (index < 0) {
        // A request this view never showed — another client's, or one
        // whose copy a reload dropped — joins its thread as recorded,
        // beside whatever else the view holds.
        appendRecordedMessage(message, conversationId);
        return;
      }
      const { attachments: _shown, failure_message: _failure, provider_failure: _providerFailure, client_id: _clientId, ...pending } = activeConversation.messages[index]!;
      const ended = message.turn_state != null && !liveTurnStates.has(message.turn_state);
      const messages = [...activeConversation.messages];
      // The recorded row's identity, text, attachments and cause. A turn
      // that has ended brings its state, too. While it runs, a later
      // input may already have moved earlier calls onto this request.
      messages[index] = {
        ...pending,
        id: message.id,
        position: message.position,
        content: message.content,
        submitted_content: message.submitted_content,
        ...steeringOf(message),
        thread_id: message.thread_id,
        origin: message.origin,
        timestamp: message.timestamp,
        ...(clientId ? { client_id: clientId } : {}),
        ...(message.attachments?.length ? { attachments: message.attachments } : {}),
        ...(message.turn_id == null ? {} : { turn_id: message.turn_id }),
        ...(message.failure_message == null ? {} : { failure_message: message.failure_message }),
        ...(message.provider_failure ? { provider_failure: message.provider_failure } : {}),
        ...(message.refused_because ? { refused_because: message.refused_because } : {}),
        step_failure_notices: message.step_failure_notices,
        // The wire parts narrow to the display view the same way the
        // conversation API's fetch does.
        ...(ended ? { turn_state: message.turn_state } : {}),
        ...(ended || message.parts.some((part) => part.type !== "text")
          ? { parts: message.parts as unknown as MessageView["parts"] }
          : {}),
      };
      activeConversationStore.set({ ...activeConversation, messages });
    },

    appendQueuedMessage(queued, conversationId) {
      if (drainedQueueIds.get(conversationId)?.has(queued.id)) return;
      const activeConversation = get(activeConversationStore);
      if (activeConversation?.id !== conversationId) return;
      const held = activeConversation.queued ?? [];
      if (held.some((item) => item.id === queued.id)) return;
      // The acknowledgement identifies this send even when another pending
      // message has identical text. Other clients have no matching local row.
      const optimisticIndex = queued.client_id
        ? activeConversation.messages.findIndex((message) =>
          message.id === undefined && message.client_id === queued.client_id)
        : -1;
      activeConversationStore.set({
        ...activeConversation,
        messages: activeConversation.messages.filter((_, index) => index !== optimisticIndex),
        queued: sortQueued([...held, queued]),
      });
    },

    restoreQueuedMessages(inputs, conversationId) {
      const drained = drainedQueueIds.get(conversationId);
      const restored = new Set(inputs.map((input) => input.id));
      for (const id of restored) drained?.delete(id);
      const activeConversation = get(activeConversationStore);
      if (activeConversation?.id !== conversationId) return;
      activeConversationStore.set({
        ...activeConversation,
        queued: sortQueued([
          ...inputs,
          ...(activeConversation.queued ?? []).filter((input) => !restored.has(input.id)),
        ]),
      });
    },

    clearQueuedMessages(conversationId, queuedIds) {
      rememberDrained(conversationId, queuedIds);
      const activeConversation = get(activeConversationStore);
      if (activeConversation?.id !== conversationId) return;
      const drained = new Set(queuedIds);
      activeConversationStore.set({
        ...activeConversation,
        queued: (activeConversation.queued ?? []).filter((item) => !drained.has(item.id)),
      });
    },

    appendRecordedMessage,

    replaceActiveConversationIfCurrent,

    refreshConversationRecord,
    branchIdFor,

    identifyRoot(id, threadId) {
      const active = get(activeConversationStore);
      if (active?.id !== id || active.root_thread_id !== undefined) return;
      const detail = { ...active, root_thread_id: threadId };
      rememberRoot(detail);
      activeConversationStore.set(detail);
    },

    async refreshActiveConversation(shouldInstall = () => true) {
      const id = get(activeConversationStore)?.id;
      if (id === undefined) return;
      const threadId = get(activeThreadIdStore);
      await refreshConversationRecord(id, threadId, {
        isCurrent: () => get(activeConversationStore)?.id === id &&
          get(activeThreadIdStore) === threadId && shouldInstall(),
      });
    },

    async selectThread(threadId) {
      await showThread(threadId);
    },

    async branchFrom(messageId, before = false, signal) {
      const activeConversation = get(activeConversationStore);
      if (!activeConversation) return null;
      const { id, root_thread_id } = activeConversation;
      const selectedThread = get(activeThreadIdStore);
      const request = selectionRequest;
      const selected = threadSelection;
      const sameConversation = () =>
        request === selectionRequest && get(activeConversationStore)?.id === id;
      const sameView = () => !signal?.aborted && sameConversation() && threadSelection === selected;
      let parentThreadId = selectedThread ?? root_thread_id ?? rootThreads.get(id);
      if (!parentThreadId) {
        const detail = await readConversation(id);
        rememberRoot(detail);
        parentThreadId = detail.root_thread_id;
      }
      if (!sameView() || !parentThreadId) return null;
      const branch = await api.createBranch(id, parentThreadId, messageId, before);
      if (!sameConversation()) return null;
      listBranch(branch);
      if (!sameView()) return null;
      await showThread(branch.child_thread_id);
      return !signal?.aborted && sameConversation() && get(activeThreadIdStore) === branch.child_thread_id
        ? branch.child_thread_id
        : null;
    },

    async openBranch(conversationId, branch) {
      if (get(activeConversationStore)?.id !== conversationId) return;
      listBranch(branch);
      await showThread(branch.child_thread_id);
    },

    async abandonActiveBranch() {
      const activeThreadId = get(activeThreadIdStore);
      if (activeThreadId === null) return;
      const conversation = selectionRequest;
      const thread = await api.abandonThread(activeThreadId);
      if (selectionRequest !== conversation) return;
      branchesStore.update((branches) =>
        branches.map((branch) =>
          branch.child_thread_id === activeThreadId ? { ...branch, state: thread.state } : branch,
        ),
      );
      if (get(activeThreadIdStore) === activeThreadId) await showThread(null);
    },

    whenOpened,

    async refreshBranches() {
      // A conversation still being opened is waited for: a branch made or
      // set aside while its first read was on its way may not be in it.
      if (opening) await whenOpened();
      const id = get(activeConversationStore)?.id;
      if (id === undefined) return;
      for (;;) {
        const changes = branchChanges;
        const branches = await api.listBranches(id);
        // The list is this conversation's for as long as it is the one
        // shown. Another being opened meanwhile takes nothing from it: it
        // may fail to open and leave this one in view, and where it does
        // open it brings its own list.
        if (get(activeConversationStore)?.id !== id) return;
        // A branch made or set aside here while the list was being read
        // may not be in it: read once more rather than lose it.
        if (changes !== branchChanges) continue;
        branchesStore.set(branches);
        return;
      }
    },
  };
}
