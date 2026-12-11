/**
 * Tests for the WebSocket client.
 *
 * WebSocket is mocked with a controlled stub so tests do not need a live
 * server. All timer-based behaviour (reconnection backoff) is driven via
 * vitest's fake timers.
 *
 * Scenarios covered:
 *   - connect() opens a WebSocket to the correct URL
 *   - open event → "connected" status
 *   - send() serialises ClientEvent to JSON
 *   - incoming messages dispatched to handlers
 *   - event payloads forwarded without a hard-coded allow-list
 *   - disconnect() closes cleanly, no reconnect
 *   - unexpected close after open → "reconnecting" + backoff retry
 *   - opening transport failure retries; a confirmed duplicate owner waits for Retry
 *   - exponential backoff between reconnect attempts, from the base again
 *     after a connection that held steady
 */
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";

import { createConnectionStore } from "../stores/connection";
import { createConversationStore } from "../stores/conversations";
import { createStreamingStore } from "../stores/streaming";
import type { ServerEvent } from "../types";
import { createWebSocketClient } from "../api/websocket";
import * as conversationsApi from "../api/conversations";
import { ApiError } from "../api/error";
import { MockWebSocket, installMockWebSocket, latestWs } from "./fixtures/websocket";

vi.mock("../api/gateway-socket", () => import("./fixtures/gateway-socket"));

// ---------------------------------------------------------------------------
// Setup / teardown
// ---------------------------------------------------------------------------

beforeEach(() => {
  installMockWebSocket();
  vi.spyOn(conversationsApi, "getConversation").mockRejectedValue(new TypeError("Network unavailable"));
  vi.useFakeTimers();
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

// ---------------------------------------------------------------------------
// connect()
// ---------------------------------------------------------------------------

describe("connect", () => {
  it("creates a WebSocket to the correct URL", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.connect("conv-abc");

    expect(MockWebSocket.instances).toHaveLength(1);
    expect(MockWebSocket.instances[0].url).toBe(
      "ws://localhost:3000/api/conversations/conv-abc/ws",
    );
  });

  it("emits 'connected' status when the socket opens", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const statuses: string[] = [];
    client.onStatusChange((s) => statuses.push(s));

    client.connect("conv-abc");
    latestWs().simulateOpen();

    expect(statuses).toContain("connected");
  });

  it("replaces an existing connection when called again", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.connect("conv-1");
    latestWs().simulateOpen();

    client.connect("conv-2");

    // Old socket should be closed; new one created for conv-2.
    expect(MockWebSocket.instances).toHaveLength(2);
    expect(latestWs().url).toContain("conv-2");
  });
});

// ---------------------------------------------------------------------------
// send()
// ---------------------------------------------------------------------------

describe("send", () => {
  it("serialises a send_message event as JSON", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.connect("conv-abc");
    latestWs().simulateOpen();

    client.send({ type: "send_message", content: "Hello, Swage" });

    // sentMessages[0] is the automatic tools subscribe sent on open;
    // sentMessages[1] is the explicit send_message call.
    const sent = latestWs().sentMessages;
    expect(sent).toHaveLength(2);
    expect(JSON.parse(sent[1])).toEqual({
      type: "send_message",
      content: "Hello, Swage",
    });
  });

  it("does not throw when called before the socket is open", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.connect("conv-abc");
    // Intentionally do NOT call simulateOpen.

    expect(() => client.send({ type: "unsubscribe", channels: ["tools"] })).not.toThrow();
    expect(latestWs().sentMessages).toHaveLength(0);
  });

  it("queues frames during the handshake and flushes them once open", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.connect("conv-abc");
    client.send({ type: "send_message", content: "queued during handshake" });
    expect(latestWs().sentMessages).toHaveLength(0);

    latestWs().simulateOpen();

    // sentMessages[0] is the automatic subscribe; the queued frame follows.
    const sent = latestWs().sentMessages;
    expect(sent).toHaveLength(2);
    expect(JSON.parse(sent[1])).toEqual({
      type: "send_message",
      content: "queued during handshake",
    });
  });

  it("does not carry queued frames into a different conversation's socket", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.connect("conv-1");
    client.send({ type: "send_message", content: "meant for conv-1" });

    client.connect("conv-2");
    latestWs().simulateOpen();

    // Only the automatic subscribe — the stale frame must not leak across.
    expect(latestWs().sentMessages).toHaveLength(1);
  });

  it("identifies each frame lost to a handshake rejection", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const received: ServerEvent[] = [];
    client.onEvent((e) => received.push(e));

    client.connect("conv-abc");
    client.send({ type: "send_message", content: "Same text", client_id: "first-id" });
    client.send({ type: "send_message", content: "Same text", client_id: "second-id" });
    latestWs().simulateUnexpectedClose(1006);

    expect(received).toEqual(["first-id", "second-id"].map((deliveryClientId) => ({
      type: "error",
      code: "not_connected",
      message: "Not connected to the conversation — the message was not sent.",
      deliveryClientId,
    })));
  });

  it("emits a delivery error instead of silently dropping a frame sent with no socket", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const received: ServerEvent[] = [];
    client.onEvent((e) => received.push(e));

    client.send({ type: "send_message", content: "nowhere to go", client_id: "send-id" });

    expect(received).toContainEqual(
      expect.objectContaining({ type: "error", code: "not_connected", deliveryClientId: "send-id" }),
    );
  });
});

