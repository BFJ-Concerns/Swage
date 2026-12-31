/**
 * Tests for the streaming store.
 *
 * The streaming store coordinates three concerns: accumulating tokens from the
 * gateway, pushing finalised or partial messages to the conversation store, and
 * dispatching user actions via the connection store. Dependencies are injected
 * so this suite runs without any network activity.
 *
 * Scenarios covered:
 *   - Initial state
 *   - startTurn(): sets isStreaming, clears prior state, pushes user message,
 *     sends via connection store
 *   - token events accumulate in streamedContent
 *   - turn_complete: pushes assistant message, resets streaming state
 *   - error: preserves partial response, records turnError, stops streaming
 *   - cancelled: preserves partial response, stops streaming
 *   - cancelTurn() stops the turn through the gateway's stop route
 *   - Graceful no-ops when dependencies are not injected
 *   - activeToolCalls: initial empty state
 *   - tool_start: adds in-progress entry to activeToolCalls
 *   - tool_end: updates matching entry by call_id
 *   - turn_complete: clears activeToolCalls after committing
 *   - error/cancelled: preserve activeToolCalls in current state
 *   - startTurn: clears activeToolCalls from prior turn
 */
import { describe, it, expect, vi } from "vitest";

import {
  createStreamingStore,
  withConversationAutoCreate,
  type ConversationCreation,
  type KeptSend,
} from "../stores/streaming";
import { createConnectionStore } from "../stores/connection";
import type { WebSocketClient } from "../api/websocket";
import type { ConnectionStatus, MessageView, ServerEvent } from "../types";
import { drawingOf, type MessagePart } from "../message-parts";

// ---------------------------------------------------------------------------
// Mock dependency factories
// ---------------------------------------------------------------------------

function createMockConversationStore() {
  const messages: Array<{
    role: string;
    content: string;
    timestamp: string;
    turn_state: string;
    turn_id?: string;
    parts?: MessagePart[];
  }> = [];

  return {
    activeConversation: { id: "test-conversation", messages: messages as never[] },
    appendOptimisticUserMessage: vi.fn((msg) => {
      messages.push({ role: "user", turn_state: "pending", ...msg });
    }),
    appendAssistantMessage: vi.fn((msg) => {
      messages.push({ role: "assistant", ...msg });
    }),
    getMessages: () => [...messages],
  };
}

function activeHelper() {
  return {
    delegate_message_id: "del-1",
    child_session_id: "child-session-1",
    child_thread_id: "child-thread-1",
    child_turn_id: "child-turn-1",
    target_agent_id: "researcher",
    target_agent_display_name: "Researcher",
    child_name: "scout",
    task_preview: "Compare API designs",
    started_at: "2026-12-30T17:00:00Z",
  };
}

function createMockConnectionStore() {
  return {
    sendMessage: vi.fn(),
    setStreamActive: vi.fn(),
  };
}

// ---------------------------------------------------------------------------
// Initial state
// ---------------------------------------------------------------------------

describe("initial state", () => {
  it("starts with isStreaming false, empty content, no error", () => {
    const store = createStreamingStore();

    expect(store.isStreaming).toBe(false);
    expect(store.streamedContent).toBe("");
    expect(store.turnError).toBeNull();
    expect(store.providerRetry).toBeNull();
  });
});

// ---------------------------------------------------------------------------
// Reconnect reconciliation
// ---------------------------------------------------------------------------

describe("reconnect reconciliation", () => {
  it.each(["refused", "failed"])("clears a live projection when a recovered platform account records %s", (state) => {
    const messages: MessageView[] = [{
      role: "user", origin: "platform", content: "The provider did not complete this request.",
      timestamp: "2026-10-04T20:00:00Z", turn_state: state as MessageView["turn_state"], turn_id: "recovered-turn",
    }];
    const store = createStreamingStore({ conversationStore: {
      get activeConversation() { return { messages }; },
      appendOptimisticUserMessage: () => {}, appendAssistantMessage: () => {},
    } });
    store.startTurn("Request before the socket dropped");
    const generation = store.activeTurnGeneration;
    store.handleServerEvent({ type: "context_assembled", turn_id: "recovered-turn", report: {} as never });
    store.handleServerEvent({ type: "token", content: "partial" });
    store.reconcileAfterReconnect(generation);
    expect(store.isStreaming).toBe(false);
    expect(store.streamedContent).toBe("");
  });
  it("clears a live projection when the recovered same turn is terminal", () => {
    const messages = [{
      role: "assistant" as const,
      content: "Recovered response",
      timestamp: "2026-08-24T10:00:00Z",
      turn_state: "completed" as const,
      turn_id: "recovered-turn",
    }];
    const store = createStreamingStore({
      conversationStore: {
        get activeConversation() {
          return { messages };
        },
        appendOptimisticUserMessage: () => {},
        appendAssistantMessage: () => {},
      },
    });

    store.startTurn("Continue the recovered turn");
    const recoveredTurnGeneration = store.activeTurnGeneration;
    store.handleServerEvent({ type: "context_assembled", turn_id: "recovered-turn", report: {} as never });
    store.handleServerEvent({ type: "token", content: "live content" });

    store.reconcileAfterReconnect(recoveredTurnGeneration);

    expect(store.isStreaming).toBe(false);
    expect(store.streamedContent).toBe("");
  });

  it("streams a turn another route starts after its predecessor settled from the record", () => {
    const messages: MessageView[] = [{
      role: "assistant", content: "Recovered response", timestamp: "2026-08-24T10:00:00Z",
      turn_state: "completed", turn_id: "recovered-turn",
    }];
    const appendAssistantMessage = vi.fn();
    const store = createStreamingStore({ conversationStore: {
      get activeConversation() { return { id: "conv-1", messages }; },
      appendOptimisticUserMessage: () => {}, appendAssistantMessage,
    } });
    store.startTurn("Continue the recovered turn");
    const generation = store.activeTurnGeneration;
    store.handleServerEvent({ type: "context_assembled", turn_id: "recovered-turn", report: {} as never }, "conv-1");
    store.reconcileAfterReconnect(generation, "conv-1", messages, [], false);
    store.handleServerEvent({ type: "token", content: "late" }, "conv-1");
    expect(store.streamFor("conv-1").streamedContent).toBe("");

    // A script's socket turn carries no client id; its start alone marks the new output.
    store.handleServerEvent({ type: "turn_started", turn_id: "script-turn", thread_id: "root-1" }, "conv-1");
    store.handleServerEvent({ type: "tool_start", call_id: "call-1", tool: "shell", arguments: {} }, "conv-1");
    store.handleServerEvent({ type: "token", content: "Script reply" }, "conv-1");
    expect(store.streamFor("conv-1").isStreaming).toBe(true);
    expect(store.streamFor("conv-1").streamedContent).toBe("Script reply");
    expect(store.streamFor("conv-1").activeToolCalls).toHaveLength(1);
    store.handleServerEvent({ type: "turn_complete", turn_id: "script-turn" }, "conv-1");
    expect(appendAssistantMessage).toHaveBeenLastCalledWith(
      expect.objectContaining({ content: "Script reply", turn_id: "script-turn" }), "conv-1",
    );
  });

  it("keeps a sent request visible when recovery reads before the gateway records it", () => {
    let messages: MessageView[] = [{
      role: "assistant", content: "Previous completed reply",
      timestamp: "2026-10-04T19:00:00Z", turn_state: "completed", turn_id: "previous",
    }];
    const appendOptimisticUserMessage = vi.fn();
    const connection = createMockConnectionStore();
    const store = createStreamingStore({
      connectionStore: connection,
      conversationStore: {
        get activeConversation() { return { id: "conv-1", messages }; },
        appendOptimisticUserMessage,
        appendAssistantMessage: () => {},
      },
    });
    store.startTurn("Sent while the socket was opening");
    const generation = store.activeTurnGeneration;

    store.reconcileAfterReconnect(generation, "conv-1", messages, [], false);
    expect(store.isStreaming).toBe(true);
    expect(appendOptimisticUserMessage).toHaveBeenLastCalledWith(
      expect.objectContaining({ content: "Sent while the socket was opening" }), "conv-1",
    );
    expect(appendOptimisticUserMessage.mock.lastCall?.[0]).not.toHaveProperty("failure_message");

    const clientId = appendOptimisticUserMessage.mock.calls[0][0].client_id;
    messages = [
      {
        id: "another-request", client_id: "another-client",
        role: "user", content: "Sent while the socket was opening",
        timestamp: "2026-10-04T20:00:00Z", turn_state: "completed", turn_id: "other",
      },
    ];
    store.reconcileAfterReconnect(generation, "conv-1", messages, [], false);
    expect(store.isStreaming).toBe(true);

    messages.push({
      id: "recorded-request", client_id: clientId,
      role: "user", content: "Input after canonicalisation",
      timestamp: "2026-10-04T20:00:01Z", turn_state: "completed", turn_id: "recorded",
    });
    store.reconcileAfterReconnect(generation, "conv-1", messages, [], false);
    expect(store.isStreaming).toBe(false);
  });

  it("does not let a delayed old refresh stop a newer stream", () => {
    const messages = [{
      role: "assistant" as const,
      content: "Recovered response",
      timestamp: "2026-08-24T10:00:00Z",
      turn_state: "completed" as const,
      turn_id: "older-turn",
    }];
    const store = createStreamingStore({
      conversationStore: {
        get activeConversation() {
          return { messages };
        },
        appendOptimisticUserMessage: () => {},
        appendAssistantMessage: () => {},
      },
    });

    store.startTurn("Old turn before the refresh");
    const recoveredTurnGeneration = store.activeTurnGeneration;

    // Force the refresh to remain pending while a newer turn becomes live:
    // a message sent meanwhile was queued, and the gateway started the next
    // turn on it when the old one ended.
    store.handleServerEvent({ type: "queue_drained", thread_id: "main-thread", session_id: "conv-1", turn_id: "newer-turn", queued_ids: [] });
    store.handleServerEvent({ type: "token", content: "new live content" });

    store.reconcileAfterReconnect(recoveredTurnGeneration);

    expect(store.isStreaming).toBe(true);
    expect(store.streamedContent).toBe("new live content");
  });
});

// ---------------------------------------------------------------------------
// startTurn
// ---------------------------------------------------------------------------

describe("startTurn", () => {
  it("sets isStreaming to true", () => {
    const store = createStreamingStore();
    store.startTurn("Hello");

    expect(store.isStreaming).toBe(true);
  });

  it("clears any previous streamedContent and turnError", () => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });

    // Simulate a completed prior turn.
    store.startTurn("First question");
    store.handleServerEvent({ type: "token", content: "old content" });
    store.handleServerEvent({
      type: "error",
      code: "provider_error",
      message: "oops",
    });

    // Start a fresh turn — should clear state.
    store.startTurn("Second question");

    expect(store.streamedContent).toBe("");
    expect(store.turnError).toBeNull();
    expect(store.isStreaming).toBe(true);
  });

  it("sends a message typed mid-turn without touching the live stream, and shows it once the gateway queues it", () => {
    const conv = {
      ...createMockConversationStore(),
      appendQueuedMessage: vi.fn(),
      clearQueuedMessages: vi.fn(),
    };
    const conn = createMockConnectionStore();
    const store = createStreamingStore({ conversationStore: conv, connectionStore: conn });

    store.startTurn("first");
    store.handleServerEvent({ type: "turn_started", turn_id: "t-1", thread_id: "root-1", client_id: conn.sendMessage.mock.lastCall![5] });
    store.handleServerEvent({ type: "token", content: "streaming…" });
    const liveGeneration = store.activeTurnGeneration;

    store.startTurn("a second thought");

    // Sent, but neither appended optimistically nor treated as a new stream.
    expect(conn.sendMessage).toHaveBeenCalledTimes(2);
    expect(conv.appendOptimisticUserMessage).toHaveBeenCalledTimes(1);
    expect(store.streamedContent).toBe("streaming…");
    expect(store.activeTurnGeneration).toBe(liveGeneration);

    const queued = {
      id: "q-1",
      origin: "user" as const,
      content: "a second thought",
      thread_id: "root-1",
      queued_at: "2026-10-04T10:00:00Z",
    };
    store.handleServerEvent({ type: "message_queued", session_id: "conv-9", queued });
    expect(conv.appendQueuedMessage).toHaveBeenCalledWith(queued, "conv-9");

    // The old turn ends and the queue runs: the view sees a turn start.
    store.handleServerEvent({ type: "turn_complete", turn_id: "t-1" });
    expect(store.isStreaming).toBe(false);
    store.handleServerEvent({ type: "queue_drained", thread_id: "main-thread", session_id: "conv-9", turn_id: "t-2", queued_ids: ["q-1"] });
    expect(conv.clearQueuedMessages).toHaveBeenCalledWith("conv-9", ["q-1"]);
    expect(store.isStreaming).toBe(true);
    expect(store.streamedContent).toBe("");
  });

  it("keeps the queued reply and its tool calls when a reconnect replays the running turn", () => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });
    const start: ServerEvent = {
      type: "queue_drained", session_id: "test-conversation",
      thread_id: "branch", turn_id: "queued-turn", queued_ids: ["input"],
    };
    const callStart: ServerEvent = {
      type: "tool_start", call_id: "read", tool: "file_read", arguments: {},
    };
    store.handleServerEvent(start);
    store.handleServerEvent({ type: "token", content: "Before " });
    store.handleServerEvent(callStart);

    // Reconnect delivers `attached`, bracketed replay of the queued turn so
    // far, then live continuation frames.
    store.handleServerEvent({
      type: "attached", channels: ["tools"],
      heartbeat_interval_ms: 5_000, silence_limit_ms: 15_000,
      running_turn_id: "queued-turn",
    });
    store.handleServerEvent({ type: "turn_replay_started", turn_id: "queued-turn" });
    store.handleServerEvent(start);
    store.handleServerEvent({ type: "token", content: "Before " });
    store.handleServerEvent(callStart);
    store.handleServerEvent({ type: "turn_replay_ended", turn_id: "queued-turn" });
    store.handleServerEvent({ type: "token", content: "and after." });
    store.handleServerEvent({ type: "turn_complete", turn_id: "queued-turn" });

    expect(conv.appendAssistantMessage).toHaveBeenCalledWith(
      expect.objectContaining({
        content: "Before and after.",
        thread_id: "branch",
        parts: [
          { type: "text", text: "Before " },
          { type: "tool_call", call: expect.objectContaining({ call_id: "read" }) },
          { type: "text", text: "and after." },
        ],
      }),
      "test-conversation",
    );
  });

  it("routes a recorded message the gateway announces to the conversation store", () => {
    const conv = { ...createMockConversationStore(), appendRecordedMessage: vi.fn() };
    const store = createStreamingStore({ conversationStore: conv });
    const message = {
      id: "msg-brief",
      thread_id: "thread-1", position: 0,
      role: "user",
      origin: "schedule" as const,
      content: "Summarise the inbox.",
      timestamp: "2026-01-01T00:05:00Z",
      turn_state: "pending" as const,
      parts: [{ type: "text" as const, text: "Summarise the inbox." }],
    };

    store.handleServerEvent({ type: "message_appended", session_id: "conv-9", message }, "conv-9");

    // Installed by the gateway's own identity for it, on the conversation
    // the event names — never re-derived from the stream.
    expect(conv.appendRecordedMessage).toHaveBeenCalledWith(message, "conv-9");
    expect(store.isStreaming).toBe(false);
  });

  it("correlates optimistic sends and outgoing frames by distinct client ids", () => {
    const conv = createMockConversationStore();
    const conn = createMockConnectionStore();
    const store = createStreamingStore({ connectionStore: conn, conversationStore: conv });
    store.startTurn("ping");
    const first = conv.appendOptimisticUserMessage.mock.calls[0][0];
    store.startTurn("ping");
    expect([
      typeof first.client_id,
      conn.sendMessage.mock.calls[0][5] === first.client_id,
      typeof conn.sendMessage.mock.calls[1][5],
      conn.sendMessage.mock.calls[1][5] !== first.client_id,
    ]).toEqual(["string", true, "string", true]);
  });

  it("sends with a client id where crypto.randomUUID is unavailable", () => {
    // An HTTP page opened by LAN address is not a secure context.
    vi.stubGlobal("crypto", { getRandomValues: globalThis.crypto.getRandomValues.bind(globalThis.crypto) });
    try {
      const conv = createMockConversationStore();
      const conn = createMockConnectionStore();
      const store = createStreamingStore({ connectionStore: conn, conversationStore: conv });
      store.startTurn("ping");
      expect(conn.sendMessage).toHaveBeenCalledOnce();
      expect(conn.sendMessage.mock.calls[0][5]).toMatch(
        /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/,
      );
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("pushes the user message to the conversation store", () => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });

    store.startTurn("What is Rust?");

    expect(conv.appendOptimisticUserMessage).toHaveBeenCalledOnce();
    const call = conv.appendOptimisticUserMessage.mock.calls[0][0];
    expect(call.content).toBe("What is Rust?");
    expect(typeof call.timestamp).toBe("string");
  });

  it("sends the message via the connection store", () => {
    const sentFrames: Array<{ sessionId: string; frame: Record<string, unknown> }> = [];
    const conn = createConnectionStore({
      wsClientFactory: () => {
        let connectedId = "";
        const ws: WebSocketClient = {
          connect: vi.fn((id: string) => { connectedId = id; }),
          disconnect: vi.fn(),
          send: vi.fn((event) => {
            const frame = JSON.parse(JSON.stringify(event)) as Record<string, unknown>;
            if (frame.type === "send_message") {
              sentFrames.push({ sessionId: connectedId, frame });
            }
            return true;
          }),
          onEvent: vi.fn(),
          onStatusChange: vi.fn(),
          hasWaitingFrames: vi.fn(() => false),
          onWaitingOver: vi.fn(),
          onMissing: vi.fn(),
          takeBackMessages: vi.fn(),
        };
        return ws;
      },
    });
    const conv = createMockConversationStore();
    const store = createStreamingStore({ connectionStore: conn, conversationStore: conv });

    store.startTurn("Tell me about Svelte");

    expect(sentFrames).toEqual([
      {
        sessionId: "test-conversation",
        frame: expect.objectContaining({
          type: "send_message",
          content: "Tell me about Svelte",
          client_id: expect.any(String),
          no_question_shown: true,
        }),
      },
    ]);
    expect(sentFrames[0].frame.answering_approval_id).toBeUndefined();
  });

  it.each(["earlier-send", undefined])("routes a direct turn with client ID %s to its branch", (clientId) => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });
    const start: ServerEvent = {
      type: "turn_started", turn_id: "branch-turn", thread_id: "branch-1",
      ...(clientId ? { client_id: clientId } : {}),
    };

    store.handleServerEvent(start);
    expect(store.streamFor!("test-conversation").threadId).toBe("branch-1");
    expect(store.isStreaming).toBe(true);
    store.handleServerEvent({ type: "token", content: "Branch reply" });
    store.handleServerEvent(start);
    store.handleServerEvent({ type: "turn_complete", turn_id: "branch-turn" });

    expect(conv.appendAssistantMessage).toHaveBeenCalledWith(expect.objectContaining({
      turn_id: "branch-turn", thread_id: "branch-1", content: "Branch reply",
    }), "test-conversation");
  });

  it("keeps the thread named by the first turn in a newly created conversation", () => {
    const conversation = createMockConversationStore();
    const connection = createMockConnectionStore();
    const store = createStreamingStore({ conversationStore: conversation, connectionStore: connection });
    store.startTurn("First message");
    store.handleServerEvent({
      type: "turn_started", turn_id: "first-turn", thread_id: "server-root",
      client_id: connection.sendMessage.mock.lastCall![5],
    });
    store.handleServerEvent({ type: "token", content: "First reply" });
    const stream = store.streamFor!("test-conversation");
    expect(stream.threadId).toBe("server-root");
    expect(stream.isStreaming).toBe(true);
    expect(stream.streamedContent).toBe("First reply");
  });

  it("delivers a reply to the thread its turn was sent on, not the thread now in view", () => {
    const conv = { ...createMockConversationStore(), activeThreadId: "branch-1" as string | null };
    const conn = createMockConnectionStore();
    const store = createStreamingStore({ conversationStore: conv, connectionStore: conn });

    store.startTurn("On the branch");
    store.handleServerEvent({ type: "turn_started", turn_id: "turn-b", thread_id: "branch-1", client_id: conn.sendMessage.mock.lastCall![5] });
    // The person switches back to the root while the turn runs.
    conv.activeThreadId = null;
    store.handleServerEvent({ type: "token", content: "reply" });
    store.handleServerEvent({ type: "turn_complete", turn_id: "turn-b" });

    expect(conv.appendAssistantMessage).toHaveBeenCalledWith(
      expect.objectContaining({ content: "reply", thread_id: "branch-1" }),
      "test-conversation",
    );
  });

  it("sends the turn on the active branch when the conversation store names one", () => {
    const sentFrames: Array<{ sessionId: string; frame: Record<string, unknown> }> = [];
    const conn = createConnectionStore({
      wsClientFactory: () => {
        let connectedId = "";
        const ws: WebSocketClient = {
          connect: vi.fn((id: string) => { connectedId = id; }),
          disconnect: vi.fn(),
          send: vi.fn((event) => {
            const frame = JSON.parse(JSON.stringify(event)) as Record<string, unknown>;
            if (frame.type === "send_message") {
              sentFrames.push({ sessionId: connectedId, frame });
            }
            return true;
          }),
          onEvent: vi.fn(),
          onStatusChange: vi.fn(),
          hasWaitingFrames: vi.fn(() => false),
          onWaitingOver: vi.fn(),
          onMissing: vi.fn(),
          takeBackMessages: vi.fn(),
        };
        return ws;
      },
    });
    const conv = createMockConversationStore();
    const store = createStreamingStore({
      conversationStore: { ...conv, activeThreadId: "branch-1" },
      connectionStore: conn,
    });

    store.startTurn("Try it this way");

    expect(sentFrames).toEqual([
      {
        sessionId: "test-conversation",
        frame: expect.objectContaining({
          type: "send_message",
          content: "Try it this way",
          thread_id: "branch-1",
          client_id: expect.any(String),
          no_question_shown: true,
        }),
      },
    ]);
    expect(sentFrames[0].frame.answering_approval_id).toBeUndefined();
  });

  it("does not throw when no dependencies are injected", () => {
    const store = createStreamingStore();

    expect(() => store.startTurn("test")).not.toThrow();
    expect(store.isStreaming).toBe(true);
  });
});

