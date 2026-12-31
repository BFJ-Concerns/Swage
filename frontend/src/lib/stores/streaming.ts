// Streaming store — owns the current turn's streaming state.
//
// Builds the running turn's output from its frames in the order they arrive
// (a passage of text, the calls that followed it, the next passage), tracks
// whether the agent is generating, and controls the send/stop toggle state.
// A socket that attaches while a turn runs is sent that turn again from its
// start. Build that replay separately and publish it when complete.

import { SvelteMap } from "svelte/reactivity";
import { derived, fromStore, get, writable, type Writable } from "svelte/store";

import { randomUuid } from "../random-uuid";
import type { ApprovalSummary } from "../protocol/ApprovalSummary";
import type { Effort } from "../protocol/Effort";
import type { MessageView as RecordedMessage } from "../protocol/MessageView";
import type { MessageAttachment } from "../protocol/MessageAttachment";
import { stopConversationTurn } from "../api/conversations";
import {
  appendText, callsOf, endCall, reportCall, hasReplyOutput, startCall, textOf, withCalls, type MessagePart, type RunEntry,
} from "../message-parts";
import type { ConversationDetail, MessageView, ServerEvent, ToolCallView, TurnPrompt } from "../types";
import type { ConversationStore } from "./conversations";
import {
  createKeptSends,
  isKeptSend,
  sendTiming,
  toRefusedSend,
  toWaitingSend,
  type GivenBack,
  type KeptSend,
  type AdriftSend,
  type HeldMessage,
  type KeptSendStorage,
  type OnTheWay,
  type RefusedSend,
  type PrepareDraft,
  type SendingPage,
  type SendSource,
  type SendsLookedFor,
  type TrackedSend,
  type WaitingSend,
} from "./kept-sends";

export {
  isKeptSend, type AdriftSend, type GivenBack, type KeptSend, type OnTheWay, type RefusedSend, type SendsLookedFor,
  type SendSource, type TrackedSend, type WaitingSend,
};

type SteeringOffer = Extract<ServerEvent, { type: "steering_available" }>;
type TurnError = { code: string; message: string; provider_failure?: MessageView["provider_failure"] };

// Approval state surfaced for the ApprovalCard / MessageInput swap.
// Fields match the `approval_required` server event so the UI can render
// without an extra fetch.
export interface PendingApproval extends Pick<ApprovalSummary, "subject" | "alternatives" | "offered" | "once_duration"> {
  approval_id: string;
  /** The turn waiting for the answer; null where no turn waits: a control
   *  acting on a finished reply asked, or the question belongs to the
   *  conversation and starts the work again once it is allowed. */
  turn_id: string | null;
  agent_id: string;
  tool_name: string | null;
  /** The arguments of the call the question asks about, shown with it. */
  tool_arguments: unknown;
  prompt: string;
  /** When the question's timer runs out; null where it waits until answered. */
  timeout_at: string | null;
  timeout_policy: string;
}

/** A question a turn waits on, as against one the conversation keeps or a
 *  reply action asked. */
function isTurnQuestion(question: PendingApproval): boolean {
  return question.turn_id !== null;
}

/** Show the first question holding up a turn before any the conversation keeps. */
function nextToAnswer(waiting: PendingApproval[]): PendingApproval | null {
  return waiting.find(isTurnQuestion) ?? waiting[0] ?? null;
}

export interface ProviderRetryState {
  turn_id: string;
  attempt: number;
  max_retries: number;
  provider: string;
  wait_ms: number;
  status: "waiting" | "resuming" | "failed";
}

export interface ToolPreview {
  index: number;
  tool: string;
  arguments: string;
  /** When the model began to write the call. */
  startedAt: string;
}

/** Live turn state for one conversation. The conversation id is deliberately
 * outside this projection so callers can select the state for the surface
 * they are rendering. */
export interface ConversationStreamState {
  readonly turnId?: string | null;
  /** The running turn only while it can receive a message on the thread in view. */
  readonly steerTurnId?: string | null;
  /** Stop can also reach a turn that cannot be steered. */
  readonly interruptTurnId?: string | null;
  /** The turn requested for a queued or recorded message, by message id. */
  readonly steeringTargets?: ReadonlyMap<string, string>;
  /** Destination of the live reply; null denotes the root thread. */
  readonly threadId: string | null;
  /** When the summary now being written of the history was begun, or null. */
  readonly compactingSince?: string | null;
  readonly preparingTools?: readonly ToolPreview[];
  watchToolArguments?(active: boolean): void;
  readonly isStreaming: boolean;
  /** The gateway accepted Stop for the turn whose ending is still pending. */
  readonly stopRequested: boolean;
  readonly activeTurnGeneration: number;
  /** The running turn's output so far, in the order it arrived. */
  readonly parts: readonly MessagePart[];
  /** The text among `parts`. */
  readonly streamedContent: string;
  /** The browser is saving a message that Stop can still take back. */
  readonly savingSend?: boolean;
  readonly sendError?: string | null;
  readonly turnError: TurnError | null;
  readonly turnStartedAt: string | null;
  /** The calls among `parts`. */
  readonly activeToolCalls: ToolCallView[];
  readonly providerRetry: ProviderRetryState | null;
  readonly pendingApproval: PendingApproval | null;
  /** Whether the running turn itself waits on a question. A reply action's
   *  question waits beside the turn and does not hold it. */
  readonly turnAwaitingAnswer: boolean;
  /** Messages sent while a turn ran that the gateway has not yet accounted for. */
  readonly waitingSends: readonly WaitingSend[];
  readonly refusedSends: readonly RefusedSend[];
  /**
   * The messages sent here that have not gone yet, by the client id each
   * was sent with: each waits for the conversation's connection, and is
   * written to it or given back.
   */
  readonly awaitingConnection: ReadonlySet<string>;
  /**
   * The client id of the message that began the turn here, while the
   * gateway has not yet answered for it; null once it has, or with none.
   */
  readonly unansweredRequest: string | null;
}

export interface StreamingStore {
  readonly isStreaming: boolean;
  /** Select the live projection owned by a conversation. */
  streamFor?(conversationId: string | null): ConversationStreamState;
  /** Monotonic local identity for the current streamed projection. */
  readonly activeTurnGeneration: number;
  /** The running turn's output so far, in the order it arrived. */
  readonly parts: readonly MessagePart[];
  /** The text among `parts`. */
  readonly streamedContent: string;
  readonly turnError: TurnError | null;
  readonly turnStartedAt: string | null;
  // The calls among `parts`. Populated as tool_start/tool_end events arrive.
  // Cleared when the turn completes normally. Preserved (for display) when a
  // turn ends in error or is cancelled.
  readonly activeToolCalls: ToolCallView[];
  readonly providerRetry: ProviderRetryState | null;
  // The oldest question in the conversation still awaiting a decision; the
  // next one waiting takes its place once it is settled by an
  // approval_confirmed/expired/decision_error event. The ApprovalCard reads
  // this and shows above the input box while it is set.
  readonly pendingApproval: PendingApproval | null;
  readonly turnAwaitingAnswer: boolean;
  handleServerEvent(event: ServerEvent, conversationId?: string): void;
  /** A connection to the conversation opened: the gateway now offers again
   *  every question still waiting there, so the questions shown are dropped
   *  to be replaced by that offer — one settled while no connection was
   *  open does not linger. */
  awaitQuestionReplay(conversationId: string): void;
  /** Clear an ownership refusal once that conversation connects successfully. */
  clearConnectionError(conversationId: string): void;
  /** Clear a live gateway shutdown notice once the conversation reconnects. */
  clearShutdownError?(conversationId: string): void;
  reconcileAfterReconnect(
    recoveredTurnGeneration: number,
    conversationId?: string | null,
    recoveredMessages?: MessageView[],
    queued?: ConversationDetail["queued"],
    reportMissingRequest?: boolean,
    onTheWay?: OnTheWay,
  ): void;
  startTurn(
    prompt: TurnPrompt,
    selectedModelId?: string | null,
    agentId?: string | null,
    effort?: Effort | null,
    attachments?: MessageAttachment[],
    source?: SendSource,
  ): void | Promise<string | null>;
  /**
   * Send a message to a conversation that is not the one in view, on its
   * main thread: the first message of a session the person left while it
   * was being made. Nothing of it is drawn here; it goes, or comes back,
   * as a message sent from a conversation since left does.
   */
  sendTo?(
    conversationId: string,
    prompt: TurnPrompt,
    selectedModelId?: string | null,
    attachments?: MessageAttachment[],
    source?: SendSource,
  ): void | Promise<string | null>;
  /** Resolve or create the session needed to register composer files. */
  ensureConversation?(
    selectedModelId?: string | null,
    agentId?: string | null,
    effort?: Effort | null,
  ): Promise<string | null>;
  /**
   * Stop the running turn in the current conversation. A message still
   * waiting for its connection is never sent: it comes back as a refused
   * send, and where it was all there was to stop, the gateway is asked
   * nothing. Resolves once the
   * gateway has accepted the stop; rejects with the gateway's reason when it
   * refused or could not be reached. The turn's ending arrives on its stream.
   */
  cancelTurn(): Promise<void>;
  /**
   * Settle the messages sent on a thread while a turn ran against the
   * gateway's record of it: those it recorded or holds stop waiting, and
   * when the thread is idle, sends missing from the record that were
   * pending before the read are given back. One that the gateway may
   * still be taking in, by `onTheWay`, is left as it is. Returns whether
   * arrival or a running turn prevented a decision and needs another read.
   */
  reconcileWaitingSends?(
    conversationId: string,
    threadId: string | null,
    messages: MessageView[],
    queued: ConversationDetail["queued"],
    checkMissing?: SendsLookedFor,
    onTheWay?: OnTheWay,
  ): boolean;
  clearUnconfirmedSend?(clientId: string): boolean | Promise<boolean>;
  takeRefusedSend?(conversationId: string, clientId: string, receive?: PrepareDraft): boolean | Promise<boolean>;
}

const UNCONFIRMED_SEND =
  "This message did not arrive: Swage has no record of it.";

const REFUSED_WHILE_HELD =
  "Swage held this message for the next turn, and then a plugin refused it, so it did not reach the agent. The conversation says why.";

const NOT_SENT_AFTER_RELOAD =
  "Your message was not sent. Swage has no record of it. Send it again.";

const NOT_SENT_STOPPED = "Your message was not sent, because you pressed Stop.";

/** Why a message is given back whose turn ended before the gateway held it. */
const TURN_ENDED_FIRST = {
  cancelled: "Your message was not sent, because its turn was stopped first.",
  failed: "Your message was not sent, because its turn failed first.",
  interrupted: "Your message was not sent, because its turn was interrupted first.",
};

// Cancellation records the stop decision without asserting completed effects.
const CANCELLED_TOOL_RESULT = "tool call was cancelled when its turn was stopped";

// The frames at which a replayed turn's output is all there is of it so far.
const endsReplay: ReadonlySet<ServerEvent["type"]> = new Set([
  "turn_replay_ended", "turn_complete", "turn_failed", "turn_interrupted", "cancelled",
  "output_schema_failed", "error",
]);

/** When what a frame begins began: now, or as long ago as the frame says when it is sent again. */
function beganAt(event: { began_ms_ago?: number | null }): string {
  return new Date(Date.now() - (event.began_ms_ago ?? 0)).toISOString();
}

