/**
 * Tests for the connection store.
 *
 * The store is tested with a mock WebSocket client factory so no real network
 * activity occurs. Each test injects a fresh mock client and drives it by
 * triggering status changes and server events, then asserts the store's
 * public surface reacts correctly.
 *
 * Scenarios covered:
 *   - Initial status is "disconnected"
 *   - connectTo() delegates to the WS client and sets status via callback
 *   - disconnect() delegates and surfaces "disconnected"
 *   - sendMessage() emits a send_message ClientEvent
 *   - Server events are routed to registered handlers
 *   - Error status + message on handshake rejection (mirrors 409 Conflict)
 *   - onReconnect callback fires when reconnect succeeds
 *   - errorMessage cleared when connection recovers
 */
import { describe, it, expect, vi } from "vitest";

import type { ConnectionStatus, ServerEvent } from "../types";
import type { WebSocketClient } from "../api/websocket";
import { createConnectionStore } from "../stores/connection";

// ---------------------------------------------------------------------------
// Mock WS client factory
// ---------------------------------------------------------------------------

interface MockWsClient extends WebSocketClient {
  // Test helpers to drive callbacks registered by the store.
  triggerStatus(s: ConnectionStatus, message?: string, writtenMessages?: string[]): void;
  triggerEvent(e: ServerEvent): void;
  triggerMissing(): void;
  // Introspection on what the store sent.
  sentEvents(): string[];
  lastConnectedId(): string | undefined;
}

function createMockWsClient(): MockWsClient {
  let statusHandler: ((s: ConnectionStatus, message?: string, writtenMessages?: string[]) => void) | null = null;
  let eventHandler: ((e: ServerEvent) => void) | null = null;
  let missingHandler: (() => void) | null = null;
  const connected: string[] = [];
  const sent: string[] = [];

  const client: MockWsClient = {
    connect: vi.fn((id: string) => {
      connected.push(id);
    }),
    disconnect: vi.fn(),
    send: vi.fn((event) => {
      sent.push(JSON.stringify(event));
      return true;
    }),
    onEvent: vi.fn((handler) => {
      eventHandler = handler;
    }),
    onStatusChange: vi.fn((handler) => {
      statusHandler = handler;
    }),
    hasWaitingFrames: vi.fn(() => false),
    onWaitingOver: vi.fn(),
    onMissing: vi.fn((handler) => {
      missingHandler = handler;
    }),
    takeBackMessages: vi.fn(),

    triggerStatus: (s, message, writtenMessages) => statusHandler?.(s, message, writtenMessages),
    triggerEvent: (e) => eventHandler?.(e),
    triggerMissing: () => missingHandler?.(),
    sentEvents: () => [...sent],
    lastConnectedId: () => connected[connected.length - 1],
  };

  return client;
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

describe("initial state", () => {
  it("starts in disconnected status with no error message", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });

    expect(store.status).toBe("disconnected");
    expect(store.errorMessage).toBeNull();
  });
});

describe("connectTo", () => {
  it("follows arguments only while open and restores that choice on reconnect", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });
    store.connectTo("conv");
    mock.triggerStatus("connected");
    expect(mock.sentEvents()).toEqual([]);
    store.watchToolArguments!("conv", true);
    store.watchToolArguments!("conv", true);
    mock.triggerStatus("reconnecting");
    mock.triggerStatus("connected");
    store.watchToolArguments!("conv", false);
    mock.triggerStatus("reconnecting");
    mock.triggerStatus("connected");
    expect(mock.sentEvents().map((text) => JSON.parse(text))).toEqual([
      { type: "subscribe", channels: ["tool_arguments"] },
      { type: "subscribe", channels: ["tool_arguments"] },
      { type: "unsubscribe", channels: ["tool_arguments"] },
    ]);
  });

  it("delegates to the WebSocket client with the conversation ID", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });

    store.connectTo("conv-abc");

    expect(mock.connect).toHaveBeenCalledWith("conv-abc");
    expect(mock.lastConnectedId()).toBe("conv-abc");
  });

  it("reflects connected status when the WS client reports open", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });

    store.connectTo("conv-abc");
    mock.triggerStatus("connected");

    expect(store.status).toBe("connected");
  });

  it("reflects reconnecting status while the WS client is backing off", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });

    store.connectTo("conv-abc");
    mock.triggerStatus("connected");
    mock.triggerStatus("reconnecting");

    expect(store.status).toBe("reconnecting");
  });
});