// ---------------------------------------------------------------------------
// Token accumulation
// ---------------------------------------------------------------------------

describe("token events", () => {
  it("appends each token to streamedContent", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    store.handleServerEvent({ type: "token", content: "Rust " });
    store.handleServerEvent({ type: "token", content: "is " });
    store.handleServerEvent({ type: "token", content: "fast." });

    expect(store.streamedContent).toBe("Rust is fast.");
  });

  it("accumulates tokens across multiple events without resetting", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    for (const word of ["one", " two", " three"]) {
      store.handleServerEvent({ type: "token", content: word });
    }

    expect(store.streamedContent).toBe("one two three");
  });
});

// ---------------------------------------------------------------------------
// turn_complete
// ---------------------------------------------------------------------------

describe("turn_complete", () => {
  it("sets isStreaming to false", () => {
    const store = createStreamingStore();
    store.startTurn("question");
    store.handleServerEvent({ type: "token", content: "answer" });

    store.handleServerEvent({ type: "turn_complete", turn_id: "t-1" });

    expect(store.isStreaming).toBe(false);
  });

  it("keeps a settled turn in the projection for the conversation that started it", () => {
    let activeConversation = { id: "conv-a", messages: [] };
    const appendAssistantMessage = vi.fn();
    const store = createStreamingStore({
      conversationStore: {
        get activeConversation() {
          return activeConversation;
        },
        appendOptimisticUserMessage: vi.fn(),
        appendAssistantMessage,
      },
    });

    store.startTurn("Question for A");
    store.handleServerEvent({ type: "token", content: "Answer for A" });
    activeConversation = { id: "conv-b", messages: [] };
    store.handleServerEvent({ type: "turn_complete", turn_id: "turn-a" }, "conv-a");

    expect(store.streamFor?.("conv-a").isStreaming).toBe(false);
    expect(store.streamFor?.("conv-b").streamedContent).toBe("");
    expect(appendAssistantMessage).toHaveBeenCalledWith(
      expect.objectContaining({ content: "Answer for A", turn_id: "turn-a" }),
      "conv-a",
    );
  });

  it("keeps concurrent turns in their owning conversation projections", () => {
    let activeConversation = { id: "conv-a", messages: [] };
    const appendAssistantMessage = vi.fn();
    const sentFrames: Array<{ sessionId: string; frame: Record<string, unknown> }> = [];
    const connection = createConnectionStore({
      wsClientFactory: () => {
        let connectedId = "";
        const ws: WebSocketClient = {
          connect: vi.fn((id: string) => { connectedId = id; }),
          disconnect: vi.fn(),
          send: vi.fn((event) => {
            const frame = JSON.parse(JSON.stringify(event)) as Record<string, unknown>;
            if (frame.type === "send_message") {
              sentFrames.push({ sessionId: connectedId, frame });
            }
            return true;
          }),
          onEvent: vi.fn(),
          onStatusChange: vi.fn(),
          hasWaitingFrames: vi.fn(() => false),
          onWaitingOver: vi.fn(),
          onMissing: vi.fn(),
          takeBackMessages: vi.fn(),
        };
        return ws;
      },
    });
    const store = createStreamingStore({
      conversationStore: {
        get activeConversation() {
          return activeConversation;
        },
        appendOptimisticUserMessage: vi.fn(),
        appendAssistantMessage,
      },
      connectionStore: connection,
    });

    store.startTurn("Question for A");
    store.handleServerEvent({ type: "turn_started", turn_id: "turn-a", thread_id: "main-a", client_id: sentFrames.at(-1)!.frame.client_id as string });
    store.handleServerEvent({ type: "token", content: "A first" }, "conv-a");

    activeConversation = { id: "conv-b", messages: [] };
    store.startTurn("Question for B");
    store.handleServerEvent({ type: "turn_started", turn_id: "turn-b", thread_id: "main-b", client_id: sentFrames.at(-1)!.frame.client_id as string });
    store.handleServerEvent({ type: "token", content: "B reply" }, "conv-b");

    expect(store.streamFor?.("conv-a").isStreaming).toBe(true);
    expect(store.streamFor?.("conv-a").streamedContent).toBe("A first");
    expect(store.streamFor?.("conv-b").isStreaming).toBe(true);
    expect(store.streamFor?.("conv-b").streamedContent).toBe("B reply");

    store.handleServerEvent({ type: "turn_complete", turn_id: "turn-b" }, "conv-b");
    expect(appendAssistantMessage).toHaveBeenLastCalledWith(
      expect.objectContaining({ content: "B reply", turn_id: "turn-b" }),
      "conv-b",
    );

    activeConversation = { id: "conv-a", messages: [] };
    store.handleServerEvent({ type: "token", content: " and last" }, "conv-a");
    store.handleServerEvent({ type: "turn_complete", turn_id: "turn-a" }, "conv-a");

    expect(appendAssistantMessage).toHaveBeenLastCalledWith(
      expect.objectContaining({ content: "A first and last", turn_id: "turn-a" }),
      "conv-a",
    );
    expect(sentFrames.at(-1)).toEqual({
      sessionId: "conv-b",
      frame: expect.objectContaining({
        type: "send_message",
        content: "Question for B",
        client_id: expect.any(String),
        no_question_shown: true,
      }),
    });
    expect(sentFrames.at(-1)?.frame.answering_approval_id).toBeUndefined();
  });

  it("resets streamedContent to empty", () => {
    const store = createStreamingStore();
    store.startTurn("question");
    store.handleServerEvent({ type: "token", content: "answer" });

    store.handleServerEvent({ type: "turn_complete", turn_id: "t-1" });

    expect(store.streamedContent).toBe("");
  });

  it("pushes the finalised assistant message to the conversation store", () => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });

    store.startTurn("question");
    store.handleServerEvent({ type: "token", content: "The answer is 42." });
    store.handleServerEvent({ type: "turn_complete", turn_id: "t-1" });

    // First message is the optimistic user turn from startTurn.
    // Second is the assistant turn from turn_complete.
    const messages = conv.getMessages();
    expect(messages).toHaveLength(2);
    const assistant = messages.find((m) => m.role === "assistant");
    expect(assistant).toBeDefined();
    expect(assistant!.content).toBe("The answer is 42.");
    expect(assistant!.turn_id).toBe("t-1");
  });

  it("attaches completed tool calls to the finalised assistant message", () => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });

    store.startTurn("read the file");
    store.handleServerEvent({
      type: "tool_start",
      call_id: "call-1",
      tool: "file_read",
      arguments: { path: "README.md" },
    });
    store.handleServerEvent({
      type: "tool_end",
      call_id: "call-1",
      tool: "file_read",
      result: "contents",
      status: "success",
      duration_ms: 8,
      truncated: false,
      total_bytes: 8,
    });
    store.handleServerEvent({ type: "token", content: "Here is the file." });
    store.handleServerEvent({ type: "turn_complete", turn_id: "t-1" });

    const assistant = conv.getMessages().find((message) => message.role === "assistant");
    expect(assistant?.parts).toEqual([
      {
        type: "tool_call",
        call: expect.objectContaining({
          call_id: "call-1",
          tool: "file_read",
          result: "contents",
          status: "success",
        }),
      },
      { type: "text", text: "Here is the file." },
    ]);
    expect(store.activeToolCalls).toEqual([]);
  });

  it("retains completed tool calls when no assistant text arrived", () => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });

    store.startTurn("read the file");
    store.handleServerEvent({
      type: "tool_start",
      call_id: "call-1",
      tool: "file_read",
      arguments: { path: "README.md" },
    });
    store.handleServerEvent({
      type: "tool_end",
      call_id: "call-1",
      tool: "file_read",
      result: "contents",
      status: "success",
      duration_ms: 8,
      truncated: false,
      total_bytes: 8,
    });
    store.handleServerEvent({ type: "turn_complete", turn_id: "t-1" });

    const assistant = conv.getMessages().find((message) => message.role === "assistant");
    expect(assistant).toEqual(
      expect.objectContaining({
        content: "",
        turn_id: "t-1",
        parts: [{ type: "tool_call", call: expect.objectContaining({ call_id: "call-1" }) }],
      }),
    );
    expect(store.activeToolCalls).toEqual([]);
  });

  it("does not push an empty assistant message when no tokens arrived", () => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });

    store.startTurn("question");
    // No token events — immediate turn_complete (edge case).
    store.handleServerEvent({ type: "turn_complete", turn_id: "t-1" });

    const messages = conv.getMessages();
    const assistantMessages = messages.filter((m) => m.role === "assistant");
    expect(assistantMessages).toHaveLength(0);
  });
});

// ---------------------------------------------------------------------------
// error
// ---------------------------------------------------------------------------

describe("error events", () => {
  it.each(["", "I cannot fulfil that request."])("retains earlier tool calls after Retry when a refusal has text %j", (content) => {
    const conv = createMockConversationStore();
    const conn = createMockConnectionStore();
    const store = createStreamingStore({ conversationStore: conv, connectionStore: conn });

    store.startTurn("read the file");
    store.handleServerEvent({
      type: "tool_start", call_id: "call-1", tool: "file_read",
      arguments: { path: "README.md" },
    });
    store.handleServerEvent({
      type: "tool_end", call_id: "call-1", tool: "file_read",
      result: "contents", status: "success", duration_ms: 8,
      truncated: false, total_bytes: 8,
    });
    store.handleServerEvent({ type: "token", content });
    store.handleServerEvent({ type: "error", code: "provider_refused", message: "The model refused this request." });

    // Retry uses the same startTurn path as the conversation's Retry button.
    store.startTurn("read the file");
    expect(conn.sendMessage).toHaveBeenCalledTimes(2);
    expect(store.activeToolCalls).toEqual([]);
    expect(conv.getMessages().filter(message => message.role === "assistant")).toEqual([
      expect.objectContaining({
        content,
        turn_state: "refused",
        parts: [
          {
            type: "tool_call",
            call: expect.objectContaining({
              call_id: "call-1", tool: "file_read", arguments: { path: "README.md" },
              result: "contents", status: "success",
            }),
          },
          ...(content ? [{ type: "text", text: content }] : []),
        ],
      }),
    ]);
  });

  it("keeps a failed partial response and its tool calls on the same message", () => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });
    store.startTurn("question");
    store.handleServerEvent({ type: "tool_start", call_id: "call-1", tool: "echo", arguments: {} });
    store.handleServerEvent({ type: "token", content: "partial" });
    store.handleServerEvent({ type: "error", code: "agent_error", message: "Model example: provider unavailable" });
    expect(conv.getMessages().find(message => message.role === "assistant")).toMatchObject({
      content: "partial",
      turn_state: "failed",
      parts: [{ type: "tool_call", call: { call_id: "call-1" } }, { type: "text", text: "partial" }],
    });
    expect(store.activeToolCalls).toEqual([]);
  });

  it("keeps a streamed refusal as refused rather than failed", () => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });
    store.startTurn("question");
    store.handleServerEvent({ type: "token", content: "I cannot fulfil that request." });
    store.handleServerEvent({ type: "error", code: "provider_refused", message: "The model refused this request." });
    const reply = conv.getMessages().find(message => message.role === "assistant");
    expect(reply?.turn_state).toBe("refused");
    expect(reply?.content).toBe("I cannot fulfil that request.");
    expect(store.isStreaming).toBe(false);
  });
  it("sets isStreaming to false", () => {
    const store = createStreamingStore();
    store.startTurn("question");
    store.handleServerEvent({ type: "token", content: "partial" });

    store.handleServerEvent({
      type: "error",
      code: "provider_error",
      message: "rate limited",
    });

    expect(store.isStreaming).toBe(false);
  });

  it("records the turnError", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    store.handleServerEvent({
      type: "error",
      code: "provider_error",
      message: "rate limited",
    });

    expect(store.turnError).toEqual({
      code: "provider_error",
      message: "rate limited",
    });
  });

  it("preserves partial response in the conversation store", () => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });

    store.startTurn("question");
    store.handleServerEvent({ type: "token", content: "partial answer" });
    store.handleServerEvent({
      type: "error",
      code: "provider_error",
      message: "oops",
    });

    const assistantMessages = conv
      .getMessages()
      .filter((m) => m.role === "assistant");
    expect(assistantMessages).toHaveLength(1);
    expect(assistantMessages[0].content).toBe("partial answer");
  });

  const offscreenTerminalEvents: ServerEvent[] = [
    { type: "error", code: "provider_error", message: "stopped" },
    { type: "output_schema_failed", failure_message: "Structured output validation failed after 3 attempts: /answer: is required", turn_id: "turn-a", attempts: 1, errors: [] },
    { type: "shutdown", reason: "stopped" },
  ];

  it.each(offscreenTerminalEvents)("settles an off-screen partial response with its owning conversation for %o", (event) => {
    let activeConversation = { id: "conv-a", messages: [] };
    const appendAssistantMessage = vi.fn();
    const store = createStreamingStore({
      conversationStore: {
        get activeConversation() {
          return activeConversation;
        },
        appendOptimisticUserMessage: vi.fn(),
        appendAssistantMessage,
      },
    });

    store.startTurn("Question for A");
    store.handleServerEvent({ type: "token", content: "Partial A" }, "conv-a");
    activeConversation = { id: "conv-b", messages: [] };
    store.handleServerEvent(event, "conv-a");

    expect(appendAssistantMessage).toHaveBeenCalledWith(
      expect.objectContaining({
        content: "Partial A",
        turn_state: event.type === "shutdown" ? "interrupted" : "failed",
      }),
      "conv-a",
    );
    expect(store.streamFor?.("conv-a").streamedContent).toBe("");
    expect(store.streamFor?.("conv-a").isStreaming).toBe(false);
  });

  it("does not push an empty assistant message when no tokens arrived", () => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });

    store.startTurn("question");
    store.handleServerEvent({
      type: "error",
      code: "provider_error",
      message: "oops",
    });

    const assistantMessages = conv
      .getMessages()
      .filter((m) => m.role === "assistant");
    expect(assistantMessages).toHaveLength(0);
  });
});

