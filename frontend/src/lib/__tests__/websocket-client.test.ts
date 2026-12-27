/**
 * Tests for the WebSocket client.
 *
 * WebSocket is mocked with a controlled stub so tests do not need a live
 * server. All timer-based behaviour (reconnection backoff) is driven via
 * vitest's fake timers.
 *
 * Scenarios covered:
 *   - connect() opens a WebSocket to the correct URL
 *   - `attached` → "connected" status; the channels ride the address
 *   - each heartbeat answered at once; a socket silent for the limit is
 *     taken for dead and replaced
 *   - send() serialises ClientEvent to JSON
 *   - a frame sent before the gateway admits a socket waits, goes once on
 *     the socket that is admitted, and is reported unsent with its reason
 *     where no socket is
 *   - incoming messages dispatched to handlers
 *   - event payloads forwarded without a hard-coded allow-list
 *   - disconnect() closes cleanly, no reconnect
 *   - unexpected close after open → "reconnecting" + backoff retry
 *   - opening transport failure retries; a view refused for another's hold
 *     keeps dialling until it is admitted, and says another tab holds the
 *     conversation only once it has been refused twice running
 *   - exponential backoff between reconnect attempts, from the base again
 *     after a connection that held steady
 */
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";

import { makeConversationDetail } from "./fixtures/conversations";
import { createConnectionStore } from "../stores/connection";
import { createConversationStore } from "../stores/conversations";
import { createStreamingStore } from "../stores/streaming";
import type { ServerEvent } from "../types";
import { createWebSocketClient } from "../api/websocket";
import * as conversationsApi from "../api/conversations";
import { ApiError } from "../api/error";
import { MockWebSocket, installMockWebSocket, latestWs } from "./fixtures/websocket";

vi.mock("../api/gateway-socket", () => import("./fixtures/gateway-socket"));

// A silence limit no test outlasts, for a test whose gateway is quiet for
// reasons that are not its subject.
const HEARD_THROUGHOUT = { silence_limit_ms: 3_600_000 };

const REFUSED_FOR_ANOTHER_TAB = "This conversation is open in another tab. It opens here once that tab closes.";

/** The gateway refuses the socket dialled last: another view answered for the conversation. */
function refuseLatest(message = "Already owned"): void {
  latestWs().simulateOpen();
  latestWs().simulateMessage({ type: "error", code: "already_connected", message });
}

/** Refused, asked again after the short wait, and refused again: another view is shown to hold it. */
function refuseTwiceRunning(message?: string): void {
  refuseLatest(message);
  vi.advanceTimersByTime(1_000);
  refuseLatest(message);
}

function sentFrames(socket: MockWebSocket = latestWs()): unknown[] {
  return socket.sentMessages.map((frame) => JSON.parse(frame));
}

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
      "ws://localhost:3000/api/conversations/conv-abc/ws?channels=tools%2Cretry",
    );
  });

  it("names the page it connects from, the same on every socket", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000", view: "page-1" });
    client.connect("conv-abc");
    client.connect("conv-def");

    expect(MockWebSocket.instances.map(({ url }) => url)).toEqual([
      "ws://localhost:3000/api/conversations/conv-abc/ws?channels=tools%2Cretry&view=page-1",
      "ws://localhost:3000/api/conversations/conv-def/ws?channels=tools%2Cretry&view=page-1",
    ]);
  });

  it("is connected once the gateway says the view holds the conversation, not when the socket opens", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const statuses: string[] = [];
    client.onStatusChange((s) => statuses.push(s));

    client.connect("conv-abc");
    latestWs().simulateOpen();
    expect(statuses).not.toContain("connected");

    latestWs().simulateAttached();
    expect(statuses).toEqual(["connected"]);
  });

  it("names on connecting each message that waited for the socket and went with it", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const connected: (string[] | undefined)[] = [];
    client.onStatusChange((status, _message, writtenMessages) => {
      if (status === "connected") connected.push(writtenMessages);
    });

    client.connect("conv-abc");
    expect(client.send({ type: "send_message", content: "sent while opening", client_id: "first" })).toBe(false);
    latestWs().simulateAttached();
    expect(client.send({ type: "send_message", content: "sent once open", client_id: "second" })).toBe(true);
    latestWs().simulateUnexpectedClose();
    vi.advanceTimersByTime(1_000);
    latestWs().simulateAttached();

    expect(connected).toEqual([["first"], []]);
  });

  it("replaces an existing connection when called again", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.connect("conv-1");
    latestWs().simulateAttached();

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
    latestWs().simulateAttached();

    client.send({ type: "send_message", content: "Hello, Swage" });

    const sent = latestWs().sentMessages;
    expect(sent).toHaveLength(1);
    expect(JSON.parse(sent[0])).toEqual({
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

  it("keeps a frame sent during the handshake until the gateway admits the socket", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.connect("conv-abc");
    client.send({ type: "send_message", content: "queued during handshake" });
    expect(latestWs().sentMessages).toHaveLength(0);

    // An open socket may yet be refused, and a refused one reads nothing.
    latestWs().simulateOpen();
    expect(latestWs().sentMessages).toHaveLength(0);

    latestWs().simulateAttached();
    expect(sentFrames()).toEqual([{ type: "send_message", content: "queued during handshake" }]);
  });

  it("does not carry queued frames into a different conversation's socket", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.connect("conv-1");
    client.send({ type: "send_message", content: "meant for conv-1" });

    client.connect("conv-2");
    latestWs().simulateAttached();

    // The stale frame must not leak across.
    expect(latestWs().sentMessages).toHaveLength(0);
  });

  it("reports a message sent where no conversation is being opened, naming the message", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const received: ServerEvent[] = [];
    client.onEvent((e) => received.push(e));

    client.send({ type: "send_message", content: "nowhere to go", client_id: "send-id" });

    expect(received).toEqual([{
      type: "message_refused",
      client_id: "send-id",
      code: "not_connected",
      message: expect.stringContaining("Your message was not sent"),
    }]);
  });
});

