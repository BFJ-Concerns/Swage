import { vi } from "vitest";

// Plain objects stand in for CloseEvent/MessageEvent so the tests run in a
// standard node environment without needing jsdom.

export class MockWebSocket {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSING = 2;
  static CLOSED = 3;

  /** Ordered list of all instances created during a test — newest is last. */
  static instances: MockWebSocket[] = [];

  readyState = MockWebSocket.CONNECTING;
  sentMessages: string[] = [];

  onopen: ((e: unknown) => void) | null = null;
  onclose: ((e: unknown) => void) | null = null;
  onerror: ((e: unknown) => void) | null = null;
  onmessage: ((e: unknown) => void) | null = null;

  constructor(public url: string) {
    MockWebSocket.instances.push(this);
  }

  send(data: string): void {
    this.sentMessages.push(data);
  }

  close(code = 1000): void {
    this.readyState = MockWebSocket.CLOSED;
    this.onclose?.({ code, wasClean: code === 1000 });
  }

  // ---- Test simulation helpers ----

  /** Simulate the server accepting the connection. */
  simulateOpen(): void {
    this.readyState = MockWebSocket.OPEN;
    this.onopen?.({});
  }

  /**
   * Simulate the gateway admitting a conversation's view: the socket opens
   * and the gateway says the view holds the conversation, on `terms`.
   */
  simulateAttached(terms: { running_turn_id?: string; silence_limit_ms?: number } = {}): void {
    if (this.readyState !== MockWebSocket.OPEN) this.simulateOpen();
    this.simulateMessage({
      type: "attached",
      channels: ["tools", "retry"],
      heartbeat_interval_ms: 5_000,
      silence_limit_ms: 15_000,
      ...terms,
    });
  }

  /** Simulate a valid server message. */
  simulateMessage(data: unknown): void {
    this.onmessage?.({ data: JSON.stringify(data) });
  }

  /** Simulate a raw (potentially malformed) message. */
  simulateRawMessage(raw: string): void {
    this.onmessage?.({ data: raw });
  }

  /** Simulate an unexpected connection drop after being open. */
  simulateUnexpectedClose(code = 1006): void {
    this.readyState = MockWebSocket.CLOSED;
    this.onclose?.({ code, wasClean: false });
  }

  /** Simulate an error event (always followed by close in real WS). */
  simulateError(): void {
    this.onerror?.({});
  }
}

/** Direct the socket clients at a fresh, test-owned set of connections. */
export function installMockWebSocket(): void {
  MockWebSocket.instances.length = 0;
  vi.stubGlobal("WebSocket", MockWebSocket);
}

export function latestWs(): MockWebSocket {
  const socket = MockWebSocket.instances.at(-1);
  if (!socket) throw new Error("No WebSocket has been opened");
  return socket;
}