// ---------------------------------------------------------------------------
// cancelled
// ---------------------------------------------------------------------------

describe("cancelled events", () => {
  it("sets isStreaming to false", () => {
    const store = createStreamingStore();
    store.startTurn("question");
    store.handleServerEvent({ type: "token", content: "partial" });

    store.handleServerEvent({ type: "cancelled", turn_id: "turn-stopped" });

    expect(store.isStreaming).toBe(false);
  });

  it("does not set turnError on cancel", () => {
    const store = createStreamingStore();
    store.startTurn("question");
    store.handleServerEvent({ type: "cancelled", turn_id: "turn-stopped" });

    expect(store.turnError).toBeNull();
  });

  it("preserves partial response in the conversation store", () => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });

    store.startTurn("question");
    store.handleServerEvent({ type: "token", content: "begun answer" });
    store.handleServerEvent({ type: "cancelled", turn_id: "turn-stopped" });

    const assistantMessages = conv
      .getMessages()
      .filter((m) => m.role === "assistant");
    expect(assistantMessages).toHaveLength(1);
    expect(assistantMessages[0].content).toBe("begun answer");
    expect(assistantMessages[0].turn_state).toBe("cancelled");
  });

  it("does not push when cancelled with no content accumulated", () => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });

    store.startTurn("question");
    store.handleServerEvent({ type: "cancelled", turn_id: "turn-stopped" });

    const assistantMessages = conv
      .getMessages()
      .filter((m) => m.role === "assistant");
    expect(assistantMessages).toHaveLength(0);
  });
});

// ---------------------------------------------------------------------------
// cancelTurn
// ---------------------------------------------------------------------------

describe("cancelTurn", () => {
  it("stops the running turn through the gateway's stop route", async () => {
    const conn = createMockConnectionStore();
    const conv = createMockConversationStore();
    const stopTurn = vi.fn(async () => {});
    const store = createStreamingStore({ connectionStore: conn, conversationStore: conv, stopTurn });

    store.startTurn("cancel me");
    await store.cancelTurn();

    expect(stopTurn).toHaveBeenCalledWith("test-conversation");
    expect(store.streamFor("test-conversation").stopRequested).toBe(true);
    store.handleServerEvent({
      type: "queue_drained",
      session_id: "test-conversation",
      turn_id: "next-turn",
      thread_id: "thread",
      queued_ids: [],
    });
    expect(store.streamFor("test-conversation").stopRequested).toBe(false);
    expect(store.isStreaming).toBe(true);
  });

  it("passes a refused stop to the caller and leaves the turn running", async () => {
    const conv = createMockConversationStore();
    const stopTurn = vi.fn(async () => { throw new Error("Nothing is running in this conversation to stop."); });
    const store = createStreamingStore({ connectionStore: createMockConnectionStore(), conversationStore: conv, stopTurn });

    store.startTurn("cancel me");
    await expect(store.cancelTurn()).rejects.toThrow("Nothing is running");

    expect(store.isStreaming).toBe(true);
    expect(store.turnError).toBeNull();
  });

  it("stops helpers that work on after the reply has ended", async () => {
    const stopTurn = vi.fn(async () => {});
    const conv = createMockConversationStore();
    const activeConversation = { ...conv.activeConversation, active_helpers: [activeHelper()] };
    const store = createStreamingStore({ conversationStore: { ...conv, activeConversation }, stopTurn });

    await store.cancelTurn();

    expect(stopTurn).toHaveBeenCalledExactlyOnceWith("test-conversation");
    expect(store.isStreaming).toBe(false);
  });

  it("stops nothing when no turn is running", async () => {
    const stopTurn = vi.fn(async () => {});
    const store = createStreamingStore({ stopTurn });

    await store.cancelTurn();

    expect(stopTurn).not.toHaveBeenCalled();
  });
});

// ---------------------------------------------------------------------------
// activeToolCalls — initial state
// ---------------------------------------------------------------------------

describe("activeToolCalls initial state", () => {
  it("starts as an empty array", () => {
    const store = createStreamingStore();

    expect(store.activeToolCalls).toEqual([]);
  });
});

// ---------------------------------------------------------------------------
// tool_start events
// ---------------------------------------------------------------------------

describe("tool_start events", () => {
  it("adds a new in-progress entry to activeToolCalls", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    store.handleServerEvent({
      type: "tool_start",
      call_id: "c1",
      tool: "read_file",
      arguments: { path: "/tmp/foo" },
    });

    expect(store.activeToolCalls).toHaveLength(1);
    const entry = store.activeToolCalls[0];
    expect(entry.call_id).toBe("c1");
    expect(entry.tool).toBe("read_file");
    expect(entry.arguments).toEqual({ path: "/tmp/foo" });
  });

  it("sets result, status, and duration_ms to null for in-progress calls", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    store.handleServerEvent({
      type: "tool_start",
      call_id: "c1",
      tool: "shell",
      arguments: { command: "ls" },
    });

    const entry = store.activeToolCalls[0];
    expect(entry.result).toBeNull();
    expect(entry.status).toBeNull();
    expect(entry.duration_ms).toBeNull();
  });

  it("accumulates multiple tool_start entries in order", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    store.handleServerEvent({
      type: "tool_start",
      call_id: "c1",
      tool: "read_file",
      arguments: {},
    });
    store.handleServerEvent({
      type: "tool_start",
      call_id: "c2",
      tool: "shell",
      arguments: {},
    });

    expect(store.activeToolCalls).toHaveLength(2);
    expect(store.activeToolCalls[0].call_id).toBe("c1");
    expect(store.activeToolCalls[1].call_id).toBe("c2");
  });
});

// ---------------------------------------------------------------------------
// tool_end events
// ---------------------------------------------------------------------------

describe("tool_end events", () => {
  it("updates the matching entry with result, status, and duration", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    store.handleServerEvent({
      type: "tool_start",
      call_id: "c1",
      tool: "read_file",
      arguments: { path: "/etc/hosts" },
    });
    store.handleServerEvent({
      type: "tool_end",
      call_id: "c1",
      tool: "read_file",
      result: "127.0.0.1 localhost",
      status: "success",
      duration_ms: 42,
      truncated: false,
      total_bytes: null,
    });

    const entry = store.activeToolCalls[0];
    expect(entry.result).toBe("127.0.0.1 localhost");
    expect(entry.status).toBe("success");
    expect(entry.duration_ms).toBe(42);
    expect(entry.truncated).toBe(false);
    expect(entry.total_bytes).toBeNull();
  });

  it("updates only the matching call when multiple are active", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    store.handleServerEvent({
      type: "tool_start",
      call_id: "c1",
      tool: "read_file",
      arguments: {},
    });
    store.handleServerEvent({
      type: "tool_start",
      call_id: "c2",
      tool: "shell",
      arguments: {},
    });
    store.handleServerEvent({
      type: "tool_end",
      call_id: "c1",
      tool: "read_file",
      result: "contents",
      status: "success",
      duration_ms: 10,
      truncated: false,
      total_bytes: 8,
    });

    // c1 is resolved, c2 is still in-progress.
    expect(store.activeToolCalls[0].status).toBe("success");
    expect(store.activeToolCalls[1].status).toBeNull();
  });

  it("handles tool_end with status: 'error'", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    store.handleServerEvent({
      type: "tool_start",
      call_id: "c1",
      tool: "write_file",
      arguments: {},
    });
    store.handleServerEvent({
      type: "tool_end",
      call_id: "c1",
      tool: "write_file",
      result: "Permission denied",
      status: "error",
      duration_ms: 3,
      truncated: false,
      total_bytes: null,
    });

    expect(store.activeToolCalls[0].status).toBe("error");
    expect(store.activeToolCalls[0].result).toBe("Permission denied");
  });

  it("shows a refusal that settled before any tool_start event", () => {
    const store = createStreamingStore();
    store.startTurn("question");
    store.handleServerEvent({
      type: "tool_end",
      call_id: "refused-call",
      tool: "read_file",
      result: "Blocked by a hook",
      status: "error",
      execution: { outcome: "refused", stage: "not_started", completion: "not_run" },
      duration_ms: 5,
      truncated: false,
      total_bytes: null,
    });

    expect(store.activeToolCalls).toHaveLength(1);
    expect(store.activeToolCalls[0]).toMatchObject({
      call_id: "refused-call",
      arguments: null,
      execution: { completion: "not_run" },
      result: "Blocked by a hook",
    });
  });
});

// ---------------------------------------------------------------------------
// turn_complete clears activeToolCalls
// ---------------------------------------------------------------------------

describe("turn_complete and activeToolCalls", () => {
  it("clears activeToolCalls when the turn completes", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    store.handleServerEvent({
      type: "tool_start",
      call_id: "c1",
      tool: "read_file",
      arguments: {},
    });
    store.handleServerEvent({
      type: "tool_end",
      call_id: "c1",
      tool: "read_file",
      result: "data",
      status: "success",
      duration_ms: 10,
      truncated: false,
      total_bytes: null,
    });
    store.handleServerEvent({ type: "turn_complete", turn_id: "t-1" });

    expect(store.activeToolCalls).toEqual([]);
  });
});

// ---------------------------------------------------------------------------
// error/cancelled preserve activeToolCalls
// ---------------------------------------------------------------------------

describe("error preserves activeToolCalls", () => {
  it("keeps activeToolCalls intact when an error occurs mid-turn", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    store.handleServerEvent({
      type: "tool_start",
      call_id: "c1",
      tool: "shell",
      arguments: { command: "ls" },
    });
    store.handleServerEvent({
      type: "error",
      code: "provider_error",
      message: "rate limited",
    });

    // The in-progress tool call should remain so the UI can show what was
    // happening when the error occurred.
    expect(store.activeToolCalls).toHaveLength(1);
    expect(store.activeToolCalls[0].call_id).toBe("c1");
    expect(store.activeToolCalls[0].status).toBeNull();
  });
});

describe("cancelled preserves activeToolCalls", () => {
  it("keeps activeToolCalls intact when the turn is cancelled", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    store.handleServerEvent({
      type: "tool_start",
      call_id: "c1",
      tool: "read_file",
      arguments: {},
    });
    store.handleServerEvent({ type: "cancelled", turn_id: "turn-stopped" });

    expect(store.activeToolCalls).toHaveLength(1);
    expect(store.activeToolCalls[0].call_id).toBe("c1");
    expect(store.activeToolCalls[0].status).toBe("cancelled");
    expect(store.activeToolCalls[0].result).toContain("cancelled");
    expect(store.activeToolCalls[0].result).not.toContain("did not report");
  });
});

// ---------------------------------------------------------------------------
// startTurn clears activeToolCalls from the previous turn
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// shutdown events
// ---------------------------------------------------------------------------

describe("shutdown events", () => {
  it("sets isStreaming to false", () => {
    const store = createStreamingStore();
    store.startTurn("question");
    store.handleServerEvent({ type: "token", content: "partial" });

    store.handleServerEvent({ type: "shutdown", reason: "admin shutdown request" });

    expect(store.isStreaming).toBe(false);
  });

  it("records a turnError with code 'gateway_shutdown' and the reason as the message", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    store.handleServerEvent({ type: "shutdown", reason: "admin shutdown request" });

    expect(store.turnError).toEqual({
      code: "gateway_shutdown",
      message: "admin shutdown request",
    });
  });

  it("leaves the failed reply alone when the gateway shuts down afterwards", () => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });
    const failure = "Structured output validation failed: /answer is required";

    store.startTurn("question");
    store.handleServerEvent({
      type: "tool_start",
      call_id: "call-1",
      tool: "echo",
      arguments: {},
    });
    store.handleServerEvent({
      type: "tool_end",
      call_id: "call-1",
      tool: "echo",
      result: "echoed",
      status: "success",
      duration_ms: 1,
      truncated: false,
    });
    store.handleServerEvent({ type: "token", content: "partial" });
    store.handleServerEvent({
      type: "output_schema_failed",
      failure_message: failure,
      turn_id: "turn-1",
      attempts: 1,
      errors: [{ path: "/answer", message: "is required" }],
    });

    store.handleServerEvent({ type: "shutdown", reason: "admin shutdown request" });

    expect(conv.getMessages().filter((message) => message.role === "assistant")).toEqual([
      expect.objectContaining({ turn_state: "failed", content: "partial" }),
    ]);
    expect(store.turnError).toEqual({ code: "output_schema_failed", message: failure });
  });

  it("preserves partial response in the conversation store", () => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });

    store.startTurn("question");
    store.handleServerEvent({ type: "token", content: "partial" });
    store.handleServerEvent({ type: "shutdown", reason: "admin shutdown request" });

    const assistantMessages = conv
      .getMessages()
      .filter((m) => m.role === "assistant");
    expect(assistantMessages).toHaveLength(1);
    expect(assistantMessages[0].content).toBe("partial");
    expect(assistantMessages[0].turn_state).toBe("interrupted");
  });
});

describe("output_schema_retry events", () => {
  const passages: ServerEvent[] = [
    { type: "reasoning", content: "Which name?" },
    { type: "token", content: '{"wrong":' },
    { type: "token", content: ' "field"}' },
    { type: "output_schema_retry", turn_id: "turn-a", attempt: 1, max_retries: 2, errors: [] },
    { type: "reasoning", content: "It wants a name." },
    { type: "token", content: '{"name": "Alice"}' },
  ];
  const drawn = [
    {
      type: "tool_calls",
      entries: [
        { type: "reasoning", text: "Which name?" },
        { type: "reasoning", text: "It wants a name." },
      ],
    },
    { type: "text", text: '{"name": "Alice"}' },
  ];

  it.each(["live", "replayed"])("starts the reply again and keeps the reasoning, %s", (when) => {
    const store = createStreamingStore();
    store.startTurn("Name?");
    if (when === "replayed") {
      store.handleServerEvent({ type: "turn_replay_started", turn_id: "turn-a" });
    }
    for (const event of passages) store.handleServerEvent(event);
    if (when === "replayed") {
      store.handleServerEvent({ type: "turn_replay_ended", turn_id: "turn-a" });
    }

    expect(store.streamedContent).toBe('{"name": "Alice"}');
    expect(drawingOf(store.parts)).toEqual(drawn);
  });
});

// ---------------------------------------------------------------------------
// output_schema_failed events
// ---------------------------------------------------------------------------

