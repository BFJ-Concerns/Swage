// @vitest-environment jsdom
import { describe, expect, it, vi } from "vitest";

import type { WorkSurfaceChannel } from "../api/work-surface";
import { watchOpenConversation } from "../open-conversation-updates";
import type { ServerEvent } from "../types";

function fakeChannel() {
  const handlers: ((event: ServerEvent) => void)[] = [];
  const reconnects: (() => void)[] = [];
  const channel: WorkSurfaceChannel & { closed: boolean } = {
    closed: false,
    onSignal: (handler) => { handlers.push(handler); },
    onReconnect: (handler) => { reconnects.push(handler); },
    close() { this.closed = true; },
  };
  return {
    channel,
    signal: (event: ServerEvent) => handlers.forEach((handler) => handler(event)),
    reconnect: () => reconnects.forEach((handler) => handler()),
  };
}

describe("watchOpenConversation", () => {
  it("re-reads the open conversation on its session signal when another tab holds its socket", async () => {
    const fake = fakeChannel();
    const refresh = vi.fn(async () => {});
    const refreshBranches = vi.fn(async () => {});
    let holdsSocket = false;
    const stop = watchOpenConversation(
      { openConversationId: () => "conv-a", holdsSocket: () => holdsSocket, refresh, refreshBranches },
      () => fake.channel,
    );

    fake.signal({ type: "session_updated", session_id: "conv-b" });
    await Promise.resolve();
    expect(refresh).not.toHaveBeenCalled();

    fake.signal({ type: "session_updated", session_id: "conv-a" });
    await vi.waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));
    await new Promise((resolve) => setTimeout(resolve, 0));

    // The tab holding the socket hears the turn itself.
    holdsSocket = true;
    fake.signal({ type: "session_updated", session_id: "conv-a" });
    fake.reconnect();
    await Promise.resolve();
    expect(refresh).toHaveBeenCalledTimes(1);
    // Its branches are made and set aside from anywhere, and no socket
    // carries that: they are read whichever tab holds it.
    await vi.waitFor(() => expect(refreshBranches).toHaveBeenCalledTimes(3));

    stop();
    expect(fake.channel.closed).toBe(true);
  });

  it("reads the branches once more for signals sent while they were being read, and for no other conversation", async () => {
    const fake = fakeChannel();
    let answer!: () => void;
    const refreshBranches = vi.fn(() => new Promise<void>((resolve) => { answer = resolve; }));
    let open: string | null = "conv-a";
    watchOpenConversation(
      { openConversationId: () => open, holdsSocket: () => true, refresh: async () => {}, refreshBranches },
      () => fake.channel,
    );
    fake.signal({ type: "session_updated", session_id: "conv-b" });
    expect(refreshBranches).not.toHaveBeenCalled();
    for (let sent = 0; sent < 3; sent += 1) fake.signal({ type: "session_updated", session_id: "conv-a" });
    expect(refreshBranches).toHaveBeenCalledTimes(1);
    answer();
    await vi.waitFor(() => expect(refreshBranches).toHaveBeenCalledTimes(2));
    answer();
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(refreshBranches).toHaveBeenCalledTimes(2);

    open = null;
    fake.reconnect();
    await Promise.resolve();
    expect(refreshBranches).toHaveBeenCalledTimes(2);
  });

  it("catches up after dropped signals and a reconnect", async () => {
    const fake = fakeChannel();
    const refresh = vi.fn(async () => {});
    watchOpenConversation(
      { openConversationId: () => "conv-a", holdsSocket: () => false, refresh, refreshBranches: async () => {} },
      () => fake.channel,
    );
    fake.signal({ type: "lagged", dropped: 2 });
    await vi.waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));
    fake.reconnect();
    await vi.waitFor(() => expect(refresh).toHaveBeenCalledTimes(2));
  });
});
