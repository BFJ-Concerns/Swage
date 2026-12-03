/**
 * What the socket clients do while they read the address they dial.
 *
 * Each attempt reads its socket's address, page token included, before it
 * dials. Here every read waits until the test settles it, so the tests can
 * act in between: a message sent meanwhile waits for the socket, an attempt
 * a later one replaced dials nothing, and a read that fails is retried as a
 * socket that failed to open.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { createWebSocketClient } from "../api/websocket";
import { createWorkSurfaceChannel } from "../api/work-surface";
import * as conversationsApi from "../api/conversations";
import type { ServerEvent } from "../types";

interface Read {
  path: string;
  resolve: (url: string) => void;
  reject: (error: Error) => void;
}

const reads: Read[] = [];

vi.mock("../api/gateway-socket", () => {
  const wait = (path: string) =>
    new Promise<string>((resolve, reject) => reads.push({ path, resolve, reject }));
  return {
    gatewaySocketUrl: wait,
    gatewayConversationSocket: (id: string) =>
      wait(`/api/conversations/${id}/ws`).then((url) => ({ url })),
  };
});

class FakeSocket {
  static instances: FakeSocket[] = [];
  static CONNECTING = 0;
  static OPEN = 1;
  readyState = FakeSocket.CONNECTING;
  sent: string[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((event: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;

  constructor(public url: string) {
    FakeSocket.instances.push(this);
  }

  send(data: string): void {
    this.sent.push(data);
  }

  close(): void {
    this.readyState = 3;
    this.onclose?.();
  }

  open(): void {
    this.readyState = FakeSocket.OPEN;
    this.onopen?.();
  }
}

beforeEach(() => {
  reads.length = 0;
  FakeSocket.instances = [];
  vi.stubGlobal("WebSocket", FakeSocket);
  vi.spyOn(conversationsApi, "getConversation").mockRejectedValue(new TypeError("offline"));
  vi.useFakeTimers();
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("the conversation socket while its address is read", () => {
  it("holds a message sent meanwhile and delivers it once the socket opens", async () => {
    const client = createWebSocketClient();
    const errors: ServerEvent[] = [];
    client.onEvent((event) => errors.push(event));
    client.connect("conversation-a");
    client.send({ type: "send_message", content: "hello" });
    expect(FakeSocket.instances).toHaveLength(0);
    expect(errors).toHaveLength(0);

    reads[0].resolve("ws://gateway/api/conversations/conversation-a/ws?page_token=t");
    await vi.advanceTimersByTimeAsync(0);
    FakeSocket.instances[0].open();

    expect(FakeSocket.instances[0].url).toContain("page_token=t");
    expect(FakeSocket.instances[0].sent.some((frame) => frame.includes("hello"))).toBe(true);
  });

  it("dials only the conversation connected last when an earlier read settles late", async () => {
    const client = createWebSocketClient();
    client.connect("conversation-a");
    client.connect("conversation-b");

    reads[1].resolve("ws://gateway/b");
    reads[0].resolve("ws://gateway/a");
    await vi.advanceTimersByTimeAsync(0);

    expect(FakeSocket.instances.map((socket) => socket.url)).toEqual(["ws://gateway/b"]);
  });

  it("treats a failed read as a failed open: the held message fails and the read is retried", async () => {
    const client = createWebSocketClient();
    const statuses: string[] = [];
    const events: ServerEvent[] = [];
    client.onStatusChange((status) => statuses.push(status));
    client.onEvent((event) => events.push(event));
    client.connect("conversation-a");
    client.send({ type: "send_message", content: "hello" });

    reads[0].reject(new Error("gateway unreachable"));
    await vi.advanceTimersByTimeAsync(0);

    expect(statuses).toContain("reconnecting");
    expect(events.some((event) => event.type === "error" && event.code === "not_connected")).toBe(true);
    await vi.advanceTimersByTimeAsync(1_000);
    expect(reads).toHaveLength(2);
  });

  it("dials nothing after a disconnect that came during the read", async () => {
    const client = createWebSocketClient();
    client.connect("conversation-a");
    client.disconnect();

    reads[0].resolve("ws://gateway/a");
    await vi.advanceTimersByTimeAsync(0);

    expect(FakeSocket.instances).toHaveLength(0);
  });
});

describe("the work-surface channel while its address is read", () => {
  it("dials nothing once closed during the read, and retries a failed read", async () => {
    const closedEarly = createWorkSurfaceChannel();
    closedEarly.close();
    reads[0].resolve("ws://gateway/api/work-surface/ws");
    await vi.advanceTimersByTimeAsync(0);
    expect(FakeSocket.instances).toHaveLength(0);

    const channel = createWorkSurfaceChannel();
    reads[1].reject(new Error("gateway unreachable"));
    await vi.advanceTimersByTimeAsync(1_000);
    expect(reads).toHaveLength(3);
    channel.close();
  });
});