describe("output_schema_failed events", () => {
  it("sets isStreaming to false and records a protocol-facing turn error", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    store.handleServerEvent({
      type: "output_schema_failed", failure_message: "Structured output validation failed after 3 attempts: /answer: is required",
      turn_id: "t-1",
      attempts: 3,
      errors: [{ path: "/answer", message: "is required" }],
    });

    expect(store.isStreaming).toBe(false);
    expect(store.turnError).toEqual({
      code: "output_schema_failed",
      message:
        "Structured output validation failed after 3 attempts: /answer: is required",
    });
  });

  it("keeps the schema failure and tool calls on the reply after the next send", () => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });

    const failureMessage = "Structured output validation failed after 2 attempts: no JSON found in response";
    store.startTurn("question");
    store.handleServerEvent({ type: "token", content: "partial" });
    store.handleServerEvent({ type: "tool_start", call_id: "echo-1", tool: "echo", arguments: {} });
    store.handleServerEvent({
      type: "tool_end", call_id: "echo-1", tool: "echo",
      status: "success", result: "echoed", duration_ms: 1, truncated: false,
    });
    store.handleServerEvent({
      type: "output_schema_failed", failure_message: failureMessage,
      turn_id: "t-1",
      attempts: 2,
      errors: [{ path: "", message: "no JSON found in response" }],
    });

    expect(store.activeToolCalls).toEqual([]);
    store.startTurn("next question");
    expect(store.turnError).toBeNull();

    const assistantMessages = conv
      .getMessages()
      .filter((m) => m.role === "assistant");
    expect(assistantMessages).toHaveLength(1);
    expect(assistantMessages[0]).toMatchObject({
      turn_id: "t-1",
      turn_state: "failed",
      content: "partial",
      failure_message: failureMessage,
      parts: [
        { type: "text", text: "partial" },
        { type: "tool_call", call: { call_id: "echo-1", status: "success", result: "echoed" } },
      ],
    });
  });
});

// ---------------------------------------------------------------------------
// context_assembled events
// ---------------------------------------------------------------------------

describe("context_assembled events", () => {
  const report = {
    assembly_name: "default",
    elements: [],
    total_tokens: 0,
    budget: null,
    budget_remaining: null,
    compaction_applied: [],
    warnings: [],
    errors: [],
    declared_omissions: [],
    duration: { secs: 0, nanos: 0 },
  };

  it("does not throw or crash the streaming store", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    expect(() =>
      store.handleServerEvent({
        type: "context_assembled",
        turn_id: "t-1",
        report,
      }),
    ).not.toThrow();
  });

  it("does not change isStreaming state", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    store.handleServerEvent({
      type: "context_assembled",
      turn_id: "t-1",
      report,
    });

    // Assembly reporting does not affect the streaming lifecycle.
    expect(store.isStreaming).toBe(true);
  });
});

// ---------------------------------------------------------------------------
// provider retry events
// ---------------------------------------------------------------------------

describe("provider retry events", () => {
  it("records live retry wait progress", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    store.handleServerEvent({
      type: "provider_retry_started",
      turn_id: "t-1",
      attempt: 2,
      max_retries: 3,
      provider: "anthropic",
      wait_ms: 4_000,
    });

    expect(store.providerRetry).toEqual({
      turn_id: "t-1",
      attempt: 2,
      max_retries: 3,
      provider: "anthropic",
      wait_ms: 4_000,
      status: "waiting",
    });
  });

  it("clears retry progress when a turn completes", () => {
    const store = createStreamingStore();
    store.startTurn("question");

    store.handleServerEvent({
      type: "provider_retry_started",
      turn_id: "t-1",
      attempt: 1,
      max_retries: 3,
      provider: "openai",
      wait_ms: 500,
    });
    store.handleServerEvent({ type: "turn_complete", turn_id: "t-1" });

    expect(store.providerRetry).toBeNull();
  });
});

describe("startTurn clears activeToolCalls", () => {
  it("resets activeToolCalls when a new turn begins", () => {
    const store = createStreamingStore();

    // First turn — generates a tool call, then errors out.
    store.startTurn("first question");
    store.handleServerEvent({
      type: "tool_start",
      call_id: "c1",
      tool: "shell",
      arguments: {},
    });
    store.handleServerEvent({
      type: "error",
      code: "provider_error",
      message: "oops",
    });
    expect(store.activeToolCalls).toHaveLength(1);

    // Second turn — should start with a clean slate.
    store.startTurn("second question");
    expect(store.activeToolCalls).toEqual([]);
  });
});

// ---------------------------------------------------------------------------
// withConversationAutoCreate
// ---------------------------------------------------------------------------
// The wrapper handed to the composer: startTurn with no conversation in scope
// creates one first, then dispatches through the wrapped store.

describe("withConversationAutoCreate", () => {
  function createWrappedStore(activeId: string | null = null) {
    const conversation = createMockConversationStore();
    const connection = createMockConnectionStore();
    const base = createStreamingStore({
      conversationStore: {
        ...conversation,
        get activeConversation() {
          return activeId === null ? null : { ...conversation.activeConversation, id: activeId };
        },
      },
      connectionStore: connection,
    });

    // Deferred so tests control exactly when creation settles.
    let settleCreate!: (result: ConversationCreation) => void;
    const createConversation = vi.fn(
      () =>
        new Promise<ConversationCreation>((resolve) => {
          settleCreate = resolve;
        }),
    );

    const store = withConversationAutoCreate(base, {
      activeConversationId: () => activeId,
      createConversation,
    });

    return {
      store,
      base,
      connection,
      createConversation,
      select: (id: string) => { activeId = id; },
      settleCreate: (result: ConversationCreation) => {
        if (result.status === "created") activeId = result.id;
        settleCreate(result);
      },
    };
  }

  it("delegates directly when a conversation is active", () => {
    const sentFrames: Array<{ sessionId: string; frame: Record<string, unknown> }> = [];
    const wireConnection = createConnectionStore({
      wsClientFactory: () => {
        let connectedId = "";
        const ws: WebSocketClient = {
          connect: vi.fn((id: string) => { connectedId = id; }),
          disconnect: vi.fn(),
          send: vi.fn((event) => {
            const frame = JSON.parse(JSON.stringify(event)) as Record<string, unknown>;
            if (frame.type === "send_message") {
              sentFrames.push({ sessionId: connectedId, frame });
            }
            return true;
          }),
          onEvent: vi.fn(),
          onStatusChange: vi.fn(),
          hasWaitingFrames: vi.fn(() => false),
          onWaitingOver: vi.fn(),
          onMissing: vi.fn(),
          takeBackMessages: vi.fn(),
        };
        return ws;
      },
    });
    const conversation = createMockConversationStore();
    const base = createStreamingStore({
      conversationStore: {
        ...conversation,
        get activeConversation() {
          return { ...conversation.activeConversation, id: "test-conversation" };
        },
      },
      connectionStore: wireConnection,
    });
    const createConversation = vi.fn();
    const store = withConversationAutoCreate(base, {
      activeConversationId: () => "test-conversation",
      createConversation,
    });

    store.startTurn("hello", "model-a");

    expect(createConversation).not.toHaveBeenCalled();
    expect(sentFrames).toEqual([
      {
        sessionId: "test-conversation",
        frame: expect.objectContaining({
          type: "send_message",
          content: "hello",
          selected_model_id: "model-a",
          client_id: expect.any(String),
          no_question_shown: true,
        }),
      },
    ]);
    expect(sentFrames[0].frame.answering_approval_id).toBeUndefined();
  });

  it("creates a conversation first when none is active, then starts the turn", async () => {
    let activeId: string | null = null;
    const sentFrames: Array<{ sessionId: string; frame: Record<string, unknown> }> = [];
    const wireConnection = createConnectionStore({
      wsClientFactory: () => {
        let connectedId = "";
        const ws: WebSocketClient = {
          connect: vi.fn((id: string) => { connectedId = id; }),
          disconnect: vi.fn(),
          send: vi.fn((event) => {
            const frame = JSON.parse(JSON.stringify(event)) as Record<string, unknown>;
            if (frame.type === "send_message") {
              sentFrames.push({ sessionId: connectedId, frame });
            }
            return true;
          }),
          onEvent: vi.fn(),
          onStatusChange: vi.fn(),
          hasWaitingFrames: vi.fn(() => false),
          onWaitingOver: vi.fn(),
          onMissing: vi.fn(),
          takeBackMessages: vi.fn(),
        };
        return ws;
      },
    });
    const setStreamActiveSpy = vi.spyOn(wireConnection, "setStreamActive");
    const conversation = createMockConversationStore();
    const base = createStreamingStore({
      conversationStore: {
        ...conversation,
        get activeConversation() {
          return activeId === null ? null : { ...conversation.activeConversation, id: activeId };
        },
      },
      connectionStore: wireConnection,
    });
    let settleCreate!: (result: ConversationCreation) => void;
    const createConversation = vi.fn(
      () =>
        new Promise<ConversationCreation>((resolve) => {
          settleCreate = resolve;
        }),
    );
    const store = withConversationAutoCreate(base, {
      activeConversationId: () => activeId,
      createConversation,
    });

    store.startTurn("first message", "model-a", "researcher", "high");

    // Dispatch must wait for the conversation to exist.
    expect(createConversation).toHaveBeenCalledWith("model-a", "researcher", "high");
    expect(sentFrames).toHaveLength(0);

    activeId = "conv-9";
    settleCreate({ status: "created", id: "conv-9" });
    await vi.waitFor(() =>
      expect(sentFrames).toEqual([
        {
          sessionId: "conv-9",
          frame: expect.objectContaining({
            type: "send_message",
            content: "first message",
            selected_model_id: "model-a",
            client_id: expect.any(String),
            no_question_shown: true,
          }),
        },
      ]),
    );
    expect(sentFrames[0].frame.answering_approval_id).toBeUndefined();
    expect(base.streamFor?.("conv-9").isStreaming).toBe(true);
    expect(setStreamActiveSpy).toHaveBeenCalledWith("conv-9", true);
  });

  it("reports streaming during the creation window and ignores a second send", async () => {
    const { store, createConversation, settleCreate } = createWrappedStore();

    store.startTurn("first");
    expect(store.isStreaming).toBe(true);

    // A second send while creation is in flight must not fork a second
    // conversation.
    store.startTurn("second");
    expect(createConversation).toHaveBeenCalledTimes(1);

    settleCreate({ status: "created", id: "conv-9" });
    await vi.waitFor(() => expect(store.isStreaming).toBe(true));
  });

  it("surfaces a failed creation as a turn error carrying the content", async () => {
    const { store, connection, settleCreate } = createWrappedStore();

    store.startTurn("precious words");
    settleCreate({ status: "failed" });

    await vi.waitFor(() => {
      expect(store.turnError).not.toBeNull();
    });
    expect(store.turnError?.code).toBe("conversation_create_failed");
    // The composer cleared its draft on send — the error echoes the content
    // back so it isn't lost.
    expect(store.turnError?.message).toContain("precious words");
    expect(store.isStreaming).toBe(false);
    expect(connection.sendMessage).not.toHaveBeenCalled();
  });

  it.each(["created", "left"] as const)(
    "sends a new conversation's prompt to that conversation when another has been selected meanwhile (%s)",
    async (status) => {
      const { store, base, connection, select, settleCreate } = createWrappedStore();
      const sending = store.startTurn("first prompt");
      if (status === "left") select("destination");
      settleCreate({ status, id: "new-conversation" });
      select("destination");

      // No conversation came into view for it.
      await expect(sending).resolves.toBeNull();
      expect(connection.sendMessage).toHaveBeenCalledOnce();
      expect(connection.sendMessage.mock.lastCall!.slice(0, 2)).toEqual(["new-conversation", "first prompt"]);
      expect(base.turnError).toBeNull();
    },
  );

  it("leaves unsent a message stopped while its conversation was being made, once the person has left it", async () => {
    const { store, connection, select, settleCreate } = createWrappedStore();
    const sending = store.startTurn("first prompt");
    const stopping = store.cancelTurn();
    select("destination");
    settleCreate({ status: "left", id: "new-conversation" });

    await expect(sending).resolves.toBeNull();
    await stopping;
    expect(connection.sendMessage).not.toHaveBeenCalled();
  });
});


describe("output-limit completion", () => {
  it("keeps streamed partial work incomplete when the provider reaches its limit", () => {
    const conversations = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conversations });
    store.handleServerEvent({ type: "token", content: "The answer ends at a" });
    store.handleServerEvent(JSON.parse('{"type":"turn_complete","turn_id":"limited-turn","incomplete_reason":"max_tokens"}'));
    expect(conversations.getMessages()[0].turn_state).toBe("incomplete");
    expect(conversations.getMessages()[0].content).toBe("The answer ends at a");
    expect(store.isStreaming).toBe(false);
  });
});

describe("interrupted turns", () => {
  it.each([
    ["approval_timeout", "approval timed out before tool execution; turn interrupted", "partial answer"],
    ["approval_timeout", "approval timed out before tool execution; turn interrupted", ""],
    ["turn_interrupted", "the gateway shut down while the turn ran", "partial answer"],
    ["turn_interrupted", "the gateway shut down while the turn ran", ""],
  ])("keeps the interrupted state for %s (%s) with partial content %j", (code, message, content) => {
    const conv = createMockConversationStore();
    const settleUnansweredRequest = vi.fn();
    const store = createStreamingStore({ conversationStore: { ...conv, settleUnansweredRequest } });
    store.startTurn("Use echo");
    store.handleServerEvent({ type: "request_recorded", session_id: "test-conversation", message: {
      id: "request-1", client_id: store.streamFor("test-conversation").unansweredRequest!, role: "user",
      content: "Use echo", timestamp: "2026-12-26T00:00:00Z", turn_id: "turn-1", turn_state: "processing",
    } } as ServerEvent);
    if (content) store.handleServerEvent({ type: "token", content });
    store.handleServerEvent({ type: "error", code, message });
    if (content) {
      expect(conv.getMessages().find((m) => m.role === "assistant")?.turn_state).toBe("interrupted");
    } else {
      expect(settleUnansweredRequest).toHaveBeenCalledWith({ turn_state: "interrupted", tool_calls: [], thread_id: null }, "test-conversation");
    }
    expect(store.turnError?.message).toBe(message);
    expect(store.isStreaming).toBe(false);
  });
});

describe("errors that end no turn", () => {
  it.each(["request_failed", "invalid_frame"])("leaves the running request and its stream alone for %s", (code) => {
    const conv = createMockConversationStore();
    const settleUnansweredRequest = vi.fn();
    const store = createStreamingStore({ conversationStore: { ...conv, settleUnansweredRequest } });
    store.startTurn("Long task");
    store.handleServerEvent({ type: "error", code, message: "The message could not be queued." });
    expect(settleUnansweredRequest).not.toHaveBeenCalled();
    expect(store.isStreaming).toBe(true);
    expect(store.turnError?.message).toBe("The message could not be queued.");
    store.handleServerEvent({ type: "token", content: "still answering" });
    expect(store.streamedContent).toBe("still answering");
  });
});

describe("a message the page could not send", () => {
  const reason = "Your message was not sent, because this page could not connect to the gateway.";

  it("is given back beside a turn this tab only reads, which stands", () => {
    const messages: MessageView[] = [{ role: "user", origin: "user", content: "Long task", timestamp: "2026-10-20T10:00:00Z", turn_state: "processing" }];
    const settleUnansweredRequest = vi.fn();
    const sendMessage = vi.fn();
    const store = createStreamingStore({
      conversationStore: {
        activeConversation: { id: "other-tab", messages },
        appendOptimisticUserMessage: vi.fn(), appendAssistantMessage: vi.fn(), settleUnansweredRequest,
      },
      connectionStore: { sendMessage },
    });
    store.startTurn("Follow-up");
    expect(sendMessage).toHaveBeenCalled();
    store.handleServerEvent({
      type: "message_refused", client_id: sendMessage.mock.lastCall![5], code: "not_connected", message: reason,
    }, "other-tab");
    expect(settleUnansweredRequest).not.toHaveBeenCalled();
    const stream = store.streamFor("other-tab");
    expect(stream.isStreaming).toBe(true);
    expect(stream.turnError).toBeNull();
    expect(stream.waitingSends).toEqual([]);
    expect(stream.refusedSends).toEqual([expect.objectContaining({ content: "Follow-up", reason })]);
  });

  it("is given back where it would have started a turn, and no turn is shown as failed", () => {
    const conv = createMockConversationStore();
    const settleUnansweredRequest = vi.fn();
    const discardOptimisticRequest = vi.fn();
    const connection = createMockConnectionStore();
    const store = createStreamingStore({
      conversationStore: { ...conv, settleUnansweredRequest, discardOptimisticRequest },
      connectionStore: connection,
    });
    store.startTurn("question");
    const clientId = connection.sendMessage.mock.lastCall![5];
    store.handleServerEvent({ type: "message_refused", client_id: clientId, code: "not_connected", message: reason });
    expect(store.isStreaming).toBe(false);
    expect(store.turnError).toBeNull();
    expect(settleUnansweredRequest).not.toHaveBeenCalled();
    expect(discardOptimisticRequest).toHaveBeenCalledWith(clientId, "test-conversation");
    expect(store.streamFor("test-conversation").refusedSends).toEqual([
      expect.objectContaining({ client_id: clientId, content: "question", reason }),
    ]);
  });
});