// ---------------------------------------------------------------------------
// A message sent before the conversation is connected
// ---------------------------------------------------------------------------

describe("a message sent before the conversation is connected", () => {
  function clientWithEvents() {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const received: ServerEvent[] = [];
    const statuses: string[] = [];
    client.onEvent((event) => received.push(event));
    client.onStatusChange((status) => statuses.push(status));
    return { client, statuses, unsent: () => received.filter((event) => event.type === "message_refused") };
  }
  const everySentFrame = () => MockWebSocket.instances.flatMap((socket) => sentFrames(socket));

  it("waits through a socket that fails to open and goes once on the next", async () => {
    const { client, unsent } = clientWithEvents();
    client.connect("conv-abc");
    client.send({ type: "send_message", content: "Same text", client_id: "first-id" });
    client.send({ type: "send_message", content: "Same text", client_id: "second-id" });
    latestWs().simulateUnexpectedClose(1006);
    await vi.advanceTimersByTimeAsync(1_000);
    expect(MockWebSocket.instances).toHaveLength(2);
    expect(unsent()).toEqual([]);

    latestWs().simulateAttached();

    expect(everySentFrame()).toEqual([
      { type: "send_message", content: "Same text", client_id: "first-id" },
      { type: "send_message", content: "Same text", client_id: "second-id" },
    ]);
  });

  it("sent while the page waits to redial a dropped connection, dials at once and goes when admitted", () => {
    const { client, unsent } = clientWithEvents();
    client.connect("conv-abc");
    latestWs().simulateAttached();
    latestWs().simulateUnexpectedClose();
    expect(MockWebSocket.instances).toHaveLength(1);

    client.send({ type: "send_message", content: "typed while reconnecting", client_id: "send-id" });
    expect(MockWebSocket.instances).toHaveLength(2);
    expect(unsent()).toEqual([]);
    // The redial that was waiting its turn is not made as well.
    vi.advanceTimersByTime(1_000);
    expect(MockWebSocket.instances).toHaveLength(2);

    latestWs().simulateAttached();
    expect(everySentFrame()).toEqual([
      { type: "send_message", content: "typed while reconnecting", client_id: "send-id" },
    ]);
  });

  it("is written to no socket the gateway refuses, and goes once the conversation is let go", () => {
    const { client, statuses, unsent } = clientWithEvents();
    client.connect("conv-abc");
    client.send({ type: "send_message", content: "typed on reopening", client_id: "send-id" });

    // One refusal: a holder that has just gone can still have answered.
    refuseLatest();
    expect(statuses).toEqual(["reconnecting"]);
    expect(unsent()).toEqual([]);
    vi.advanceTimersByTime(1_000);
    latestWs().simulateAttached();

    expect(MockWebSocket.instances.map((socket) => sentFrames(socket))).toEqual([
      [],
      [{ type: "send_message", content: "typed on reopening", client_id: "send-id" }],
    ]);
    expect(statuses).toEqual(["reconnecting", "connected"]);
    expect(unsent()).toEqual([]);
  });

  it("comes back with the reason once another tab is shown to hold the conversation", () => {
    const { client, statuses, unsent } = clientWithEvents();
    client.connect("conv-abc");
    client.send({ type: "send_message", content: "typed in the second tab", client_id: "send-id" });

    refuseTwiceRunning();

    expect(statuses).toEqual(["reconnecting", "error"]);
    expect(unsent()).toEqual([{
      type: "message_refused",
      client_id: "send-id",
      code: "not_connected",
      message: expect.stringMatching(/^Your message was not sent, because this conversation is open in another tab\./),
    }]);
    expect(everySentFrame()).toEqual([]);
    // Given back, it is not sent when the other tab lets go later.
    vi.advanceTimersByTime(5_000);
    latestWs().simulateAttached();
    expect(everySentFrame()).toEqual([]);
  });

  it("comes back before the page is told that another tab holds the conversation", () => {
    // Told the other way round, the page takes the waiting message for a
    // turn the other tab is running, and reads the record for its ending.
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const told: string[] = [];
    client.onEvent((event) => told.push(event.type));
    client.onStatusChange((status) => told.push(status));
    client.connect("conv-abc");
    client.send({ type: "send_message", content: "typed in the second tab", client_id: "send-id" });

    refuseTwiceRunning();

    expect(told).toEqual(["reconnecting", "message_refused", "error"]);
  });

  it("sent to a conversation another tab holds, asks for it again at once", () => {
    const { client, unsent } = clientWithEvents();
    client.connect("conv-abc");
    refuseTwiceRunning();
    expect(MockWebSocket.instances).toHaveLength(2);

    client.send({ type: "send_message", content: "the other tab is closed now", client_id: "send-id" });
    expect(MockWebSocket.instances).toHaveLength(3);
    latestWs().simulateAttached();

    expect(sentFrames()).toEqual([
      { type: "send_message", content: "the other tab is closed now", client_id: "send-id" },
    ]);
    expect(unsent()).toEqual([]);
  });

  it("comes back with the reason when no connection is made in time, and is not sent later", async () => {
    const { client, unsent } = clientWithEvents();
    client.connect("conv-abc");
    client.send({ type: "send_message", content: "typed while the gateway was down", client_id: "send-id" });
    latestWs().simulateUnexpectedClose(1006);

    await vi.advanceTimersByTimeAsync(19_999);
    expect(unsent()).toEqual([]);
    await vi.advanceTimersByTimeAsync(1);
    expect(unsent()).toEqual([{
      type: "message_refused",
      client_id: "send-id",
      code: "not_connected",
      message: expect.stringMatching(/^Your message was not sent, because this page could not connect to the gateway\./),
    }]);

    await vi.advanceTimersByTimeAsync(30_000);
    latestWs().simulateAttached();
    expect(everySentFrame()).toEqual([]);
  });

  it("comes back at once where the conversation cannot be opened", async () => {
    vi.spyOn(conversationsApi, "getConversation").mockRejectedValue(
      new ApiError(404, "not_found", "Conversation no longer exists"),
    );
    const { client, unsent } = clientWithEvents();
    client.connect("conv-deleted");
    client.send({ type: "send_message", content: "first", client_id: "first-id" });
    latestWs().simulateUnexpectedClose();
    await vi.advanceTimersByTimeAsync(0);
    client.send({ type: "send_message", content: "second", client_id: "second-id" });

    expect(unsent()).toEqual(["first-id", "second-id"].map((client_id) => ({
      type: "message_refused",
      client_id,
      code: "not_connected",
      message: "Your message was not sent. Could not open the conversation: Conversation no longer exists",
    })));
  });

  it("goes on waiting when the page asks for the conversation again, and is sent once", () => {
    const { client, unsent } = clientWithEvents();
    client.connect("conv-abc");
    refuseTwiceRunning();
    client.send({ type: "send_message", content: "typed under the banner", client_id: "send-id" });
    // The gateway is still asking the holder; the person presses Reconnect.
    client.connect("conv-abc");
    expect(client.hasWaitingFrames()).toBe(true);
    expect(unsent()).toEqual([]);

    latestWs().simulateAttached();

    expect(everySentFrame()).toEqual([
      { type: "send_message", content: "typed under the banner", client_id: "send-id" },
    ]);
    expect(sentFrames()).toHaveLength(1);
    expect(unsent()).toEqual([]);
  });

  it("comes back with the reason when the page asks again and another tab still holds the conversation", () => {
    const { client, unsent } = clientWithEvents();
    client.connect("conv-abc");
    refuseTwiceRunning();
    client.send({ type: "send_message", content: "typed under the banner", client_id: "send-id" });
    client.connect("conv-abc");

    refuseTwiceRunning();

    expect(unsent()).toEqual([expect.objectContaining({
      client_id: "send-id",
      code: "not_connected",
      message: expect.stringMatching(/open in another tab/),
    })]);
    expect(everySentFrame()).toEqual([]);
  });

  it("keeps its twenty seconds across the page asking again", async () => {
    const { client, unsent } = clientWithEvents();
    client.connect("conv-abc");
    client.send({ type: "send_message", content: "typed while the gateway was down", client_id: "send-id" });
    await vi.advanceTimersByTimeAsync(15_000);
    client.connect("conv-abc");
    await vi.advanceTimersByTimeAsync(4_999);
    expect(unsent()).toEqual([]);
    await vi.advanceTimersByTimeAsync(1);
    expect(unsent()).toEqual([expect.objectContaining({ client_id: "send-id", code: "not_connected" })]);
  });

  it.each([
    ["the connection is closed under it", (client: ReturnType<typeof createWebSocketClient>) => client.disconnect()],
    ["the client is turned to another conversation", (client: ReturnType<typeof createWebSocketClient>) => client.connect("conv-other")],
  ])("comes back, and is sent nowhere, when %s", (_, leave) => {
    const { client, unsent } = clientWithEvents();
    client.connect("conv-abc");
    client.send({ type: "send_message", content: "typed before connecting", client_id: "send-id" });

    leave(client);

    expect(unsent()).toEqual([{
      type: "message_refused",
      client_id: "send-id",
      code: "not_connected",
      message: "Your message was not sent, because this conversation is not open here.",
    }]);
    expect(client.hasWaitingFrames()).toBe(false);
    for (const socket of MockWebSocket.instances) {
      if (socket.readyState !== MockWebSocket.CLOSED) socket.simulateAttached();
    }
    expect(everySentFrame()).toEqual([]);
    // Told once: its twenty seconds no longer run.
    vi.advanceTimersByTime(60_000);
    expect(unsent()).toHaveLength(1);
  });

  it("says when nothing waits any longer: sent, timed out, or given back for another tab", async () => {
    const over = vi.fn();
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.onWaitingOver(over);
    const send = (id: string) => client.send({ type: "send_message", content: id, client_id: id });

    client.connect("conv-abc");
    send("first");
    send("second");
    expect(client.hasWaitingFrames()).toBe(true);
    latestWs().simulateAttached(HEARD_THROUGHOUT);
    expect(over).toHaveBeenCalledTimes(1);
    expect(client.hasWaitingFrames()).toBe(false);

    latestWs().simulateUnexpectedClose(1006);
    send("third");
    await vi.advanceTimersByTimeAsync(19_999);
    expect(over).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(1);
    expect(over).toHaveBeenCalledTimes(2);

    client.connect("conv-abc");
    send("fourth");
    refuseTwiceRunning();
    expect(over).toHaveBeenCalledTimes(3);
  });

  describe("to a conversation the person then leaves", () => {
    function storeWithEvents() {
      const store = createConnectionStore({
        wsClientFactory: () => createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" }),
      });
      const unsent: { conversationId: string; clientId: string | null }[] = [];
      store.onServerEvent((event, conversationId) => {
        if (event.type === "message_refused") unsent.push({ conversationId, clientId: event.client_id ?? null });
      });
      return { store, unsent };
    }
    const socketsOf = (conversationId: string) =>
      MockWebSocket.instances.filter((socket) => socket.url.includes(`/${conversationId}/ws`));
    const followUp = { type: "send_message", content: "Follow up", client_id: "send-id" };

    // A message sent behind a turn that runs elsewhere marks no local
    // stream, so only the waiting message keeps the connection.
    it.each([
      ["another conversation", (store: ReturnType<typeof createConnectionStore>) => store.connectTo("conv-other")],
      ["a page with no conversation", (store: ReturnType<typeof createConnectionStore>) => store.deselect!()],
    ])("for %s, is sent once on the connection it waited for, which is then let go", (_, leave) => {
      const { store, unsent } = storeWithEvents();
      store.connectTo("conv-left");
      store.sendMessage("conv-left", "Follow up", null, undefined, null, "send-id");
      leave(store);
      const [dialled] = socketsOf("conv-left");
      expect(dialled.readyState).not.toBe(MockWebSocket.CLOSED);

      dialled.simulateAttached();

      expect(sentFrames(dialled)).toEqual([followUp]);
      expect(unsent).toEqual([]);
      // Nothing else keeps a conversation that is out of view.
      expect(dialled.readyState).toBe(MockWebSocket.CLOSED);
      expect(socketsOf("conv-left")).toHaveLength(1);
    });

    it("is sent once when the person returns before the connection is made", () => {
      const { store, unsent } = storeWithEvents();
      store.connectTo("conv-left");
      store.sendMessage("conv-left", "Follow up", null, undefined, null, "send-id");
      store.connectTo("conv-other");
      store.connectTo("conv-left");
      expect(socketsOf("conv-left")).toHaveLength(1);

      socketsOf("conv-left")[0].simulateAttached(HEARD_THROUGHOUT);

      expect(sentFrames(socketsOf("conv-left")[0])).toEqual([followUp]);
      expect(unsent).toEqual([]);
      expect(store.status).toBe("connected");
      expect(socketsOf("conv-left")[0].readyState).toBe(MockWebSocket.OPEN);
    });

    it("waits through one refusal while out of view, and is sent on the next connection", async () => {
      const { store, unsent } = storeWithEvents();
      store.connectTo("conv-left");
      store.sendMessage("conv-left", "Follow up", null, undefined, null, "send-id");
      store.connectTo("conv-other");
      // The socket the message waits for is refused once the person has gone.
      const [first] = socketsOf("conv-left");
      first.simulateOpen();
      first.simulateMessage({ type: "error", code: "already_connected", message: "Already owned" });
      expect(unsent).toEqual([]);

      await vi.advanceTimersByTimeAsync(1_000);
      expect(socketsOf("conv-left")).toHaveLength(2);
      socketsOf("conv-left")[1].simulateAttached();

      expect(socketsOf("conv-left").map((socket) => sentFrames(socket))).toEqual([[], [followUp]]);
      expect(unsent).toEqual([]);
    });

    it("comes back to its own conversation when no connection is made, and the dialling stops", async () => {
      const { store, unsent } = storeWithEvents();
      store.connectTo("conv-left");
      store.sendMessage("conv-left", "Follow up", null, undefined, null, "send-id");
      store.connectTo("conv-other");
      socketsOf("conv-left")[0].simulateUnexpectedClose(1006);

      await vi.advanceTimersByTimeAsync(20_000);

      expect(unsent).toEqual([{ conversationId: "conv-left", clientId: "send-id" }]);
      const dialled = socketsOf("conv-left").length;
      await vi.advanceTimersByTimeAsync(60_000);
      expect(socketsOf("conv-left")).toHaveLength(dialled);
      expect(socketsOf("conv-left").flatMap((socket) => sentFrames(socket))).toEqual([]);
    });

    it("comes back when another tab is shown to hold the conversation, and the dialling stops", async () => {
      const { store, unsent } = storeWithEvents();
      store.connectTo("conv-left");
      store.sendMessage("conv-left", "Follow up", null, undefined, null, "send-id");
      store.connectTo("conv-other");
      const refuse = (socket: MockWebSocket) => {
        socket.simulateOpen();
        socket.simulateMessage({ type: "error", code: "already_connected", message: "Already owned" });
      };
      refuse(socketsOf("conv-left")[0]);
      await vi.advanceTimersByTimeAsync(1_000);
      refuse(socketsOf("conv-left")[1]);

      expect(unsent).toEqual([{ conversationId: "conv-left", clientId: "send-id" }]);
      await vi.advanceTimersByTimeAsync(60_000);
      expect(socketsOf("conv-left")).toHaveLength(2);
    });
  });
});

