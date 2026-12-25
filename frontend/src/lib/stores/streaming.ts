// Streaming store — owns the current turn's streaming state.
//
// Builds the running turn's output from its frames in the order they arrive
// (a passage of text, the calls that followed it, the next passage), tracks
// whether the agent is generating, and controls the send/stop toggle state.
// A socket that attaches while a turn runs is sent that turn again from its
// start. Build that replay separately and publish it when complete.

import { derived, fromStore, get, writable, type Writable } from "svelte/store";

import { randomUuid } from "../random-uuid";
import type { AnswerScope } from "../protocol/AnswerScope";
import type { Effort } from "../protocol/Effort";
import type { MessageView as RecordedMessage } from "../protocol/MessageView";
import type { MessageAttachment } from "../protocol/MessageAttachment";
import type { QuestionSubject } from "../protocol/QuestionSubject";
import { stopConversationTurn } from "../api/conversations";
import {
  appendText, callsOf, endCall, hasReplyOutput, startCall, textOf, withCalls, type MessagePart, type RunEntry,
} from "../message-parts";
import type { ConversationDetail, MessageView, ServerEvent, ToolCallView, TurnPrompt } from "../types";
import type { ConversationStore } from "./conversations";

// Approval state surfaced for the ApprovalCard / MessageInput swap.
// Fields match the `approval_required` server event so the UI can render
// without an extra fetch.
export interface PendingApproval {
  approval_id: string;
  /** The turn waiting for the answer; null where no turn waits: a control
   *  acting on a finished reply asked, or the question belongs to the
   *  conversation and starts the work again once it is allowed. */
  turn_id: string | null;
  agent_id: string;
  /** What the person is asked to allow. */
  subject: QuestionSubject;
  /** The scopes an allowing answer may be given; the card offers these. */
  offered: AnswerScope[];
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

/** The question the page shows, which is the one an answer typed or spoken in
 *  the conversation is given to: the gateway takes one a turn waits on before
 *  any the conversation keeps, and the first asked of either. */
function nextToAnswer(waiting: PendingApproval[]): PendingApproval | null {
  return waiting.find(isTurnQuestion) ?? waiting[0] ?? null;
}

/** A message sent while a turn runs, kept in view until the gateway says it
 *  holds it for the next turn or runs it. */
export interface WaitingSend {
  readonly client_id: string;
  readonly content: string;
  readonly attachments?: MessageAttachment[];
  /** The thread it was sent on; null is the root thread. */
  readonly thread_id: string | null;
  readonly timestamp: string;
  /** Why the page cannot tell that the gateway received it, once it cannot. */
  readonly unconfirmed?: string;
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
  readonly timestamp: string;
  /**
   * `waiting`: not yet written to a connection. `written`: written to
   * one, with no word from the gateway since. `returned`: given back to
   * the person, for `reason`.
   */
  readonly state: "waiting" | "written" | "returned";
  readonly reason?: string;
}

/** Whether `value`, as read back from the browser, is a kept send. */
export function isKeptSend(value: unknown): value is KeptSend {
  if (typeof value !== "object" || value === null) return false;
  const send = value as Record<string, unknown>;
  return typeof send.client_id === "string" && typeof send.conversation_id === "string" &&
    (send.thread_id === null || typeof send.thread_id === "string") &&
    typeof send.content === "string" && typeof send.timestamp === "string" &&
    (send.attachments === undefined || Array.isArray(send.attachments)) &&
    (send.state === "waiting" || send.state === "written" || send.state === "returned") &&
    (send.reason === undefined || typeof send.reason === "string");
}

/** Where a message that did not go waits for the person. */
export interface GivenBack {
  readonly conversationId: string;
  /** The thread it was sent on; null is the root thread. */
  readonly threadId: string | null;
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
}

/** Live turn state for one conversation. The conversation id is deliberately
 * outside this projection so callers can select the state for the surface
 * they are rendering. */
export interface ConversationStreamState {
  readonly turnId?: string | null;
  /** Destination of the live reply; null denotes the root thread. */
  readonly threadId: string | null;
  readonly compacting?: boolean;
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
  readonly turnError: { code: string; message: string } | null;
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
  readonly turnError: { code: string; message: string } | null;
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
  reconcileAfterReconnect(
    recoveredTurnGeneration: number,
    conversationId?: string | null,
    recoveredMessages?: MessageView[],
    queued?: ConversationDetail["queued"],
    reportMissingRequest?: boolean,
  ): void;
  startTurn(
    prompt: TurnPrompt,
    selectedModelId?: string | null,
    agentId?: string | null,
    effort?: Effort | null,
    attachments?: MessageAttachment[],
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
   * pending before the read are marked unconfirmed.
   */
  reconcileWaitingSends?(
    conversationId: string,
    threadId: string | null,
    messages: MessageView[],
    queued: ConversationDetail["queued"],
    checkMissing?: ReadonlySet<string>,
  ): void;
  clearUnconfirmedSend?(clientId: string): boolean;
  takeRefusedSend?(conversationId: string, clientId: string): void;
}

const UNCONFIRMED_SEND =
  "This message did not arrive: Swage has no record of it.";

const NOT_SENT_PAGE_CLOSED =
  "Your message was not sent, because the page was closed or reloaded before it could be. Send it again.";

const NOT_SENT_STOPPED = "Your message was not sent, because you pressed Stop.";

// Cancellation records the stop decision without asserting completed effects.
const CANCELLED_TOOL_RESULT = "tool call was cancelled when its turn was stopped";

// The frames at which a replayed turn's output is all there is of it so far.
const endsReplay: ReadonlySet<ServerEvent["type"]> = new Set([
  "turn_replay_ended", "turn_complete", "turn_failed", "turn_interrupted", "cancelled",
  "output_schema_failed", "error",
]);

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
    ): boolean | void;
    takeBackMessages?(conversationId: string, reason: string): void;
    setStreamActive?(conversationId: string, active: boolean): void;
    setAwaitingAnswer?(conversationId: string, awaiting: boolean): void;
  };
  /** Where a sent message is kept until it is answered for or back in the draft. */
  keptSends?: {
    put(send: KeptSend): void;
    remove(clientId: string): void;
  };
}