describe("gateway shutdown", () => {
  it("settles a recorded unanswered request as interrupted, as the gateway records it", () => {
    const conv = createMockConversationStore();
    const settleUnansweredRequest = vi.fn();
    const store = createStreamingStore({ conversationStore: { ...conv, settleUnansweredRequest } });
    store.startTurn("question");
    const clientId = store.streamFor("test-conversation").unansweredRequest!;
    store.handleServerEvent({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: clientId });
    store.handleServerEvent({
      type: "request_recorded",
      session_id: "test-conversation",
      message: {
        id: "msg-1",
        position: 1,
        client_id: clientId,
        thread_id: "root-1",
        turn_id: "turn-1",
        role: "user",
        origin: "user",
        content: "question",
        attachments: [],
        timestamp: "2026-12-26T00:00:00Z",
        turn_state: "pending",
        parts: [],
        failure_message: null,
        step_failure_notices: [],
      },
    });
    store.handleServerEvent({ type: "shutdown", reason: "admin shutdown request" });
    expect(settleUnansweredRequest).toHaveBeenCalledWith({ turn_state: "interrupted", tool_calls: [], thread_id: "root-1" }, "test-conversation");
  });

  it("keeps a message and its picture when shutdown arrives after turn_started but before request_recorded", () => {
    const conv = createMockConversationStore();
    const settleUnansweredRequest = vi.fn();
    const discardOptimisticRequest = vi.fn();
    const kept = new Map<string, KeptSend>();
    const picture = { kind: "image_url" as const, url: "data:image/png;base64,aGVsbG8=" };
    const store = createStreamingStore({
      conversationStore: { ...conv, settleUnansweredRequest, discardOptimisticRequest },
      keptSends: { put: (send) => kept.set(send.client_id, send), remove: (clientId) => kept.delete(clientId) },
    });
    store.startTurn("with a picture during admission", null, null, null, [picture]);
    const clientId = store.streamFor("test-conversation").unansweredRequest!;
    store.handleServerEvent({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: clientId });

    // TurnStarted alone must not drop the kept send before storage confirms it.
    expect(kept.get(clientId)).toEqual(expect.objectContaining({
      client_id: clientId,
      content: "with a picture during admission",
      attachments: [picture],
      state: "written",
    }));

    store.handleServerEvent({ type: "shutdown", reason: "gateway shutdown signal" });

    expect(settleUnansweredRequest).not.toHaveBeenCalled();
    expect(discardOptimisticRequest).toHaveBeenCalledWith(clientId, "test-conversation");
    expect(store.turnError).toBeNull();
    expect(store.isStreaming).toBe(false);
    expect(kept.get(clientId)).toEqual(expect.objectContaining({
      client_id: clientId,
      content: "with a picture during admission",
      attachments: [picture],
      state: "written",
    }));
    expect(store.streamFor("test-conversation").waitingSends).toEqual([
      expect.objectContaining({ client_id: clientId, content: "with a picture during admission", attachments: [picture] }),
    ]);
  });

  const ENDINGS = [
    [{ type: "cancelled", turn_id: "turn-1" }, "its turn was stopped first", null],
    [{ type: "turn_interrupted", turn_id: "turn-1", code: "gateway_shutdown", message: "The gateway shut down while the turn was running." },
      "its turn was interrupted first", null],
    [{ type: "turn_failed", turn_id: "turn-1", code: "agent_error", message: "blocked by a hook" },
      "its turn failed first", "blocked by a hook"],
  ] as const;

  function sendWithPicture(content: string) {
    const conv = createMockConversationStore();
    const settleUnansweredRequest = vi.fn();
    const discardOptimisticRequest = vi.fn();
    const kept = new Map<string, KeptSend>();
    const picture = { kind: "image_url" as const, url: "data:image/png;base64,aGVsbG8=" };
    const store = createStreamingStore({
      conversationStore: { ...conv, settleUnansweredRequest, discardOptimisticRequest },
      keptSends: { put: (send) => kept.set(send.client_id, send), remove: (clientId) => kept.delete(clientId) },
    });
    store.startTurn(content, null, null, null, [picture]);
    const clientId = store.streamFor("test-conversation").unansweredRequest!;
    store.handleServerEvent({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: clientId });
    return { store, kept, picture, clientId, settleUnansweredRequest, discardOptimisticRequest };
  }

  it.each(ENDINGS)("gives back a message and its picture where $type comes before the gateway holds it", (ending, because, cause) => {
    const { store, kept, picture, clientId, settleUnansweredRequest, discardOptimisticRequest } =
      sendWithPicture("ended in a hook");

    store.handleServerEvent({ ...ending } as ServerEvent);

    expect(settleUnansweredRequest).not.toHaveBeenCalled();
    expect(discardOptimisticRequest).toHaveBeenCalledWith(clientId, "test-conversation");
    expect(store.isStreaming).toBe(false);
    expect(store.turnError?.message ?? null).toBe(cause);
    const held = expect.objectContaining({ client_id: clientId, content: "ended in a hook", attachments: [picture] });
    expect(kept.get(clientId)).toEqual(held);
    expect(store.streamFor("test-conversation").waitingSends).toEqual([held]);

    store.reconcileWaitingSends("test-conversation", null, [], [], new Set([clientId]));
    expect(kept.get(clientId)).toEqual(held);
    expect(store.streamFor("test-conversation").waitingSends).toEqual([expect.objectContaining({
      client_id: clientId, attachments: [picture], unconfirmed: `Your message was not sent, because ${because}.`,
    })]);
  });

  it.each(ENDINGS)("lets go of a message the gateway holds, where $type comes after", (ending) => {
    const { store, kept, picture, clientId } = sendWithPicture("held by the gateway");
    store.handleServerEvent({ type: "request_recorded", session_id: "test-conversation", message: {
      id: "request-1", client_id: clientId, role: "user", content: "held by the gateway", attachments: [picture],
      timestamp: "2026-12-26T00:00:00Z", turn_id: "turn-1", turn_state: "processing",
    } } as ServerEvent);
    expect(kept.size).toBe(0);

    store.handleServerEvent({ ...ending } as ServerEvent);
    expect(store.isStreaming).toBe(false);
    expect(store.streamFor("test-conversation").waitingSends).toEqual([]);
    expect(store.givenBackIn).toEqual([]);
  });

  it("marks an unrecorded turn unconfirmed after reconnect when the gateway no longer runs it", () => {
    const conv = createMockConversationStore();
    const discardOptimisticRequest = vi.fn();
    const kept = new Map<string, KeptSend>();
    const picture = { kind: "image_url" as const, url: "data:image/png;base64,aGVsbG8=" };
    const store = createStreamingStore({
      conversationStore: { ...conv, discardOptimisticRequest },
      keptSends: { put: (send) => kept.set(send.client_id, send), remove: (clientId) => kept.delete(clientId) },
    });
    store.startTurn("killed in hook", null, null, null, [picture]);
    const clientId = store.streamFor("test-conversation").unansweredRequest!;
    store.handleServerEvent({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: clientId });

    // Reconnect finds no running turn on the gateway and no recorded message.
    store.handleServerEvent({
      type: "attached",
      channels: [],
      heartbeat_interval_ms: 5_000,
      silence_limit_ms: 15_000,
      running_turn_id: null,
    });
    store.reconcileAfterReconnect(store.activeTurnGeneration, "test-conversation", [], [], true);

    expect(discardOptimisticRequest).toHaveBeenCalledWith(clientId, "test-conversation");
    expect(store.isStreaming).toBe(false);
    expect(store.streamFor("test-conversation").waitingSends).toEqual([
      expect.objectContaining({
        client_id: clientId,
        content: "killed in hook",
        attachments: [picture],
        unconfirmed: "This message did not arrive: Swage has no record of it.",
      }),
    ]);
  });

  it("keeps an unacknowledged first message instead of marking it interrupted when shutdown arrives first", () => {
    const conv = createMockConversationStore();
    const settleUnansweredRequest = vi.fn();
    const discardOptimisticRequest = vi.fn();
    const kept = new Map<string, KeptSend>();
    const store = createStreamingStore({
      conversationStore: { ...conv, settleUnansweredRequest, discardOptimisticRequest },
      keptSends: { put: (send) => kept.set(send.client_id, send), remove: (clientId) => kept.delete(clientId) },
    });
    store.startTurn("sent while shutting down");
    const clientId = store.streamFor("test-conversation").unansweredRequest!;

    store.handleServerEvent({ type: "shutdown", reason: "gateway shutdown signal" });

    expect(settleUnansweredRequest).not.toHaveBeenCalled();
    expect(discardOptimisticRequest).toHaveBeenCalledWith(clientId, "test-conversation");
    expect(store.turnError).toBeNull();
    expect(store.isStreaming).toBe(false);
    expect(kept.get(clientId)).toEqual(expect.objectContaining({
      client_id: clientId,
      content: "sent while shutting down",
      state: "written",
    }));
    expect(store.streamFor("test-conversation").waitingSends).toEqual([
      expect.objectContaining({ client_id: clientId, content: "sent while shutting down" }),
    ]);
  });

  it("keeps a partial reply as interrupted", () => {
    const conv = createMockConversationStore();
    const store = createStreamingStore({ conversationStore: conv });
    store.startTurn("question");
    store.handleServerEvent({ type: "token", content: "partial" });
    store.handleServerEvent({ type: "shutdown", reason: "admin shutdown request" });
    expect(conv.getMessages().find((m) => m.role === "assistant")?.turn_state).toBe("interrupted");
  });
});

describe("opened delegated view settlement", () => {
  it.each([
    [{ type: "turn_complete", turn_id: "child-turn" } as const, "completed"],
    [{ type: "error", code: "agent_error", message: "child failed" } as const, "failed"],
  ])("settles the loaded processing request on %s", (event, expected) => {
    const messages: MessageView[] = [{ role: "user", origin: "user", content: "Delegated request", timestamp: "2026-10-20T10:00:00Z", turn_id: "child-turn", turn_state: "processing" }];
    const store = createStreamingStore({ conversationStore: {
      activeConversation: { id: "child", messages },
      appendOptimisticUserMessage: vi.fn(), appendAssistantMessage: vi.fn(),
      settleUnansweredRequest: (ending) => { Object.assign(messages[0], ending); },
    } });
    expect(store.streamFor!("child").isStreaming).toBe(true);
    store.handleServerEvent(event, "child");
    expect(store.streamFor!("child").isStreaming).toBe(false);
    expect(messages[0].turn_state).toBe(expected);
  });

  it("reads a loaded request the gateway has recorded but not yet started as running", () => {
    const messages: MessageView[] = [{ role: "user", origin: "user", content: "Request", timestamp: "2026-10-20T10:00:00Z", turn_state: "pending" }];
    const store = createStreamingStore({ conversationStore: {
      activeConversation: { id: "other-tab", messages },
      appendOptimisticUserMessage: vi.fn(), appendAssistantMessage: vi.fn(),
    } });
    expect(store.streamFor!("other-tab").isStreaming).toBe(true);
  });
});

describe("approval card", () => {
  const question = (approval_id: string, tool: string): Extract<ServerEvent, { type: "approval_required" }> => ({
    type: "approval_required", approval_id, turn_id: "turn", agent_id: "gateway",
    subject: { kind: "tool_call", tool }, offered: ["once"], tool_name: tool,
    prompt: `Approval required to execute tool: ${tool}`, timeout_policy: "reject",
  });

  it("keeps the next question's card when a repeated answer to the last one arrives", () => {
    const store = createStreamingStore();
    store.handleServerEvent(question("first", "file_write"));
    store.handleServerEvent({ type: "approval_confirmed", approval_id: "first", decision: "approved" });
    store.handleServerEvent(question("second", "shell"));
    store.handleServerEvent({ type: "approval_confirmed", approval_id: "first", decision: "approved" });
    expect(store.pendingApproval?.approval_id).toBe("second");
    store.handleServerEvent({ type: "approval_confirmed", approval_id: "second", decision: "approved" });
    expect(store.pendingApproval).toBeNull();
  });

  const actionQuestion = (approval_id: string, message_id: string): Extract<ServerEvent, { type: "approval_required" }> => ({
    type: "approval_required", approval_id,
    reply_action: { invocation_id: `${approval_id}-action`, message_id },
    agent_id: "gateway", subject: { kind: "location", path: "/outside", access: "write" },
    offered: ["once"], tool_name: "file_write",
    prompt: "Plugin reply-notes asks to write location: /outside", timeout_policy: "reject",
  });

  it("shows each reply action's question in turn, hiding none behind a later one", () => {
    const store = createStreamingStore();
    store.handleServerEvent(actionQuestion("notes", "first-reply"));
    store.handleServerEvent(actionQuestion("python", "second-reply"));
    expect(store.pendingApproval?.approval_id).toBe("notes");
    store.handleServerEvent({ type: "approval_confirmed", approval_id: "python", decision: "rejected" });
    expect(store.pendingApproval?.approval_id).toBe("notes");
    store.handleServerEvent({ type: "approval_confirmed", approval_id: "notes", decision: "approved" });
    expect(store.pendingApproval).toBeNull();
  });

  const conversationQuestion = (subject: { kind: "tool_call"; tool: string } | { kind: "unrestricted" }):
    Extract<ServerEvent, { type: "approval_required" }> => ({
    type: "approval_required", approval_id: "left", session_id: "conv", agent_id: "gateway",
    subject, offered: ["once"], prompt: "May the agent run this?", timeout_policy: "reject",
  });

  it("shows a question the conversation keeps, with no turn waiting on it", () => {
    const store = createStreamingStore();
    store.handleServerEvent(conversationQuestion({ kind: "tool_call", tool: "shell" }), "conv");
    expect(store.streamFor!("conv").pendingApproval?.approval_id).toBe("left");
    expect(store.streamFor!("conv").turnAwaitingAnswer).toBe(false);
  });

  it("shows questions blocking a turn first, in the order asked", () => {
    const store = createStreamingStore();
    store.handleServerEvent(conversationQuestion({ kind: "tool_call", tool: "shell" }), "conv");
    store.handleServerEvent(question("first", "file_write"), "conv");
    store.handleServerEvent(question("second", "shell"), "conv");
    expect(store.streamFor!("conv").pendingApproval?.approval_id).toBe("first");
    for (const approval_id of ["first", "second"]) {
      store.handleServerEvent({ type: "approval_confirmed", approval_id, decision: "approved" }, "conv");
    }
    expect(store.streamFor!("conv").pendingApproval?.approval_id).toBe("left");
  });

  it("keeps a question its turn went on without when that turn ends", () => {
    const store = createStreamingStore();
    store.handleServerEvent(question("left", "shell"), "conv");
    store.handleServerEvent(conversationQuestion({ kind: "tool_call", tool: "shell" }), "conv");
    expect(store.streamFor!("conv").turnAwaitingAnswer).toBe(false);
    store.handleServerEvent({ type: "cancelled", turn_id: "turn" }, "conv");
    expect(store.streamFor!("conv").pendingApproval?.approval_id).toBe("left");
  });

  it("leaves a switch asked for at the Permissions control to that control", () => {
    const store = createStreamingStore();
    store.handleServerEvent(conversationQuestion({ kind: "unrestricted" }), "conv");
    expect(store.streamFor!("conv").pendingApproval).toBeNull();
  });

  it("takes back a message that answered the question that waited", () => {
    const discardOptimisticRequest = vi.fn();
    const appendOptimisticUserMessage = vi.fn();
    const kept = new Set<string>();
    const store = createStreamingStore({ keptSends: {
      put: (send) => kept.add(send.client_id), remove: (clientId) => kept.delete(clientId),
    }, conversationStore: {
      get activeConversation() { return { id: "conv", messages: [] }; },
      appendOptimisticUserMessage, appendAssistantMessage: () => {}, discardOptimisticRequest,
    } });
    store.handleServerEvent(conversationQuestion({ kind: "tool_call", tool: "shell" }), "conv");
    store.startTurn("allow it for this topic");
    const { client_id } = appendOptimisticUserMessage.mock.calls[0][0];
    expect(kept).toEqual(new Set([client_id]));
    store.handleServerEvent({
      type: "message_answered", client_id, approval_id: "left", allowed: true, scope: "topic",
    }, "conv");
    expect(discardOptimisticRequest).toHaveBeenCalledWith(client_id, "conv");
    expect(store.streamFor!("conv").pendingApproval).toBeNull();
    expect(store.streamFor!("conv").isStreaming).toBe(false);
    expect(kept.size).toBe(0);
  });

  it("keeps a reply action's question when a cancelled turn's question goes", () => {
    const store = createStreamingStore();
    store.handleServerEvent(actionQuestion("notes", "reply"));
    store.handleServerEvent(question("turn-question", "shell"));
    store.handleServerEvent({ type: "cancelled", turn_id: "turn" });
    expect(store.pendingApproval?.approval_id).toBe("notes");
    expect(store.turnAwaitingAnswer).toBe(false);
  });

  it("holds the running turn only for its own question", () => {
    const store = createStreamingStore();
    store.handleServerEvent(actionQuestion("notes", "reply"));
    expect(store.pendingApproval?.approval_id).toBe("notes");
    expect(store.turnAwaitingAnswer).toBe(false);
    store.handleServerEvent(question("turn-question", "shell"));
    expect(store.pendingApproval?.approval_id).toBe("turn-question");
    expect(store.turnAwaitingAnswer).toBe(true);
    store.handleServerEvent({ type: "approval_confirmed", approval_id: "turn-question", decision: "approved" });
    expect(store.turnAwaitingAnswer).toBe(false);
  });

  it.each([
    ["a reply action's question leaves the send unconfirmed", actionQuestion("notes", "reply"), false],
    ["an unrelated turn question leaves the send unconfirmed", question("other-question", "shell"), false],
    ["a turn receipt confirms the send while its question waits", question("turn-question", "shell"), true],
  ])("%s", (_, asked, received) => {
    const messages: MessageView[] = [{
      role: "assistant", content: "Earlier reply", timestamp: "2026-12-02T08:00:00Z",
      turn_state: "completed", turn_id: "earlier-turn",
    }];
    const appendOptimisticUserMessage = vi.fn();
    const store = createStreamingStore({ conversationStore: {
      get activeConversation() { return { id: "conv-1", messages }; },
      appendOptimisticUserMessage, appendAssistantMessage: () => {},
    } });
    store.startTurn("A request the socket may have lost");
    const generation = store.activeTurnGeneration;
    if (received) {
      store.handleServerEvent({
        type: "turn_started", turn_id: "turn", thread_id: "root",
        client_id: appendOptimisticUserMessage.mock.calls[0][0].client_id,
      }, "conv-1");
    }
    store.handleServerEvent(asked, "conv-1");
    store.reconcileAfterReconnect(generation, "conv-1", messages, [], true);
    const flagged = store.streamFor("conv-1").waitingSends.some((send) => Boolean(send.unconfirmed));
    expect(flagged).toBe(!received);
    if (received || ("reply_action" in asked)) {
      expect(store.pendingApproval?.approval_id).toBe(asked.approval_id);
    }
  });

  it("replaces the questions shown with the gateway's offer when a connection opens", () => {
    const store = createStreamingStore();
    store.handleServerEvent(actionQuestion("answered-elsewhere", "reply"), "conv");
    store.handleServerEvent(actionQuestion("still-waiting", "reply"), "conv");
    store.awaitQuestionReplay("conv");
    expect(store.streamFor!("conv").pendingApproval).toBeNull();
    store.handleServerEvent(actionQuestion("still-waiting", "reply"), "conv");
    expect(store.streamFor!("conv").pendingApproval?.approval_id).toBe("still-waiting");
  });

  it("keeps the message through reload and Send again without repeating a Stop or answering a question", () => {
    function makeMockWs(): {
      ws: WebSocketClient;
      triggerStatus: (s: ConnectionStatus) => void;
      sentFrames: () => Record<string, unknown>[];
    } {
      let statusHandler: ((s: ConnectionStatus) => void) | null = null;
      const frames: Record<string, unknown>[] = [];
      const ws: WebSocketClient = {
        connect: vi.fn(),
        disconnect: vi.fn(),
        send: vi.fn((event) => {
          frames.push(JSON.parse(JSON.stringify(event)) as Record<string, unknown>);
          return true;
        }),
        onEvent: vi.fn(),
        onStatusChange: vi.fn((handler) => {
          statusHandler = handler;
        }),
        hasWaitingFrames: vi.fn(() => false),
        onWaitingOver: vi.fn(),
        onMissing: vi.fn(),
        takeBackMessages: vi.fn(),
      };
      return {
        ws,
        triggerStatus: (s) => statusHandler?.(s),
        sentFrames: () => [...frames],
      };
    }

    for (const timing of [{}, { steer_turn_id: "original-turn" }, { queue_only: true }, { interrupt_turn_id: "original-turn" }] as const) {
      const shelf = new Map<string, KeptSend>();
      const storage = {
        put: (send: KeptSend) => { shelf.set(send.client_id, send); },
        remove: (clientId: string) => { shelf.delete(clientId); },
      };

      const firstWire = makeMockWs();
      const conn1 = createConnectionStore({ wsClientFactory: () => firstWire.ws });
      conn1.connectTo("test-conversation");
      firstWire.triggerStatus("connected");
      const conv1 = createMockConversationStore();
      const store1 = createStreamingStore({
        connectionStore: conn1,
        conversationStore: conv1,
        keptSends: storage,
      });
      store1.handleServerEvent(actionQuestion("card-a", "reply"), "test-conversation");
      store1.startTurn({ content: "allow", ...timing });

      const firstFrames = firstWire.sentFrames().filter((f) => f.type === "send_message");
      expect(firstFrames).toHaveLength(1);
      const originalId = firstFrames[0].client_id as string;
      expect(typeof originalId).toBe("string");
      expect(firstFrames[0]).toEqual({
        type: "send_message", content: "allow", client_id: expect.any(String), no_question_shown: true, ...timing,
      });

      // Simulate page reload: restore from the browser shelf, find the message
      // absent from the conversation record so it becomes unconfirmed, then a
      // brand-new question card arrives before the person clicks Send again.
      const secondWire = makeMockWs();
      const conn2 = createConnectionStore({ wsClientFactory: () => secondWire.ws });
      conn2.connectTo("test-conversation");
      secondWire.triggerStatus("connected");
      const conv2 = createMockConversationStore();
      const store2 = createStreamingStore({
        connectionStore: conn2,
        conversationStore: conv2,
        keptSends: storage,
      });
      store2.takeUpKeptSends!([...shelf.values()]);
      store2.reconcileWaitingSends("test-conversation", null, [], [], new Set([originalId]));
      store2.handleServerEvent(actionQuestion("card-b", "reply"), "test-conversation");

      store2.startTurn("allow", null, null, null, undefined, { replaces: originalId });

      const retryFrames = secondWire.sentFrames().filter((f) => f.type === "send_message");
      expect(retryFrames).toHaveLength(1);
      expect(retryFrames[0]).toEqual({
        type: "send_message", content: "allow", client_id: expect.any(String), no_question_shown: true,
        ...("interrupt_turn_id" in timing ? { queue_only: true } : timing),
      });
    }
  });
});