/** The passages among the parts, without the calls between them. */
function textAlone(parts: MessagePart[]): MessagePart[] {
  return parts.filter((part) => part.type !== "tool_call");
}

/** The calls among the parts, without the passages between them. */
function withoutText(parts: MessagePart[]): MessagePart[] {
  return parts.filter((part) => part.type === "tool_call");
}

function settleCancelledCall(call: ToolCallView): ToolCallView {
  const cancelled = call.status === null || (call.status === "cancelled" && call.result == null);
  return {
    ...call,
    ...(cancelled ? { status: "cancelled", result: CANCELLED_TOOL_RESULT } : {}),
    ...(call.sub_calls ? { sub_calls: call.sub_calls.map(settleCancelledCall) } : {}),
  };
}

// ---------------------------------------------------------------------------
// Injected dependencies
// ---------------------------------------------------------------------------

// Both dependencies are optional so the store can be constructed and tested
// in isolation. In the running app, these are bound at wiring time (App.svelte)
// to the singleton conversation and connection stores.

export interface StreamingStoreOptions {
  /** Receives messages pushed by the streaming store (user turns and settled
   *  assistant turns). */
  conversationStore?: {
    readonly activeConversation?: {
      id?: string;
      root_thread_id?: string;
      messages: MessageView[];
      queued?: ConversationDetail["queued"];
      active_helpers?: ConversationDetail["active_helpers"];
    } | null;
    /** The thread the composer sends on; null or absent is the root thread. */
    readonly activeThreadId?: string | null;
    identifyRoot?(id: string, threadId: string): void;
    appendOptimisticUserMessage: ConversationStore["appendOptimisticUserMessage"];
    appendAssistantMessage: ConversationStore["appendAssistantMessage"];
    /**
     * Settle the person's pending request as a turn that ended without a
     * reply: its terminal state and the tool calls it issued.
     */
    settleUnansweredRequest?: ConversationStore["settleUnansweredRequest"];
    /** Installs a message the gateway recorded and announced on its conversation. */
    appendRecordedMessage?: ConversationStore["appendRecordedMessage"];
    /** Drops messages the conversation no longer holds. */
    removeMessages?: ConversationStore["removeMessages"];
    discardOptimisticRequest?: ConversationStore["discardOptimisticRequest"];
    /** Gives a person's message its recorded identity, text and cause. */
    adoptRecordedRequest?: ConversationStore["adoptRecordedRequest"];
    /** Shows a message the gateway holds for the conversation's next turn. */
    appendQueuedMessage?(
      queued: import("../protocol/QueuedMessageView").QueuedMessageView,
      conversationId: string,
    ): void;
    restoreQueuedMessages?: ConversationStore["restoreQueuedMessages"];
    /** The held messages became the next turn's input. */
    clearQueuedMessages?(conversationId: string, queuedIds: string[]): void;
    setActiveHelpers?: ConversationStore["setActiveHelpers"];
  };
  /**
   * Stops a conversation's running turn through the gateway's HTTP route,
   * which reaches the turn whichever client holds its socket.
   */
  stopTurn?: (conversationId: string) => Promise<void>;
  /** Sends WebSocket events for outgoing user messages. */
  connectionStore?: {
    watchToolArguments?(conversationId: string, active: boolean): void;
    sendMessage(
      conversationId: string,
      prompt: TurnPrompt,
      selectedModelId?: string | null,
      attachments?: MessageAttachment[],
      threadId?: string | null,
      clientId?: string,
      answeringApprovalId?: string | null,
    ): boolean | void;
    takeBackMessages?(conversationId: string, reason: string): void;
    setStreamActive?(conversationId: string, active: boolean): void;
    setAwaitingAnswer?(conversationId: string, awaiting: boolean): void;
  };
  /** Where a sent message is kept until it is answered for or back in the draft. */
  keptSends?: KeptSendStorage;
  /** This open page, which answers for what is sent from it (`open-pages.ts`). */
  page?: string;
}

// ---------------------------------------------------------------------------
// Factory
// ---------------------------------------------------------------------------