// ---------------------------------------------------------------------------
// Server event dispatch
// ---------------------------------------------------------------------------

describe("server event dispatch", () => {
  it("passes token events to registered handlers", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const received: ServerEvent[] = [];
    client.onEvent((e) => received.push(e));

    client.connect("conv-abc");
    latestWs().simulateOpen();
    latestWs().simulateMessage({ type: "token", content: "Hello" });

    expect(received).toHaveLength(1);
    expect(received[0]).toEqual({ type: "token", content: "Hello" });
  });

  it("passes turn_complete events to handlers", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const received: ServerEvent[] = [];
    client.onEvent((e) => received.push(e));

    client.connect("conv-abc");
    latestWs().simulateOpen();
    latestWs().simulateMessage({ type: "turn_complete", turn_id: "t-42" });

    expect(received[0]).toEqual({ type: "turn_complete", turn_id: "t-42" });
  });

  it("passes output_schema_failed events to handlers", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const received: ServerEvent[] = [];
    client.onEvent((e) => received.push(e));

    client.connect("conv-abc");
    latestWs().simulateOpen();
    latestWs().simulateMessage({
      type: "output_schema_failed", failure_message: "Structured output validation failed after 3 attempts: /answer: is required",
      turn_id: "t-42",
      attempts: 3,
      errors: [{ path: "/answer", message: "is required" }],
    });

    expect(received[0]).toEqual({
      type: "output_schema_failed", failure_message: "Structured output validation failed after 3 attempts: /answer: is required",
      turn_id: "t-42",
      attempts: 3,
      errors: [{ path: "/answer", message: "is required" }],
    });
  });

  it("wraps unknown event types without pretending they are known", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const received: ServerEvent[] = [];
    client.onEvent((e) => received.push(e));

    client.connect("conv-abc");
    latestWs().simulateOpen();

    // A hypothetical future event type — must not be dropped or mis-typed as a known event.
    expect(() =>
      latestWs().simulateMessage({ type: "future_event", payload: "x" }),
    ).not.toThrow();
    expect(received).toEqual([
      {
        type: "unknown",
        event_type: "future_event",
        payload: { type: "future_event", payload: "x" },
      },
    ]);
  });

  it("surfaces malformed JSON frames as an error event", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const statuses: string[] = [];
    const received: ServerEvent[] = [];
    client.onStatusChange((status) => statuses.push(status));
    client.onEvent((event) => received.push(event));

    client.connect("conv-abc");
    latestWs().simulateOpen();

    expect(() => latestWs().simulateRawMessage("not-json{{")).not.toThrow();
    expect(statuses.at(-1)).toBe("connected");
    expect(received).toContainEqual({
      type: "error",
      code: "invalid_frame",
      message: "Received a malformed WebSocket frame from the gateway.",
    });
  });
});

// ---------------------------------------------------------------------------
// disconnect()
// ---------------------------------------------------------------------------