// ---------------------------------------------------------------------------
// Messages sent while a turn runs
// ---------------------------------------------------------------------------

describe("a message sent while a turn runs", () => {
  function runningTurn() {
    const conversation = createMockConversationStore();
    const conversationStore = {
      ...conversation,
      activeConversation: { ...conversation.activeConversation, id: "conv-1" },
      appendQueuedMessage: vi.fn(),
    };
    const connection = createMockConnectionStore();
    const store = createStreamingStore({ conversationStore, connectionStore: connection });
    store.startTurn("First request");
    const first = connection.sendMessage.mock.lastCall![5];
    store.handleServerEvent({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: first }, "conv-1");
    store.startTurn("Follow-up");
    const clientId = connection.sendMessage.mock.lastCall![5]!;
    return { store, conversation, conversationStore, connection, clientId };
  }

  it("returns only the refused follow-up and leaves the running turn intact", () => {
    const { store, connection, clientId } = runningTurn();
    store.startTurn("Another follow-up");
    const anotherId = connection.sendMessage.mock.lastCall![5];
    const reason = "The chosen model is switched off in Settings.";
    store.handleServerEvent({ type: "token", content: "Partial" }, "conv-1");
    store.handleServerEvent({
      type: "message_refused", client_id: "unrelated", code: "request_failed", message: reason,
    }, "conv-1");
    const stream = store.streamFor("conv-1");
    expect(stream.waitingSends).toHaveLength(2);
    store.handleServerEvent({
      type: "message_refused", client_id: clientId, code: "request_failed", message: reason,
    }, "conv-1");
    expect(stream.waitingSends).toEqual([expect.objectContaining({ client_id: anotherId })]);
    expect(stream.refusedSends).toEqual([expect.objectContaining({ client_id: clientId, content: "Follow-up", reason })]);
    expect(stream.isStreaming).toBe(true);
    expect(stream.streamedContent).toBe("Partial");
  });

  it("waits in view until the gateway announces it queued", () => {
    const { store, conversation, conversationStore, clientId } = runningTurn();
    expect(store.streamFor("conv-1").waitingSends).toEqual([
      expect.objectContaining({ client_id: clientId, content: "Follow-up", thread_id: null }),
    ]);
    expect(store.streamFor("conv-1").waitingSends[0]).not.toHaveProperty("unconfirmed");
    expect(conversation.getMessages().map((message) => message.content)).toEqual(["First request"]);

    const queued = {
      id: "queued-1", client_id: clientId, thread_id: "root-1", origin: "user" as const,
      content: "Follow-up", queued_at: "2026-12-08T00:00:00Z",
    };
    store.handleServerEvent({ type: "message_queued", session_id: "conv-1", queued }, "conv-1");
    expect(store.streamFor("conv-1").waitingSends).toEqual([]);
    expect(conversationStore.appendQueuedMessage).toHaveBeenCalledWith(queued, "conv-1");
  });

  it("becomes the request of the turn it starts", () => {
    const { store, conversation, clientId } = runningTurn();
    store.handleServerEvent({ type: "turn_complete", turn_id: "turn-1" }, "conv-1");
    store.handleServerEvent({ type: "turn_started", turn_id: "turn-2", thread_id: "root-1", client_id: clientId }, "conv-1");
    store.handleServerEvent({ type: "token", content: "Answer" }, "conv-1");
    expect(store.streamFor("conv-1").waitingSends).toEqual([]);
    expect(conversation.appendOptimisticUserMessage).toHaveBeenLastCalledWith(
      expect.objectContaining({ client_id: clientId, content: "Follow-up", thread_id: "root-1" }), "conv-1",
    );
    expect(store.streamFor("conv-1").isStreaming).toBe(true);
    expect(store.streamFor("conv-1").streamedContent).toBe("Answer");
  });

  it("settles a send from the shared queue in a read of another thread", () => {
    const { store, clientId } = runningTurn();
    store.reconcileWaitingSends("conv-1", "branch-1", [], [{
      id: "queued-1", client_id: clientId, thread_id: "root-1", origin: "user",
      content: "Follow-up", queued_at: "2026-12-08T00:00:00Z",
    }]);
    expect(store.streamFor("conv-1").waitingSends).toEqual([]);
  });

  it("settles against the gateway's record after reconnecting", () => {
    const { store, clientId } = runningTurn();
    const idle: MessageView[] = [{
      role: "assistant", content: "Done", timestamp: "2026-12-08T00:00:00Z", turn_state: "completed", turn_id: "turn-1",
    }];
    const running: MessageView[] = [{ ...idle[0], turn_state: "processing" }];

    store.reconcileWaitingSends("conv-1", "branch-1", idle, [], new Set([clientId]));
    expect(store.streamFor("conv-1").waitingSends[0]).not.toHaveProperty("unconfirmed");
    store.reconcileWaitingSends("conv-1", null, running, [], new Set([clientId]));
    expect(store.streamFor("conv-1").waitingSends[0]).not.toHaveProperty("unconfirmed");
    store.reconcileWaitingSends("conv-1", null, idle, [], new Set(["an earlier send"]));
    expect(store.streamFor("conv-1").waitingSends[0]).not.toHaveProperty("unconfirmed");

    store.reconcileWaitingSends("conv-1", null, idle, [], new Set([clientId]));
    expect(store.streamFor("conv-1").waitingSends).toEqual([expect.objectContaining({
      content: "Follow-up", unconfirmed: "This message did not arrive: Swage has no record of it.",
    })]);

    store.reconcileWaitingSends("conv-1", null, [...idle, {
      id: "request-2", client_id: clientId, role: "user", content: "Follow-up",
      timestamp: "2026-12-08T00:00:01Z", turn_state: "completed", turn_id: "turn-2",
    }], [], new Set([clientId]));
    expect(store.streamFor("conv-1").waitingSends).toEqual([]);
  });
});

describe("a conversation deleted while work ran in it", () => {
  it("ends its reply, its question and its hold on the connection, and leaves another conversation's alone", () => {
    const connectionStore = createMockConnectionStore();
    const store = createStreamingStore({ connectionStore });
    const question: Extract<ServerEvent, { type: "approval_required" }> = {
      type: "approval_required", approval_id: "ask", turn_id: "turn-gone", agent_id: "gateway",
      subject: { kind: "tool_call", tool: "shell" }, offered: ["once"], tool_name: "shell",
      prompt: "Approval required to execute tool: shell", timeout_policy: "reject",
    };
    for (const [conversation, turn_id] of [["conv-gone", "turn-gone"], ["conv-kept", "turn-kept"]]) {
      store.handleServerEvent({ type: "turn_started", turn_id, thread_id: `${conversation}-root` }, conversation);
      store.handleServerEvent({ type: "token", content: "partial" }, conversation);
    }
    store.handleServerEvent(question, "conv-gone");
    expect(store.streamFor("conv-gone").isStreaming).toBe(true);

    store.endDeletedConversation("conv-gone");

    const gone = store.streamFor("conv-gone");
    expect(gone.isStreaming).toBe(false);
    expect(gone.streamedContent).toBe("");
    expect(gone.turnStartedAt).toBeNull();
    expect(gone.pendingApproval).toBeNull();
    expect(connectionStore.setStreamActive).toHaveBeenLastCalledWith("conv-gone", false);
    const kept = store.streamFor("conv-kept");
    expect(kept.isStreaming).toBe(true);
    expect(kept.streamedContent).toBe("partial");
  });
});

// ---------------------------------------------------------------------------
// A sent message, until the gateway answers for it
// ---------------------------------------------------------------------------

