// @vitest-environment jsdom
import { beforeEach, describe, expect, it, vi } from "vitest";

import { ApiError } from "../api/error";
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

// What each watch below is told when its conversation is gone.
const deleted = vi.fn();
beforeEach(() => deleted.mockClear());

describe("watchOpenConversation", () => {
  it("re-reads the open conversation on its session signal when another tab holds its socket", async () => {
    const fake = fakeChannel();
    const refresh = vi.fn(async () => {});
    const refreshBranches = vi.fn(async () => {});
    let holdsSocket = false;
    const stop = watchOpenConversation(
      { openConversationId: () => "conv-a", openingConversationId: () => null, opened: async () => {}, holdsSocket: () => holdsSocket, refresh, refreshBranches, deleted },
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
      { openConversationId: () => open, openingConversationId: () => null, opened: async () => {}, holdsSocket: () => true, refresh: async () => {}, refreshBranches, deleted },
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

  it("reads the transcript and the branches once a conversation is open, for a signal sent while it was being opened", async () => {
    const fake = fakeChannel();
    const refresh = vi.fn(async () => {});
    const refreshBranches = vi.fn(async () => {});
    let open = "conv-a";
    let opening: string | null = "conv-b";
    const opened = Promise.withResolvers<void>();
    watchOpenConversation(
      { openConversationId: () => open, openingConversationId: () => opening, opened: () => opened.promise, holdsSocket: () => false, refresh, refreshBranches, deleted },
      () => fake.channel,
    );

    // A turn of the conversation on its way into view settles in another
    // tab, after the record this one will show was read.
    fake.signal({ type: "session_updated", session_id: "conv-b" });
    await new Promise((resolve) => setTimeout(resolve, 0));
    // The transcript in view is another conversation's, and is left alone.
    expect(refresh).not.toHaveBeenCalled();
    expect(refreshBranches).not.toHaveBeenCalled();

    open = "conv-b";
    opening = null;
    opened.resolve();
    await vi.waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));
    expect(refreshBranches).toHaveBeenCalledTimes(1);
  });

  it("reads no transcript for a conversation that was left unopened", async () => {
    const fake = fakeChannel();
    const refresh = vi.fn(async () => {});
    const refreshBranches = vi.fn(async () => {});
    let opening: string | null = "conv-b";
    const opened = Promise.withResolvers<void>();
    watchOpenConversation(
      { openConversationId: () => "conv-a", openingConversationId: () => opening, opened: () => opened.promise, holdsSocket: () => false, refresh, refreshBranches, deleted },
      () => fake.channel,
    );

    fake.signal({ type: "session_updated", session_id: "conv-b" });
    // It could not be read: the conversation that was open stays in view.
    opening = null;
    opened.resolve();
    await vi.waitFor(() => expect(refreshBranches).toHaveBeenCalledTimes(1));
    expect(refresh).not.toHaveBeenCalled();

    // A signal for it now is for a conversation this tab does not show.
    fake.signal({ type: "session_updated", session_id: "conv-b" });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(refreshBranches).toHaveBeenCalledTimes(1);
  });

  it("leaves the transcript to the socket where this tab holds it once the conversation is open", async () => {
    const fake = fakeChannel();
    const refresh = vi.fn(async () => {});
    const refreshBranches = vi.fn(async () => {});
    let open: string | null = null;
    watchOpenConversation(
      { openConversationId: () => open, openingConversationId: () => "conv-b", opened: async () => { open = "conv-b"; }, holdsSocket: () => true, refresh, refreshBranches, deleted },
      () => fake.channel,
    );

    fake.signal({ type: "session_updated", session_id: "conv-b" });
    await vi.waitFor(() => expect(refreshBranches).toHaveBeenCalledTimes(1));
    expect(refresh).not.toHaveBeenCalled();
  });

  it("reads the branches of a conversation being opened after dropped signals, with none open yet", async () => {
    const fake = fakeChannel();
    const refresh = vi.fn(async () => {});
    const refreshBranches = vi.fn(async () => {});
    watchOpenConversation(
      { openConversationId: () => null, openingConversationId: () => "conv-b", opened: async () => {}, holdsSocket: () => false, refresh, refreshBranches, deleted },
      () => fake.channel,
    );
    fake.signal({ type: "lagged", dropped: 2 });
    await vi.waitFor(() => expect(refreshBranches).toHaveBeenCalledTimes(1));
    expect(refresh).not.toHaveBeenCalled();
  });

  it("catches up after dropped signals and a reconnect", async () => {
    const fake = fakeChannel();
    const refresh = vi.fn(async () => {});
    watchOpenConversation(
      { openConversationId: () => "conv-a", openingConversationId: () => null, opened: async () => {}, holdsSocket: () => false, refresh, refreshBranches: async () => {}, deleted },
      () => fake.channel,
    );
    fake.signal({ type: "lagged", dropped: 2 });
    await vi.waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));
    fake.reconnect();
    await vi.waitFor(() => expect(refresh).toHaveBeenCalledTimes(2));
  });

  it.each([
    ["its session signal", (fake: ReturnType<typeof fakeChannel>) => fake.signal({ type: "session_updated", session_id: "conv-a" })],
    ["dropped signals", (fake: ReturnType<typeof fakeChannel>) => fake.signal({ type: "lagged", dropped: 2 })],
    ["a reconnect", (fake: ReturnType<typeof fakeChannel>) => fake.reconnect()],
  ])("says the open conversation was deleted when a read after %s finds it gone", async (_cause, announce) => {
    const fake = fakeChannel();
    const gone = () => Promise.reject(new ApiError(404, "not_found", "conversation conv-a not found"));
    // The tab that holds the socket reads only the branches, and learns of it there.
    watchOpenConversation(
      { openConversationId: () => "conv-a", openingConversationId: () => null, opened: async () => {}, holdsSocket: () => true, refresh: async () => {}, refreshBranches: gone, deleted },
      () => fake.channel,
    );

    announce(fake);

    await vi.waitFor(() => expect(deleted).toHaveBeenCalledExactlyOnceWith("conv-a"));
  });

  it("learns of the deletion from the transcript read where another tab holds the socket", async () => {
    const fake = fakeChannel();
    watchOpenConversation(
      {
        openConversationId: () => "conv-a", openingConversationId: () => null, opened: async () => {}, holdsSocket: () => false,
        refresh: () => Promise.reject(new ApiError(404, "not_found", "conversation conv-a not found")),
        refreshBranches: async () => {}, deleted,
      },
      () => fake.channel,
    );

    fake.signal({ type: "session_updated", session_id: "conv-a" });

    await vi.waitFor(() => expect(deleted).toHaveBeenCalledExactlyOnceWith("conv-a"));
  });

  it("keeps a conversation whose read failed for any other reason, or that has left the view", async () => {
    const fake = fakeChannel();
    let open: string | null = "conv-a";
    let failure: Error = new ApiError(503, null, "HTTP 503 from GET /api/conversations/conv-a/branches");
    const refreshBranches = vi.fn(() => Promise.reject(failure));
    watchOpenConversation(
      { openConversationId: () => open, openingConversationId: () => null, opened: async () => {}, holdsSocket: () => true, refresh: async () => {}, refreshBranches, deleted },
      () => fake.channel,
    );

    fake.signal({ type: "session_updated", session_id: "conv-a" });
    await vi.waitFor(() => expect(refreshBranches).toHaveBeenCalledTimes(1));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(deleted).not.toHaveBeenCalled();

    // The person moved on while the read was on its way.
    failure = new ApiError(404, "not_found", "conversation conv-a not found");
    refreshBranches.mockImplementationOnce(() => {
      open = "conv-b";
      return Promise.reject(failure);
    });
    fake.signal({ type: "session_updated", session_id: "conv-a" });
    await vi.waitFor(() => expect(refreshBranches).toHaveBeenCalledTimes(2));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(deleted).not.toHaveBeenCalled();
  });
});