describe("disconnect", () => {
  it("emits 'disconnected' status on clean close", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const statuses: string[] = [];
    client.onStatusChange((s) => statuses.push(s));

    client.connect("conv-abc");
    latestWs().simulateOpen();
    client.disconnect();

    expect(statuses).toContain("disconnected");
  });

  it("does not schedule any reconnection after a clean disconnect", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const statuses: string[] = [];
    client.onStatusChange((s) => statuses.push(s));

    client.connect("conv-abc");
    latestWs().simulateOpen();
    client.disconnect();

    // Advance well past any backoff window.
    vi.advanceTimersByTime(60_000);

    expect(MockWebSocket.instances).toHaveLength(1);
    expect(statuses).not.toContain("reconnecting");
  });
});

// ---------------------------------------------------------------------------
// Reconnection
// ---------------------------------------------------------------------------

describe("reconnection on unexpected close", () => {
  it("emits 'reconnecting' and creates a new WebSocket after the first backoff", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const statuses: string[] = [];
    client.onStatusChange((s) => statuses.push(s));

    client.connect("conv-abc");
    latestWs().simulateOpen();
    latestWs().simulateUnexpectedClose();

    expect(statuses).toContain("reconnecting");

    vi.advanceTimersByTime(1_100); // past the 1 000 ms base delay

    expect(MockWebSocket.instances).toHaveLength(2);
  });

  it("uses exponential backoff: second delay is double the first", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });

    // First connection + drop → reconnect after 1 000 ms
    client.connect("conv-abc");
    latestWs().simulateOpen();
    latestWs().simulateUnexpectedClose();

    vi.advanceTimersByTime(1_000);
    expect(MockWebSocket.instances).toHaveLength(2); // second attempt created

    // Second connection + drop → reconnect after 2 000 ms
    latestWs().simulateOpen();
    latestWs().simulateUnexpectedClose();

    vi.advanceTimersByTime(1_000); // only 1 000 ms elapsed — too soon
    expect(MockWebSocket.instances).toHaveLength(2); // not yet

    vi.advanceTimersByTime(1_000); // now at 2 000 ms — fires
    expect(MockWebSocket.instances).toHaveLength(3);
  });

  it("resets backoff delay when connect() is called explicitly", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });

    // Build up delay to 2 000 ms via two automatic reconnect cycles.
    client.connect("conv-abc");
    latestWs().simulateOpen();
    latestWs().simulateUnexpectedClose(); // → 1 000 ms delay, reconnectDelay grows to 2 000
    vi.advanceTimersByTime(1_000); // ws2 reconnects

    latestWs().simulateOpen();
    latestWs().simulateUnexpectedClose(); // → 2 000 ms delay, reconnectDelay grows to 4 000
    vi.advanceTimersByTime(2_000); // ws3 reconnects

    // Explicit connect() resets the backoff to the base delay.
    client.connect("conv-abc");
    expect(MockWebSocket.instances).toHaveLength(4); // explicit connect created ws4

    // Drop ws4 — should now use the base 1 000 ms delay again.
    latestWs().simulateOpen();
    latestWs().simulateUnexpectedClose();
    vi.advanceTimersByTime(1_000);
    expect(MockWebSocket.instances).toHaveLength(5);
  });

  it("retries from the base delay after a connection that held steady", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });

    // Two quick drops grow the delay to 4 000 ms.
    client.connect("conv-abc");
    latestWs().simulateOpen();
    latestWs().simulateUnexpectedClose();
    vi.advanceTimersByTime(1_000);
    latestWs().simulateOpen();
    latestWs().simulateUnexpectedClose();
    vi.advanceTimersByTime(2_000);
    expect(MockWebSocket.instances).toHaveLength(3);

    // The third connection holds for as long as the longest delay, then drops.
    latestWs().simulateOpen();
    vi.advanceTimersByTime(30_000);
    latestWs().simulateUnexpectedClose();

    vi.advanceTimersByTime(1_000);
    expect(MockWebSocket.instances).toHaveLength(4);
  });

  it("keeps backing off while each connection drops soon after it opens", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });

    client.connect("conv-abc");
    latestWs().simulateOpen();
    latestWs().simulateUnexpectedClose();
    vi.advanceTimersByTime(1_000);
    latestWs().simulateOpen();
    latestWs().simulateUnexpectedClose();
    vi.advanceTimersByTime(2_000);

    // The third connection holds for less than the longest delay.
    latestWs().simulateOpen();
    vi.advanceTimersByTime(29_000);
    latestWs().simulateUnexpectedClose();

    vi.advanceTimersByTime(3_999);
    expect(MockWebSocket.instances).toHaveLength(3);
    vi.advanceTimersByTime(1);
    expect(MockWebSocket.instances).toHaveLength(4);
  });
});