describe("disconnect", () => {
  it("delegates to the WebSocket client", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });

    store.connectTo("conv-abc");
    store.disconnect();

    expect(mock.disconnect).toHaveBeenCalledOnce();
  });

  it("reflects disconnected status when the WS client closes cleanly", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });

    store.connectTo("conv-abc");
    mock.triggerStatus("connected");
    store.disconnect();
    mock.triggerStatus("disconnected");

    expect(store.status).toBe("disconnected");
  });

  it("deselects only the selected client and retains an off-screen stream", () => {
    const a = createMockWsClient();
    const b = createMockWsClient();
    const clients = [a, b];
    const store = createConnectionStore({
      wsClientFactory: () => clients.shift()!,
    });

    store.connectTo("conv-a");
    store.setStreamActive?.("conv-a", true);
    store.connectTo("conv-b");
    store.deselect?.();

    expect(a.disconnect).not.toHaveBeenCalled();
    expect(b.disconnect).toHaveBeenCalledOnce();
  });
});

describe("sendMessage", () => {
  it("carries the client send id in the WebSocket frame", () => {
    const client = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => client });
    store.connectTo("conv-abc");
    store.sendMessage("conv-abc", "ping", null, undefined, null, "send-id");
    expect(client.sentEvents().map(event => JSON.parse(event))).toEqual([
      { type: "send_message", content: "ping", client_id: "send-id" },
    ]);
  });

  it("keeps one client's stream connected while sending through another conversation", () => {
    const first = createMockWsClient();
    const second = createMockWsClient();
    const clients = [first, second];
    const store = createConnectionStore({
      wsClientFactory: () => clients.shift()!,
    });

    store.connectTo("conv-a");
    store.setStreamActive?.("conv-a", true);
    store.connectTo("conv-b");
    store.sendMessage("conv-b", "Message for B");

    expect(first.disconnect).not.toHaveBeenCalled();
    expect(first.lastConnectedId()).toBe("conv-a");
    expect(second.lastConnectedId()).toBe("conv-b");
    expect(second.sentEvents().map((event) => JSON.parse(event))).toContainEqual({
      type: "send_message",
      content: "Message for B",
    });
    expect(first.sentEvents()).toEqual([]);
  });

  it("retains only selected or streaming clients", () => {
    const a = createMockWsClient();
    const b = createMockWsClient();
    const c = createMockWsClient();
    const d = createMockWsClient();
    const e = createMockWsClient();
    const clients = [a, b, c, d, e];
    const store = createConnectionStore({
      wsClientFactory: () => clients.shift()!,
    });

    store.connectTo("conv-a");
    store.connectTo("conv-b");
    store.connectTo("conv-c");

    expect(a.disconnect).toHaveBeenCalledOnce();
    expect(b.disconnect).toHaveBeenCalledOnce();
    expect(c.disconnect).not.toHaveBeenCalled();

    store.connectTo("conv-a");
    store.setStreamActive?.("conv-a", true);
    store.connectTo("conv-b");

    expect(d.lastConnectedId()).toBe("conv-a");
    expect(d.disconnect).not.toHaveBeenCalled();
    expect(c.disconnect).toHaveBeenCalledOnce();

    store.setStreamActive?.("conv-a", false);
    expect(d.disconnect).toHaveBeenCalledOnce();
    expect(e.lastConnectedId()).toBe("conv-b");

    store.disconnect();
    expect(e.disconnect).toHaveBeenCalledOnce();
  });

  it("names the thread on the send_message frame when one is given", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });

    store.connectTo("conv-abc");
    store.sendMessage("conv-abc", "On the branch", null, undefined, "branch-1");

    const events = mock.sentEvents().map((s) => JSON.parse(s));
    expect(events).toContainEqual({
      type: "send_message",
      content: "On the branch",
      thread_id: "branch-1",
    });
  });

  it("sends a send_message ClientEvent via the WS client", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });

    store.connectTo("conv-abc");
    store.sendMessage("conv-abc", "Hello, world");

    const events = mock.sentEvents().map((s) => JSON.parse(s));
    expect(events).toContainEqual({ type: "send_message", content: "Hello, world" });
  });

  it("carries attachments beside the text only when some are given", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });

    store.connectTo("conv-abc");
    store.sendMessage("conv-abc", "What is this?", null, [
      { kind: "image_url", url: "https://example.test/cat.png" },
    ]);
    store.sendMessage("conv-abc", "And this?", null, []);

    const events = mock.sentEvents().map((s) => JSON.parse(s));
    expect(events).toContainEqual({
      type: "send_message",
      content: "What is this?",
      attachments: [{ kind: "image_url", url: "https://example.test/cat.png" }],
    });
    expect(events).toContainEqual({ type: "send_message", content: "And this?" });
  });
});