// ---------------------------------------------------------------------------
// Factory
// ---------------------------------------------------------------------------

export function createStreamingStore(
  options?: StreamingStoreOptions,
): StreamingStore & {
  streamFor(conversationId: string | null): ConversationStreamState;
  recordedTurnEnding(conversationId: string): (messages: MessageView[], turnId?: string) => boolean;
  handleServerEvent(event: ServerEvent, conversationId?: string, recovering?: boolean): void;
  reconcileWaitingSends: NonNullable<StreamingStore["reconcileWaitingSends"]>;
  /**
   * The conversation was deleted: nothing runs in it and nothing is asked
   * in it any more. Messages sent to it that the gateway never accounted
   * for stay as they were recorded here.
   */
  endDeletedConversation(conversationId: string): void;
  /** The messages named were written to the conversation's connection. */
  messagesWritten(conversationId: string, clientIds: readonly string[]): void;
  /**
   * Take up the sends this browser kept from an earlier visit to the page.
   * One that had not gone is given back with the reason. One that had been
   * written waits, and is returned so that the next read of its thread's
   * record can say whether it arrived.
   */
  takeUpKeptSends(kept: readonly KeptSend[]): WaitingSend[];
  /**
   * The conversation is gone, and what was sent there with it: none of it
   * waits, is offered back or is kept in the browser from here on.
   */
  forgetSends(conversationId: string): void;
  /**
   * Each conversation holding a message that did not go, which waits there
   * for the person to send again, put back in their draft or clear.
   */
  readonly givenBackIn: readonly GivenBack[];
} {
  interface InternalStreamState {
    isStreamingStore: Writable<boolean>;
    preparingToolsStore: Writable<ToolPreview[]>;
    preparingToolsState: { current: ToolPreview[] };
    compactingStore: Writable<boolean>;
    compactingState: { current: boolean };
    stopRequestedStore: Writable<boolean>;
    stopRequestedState: { current: boolean };
    /** The running turn's output, in the order it arrived. */
    partsStore: Writable<MessagePart[]>;
    turnErrorStore: Writable<{ code: string; message: string } | null>;
    turnStartedAtStore: Writable<string | null>;
    providerRetryStore: Writable<ProviderRetryState | null>;
    /** Every question waiting in the conversation, oldest first: a turn's,
     *  and any number of reply actions' running beside it. */
    pendingApprovalsStore: Writable<PendingApproval[]>;
    waitingSendsStore: Writable<WaitingSend[]>;
    waitingSendsState: { current: WaitingSend[] };
    refusedSendsStore: Writable<RefusedSend[]>;
    refusedSendsState: { current: RefusedSend[] };
    awaitingConnectionStore: Writable<ReadonlySet<string>>;
    awaitingConnectionState: { current: ReadonlySet<string> };
    isStreamingState: { current: boolean };
    partsState: { current: MessagePart[] };
    turnErrorState: { current: { code: string; message: string } | null };
    turnStartedAtState: { current: string | null };
    providerRetryState: { current: ProviderRetryState | null };
    pendingApprovalState: { current: PendingApproval | null };
    turnAwaitingAnswerState: { current: boolean };
    activeTurnGeneration: number;
    /** The running turn, once an event has named it. */
    runningTurnId: string | null;
    /** A turn whose record was read before the socket delivered its ending. */
    recoveredTurnId?: string;
    /**
     * The running turn's output while the gateway sends that turn again from
     * its start: built here, beside what is drawn, and drawn in its place
     * once it is whole. Null outside a replay.
     */
    replay: { turnId: string; parts: MessagePart[]; preparingTools?: ToolPreview[] } | null;
    pendingRequest?: {
      message: Parameters<ConversationStore["appendOptimisticUserMessage"]>[0] & { client_id: string };
      queued?: boolean;
    };
    /** The thread the running turn was sent on; null is the root thread. */
    threadId: string | null;
  }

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

  function createStreamState(): InternalStreamState {
    const turnIdStore = writable<string | null>(null);
    const turnIdState = fromStore(turnIdStore);
    const threadIdStore = writable<string | null>(null);
    const threadIdState = fromStore(threadIdStore);
    const isStreamingStore = writable(false);
    const compactingStore = writable(false);
    const preparingToolsStore = writable<ToolPreview[]>([]);
    const stopRequestedStore = writable(false);
    const partsStore = writable<MessagePart[]>([]);
    const turnErrorStore = writable<{ code: string; message: string } | null>(null);
    const turnStartedAtStore = writable<string | null>(null);
    const providerRetryStore = writable<ProviderRetryState | null>(null);
    const pendingApprovalsStore = writable<PendingApproval[]>([]);
    const waitingSendsStore = writable<WaitingSend[]>([]);
    const refusedSendsStore = writable<RefusedSend[]>([]);
    const awaitingConnectionStore = writable<ReadonlySet<string>>(new Set());
    return {
      isStreamingStore,
      compactingStore,
      preparingToolsStore,
      preparingToolsState: fromStore(preparingToolsStore),
      compactingState: fromStore(compactingStore),
      stopRequestedStore,
      stopRequestedState: fromStore(stopRequestedStore),
      partsStore,
      turnErrorStore,
      turnStartedAtStore,
      providerRetryStore,
      pendingApprovalsStore,
      waitingSendsStore,
      waitingSendsState: fromStore(waitingSendsStore),
      refusedSendsStore,
      refusedSendsState: fromStore(refusedSendsStore),
      awaitingConnectionStore,
      awaitingConnectionState: fromStore(awaitingConnectionStore),
      isStreamingState: fromStore(isStreamingStore),
      partsState: fromStore(partsStore),
      turnErrorState: fromStore(turnErrorStore),
      turnStartedAtState: fromStore(turnStartedAtStore),
      providerRetryState: fromStore(providerRetryStore),
      pendingApprovalState: fromStore(derived(pendingApprovalsStore, nextToAnswer)),
      turnAwaitingAnswerState: fromStore(derived(pendingApprovalsStore, (waiting) => waiting.some(isTurnQuestion))),
      activeTurnGeneration: 0,
      get runningTurnId() { return turnIdState.current; },
      set runningTurnId(value: string | null) { turnIdStore.set(value); },
      replay: null,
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
    const created = createStreamState();
    streams.set(conversationId, created);
    if (conversationId) {
      // The conversation keeps its connection while a message sent to it
      // has no word from the gateway, wherever the person has gone since.
      let unanswered = false;
      created.waitingSendsStore.subscribe((waiting) => {
        const awaiting = waiting.some((send) => !send.unconfirmed);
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
      const waiting = streams.get(conversationId)?.waitingSendsStore;
      const awaiting = waiting ? get(waiting).some((send) => !send.unconfirmed) : false;
      options?.connectionStore?.setAwaitingAnswer?.(conversationId, awaiting);
    }
    answeredWhileHandling.clear();
  }

  function setAwaitingConnection(stream: InternalStreamState, clientId: string, awaiting: boolean): void {
    if (get(stream.awaitingConnectionStore).has(clientId) === awaiting) return;
    stream.awaitingConnectionStore.update((waiting) => {
      const updated = new Set(waiting);
      if (awaiting) updated.add(clientId);
      else updated.delete(clientId);
      return updated;
    });
  }

  // The conversations holding a message that did not go and is the
  // person's to send again, put back in the draft or clear.
  const givenBackInStore = writable<readonly GivenBack[]>([]);
  const givenBackInState = fromStore(givenBackInStore);

  // What the browser keeps of each conversation's sends, by client id, as
  // it was last written there.
  const keptSends = new Map<string, Map<string, string>>();
  // The conversations that are gone, whose sends are kept no longer.
  const goneConversations = new Set<string>();

  // Keeps each message the gateway has not answered for, and each one given
  // back and not yet in the draft; forgets the rest. Worked out from the
  // stream as it stands, after anything that may have changed it.
  function keepSends(conversationId: string | null): void {
    const stream = conversationId ? streams.get(conversationId) : undefined;
    if (!conversationId || !stream || goneConversations.has(conversationId)) return;
    const givenBack = get(stream.refusedSendsStore)[0] ??
      get(stream.waitingSendsStore).find((send) => send.unconfirmed);
    const standing = get(givenBackInStore).find((place) => place.conversationId === conversationId);
    if (givenBack ? standing?.threadId !== givenBack.thread_id : standing) {
      givenBackInStore.update((places) => [
        ...places.filter((place) => place !== standing),
        ...(givenBack ? [{ conversationId, threadId: givenBack.thread_id }] : []),
      ]);
    }
    const keeper = options?.keptSends;
    if (!keeper) return;
    const awaitingConnection = get(stream.awaitingConnectionStore);
    const open: KeptSend[] = [];
    const request = stream.pendingRequest;
    if (request && !request.queued && !stream.runningTurnId) {
      open.push({
        client_id: request.message.client_id,
        conversation_id: conversationId,
        thread_id: stream.threadId,
        content: request.message.content,
        ...(request.message.attachments?.length ? { attachments: request.message.attachments } : {}),
        timestamp: request.message.timestamp,
        state: awaitingConnection.has(request.message.client_id) ? "waiting" : "written",
      });
    }
    for (const send of get(stream.waitingSendsStore)) {
      open.push({
        client_id: send.client_id,
        conversation_id: conversationId,
        thread_id: send.thread_id,
        content: send.content,
        ...(send.attachments?.length ? { attachments: send.attachments } : {}),
        timestamp: send.timestamp,
        state: awaitingConnection.has(send.client_id) ? "waiting" : "written",
      });
    }
    for (const send of get(stream.refusedSendsStore)) {
      open.push({
        client_id: send.client_id,
        conversation_id: conversationId,
        thread_id: send.thread_id,
        content: send.content,
        ...(send.attachments?.length ? { attachments: send.attachments } : {}),
        timestamp: send.timestamp,
        state: "returned",
        reason: send.reason,
      });
    }
    const before = keptSends.get(conversationId) ?? new Map<string, string>();
    const now = new Map<string, string>();
    for (const send of open) {
      const standing = `${send.state}\n${send.reason ?? ""}`;
      now.set(send.client_id, standing);
      if (before.get(send.client_id) !== standing) keeper.put(send);
    }
    for (const clientId of before.keys()) {
      if (!now.has(clientId)) keeper.remove(clientId);
    }
    keptSends.set(conversationId, now);
  }

  function currentConversationId(): string | null {
    return options?.conversationStore?.activeConversation?.id ?? null;
  }

  const runningStates = new Set(["pending", "processing", "delegating", "awaiting_approval"]);

  function hasProcessingRequest(conversationId: string | null): boolean {
    const conversation = options?.conversationStore?.activeConversation;
    if (!conversationId || conversation?.id !== conversationId) return false;
    const latest = conversation.messages.at(-1);
    return runningStates.has(latest?.turn_state ?? "");
  }

  function currentStreamState(): InternalStreamState | undefined {
    return streams.get(currentConversationId());
  }

  function streamView(stream: InternalStreamState | undefined, conversationId: string | null = currentConversationId()): ConversationStreamState {
    if (!stream) return emptyStream;
    return {
      get turnId() { return stream.runningTurnId; },
      get threadId() { return stream.threadId; },
      get preparingTools() { return stream.preparingToolsState.current; },
      watchToolArguments(active) {
        if (conversationId) options?.connectionStore?.watchToolArguments?.(conversationId, active);
      },
      get compacting() { return stream.compactingState.current; },
      get isStreaming() { return stream.isStreamingState.current || hasProcessingRequest(conversationId); },
      get stopRequested() { return stream.stopRequestedState.current; },
      get activeTurnGeneration() { return stream.activeTurnGeneration; },
      get parts() { return stream.partsState.current; },
      get streamedContent() { return textOf(stream.partsState.current); },
      get turnError() { return stream.turnErrorState.current; },
      get turnStartedAt() { return stream.turnStartedAtState.current; },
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

  /** The gateway accounted for a waiting send: it no longer waits here. */
  function takeWaitingSend(stream: InternalStreamState, clientId: string | null | undefined): WaitingSend | undefined {
    if (!clientId) return;
    const taken = get(stream.waitingSendsStore).find((send) => send.client_id === clientId);
    if (taken) stream.waitingSendsStore.update((waiting) => waiting.filter((send) => send !== taken));
    return taken;
  }

  function setStreamActive(conversationId: string | null, stream: InternalStreamState, active: boolean): void {
    if (!active) {
      stream.compactingStore.set(false);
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

  function ownsTurn(stream: InternalStreamState, turnId: string): boolean {
    if (stream.runningTurnId) return stream.runningTurnId === turnId;
    return (!stream.pendingRequest || stream.pendingRequest.queued || !options?.connectionStore) &&
      get(stream.isStreamingStore);
  }

  function clearLiveOutput(stream: InternalStreamState): void {
    stream.stopRequestedStore.set(false);
    stream.partsStore.set([]);
    stream.compactingStore.set(false);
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
    }, conversationId);
  }

  function observeTurnStart(
    conversationId: string | null,
    stream: InternalStreamState,
    turnId: string,
    threadId: string,
    recovering: boolean,
  ): void {
    if (stream.runningTurnId === turnId || stream.recoveredTurnId === turnId) return;
    stream.recoveredTurnId = undefined;
    if (recovering) {
      // Keep any partial reply until the record supplies its output and outcome.
      const parts = get(stream.partsStore);
      if (hasReplyOutput(parts)) {
        pushAssistantMessage(conversationId, parts, null, stream.runningTurnId ?? undefined);
      }
      dropTurnQuestions(stream, stream.runningTurnId);
    }
    stream.runningTurnId = turnId;
    stream.pendingRequest = undefined;
    stream.threadId = threadId;
    clearLiveOutput(stream);
    stream.turnErrorStore.set(null);
    stream.activeTurnGeneration += 1;
    stream.turnStartedAtStore.set(new Date().toISOString());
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
  ): void {
    if (hasReplyOutput(parts)) {
      pushAssistantMessage(conversationId, parts, turnState, turnId, failureMessage);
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
    return messages.find((message) => message.id !== undefined && message.client_id === request.message.client_id);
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

    get turnError(): { code: string; message: string } | null {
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
             event.type === "tool_preparation_ended" || event.type === "tool_start" || event.type === "tool_end")) return;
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
              { index: event.index, tool: event.tool, arguments: "" },
            ]);
            break;

          case "tool_arguments":
            writePreviews(stream, (tools) => tools.map((tool) => tool.index === event.index
              ? { ...tool, arguments: event.replace ? event.content : tool.arguments + event.content }
              : tool));
            break;

          case "tool_preparation_ended":
            writePreviews(stream, () => []);
            break;

          case "context_compaction":
            stream.compactingStore.set(event.active);
            break;

          case "reasoning":
          case "token":
            writeOutput(stream, (parts) => appendText(parts, event.content, event.type === "reasoning" ? "reasoning" : "text"));
            break;

          case "skills_loaded":
            if (stream.replay?.turnId === event.turn_id || ownsTurn(stream, event.turn_id)) {
              writeOutput(stream, (parts) => [...parts, { type: "skills_loaded", names: event.names }]);
            }
            break;

          case "tool_start":
            writeOutput(stream, (parts) => startCall(parts, event));
            break;

          case "tool_end":
            writeOutput(stream, (parts) => endCall(parts, event));
            break;

          case "attached":
            // A new socket: a replay the last one did not finish is void.
            stream.replay = null;
            break;

          case "turn_replay_started":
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
            if (stream.recoveredTurnId === event.turn_id) break;
            if ((stream.pendingRequest || stream.runningTurnId) && !ownsTurn(stream, event.turn_id)) break;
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
            if (event.client_id) setAwaitingConnection(stream, event.client_id, false);
            const waiting = takeWaitingSend(stream, event.client_id);
            if (waiting) {
              stream.refusedSendsStore.update((sends) => [...sends, { ...waiting, reason: event.message }]);
              break;
            }
            const pending = stream.pendingRequest;
            if (!pending || pending.queued || stream.runningTurnId ||
                (event.client_id != null && event.client_id !== pending.message.client_id)) break;

            if (ownerId) options?.conversationStore?.discardOptimisticRequest?.(pending.message.client_id, ownerId);
            stream.refusedSendsStore.update((sends) => [...sends, {
              ...pending.message, thread_id: stream.threadId, reason: event.message,
            }]);
            setStreamActive(ownerId, stream, false);
            stream.turnStartedAtStore.set(null);
            break;
          }

          case "turn_failed":
            // The ending of a turn this view is not running — one another
            // view started, or one whose request the gateway already settled —
            // settles only the request that names it.
            if (!ownsTurn(stream, event.turn_id)) {
              options?.conversationStore?.settleUnansweredRequest?.(
                { turn_state: "failed", tool_calls: [], turn_id: event.turn_id, failure_message: event.message },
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
                failedSend || code === "agent_error" ? message : undefined,
              );
            }
            stream.turnErrorStore.set({ code, message });
            setStreamActive(ownerId, stream, false);
            stream.turnStartedAtStore.set(null);
            if (settleCalls) stream.partsStore.set([]);
            stream.providerRetryStore.set(null);
            break;
          }

          case "output_schema_failed": {
            if ((stream.pendingRequest || stream.runningTurnId) && !ownsTurn(stream, event.turn_id)) break;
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
              agent_id: event.agent_id,
              subject: event.subject,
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
            takeWaitingSend(stream, event.client_id);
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
            // The message found a turn running and waits for the next one; the
            // gateway holds it, every open view shows it as queued.
            takeWaitingSend(stream, event.queued.client_id);
            options?.conversationStore?.appendQueuedMessage?.(event.queued, event.session_id);
            if (event.queued.client_id && stream.pendingRequest?.message.client_id === event.queued.client_id) {
              stream.pendingRequest.queued = true;
            }
            break;

          case "queue_restored":
            options?.conversationStore?.restoreQueuedMessages?.(event.inputs, event.session_id);
            break;

          case "queue_drained":
            // The held messages are now recorded messages (each announced on
            // its own) and a new turn is running on them: this is that turn
            // starting, as far as this view is concerned — no client called
            // startTurn for it.
            options?.conversationStore?.clearQueuedMessages?.(event.session_id, event.queued_ids);
            observeTurnStart(ownerId, stream, event.turn_id, event.thread_id, recovering);
            break;

          case "queued_message_sent":
            takeWaitingSend(stream, event.message.client_id);
            options?.conversationStore?.appendRecordedMessage?.(event.message, event.session_id, event.queued_id);
            break;

          case "messages_removed":
            options?.conversationStore?.removeMessages?.(event.message_ids, event.session_id);
            break;

          case "request_recorded":
            takeWaitingSend(stream, event.message.client_id);
            if (event.message.client_id && stream.pendingRequest?.message.client_id === event.message.client_id) {
              stream.runningTurnId = event.message.turn_id ?? stream.runningTurnId;
            }
            adoptEndingRow(stream, event.message, event.session_id, () =>
              options?.conversationStore?.adoptRecordedRequest?.(event.message, event.session_id));
            break;

          case "message_appended":
            takeWaitingSend(stream, event.message.client_id);
            adoptEndingRow(stream, event.message, event.session_id, () =>
              options?.conversationStore?.appendRecordedMessage?.(event.message, event.session_id));
            break;

          case "turn_started":
            if (!event.client_id) {
              observeTurnStart(ownerId, stream, event.turn_id, event.thread_id, recovering);
              break;
            }
            if (stream.recoveredTurnId === event.turn_id) break;
            {
              // A message sent while the previous turn ran started this one:
              // it shows as the request, as a message sent to an idle session does.
              const started = takeWaitingSend(stream, event.client_id);
              if (started) {
                const message = {
                  ...(started.attachments?.length ? { attachments: started.attachments } : {}),
                  client_id: started.client_id,
                  content: started.content,
                  timestamp: started.timestamp,
                  thread_id: event.thread_id,
                };
                stream.pendingRequest = { message };
                stream.threadId = started.thread_id;
                stream.turnErrorStore.set(null);
                stream.activeTurnGeneration += 1;
                options?.conversationStore?.appendOptimisticUserMessage(message, ownerId);
              }
            }
            if (stream.pendingRequest && stream.pendingRequest.message.client_id !== event.client_id) {
              // During a replay, the gateway authoritatively names the turn that
              // is running now: a stale local pending request for an earlier turn
              // must yield so the new turn's output is not installed under it.
              if (stream.replay?.turnId === event.turn_id) {
                stream.pendingRequest = undefined;
              } else {
                break;
              }
            }
            stream.recoveredTurnId = undefined;
            if (stream.runningTurnId !== event.turn_id) {
              clearLiveOutput(stream);
              stream.turnStartedAtStore.set(new Date().toISOString());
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
        // Whatever the event made of a message sent here is kept as it now stands.
        keepSends(ownerId);
      }
    },

    awaitQuestionReplay(conversationId: string): void {
      streams.get(conversationId)?.pendingApprovalsStore.set([]);
    },

    endDeletedConversation(conversationId: string): void {
      const stream = streams.get(conversationId);
      if (!stream) return;
      finishStream(conversationId, stream);
      stream.pendingApprovalsStore.set([]);
      stream.turnErrorStore.set(null);
    },

    clearConnectionError(conversationId: string): void {
      const stream = streams.get(conversationId);
      if (stream && get(stream.turnErrorStore)?.code === "already_connected") {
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
        return !!id && messages.some((row) => row.turn_id === id && isTerminal(row));
      };
    },

    reconcileAfterReconnect(
      recoveredTurnGeneration: number,
      conversationId = currentConversationId(),
      recoveredMessages = options?.conversationStore?.activeConversation?.messages,
      queued = options?.conversationStore?.activeConversation?.queued,
      reportMissingRequest = true,
    ): void {
      const stream = streams.get(conversationId);
      if (!stream || stream.activeTurnGeneration !== recoveredTurnGeneration || !recoveredMessages) return;
      try {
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
          ? recoveredMessages.some((row) => row.turn_id === turnId && isTerminal(row))
          : !request && latest && isTerminal(latest) && (latest.role === "assistant" || latest.origin === "platform");
        if (terminal || isQueued) {
          if (terminal && turnId) stream.recoveredTurnId = turnId;
          finishStream(conversationId, stream);
          return;
        }
        if (request && !recordedRequest) {
          const unconfirmed = !turnId && reportMissingRequest &&
            !runningStates.has(latest?.turn_state ?? "");
          const visibleMessages = options?.conversationStore?.activeConversation?.messages ?? [];
          if (unconfirmed) {
            // It did not arrive, so it is no part of the conversation: it
            // stands below it as a message to send again or clear.
            if (conversationId) {
              options?.conversationStore?.discardOptimisticRequest?.(request.message.client_id, conversationId);
            }
            stream.waitingSendsStore.update((sends) => [...sends, {
              ...request.message, thread_id: stream.threadId, unconfirmed: UNCONFIRMED_SEND,
            }]);
            finishStream(conversationId, stream);
          } else if (!visibleMessages.some((row) => row.client_id === request.message.client_id)) {
            options?.conversationStore?.appendOptimisticUserMessage(request.message, conversationId);
          }
        } else if (hadTurnQuestion && !get(stream.pendingApprovalsStore).some(isTurnQuestion)) {
          finishStream(conversationId, stream);
        }
      } finally {
        keepSends(conversationId);
      }
    },

    reconcileWaitingSends(conversationId, threadId, messages, queued, checkMissing): void {
      const stream = streams.get(conversationId);
      if (!stream) return;
      const recorded = new Set([...messages, ...(queued ?? [])].flatMap((row) => row.client_id ? [row.client_id] : []));
      // A message the gateway has not yet answered for is still the
      // person's latest word on its thread: a record read without it, as
      // when they come back to the conversation, shows it again.
      const request = stream.pendingRequest;
      if (request && !request.queued && !stream.runningTurnId && stream.threadId === threadId &&
          !recorded.has(request.message.client_id)) {
        options?.conversationStore?.appendOptimisticUserMessage(request.message, conversationId);
      }
      if (get(stream.waitingSendsStore).length === 0) return;
      // An active thread may still queue or run a send the record lacks.
      // An idle record can mark an earlier send unconfirmed.
      const idle = !runningStates.has(messages.at(-1)?.turn_state ?? "");
      stream.waitingSendsStore.update((waiting) => waiting.flatMap((send) => {
        if (recorded.has(send.client_id)) return [];
        return [idle && checkMissing?.has(send.client_id) && send.thread_id === threadId && !send.unconfirmed
          ? { ...send, unconfirmed: UNCONFIRMED_SEND } : send];
      }));
      keepSends(conversationId);
    },

    takeRefusedSend(conversationId, clientId): void {
      streams.get(conversationId)?.refusedSendsStore.update((sends) =>
        sends.filter((send) => send.client_id !== clientId));
      keepSends(conversationId);
    },

    clearUnconfirmedSend(clientId): boolean {
      const stream = currentStreamState();
      if (!stream) return false;
      const threadId = options?.conversationStore?.activeThreadId ?? null;
      const send = get(stream.waitingSendsStore).find((row) => row.client_id === clientId);
      if (!send?.unconfirmed || send.thread_id !== threadId) return false;
      takeWaitingSend(stream, clientId);
      keepSends(currentConversationId());
      return true;
    },

    messagesWritten(conversationId, clientIds): void {
      const stream = streams.get(conversationId);
      if (!stream) return;
      for (const clientId of clientIds) setAwaitingConnection(stream, clientId, false);
      keepSends(conversationId);
    },

    takeUpKeptSends(kept): WaitingSend[] {
      const waiting: WaitingSend[] = [];
      for (const send of kept) {
        const stream = streamStateFor(send.conversation_id);
        const known = keptSends.get(send.conversation_id) ?? new Map<string, string>();
        keptSends.set(send.conversation_id, known);
        known.set(send.client_id, `${send.state}\n${send.reason ?? ""}`);
        const message: WaitingSend = {
          client_id: send.client_id,
          content: send.content,
          ...(send.attachments?.length ? { attachments: send.attachments } : {}),
          thread_id: send.thread_id,
          timestamp: send.timestamp,
        };
        if (send.state === "written") {
          waiting.push(message);
          stream.waitingSendsStore.update((sends) => [...sends, message]);
        } else {
          stream.refusedSendsStore.update((sends) => [...sends, {
            ...message, reason: send.reason ?? NOT_SENT_PAGE_CLOSED,
          }]);
        }
      }
      for (const conversationId of new Set(kept.map((send) => send.conversation_id))) keepSends(conversationId);
      return waiting;
    },

    forgetSends(conversationId): void {
      goneConversations.add(conversationId);
      const stream = streams.get(conversationId);
      stream?.waitingSendsStore.set([]);
      stream?.refusedSendsStore.set([]);
      stream?.awaitingConnectionStore.set(new Set());
      givenBackInStore.update((places) => places.filter((place) => place.conversationId !== conversationId));
      for (const clientId of keptSends.get(conversationId)?.keys() ?? []) options?.keptSends?.remove(clientId);
      keptSends.delete(conversationId);
    },

    ensureConversation: async () => currentConversationId(),

    startTurn(
      prompt: TurnPrompt,
      selectedModelId?: string | null,
      _agentId?: string | null,
      _effort?: Effort | null,
      attachments?: MessageAttachment[],
    ): void {
      const conversationId = currentConversationId();
      const stream = streamStateFor(conversationId);
      const clientId = randomUuid();
      const content = typeof prompt === "string" ? prompt : prompt.content;
      if (stream.isStreamingState.current || hasProcessingRequest(conversationId)) {
        // A turn is running: the message is sent and the gateway holds it
        // for the next turn, announcing it as queued. Until it does, or runs
        // it, the message waits in view; the live stream and the message
        // list are left as they are.
        const threadId = options?.conversationStore?.activeThreadId ?? null;
        if (conversationId) {
          stream.waitingSendsStore.update((waiting) => [...waiting, {
            client_id: clientId,
            content,
            ...(attachments?.length ? { attachments } : {}),
            thread_id: threadId,
            timestamp: new Date().toISOString(),
          }]);
          const written = options?.connectionStore?.sendMessage(conversationId, prompt, selectedModelId, attachments, threadId, clientId);
          // It waits for its connection, unless it has already come back.
          if (written === false && get(stream.waitingSendsStore).some((send) => send.client_id === clientId)) {
            setAwaitingConnection(stream, clientId, true);
          }
          keepSends(conversationId);
        }
        return;
      }
      // Clear state from any previous turn.
      stream.partsStore.set([]);
      stream.turnErrorStore.set(null);
      stream.providerRetryStore.set(null);
      stream.activeTurnGeneration += 1;
      stream.turnStartedAtStore.set(new Date().toISOString());
      setStreamActive(conversationId, stream, true);

      // Keep the original input until the stream or a recovered record
      // accounts for it. Recovery can replace the optimistic transcript.
      const conversation = options?.conversationStore?.activeConversation;
      const threadId = options?.conversationStore?.activeThreadId ?? null;
      const recordedThread = threadId ?? conversation?.root_thread_id;
      const message = {
        ...(attachments?.length ? { attachments } : {}),
        client_id: clientId,
        content,
        timestamp: new Date().toISOString(),
      };
      stream.threadId = threadId;
      if (conversationId && conversation) {
        stream.pendingRequest = {
          message: { ...message, ...(recordedThread ? { thread_id: recordedThread } : {}) },
        };
      }
      options?.conversationStore?.appendOptimisticUserMessage(message);

      if (conversationId) {
        const written = options?.connectionStore?.sendMessage(conversationId, prompt, selectedModelId, attachments, threadId, clientId);
        // It waits for its connection, unless it has already come back.
        if (written === false && stream.pendingRequest?.message.client_id === clientId) {
          setAwaitingConnection(stream, clientId, true);
        }
        keepSends(conversationId);
      }
    },

    async cancelTurn(): Promise<void> {
      const conversationId = currentConversationId();
      if (!conversationId) return;
      const stream = streams.get(conversationId);
      if (!stream?.isStreamingState.current && !hasProcessingRequest(conversationId)) return;
      // The gateway knows nothing of a message still waiting for its
      // connection, and there may be no turn beside it for the gateway to
      // stop.
      options?.connectionStore?.takeBackMessages?.(conversationId, NOT_SENT_STOPPED);
      if (!stream?.isStreamingState.current && !hasProcessingRequest(conversationId)) return;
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
  | { status: "failed" }
  | { status: "superseded" };

export interface ConversationAutoCreateOptions {
  activeConversationId(): string | null;
  /** Create and connect to a conversation while its composer is still in view. */
  createConversation(selectedModelId?: string | null, agentId?: string | null, effort?: Effort | null): Promise<ConversationCreation>;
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
  function createConversation(
    selectedModelId?: string | null,
    agentId?: string | null,
    effort?: Effort | null,
  ): Promise<ConversationCreation> {
    if (!creating) {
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
    get turnError(): { code: string; message: string } | null {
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
    reconcileAfterReconnect: (turnGeneration, conversationId, recoveredMessages, queued, reportMissingRequest) =>
      base.reconcileAfterReconnect(turnGeneration, conversationId, recoveredMessages, queued, reportMissingRequest),
    async cancelTurn() {
      // Stop acts on the conversation in front of the person, whatever is
      // being created elsewhere. With none in front of them, the message
      // whose conversation is still being created is sent the moment there
      // is one, ahead of this, and is taken back from there.
      if (creating && options.activeConversationId() === null) {
        const creation = await creating;
        if (creation.status !== "created" || options.activeConversationId() !== creation.id) return;
      }
      await base.cancelTurn();
    },
    reconcileWaitingSends: (conversationId, threadId, messages, queued, checkMissing) =>
      base.reconcileWaitingSends?.(conversationId, threadId, messages, queued, checkMissing),
    takeRefusedSend: (conversationId, clientId) => base.takeRefusedSend?.(conversationId, clientId),
    clearUnconfirmedSend: (clientId) => base.clearUnconfirmedSend?.(clientId) ?? false,

    startTurn(
      prompt: TurnPrompt,
      selectedModelId?: string | null,
      agentId?: string | null,
      effort?: Effort | null,
      attachments?: MessageAttachment[],
    ): void | Promise<string | null> {
      // With no conversation in scope, resolves with the session created for
      // the message, or null when none could be.
      if (options.activeConversationId() !== null) {
        base.startTurn(prompt, selectedModelId, undefined, undefined, attachments);
        return;
      }
      if (get(isCreatingStore)) return Promise.resolve(null);

      return (async () => {
        const creation = await createConversation(selectedModelId, agentId, effort);
        if (creation.status === "created") {
          if (options.activeConversationId() !== creation.id) return null;
          base.startTurn(prompt, selectedModelId, undefined, undefined, attachments);
          return creation.id;
        }
        if (creation.status === "superseded" || options.activeConversationId() !== null) return null;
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