// ---------------------------------------------------------------------------
// Observability subscription on open
// ---------------------------------------------------------------------------

describe("observability channel subscription", () => {
  it("subscribes to the live channels rendered by the conversation UI", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.connect("conv-abc");
    latestWs().simulateOpen();

    const sent = latestWs().sentMessages;
    expect(sent).toHaveLength(1);
    expect(JSON.parse(sent[0])).toEqual({
      type: "subscribe",
      channels: ["tools", "retry"],
    });
  });

  it("dispatches context_assembled events to handlers", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const received: ServerEvent[] = [];
    client.onEvent((e) => received.push(e));

    client.connect("conv-abc");
    latestWs().simulateOpen();
    latestWs().simulateMessage({
      type: "context_assembled",
      turn_id: "t-1",
      report: { errors: [] },
    });

    expect(received).toHaveLength(1);
    expect(received[0].type).toBe("context_assembled");
  });

  it("dispatches shutdown events to handlers", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const received: ServerEvent[] = [];
    client.onEvent((e) => received.push(e));

    client.connect("conv-abc");
    latestWs().simulateOpen();
    latestWs().simulateMessage({ type: "shutdown", reason: "admin shutdown request" });

    expect(received).toHaveLength(1);
    expect(received[0].type).toBe("shutdown");
  });
});

// ---------------------------------------------------------------------------
// Handshake rejection (covers HTTP 409 Conflict / duplicate tab)
// ---------------------------------------------------------------------------