describe("server event routing", () => {
  it("routes incoming server events to registered handlers", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });
    const received: ServerEvent[] = [];

    store.onServerEvent((e) => received.push(e));
    store.connectTo("conv-abc");

    mock.triggerEvent({ type: "token", content: "Hello" });

    expect(received).toHaveLength(1);
    expect(received[0]).toEqual({ type: "token", content: "Hello" });
  });

  it("routes to multiple registered handlers", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });
    const a: ServerEvent[] = [];
    const b: ServerEvent[] = [];

    store.onServerEvent((e) => a.push(e));
    store.onServerEvent((e) => b.push(e));
    store.connectTo("conv-abc");

    mock.triggerEvent({ type: "cancelled", turn_id: "turn-stopped" });

    expect(a).toHaveLength(1);
    expect(b).toHaveLength(1);
  });
});

describe("error handling (covers 409 Conflict / duplicate tab)", () => {
  it("sets error status when the WS client reports an error", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });

    store.connectTo("conv-abc");
    mock.triggerStatus("error");

    expect(store.status).toBe("error");
  });

  it("sets a descriptive errorMessage when status is error", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });

    store.connectTo("conv-abc");
    mock.triggerStatus("error");

    expect(store.errorMessage).not.toBeNull();
    expect(typeof store.errorMessage).toBe("string");
  });

  it("clears errorMessage when connection recovers", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });

    store.connectTo("conv-abc");
    mock.triggerStatus("error");
    expect(store.errorMessage).not.toBeNull();

    // Re-connect clears the error.
    store.connectTo("conv-abc");
    mock.triggerStatus("connected");
    expect(store.errorMessage).toBeNull();
  });
});

describe("connected callback", () => {
  it("invokes onConnected on every open, before the connection's events", () => {
    const seen: string[] = [];
    const mock = createMockWsClient();
    const store = createConnectionStore({
      wsClientFactory: () => mock,
      onConnected: (conversationId) => seen.push(`connected ${conversationId}`),
    });
    store.onServerEvent((event) => seen.push(event.type));

    store.connectTo("conv-abc");
    mock.triggerStatus("connected");
    mock.triggerEvent({ type: "token", content: "x" });
    mock.triggerStatus("reconnecting");
    mock.triggerStatus("connected");

    expect(seen).toEqual(["connected conv-abc", "token", "connected conv-abc"]);
  });
});