export function createStreamingStore(
  options?: StreamingStoreOptions,
): StreamingStore & {
  streamFor(conversationId: string | null): ConversationStreamState;
  /** Whether a record shows that the turn running now has ended, or that
   *  its messages went back to the queue before it reached the agent. */
  recordedTurnEnding(conversationId: string): (messages: MessageView[], turnId?: string) => boolean;
  handleServerEvent(event: ServerEvent, conversationId?: string, recovering?: boolean): void;
  reconcileWaitingSends: NonNullable<StreamingStore["reconcileWaitingSends"]>;
  clearShutdownError(conversationId: string): void;
  /**
   * The conversation was deleted: nothing runs in it and nothing is asked
   * in it any more. Messages sent to it that the gateway never accounted
   * for stay as they were recorded here.
   */
  endDeletedConversation(conversationId: string): void;
  /** The messages named were written to the conversation's connection. */
  messagesWritten(conversationId: string, clientIds: readonly string[]): void;
  /**
   * Check the sends this browser kept from another page, read when
   * `keptSendChanges` was `readAt`. The next read of each thread's record
   * says whether its messages arrived, even those last saved as waiting.
   */
  takeUpKeptSends(kept: readonly KeptSend[], readAt?: number, sender?: SendingPage): WaitingSend[];
  /** The gateway refused, on this page's connection, a message another page sent. */
  refusedElsewhere(kept: KeptSend, reason: string, readAt?: number): void;
  /** How many changes the kept sends have seen, for `takeUpKeptSends`. */
  readonly keptSendChanges: number;
  /** Whether this page has the send `clientId` of `conversationId`. */
  hasKeptSend(conversationId: string, clientId: string): boolean;
  /**
   * The conversation has another connection, and of the messages written to
   * one only those named went out on it: the record says of the others.
   */
  connectionReplaced(conversationId: string, written: ReadonlySet<string>): void;
  /** Synchronise a kept send after another tab changed or removed its storage record. */
  syncKeptSendFromStorage(clientId: string, read: () => Promise<unknown>): Promise<boolean>;
  /**
   * The conversation is gone, and what was sent there with it: none of it
   * waits, is offered back or is kept in the browser from here on.
   * When `rescue` is provided, unsent/given-back sends are handed to it
   * before being forgotten.
   */
  forgetSends(conversationId: string, rescue?: (sends: readonly TrackedSend[]) => () => void): boolean | Promise<boolean>;
  /** All sends to look for, including those still owned by other pages. */
  adriftSends(conversationId?: string): AdriftSend[];
  /** Snapshot the sends to check, across all threads when opening a conversation. */
  sendsLookedFor(conversationId: string, threadId?: string | null): SendsLookedFor;
  /** Whether the gateway may still be taking in the message that began the
   *  turn here, by a record that lacks it. */
  requestStillComing(conversationId: string, onTheWay: OnTheWay): boolean;
  /** Every conversation currently holding any kept send. */
  keptConversationIds(): string[];
  /**
   * Each message that did not go, waiting for the person to send again,
   * put back in their draft or clear (one entry per message).
   */
  readonly givenBackIn: readonly GivenBack[];
} {
  type PendingRequest = {
    message: Parameters<ConversationStore["appendOptimisticUserMessage"]>[0] & {
      client_id: string;
      retry_of?: string;
    };
    queued?: boolean;
  };

  interface InternalStreamState {
    isStreamingStore: Writable<boolean>;
    preparingToolsStore: Writable<ToolPreview[]>;
    preparingToolsState: { current: ToolPreview[] };
    compactingSinceStore: Writable<string | null>;
    compactingSinceState: { current: string | null };
    stopRequestedStore: Writable<boolean>;
    stopRequestedState: { current: boolean };
    /** The running turn's output, in the order it arrived. */
    partsStore: Writable<MessagePart[]>;
    saving: { current: Set<string> };
    sendError: { current: string | null };
    turnErrorStore: Writable<TurnError | null>;
    turnStartedAtStore: Writable<string | null>;
    providerRetryStore: Writable<ProviderRetryState | null>;
    /** Every question waiting in the conversation, oldest first: a turn's,
     *  and any number of reply actions' running beside it. */
    pendingApprovalsStore: Writable<PendingApproval[]>;
    pendingRequestStore: Writable<PendingRequest | undefined>;
    waitingSendsState: { current: WaitingSend[] };
    refusedSendsState: { current: RefusedSend[] };
    awaitingConnectionState: { current: ReadonlySet<string> };
    isStreamingState: { current: boolean };
    partsState: { current: MessagePart[] };
    turnErrorState: { current: TurnError | null };
    turnStartedAtState: { current: string | null };
    providerRetryState: { current: ProviderRetryState | null };
    pendingApprovalState: { current: PendingApproval | null };
    turnAwaitingAnswerState: { current: boolean };
    activeTurnGeneration: number;
    /** The running turn, once an event has named it. */
    runningTurnId: string | null;
    steering: { current: SteeringOffer | null };
    steeringTargets: SvelteMap<string, string>;
    /** The last turn here that began with messages from the queue. Those are
     *  recorded before it is announced, so a later record with nothing of the
     *  turn says that a Stop put them back before the agent had them. */
    queuedTurnId?: string;
    /** A turn whose record was read before the socket delivered its ending. */
    recoveredTurnId?: string;
    /**
     * The running turn's output while the gateway sends that turn again from
     * its start: built here, beside what is drawn, and drawn in its place
     * once it is whole. Null outside a replay.
     */
    replay: { turnId: string; parts: MessagePart[]; preparingTools?: ToolPreview[] } | null;
    pendingRequest: PendingRequest | undefined;
    /** The thread the running turn was sent on; null is the root thread. */
    threadId: string | null;
  }

  const ledger = createKeptSends(options?.keptSends, options?.page);
  const givenBackInState = fromStore(ledger.givenBack);
  const streams = new Map<string | null, InternalStreamState>();
  const emptyStream: ConversationStreamState = {
    threadId: null,
    isStreaming: false,
    stopRequested: false,
    activeTurnGeneration: 0,
    parts: [],
    streamedContent: "",
    turnError: null,
    turnStartedAt: null,
    activeToolCalls: [],
    providerRetry: null,
    pendingApproval: null,
    turnAwaitingAnswer: false,
    waitingSends: [],
    refusedSends: [],
    awaitingConnection: new Set(),
    unansweredRequest: null,
  };

  function createStreamState(conversationId: string | null): InternalStreamState {
    const turnIdStore = writable<string | null>(null);
    const turnIdState = fromStore(turnIdStore);
    const threadIdStore = writable<string | null>(null);
    const threadIdState = fromStore(threadIdStore);
    const isStreamingStore = writable(false);
    const compactingSinceStore = writable<string | null>(null);
    const preparingToolsStore = writable<ToolPreview[]>([]);
    const stopRequestedStore = writable(false);
    const partsStore = writable<MessagePart[]>([]);
    const sendError = fromStore(writable<string | null>(null));
    const turnErrorStore = writable<TurnError | null>(null);
    const turnStartedAtStore = writable<string | null>(null);
    const providerRetryStore = writable<ProviderRetryState | null>(null);
    const pendingApprovalsStore = writable<PendingApproval[]>([]);
    const pendingRequestStore = writable<PendingRequest | undefined>(undefined);
    const pendingRequestState = fromStore(pendingRequestStore);
    const trackedStore = conversationId ? ledger.forConversation(conversationId) : writable<readonly TrackedSend[]>([]);
    const waitingSendsDerived = derived(
      [trackedStore, pendingRequestStore],
      ([sends, request]) => {
        const inlineId = request && !request.queued ? request.message.client_id : null;
        return sends
          .filter((send) => send.state !== "returned" && send.state !== "held" && send.client_id !== inlineId)
          .map(toWaitingSend);
      },
    );
    const refusedSendsDerived = derived(trackedStore, (sends) =>
      sends.filter((send) => send.state === "returned").map(toRefusedSend),
    );
    const awaitingConnectionDerived = derived(trackedStore, (sends) =>
      new Set(sends.filter((send) => send.state === "waiting").map((send) => send.client_id)),
    );
    return {
      isStreamingStore,
      compactingSinceStore,
      preparingToolsStore,
      preparingToolsState: fromStore(preparingToolsStore),
      compactingSinceState: fromStore(compactingSinceStore),
      stopRequestedStore,
      stopRequestedState: fromStore(stopRequestedStore),
      partsStore,
      saving: fromStore(writable(new Set<string>())),
      sendError,
      turnErrorStore,
      turnStartedAtStore,
      providerRetryStore,
      pendingApprovalsStore,
      pendingRequestStore,
      waitingSendsState: fromStore(waitingSendsDerived),
      refusedSendsState: fromStore(refusedSendsDerived),
      awaitingConnectionState: fromStore(awaitingConnectionDerived),
      isStreamingState: fromStore(isStreamingStore),
      partsState: fromStore(partsStore),
      turnErrorState: fromStore(turnErrorStore),
      turnStartedAtState: fromStore(turnStartedAtStore),
      providerRetryState: fromStore(providerRetryStore),
      pendingApprovalState: fromStore(derived(pendingApprovalsStore, nextToAnswer)),
      turnAwaitingAnswerState: fromStore(derived(pendingApprovalsStore, (waiting) => waiting.some(isTurnQuestion))),
      activeTurnGeneration: 0,
      steering: fromStore(writable<SteeringOffer | null>(null)),
      steeringTargets: new SvelteMap(),
      get runningTurnId() { return turnIdState.current; },
      set runningTurnId(value: string | null) { turnIdStore.set(value); },
      replay: null,
      get pendingRequest() { return pendingRequestState.current; },
      set pendingRequest(value: PendingRequest | undefined) { pendingRequestStore.set(value); },
      get threadId() { return threadIdState.current; },
      set threadId(value: string | null) { threadIdStore.set(value); },
    };
  }

  /** A turn's questions end with the turn; a reply action's outlive it. */
  function dropTurnQuestions(stream: InternalStreamState, turnId: string | null): void {
    stream.pendingApprovalsStore.update((waiting) =>
      waiting.filter((pending) => !isTurnQuestion(pending) ||
        (turnId !== null && pending.turn_id !== turnId)),
    );
  }

  function streamStateFor(conversationId: string | null): InternalStreamState {
    const existing = streams.get(conversationId);
    if (existing) return existing;
    const created = createStreamState(conversationId);
    streams.set(conversationId, created);
    if (conversationId) {
      // The conversation keeps its connection while any message sent to it
      // has no word from the gateway, wherever the person has gone since.
      let unanswered = false;
      ledger.forConversation(conversationId).subscribe((sends) => {
        const awaiting = sends.some((send) => send.state === "waiting" || send.state === "written");
        if (awaiting === unanswered) return;
        unanswered = awaiting;
        // The word that answers a message may also start the turn it asked
        // for, which holds the connection in its turn: the connection is
        // let go only once the whole of that word has been taken in.
        if (!awaiting && handlingEvents > 0) answeredWhileHandling.add(conversationId);
        else options?.connectionStore?.setAwaitingAnswer?.(conversationId, awaiting);
      });
    }
    return created;
  }

  // The gateway's events being handled now, and the conversations whose
  // last unanswered message one of them answered.
  let handlingEvents = 0;
  const answeredWhileHandling = new Set<string>();

  function eventHandled(): void {
    handlingEvents -= 1;
    if (handlingEvents > 0) return;
    for (const conversationId of answeredWhileHandling) {
      options?.connectionStore?.setAwaitingAnswer?.(conversationId, ledger.hasUnanswered(conversationId));
    }
    answeredWhileHandling.clear();
  }

  function currentConversationId(): string | null {
    return options?.conversationStore?.activeConversation?.id ?? null;
  }

  const runningStates = new Set(["pending", "processing", "delegating", "awaiting_approval"]);

  // Sends a message to a conversation on one of its threads: the one in
  // view, as the composer does, or one the person has left.
  function sendMessageIn(
    conversationId: string | null,
    threadId: string | null,
    prompt: TurnPrompt,
    selectedModelId?: string | null,
    attachments?: MessageAttachment[],
    source?: SendSource,
  ): void | Promise<string | null> {
    const stream = streamStateFor(conversationId);
    const clientId = randomUuid();
    const content = typeof prompt === "string" ? prompt : prompt.content;
    const retryOf = typeof prompt === "string" ? undefined : prompt.retry_of;
    const previous = conversationId && typeof source === "object"
      ? ledger.get(conversationId, source.replaces)
      : undefined;
    const interrupt = typeof prompt === "string" ? undefined : prompt.interrupt_turn_id;
    // The socket keeps the addressed frame while reconnecting. A separate
    // Send again can only send the message, never repeat a Stop.
    const timing = interrupt ? { queue_only: true } : sendTiming(previous ?? (typeof prompt === "string" ? undefined : prompt));
    const timestamp = new Date().toISOString();
    const inView = conversationId === currentConversationId();
    const target = inView ? options?.conversationStore?.activeConversation : undefined;
    stream.sendError.current = null;
    const saved = conversationId ? ledger.record({
      client_id: clientId, conversation_id: conversationId, thread_id: threadId, content, timestamp,
      ...(attachments?.length ? { attachments } : {}),
      ...(retryOf ? { retry_of: retryOf } : {}),
      ...timing,
    }, source) : true;

    // Do not show the optimistic row, start a turn or write to the
    // socket until the message has a single recoverable owner.
    const dispatch = () => {
      const waiting = conversationId !== null && ledger.snapshotFor(conversationId).some(
        (send) => send.client_id !== clientId && send.thread_id === threadId &&
          (send.state === "waiting" || send.state === "written"),
      );
      // A steer goes through the queue even if its turn ended during
      // the save. The gateway will name the turn that actually took it.
      if (!interrupt && !timing.steer_turn_id && !stream.isStreamingState.current && !hasProcessingRequest(conversationId) &&
        !hasQueuedOnThread(conversationId, threadId) && !waiting) {
        // Clear state from any previous turn.
        stream.partsStore.set([]);
        stream.turnErrorStore.set(null);
        stream.providerRetryStore.set(null);
        stream.activeTurnGeneration += 1;
        stream.turnStartedAtStore.set(timestamp);
        setStreamActive(conversationId, stream, true);

        // Keep the original input until the stream or a recovered record
        // accounts for it. Recovery can replace the optimistic transcript.
        const recordedThread = threadId ?? target?.root_thread_id;
        const message = {
          ...(attachments?.length ? { attachments } : {}),
          ...(retryOf ? { retry_of: retryOf } : {}),
          client_id: clientId,
          content,
          timestamp,
        };
        stream.threadId = threadId;
        if (conversationId && (target || !inView)) {
          stream.pendingRequest = {
            message: { ...message, ...(recordedThread ? { thread_id: recordedThread } : {}) },
          };
        }
        if (inView && conversationId === currentConversationId() && threadId === (options?.conversationStore?.activeThreadId ?? null)) {
          options?.conversationStore?.appendOptimisticUserMessage(message);
        }
      }
      if (!conversationId) return;
      // A typed message always goes to the agent. Only the question's own
      // controls can answer it, including when a kept message is sent again.
      const outgoing = previous
        ? { content, ...(retryOf ? { retry_of: retryOf } : {}), ...timing }
        : prompt;
      const written = options?.connectionStore?.sendMessage(
        conversationId, outgoing, selectedModelId, attachments, threadId, clientId, retryOf ? undefined : null,
      );
      if (written === false) ledger.markWaiting(conversationId, clientId);
    };
    if (typeof saved === "boolean") {
      if (saved) dispatch();
      return;
    }
    // Stop can arrive before the transfer commits. Let it finish so
    // there is still just one copy, then give that copy back locally.
    stream.saving.current = new Set(stream.saving.current).add(clientId);
    return saved.then((ok) => {
      const saving = new Set(stream.saving.current);
      const withdrawn = !saving.delete(clientId);
      stream.saving.current = saving;
      if (!ok) {
        stream.sendError.current = "Message not sent. Your browser could not save it. Free some space and try again.";
        return null;
      }
      if (withdrawn && conversationId) ledger.refuse(conversationId, clientId, NOT_SENT_STOPPED);
      else dispatch();
      return conversationId;
    });
  }

  function hasProcessingRequest(conversationId: string | null): boolean {
    const conversation = options?.conversationStore?.activeConversation;
    if (!conversationId || conversation?.id !== conversationId) return false;
    const latest = conversation.messages.at(-1);
    return runningStates.has(latest?.turn_state ?? "");
  }

  function hasQueuedOnThread(conversationId: string | null, threadId: string | null): boolean {
    const conversation = options?.conversationStore?.activeConversation;
    if (!conversationId || conversation?.id !== conversationId) return false;
    const queued = conversation.queued ?? [];
    if (queued.length === 0) return false;
    const targetThread = threadId ?? conversation.root_thread_id;
    return queued.some((input) => targetThread === undefined || input.thread_id === targetThread);
  }

  /** When the running turn began as the record has it: when its request was recorded. */
  function requestBeganAt(conversationId: string | null): string | null {
    if (!hasProcessingRequest(conversationId)) return null;
    const messages = options?.conversationStore?.activeConversation?.messages ?? [];
    const latest = messages.at(-1);
    const request = messages.find((message) => message.turn_id && message.turn_id === latest?.turn_id) ?? latest;
    return request?.timestamp ?? null;
  }

  function currentStreamState(): InternalStreamState | undefined {
    return streams.get(currentConversationId());
  }

  function streamView(stream: InternalStreamState | undefined, conversationId: string | null = currentConversationId()): ConversationStreamState {
    if (!stream) return emptyStream;
    return {
      get turnId() { return stream.runningTurnId; },
      get interruptTurnId() {
        const thread = options?.conversationStore?.activeThreadId ?? options?.conversationStore?.activeConversation?.root_thread_id;
        return conversationId === currentConversationId() && thread && thread === stream.threadId &&
          !stream.stopRequestedState.current ? stream.runningTurnId : null;
      },
      get steerTurnId() {
        const offer = stream.steering.current;
        if (!offer || offer.turn_id !== stream.runningTurnId || offer.thread_id !== stream.threadId ||
            stream.stopRequestedState.current || conversationId !== currentConversationId()) return null;
        const thread = options?.conversationStore?.activeThreadId ?? options?.conversationStore?.activeConversation?.root_thread_id;
        return thread === offer.thread_id ? offer.turn_id : null;
      },
      steeringTargets: stream.steeringTargets,
      get threadId() { return stream.threadId; },
      get preparingTools() { return stream.preparingToolsState.current; },
      watchToolArguments(active) {
        if (conversationId) options?.connectionStore?.watchToolArguments?.(conversationId, active);
      },
      get compactingSince() { return stream.compactingSinceState.current; },
      get isStreaming() { return stream.isStreamingState.current || hasProcessingRequest(conversationId); },
      get stopRequested() { return stream.stopRequestedState.current; },
      get activeTurnGeneration() { return stream.activeTurnGeneration; },
      get parts() { return stream.partsState.current; },
      get streamedContent() { return textOf(stream.partsState.current); },
      get savingSend() { return stream.saving.current.size > 0; },
      get sendError() { return stream.sendError.current; },
      get turnError() { return stream.turnErrorState.current; },
      // A window the gateway sends nothing live, because another holds the
      // conversation, still has the record to count from.
      get turnStartedAt() { return stream.turnStartedAtState.current ?? requestBeganAt(conversationId); },
      get activeToolCalls() { return callsOf(stream.partsState.current); },
      get providerRetry() { return stream.providerRetryState.current; },
      get pendingApproval() { return stream.pendingApprovalState.current; },
      get turnAwaitingAnswer() { return stream.turnAwaitingAnswerState.current; },
      get waitingSends() { return stream.waitingSendsState.current; },
      get refusedSends() { return stream.refusedSendsState.current; },
      get awaitingConnection() { return stream.awaitingConnectionState.current; },
      get unansweredRequest() {
        const request = stream.pendingRequest;
        return request && !request.queued && !stream.runningTurnId ? request.message.client_id : null;
      },
    };
  }

  /** What the ledger has of `stream`'s inline pending request, while the
   *  gateway has not said that it holds the message. */
  function unrecordedRequest(conversationId: string, stream: InternalStreamState): TrackedSend | undefined {
    const request = stream.pendingRequest;
    const send = request && !request.queued ? ledger.get(conversationId, request.message.client_id) : undefined;
    return send?.state === "held" ? undefined : send;
  }

  /**
   * Whether `stream`'s inline pending request has not yet been durably
   * recorded by the gateway.
   */
  function isUnrecordedPending(conversationId: string | null, stream: InternalStreamState): boolean {
    const request = stream.pendingRequest;
    if (!request || request.queued) return false;
    if (conversationId) return unrecordedRequest(conversationId, stream) !== undefined;
    return !stream.runningTurnId;
  }

  // The drain can remove the queue row before the gateway names the turn
  // that got it. Keep the target separately so that order and replay agree.
  function rememberSteering(
    conversationId: string,
    row: { id?: string; client_id?: string | null; steer_turn_id?: string | null },
    queuedId = row.id,
  ): string | undefined {
    if (!row.id) return;
    const targets = streams.get(conversationId)?.steeringTargets;
    const target = row.steer_turn_id ?? targets?.get(queuedId ?? row.id) ??
      (row.client_id && ledger.get(conversationId, row.client_id)?.steer_turn_id);
    if (target) {
      streamStateFor(conversationId).steeringTargets.set(row.id, target);
      return target;
    }
  }

  /**
   * Take in the messages sent here that a record of the conversation shows.
   * One in the queue, or on a turn that has not ended, is the gateway's: the
   * record does not say whether the turn has yet admitted it, and a plugin
   * refuses a held message only then. One on a turn that has ended is told.
   */
  function takeInRecord(
    conversationId: string,
    messages: readonly MessageView[],
    queued: ConversationDetail["queued"],
    asOf?: number,
  ): ReadonlySet<string> {
    const held: HeldMessage[] = [];
    const told: string[] = [];
    for (const row of queued ?? []) {
      rememberSteering(conversationId, row);
      if (row.client_id) held.push({ clientId: row.client_id });
    }
    for (const row of messages) {
      // Branch copies keep the original client id but have no turn.
      // Even while a plugin is deciding, a copy can already be visible.
      if (!row.client_id || !row.turn_id) continue;
      const target = rememberSteering(conversationId, row);
      // A recorded steer has reached the model. Other inputs can still
      // be provisional while the gateway decides whether to admit them.
      if (target !== row.turn_id && runningStates.has(row.turn_state ?? "")) held.push({ clientId: row.client_id });
      else told.push(row.client_id);
    }
    // Only a read known to have begun after the offer can retract it.
    // A superseded read and the second pass for turn recovery lack that
    // evidence. They can still confirm an answered message.
    ledger.heldByGateway(conversationId, held, asOf ?? 0);
    ledger.accountedFor(conversationId, told);
    return new Set([...held.map(({ clientId }) => clientId), ...told]);
  }

  /**
   * Release an unrecorded first message from the inline optimistic slot
   * without forgetting it: it stays in the kept-sends ledger and surfaces in
   * `waitingSends` until the gateway confirms it in storage or it is given back.
   */
  function demoteUnansweredRequest(conversationId: string | null, stream: InternalStreamState): void {
    const request = stream.pendingRequest;
    if (!request || request.queued) return;
    if (!isUnrecordedPending(conversationId, stream)) return;
    if (conversationId) {
      options?.conversationStore?.discardOptimisticRequest?.(request.message.client_id, conversationId);
    }
    stream.pendingRequest = undefined;
    stream.runningTurnId = null;
  }

  /**
   * The gateway produced live output for this view's active turn, or
   * completed it: the agent has every message the turn began with, whether or
   * not the gateway named its `client_id` first.
   */
  function accountForPendingRequest(conversationId: string | null, stream: InternalStreamState): void {
    const turnId = stream.replay?.turnId ?? stream.runningTurnId;
    if (conversationId && turnId) ledger.turnAnswered(conversationId, turnId);
    const request = stream.pendingRequest;
    if (!conversationId || !request || request.queued || stream.replay) return;
    ledger.accountedFor(conversationId, [request.message.client_id]);
  }

  /**
   * This view's turn is ending: the one rule for whether the page may let go
   * of the message that started it. The gateway announces a message as soon
   * as it holds it, pictures included, and replies only to one it holds, so
   * an ending with neither says that it may hold nothing. The page then
   * keeps its copy, out of the transcript, for the thread's record to
   * decide, and gives it back for `because` where the record lacks it.
   * Returns whether that is how the turn ended.
   */
  function endedUnrecorded(
    conversationId: string | null,
    stream: InternalStreamState,
    because: string,
  ): boolean {
    if (hasReplyOutput(get(stream.partsStore))) {
      accountForPendingRequest(conversationId, stream);
      return false;
    }
    if (!isUnrecordedPending(conversationId, stream)) return false;
    const clientId = stream.pendingRequest!.message.client_id;
    demoteUnansweredRequest(conversationId, stream);
    if (conversationId) ledger.turnEnded(conversationId, clientId, because);
    finishStream(conversationId, stream);
    return true;
  }

  function setStreamActive(conversationId: string | null, stream: InternalStreamState, active: boolean): void {
    if (!active) {
      stream.steering.current = null;
      stream.compactingSinceStore.set(null);
      stream.preparingToolsStore.set([]);
      stream.stopRequestedStore.set(false);
      stream.runningTurnId = null;
      stream.pendingRequest = undefined;
    }
    stream.isStreamingStore.set(active);
    if (conversationId) options?.connectionStore?.setStreamActive?.(conversationId, active);
  }

  // ---- Helpers ----------------------------------------------------------------

  function isTerminal(message: Pick<MessageView, "turn_state">): boolean {
    return message.turn_state != null && !runningStates.has(message.turn_state);
  }

  function recordShowsEnded(stream: InternalStreamState, turnId: string, messages: readonly MessageView[]): boolean {
    const rows = messages.filter((row) => row.turn_id === turnId);
    return rows.some(isTerminal) || (rows.length === 0 && stream.queuedTurnId === turnId);
  }

  function ownsTurn(stream: InternalStreamState, turnId: string): boolean {
    if (stream.runningTurnId) return stream.runningTurnId === turnId;
    return (!stream.pendingRequest || stream.pendingRequest.queued || !options?.connectionStore) &&
      get(stream.isStreamingStore);
  }

  function clearLiveOutput(stream: InternalStreamState): void {
    stream.stopRequestedStore.set(false);
    stream.partsStore.set([]);
    stream.compactingSinceStore.set(null);
    stream.preparingToolsStore.set([]);
    if (stream.replay) stream.replay = { turnId: stream.replay.turnId, parts: [] };
    stream.turnStartedAtStore.set(null);
    stream.providerRetryStore.set(null);
    dropTurnQuestions(stream, stream.runningTurnId);
  }

  // A turn's output goes to what is drawn, or, while the gateway sends the
  // turn again from its start, to the copy that will be drawn in its place.
  function writePreviews(stream: InternalStreamState, change: (tools: ToolPreview[]) => ToolPreview[]): void {
    if (stream.replay) stream.replay.preparingTools = change(stream.replay.preparingTools ?? []);
    else stream.preparingToolsStore.update(change);
  }

  function writeOutput(stream: InternalStreamState, change: (parts: MessagePart[]) => MessagePart[]): void {
    if (stream.replay) stream.replay.parts = change(stream.replay.parts);
    else stream.partsStore.update(change);
  }

  function finishStream(conversationId: string | null, stream: InternalStreamState): void {
    clearLiveOutput(stream);
    setStreamActive(conversationId, stream, false);
  }

  function observesTurn(stream: InternalStreamState, conversationId: string | null, turnId: string): boolean {
    if (get(stream.pendingApprovalsStore).some((approval) => approval.turn_id === turnId)) return true;
    const active = options?.conversationStore?.activeConversation;
    return active?.id === conversationId && active.messages.some((row) =>
      row.turn_id === turnId && runningStates.has(row.turn_state ?? ""));
  }

  function adoptEndingRow(
    stream: InternalStreamState,
    message: RecordedMessage,
    conversationId: string,
    install: () => void,
  ): void {
    const turnId = message.turn_id;
    const observing = turnId && observesTurn(stream, conversationId, turnId);
    install();
    if (!turnId || !isTerminal(message)) return;
    if (stream.runningTurnId === turnId ||
        (observing && !stream.runningTurnId && !stream.pendingRequest)) {
      finishStream(conversationId, stream);
    } else {
      dropTurnQuestions(stream, turnId);
    }
  }

  function pushAssistantMessage(
    conversationId: string | null,
    parts: MessagePart[],
    turn_state: Parameters<ConversationStore["appendAssistantMessage"]>[0]["turn_state"],
    turn_id?: string,
    failure_message?: string,
    provider_failure?: MessageView["provider_failure"],
  ): void {
    // The reply belongs to the thread the turn was sent on, whatever the
    // person is looking at when it completes.
    const conversation = options?.conversationStore?.activeConversation;
    const threadId = streams.get(conversationId)?.threadId ??
      (conversation?.id === conversationId ? conversation?.root_thread_id : undefined);
    options?.conversationStore?.appendAssistantMessage({
      content: textOf(parts),
      timestamp: new Date().toISOString(),
      turn_state,
      ...(threadId === undefined ? {} : { thread_id: threadId }),
      ...(turn_id === undefined ? {} : { turn_id }),
      ...(parts.some((part) => part.type !== "text") ? { parts } : {}),
      ...(failure_message === undefined ? {} : { failure_message }),
      ...(provider_failure ? { provider_failure } : {}),
    }, conversationId);
  }

  function observeTurnStart(
    conversationId: string | null,
    stream: InternalStreamState,
    turnId: string,
    threadId: string,
    startedAt: string,
    recovering: boolean,
  ): void {
    if (stream.recoveredTurnId === turnId) return;
    if (stream.runningTurnId === turnId) {
      stream.turnStartedAtStore.update((known) => known ?? startedAt);
      return;
    }
    stream.recoveredTurnId = undefined;
    if (recovering) {
      // Keep any partial reply until the record supplies its output and outcome.
      const parts = get(stream.partsStore);
      if (hasReplyOutput(parts)) {
        pushAssistantMessage(conversationId, parts, null, stream.runningTurnId ?? undefined);
      }
      dropTurnQuestions(stream, stream.runningTurnId);
    }
    // Preserve any unacknowledged first message in the kept-sends ledger
    // before another turn takes over the stream.
    demoteUnansweredRequest(conversationId, stream);
    stream.runningTurnId = turnId;
    stream.pendingRequest = undefined;
    stream.threadId = threadId;
    clearLiveOutput(stream);
    stream.turnErrorStore.set(null);
    stream.activeTurnGeneration += 1;
    stream.turnStartedAtStore.set(startedAt);
    setStreamActive(conversationId, stream, true);
  }

  // Commits the running reply to the conversation as `parts`: all the turn
  // drew, or its text alone where its calls stay in view as they are.
  function settleResponse(
    conversationId: string | null,
    stream: InternalStreamState,
    turnState: Extract<MessageView["turn_state"], "completed" | "refused" | "incomplete" | "failed" | "interrupted" | "cancelled">,
    turnId: string | undefined,
    parts: MessagePart[],
    failureMessage?: string,
    providerFailure?: MessageView["provider_failure"],
  ): void {
    if (hasReplyOutput(parts)) {
      pushAssistantMessage(conversationId, parts, turnState, turnId, failureMessage, providerFailure);
    } else if (callsOf(get(stream.partsStore)).length === 0) {
      const skills = get(stream.partsStore).filter((part) => part.type === "skills_loaded");
      options?.conversationStore?.settleUnansweredRequest?.(
        {
          turn_state: turnState,
          tool_calls: [],
          ...(skills.length ? { entries: skills } : {}),
          thread_id: stream.threadId,
          ...(stream.runningTurnId ? { turn_id: stream.runningTurnId } : {}),
          ...(stream.pendingRequest && !stream.pendingRequest.queued ? { client_id: stream.pendingRequest.message.client_id } : {}),
          ...(failureMessage ? { failure_message: failureMessage } : {}),
          ...(providerFailure ? { provider_failure: providerFailure } : {}),
        }, conversationId,
      );
    }
    stream.partsStore.update(withoutText);
  }

  function recordedRequestFor(
    request: InternalStreamState["pendingRequest"],
    messages: MessageView[],
  ): MessageView | undefined {
    if (!request) return;
    return messages.find((message) => message.turn_id && message.client_id === request.message.client_id);
  }

  // ---- Public interface -------------------------------------------------------

  return {
    get isStreaming(): boolean {
      return Array.from(streams.values()).some((stream) => stream.isStreamingState.current);
    },
    get givenBackIn(): readonly GivenBack[] {
      return givenBackInState.current;
    },
    streamFor(conversationId: string | null): ConversationStreamState {
      // Create the projection when a surface first reads it, so the Svelte
      // derivation subscribes before a later turn starts for that conversation.
      return streamView(streamStateFor(conversationId), conversationId);
    },
    get activeTurnGeneration(): number {
      return currentStreamState()?.activeTurnGeneration ?? 0;
    },

    get parts(): readonly MessagePart[] {
      return streamView(currentStreamState()).parts;
    },

    get streamedContent(): string {
      return streamView(currentStreamState()).streamedContent;
    },

    get turnError(): TurnError | null {
      return streamView(currentStreamState()).turnError;
    },

    get turnStartedAt(): string | null {
      return streamView(currentStreamState()).turnStartedAt;
    },

    get activeToolCalls(): ToolCallView[] {
      return streamView(currentStreamState()).activeToolCalls;
    },

    get providerRetry(): ProviderRetryState | null {
      return streamView(currentStreamState()).providerRetry;
    },

    get pendingApproval(): PendingApproval | null {
      return streamView(currentStreamState()).pendingApproval;
    },

    get turnAwaitingAnswer(): boolean {
      return streamView(currentStreamState()).turnAwaitingAnswer;
    },

    handleServerEvent(event: ServerEvent, conversationId?: string, recovering: boolean = false): void {
      const ownerId = conversationId ?? currentConversationId();
      handlingEvents += 1;
      try {
        const stream = streamStateFor(ownerId);
        // Tokens and tool frames carry no turn ID. Once HTTP settles the
        // turn, wait for the socket to announce a new one before showing output.
        if (stream.recoveredTurnId &&
            (event.type === "token" || event.type === "reasoning" || event.type === "context_compaction" ||
             event.type === "tool_preparing" || event.type === "tool_arguments" ||
             event.type === "tool_preparation_ended" || event.type === "tool_start" ||
             event.type === "tool_progress" || event.type === "tool_end")) return;
        // A replay is whole at its closing frame, or at the frame that ends
        // its turn where the turn ended first: the output it built is drawn.
        if (stream.replay && endsReplay.has(event.type)) {
          stream.partsStore.set(stream.replay.parts);
          stream.preparingToolsStore.set(stream.replay.preparingTools ?? []);
          stream.replay = null;
        }
        switch (event.type) {
          case "tool_preparing":
            writePreviews(stream, (tools) => [
              ...tools.filter((tool) => tool.index !== event.index),
              { index: event.index, tool: event.tool, arguments: "", startedAt: beganAt(event) },
            ]);
            break;

          case "tool_arguments":
            writePreviews(stream, (tools) => tools.map((tool) => tool.index === event.index
              ? { ...tool, arguments: event.replace ? event.content : tool.arguments + event.content }
              : tool));
            break;

          case "tool_preparation_ended":
            writePreviews(stream, (tools) => event.index == null
              ? [] : tools.filter((tool) => tool.index !== event.index));
            break;

          case "context_compaction":
            stream.compactingSinceStore.set(event.active ? beganAt(event) : null);
            break;

          case "reasoning":
          case "token":
            accountForPendingRequest(ownerId, stream);
            writeOutput(stream, (parts) => appendText(parts, event.content, event.type === "reasoning" ? "reasoning" : "text"));
            break;

          case "skills_loaded":
            if (stream.replay?.turnId === event.turn_id || ownsTurn(stream, event.turn_id)) {
              accountForPendingRequest(ownerId, stream);
              writeOutput(stream, (parts) => [...parts, { type: "skills_loaded", names: event.names }]);
            }
            break;

          case "tool_start":
            accountForPendingRequest(ownerId, stream);
            writeOutput(stream, (parts) => startCall(parts, event));
            break;

          case "tool_progress":
            writeOutput(stream, (parts) => reportCall(parts, event));
            break;

          case "tool_end":
            writeOutput(stream, (parts) => endCall(parts, event));
            break;

          case "steering_available":
            if (event.turn_id === stream.runningTurnId && event.thread_id === stream.threadId) {
              stream.steering.current = event;
            }
            break;

          case "attached":
            stream.steering.current = null;
            if (ownerId) ledger.attached(ownerId);
            // A new socket: a replay the last one did not finish is void.
            stream.replay = null;
            // If this tab held an unrecorded request whose turn is no longer
            // running on the gateway (e.g. shutdown or crash during admission
            // before storage recorded the message), clear its turn id so
            // reconnect recovery checks the record and gives it back if absent.
            if (
              ownerId &&
              stream.runningTurnId &&
              event.running_turn_id !== stream.runningTurnId &&
              isUnrecordedPending(ownerId, stream) &&
              !hasReplyOutput(get(stream.partsStore))
            ) {
              stream.runningTurnId = null;
            }
            break;

          case "turn_replay_started":
            stream.steering.current = null;
            // The frames that follow are the running turn from its start.
            // What is drawn of it stays until all of them are read.
            stream.replay = { turnId: event.turn_id, parts: [] };
            // If the replayed turn is a different turn from one whose record was
            // already recovered, stop suppressing its tokens and tool frames.
            if (stream.recoveredTurnId && stream.recoveredTurnId !== event.turn_id) {
              stream.recoveredTurnId = undefined;
            }
            break;

          case "turn_replay_ended":
          case "heartbeat":
            break;

          case "turn_complete":
            if (ownerId) ledger.turnAnswered(ownerId, event.turn_id);
            if (stream.recoveredTurnId === event.turn_id) break;
            if ((stream.pendingRequest || stream.runningTurnId) && !ownsTurn(stream, event.turn_id)) break;
            accountForPendingRequest(ownerId, stream);
            // Preserve the terminal state and tool calls in the conversation.
            settleResponse(ownerId, stream, event.incomplete_reason ? "incomplete" : "completed", event.turn_id, get(stream.partsStore));
            stream.turnErrorStore.set(null);
            setStreamActive(ownerId, stream, false);
            stream.turnStartedAtStore.set(null);
            // Tool calls are now captured in the message history — clear live state.
            stream.partsStore.set([]);
            stream.providerRetryStore.set(null);
            break;

          case "message_refused": {
            const pending = stream.pendingRequest;
            // A refusal that names the message is that message's, whether or
            // not its turn was announced first: a plugin refuses a message
            // once the turn that carries it has begun. One that names none
            // is the message's only while no turn has taken it.
            const matchesPending = Boolean(
              pending && !pending.queued &&
              (event.client_id == null ? !stream.runningTurnId : event.client_id === pending.message.client_id),
            );
            const targetClientId = event.client_id ?? (matchesPending ? pending?.message.client_id : null);
            if (ownerId && targetClientId) {
              // The conversation does not hold the message, so nothing drawn
              // of it as sent stays, whether or not the account of its turn
              // came first and ended the turn here.
              options?.conversationStore?.discardOptimisticRequest?.(targetClientId, ownerId);
            }
            // The turn's failure follows, and the record's own account of it
            // says why: with no request here, none of it is drawn twice.
            if (matchesPending && ownerId) finishStream(ownerId, stream);
            if (ownerId && targetClientId) {
              ledger.refuse(ownerId, targetClientId, event.message);
            }
            break;
          }

          case "turn_failed":
            // The ending of a turn this view is not running — one another
            // view started, or one whose request the gateway already settled —
            // settles only the request that names it.
            if (!ownsTurn(stream, event.turn_id)) {
              options?.conversationStore?.settleUnansweredRequest?.(
                { turn_state: "failed", tool_calls: [], turn_id: event.turn_id, failure_message: event.message, provider_failure: event.provider_failure },
                ownerId,
              );
              break;
            }
            stream.runningTurnId = event.turn_id;
            // falls through: this view's turn ended on the error it names.
          case "error":
          case "shutdown": {
            if (event.type === "shutdown" && !get(stream.isStreamingStore)) break;
            if (event.type === "error" && event.code === "frame_not_sent") break;
            if (
              event.type === "error" &&
              (event.code === "request_failed" || event.code === "invalid_frame")
            ) {
              // A request this client sent failed, or a frame could not be
              // read; any running turn carries on, so only the reason is shown.
              stream.turnErrorStore.set({ code: event.code, message: event.message });
              break;
            }

            const code = event.type === "shutdown" ? "gateway_shutdown" : event.code;
            const message = event.type === "shutdown" ? event.reason : event.message;
            const provider_failure = event.type === "turn_failed" ? event.provider_failure : undefined;
            const failure = { code, message, ...(provider_failure ? { provider_failure } : {}) };
            if (endedUnrecorded(ownerId, stream, event.type === "turn_failed" ? TURN_ENDED_FIRST.failed : UNCONFIRMED_SEND)) {
              // A shutdown is told by the connection, and once it is back the
              // record is read; any other ending says here what went wrong.
              if (code !== "gateway_shutdown") stream.turnErrorStore.set(failure);
              break;
            }
            // An interruption the gateway names (a shutdown stopping a delegated
            // child) ends the turn interrupted, like an expired approval.
            const interrupted =
              code === "approval_timeout" || code === "gateway_shutdown" || code === "turn_interrupted";
            const refused = code === "provider_refused";
            const parts = get(stream.partsStore);
            const settleCalls = interrupted || refused || code === "agent_error";
            const failedSend = !interrupted && !refused && stream.pendingRequest && !stream.pendingRequest.queued;
            if (interrupted && !textOf(parts) && options?.conversationStore?.settleUnansweredRequest) {
              const entries = parts.filter((part): part is RunEntry => part.type !== "text");
              options.conversationStore.settleUnansweredRequest(
                {
                  turn_state: "interrupted",
                  tool_calls: callsOf(parts),
                  ...(entries.some((entry) => entry.type !== "tool_call") ? { entries } : {}),
                  thread_id: stream.threadId,
                }, ownerId,
              );
            } else {
              settleResponse(
                ownerId, stream, interrupted ? "interrupted" : refused ? "refused" : "failed",
                stream.runningTurnId ?? undefined, settleCalls ? parts : textAlone(parts),
                failedSend || code === "agent_error" ? message : undefined, provider_failure,
              );
            }
            if (!(code === "gateway_shutdown" && get(stream.turnErrorStore)?.code === "gateway_shutdown")) {
              stream.turnErrorStore.set(failure);
            }
            setStreamActive(ownerId, stream, false);
            stream.turnStartedAtStore.set(null);
            if (settleCalls) stream.partsStore.set([]);
            stream.providerRetryStore.set(null);
            break;
          }

          case "output_schema_failed": {
            if (ownerId) ledger.turnAnswered(ownerId, event.turn_id);
            if ((stream.pendingRequest || stream.runningTurnId) && !ownsTurn(stream, event.turn_id)) break;
            accountForPendingRequest(ownerId, stream);
            settleResponse(
              ownerId, stream, "failed", event.turn_id,
              get(stream.partsStore), event.failure_message,
            );
            stream.partsStore.set([]);
            stream.turnErrorStore.set({
              code: "output_schema_failed",
              message: event.failure_message,
            });
            setStreamActive(ownerId, stream, false);
            stream.turnStartedAtStore.set(null);
            stream.providerRetryStore.set(null);
            break;
          }

          case "cancelled":
          case "turn_interrupted": {
            const state = event.type === "cancelled" ? "cancelled" : "interrupted";
            const explanation = event.type === "turn_interrupted" ? event.message : undefined;
            const observing = !stream.pendingRequest && !stream.runningTurnId &&
              observesTurn(stream, ownerId, event.turn_id);
            if (!ownsTurn(stream, event.turn_id) && !observing) {
              dropTurnQuestions(stream, event.turn_id);
              options?.conversationStore?.settleUnansweredRequest?.({
                turn_state: state,
                turn_id: event.turn_id,
                failure_message: explanation,
                tool_calls: [],
              }, ownerId);
              break;
            }
            if (endedUnrecorded(ownerId, stream, TURN_ENDED_FIRST[state])) break;
            const settled = state === "cancelled"
              ? withCalls(get(stream.partsStore), settleCancelledCall)
              : get(stream.partsStore);
            const settledCalls = callsOf(settled);
            const settledEntries = settled.filter((part): part is RunEntry => part.type !== "text");
            stream.runningTurnId = event.turn_id;
            const partial = textOf(settled);
            if (partial) {
              settleResponse(ownerId, stream, state, event.turn_id, settled, explanation);
            } else if (options?.conversationStore?.settleUnansweredRequest) {
              options.conversationStore.settleUnansweredRequest({
                turn_state: state,
                turn_id: event.turn_id,
                thread_id: stream.threadId,
                client_id: stream.pendingRequest?.queued ? undefined : stream.pendingRequest?.message.client_id,
                failure_message: explanation,
                tool_calls: settledCalls,
                ...(settledEntries.some((entry) => entry.type !== "tool_call") ? { entries: settledEntries } : {}),
              }, ownerId);
            }
            finishStream(ownerId, stream);
            if (!partial && !options?.conversationStore?.settleUnansweredRequest) {
              stream.partsStore.set(settled);
            }
            break;
          }

          case "provider_retry_started":
            stream.providerRetryStore.set({
              turn_id: event.turn_id,
              attempt: event.attempt,
              max_retries: event.max_retries,
              provider: event.provider,
              wait_ms: event.wait_ms,
              status: "waiting",
            });
            break;

          case "provider_retry_settled":
            stream.providerRetryStore.set({
              turn_id: event.turn_id,
              attempt: event.attempt,
              max_retries: event.max_retries,
              provider: event.provider,
              wait_ms: 0,
              status: event.success ? "resuming" : "failed",
            });
            if (event.success) {
              globalThis.setTimeout(() => {
                const current = get(stream.providerRetryStore);
                if (current?.turn_id === event.turn_id && current.attempt === event.attempt) {
                  stream.providerRetryStore.set(null);
                }
              }, 1_200);
            }
            break;

          case "approval_required": {
            // The switch a person asked for at the session's own Permissions
            // control is confirmed there.
            if ("session_id" in event && event.subject.kind === "unrestricted") break;
            // Queue the question for the ApprovalCard behind any already
            // waiting, such as another reply action's: each waits for its own
            // answer, so none may be hidden by a later one.
            const question: PendingApproval = {
              approval_id: event.approval_id,
              turn_id: "turn_id" in event ? event.turn_id : null,
              once_duration: event.once_duration,
              agent_id: event.agent_id,
              subject: event.subject,
              alternatives: event.alternatives,
              offered: event.offered,
              tool_name: event.tool_name ?? null,
              tool_arguments: event.tool_arguments ?? null,
              prompt: event.prompt,
              timeout_at: event.timeout_at ?? null,
              timeout_policy: event.timeout_policy,
            };
            // One sent again stands as it now is: a turn that goes on without
            // its answer leaves its question with the conversation.
            stream.pendingApprovalsStore.update((waiting) =>
              waiting.some((pending) => pending.approval_id === question.approval_id)
                ? waiting.map((pending) => pending.approval_id === question.approval_id ? question : pending)
                : [...waiting, question],
            );
            break;
          }

          case "approval_confirmed":
          case "approval_expired":
          case "approval_decision_error":
            // The question this event names is settled: its card goes, and
            // the next question waiting, if any, shows. An event for a
            // question already gone leaves the others as they are.
            stream.pendingApprovalsStore.update((waiting) =>
              waiting.filter((pending) => pending.approval_id !== event.approval_id),
            );
            break;

          case "message_answered": {
            // What was sent answered the question that waited, and is no
            // message of the conversation.
            if (ownerId && event.client_id) ledger.accountedFor(ownerId, [event.client_id]);
            const pending = stream.pendingRequest;
            if (pending && event.client_id != null && event.client_id === pending.message.client_id) {
              if (ownerId) options?.conversationStore?.discardOptimisticRequest?.(pending.message.client_id, ownerId);
              stream.pendingRequest = undefined;
              if (!stream.runningTurnId) {
                setStreamActive(ownerId, stream, false);
                stream.turnStartedAtStore.set(null);
              }
            }
            stream.pendingApprovalsStore.update((waiting) =>
              waiting.filter((question) => question.approval_id !== event.approval_id),
            );
            break;
          }

          case "message_queued":
            if (event.queued.interrupt_turn_id && event.queued.interrupt_turn_id === stream.runningTurnId) {
              stream.stopRequestedStore.set(true);
            }
            // The page keeps its copy until admission, even for a steer.
            rememberSteering(event.session_id, event.queued);
            if (event.queued.client_id) {
              ledger.heldByGateway(event.session_id, [{ clientId: event.queued.client_id }]);
            }
            options?.conversationStore?.appendQueuedMessage?.(event.queued, event.session_id);
            if (event.queued.client_id && stream.pendingRequest?.message.client_id === event.queued.client_id) {
              stream.pendingRequest = { ...stream.pendingRequest, queued: true };
            }
            break;

          case "queue_restored":
            for (const row of event.inputs) rememberSteering(event.session_id, row);
            ledger.heldByGateway(event.session_id, event.inputs.flatMap((input) =>
              input.client_id ? [{ clientId: input.client_id }] : []));
            options?.conversationStore?.restoreQueuedMessages?.(event.inputs, event.session_id);
            break;

          case "queue_drained":
            // The held messages are now recorded messages (each announced on
            // its own) and a new turn is running on them: this is that turn
            // starting, as far as this view is concerned — no client called
            // startTurn for it.
            if (event.session_id === currentConversationId()) {
              for (const row of options?.conversationStore?.activeConversation?.queued ?? []) {
                if (row.steer_turn_id) rememberSteering(event.session_id, row);
              }
            }
            options?.conversationStore?.clearQueuedMessages?.(event.session_id, event.queued_ids);
            stream.queuedTurnId = event.turn_id;
            observeTurnStart(ownerId, stream, event.turn_id, event.thread_id, beganAt(event), recovering);
            break;

          case "queued_message_sent": {
            const target = rememberSteering(event.session_id, event.message, event.queued_id);
            const clientId = event.message.client_id;
            if (clientId) {
              // A same-turn receipt confirms delivery. A new turn can
              // still refuse a message it took from the queue.
              if (target && target === event.message.turn_id && event.message.id === event.queued_id) {
                ledger.accountedFor(event.session_id, [clientId]);
              } else {
                ledger.heldByGateway(event.session_id, [
                  { clientId, turnId: stream.replay ? undefined : event.message.turn_id ?? undefined },
                ]);
              }
            }
            options?.conversationStore?.appendRecordedMessage?.(event.message, event.session_id, event.queued_id);
            break;
          }

          case "messages_removed":
            for (const id of event.message_ids) stream.steeringTargets.delete(id);
            options?.conversationStore?.removeMessages?.(event.message_ids, event.session_id);
            break;

          case "request_recorded":
            if (event.message.client_id) {
              ledger.accountedFor(event.session_id, [event.message.client_id]);
            }
            if (event.message.client_id && stream.pendingRequest?.message.client_id === event.message.client_id) {
              stream.runningTurnId = event.message.turn_id ?? stream.runningTurnId;
            }
            adoptEndingRow(stream, event.message, event.session_id, () =>
              options?.conversationStore?.adoptRecordedRequest?.(event.message, event.session_id));
            break;

          case "message_appended":
            if (event.message.client_id) {
              ledger.accountedFor(event.session_id, [event.message.client_id]);
            }
            adoptEndingRow(stream, event.message, event.session_id, () =>
              options?.conversationStore?.appendRecordedMessage?.(event.message, event.session_id));
            break;

          case "active_helpers_updated":
            options?.conversationStore?.setActiveHelpers?.(event.session_id, event.helpers);
            break;

          case "turn_started":
            if (!event.client_id) {
              observeTurnStart(ownerId, stream, event.turn_id, event.thread_id, beganAt(event), recovering);
              break;
            }
            if (stream.recoveredTurnId === event.turn_id) {
              break;
            }
            {
              // A message sent while the previous turn ran started this one:
              // it shows as the request, as a message sent to an idle session does.
              // Do not forget the kept send yet: TurnStarted precedes admission
              // and storage, so the ledger holds it until request_recorded,
              // live reply output, or the conversation record confirms it.
              // One the gateway holds is in the transcript as it recorded it.
              const sent = ownerId ? ledger.get(ownerId, event.client_id) : undefined;
              const tracked = sent?.state === "held" ? undefined : sent;
              const isInlinePending = stream.pendingRequest?.message.client_id === event.client_id;
              if (tracked && !isInlinePending) {
                demoteUnansweredRequest(ownerId, stream);
                const message = {
                  ...(tracked.attachments?.length ? { attachments: tracked.attachments } : {}),
                  ...(tracked.retry_of ? { retry_of: tracked.retry_of } : {}),
                  client_id: tracked.client_id,
                  content: tracked.content,
                  timestamp: tracked.timestamp,
                  thread_id: event.thread_id,
                };
                stream.pendingRequest = { message };
                stream.threadId = tracked.thread_id;
                stream.turnErrorStore.set(null);
                stream.activeTurnGeneration += 1;
                options?.conversationStore?.appendOptimisticUserMessage(message, ownerId);
              }
            }
            if (stream.pendingRequest && stream.pendingRequest.message.client_id !== event.client_id) {
              // During a replay, the gateway authoritatively names the turn that
              // is running now: demote any unacknowledged local pending request
              // to waiting sends instead of dropping it so a refusal or record
              // check still accounts for it.
              if (stream.replay?.turnId === event.turn_id) {
                demoteUnansweredRequest(ownerId, stream);
              } else {
                break;
              }
            }
            stream.recoveredTurnId = undefined;
            if (stream.runningTurnId !== event.turn_id) {
              clearLiveOutput(stream);
              stream.turnStartedAtStore.set(beganAt(event));
              if (!stream.pendingRequest) stream.activeTurnGeneration += 1;
            }
            // If the first detail read failed, the acknowledgement of our
            // own send on Main also identifies the root. An unrelated turn
            // or replay cannot establish which thread is Main.
            if (ownerId && stream.pendingRequest && stream.threadId === null) {
              options?.conversationStore?.identifyRoot?.(ownerId, event.thread_id);
            }
            stream.runningTurnId = event.turn_id;
            stream.threadId = event.thread_id;
            setStreamActive(ownerId, stream, true);
            break;

          case "context_assembled":
            if (!stream.runningTurnId && ownsTurn(stream, event.turn_id)) {
              stream.runningTurnId = event.turn_id;
            }
            break;
          case "output_schema_retry":
            // The model answers again from the start, so the text drawn so far is
            // no part of the reply being written. What the turn thought and did
            // stands. Each passage is emptied in its place, where it is not drawn
            // but still parts the reasoning before it from the reasoning after.
            writeOutput(stream, (parts) =>
              parts.map((part) => (part.type === "text" ? { ...part, text: "" } : part)));
            break;

          case "delegation_started":
          case "delegation_completed":
            // Diagnostic event carrying the context assembly report for this turn.
            // No action required in the streaming store — display is handled
            // separately. The case is listed explicitly to avoid a fall-through
            // and to make the handler exhaustive for future extensions.
            break;

          default:
            // Forward-compatible: ignore gateway events this store does not
            // understand yet rather than pretending they were impossible.
            break;
        }
      } finally {
        eventHandled();
      }
    },

    awaitQuestionReplay(conversationId: string): void {
      const stream = streams.get(conversationId);
      if (!stream) return;
      stream.steering.current = null;
      stream.pendingApprovalsStore.set([]);
    },

    endDeletedConversation(conversationId: string): void {
      const stream = streams.get(conversationId);
      if (!stream) return;
      finishStream(conversationId, stream);
      stream.pendingApprovalsStore.set([]);
      stream.steeringTargets.clear();
      stream.turnErrorStore.set(null);
    },

    clearConnectionError(conversationId: string): void {
      const stream = streams.get(conversationId);
      if (stream && get(stream.turnErrorStore)?.code === "already_connected") {
        stream.turnErrorStore.set(null);
      }
    },

    clearShutdownError(conversationId: string): void {
      const stream = streams.get(conversationId);
      if (stream && get(stream.turnErrorStore)?.code === "gateway_shutdown") {
        stream.turnErrorStore.set(null);
      }
    },

    recordedTurnEnding(conversationId) {
      const stream = streams.get(conversationId);
      const request = stream?.pendingRequest;
      const runningTurnId = stream?.runningTurnId;
      const approvalTurnId = stream && !request ? get(stream.pendingApprovalsStore).find(isTurnQuestion)?.turn_id : undefined;
      return (messages, turnId) => {
        const id = turnId ?? runningTurnId ?? recordedRequestFor(request, messages)?.turn_id ?? approvalTurnId;
        return !!stream && !!id && recordShowsEnded(stream, id, messages);
      };
    },

    reconcileAfterReconnect(
      recoveredTurnGeneration: number,
      conversationId = currentConversationId(),
      recoveredMessages = options?.conversationStore?.activeConversation?.messages,
      queued = options?.conversationStore?.activeConversation?.queued,
      reportMissingRequest = true,
      onTheWay?: OnTheWay,
    ): void {
      const stream = streams.get(conversationId);
      if (!stream || stream.activeTurnGeneration !== recoveredTurnGeneration || !recoveredMessages) return;
      if (conversationId) takeInRecord(conversationId, recoveredMessages, queued);
      const approvals = get(stream.pendingApprovalsStore);
      const hadTurnQuestion = approvals.some(isTurnQuestion);
      if (!get(stream.isStreamingStore) && !hadTurnQuestion) return;

      const latest = recoveredMessages.at(-1);
      const request = stream.pendingRequest;
      const isQueued = request && queued?.some((input) => input.client_id === request.message.client_id);
      const recordedRequest = isQueued ? undefined : recordedRequestFor(request, recoveredMessages);
      const turnId = stream.runningTurnId ?? recordedRequest?.turn_id ??
        (!request ? approvals.find(isTurnQuestion)?.turn_id : undefined);
      stream.pendingApprovalsStore.set(approvals.filter((approval) =>
        !isTurnQuestion(approval) || !recoveredMessages.some((row) =>
          row.turn_id === approval.turn_id && isTerminal(row)),
      ));
      if (turnId) stream.runningTurnId = turnId;
      const terminal = turnId
        ? recordShowsEnded(stream, turnId, recoveredMessages)
        : !request && latest && isTerminal(latest) && (latest.role === "assistant" || latest.origin === "platform");
      if (terminal || isQueued) {
        if (terminal && turnId) stream.recoveredTurnId = turnId;
        if (terminal && get(stream.turnErrorStore)?.code === "gateway_shutdown") {
          stream.turnErrorStore.set(null);
        }
        finishStream(conversationId, stream);
        return;
      }
      if (request && !recordedRequest) {
        const sent = conversationId ? unrecordedRequest(conversationId, stream) : undefined;
        const unconfirmed = !turnId && reportMissingRequest &&
          !onTheWay?.processing && !runningStates.has(latest?.turn_state ?? "") && !(sent && ledger.stillComing(sent, onTheWay));
        const visibleMessages = options?.conversationStore?.activeConversation?.messages ?? [];
        if (unconfirmed) {
          // It did not arrive, so it is no part of the conversation: it
          // stands below it as a message to send again or clear.
          if (conversationId) {
            options?.conversationStore?.discardOptimisticRequest?.(request.message.client_id, conversationId);
            ledger.markUnconfirmed(conversationId, new Set([request.message.client_id]), UNCONFIRMED_SEND, REFUSED_WHILE_HELD);
          }
          finishStream(conversationId, stream);
        } else if (!visibleMessages.some((row) => row.client_id === request.message.client_id)) {
          options?.conversationStore?.appendOptimisticUserMessage(request.message, conversationId);
        }
      } else if (hadTurnQuestion && !get(stream.pendingApprovalsStore).some(isTurnQuestion)) {
        finishStream(conversationId, stream);
      }
    },

    reconcileWaitingSends(conversationId, threadId, messages, queued, checkMissing, onTheWay): boolean {
      const stream = streams.get(conversationId);
      const recorded = takeInRecord(conversationId, messages, queued, checkMissing?.asOf);
      if (!stream) return false;
      // A message the gateway has not yet answered for is still the
      // person's latest word on its thread: a record read without it, as
      // when they come back to the conversation, shows it again.
      const request = stream.pendingRequest;
      if (request && !request.queued && !stream.runningTurnId && stream.threadId === threadId &&
          !recorded.has(request.message.client_id)) {
        options?.conversationStore?.appendOptimisticUserMessage(request.message, conversationId);
      }
      if (!checkMissing?.size) return false;
      // Another page's frame can be arriving before the gateway has
      // queued it. Look again without calling that frame missing here.
      const arriving = onTheWay?.arriving?.some((id) => checkMissing.has(id) && !recorded.has(id)) ?? false;
      const missing = ledger.snapshotFor(conversationId).filter((send) =>
        send.thread_id === threadId &&
        checkMissing.has(send.client_id) &&
        !recorded.has(send.client_id) &&
        // The message that began the turn here is settled with that turn.
        (request?.queued || send.client_id !== request?.message.client_id));
      // A running thread can still take a missing send or lose a
      // provisional row to a veto. Its ending and the session update
      // can both pass before this page connects.
      if (onTheWay?.processing || runningStates.has(messages.at(-1)?.turn_state ?? "")) {
        return arriving || missing.length > 0 || messages.some((row) =>
          row.turn_id && row.client_id && checkMissing.has(row.client_id) && runningStates.has(row.turn_state ?? ""));
      }
      const lost = missing.filter((send) => !ledger.stillComing(send, onTheWay)).map((send) => send.client_id);
      ledger.markUnconfirmed(
        conversationId, Object.assign(new Set(lost), { asOf: checkMissing.asOf }), UNCONFIRMED_SEND, REFUSED_WHILE_HELD,
      );
      return arriving || lost.length < missing.length;
    },

    takeRefusedSend(conversationId, clientId, receive) {
      return ledger.takenByPerson(conversationId, clientId, receive);
    },

    clearUnconfirmedSend(clientId) {
      const conversationId = currentConversationId();
      if (!conversationId) return false;
      const threadId = options?.conversationStore?.activeThreadId ?? null;
      const send = ledger.get(conversationId, clientId);
      if (!send || send.state !== "unconfirmed" || send.thread_id !== threadId) return false;
      return ledger.takenByPerson(conversationId, clientId);
    },

    messagesWritten(conversationId, clientIds): void {
      ledger.markWritten(conversationId, clientIds);
    },

    takeUpKeptSends(kept, readAt, sender): WaitingSend[] {
      for (const send of kept) streamStateFor(send.conversation_id);
      const waiting = ledger.takeUp(kept, NOT_SENT_AFTER_RELOAD, readAt, sender);
      // A queue announcement or transcript read can precede the
      // browser's storage notification. Keep that evidence even if
      // the next read comes after the plugin has removed the row.
      const active = options?.conversationStore?.activeConversation;
      if (sender === "open" && active?.id) {
        const ids = new Set(kept.filter((send) => send.conversation_id === active.id &&
          (send.state === "waiting" || send.state === "written")).map((send) => send.client_id));
        if (ids.size) takeInRecord(
          active.id,
          active.messages.filter((row) => row.id && row.client_id && ids.has(row.client_id)),
          active.queued?.filter((row) => row.client_id && ids.has(row.client_id)),
        );
      }
      return waiting;
    },

    refusedElsewhere(kept, reason, readAt): void {
      streamStateFor(kept.conversation_id);
      ledger.refusedElsewhere(kept, reason, readAt);
    },

    get keptSendChanges(): number {
      return ledger.changes;
    },

    hasKeptSend(conversationId, clientId): boolean {
      return ledger.get(conversationId, clientId) !== undefined;
    },

    connectionReplaced(conversationId, written): void {
      const stream = streams.get(conversationId);
      if (stream) stream.steering.current = null;
      ledger.connectionLost(conversationId, written);
    },

    syncKeptSendFromStorage(clientId, read): Promise<boolean> {
      return ledger.syncFromStorage(clientId, read);
    },

    forgetSends(conversationId, rescue) {
      return ledger.conversationDeleted(conversationId, rescue);
    },

    adriftSends(conversationId) {
      return ledger.adrift(conversationId);
    },

    sendsLookedFor(conversationId, threadId) {
      return ledger.lookedFor(conversationId, threadId);
    },

    requestStillComing(conversationId, onTheWay): boolean {
      const stream = streams.get(conversationId);
      if (!stream || stream.runningTurnId) return false;
      const sent = unrecordedRequest(conversationId, stream);
      return sent !== undefined && (Boolean(onTheWay.processing) || ledger.stillComing(sent, onTheWay));
    },

    keptConversationIds() {
      return ledger.conversationIds();
    },

    ensureConversation: async () => currentConversationId(),

    startTurn(
      prompt: TurnPrompt,
      selectedModelId?: string | null,
      _agentId?: string | null,
      _effort?: Effort | null,
      attachments?: MessageAttachment[],
      source?: SendSource,
    ): void | Promise<string | null> {
      return sendMessageIn(
        currentConversationId(), options?.conversationStore?.activeThreadId ?? null,
        prompt, selectedModelId, attachments, source,
      );
    },

    sendTo(conversationId, prompt, selectedModelId, attachments, source) {
      return sendMessageIn(conversationId, null, prompt, selectedModelId, attachments, source);
    },

    async cancelTurn(): Promise<void> {
      const conversationId = currentConversationId();
      if (!conversationId) return;
      const stream = streams.get(conversationId);
      if (stream?.saving.current.size) stream.saving.current = new Set();
      // The gateway knows nothing of a message still waiting for its
      // connection, and there may be no turn beside it for the gateway to
      // stop: the turn it was sent behind can end while nothing is connected.
      options?.connectionStore?.takeBackMessages?.(conversationId, NOT_SENT_STOPPED);
      // Helpers can be at work with no reply running, and Stop ends them too.
      const helpersAtWork = Boolean(options?.conversationStore?.activeConversation?.active_helpers?.length);
      if (!stream?.isStreamingState.current && !hasProcessingRequest(conversationId) && !helpersAtWork) return;
      // The reply already has its Stop: this one was for what was sent since.
      if (stream?.stopRequestedState.current) return;
      const generation = stream?.activeTurnGeneration;
      await (options?.stopTurn ?? stopConversationTurn)(conversationId);
      // The ending and the next queued turn can both arrive before the HTTP response.
      if (stream?.isStreamingState.current && stream.activeTurnGeneration === generation) {
        stream.stopRequestedStore.set(true);
      }
    },
  };
}