describe("a sent message, until the gateway answers for it", () => {
  // A conversation whose connection takes a message only when `open`.
  function conversation(open: boolean) {
    const conv = createMockConversationStore();
    const conversationStore = {
      ...conv,
      activeConversation: { ...conv.activeConversation, id: "conv-1" },
      discardOptimisticRequest: vi.fn((clientId: string) => {
        const rows = conv.activeConversation.messages as { client_id?: string }[];
        rows.splice(rows.findIndex((row) => row.client_id === clientId), 1);
      }),
    };
    const connection = {
      sendMessage: vi.fn(() => open),
      setStreamActive: vi.fn(),
      setAwaitingAnswer: vi.fn(),
    };
    const kept = new Map<string, KeptSend>();
    const store = createStreamingStore({
      conversationStore,
      connectionStore: connection,
      keptSends: { put: (send) => kept.set(send.client_id, send), remove: (clientId) => kept.delete(clientId) },
    });
    const lastSent = () => (connection.sendMessage.mock.lastCall as unknown as unknown[])[5] as string;
    return { store, conversationStore, connection, kept, lastSent };
  }

  it("is marked as not yet gone while it waits for its connection, and no longer once written", () => {
    const { store, lastSent } = conversation(false);
    store.startTurn("First message");
    const clientId = lastSent();
    const stream = store.streamFor("conv-1");
    expect(stream.awaitingConnection).toEqual(new Set([clientId]));
    expect(stream.unansweredRequest).toBe(clientId);

    store.messagesWritten("conv-1", [clientId]);
    expect(stream.awaitingConnection).toEqual(new Set());
    // Written is not answered for: the gateway has yet to say anything.
    expect(stream.unansweredRequest).toBe(clientId);
    store.handleServerEvent({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: clientId }, "conv-1");
    expect(stream.unansweredRequest).toBeNull();
  });

  it("is no longer marked as waiting once it has come back", () => {
    const { store, lastSent } = conversation(false);
    store.startTurn("First message");
    store.handleServerEvent({
      type: "message_refused", client_id: lastSent(), code: "not_connected", message: "Your message was not sent.",
    }, "conv-1");
    expect(store.streamFor("conv-1").awaitingConnection).toEqual(new Set());
  });

  it("holds its conversation's connection until the gateway has answered for it", () => {
    const { store, connection, lastSent } = conversation(true);
    store.startTurn("First request");
    const first = lastSent();
    store.handleServerEvent({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: first }, "conv-1");
    store.handleServerEvent({
      type: "request_recorded",
      session_id: "conv-1",
      message: {
        id: "msg-1", position: 1, client_id: first, thread_id: "root-1", turn_id: "turn-1",
        role: "user", origin: "user", content: "First request", attachments: [],
        timestamp: "2026-12-26T00:00:00Z", turn_state: "pending", parts: [],
        failure_message: null, step_failure_notices: [],
      },
    }, "conv-1");
    store.startTurn("Follow-up");
    expect(connection.setAwaitingAnswer).toHaveBeenLastCalledWith("conv-1", true);

    store.handleServerEvent({
      type: "message_refused", client_id: lastSent(), code: "request_failed", message: "The chosen model is switched off.",
    }, "conv-1");
    expect(connection.setAwaitingAnswer).toHaveBeenLastCalledWith("conv-1", false);
    expect(store.givenBackIn).toEqual([{ clientId: lastSent(), conversationId: "conv-1", threadId: null }]);
  });

  it("holds the connection for the turn a follow-up starts before letting go of it for the follow-up", () => {
    const { store, connection, lastSent } = conversation(true);
    store.startTurn("First request");
    const first = lastSent();
    store.handleServerEvent({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: first }, "conv-1");
    store.startTurn("Follow-up");
    const followUp = lastSent();
    // The first turn ends before the gateway has said anything of the follow-up.
    store.handleServerEvent({ type: "turn_complete", turn_id: "turn-1" }, "conv-1");
    expect(connection.setStreamActive).toHaveBeenLastCalledWith("conv-1", false);
    expect(connection.setAwaitingAnswer).toHaveBeenLastCalledWith("conv-1", true);

    store.handleServerEvent({ type: "turn_started", turn_id: "turn-2", thread_id: "root-1", client_id: followUp }, "conv-1");
    store.handleServerEvent({
      type: "request_recorded",
      session_id: "conv-1",
      message: {
        id: "msg-2", position: 2, client_id: followUp, thread_id: "root-1", turn_id: "turn-2",
        role: "user", origin: "user", content: "Follow-up", attachments: [],
        timestamp: "2026-12-26T00:00:01Z", turn_state: "pending", parts: [],
        failure_message: null, step_failure_notices: [],
      },
    }, "conv-1");

    expect(connection.setStreamActive).toHaveBeenLastCalledWith("conv-1", true);
    expect(connection.setAwaitingAnswer).toHaveBeenLastCalledWith("conv-1", false);
    // At no moment was the connection held by neither.
    expect(connection.setStreamActive.mock.invocationCallOrder.at(-1)!)
      .toBeLessThan(connection.setAwaitingAnswer.mock.invocationCallOrder.at(-1)!);
  });

  it("stands apart from the conversation as a message to send again where the record lacks it", () => {
    const { store, conversationStore, lastSent } = conversation(true);
    store.startTurn("Lost on the way");
    const clientId = lastSent();
    store.reconcileAfterReconnect(store.activeTurnGeneration, "conv-1", [], [], true);

    const stream = store.streamFor("conv-1");
    expect(stream.isStreaming).toBe(false);
    expect(stream.turnError).toBeNull();
    // No failed request is left in the conversation for it.
    expect(conversationStore.discardOptimisticRequest).toHaveBeenCalledWith(clientId, "conv-1");
    expect(conversationStore.appendOptimisticUserMessage).toHaveBeenCalledTimes(1);
    expect(stream.waitingSends).toEqual([expect.objectContaining({
      client_id: clientId, content: "Lost on the way", thread_id: null,
      unconfirmed: "This message did not arrive: Swage has no record of it.",
    })]);
    expect(store.givenBackIn).toEqual([{ clientId, conversationId: "conv-1", threadId: null }]);

    expect(store.clearUnconfirmedSend!(clientId)).toBe(true);
    expect(store.givenBackIn).toEqual([]);
  });

  it("is shown again when its conversation's record is read without it", () => {
    const { store, conversationStore, lastSent } = conversation(false);
    store.startTurn("Sent while connecting");
    const clientId = lastSent();
    conversationStore.appendOptimisticUserMessage.mockClear();

    // The person looked at another conversation and came back: the record
    // read on their return knows nothing of a message that has not gone.
    store.reconcileWaitingSends("conv-1", null, [], []);
    expect(conversationStore.appendOptimisticUserMessage).toHaveBeenCalledWith(
      expect.objectContaining({ client_id: clientId, content: "Sent while connecting" }), "conv-1",
    );

    // Not on another thread, and not once the record has it.
    conversationStore.appendOptimisticUserMessage.mockClear();
    store.reconcileWaitingSends("conv-1", "branch-1", [], []);
    store.reconcileWaitingSends("conv-1", null, [{
      id: "request-1", turn_id: "turn-1", client_id: clientId, role: "user", content: "Sent while connecting",
      timestamp: "2026-12-25T00:00:00Z", turn_state: "pending",
    }], []);
    expect(conversationStore.appendOptimisticUserMessage).not.toHaveBeenCalled();
  });

  it("is kept in the browser from the send until the gateway records it", () => {
    const { store, kept, lastSent } = conversation(false);
    store.startTurn("First message");
    const clientId = lastSent();
    expect(kept.get(clientId)).toEqual(expect.objectContaining({
      conversation_id: "conv-1", thread_id: null, content: "First message", state: "waiting",
    }));

    store.messagesWritten("conv-1", [clientId]);
    expect(kept.get(clientId)?.state).toBe("written");

    // TurnStarted alone precedes admission and storage, so the kept copy stays.
    store.handleServerEvent({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: clientId }, "conv-1");
    expect(kept.size).toBe(1);

    // Once storage confirms the request, the kept copy is forgotten.
    store.handleServerEvent({
      type: "request_recorded",
      session_id: "conv-1",
      message: {
        id: "msg-1", position: 1, client_id: clientId, thread_id: "root-1", turn_id: "turn-1",
        role: "user", origin: "user", content: "First message", attachments: [],
        timestamp: "2026-12-26T00:00:00Z", turn_state: "pending", parts: [],
        failure_message: null, step_failure_notices: [],
      },
    }, "conv-1");
    expect(kept.size).toBe(0);
  });

  it("is kept with its reason once given back, until the person has it in their draft again", () => {
    const { store, kept, lastSent } = conversation(false);
    store.startTurn("First message");
    const clientId = lastSent();
    store.handleServerEvent({
      type: "message_refused", client_id: clientId, code: "not_connected", message: "Your message was not sent.",
    }, "conv-1");
    expect(kept.get(clientId)).toEqual(expect.objectContaining({ state: "returned", reason: "Your message was not sent." }));

    store.takeRefusedSend!("conv-1", clientId);
    expect(kept.size).toBe(0);
  });

  it("is taken up again when the page is opened after a reload", () => {
    const { store, kept, connection } = conversation(true);
    const send = { conversation_id: "conv-1", thread_id: null, timestamp: "2026-12-25T00:00:00Z" };
    const mayHaveGone = store.takeUpKeptSends([
      { ...send, client_id: "waited", content: "Never left the page", state: "waiting" },
      { ...send, client_id: "written", content: "Written, and no word since", state: "written" },
      { ...send, client_id: "returned", content: "Refused before the reload", state: "returned", reason: "The chosen model is switched off." },
    ]);

    const stream = store.streamFor("conv-1");
    expect(connection.sendMessage).not.toHaveBeenCalled();
    expect(stream.refusedSends).toEqual([]);
    expect(mayHaveGone).toEqual(stream.waitingSends);
    const looking = store.sendsLookedFor("conv-1", null);
    expect([...looking]).toEqual(["waited", "written", "returned"]);
    store.reconcileWaitingSends("conv-1", null, [], [], looking);
    expect(stream.refusedSends).toEqual([
      expect.objectContaining({
        client_id: "waited", content: "Never left the page",
        reason: "Your message was not sent. Swage has no record of it. Send it again.",
      }),
      expect.objectContaining({ client_id: "returned", reason: "The chosen model is switched off." }),
    ]);
    expect(kept.get("waited")).toEqual(expect.objectContaining({ state: "returned" }));
    expect(stream.waitingSends).toEqual([expect.objectContaining({
      client_id: "written", unconfirmed: "This message did not arrive: Swage has no record of it.",
    })]);
  });

  it("is forgotten with its conversation", () => {
    const { store, kept, lastSent } = conversation(false);
    const send = { conversation_id: "conv-1", thread_id: null, timestamp: "2026-12-25T00:00:00Z" };
    store.takeUpKeptSends([
      { ...send, client_id: "written", content: "Written, and no word since", state: "written" },
      { ...send, client_id: "returned", content: "Refused before the reload", state: "returned", reason: "The chosen model is switched off." },
    ]);
    kept.set("written", { ...send, client_id: "written", content: "Written, and no word since", state: "written" });
    kept.set("returned", { ...send, client_id: "returned", content: "Refused before the reload", state: "returned" });
    store.startTurn("Waiting for a connection");
    expect(kept.has(lastSent())).toBe(true);
    store.reconcileWaitingSends("conv-1", null, [], [], new Set(["returned"]));
    expect(store.givenBackIn).toEqual([{ clientId: "returned", conversationId: "conv-1", threadId: null }]);

    const discarded = [...kept.values()];
    store.forgetSends("conv-1");

    const stream = store.streamFor("conv-1");
    expect(stream.waitingSends).toEqual([]);
    expect(stream.refusedSends).toEqual([]);
    expect(store.givenBackIn).toEqual([]);
    expect(kept.size).toBe(0);

    // Nothing that happens to its stream afterwards is kept or offered back.
    store.handleServerEvent({
      type: "message_refused", client_id: lastSent(), code: "not_connected", message: "Your message was not sent.",
    }, "conv-1");
    expect(store.givenBackIn).toEqual([]);
    expect(kept.size).toBe(0);

    // A later handover can include these same records alongside one
    // from another tab. Only the latter still needs rescuing.
    const inherited = { ...send, client_id: "other", page: "sender", content: "Keep this", state: "written" as const };
    store.takeUpKeptSends([...discarded, inherited], store.keptSendChanges, "closed");
    expect(store.adriftSends().map((item) => item.clientId)).toEqual(["other"]);
    const rescued: string[] = [];
    store.forgetSends("conv-1", (sends) => () => { rescued.push(...sends.map((item) => item.client_id)); });
    expect(rescued).toEqual(["other"]);
  });

  it("keeps an unacknowledged first message when another turn is replayed so a following refusal is still shown", () => {
    const { store, conversationStore, kept, lastSent } = conversation(true);
    store.startTurn("First message racing a replay");
    const clientId = lastSent();
    expect(kept.has(clientId)).toBe(true);

    // Another turn is replayed before the gateway answers for this send.
    store.handleServerEvent({ type: "turn_replay_started", turn_id: "other-turn" }, "conv-1");
    store.handleServerEvent({
      type: "turn_started", turn_id: "other-turn", thread_id: "root-1", client_id: "other-client",
    }, "conv-1");
    store.handleServerEvent({ type: "turn_replay_ended", turn_id: "other-turn" }, "conv-1");

    expect(conversationStore.discardOptimisticRequest).toHaveBeenCalledWith(clientId, "conv-1");
    expect(kept.has(clientId)).toBe(true);

    // The gateway then refuses the first message: it must still be given back.
    store.handleServerEvent({
      type: "message_refused", client_id: clientId, code: "request_failed", message: "Model switched off.",
    }, "conv-1");
    expect(store.streamFor("conv-1").refusedSends).toEqual([
      expect.objectContaining({ client_id: clientId, content: "First message racing a replay", reason: "Model switched off." }),
    ]);
    expect(kept.get(clientId)).toEqual(expect.objectContaining({ state: "returned", reason: "Model switched off." }));
  });

  it("preserves retry_of across kept sends, refusals, and unconfirmed sends", () => {
    const { store, kept, lastSent } = conversation(true);
    store.startTurn({ content: "Try this again", retry_of: "failed-turn-7" });
    const clientId = lastSent();
    expect(kept.get(clientId)?.retry_of).toBe("failed-turn-7");

    store.reconcileAfterReconnect(store.activeTurnGeneration, "conv-1", [], [], true);
    expect(store.streamFor("conv-1").waitingSends).toEqual([
      expect.objectContaining({ client_id: clientId, retry_of: "failed-turn-7" }),
    ]);

    const taken = store.takeUpKeptSends([{
      client_id: "refused-retry",
      conversation_id: "conv-1",
      thread_id: null,
      content: "Retry refused",
      retry_of: "failed-turn-8",
      timestamp: "2026-12-26T00:00:00Z",
      state: "returned",
      reason: "Model switched off.",
    }]);
    expect(taken).toEqual([expect.objectContaining({ client_id: "refused-retry", retry_of: "failed-turn-8" })]);
    store.reconcileWaitingSends("conv-1", null, [], [], store.sendsLookedFor("conv-1", null));
    expect(store.streamFor("conv-1").refusedSends).toEqual([
      expect.objectContaining({ client_id: "refused-retry", retry_of: "failed-turn-8" }),
    ]);
  });

  it("places a message sent while a follow-up is already queued after the queue rather than ahead of it", () => {
    const conversationStore = {
      activeConversation: {
        id: "conv-1",
        root_thread_id: "root-1",
        messages: [],
        queued: [{
          id: "queued-1",
          client_id: "client-q1",
          thread_id: "root-1",
          origin: "user" as const,
          content: "Queued before restart",
          queued_at: "2026-12-26T00:00:01Z",
        }],
      },
      activeThreadId: null as string | null,
      appendOptimisticUserMessage: vi.fn(),
      appendAssistantMessage: vi.fn(),
      discardOptimisticRequest: vi.fn(),
    };
    const connection = { sendMessage: vi.fn(() => false), setStreamActive: vi.fn(), setAwaitingAnswer: vi.fn() };
    const store = createStreamingStore({ conversationStore, connectionStore: connection });

    store.startTurn("Sent while restarting");

    expect(conversationStore.appendOptimisticUserMessage).not.toHaveBeenCalled();
    expect(store.streamFor("conv-1").waitingSends).toEqual([
      expect.objectContaining({ content: "Sent while restarting" }),
    ]);
  });

  it("clears a live gateway_shutdown error when the conversation reconnects", () => {
    const { store, lastSent } = conversation(true);
    store.startTurn("Running when gateway restarted");
    const clientId = lastSent();
    store.handleServerEvent({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: clientId }, "conv-1");
    store.handleServerEvent({
      type: "request_recorded",
      session_id: "conv-1",
      message: {
        id: "msg-1", position: 1, client_id: clientId, thread_id: "root-1", turn_id: "turn-1",
        role: "user", origin: "user", content: "Running when gateway restarted", attachments: [],
        timestamp: "2026-12-26T00:00:00Z", turn_state: "pending", parts: [],
        failure_message: null, step_failure_notices: [],
      },
    }, "conv-1");
    store.handleServerEvent({ type: "shutdown", reason: "the gateway is restarting" }, "conv-1");
    expect(store.streamFor("conv-1").turnError).toEqual({ code: "gateway_shutdown", message: "the gateway is restarting" });

    store.clearShutdownError("conv-1");
    expect(store.streamFor("conv-1").turnError).toBeNull();
  });

  it("drops a returned send and its notice when another tab removes it from browser storage", async () => {
    const { store } = conversation(true);
    store.takeUpKeptSends([{
      client_id: "returned-elsewhere",
      conversation_id: "conv-2",
      thread_id: null,
      content: "Dealt with in tab 1",
      timestamp: "2026-12-26T00:00:00Z",
      state: "returned",
      reason: "Model switched off.",
    }]);
    store.reconcileWaitingSends("conv-2", null, [], [], store.sendsLookedFor("conv-2", null));
    expect(store.givenBackIn).toEqual([{ clientId: "returned-elsewhere", conversationId: "conv-2", threadId: null }]);
    expect(store.streamFor("conv-2").refusedSends).toHaveLength(1);

    const removed = await store.syncKeptSendFromStorage("returned-elsewhere", async () => undefined);
    expect(removed).toBe(true);
    expect(store.givenBackIn).toEqual([]);
    expect(store.streamFor("conv-2").refusedSends).toEqual([]);
  });

  it("is not brought back from a reading made before another tab dealt with it", async () => {
    const { store } = conversation(true);
    // Read as the page opened, and taken up only after the other tab's word.
    const read = [{
      client_id: "dealt-with", conversation_id: "conv-2", thread_id: null, content: "Dealt with in tab 1",
      timestamp: "2026-12-26T00:00:00Z", state: "returned" as const, reason: "Model switched off.",
    }];
    await store.syncKeptSendFromStorage("dealt-with", async () => undefined);
    store.takeUpKeptSends(read);
    expect(store.givenBackIn).toEqual([]);
    expect(store.streamFor("conv-2").refusedSends).toEqual([]);
  });

  it("says that its pictures did not come back where the browser had no room to keep them", () => {
    const { store } = conversation(true);
    const send = {
      conversation_id: "conv-1", thread_id: null, timestamp: "2026-12-26T00:00:00Z", left_out: ["attachments"],
    };
    store.takeUpKeptSends([
      { ...send, client_id: "refused", content: "Look at this", state: "returned", reason: "Model switched off." },
      { ...send, client_id: "written", content: "And this", state: "written" },
    ]);
    store.reconcileWaitingSends("conv-1", null, [], [], store.sendsLookedFor("conv-1", null));
    const lost = "Its pictures did not come back, because the page was reloaded before the browser had kept them. Attach them again.";
    expect(store.streamFor("conv-1").refusedSends[0]!.reason).toBe(`Model switched off. ${lost}`);
    expect(store.streamFor("conv-1").waitingSends[0]!.unconfirmed)
      .toBe(`This message did not arrive: Swage has no record of it. ${lost}`);
  });

  // ---- While the gateway holds it for a later turn ------------------------

  const image = { kind: "image_url" as const, url: "data:image/png;base64,aGVsbG8=" };
  const queuedView = (clientId: string) => ({
    id: "queued-1", client_id: clientId, thread_id: "root-1", origin: "user" as const,
    content: "Follow-up", attachments: [image], queued_at: "2026-12-26T00:00:01Z",
  });
  const recordedRow = (clientId: string, turnState: "pending" | "completed" | "failed" = "pending") => ({
    id: "msg-2", position: 2, client_id: clientId, thread_id: "root-1", turn_id: "turn-2",
    role: "user" as const, origin: "user" as const, content: "Follow-up", attachments: [image],
    timestamp: "2026-12-26T00:00:01Z", turn_state: turnState, parts: [],
    failure_message: null, step_failure_notices: [],
  });

  const fromSender = {
    ...queuedView("seen"), conversation_id: "conv-1", page: "sender", thread_id: null,
    timestamp: "2026-12-26T00:00:01Z", state: "written" as const,
  };

  it.each(["message_queued", "queue_restored", "queued_message_sent", "pending row"] as const)(
    "follows another page's outstanding write once the gateway confirms it via %s", (source) => {
      const { store, kept } = conversation(true);
      store.takeUpKeptSends([fromSender], 0, "open");
      const looking = () => store.sendsLookedFor("conv-1", null);
      expect(store.reconcileWaitingSends("conv-1", null, [], [], looking(), { arriving: ["seen"] })).toBe(true);
      expect(store.streamFor("conv-1").waitingSends).toEqual([]);
      expect(store.givenBackIn).toEqual([]);
      if (source === "pending row") {
        expect(store.reconcileWaitingSends("conv-1", null, [recordedRow("seen")], [], looking())).toBe(true);
      } else if (source === "message_queued") {
        store.handleServerEvent({ type: source, session_id: "conv-1", queued: queuedView("seen") }, "conv-1");
      } else if (source === "queue_restored") {
        store.handleServerEvent({ type: source, session_id: "conv-1", inputs: [queuedView("seen")] }, "conv-1");
      } else {
        store.handleServerEvent({
          type: source, session_id: "conv-1", queued_id: "queued-1", message: recordedRow("seen"),
        }, "conv-1");
      }
      expect(kept.get("seen")).toMatchObject({ state: "held", attachments: [image] });
      store.reconcileWaitingSends("conv-1", null, [], [], looking(), { view: "sender" });
      expect(store.streamFor("conv-1").waitingSends[0]?.unconfirmed).toContain("a plugin refused it");
    },
  );

  it("ignores branch copies and stale reads of other tabs' removed or delivered messages", async () => {
    const { store, kept } = conversation(true);
    const removed = { ...fromSender, client_id: "removed" };
    for (const send of [fromSender, removed]) kept.set(send.client_id, send);
    store.takeUpKeptSends([fromSender, removed], 0, "open");
    const copy = { ...recordedRow("seen"), thread_id: "branch", turn_id: null, turn_state: null };
    store.reconcileWaitingSends("conv-1", "branch", [copy], []);
    const stale = store.sendsLookedFor("conv-1", null);
    store.reconcileWaitingSends("conv-1", null, [], [], stale);
    expect(store.givenBackIn).toEqual([]);
    expect(kept.get("seen")).toEqual(fromSender);
    kept.delete("removed");
    await store.syncKeptSendFromStorage("removed", async () => undefined);
    store.reconcileWaitingSends("conv-1", null, [recordedRow("seen", "completed")], [], stale);
    store.reconcileWaitingSends("conv-1", null, [], [queuedView("seen"), queuedView("removed")], stale);
    expect(kept.size).toBe(0);
    expect(store.adriftSends()).toEqual([]);
    expect(store.givenBackIn).toEqual([]);
  });

  it("keeps the plugin explanation when a different tab saw this sender's queue acknowledgement", async () => {
    const { store, kept, lastSent } = conversation(true);
    store.startTurn("Check before sending");
    const clientId = lastSent();
    await store.syncKeptSendFromStorage(clientId, async () => ({ ...kept.get(clientId), state: "held" }));
    expect(store.givenBackIn).toEqual([]);
    store.connectionReplaced("conv-1", new Set());
    store.reconcileAfterReconnect(store.activeTurnGeneration, "conv-1", [], []);
    expect(store.streamFor("conv-1").waitingSends[0]?.unconfirmed).toContain("a plugin refused it");
  });

  // A follow-up, with a picture, that the gateway has put in its queue.
  function heldFollowUp() {
    const made = conversation(true);
    made.store.startTurn("First request");
    made.store.handleServerEvent({
      type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: made.lastSent(),
    }, "conv-1");
    made.store.handleServerEvent({ type: "token", content: "Working" }, "conv-1");
    made.store.startTurn("Follow-up", null, null, null, [image]);
    const clientId = made.lastSent();
    made.store.handleServerEvent({ type: "message_queued", session_id: "conv-1", queued: queuedView(clientId) }, "conv-1");
    const drain = () => {
      made.store.handleServerEvent({ type: "turn_complete", turn_id: "turn-1" }, "conv-1");
      made.store.handleServerEvent({
        type: "queued_message_sent", session_id: "conv-1", queued_id: "queued-1", message: recordedRow(clientId),
      }, "conv-1");
      made.store.handleServerEvent({
        type: "queue_drained", session_id: "conv-1", turn_id: "turn-2", thread_id: "root-1", queued_ids: ["queued-1"],
      }, "conv-1");
    };
    return { ...made, clientId, drain };
  }

  it("stays kept with its picture while the gateway holds it, and is shown as held and not as on its way", () => {
    const { store, kept, connection, clientId, drain } = heldFollowUp();
    const whole = expect.objectContaining({ content: "Follow-up", attachments: [image], state: "held" });
    expect(kept.get(clientId)).toEqual(whole);
    expect(store.streamFor("conv-1").waitingSends).toEqual([]);
    expect(store.givenBackIn).toEqual([]);
    // The connection is for word of a message on its way, and this one has come.
    expect(connection.setAwaitingAnswer).toHaveBeenLastCalledWith("conv-1", false);

    // Its turn has begun, and has still to admit it.
    drain();
    expect(kept.get(clientId)).toEqual(whole);
  });

  it("comes back with its picture where a plugin refuses it as its turn begins", () => {
    const { store, kept, clientId, drain } = heldFollowUp();
    drain();
    store.handleServerEvent({ type: "messages_removed", session_id: "conv-1", message_ids: ["msg-2"] }, "conv-1");
    store.handleServerEvent({
      type: "message_refused", client_id: clientId, code: "request_failed", message: "A plugin refused your message.",
    }, "conv-1");

    expect(store.streamFor("conv-1").refusedSends).toEqual([expect.objectContaining({
      client_id: clientId, content: "Follow-up", attachments: [image], reason: "A plugin refused your message.",
    })]);
    expect(kept.get(clientId)).toEqual(expect.objectContaining({ state: "returned", attachments: [image] }));

    // A read of the record begun before the refusal does not take it away again.
    store.reconcileWaitingSends("conv-1", null, [recordedRow(clientId)], []);
    expect(store.streamFor("conv-1").refusedSends).toHaveLength(1);
  });

  it("is let go of once the turn that began with it answers", () => {
    const { store, kept, clientId, drain } = heldFollowUp();
    drain();
    expect(kept.has(clientId)).toBe(true);
    store.handleServerEvent({ type: "token", content: "Now for that." }, "conv-1");
    expect(kept.has(clientId)).toBe(false);
    expect(store.streamFor("conv-1").refusedSends).toEqual([]);
  });

  it.each(["live drain", "record read"] as const)(
    "does not take a neighbour's replayed answer as admission after a %s", (seen) => {
      const { store, clientId, kept, drain } = heldFollowUp();
      if (seen === "live drain") drain();
      store.connectionReplaced("conv-1", new Set());
      store.handleServerEvent({
        type: "attached", channels: [], running_turn_id: "turn-2",
        heartbeat_interval_ms: 5_000, silence_limit_ms: 15_000,
      }, "conv-1");
      if (seen === "record read") store.reconcileWaitingSends("conv-1", null, [recordedRow(clientId)], []);
      store.handleServerEvent({ type: "turn_replay_started", turn_id: "turn-2" }, "conv-1");
      store.handleServerEvent({ type: "token", content: "Only the surviving input" }, "conv-1");
      store.handleServerEvent({ type: "turn_complete", turn_id: "turn-2" }, "conv-1");
      expect(kept.get(clientId)?.attachments).toEqual([image]);
      store.reconcileWaitingSends("conv-1", null, [recordedRow("other", "completed")], [],
        store.sendsLookedFor("conv-1", null));
      expect(store.streamFor("conv-1").waitingSends[0]?.unconfirmed).toContain("a plugin refused it");
    },
  );

  it("keeps the original through a branch copy made before admission", () => {
    const { store, kept, clientId, drain } = heldFollowUp();
    drain();
    const copy = { ...recordedRow(clientId), thread_id: "branch", turn_id: null, turn_state: null };
    store.reconcileWaitingSends("conv-1", "branch", [copy], [], store.sendsLookedFor("conv-1", "branch"));
    expect(kept.get(clientId)?.attachments).toEqual([image]);
    store.handleServerEvent({
      type: "message_refused", client_id: clientId, code: "request_failed", message: "A plugin refused this.",
    }, "conv-1");
    expect(store.streamFor("conv-1").refusedSends[0]?.attachments).toEqual([image]);
  });

  it("is held again, and not given back, where a stop returns it to the queue", () => {
    const { store, kept, clientId, drain } = heldFollowUp();
    drain();
    store.handleServerEvent({ type: "messages_removed", session_id: "conv-1", message_ids: ["msg-2"] }, "conv-1");
    store.handleServerEvent({ type: "queue_restored", session_id: "conv-1", inputs: [queuedView(clientId)] }, "conv-1");
    store.handleServerEvent({ type: "cancelled", turn_id: "turn-2" }, "conv-1");

    expect(kept.get(clientId)?.state).toBe("held");
    expect(store.givenBackIn).toEqual([]);
    // The turn it was drained for says nothing more of it.
    store.handleServerEvent({ type: "turn_complete", turn_id: "turn-2" }, "conv-1");
    expect(kept.has(clientId)).toBe(true);
  });

  it("is given back by the record where it was refused with nobody connected to be told", () => {
    const { store, kept, clientId } = heldFollowUp();
    const looking = store.sendsLookedFor("conv-1", null);
    expect(looking.has(clientId)).toBe(true);
    // Still in the queue, then in a turn that has not ended, then in neither.
    store.reconcileWaitingSends("conv-1", null, [], [queuedView(clientId)], looking);
    expect(store.givenBackIn).toEqual([]);
    store.reconcileWaitingSends("conv-1", null, [recordedRow(clientId)], [], looking);
    expect(store.givenBackIn).toEqual([]);

    store.reconcileWaitingSends("conv-1", null, [], [], store.sendsLookedFor("conv-1", null));
    expect(store.streamFor("conv-1").waitingSends).toEqual([expect.objectContaining({
      client_id: clientId, attachments: [image],
      unconfirmed: "Swage held this message for the next turn, and then a plugin refused it, so it did not reach the agent. The conversation says why.",
    })]);
    // Opening the page again looks for it again, as one that was held.
    expect(kept.get(clientId)?.state).toBe("held");
  });

  it("keeps the offer made by an idle read when an older queue arrives afterwards", () => {
    const { store, clientId } = heldFollowUp();
    const stale = store.sendsLookedFor("conv-1", null);
    store.reconcileWaitingSends("conv-1", null, [], [], store.sendsLookedFor("conv-1", null));
    store.reconcileWaitingSends("conv-1", null, [], [queuedView(clientId)], stale);
    store.reconcileAfterReconnect(store.activeTurnGeneration, "conv-1", [], [queuedView(clientId)]);
    expect(store.streamFor("conv-1").waitingSends[0]?.unconfirmed).toContain("a plugin refused it");
  });

  it("is not called lost by a record read before the gateway said that it holds it", () => {
    const { store } = conversation(true);
    store.takeUpKeptSends([{
      client_id: "slow", conversation_id: "conv-1", thread_id: null, content: "Taken in slowly",
      timestamp: "2026-12-26T00:00:00Z", state: "written",
    }]);
    const looking = store.sendsLookedFor("conv-1", null);
    store.handleServerEvent({ type: "message_queued", session_id: "conv-1", queued: queuedView("slow") }, "conv-1");

    store.reconcileWaitingSends("conv-1", null, [], [], looking);
    expect(store.givenBackIn).toEqual([]);
  });

  // ---- While it is on its way ---------------------------------------------

  it.each([
    ["the gateway is still taking it in", { arriving: ["on-its-way"] }],
    ["the gateway has not noticed that its page has gone", { view: "page-before" }],
  ])("is not offered back while %s", (_why, onTheWay) => {
    const { store } = conversation(true);
    store.takeUpKeptSends([{
      client_id: "on-its-way", conversation_id: "conv-1", thread_id: null, content: "Sent as the page closed",
      timestamp: "2026-12-26T00:00:00Z", state: "written", page: "page-before",
    }]);
    const read = (record: Parameters<typeof store.reconcileWaitingSends>[5]) =>
      store.reconcileWaitingSends("conv-1", null, [], [], store.sendsLookedFor("conv-1", null), record);

    expect(read(onTheWay), "the record is to be read again").toBe(true);
    expect(store.givenBackIn).toEqual([]);
    expect(store.streamFor("conv-1").waitingSends).toEqual([
      expect.not.objectContaining({ unconfirmed: expect.anything() }),
    ]);

    // Once nothing is on its way, the record's word is final.
    expect(read({ view: "another-page" })).toBe(false);
    expect(store.givenBackIn).toEqual([{ clientId: "on-its-way", conversationId: "conv-1", threadId: null }]);
  });

  it("trusts the queue over a saved refusal and checks for a later veto as a held message", () => {
    const { store } = conversation(true);
    store.takeUpKeptSends([{
      client_id: "later", conversation_id: "conv-1", thread_id: null, content: "Follow-up",
      timestamp: "2026-12-26T00:00:00Z", state: "returned", reason: "Old reason", attachments: [image],
    }]);
    const looking = () => store.sendsLookedFor("conv-1", null);
    store.reconcileWaitingSends("conv-1", null, [], [queuedView("later")], looking());
    expect(store.givenBackIn).toEqual([]);
    store.reconcileWaitingSends("conv-1", null, [], [], looking());
    expect(store.streamFor("conv-1").waitingSends).toEqual([expect.objectContaining({
      client_id: "later", attachments: [image], unconfirmed: expect.stringContaining("a plugin refused it"),
    })]);
  });

  it("checks a branch's saved waiting message even when another tab reports it returned", async () => {
    const { store, kept } = conversation(true);
    const saved = {
      client_id: "later", conversation_id: "conv-1", thread_id: "branch", content: "A follow-up",
      timestamp: "2026-12-26T00:00:00Z", state: "waiting" as const, page: "previous",
    };
    store.takeUpKeptSends([saved]);
    const looking = () => store.sendsLookedFor("conv-1", "branch");
    expect(store.sendsLookedFor("conv-1", null).size).toBe(0);
    for (const record of [{ view: "previous" }, { arriving: ["later"] }]) {
      expect(store.reconcileWaitingSends("conv-1", "branch", [], [], looking(), record)).toBe(true);
      expect(store.givenBackIn).toEqual([]);
    }

    const before = looking();
    await store.syncKeptSendFromStorage("later", async () => ({ ...saved, state: "returned", reason: "Not sent." }));
    store.reconcileWaitingSends("conv-1", "branch", [], [], before);
    expect(store.givenBackIn).toEqual([]);
    store.reconcileWaitingSends("conv-1", "branch", [], [{ ...queuedView("later"), thread_id: "branch" }], looking());
    expect(store.givenBackIn).toEqual([]);
    expect(kept.get("later")?.state).toBe("held");
  });

  it("goes on waiting in its place where it began the turn and is still being taken in after a reconnect", () => {
    const { store, conversationStore, lastSent } = conversation(true);
    store.startTurn("Sent as the connection dropped");
    const clientId = lastSent();
    const arriving = { arriving: [clientId] };
    expect(store.requestStillComing("conv-1", arriving)).toBe(true);
    store.reconcileAfterReconnect(store.activeTurnGeneration, "conv-1", [], [], true, arriving);

    expect(store.streamFor("conv-1").isStreaming).toBe(true);
    expect(store.givenBackIn).toEqual([]);
    expect(conversationStore.discardOptimisticRequest).not.toHaveBeenCalled();

    store.reconcileAfterReconnect(store.activeTurnGeneration, "conv-1", [], [], true, {});
    expect(store.givenBackIn).toEqual([{ clientId, conversationId: "conv-1", threadId: null }]);
  });

  it("is looked for once its connection has gone, and not where it went out on the next", () => {
    const { store, lastSent } = conversation(true);
    store.startTurn("First request");
    store.handleServerEvent({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: lastSent() }, "conv-1");
    store.handleServerEvent({ type: "token", content: "Working" }, "conv-1");
    store.startTurn("Lost with the connection");
    const lost = lastSent();
    store.startTurn("Written to the next one");
    const written = lastSent();
    expect(store.adriftSends("conv-1")).toEqual([]);

    store.connectionReplaced("conv-1", new Set([written]));
    expect(store.adriftSends("conv-1")).toEqual([
      { conversationId: "conv-1", clientId: lost, threadId: null },
    ]);
  });

  it("names the page that sent it for as long as it is kept, whichever page has it", () => {
    const kept = new Map<string, KeptSend>();
    const conv = createMockConversationStore();
    const store = createStreamingStore({
      conversationStore: { ...conv, activeConversation: { ...conv.activeConversation, id: "conv-1" } },
      keptSends: { put: (send) => kept.set(send.client_id, send), remove: (clientId) => kept.delete(clientId) },
      page: "this-page",
    });
    store.startTurn("Sent from here");
    expect([...kept.values()]).toEqual([expect.objectContaining({ page: "this-page" })]);

    store.takeUpKeptSends([{
      client_id: "waited", conversation_id: "conv-1", thread_id: null, content: "Never left the other page",
      timestamp: "2026-12-26T00:00:00Z", state: "waiting", page: "page-before",
    }]);
    store.reconcileWaitingSends("conv-1", null, [], [], store.sendsLookedFor("conv-1", null));
    expect(kept.get("waited")).toEqual(expect.objectContaining({ page: "page-before", state: "returned" }));
  });
});