describe("reconnect callback", () => {
  it("invokes onReconnect when transitioning from reconnecting to connected", () => {
    const onReconnect = vi.fn();
    const mock = createMockWsClient();
    const store = createConnectionStore({
      wsClientFactory: () => mock,
      onReconnect,
    });

    store.connectTo("conv-abc");
    mock.triggerStatus("connected");
    mock.triggerStatus("reconnecting");
    mock.triggerStatus("connected"); // reconnect succeeds

    expect(onReconnect).toHaveBeenCalledOnce();
    expect(onReconnect).toHaveBeenCalledWith("conv-abc", []);
  });

  it("reconciles the reconnected off-screen conversation", () => {
    const onReconnect = vi.fn();
    const a = createMockWsClient();
    const b = createMockWsClient();
    const clients = [a, b];
    const store = createConnectionStore({
      wsClientFactory: () => clients.shift()!,
      onReconnect,
    });

    store.connectTo("conv-a");
    a.triggerStatus("connected");
    store.setStreamActive?.("conv-a", true);
    store.connectTo("conv-b");
    b.triggerStatus("connected");

    a.triggerStatus("reconnecting");
    a.triggerStatus("connected");

    expect(onReconnect).toHaveBeenCalledWith("conv-a", []);
    expect(store.status).toBe("connected");
  });

  it("does not invoke onReconnect on initial connection (not a reconnect)", () => {
    const onReconnect = vi.fn();
    const mock = createMockWsClient();
    const store = createConnectionStore({
      wsClientFactory: () => mock,
      onReconnect,
    });

    store.connectTo("conv-abc");
    mock.triggerStatus("connected"); // initial connect, not a reconnect

    expect(onReconnect).not.toHaveBeenCalled();
  });

  it("does not invoke onReconnect when no callback is provided", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });

    store.connectTo("conv-abc");
    mock.triggerStatus("connected");
    mock.triggerStatus("reconnecting");

    // Should not throw even without a callback.
    expect(() => mock.triggerStatus("connected")).not.toThrow();
  });
});


describe("deleted callback", () => {
  it("names the conversation the gateway no longer has, selected or followed off screen", () => {
    const clients: MockWsClient[] = [];
    const onDeleted = vi.fn();
    const store = createConnectionStore({
      wsClientFactory: () => {
        const client = createMockWsClient();
        clients.push(client);
        return client;
      },
      onDeleted,
    });
    store.connectTo("conv-a");
    store.setStreamActive?.("conv-a", true);
    store.connectTo("conv-b");

    clients[0].triggerMissing();
    expect(onDeleted).toHaveBeenCalledExactlyOnceWith("conv-a");

    clients[1].triggerMissing();
    expect(onDeleted).toHaveBeenLastCalledWith("conv-b");
  });

  it("says nothing for a client the store has let go", () => {
    const clients: MockWsClient[] = [];
    const onDeleted = vi.fn();
    const store = createConnectionStore({
      wsClientFactory: () => {
        const client = createMockWsClient();
        clients.push(client);
        return client;
      },
      onDeleted,
    });
    store.connectTo("conv-a");
    store.connectTo("conv-b");

    clients[0].triggerMissing();

    expect(onDeleted).not.toHaveBeenCalled();
  });
});

describe("connection explanations", () => {
  it("uses a gateway reason only when supplied and clears it on recovery or disconnect", () => {
    const client = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => client });
    store.connectTo("conv-abc");
    client.triggerStatus("error");
    expect(store.errorMessage).not.toContain("another tab");
    client.triggerStatus("error", "Conversation already has an active connection");
    expect(store.errorMessage).toBe("Conversation already has an active connection");
    client.triggerStatus("connected");
    expect(store.errorMessage).toBeNull();
    client.triggerStatus("error", "Conversation already has an active connection");
    store.disconnect();
    expect(store.status).toBe("disconnected");
    expect(store.errorMessage).toBeNull();
  });
});

