// The work-surface channel — the socket an open surface listens on. It takes no
// conversation, so a surface stays live whether or not one is selected.

import { describe, it, expect, vi, afterEach } from "vitest";
import { createWorkSurfaceChannel, openSharedWorkSurfaceChannel } from "../api/work-surface";
import type { ServerEvent } from "../types";
import { MockWebSocket, installMockWebSocket, latestWs } from "./fixtures/websocket";

vi.mock("../api/gateway-socket", () => import("./fixtures/gateway-socket"));

afterEach(() => {
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("work-surface channel", () => {
  it("dials a socket that names no conversation", () => {
    installMockWebSocket();
    const channel = createWorkSurfaceChannel({ wsBaseUrl: "ws://gateway" });
    expect(latestWs().url).toBe("ws://gateway/api/work-surface/ws");
    channel.close();
  });

  it("delivers a surface signal from the wire to its subscriber", () => {
    installMockWebSocket();
    const channel = createWorkSurfaceChannel({ wsBaseUrl: "ws://gateway" });
    const seen: ServerEvent[] = [];
    channel.onSignal((event) => seen.push(event));

    latestWs().simulateMessage({
      type: "surface_updated",
      surface_id: "11111111-1111-4111-8111-111111111111",
      module_id: "22222222-2222-4222-8222-222222222222",
    });

    expect(seen).toHaveLength(1);
    expect(seen[0].type).toBe("surface_updated");
    channel.close();
  });

  it("delivers a gateway lag notification so open views can refresh", () => {
    installMockWebSocket();
    const channel = createWorkSurfaceChannel({ wsBaseUrl: "ws://gateway" });
    const onSignal = vi.fn();
    channel.onSignal(onSignal);

    const lagged = { type: "lagged", dropped: 3 };
    latestWs().simulateMessage(lagged);

    expect(onSignal).toHaveBeenCalledWith(lagged);
    channel.close();
  });

  it("survives a malformed or unrecognised frame", () => {
    installMockWebSocket();
    const channel = createWorkSurfaceChannel({ wsBaseUrl: "ws://gateway" });
    const seen: ServerEvent[] = [];
    channel.onSignal((event) => seen.push(event));

    latestWs().simulateRawMessage("not json");
    latestWs().simulateMessage({ nope: true });
    latestWs().simulateMessage({ type: "invented_by_a_newer_server" });

    expect(seen).toEqual([]);
    channel.close();
  });

  it("redials after the socket drops, and stops once closed", () => {
    vi.useFakeTimers();
    installMockWebSocket();
    const channel = createWorkSurfaceChannel({ wsBaseUrl: "ws://gateway" });
    const first = latestWs();

    first.simulateUnexpectedClose();
    vi.advanceTimersByTime(1_000);
    expect(latestWs()).not.toBe(first);

    const second = latestWs();
    channel.close();
    vi.advanceTimersByTime(60_000);
    expect(latestWs()).toBe(second);
  });

  it("can notify a list after the first subscription is ready", () => {
    installMockWebSocket();
    const channel = createWorkSurfaceChannel({ notifyOnFirstOpen: true });
    const ready = vi.fn();
    channel.onReconnect(ready);
    expect(ready).not.toHaveBeenCalled();
    latestWs().simulateOpen();
    expect(ready).toHaveBeenCalledOnce();
    channel.close();
  });

  it("notifies subscribers only after a reconnect succeeds", () => {
    vi.useFakeTimers();
    installMockWebSocket();
    const channel = createWorkSurfaceChannel({ wsBaseUrl: "ws://gateway" });
    const reconnected = vi.fn();
    channel.onReconnect(reconnected);

    const first = latestWs();
    first.simulateOpen();
    expect(reconnected).not.toHaveBeenCalled();
    first.simulateUnexpectedClose();
    vi.advanceTimersByTime(1_000);
    latestWs().simulateOpen();
    expect(reconnected).toHaveBeenCalledTimes(1);
    channel.close();
  });
});

it("shares one socket and removes only the subscription that closes", () => {
  installMockWebSocket();
  vi.useFakeTimers();
  const surfaces = openSharedWorkSurfaceChannel();
  const list = openSharedWorkSurfaceChannel();
  try {
    const socket = latestWs();
    const surfaceSignal = vi.fn();
    const listSignal = vi.fn();
    const surfaceReconnect = vi.fn();
    const listReconnect = vi.fn();
    surfaces.onSignal(surfaceSignal);
    list.onSignal(listSignal);
    surfaces.onReconnect(surfaceReconnect);
    list.onReconnect(listReconnect);

    const event = { type: "session_updated", session_id: "session" };
    socket.simulateMessage(event);
    expect(surfaceSignal).toHaveBeenCalledOnce();
    expect(listSignal).toHaveBeenCalledOnce();

    list.close();
    expect(socket.readyState).not.toBe(MockWebSocket.CLOSED);
    socket.simulateMessage(event);
    expect(surfaceSignal).toHaveBeenCalledTimes(2);
    expect(listSignal).toHaveBeenCalledOnce();

    socket.simulateUnexpectedClose();
    vi.advanceTimersByTime(1_000);
    const reconnected = latestWs();
    expect(reconnected).not.toBe(socket);
    reconnected.simulateOpen();
    expect(surfaceReconnect).toHaveBeenCalledOnce();
    expect(listReconnect).not.toHaveBeenCalled();
    surfaces.close();
    expect(reconnected.readyState).toBe(MockWebSocket.CLOSED);
  } finally {
    surfaces.close();
    list.close();
  }
});