// ---------------------------------------------------------------------------
// Server event dispatch
// ---------------------------------------------------------------------------

describe("server event dispatch", () => {
  it("passes token events to registered handlers", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const received: ServerEvent[] = [];
    client.connect("conv-abc");
    latestWs().simulateAttached();
    client.onEvent((e) => received.push(e));
    latestWs().simulateMessage({ type: "token", content: "Hello" });

    expect(received).toHaveLength(1);
    expect(received[0]).toEqual({ type: "token", content: "Hello" });
  });

  it("passes turn_complete events to handlers", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const received: ServerEvent[] = [];
    client.connect("conv-abc");
    latestWs().simulateAttached();
    client.onEvent((e) => received.push(e));
    latestWs().simulateMessage({ type: "turn_complete", turn_id: "t-42" });

    expect(received[0]).toEqual({ type: "turn_complete", turn_id: "t-42" });
  });

  it("passes output_schema_failed events to handlers", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const received: ServerEvent[] = [];
    client.connect("conv-abc");
    latestWs().simulateAttached();
    client.onEvent((e) => received.push(e));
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
    client.connect("conv-abc");
    latestWs().simulateAttached();
    client.onEvent((e) => received.push(e));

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
    latestWs().simulateAttached();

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
    latestWs().simulateAttached();
    client.disconnect();

    expect(statuses).toContain("disconnected");
  });

  it("does not schedule any reconnection after a clean disconnect", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const statuses: string[] = [];
    client.onStatusChange((s) => statuses.push(s));

    client.connect("conv-abc");
    latestWs().simulateAttached();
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
    latestWs().simulateAttached();
    latestWs().simulateUnexpectedClose();

    expect(statuses).toContain("reconnecting");

    vi.advanceTimersByTime(1_100); // past the 1 000 ms base delay

    expect(MockWebSocket.instances).toHaveLength(2);
  });

  it("uses exponential backoff: second delay is double the first", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });

    // First connection + drop → reconnect after 1 000 ms
    client.connect("conv-abc");
    latestWs().simulateAttached();
    latestWs().simulateUnexpectedClose();

    vi.advanceTimersByTime(1_000);
    expect(MockWebSocket.instances).toHaveLength(2); // second attempt created

    // Second connection + drop → reconnect after 2 000 ms
    latestWs().simulateAttached();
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
    latestWs().simulateAttached();
    latestWs().simulateUnexpectedClose(); // → 1 000 ms delay, reconnectDelay grows to 2 000
    vi.advanceTimersByTime(1_000); // ws2 reconnects

    latestWs().simulateAttached();
    latestWs().simulateUnexpectedClose(); // → 2 000 ms delay, reconnectDelay grows to 4 000
    vi.advanceTimersByTime(2_000); // ws3 reconnects

    // Explicit connect() resets the backoff to the base delay.
    client.connect("conv-abc");
    expect(MockWebSocket.instances).toHaveLength(4); // explicit connect created ws4

    // Drop ws4 — should now use the base 1 000 ms delay again.
    latestWs().simulateAttached();
    latestWs().simulateUnexpectedClose();
    vi.advanceTimersByTime(1_000);
    expect(MockWebSocket.instances).toHaveLength(5);
  });

  it("retries from the base delay after a connection that held steady", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });

    // Two quick drops grow the delay to 4 000 ms.
    client.connect("conv-abc");
    latestWs().simulateAttached();
    latestWs().simulateUnexpectedClose();
    vi.advanceTimersByTime(1_000);
    latestWs().simulateAttached();
    latestWs().simulateUnexpectedClose();
    vi.advanceTimersByTime(2_000);
    expect(MockWebSocket.instances).toHaveLength(3);

    // The third connection holds for as long as the longest delay, then drops.
    latestWs().simulateAttached(HEARD_THROUGHOUT);
    vi.advanceTimersByTime(30_000);
    latestWs().simulateUnexpectedClose();

    vi.advanceTimersByTime(1_000);
    expect(MockWebSocket.instances).toHaveLength(4);
  });

  it("keeps backing off while each connection drops soon after it opens", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });

    client.connect("conv-abc");
    latestWs().simulateAttached();
    latestWs().simulateUnexpectedClose();
    vi.advanceTimersByTime(1_000);
    latestWs().simulateAttached();
    latestWs().simulateUnexpectedClose();
    vi.advanceTimersByTime(2_000);

    // The third connection holds for less than the longest delay.
    latestWs().simulateAttached(HEARD_THROUGHOUT);
    vi.advanceTimersByTime(29_000);
    latestWs().simulateUnexpectedClose();

    vi.advanceTimersByTime(3_999);
    expect(MockWebSocket.instances).toHaveLength(3);
    vi.advanceTimersByTime(1);
    expect(MockWebSocket.instances).toHaveLength(4);
  });
});