describe("a conversation the person has left", () => {
  function twoConversations() {
    const clients = new Map<string, MockWsClient>();
    const store = createConnectionStore({
      wsClientFactory: () => {
        const client = createMockWsClient();
        vi.mocked(client.connect).mockImplementation((id: string) => { clients.set(id, client); });
        return client;
      },
    });
    store.connectTo("conv-a");
    clients.get("conv-a")!.triggerStatus("connected");
    return { store, clients };
  }

  it("keeps its connection while a message sent there has no word from the gateway", () => {
    const { store, clients } = twoConversations();
    store.setAwaitingAnswer!("conv-a", true);
    store.connectTo("conv-b");
    expect(clients.get("conv-a")!.disconnect).not.toHaveBeenCalled();

    // The gateway's word reaches the page from the conversation left behind.
    const heard: string[] = [];
    store.onServerEvent((event, conversationId) => heard.push(`${conversationId}: ${event.type}`));
    clients.get("conv-a")!.triggerEvent({
      type: "message_refused", client_id: "send-1", code: "request_failed", message: "The chosen model is switched off.",
    });
    expect(heard).toEqual(["conv-a: message_refused"]);

    store.setAwaitingAnswer!("conv-a", false);
    expect(clients.get("conv-a")!.disconnect).toHaveBeenCalledOnce();
  });

  it("lets its connection go where nothing sent there waits", () => {
    const { store, clients } = twoConversations();
    store.connectTo("conv-b");
    expect(clients.get("conv-a")!.disconnect).toHaveBeenCalledOnce();
  });
});

describe("what the connection has done so far", () => {
  it("says whether a connection was ever made for the conversation in view", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });
    store.connectTo("conv-abc");
    mock.triggerStatus("reconnecting");
    expect(store.hasConnected).toBe(false);

    mock.triggerStatus("connected");
    mock.triggerStatus("reconnecting");
    expect(store.hasConnected).toBe(true);

    store.disconnect();
    expect(store.hasConnected).toBe(false);
  });

  it("names the messages written to a connection as it opened, before it reconciles", () => {
    const calls: string[] = [];
    const mock = createMockWsClient();
    const store = createConnectionStore({
      wsClientFactory: () => mock,
      onMessagesWritten: (conversationId, clientIds) => calls.push(`written ${conversationId} ${clientIds.join(",")}`),
      onReconnect: (conversationId, clientIds) => calls.push(`reconnect ${conversationId} ${clientIds.join(",")}`),
    });
    store.connectTo("conv-abc");
    mock.triggerStatus("connected", undefined, ["first"]);
    mock.triggerStatus("reconnecting");
    mock.triggerStatus("connected", undefined, ["second"]);
    mock.triggerStatus("reconnecting");
    mock.triggerStatus("connected");

    expect(calls).toEqual([
      "written conv-abc first",
      "written conv-abc second",
      "reconnect conv-abc second",
      "reconnect conv-abc ",
    ]);
  });

  it("says whether a message was written at once", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });
    store.connectTo("conv-abc");
    expect(store.sendMessage("conv-abc", "Hello")).toBe(true);
    vi.mocked(mock.send).mockReturnValueOnce(false);
    expect(store.sendMessage("conv-abc", "Waits for its connection")).toBe(false);
  });

  it("marks the shown question id or no_question_shown, and omits both when unspecified", () => {
    const mock = createMockWsClient();
    const store = createConnectionStore({ wsClientFactory: () => mock });
    store.connectTo("conv-abc");
    store.sendMessage("conv-abc", "allow", null, undefined, null, "c-1", "a-shown");
    store.sendMessage("conv-abc", "hello", null, undefined, null, "c-2", null);
    store.sendMessage("conv-abc", { content: "retry", retry_of: "turn-1" }, null, undefined, null, "c-3", undefined);
    expect(mock.sentEvents().map((text) => JSON.parse(text))).toEqual([
      { type: "send_message", content: "allow", client_id: "c-1", answering_approval_id: "a-shown" },
      { type: "send_message", content: "hello", client_id: "c-2", no_question_shown: true },
      { type: "send_message", content: "retry", retry_of: "turn-1", client_id: "c-3" },
    ]);
  });
});