describe("connection failure classification", () => {
  it("opens a replacement after an off-screen opening send releases its failed client", async () => {
    const onReconnect = vi.fn();
    const store = createConnectionStore({
      onReconnect,
      wsClientFactory: () => createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" }),
    });
    store.onServerEvent((event, id) => {
      if (event.type === "error" && event.code === "not_connected") store.setStreamActive?.(id, false);
    });

    store.connectTo("opening");
    const opening = latestWs();
    store.setStreamActive?.("opening", true);
    store.sendMessage("opening", "First message", null, [], null, "opening-send");
    store.connectTo("other");
    latestWs().simulateOpen();
    opening.simulateUnexpectedClose();
    await vi.advanceTimersByTimeAsync(1_000);
    expect(MockWebSocket.instances).toHaveLength(2);
    expect(store.status).toBe("connected");

    store.connectTo("opening");
    expect(MockWebSocket.instances).toHaveLength(3);
    expect(latestWs().url).toContain("/opening/ws");
    latestWs().simulateOpen();
    expect(store.status).toBe("connected");
    expect(onReconnect).toHaveBeenCalledWith("opening", false);
    store.disconnect();
  });

  it("keeps the live reply when an approval frame cannot be delivered", () => {
    const streaming = createStreamingStore();
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.onEvent((event) => streaming.handleServerEvent(event, "conv-abc"));
    streaming.handleServerEvent({
      type: "turn_started", turn_id: "turn-1", thread_id: "root-1",
    }, "conv-abc");
    streaming.handleServerEvent({ type: "token", content: "Partial" }, "conv-abc");

    client.send({ type: "approval_decision", approval_id: "approval-1", decision: "approved" });

    expect(streaming.streamFor("conv-abc")).toMatchObject({
      isStreaming: true, streamedContent: "Partial", turnError: null,
    });
  });

  it("fails an opening message when ownership is refused after upgrade", async () => {
    const { createStreamingStore } = await import("../stores/streaming");
    const streaming = createStreamingStore();
    const store = createConnectionStore({
      wsClientFactory: () => createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" }),
    });
    store.onServerEvent(event => streaming.handleServerEvent(event));
    store.connectTo("conv-opening");
    streaming.startTurn("Queued while opening");
    store.sendMessage("conv-opening", "Queued while opening");
    expect(streaming.isStreaming).toBe(true);
    latestWs().simulateOpen();
    latestWs().simulateMessage({ type: "error", code: "already_connected", message: "Already owned" });

    expect(streaming.turnError?.code).toBe("not_connected");
    expect(streaming.turnError?.message).toContain("message was not sent");
    expect(streaming.isStreaming).toBe(false);
    expect(store.errorMessage).toContain("another tab");
  });

  it.each([404, 422])("stops retrying an unavailable conversation (HTTP %s) and allows explicit Retry", async (status) => {
    const lookup = vi.spyOn(conversationsApi, "getConversation").mockRejectedValue(
      new ApiError(status, status === 404 ? "not_found" : "validation_error", "Conversation no longer exists"),
    );
    const store = createConnectionStore({
      wsClientFactory: () => createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" }),
    });
    store.connectTo("conv-deleted");
    latestWs().simulateUnexpectedClose();
    await vi.advanceTimersByTimeAsync(0);
    expect(store.status).toBe("error");
    expect(store.errorMessage).toContain("Conversation no longer exists");
    expect(lookup).toHaveBeenCalledWith("conv-deleted");
    await vi.advanceTimersByTimeAsync(60_000);
    expect(MockWebSocket.instances).toHaveLength(1);
    store.connectTo("conv-deleted");
    expect(MockWebSocket.instances).toHaveLength(2);
  });

  it("retries an opening transport failure without claiming another tab", async () => {
    const store = createConnectionStore({ wsClientFactory: () => createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" }) });
    store.connectTo("conv-abc");
    latestWs().simulateUnexpectedClose(1006);
    expect(store.status).toBe("reconnecting");
    expect(store.errorMessage ?? "").not.toContain("another tab");
    await vi.advanceTimersByTimeAsync(0);
    vi.advanceTimersByTime(1_000);
    expect(MockWebSocket.instances).toHaveLength(2);
    latestWs().simulateOpen();
    expect(store.status).toBe("connected");
    expect(store.errorMessage).toBeNull();
    store.sendMessage("conv-abc", "After recovery");
    expect(latestWs().sentMessages.map(frame => JSON.parse(frame))).toContainEqual({ type: "send_message", content: "After recovery" });
  });

  it("reports a gateway-confirmed duplicate owner and clears it on retry", () => {
    const store = createConnectionStore({ wsClientFactory: () => createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" }) });
    const received: ServerEvent[] = [];
    store.onServerEvent(event => received.push(event));
    const conversationId = "90257eb5-4078-47b3-a997-8f2fc8d72953";
    const rawMessage = `Conversation ${conversationId} already has an active connection`;
    store.connectTo(conversationId);
    latestWs().simulateOpen();
    latestWs().simulateMessage({ type: "error", code: "already_connected", message: rawMessage });
    latestWs().simulateUnexpectedClose(1000);
    expect(store.status).toBe("error");
    expect(store.errorMessage).toBe("This conversation is open in another tab. Switch to that tab to continue, or close it and retry here.");
    expect(store.errorMessage).not.toContain(rawMessage);
    expect(store.errorMessage).not.toContain(conversationId);
    expect(received).toEqual([]);
    vi.advanceTimersByTime(60_000);
    expect(MockWebSocket.instances).toHaveLength(1);
    store.connectTo(conversationId);
    latestWs().simulateOpen();
    expect(store.status).toBe("connected");
    expect(store.errorMessage).toBeNull();
  });

  it("keeps a running turn active when reconnect is refused by another owner", async () => {
    const { createStreamingStore } = await import("../stores/streaming");
    const streaming = createStreamingStore();
    const store = createConnectionStore({
      wsClientFactory: () => createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" }),
    });
    const received: ServerEvent[] = [];
    store.onServerEvent((event, id) => {
      received.push(event);
      streaming.handleServerEvent(event, id);
    });
    const id = "conv-running";
    store.connectTo(id);
    latestWs().simulateOpen();
    latestWs().simulateMessage({ type: "queue_drained", session_id: id, turn_id: "turn-1", queued_ids: [] });
    latestWs().simulateMessage({ type: "token", content: "Still working" });
    const stream = streaming.streamFor!(id);
    expect(stream.isStreaming).toBe(true);
    expect(stream.streamedContent).toBe("Still working");
    const startedAt = stream.turnStartedAt;
    const generation = stream.activeTurnGeneration;

    latestWs().simulateUnexpectedClose();
    expect(store.status).toBe("reconnecting");
    expect(stream.isStreaming).toBe(true);
    vi.advanceTimersByTime(1_000);
    latestWs().simulateOpen();
    expect(stream.isStreaming).toBe(true);
    latestWs().simulateMessage({ type: "error", code: "already_connected", message: "Conversation already has an active connection" });

    expect(store.status).toBe("error");
    expect(store.errorMessage).toBe("This conversation is open in another tab. Switch to that tab to continue, or close it and retry here.");
    expect(stream.isStreaming).toBe(true);
    expect(stream.streamedContent).toBe("Still working");
    expect(stream.turnStartedAt).toBe(startedAt);
    expect(stream.activeTurnGeneration).toBe(generation);
    expect(stream.turnError).toBeNull();
    expect(received.some(event => event.type === "error")).toBe(false);
    vi.advanceTimersByTime(60_000);
    expect(MockWebSocket.instances).toHaveLength(2);
  });

  it("keeps ownership errors out of the turn through successful Retry without sending", async () => {
    const { createStreamingStore } = await import("../stores/streaming");
    const streaming = createStreamingStore();
    const store = createConnectionStore({
      wsClientFactory: () => createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" }),
      onReconnect: id => streaming.clearConnectionError(id),
    });
    store.onServerEvent((event, id) => streaming.handleServerEvent(event, id));
    store.connectTo("conv-ownership");
    latestWs().simulateOpen();
    latestWs().simulateMessage({ type: "error", code: "already_connected", message: "Conversation already has an active connection" });
    expect(store.errorMessage).toContain("another tab");
    expect(streaming.streamFor!("conv-ownership").turnError).toBeNull();
    store.connectTo("conv-ownership");
    expect(streaming.streamFor!("conv-ownership").turnError).toBeNull();
    latestWs().simulateOpen();
    expect(store.status).toBe("connected");
    expect(store.errorMessage).toBeNull();
    expect(streaming.streamFor!("conv-ownership").turnError).toBeNull();
    expect(MockWebSocket.instances.flatMap(socket => socket.sentMessages)
      .map(frame => JSON.parse(frame)).filter(frame => frame.type === "send_message")).toEqual([]);
  });

  it("ignores a late close from a replaced socket", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const statuses: string[] = [];
    client.onStatusChange(status => statuses.push(status));
    client.connect("conv-a");
    const oldSocket = latestWs();
    oldSocket.simulateOpen();
    client.connect("conv-b");
    latestWs().simulateOpen();
    oldSocket.simulateUnexpectedClose();
    expect(statuses.at(-1)).toBe("connected");
    vi.advanceTimersByTime(60_000);
    expect(MockWebSocket.instances).toHaveLength(2);
  });
});

describe("queued input transport", () => {
  it("updates queue, recorded rows and stream state from raw WebSocket frames", async () => {
    vi.spyOn(conversationsApi, "createConversation").mockResolvedValue({
      permission_preset: "workspace",
      id: "conv-1", agent_id: "gateway",
      agent_display_name: "Swage default", topic_id: "topic-1",
      created_at: "2026-10-04T10:00:00Z", last_activity: "2026-10-04T10:00:00Z",
    });
    vi.spyOn(conversationsApi, "listConversations").mockResolvedValue([]);
    const conversations = createConversationStore();
    await conversations.createConversation("topic-1");
    const streaming = createStreamingStore({ conversationStore: conversations });
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.onEvent((event) => streaming.handleServerEvent(event, "conv-1"));
    client.connect("conv-1");
    latestWs().simulateOpen();
    const queued = {
      id: "queued-1", origin: "user", content: "follow up", attachments: [],
      thread_id: "root-1",
      queued_at: "2026-10-04T10:00:01Z",
    };
    latestWs().simulateMessage({ type: "message_queued", session_id: "conv-1", queued });
    expect(conversations.activeConversation?.queued?.map((item) => item.content)).toEqual(["follow up"]);
    latestWs().simulateMessage({
      type: "message_appended", session_id: "conv-1", message: {
        id: "recorded-1", thread_id: "thread-1", turn_id: "turn-1", role: "user",
        origin: "user", content: "follow up", timestamp: "2026-10-04T10:00:02Z",
        turn_state: null, tool_calls: [],
      },
    });
    expect(conversations.activeConversation?.messages.map((item) => item.content)).toEqual(["follow up"]);
    latestWs().simulateMessage({
      type: "queue_drained", thread_id: "thread-1", session_id: "conv-1", turn_id: "turn-1", queued_ids: ["queued-1"],
    });
    expect(conversations.activeConversation?.queued).toEqual([]);
    expect(streaming.isStreaming).toBe(true);
    client.disconnect();
  });
});