// ---------------------------------------------------------------------------
// Liveness
// ---------------------------------------------------------------------------

describe("liveness", () => {
  it("answers a heartbeat at once and keeps it from the handlers", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const received: ServerEvent[] = [];
    client.connect("conv-abc");
    latestWs().simulateAttached();
    client.onEvent((e) => received.push(e));

    latestWs().simulateMessage({ type: "heartbeat" });

    expect(latestWs().sentMessages.map((frame) => JSON.parse(frame))).toEqual([{ type: "heartbeat" }]);
    expect(received).toEqual([]);
  });

  it("takes a socket that has carried nothing for the silence limit as dead and dials again at once", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const statuses: string[] = [];
    client.onStatusChange((status) => statuses.push(status));
    client.connect("conv-abc");
    const silent = latestWs();
    silent.simulateAttached({ silence_limit_ms: 15_000 });

    vi.advanceTimersByTime(14_999);
    expect(MockWebSocket.instances).toHaveLength(1);
    vi.advanceTimersByTime(1);

    expect(statuses).toEqual(["connected", "reconnecting"]);
    expect(silent.readyState).toBe(MockWebSocket.CLOSED);
    expect(MockWebSocket.instances).toHaveLength(2);
    latestWs().simulateAttached();
    expect(statuses.at(-1)).toBe("connected");
  });

  it("counts the silence from the last frame the socket carried", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.connect("conv-abc");
    latestWs().simulateAttached({ silence_limit_ms: 15_000 });

    vi.advanceTimersByTime(10_000);
    latestWs().simulateMessage({ type: "heartbeat" });
    vi.advanceTimersByTime(14_999);
    expect(MockWebSocket.instances).toHaveLength(1);

    latestWs().simulateMessage({ type: "token", content: "still here" });
    vi.advanceTimersByTime(14_999);
    expect(MockWebSocket.instances).toHaveLength(1);

    vi.advanceTimersByTime(1);
    expect(MockWebSocket.instances).toHaveLength(2);
  });

  it("stops watching a socket it has left", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.connect("conv-abc");
    latestWs().simulateAttached({ silence_limit_ms: 15_000 });
    client.disconnect();

    vi.advanceTimersByTime(60_000);

    expect(MockWebSocket.instances).toHaveLength(1);
  });
});