// ---------------------------------------------------------------------------
// Conversation auto-create wrapper
// ---------------------------------------------------------------------------

export type ConversationCreation =
  | { status: "created"; id: string }
  /** Made, though the person has gone elsewhere since and it is not in view. */
  | { status: "left"; id: string }
  | { status: "failed" }
  | { status: "superseded" };

export interface ConversationAutoCreateOptions {
  activeConversationId(): string | null;
  /** Create and connect to a conversation while its composer is still in view. */
  createConversation(selectedModelId?: string | null, agentId?: string | null, effort?: Effort | null): Promise<ConversationCreation>;
  /**
   * No session could be made for a message. It has not gone, and is still
   * in the message box of a session not yet begun, wherever the person is.
   */
  messageLeftUnsent?(): void;
}

// Wraps a streaming store so the composer works in a topic with no
// conversation yet: startTurn transparently creates one, connects, then
// dispatches. Every other member delegates to the wrapped store.
export function withConversationAutoCreate(
  base: StreamingStore,
  options: ConversationAutoCreateOptions,
): StreamingStore {
  // True while a conversation is being created for a pending turn. Folded
  // into isStreaming so the composer's in-flight guard also covers the
  // creation window (no second send, draft preserved).
  const isCreatingStore = writable(false);
  const isCreatingState = fromStore(isCreatingStore);

  let creating: Promise<ConversationCreation> | null = null;
  // Stop was pressed on a message whose session was still being made, after
  // the person had left it: the message stays unsent, in the box it is in.
  let stoppedBeforeMade = false;
  function createConversation(
    selectedModelId?: string | null,
    agentId?: string | null,
    effort?: Effort | null,
  ): Promise<ConversationCreation> {
    if (!creating) {
      stoppedBeforeMade = false;
      isCreatingStore.set(true);
      creating = options.createConversation(selectedModelId, agentId, effort)
        .catch((): ConversationCreation => ({ status: "failed" }))
        .finally(() => {
          creating = null;
          isCreatingStore.set(false);
        });
    }
    return creating;
  }

  return {
    async ensureConversation(selectedModelId, agentId, effort) {
      const active = options.activeConversationId();
      if (active !== null) return active;
      const creation = await createConversation(selectedModelId, agentId, effort);
      return creation.status === "created" && options.activeConversationId() === creation.id
        ? creation.id
        : null;
    },
    get isStreaming(): boolean {
      return isCreatingState.current || base.isStreaming;
    },
    streamFor(conversationId): ConversationStreamState {
      const stream = base.streamFor?.(conversationId) ?? {
        threadId: null,
        isStreaming: base.isStreaming,
        stopRequested: false,
        activeTurnGeneration: base.activeTurnGeneration,
        parts: base.parts,
        streamedContent: base.streamedContent,
        turnError: base.turnError,
        turnStartedAt: base.turnStartedAt,
        activeToolCalls: base.activeToolCalls,
        providerRetry: base.providerRetry,
        pendingApproval: base.pendingApproval,
        turnAwaitingAnswer: base.turnAwaitingAnswer,
        waitingSends: [],
        refusedSends: [],
        awaitingConnection: new Set<string>(),
        unansweredRequest: null,
      };
      if (!isCreatingState.current || conversationId !== null) return stream;
      return { ...stream, isStreaming: true };
    },
    get activeTurnGeneration(): number {
      return base.activeTurnGeneration;
    },
    get parts(): readonly MessagePart[] {
      return base.parts;
    },
    get streamedContent(): string {
      return base.streamedContent;
    },
    get turnError(): TurnError | null {
      return base.turnError;
    },
    get turnStartedAt(): string | null {
      return base.turnStartedAt;
    },
    get activeToolCalls(): ToolCallView[] {
      return base.activeToolCalls;
    },
    get providerRetry(): ProviderRetryState | null {
      return base.providerRetry;
    },
    get pendingApproval(): PendingApproval | null {
      return base.pendingApproval;
    },
    get turnAwaitingAnswer(): boolean {
      return base.turnAwaitingAnswer;
    },
    handleServerEvent: (event, conversationId) => base.handleServerEvent(event, conversationId),
    awaitQuestionReplay: (conversationId) => base.awaitQuestionReplay(conversationId),
    clearConnectionError: (conversationId) => base.clearConnectionError(conversationId),
    clearShutdownError: (conversationId) => base.clearShutdownError?.(conversationId),
    reconcileAfterReconnect: (turnGeneration, conversationId, recoveredMessages, queued, reportMissingRequest, onTheWay) =>
      base.reconcileAfterReconnect(
        turnGeneration, conversationId, recoveredMessages, queued, reportMissingRequest, onTheWay,
      ),
    async cancelTurn() {
      // Stop acts on the conversation in front of the person, whatever is
      // being created elsewhere. With none in front of them, the message
      // whose conversation is still being created is sent the moment there
      // is one, ahead of this, and is taken back from there.
      if (creating && options.activeConversationId() === null) {
        stoppedBeforeMade = true;
        const creation = await creating;
        if (creation.status !== "created" || options.activeConversationId() !== creation.id) return;
      }
      await base.cancelTurn();
    },
    reconcileWaitingSends: (conversationId, threadId, messages, queued, checkMissing, onTheWay) =>
      base.reconcileWaitingSends?.(conversationId, threadId, messages, queued, checkMissing, onTheWay) ?? false,
    takeRefusedSend: (conversationId, clientId, receive) => base.takeRefusedSend?.(conversationId, clientId, receive) ?? false,
    clearUnconfirmedSend: (clientId) => base.clearUnconfirmedSend?.(clientId) ?? false,

    startTurn(
      prompt: TurnPrompt,
      selectedModelId?: string | null,
      agentId?: string | null,
      effort?: Effort | null,
      attachments?: MessageAttachment[],
      source?: SendSource,
    ): void | Promise<string | null> {
      // With no conversation in scope, resolves with the session created for
      // the message, or null when none could be.
      if (options.activeConversationId() !== null) {
        return base.startTurn(prompt, selectedModelId, undefined, undefined, attachments, source);
      }
      if (get(isCreatingStore)) return Promise.resolve(null);

      return (async () => {
        const creation = await createConversation(selectedModelId, agentId, effort);
        if (creation.status === "created" && options.activeConversationId() === creation.id) {
          await base.startTurn(prompt, selectedModelId, undefined, undefined, attachments, source);
          return creation.id;
        }
        if (creation.status === "created" || creation.status === "left") {
          // The person went elsewhere while the session was being made.
          // Send was pressed in that session, so the message goes there,
          // and no session comes into view for it.
          if (!stoppedBeforeMade) await base.sendTo?.(creation.id, prompt, selectedModelId, attachments, source);
          return null;
        }
        // No session was made. The message is still in the box of a session
        // not yet begun, and is spoken of there, never in a session the
        // person has opened since.
        options.messageLeftUnsent?.();
        if (options.activeConversationId() !== null) return null;
        const imageCount = attachments?.length ?? 0;
        const content = typeof prompt === "string" ? prompt : prompt.content;
        const unsent = [content, imageCount ? `${imageCount} image${imageCount === 1 ? "" : "s"}` : ""].filter(Boolean).join(" · ");
        base.handleServerEvent({
          type: "error",
          code: "conversation_create_failed",
          message: `Could not create a conversation, so this was not sent: ${unsent}`,
        });
        return null;
      })();
    },
  };
}