// ---------------------------------------------------------------------------
// Observability channels
// ---------------------------------------------------------------------------

describe("observability channels", () => {
  it("names the live channels the conversation UI draws in the socket's address and sends no subscribe", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.connect("conv-abc");
    latestWs().simulateAttached();

    expect(new URL(latestWs().url).searchParams.get("channels")).toBe("tools,retry");
    expect(latestWs().sentMessages).toEqual([]);
  });

  it("dispatches context_assembled events to handlers", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const received: ServerEvent[] = [];
    client.connect("conv-abc");
    latestWs().simulateAttached();
    client.onEvent((e) => received.push(e));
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
    client.connect("conv-abc");
    latestWs().simulateAttached();
    client.onEvent((e) => received.push(e));
    latestWs().simulateMessage({ type: "shutdown", reason: "admin shutdown request" });

    expect(received).toHaveLength(1);
    expect(received[0].type).toBe("shutdown");
  });
});

// ---------------------------------------------------------------------------
// Handshake rejection (covers HTTP 409 Conflict / duplicate tab)
// ---------------------------------------------------------------------------

describe("connection failure classification", () => {
  it("goes on dialling for an off-screen conversation whose opening send still waits, and sends it once admitted", async () => {
    const onReconnect = vi.fn();
    const store = createConnectionStore({
      onReconnect,
      wsClientFactory: () => createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" }),
    });

    store.connectTo("opening");
    const opening = latestWs();
    store.setStreamActive?.("opening", true);
    store.sendMessage("opening", "First message", null, [], null, "opening-send");
    store.connectTo("other");
    latestWs().simulateAttached();
    opening.simulateUnexpectedClose();
    await vi.advanceTimersByTimeAsync(1_000);
    expect(MockWebSocket.instances).toHaveLength(3);
    expect(latestWs().url).toContain("/opening/ws");
    expect(store.status).toBe("connected");

    latestWs().simulateAttached();
    expect(sentFrames()).toEqual([{ type: "send_message", content: "First message", client_id: "opening-send" }]);
    expect(onReconnect).toHaveBeenCalledWith("opening", ["opening-send"]);

    store.connectTo("opening");
    expect(MockWebSocket.instances).toHaveLength(3);
    expect(store.status).toBe("connected");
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

  it("gives an opening message back, with the reason, once another tab is shown to hold the conversation", () => {
    const conversation = {
      activeConversation: { id: "conv-opening", messages: [] },
      appendOptimisticUserMessage: vi.fn(),
      appendAssistantMessage: vi.fn(),
      discardOptimisticRequest: vi.fn(),
    };
    const store = createConnectionStore({
      wsClientFactory: () => createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" }),
    });
    const streaming = createStreamingStore({ conversationStore: conversation, connectionStore: store });
    store.onServerEvent((event, id) => streaming.handleServerEvent(event, id));
    store.connectTo("conv-opening");
    streaming.startTurn("Sent while opening");
    expect(streaming.isStreaming).toBe(true);

    refuseLatest();
    expect(streaming.isStreaming).toBe(true);
    expect(store.errorMessage).toBeNull();
    vi.advanceTimersByTime(1_000);
    refuseLatest();

    expect(streaming.isStreaming).toBe(false);
    expect(streaming.turnError).toBeNull();
    expect(streaming.streamFor("conv-opening").refusedSends).toEqual([expect.objectContaining({
      content: "Sent while opening",
      reason: expect.stringContaining("Your message was not sent, because this conversation is open in another tab."),
    })]);
    expect(conversation.discardOptimisticRequest).toHaveBeenCalled();
    expect(store.errorMessage).toContain("another tab");
    expect(MockWebSocket.instances.flatMap((socket) => socket.sentMessages)).toEqual([]);
    store.disconnect();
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

  it("says a conversation the gateway no longer has was deleted, after giving back what waited for it", async () => {
    vi.spyOn(conversationsApi, "getConversation").mockRejectedValue(
      new ApiError(404, "not_found", "conversation conv-deleted not found"),
    );
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const heard: string[] = [];
    client.onEvent((event) => heard.push(event.type));
    client.onStatusChange((status) => heard.push(status));
    client.onMissing(() => heard.push("missing"));
    client.connect("conv-deleted");
    client.send({ type: "send_message", content: "written before the page knew", client_id: "send-id" });

    latestWs().simulateUnexpectedClose();
    await vi.advanceTimersByTimeAsync(0);

    expect(heard).toEqual(["reconnecting", "message_refused", "error", "missing"]);
  });

  it("does not call an id the gateway cannot read a deleted conversation", async () => {
    vi.spyOn(conversationsApi, "getConversation").mockRejectedValue(
      new ApiError(422, "validation_error", "not a conversation id"),
    );
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const missing = vi.fn();
    client.onMissing(missing);
    client.connect("not-an-id");

    latestWs().simulateUnexpectedClose();
    await vi.advanceTimersByTimeAsync(0);

    expect(missing).not.toHaveBeenCalled();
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
    latestWs().simulateAttached();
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
    refuseTwiceRunning(rawMessage);
    latestWs().simulateUnexpectedClose(1000);
    expect(store.status).toBe("error");
    expect(store.errorMessage).toBe(REFUSED_FOR_ANOTHER_TAB);
    expect(store.errorMessage).not.toContain(rawMessage);
    expect(store.errorMessage).not.toContain(conversationId);
    expect(received).toEqual([]);
    store.connectTo(conversationId);
    latestWs().simulateAttached();
    expect(store.status).toBe("connected");
    expect(store.errorMessage).toBeNull();
  });

  it("keeps dialling a conversation another tab holds, and opens it once that tab lets go", () => {
    const onReconnect = vi.fn();
    const store = createConnectionStore({
      onReconnect,
      wsClientFactory: () => createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" }),
    });
    const refuse = refuseLatest;
    store.connectTo("conv-held");
    refuse();
    // One refusal does not yet say that another tab is there.
    expect(store.status).toBe("reconnecting");
    expect(store.errorMessage).toBeNull();

    // Soon, for a holder that was already closing; then at a steady interval.
    vi.advanceTimersByTime(1_000);
    expect(MockWebSocket.instances).toHaveLength(2);
    refuse();
    expect(store.status).toBe("error");
    vi.advanceTimersByTime(4_999);
    expect(MockWebSocket.instances).toHaveLength(2);
    vi.advanceTimersByTime(1);
    expect(MockWebSocket.instances).toHaveLength(3);
    refuse();
    expect(store.status).toBe("error");
    expect(store.errorMessage).toBe(REFUSED_FOR_ANOTHER_TAB);

    vi.advanceTimersByTime(5_000);
    latestWs().simulateAttached();
    expect(store.status).toBe("connected");
    expect(store.errorMessage).toBeNull();
    expect(onReconnect).toHaveBeenCalledWith("conv-held", []);
  });

  it("waits for its page to be looked at before dialling a held conversation again", () => {
    const sight = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    try {
      const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
      client.connect("conv-held");
      latestWs().simulateOpen();
      latestWs().simulateMessage({ type: "error", code: "already_connected", message: "Already owned" });

      vi.advanceTimersByTime(60_000);
      expect(MockWebSocket.instances).toHaveLength(1);

      sight.mockReturnValue("visible");
      document.dispatchEvent(new Event("visibilitychange"));
      expect(MockWebSocket.instances).toHaveLength(2);

      // Looked at once: a later change of sight dials nothing more.
      document.dispatchEvent(new Event("visibilitychange"));
      expect(MockWebSocket.instances).toHaveLength(2);
    } finally {
      sight.mockRestore();
    }
  });

  it("dials nothing when a held conversation's page comes into sight after the view left it", () => {
    const sight = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    try {
      const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
      client.connect("conv-held");
      latestWs().simulateOpen();
      latestWs().simulateMessage({ type: "error", code: "already_connected", message: "Already owned" });
      vi.advanceTimersByTime(1_000);
      client.disconnect();

      sight.mockReturnValue("visible");
      document.dispatchEvent(new Event("visibilitychange"));
      expect(MockWebSocket.instances).toHaveLength(1);
    } finally {
      sight.mockRestore();
    }
  });

  it("stops dialling a held conversation once the view leaves it", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.connect("conv-held");
    latestWs().simulateOpen();
    latestWs().simulateMessage({ type: "error", code: "already_connected", message: "Already owned" });
    client.disconnect();

    vi.advanceTimersByTime(60_000);

    expect(MockWebSocket.instances).toHaveLength(1);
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
    latestWs().simulateAttached();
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
    refuseTwiceRunning("Conversation already has an active connection");

    expect(store.status).toBe("error");
    expect(store.errorMessage).toBe(REFUSED_FOR_ANOTHER_TAB);
    expect(stream.isStreaming).toBe(true);
    expect(stream.streamedContent).toBe("Still working");
    expect(stream.turnStartedAt).toBe(startedAt);
    expect(stream.activeTurnGeneration).toBe(generation);
    expect(stream.turnError).toBeNull();
    expect(received.some(event => event.type === "error")).toBe(false);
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
    refuseTwiceRunning("Conversation already has an active connection");
    expect(store.errorMessage).toContain("another tab");
    expect(streaming.streamFor!("conv-ownership").turnError).toBeNull();
    store.connectTo("conv-ownership");
    expect(streaming.streamFor!("conv-ownership").turnError).toBeNull();
    latestWs().simulateAttached();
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
    oldSocket.simulateAttached();
    client.connect("conv-b");
    latestWs().simulateAttached(HEARD_THROUGHOUT);
    oldSocket.simulateUnexpectedClose();
    expect(statuses.at(-1)).toBe("connected");
    vi.advanceTimersByTime(60_000);
    expect(MockWebSocket.instances).toHaveLength(2);
  });
});

describe("queued input transport", () => {
  it("delivers a refused send frame with its client id", () => {
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    const receive = vi.fn();
    client.onEvent(receive);
    client.connect("conv-1");
    latestWs().simulateOpen();
    const refusal = {
      type: "message_refused", client_id: "attempted-send", code: "request_failed",
      message: "That model is no longer offered.",
    };
    latestWs().simulateMessage(refusal);
    expect(receive).toHaveBeenCalledWith(refusal);
    client.disconnect();
  });

  it("updates queue, recorded rows and stream state from raw WebSocket frames", async () => {
    vi.spyOn(conversationsApi, "createConversation").mockResolvedValue({
      permission_preset: "workspace", ask_before_changes: false,
      id: "conv-1", agent_id: "gateway",
      agent_display_name: "Swage default", topic_id: "topic-1",
      created_at: "2026-10-04T10:00:00Z", last_activity: "2026-10-04T10:00:00Z",
    });
    vi.spyOn(conversationsApi, "getConversation").mockResolvedValue(
      makeConversationDetail({ id: "conv-1", root_thread_id: "thread-1" }),
    );
    vi.spyOn(conversationsApi, "listConversations").mockResolvedValue([]);
    const conversations = createConversationStore();
    await conversations.createConversation("topic-1");
    const streaming = createStreamingStore({ conversationStore: conversations });
    const client = createWebSocketClient({ wsBaseUrl: "ws://localhost:3000" });
    client.onEvent((event) => streaming.handleServerEvent(event, "conv-1"));
    client.connect("conv-1");
    latestWs().simulateAttached();
    const queued = {
      id: "queued-1", origin: "user", content: "follow up", attachments: [],
      thread_id: "thread-1",
      queued_at: "2026-10-04T10:00:01Z",
    };
    latestWs().simulateMessage({ type: "message_queued", session_id: "conv-1", queued });
    expect(conversations.activeConversation?.queued?.map((item) => item.content)).toEqual(["follow up"]);
    latestWs().simulateMessage({
      type: "message_appended", session_id: "conv-1", message: {
        id: "recorded-1", thread_id: "thread-1", turn_id: "turn-1", role: "user",
        origin: "user", content: "follow up", timestamp: "2026-10-04T10:00:02Z",
        turn_state: null, parts: [{ type: "text", text: "follow up" }],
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
