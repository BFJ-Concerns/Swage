/**
 * Unit tests for the conversation store.
 *
 * All API calls are mocked so tests run in isolation without a gateway.
 * Each test creates a fresh store instance via createConversationStore().
 */
import { describe, it, expect, vi, beforeEach } from "vitest";

import { createStreamingStore } from "../stores/streaming";
import { createConversationStore } from "../stores/conversations";
import * as api from "../api/conversations";
import { forgetSessionEffort, sessionEfforts } from "../stores/session-effort";
import { get } from "svelte/store";

// ---------------------------------------------------------------------------
// Module mock
// ---------------------------------------------------------------------------

vi.mock("../api/conversations", () => ({
  listConversations: vi.fn(),
  createConversation: vi.fn(),
  getConversation: vi.fn(),
  deleteConversation: vi.fn(),
  listBranches: vi.fn(),
  createBranch: vi.fn(),
  getThread: vi.fn(),
  abandonThread: vi.fn(),
}));

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

function makeSummary(id: string, last_activity = "2026-01-01T00:00:00Z") {
  return {
    id,
    agent_id: "gateway",
    agent_display_name: "Swage default",
    created_at: "2026-01-01T00:00:00Z",
    last_activity,
    message_preview: null,
    has_interrupted_turn: false,
  };
}

function makeDetail(id: string) {
  return {
    root_thread_id: "thread-1",
    id,
    topic_id: "default",
    agent_id: "gateway",
    agent_display_name: "Swage default",
    created_at: "2026-01-01T00:00:00Z",
    last_activity: "2026-01-01T00:00:00Z",
    messages: [] as import("../types").MessageView[],
  };
}

// ---------------------------------------------------------------------------
// Setup
// ---------------------------------------------------------------------------

beforeEach(() => {
  vi.resetAllMocks();
  vi.mocked(api.getConversation).mockImplementation(async id => makeDetail(id));
  // A conversation with no branches is the ordinary case; a test about
  // branches sets its own listing.
  vi.mocked(api.listBranches).mockResolvedValue([]);
});

// ---------------------------------------------------------------------------
// Initial state
// ---------------------------------------------------------------------------

describe("initial state", () => {
  it("starts with an empty conversation list", () => {
    const store = createConversationStore();
    expect(store.conversations).toEqual([]);
  });

  it("starts with no active conversation", () => {
    const store = createConversationStore();
    expect(store.activeConversation).toBeNull();
  });

  it("starts with isLoading false", () => {
    const store = createConversationStore();
    expect(store.isLoading).toBe(false);
  });
});

// ---------------------------------------------------------------------------
// loadConversations
// ---------------------------------------------------------------------------

describe("loadConversations", () => {
  it("fetches conversations and sorts them by last_activity descending", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockResolvedValueOnce([
      makeSummary("conv-old", "2026-01-01T00:00:00Z"),
      makeSummary("conv-new", "2026-01-03T00:00:00Z"),
      makeSummary("conv-mid", "2026-01-02T00:00:00Z"),
    ]);

    await store.loadConversations("proj-1");

    expect(store.conversations.map((c) => c.id)).toEqual([
      "conv-new",
      "conv-mid",
      "conv-old",
    ]);
  });

  it("records the effort a conversation holds each time it is opened, for every composer that shows it", async () => {
    const store = createConversationStore();
    const held = () => get(sessionEfforts).get("conv-1")?.held;
    try {
      vi.mocked(api.getConversation).mockResolvedValueOnce({ ...makeDetail("conv-1"), effort: "low" });
      await store.selectConversation("conv-1");
      expect(held()).toBe("low");
      store.clearActiveConversation();
      // Another client changed it while the conversation was closed here.
      vi.mocked(api.getConversation).mockResolvedValueOnce({ ...makeDetail("conv-1"), effort: "high" });
      await store.selectConversation("conv-1");
      expect(held()).toBe("high");
    } finally {
      forgetSessionEffort("conv-1");
    }
  });

  it("updates the open conversation when the gateway records its first model", async () => {
    const store = createConversationStore();
    const detail = {
      ...makeDetail("conv-1"),
      messages: [{ role: "user" as const, content: "First turn", timestamp: "2026-01-01T00:00:01Z" }],
    };
    vi.mocked(api.listConversations).mockResolvedValueOnce([makeSummary(detail.id)]);
    vi.mocked(api.getConversation).mockResolvedValueOnce(detail);
    await store.loadConversations("proj-1");
    await store.selectConversation(detail.id);

    vi.mocked(api.listConversations).mockResolvedValueOnce([
      { ...makeSummary(detail.id), selected_model_id: "first-model" },
    ]);
    await store.refreshConversations!();

    expect(store.activeConversation?.selected_model_id).toBe("first-model");
    expect(store.activeConversation?.messages).toEqual(detail.messages);
  });

  it("sets isLoading true during fetch and false after", async () => {
    const store = createConversationStore();
    let loadingDuringFetch = false;

    vi.mocked(api.listConversations).mockImplementationOnce(async () => {
      loadingDuringFetch = store.isLoading;
      return [];
    });

    await store.loadConversations("proj-1");

    expect(loadingDuringFetch).toBe(true);
    expect(store.isLoading).toBe(false);
  });

  it("clears isLoading even if the API call throws", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockRejectedValueOnce(new Error("network error"));

    await expect(store.loadConversations("proj-1")).rejects.toThrow(
      "network error",
    );
    expect(store.isLoading).toBe(false);
  });
});

// ---------------------------------------------------------------------------
// selectConversation
// ---------------------------------------------------------------------------

describe("selectConversation", () => {
  it("fetches the conversation detail and sets it as active", async () => {
    const store = createConversationStore();
    const detail = makeDetail("conv-1");
    vi.mocked(api.getConversation).mockResolvedValueOnce(detail);

    await store.selectConversation("conv-1");

    expect(api.getConversation).toHaveBeenCalledWith("conv-1");
    expect(store.activeConversation).toEqual(detail);
  });

  it("sets isLoading true during fetch and false after", async () => {
    const store = createConversationStore();
    let loadingDuringFetch = false;

    vi.mocked(api.getConversation).mockImplementationOnce(async () => {
      loadingDuringFetch = store.isLoading;
      return makeDetail("conv-1");
    });

    await store.selectConversation("conv-1");

    expect(loadingDuringFetch).toBe(true);
    expect(store.isLoading).toBe(false);
  });

  it("uses the fetched detail as authoritative after an off-screen partial response", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockResolvedValueOnce([
      makeSummary("conv-a"),
      makeSummary("conv-b"),
    ]);
    await store.loadConversations("proj-1");
    vi.mocked(api.getConversation).mockResolvedValueOnce(makeDetail("conv-b"));
    await store.selectConversation("conv-b");

    store.appendAssistantMessage({
      content: "Partial response",
      timestamp: "2026-01-01T00:00:01Z",
      turn_state: "failed",
    }, "conv-a");

    vi.mocked(api.getConversation).mockResolvedValueOnce({
      ...makeDetail("conv-a"),
      messages: [{
        role: "assistant",
        content: "Partial response",
        timestamp: "2026-01-01T00:00:02Z",
        turn_state: "failed",
      }],
    });
    await store.selectConversation("conv-a");

    expect(store.activeConversation?.messages).toHaveLength(1);
    expect(store.activeConversation?.messages[0]?.timestamp).toBe("2026-01-01T00:00:02Z");
  });
});

// ---------------------------------------------------------------------------
// The thread a conversation opens on
// ---------------------------------------------------------------------------

describe("the thread a conversation opens on", () => {
  function makeBranch(id: string, state = "idle") {
    return {
      child_thread_id: id,
      parent_thread_id: "thread-1",
      branched_from_message_id: "message-1",
      state,
      created_at: "2026-01-02T00:00:00Z",
    };
  }

  function said(content: string, threadId: string): import("../types").MessageView {
    return { id: `${threadId}-${content}`, role: "user", content, timestamp: "2026-01-02T00:00:00Z", thread_id: threadId };
  }

  function makeThread(id: string, state = "idle") {
    return {
      id, session_id: "conv-1", agent_id: "gateway", state,
      messages: [said("said on the branch", id)],
    };
  }

  /** A conversation whose main thread holds one message, with what the gateway says was last active. */
  function withBranches(mostRecent: string | undefined, branches: ReturnType<typeof makeBranch>[]) {
    const detail = {
      ...makeDetail("conv-1"),
      most_recent_thread_id: mostRecent,
      messages: [said("said on the main thread", "thread-1")],
    };
    vi.mocked(api.getConversation).mockResolvedValue(detail);
    vi.mocked(api.listBranches).mockResolvedValue(branches);
    vi.mocked(api.getThread).mockImplementation(async (id) => makeThread(id));
    return detail;
  }

  function conversationWithSends() {
    const streaming = createStreamingStore({ page: "successor" });
    const store = createConversationStore(
      (record, thread, sends) => streaming.reconcileWaitingSends(
        record.id, thread, record.messages, record.queued, sends, record,
      ),
      (id, thread) => streaming.sendsLookedFor(id, thread),
    );
    return { store, streaming };
  }

  const waiting = {
    client_id: "sent", conversation_id: "conv-1", thread_id: "branch-1", page: "sender",
    timestamp: "2026-01-02T00:00:00Z", content: "Wait for me", state: "waiting" as const,
  };

  it.each([
    { opening: "the most recent branch", thread: undefined, inFlight: { arriving: ["sent"] } },
    { opening: "a named branch", thread: "branch-1", inFlight: { view: "sender" } },
    { opening: "the main thread", thread: null, inFlight: { arriving: ["sent"] } },
  ])("does not give back a message taken up while opening $opening", async ({ thread, inFlight }) => {
    const branch = makeBranch("branch-1");
    const root = Promise.resolve(withBranches(thread === undefined ? "branch-1" : "thread-1", [branch]));
    const listing = Promise.withResolvers<typeof branch[]>();
    vi.mocked(api.getConversation).mockReturnValueOnce(root);
    vi.mocked(api.listBranches).mockReturnValueOnce(listing.promise);
    const { store, streaming } = conversationWithSends();
    const opening = store.selectConversation("conv-1", undefined, undefined, thread);
    await root;

    // The opening read already has its view and arrivals. A newer read
    // finds the message still on the way while the branch list is delayed.
    const target = thread === null ? null : "branch-1";
    streaming.takeUpKeptSends([{ ...waiting, thread_id: target }]);
    const check = () => streaming.reconcileWaitingSends(
      "conv-1", target, [], [], streaming.sendsLookedFor("conv-1", target), inFlight,
    );
    expect(check()).toBe(true);
    listing.resolve([branch]);
    await opening;
    expect(store.activeThreadId).toBe(target);
    expect(streaming.givenBackIn).toEqual([]);
    expect(check()).toBe(true);

    // A fresh idle read can still settle the same send.
    await store.refreshConversationRecord("conv-1", target);
    expect(streaming.streamFor("conv-1").refusedSends).toMatchObject([{ client_id: "sent" }]);
  });

  it.each(["switch", "refresh"])("keeps a takeover during a branch %s until a fresh read", async (action) => {
    withBranches("branch-1", [makeBranch("branch-1")]);
    const { store, streaming } = conversationWithSends();
    await store.selectConversation("conv-1", undefined, undefined, action === "switch" ? null : "branch-1");

    const delayed = Promise.withResolvers<ReturnType<typeof makeThread>>();
    vi.mocked(api.getThread).mockReturnValueOnce(delayed.promise);
    const reading = action === "switch" ? store.selectThread!("branch-1") : store.refreshActiveConversation!();
    streaming.takeUpKeptSends([waiting]);
    delayed.resolve(makeThread("branch-1"));
    await reading;
    expect(streaming.givenBackIn).toEqual([]);
    expect(streaming.hasKeptSend("conv-1", "sent")).toBe(true);

    vi.mocked(api.getThread).mockResolvedValueOnce({
      ...makeThread("branch-1"),
      messages: [{ ...said(waiting.content, "branch-1"), client_id: "sent", turn_id: "turn-1", turn_state: "completed" }],
    });
    await store.refreshActiveConversation!();
    expect(streaming.hasKeptSend("conv-1", "sent")).toBe(false);
    expect(streaming.givenBackIn).toEqual([]);
  });

  it("keeps compactions with their thread on opening, refreshing and switching branches", async () => {
    const root = withBranches("branch-1", [makeBranch("branch-1"), makeBranch("branch-2")]);
    const first = { sequence: 1, turn_id: "turn", round: 1, reason: "The model needed room.", summary: "Main" };
    const copied = { ...first, turn_id: "copied-turn", summary: "Branch" };
    vi.mocked(api.getConversation).mockResolvedValue({ ...root, compactions: [first] });
    vi.mocked(api.getThread).mockResolvedValueOnce({ ...makeThread("branch-1"), compactions: [copied] });
    const store = createConversationStore();
    await store.selectConversation("conv-1");
    expect(store.activeConversation?.compactions).toEqual([copied]);
    const next = { ...copied, sequence: 2, round: 3, summary: "Continued", account: "Branch so far" };
    vi.mocked(api.getThread).mockResolvedValueOnce({ ...makeThread("branch-1"), compactions: [copied, next] });
    await store.refreshActiveConversation!();
    expect(store.activeConversation?.compactions).toEqual([copied, next]);
    await store.selectThread!(null);
    expect(store.activeConversation?.compactions).toEqual([first]);
    await store.selectThread!("branch-2");
    expect(store.activeConversation?.compactions).toBeUndefined();
  });

  it("checks a branch against the queue read with it when Stop has returned a message", async () => {
    withBranches("branch-1", [makeBranch("branch-1")]);
    const queued = [{
      id: "restored", thread_id: "branch-1", client_id: "sent", origin: "user" as const,
      content: "Wait for me", queued_at: "2026-12-10T17:00:00Z",
    }];
    // At the root read the turn had taken the message. By the time we
    // read the branch, Stop had moved it out of the transcript again.
    vi.mocked(api.getThread).mockImplementation(async (id) => ({ ...makeThread(id), queued }));
    const checked = vi.fn();
    const store = createConversationStore(checked, () => new Set(["sent"]));
    await store.selectConversation("conv-1");
    expect(checked).toHaveBeenLastCalledWith(expect.objectContaining({ queued }), "branch-1", new Set(["sent"]));
    expect(store.activeConversation?.queued).toEqual(queued);
    checked.mockClear();
    await store.refreshConversationRecord("conv-1", "branch-1");
    expect(checked).toHaveBeenLastCalledWith(expect.objectContaining({ queued }), "branch-1", new Set(["sent"]));
  });

  it("opens on the branch something last happened on, without showing the main thread on the way", async () => {
    withBranches("branch-2", [makeBranch("branch-1"), makeBranch("branch-2")]);
    const store = createConversationStore();
    // What the page shows while the branch is still being read.
    let shownMeanwhile: unknown = "not read";
    vi.mocked(api.getThread).mockImplementation(async (id) => {
      shownMeanwhile = store.activeConversation;
      return makeThread(id);
    });

    await store.selectConversation("conv-1");

    expect(api.getThread).toHaveBeenCalledWith("branch-2");
    expect(shownMeanwhile).toBeNull();
    expect(store.activeThreadId).toBe("branch-2");
    expect(store.activeConversation?.messages.map((message) => message.content)).toEqual(["said on the branch"]);
    expect(store.branches?.map((branch) => branch.child_thread_id)).toEqual(["branch-1", "branch-2"]);
  });

  it("opens on the main thread where that is the one something last happened on", async () => {
    withBranches("thread-1", [makeBranch("branch-1")]);
    const store = createConversationStore();

    await store.selectConversation("conv-1");

    expect(api.getThread).not.toHaveBeenCalled();
    expect(store.activeThreadId).toBeNull();
    expect(store.activeConversation?.messages.map((message) => message.content)).toEqual(["said on the main thread"]);
  });

  it("gives the record of the main thread to whoever opened the conversation, whichever thread is shown", async () => {
    const detail = withBranches("branch-1", [makeBranch("branch-1")]);
    const store = createConversationStore();
    const onSelected = vi.fn();

    await store.selectConversation("conv-1", undefined, onSelected);

    expect(onSelected).toHaveBeenCalledWith(detail);
  });

  it("opens on the main thread when the address names it, whatever is newer on a branch", async () => {
    withBranches("branch-1", [makeBranch("branch-1")]);
    const store = createConversationStore();

    await store.selectConversation("conv-1", undefined, undefined, null);

    expect(api.getThread).not.toHaveBeenCalled();
    expect(store.activeThreadId).toBeNull();
  });

  it("opens the branch a caller names, one set aside included", async () => {
    withBranches("thread-1", [makeBranch("branch-1", "abandoned"), makeBranch("branch-2")]);
    const store = createConversationStore();

    await store.selectConversation("conv-1", undefined, undefined, "branch-1");

    expect(store.activeThreadId).toBe("branch-1");
    expect(store.activeConversation?.messages.map((message) => message.content)).toEqual(["said on the branch"]);
  });

  it("opens on the main thread when a caller names it by its own id", async () => {
    withBranches("branch-1", [makeBranch("branch-1")]);
    const store = createConversationStore();

    await store.selectConversation("conv-1", undefined, undefined, "thread-1");

    expect(store.activeThreadId).toBeNull();
  });

  it("never reads a named thread the conversation does not list", async () => {
    withBranches("thread-1", [makeBranch("branch-1")]);
    const store = createConversationStore();

    await store.selectConversation("conv-1", undefined, undefined, "another-conversations-thread");

    expect(api.getThread).not.toHaveBeenCalled();
    expect(store.activeThreadId).toBeNull();
    expect(store.activeConversation?.messages.map((message) => message.content)).toEqual(["said on the main thread"]);
  });

  it.each([
    ["was set aside as the conversation was read", [makeBranch("branch-1", "abandoned")]],
    ["was made after the branches were listed", []],
  ])("opens on the main thread where the newest branch %s", async (_, branches) => {
    withBranches("branch-1", branches);
    const store = createConversationStore();

    await store.selectConversation("conv-1");

    expect(api.getThread).not.toHaveBeenCalled();
    expect(store.activeThreadId).toBeNull();
  });

  it("shows the branch empty, with its record still to read, where it cannot be read", async () => {
    withBranches("branch-1", [makeBranch("branch-1")]);
    vi.mocked(api.getThread).mockRejectedValue(new Error("gateway unavailable"));
    const store = createConversationStore();

    await store.selectConversation("conv-1");

    expect(store.activeThreadId).toBe("branch-1");
    expect(store.activeConversation?.messages).toEqual([]);
    expect(store.historyRecoveryIncomplete).toBe(true);

    vi.mocked(api.getThread).mockImplementation(async (id) => makeThread(id));
    await store.selectThread!("branch-1");

    expect(store.activeConversation?.messages.map((message) => message.content)).toEqual(["said on the branch"]);
    expect(store.historyRecoveryIncomplete).toBe(false);
  });

  it("opens nothing of a conversation the person has since left for another", async () => {
    withBranches("branch-1", [makeBranch("branch-1")]);
    const branchRead = Promise.withResolvers<ReturnType<typeof makeThread>>();
    vi.mocked(api.getThread).mockReturnValue(branchRead.promise);
    const store = createConversationStore();

    const first = store.selectConversation("conv-1");
    await vi.waitFor(() => expect(api.getThread).toHaveBeenCalled());
    vi.mocked(api.getConversation).mockResolvedValue(makeDetail("conv-2"));
    vi.mocked(api.listBranches).mockResolvedValue([]);
    await store.selectConversation("conv-2");
    branchRead.resolve(makeThread("branch-1"));
    await first;

    expect(store.activeConversation?.id).toBe("conv-2");
    expect(store.activeThreadId).toBeNull();
  });

  it("checks messages already kept on the main thread and the opening branch only", async () => {
    withBranches("branch-1", [makeBranch("branch-1"), makeBranch("branch-2")]);
    const { store, streaming } = conversationWithSends();
    streaming.takeUpKeptSends([
      { ...waiting, client_id: "main", thread_id: null },
      { ...waiting, client_id: "first" },
      { ...waiting, client_id: "second", thread_id: "branch-2" },
    ]);

    await store.selectConversation("conv-1");

    expect(streaming.givenBackIn).toMatchObject([
      { clientId: "main", threadId: null },
      { clientId: "first", threadId: "branch-1" },
    ]);
    expect(streaming.adriftSends()).toMatchObject([{ clientId: "second", threadId: "branch-2" }]);
  });

  it("reports no message missing from a branch that is still at work", async () => {
    withBranches("branch-1", [makeBranch("branch-1", "processing")]);
    vi.mocked(api.getThread).mockImplementation(async (id) => makeThread(id, "processing"));
    const onRecordRead = vi.fn();
    const store = createConversationStore(onRecordRead, () => new Set(["sent"]));

    await store.selectConversation("conv-1");

    expect(onRecordRead).toHaveBeenCalled();
    const branchReads = onRecordRead.mock.calls.filter(([, threadId]) => threadId === "branch-1");
    expect(branchReads).not.toEqual([]);
    for (const [, , checkMissing] of branchReads) expect([...(checkMissing ?? [])]).toEqual([]);
  });
});

// ---------------------------------------------------------------------------
// createConversation
// ---------------------------------------------------------------------------

describe("createConversation", () => {
  it("preserves the gateway summary when it arrives before the creation response", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockResolvedValueOnce([]);
    await store.loadConversations("proj-1");

    const recorded = { ...makeSummary("new-session"), message_preview: "Recorded while creating" };
    let finishCreation!: (response: Awaited<ReturnType<typeof api.createConversation>>) => void;
    vi.mocked(api.createConversation).mockReturnValueOnce(new Promise((resolve) => {
      finishCreation = resolve;
    }));
    const creating = store.createConversation("proj-1");

    vi.mocked(api.listConversations).mockResolvedValueOnce([recorded]);
    await store.refreshConversations!();
    expect(store.conversations).toEqual([recorded]);

    finishCreation({ permission_preset: "workspace", ask_before_changes: false,  ...makeDetail(recorded.id), topic_id: "proj-1" });
    await creating;
    expect(store.conversations).toEqual([recorded]);
    expect(store.activeConversation?.id).toBe(recorded.id);
  });

  it("creates a conversation, adds it to the list, and selects it", async () => {
    const store = createConversationStore();
    const resp = {
      id: "new-conv",
      agent_id: "gateway",
      agent_display_name: "Swage default",
      topic_id: "default",
      permission_preset: "workspace" as const,
      ask_before_changes: false,
      created_at: "2026-01-05T00:00:00Z",
      last_activity: "2026-01-05T00:00:00Z",
    };
    vi.mocked(api.createConversation).mockResolvedValueOnce(resp);

    await store.createConversation("proj-1");

    expect(api.createConversation).toHaveBeenCalledWith(
      "proj-1",
      undefined,
      undefined,
      undefined,
      undefined,
    );
    expect(store.conversations).toHaveLength(1);
    expect(store.conversations[0].id).toBe("new-conv");
    expect(store.activeConversation?.id).toBe("new-conv");
    expect(store.activeConversation?.root_thread_id).toBe("thread-1");
    store.appendAssistantMessage({
      thread_id: "unlisted-branch", content: "Other tab", timestamp: resp.created_at, turn_state: "completed",
    }, resp.id);
    expect(store.activeConversation?.agent_display_name).toBe(resp.agent_display_name);
    expect(store.activeConversation?.messages).toEqual([]);
  });

  it("keeps the effort the gateway stored with a new conversation in its detail", async () => {
    const store = createConversationStore();
    vi.mocked(api.createConversation).mockResolvedValueOnce({ permission_preset: "workspace", ask_before_changes: false,
      id: "new-conv",
      agent_id: "gateway",
      agent_display_name: "Swage default",
      effort: "high",
      created_at: "2026-01-05T00:00:00Z",
      last_activity: "2026-01-05T00:00:00Z",
    });

    vi.mocked(api.getConversation).mockResolvedValueOnce({ ...makeDetail("new-conv"), effort: "high" });

    await store.createConversation("proj-1", null, null, "high");

    expect(store.activeConversation?.effort).toBe("high");
  });

  it("keeps the created session and offers recovery if its first read fails", async () => {
    const store = createConversationStore();
    vi.mocked(api.createConversation).mockResolvedValueOnce({
      ...makeSummary("new"), agent_display_name: "Swage default", permission_preset: "workspace", ask_before_changes: false,
    });
    vi.mocked(api.getConversation).mockRejectedValueOnce(new Error("offline"));
    await store.createConversation("default");
    expect(store.activeConversation?.id).toBe("new");
    expect(store.historyRecoveryIncomplete).toBe(true);
    expect(store.activeConversation?.root_thread_id).toBeUndefined();
    const sendMessage = vi.fn();
    const streaming = createStreamingStore({ conversationStore: store, connectionStore: { sendMessage } });
    streaming.startTurn("First question");
    streaming.handleServerEvent({
      type: "turn_started", turn_id: "first", thread_id: "thread-1", client_id: sendMessage.mock.lastCall![5],
    }, "new");
    streaming.handleServerEvent({ type: "token", content: "First answer" }, "new");
    streaming.handleServerEvent({ type: "turn_complete", turn_id: "first" }, "new");
    expect(store.activeConversation?.messages.at(-1)).toMatchObject({ content: "First answer", thread_id: "thread-1" });
    await store.selectThread!(null);
    expect(store.historyRecoveryIncomplete).toBe(false);
    expect(store.activeConversation?.root_thread_id).toBe("thread-1");
  });

  it("prepends the new conversation to an existing list", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockResolvedValueOnce([
      makeSummary("existing-conv", "2026-01-01T00:00:00Z"),
    ]);
    await store.loadConversations("proj-1");

    vi.mocked(api.createConversation).mockResolvedValueOnce({ permission_preset: "workspace", ask_before_changes: false,
      id: "new-conv",
      agent_id: "gateway",
      agent_display_name: "Swage default",
      topic_id: "default",
      created_at: "2026-01-05T00:00:00Z",
      last_activity: "2026-01-05T00:00:00Z",
    });
    await store.createConversation("proj-1");

    expect(store.conversations[0].id).toBe("new-conv");
    expect(store.conversations[1].id).toBe("existing-conv");
  });

  it("threads the selected agent and effort to the creation API", async () => {
    const store = createConversationStore();
    vi.mocked(api.createConversation).mockResolvedValueOnce({ permission_preset: "workspace", ask_before_changes: false,
      id: "new-conv",
      agent_id: "gateway",
      agent_display_name: "Swage default",
      topic_id: "default",
      created_at: "2026-01-05T00:00:00Z",
      last_activity: "2026-01-05T00:00:00Z",
    });

    await store.createConversation("proj-1", "small-model", "researcher", "high");

    expect(api.createConversation).toHaveBeenCalledWith(
      "proj-1",
      "small-model",
      "researcher",
      "high",
      undefined,
    );
  });
});

// ---------------------------------------------------------------------------
// deleteConversation
// ---------------------------------------------------------------------------

describe("deleteConversation", () => {
  // The gateway's answer for a deletion that took nothing else with it.
  const nothingBesides = { stopped_work: false, folders_removed: [], folders_kept: [], changes_kept: [], schedules_deleted: [] };

  it("gives back what the gateway says went with the conversation", async () => {
    const store = createConversationStore();
    const answer = {
      stopped_work: true,
      folders_removed: [],
      folders_kept: [{ path: "/data/workspaces/shared", because: "another session was given it to work in" }],
      changes_kept: [], schedules_deleted: [{ id: "schedule-1", message: "Read the inbox" }],
    };
    vi.mocked(api.deleteConversation).mockResolvedValueOnce(answer);

    await expect(store.deleteConversation("conv-1")).resolves.toEqual(answer);
  });

  it("removes the conversation from the list", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockResolvedValueOnce([
      makeSummary("conv-1", "2026-01-02T00:00:00Z"),
      makeSummary("conv-2", "2026-01-01T00:00:00Z"),
    ]);
    await store.loadConversations("proj-1");
    vi.mocked(api.deleteConversation).mockResolvedValueOnce(nothingBesides);

    await store.deleteConversation("conv-2");

    expect(store.conversations.map((c) => c.id)).toEqual(["conv-1"]);
  });

  it("clears the deleted conversation and keeps the remaining entries", async () => {
    const store = createConversationStore();
    // List sorted newest-first after loadConversations.
    vi.mocked(api.listConversations).mockResolvedValueOnce([
      makeSummary("conv-1", "2026-01-02T00:00:00Z"),
      makeSummary("conv-2", "2026-01-01T00:00:00Z"),
    ]);
    await store.loadConversations("proj-1");

    vi.mocked(api.getConversation).mockResolvedValueOnce(makeDetail("conv-1"));
    await store.selectConversation("conv-1");

    vi.mocked(api.deleteConversation).mockResolvedValueOnce(nothingBesides);
    await store.deleteConversation("conv-1");

    expect(store.activeConversation).toBeNull();
    expect(store.conversations.map((conversation) => conversation.id)).toEqual(["conv-2"]);
  });

  it("sets active to null when the only conversation is deleted", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockResolvedValueOnce([makeSummary("conv-1")]);
    await store.loadConversations("proj-1");

    vi.mocked(api.getConversation).mockResolvedValueOnce(makeDetail("conv-1"));
    await store.selectConversation("conv-1");

    vi.mocked(api.deleteConversation).mockResolvedValueOnce(nothingBesides);
    await store.deleteConversation("conv-1");

    expect(store.activeConversation).toBeNull();
    expect(store.conversations).toHaveLength(0);
  });

  it("leaves active conversation unchanged when a non-active is deleted", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockResolvedValueOnce([
      makeSummary("conv-1", "2026-01-02T00:00:00Z"),
      makeSummary("conv-2", "2026-01-01T00:00:00Z"),
    ]);
    await store.loadConversations("proj-1");

    vi.mocked(api.getConversation).mockResolvedValueOnce(makeDetail("conv-1"));
    await store.selectConversation("conv-1");

    vi.mocked(api.deleteConversation).mockResolvedValueOnce(nothingBesides);
    await store.deleteConversation("conv-2");

    expect(store.activeConversation?.id).toBe("conv-1");
    expect(store.conversations).toHaveLength(1);
  });
});

// ---------------------------------------------------------------------------
// durable local updates
// ---------------------------------------------------------------------------

describe("durable local updates", () => {
  it("appends an optimistic user message to the active conversation", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockResolvedValueOnce([
      makeSummary("conv-1", "2026-01-01T00:00:00Z"),
    ]);
    await store.loadConversations("proj-1");
    vi.mocked(api.getConversation).mockResolvedValueOnce(makeDetail("conv-1"));
    await store.selectConversation("conv-1");

    store.appendOptimisticUserMessage({
      content: "Hello, Swage!",
      timestamp: "2026-01-01T12:00:00Z",
    });

    expect(store.activeConversation!.messages).toHaveLength(1);
    expect(store.activeConversation!.messages[0]).toMatchObject({
      role: "user",
      content: "Hello, Swage!",
      turn_state: "pending",
    });
    expect(store.conversations[0]).toEqual(makeSummary("conv-1", "2026-01-01T00:00:00Z"));
  });

  it("does not throw and does not modify state when there is no active conversation", () => {
    const store = createConversationStore();

    expect(() =>
      store.appendOptimisticUserMessage({
        content: "Ignored",
        timestamp: "2026-01-01T00:00:00Z",
      }),
    ).not.toThrow();

    expect(store.activeConversation).toBeNull();
  });

  it("preserves existing messages when appending an assistant message", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockResolvedValueOnce([
      makeSummary("conv-1", "2026-01-01T00:00:00Z"),
    ]);
    await store.loadConversations("proj-1");
    const detailWithMessage = {
      ...makeDetail("conv-1"),
      messages: [
        {
          role: "user" as const,
          content: "First message",
          timestamp: "2026-01-01T00:00:00Z",
          turn_state: "completed" as const,
        },
      ],
    };
    vi.mocked(api.getConversation).mockResolvedValueOnce(detailWithMessage);
    await store.selectConversation("conv-1");

    store.appendAssistantMessage({
      content: "Reply",
      timestamp: "2026-01-01T00:01:00Z",
      turn_state: "completed",
      turn_id: "turn-1",
    });

    expect(store.activeConversation!.messages).toHaveLength(2);
    expect(store.activeConversation!.messages[1].role).toBe("assistant");
    expect(store.activeConversation!.messages[1].turn_id).toBe("turn-1");
  });

  it("installs a message the gateway recorded on the open conversation, as recorded", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockResolvedValueOnce([
      makeSummary("conv-1", "2026-01-01T00:00:00Z"),
    ]);
    await store.loadConversations("proj-1");
    vi.mocked(api.getConversation).mockResolvedValueOnce(makeDetail("conv-1"));
    await store.selectConversation("conv-1");

    store.appendRecordedMessage(
      {
        id: "msg-brief",
        thread_id: "thread-1", position: 0,
        turn_id: "turn-7",
        role: "user",
        origin: "schedule",
        content: "Summarise the inbox.",
        timestamp: "2026-01-01T00:05:00Z",
        turn_state: "pending",
        parts: [{ type: "text", text: "Summarise the inbox." }],
      },
      "conv-1",
    );

    const [installed] = store.activeConversation!.messages;
    expect(installed.id).toBe("msg-brief");
    expect(installed.origin).toBe("schedule");
    expect(installed.turn_id).toBe("turn-7");
    expect(installed.thread_id).toBe("thread-1");
  });

  it.each(["appendRecordedMessage", "adoptRecordedRequest"] as const)(
    "keeps the submitted text on a rewritten request through %s",
    async (install) => {
      const store = createConversationStore();
      vi.mocked(api.getConversation).mockResolvedValueOnce(makeDetail("conv-1"));
      await store.selectConversation("conv-1");

      const original = {
        client_id: "submission-1",
        content: "Summarise the inbox.",
        timestamp: "2026-01-01T00:05:00Z",
      };
      store.appendOptimisticUserMessage(original);
      store[install]!({
        ...original,
        id: "msg-1",
        thread_id: "thread-1", position: 0,
        role: "user",
        origin: "user",
        content: "Summarise the inbox. [rewritten]",
        submitted_content: original.content,
        parts: [{ type: "text", text: "Summarise the inbox. [rewritten]" }],
      }, "conv-1");

      expect(store.activeConversation!.messages).toMatchObject([{
        id: "msg-1",
        content: "Summarise the inbox. [rewritten]",
        submitted_content: original.content,
      }]);
    },
  );

  it("keeps the first optimistic ping when an identical second send queues", async () => {
    const store = createConversationStore();
    vi.mocked(api.getConversation).mockResolvedValueOnce(makeDetail("conv-1"));
    await store.selectConversation("conv-1");
    store.appendOptimisticUserMessage({ client_id: "first-send", content: "ping", timestamp: "2026-01-01T00:00:01Z" });
    store.appendOptimisticUserMessage({ client_id: "second-send", content: "ping", timestamp: "2026-01-01T00:00:02Z" });
    const queued = { id: "q-second", client_id: "second-send", origin: "user" as const, content: "ping", thread_id: "root-1", queued_at: "2026-01-01T00:00:03Z" };
    store.appendQueuedMessage(queued, "conv-1");
    store.appendQueuedMessage(queued, "conv-1");
    expect({
      messages: store.activeConversation!.messages.map(message => ({ client_id: message.client_id, timestamp: message.timestamp })),
      queued: store.activeConversation!.queued,
    }).toEqual({ messages: [{ client_id: "first-send", timestamp: "2026-01-01T00:00:01Z" }], queued: [queued] });
  });

  it("accepts the same queue id after a missed Stop restoration, only on a fresh read", async () => {
    const store = createConversationStore();
    const queued = { id: "returned", origin: "user" as const, content: "Try later", thread_id: "root-1", queued_at: "2026-01-01T00:02:00Z" };
    vi.mocked(api.getConversation).mockResolvedValue({ ...makeDetail("conv-1"), queued: [queued] });
    await store.selectConversation("conv-1");
    const stale = store.refreshConversationRecord("conv-1", null);
    store.clearQueuedMessages("conv-1", [queued.id]);
    await stale;
    expect(store.activeConversation?.queued).toEqual([]);
    await store.refreshConversationRecord("conv-1", null);
    expect(store.activeConversation?.queued).toEqual([queued]);
  });

  it("ignores a queued acknowledgement arriving after its drain, including after reopening the conversation", async () => {
    const store = createConversationStore();
    vi.mocked(api.getConversation).mockResolvedValue(makeDetail("conv-1"));
    await store.selectConversation("conv-1");
    const queued = { id: "late", origin: "user" as const, content: "already recorded", thread_id: "root-1", queued_at: "2026-01-01T00:02:00Z" };
    store.clearQueuedMessages("conv-1", [queued.id]);
    store.appendQueuedMessage(queued, "conv-1");
    expect(store.activeConversation!.queued ?? []).toEqual([]);
    await store.selectConversation("conv-1");
    store.appendQueuedMessage(queued, "conv-1");
    expect(store.activeConversation!.queued ?? []).toEqual([]);
  });

  it("shows a message the gateway holds for the next turn, once, until the queue drains", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockResolvedValueOnce([
      makeSummary("conv-1", "2026-01-01T00:00:00Z"),
    ]);
    await store.loadConversations("proj-1");
    vi.mocked(api.getConversation).mockResolvedValueOnce(makeDetail("conv-1"));
    await store.selectConversation("conv-1");

    const queued = {
      id: "q-1",
      origin: "user" as const,
      content: "while you were answering…",
      thread_id: "root-1",
      queued_at: "2026-01-01T00:02:00Z",
    };
    store.appendQueuedMessage(queued, "conv-1");
    store.appendQueuedMessage(queued, "conv-1");
    expect(store.activeConversation!.queued).toEqual([queued]);
    expect(store.activeConversation!.messages).toHaveLength(0);

    store.appendQueuedMessage({ ...queued, id: "q-other" }, "conv-2");
    expect(store.activeConversation!.queued).toHaveLength(1);

    // A message queued after the drain took its batch stays held.
    store.appendQueuedMessage({ ...queued, id: "q-2", content: "and this" }, "conv-1");
    store.clearQueuedMessages("conv-1", ["q-1"]);
    expect(store.activeConversation!.queued!.map((item) => item.id)).toEqual(["q-2"]);
  });

  it("leaves the open conversation and sidebar rows alone for an off-screen recorded message", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockResolvedValueOnce([
      makeSummary("conv-1", "2026-01-01T00:00:00Z"),
      makeSummary("conv-2", "2026-01-01T00:00:00Z"),
    ]);
    await store.loadConversations("proj-1");
    vi.mocked(api.getConversation).mockResolvedValueOnce(makeDetail("conv-1"));
    await store.selectConversation("conv-1");

    store.appendRecordedMessage(
      {
        id: "msg-notice",
        thread_id: "thread-2", position: 0,
        role: "user",
        origin: "delegation",
        content: "Delegated agent worker completed: done.",
        timestamp: "2026-01-01T00:09:00Z",
        turn_state: null,
        parts: [{ type: "text", text: "Delegated agent worker completed: done." }],
      },
      "conv-2",
    );

    expect(store.activeConversation!.messages).toHaveLength(0);
    expect(store.conversations).toEqual([makeSummary("conv-1"), makeSummary("conv-2")]);
  });

  it("keeps the link on a workflow ending delivered to the open conversation", async () => {
    const store = createConversationStore();
    vi.mocked(api.getConversation).mockResolvedValueOnce(makeDetail("conv-1"));
    await store.selectConversation("conv-1");

    store.appendRecordedMessage({
      id: "notice", position: 0, thread_id: "thread-1", workflow_run_id: "run-1",
      role: "user", origin: "workflow", content: "The run failed.",
      timestamp: "2026-01-01T00:01:00Z", turn_state: null, parts: [{ type: "text", text: "The run failed." }],
    }, "conv-1");

    expect(store.activeConversation!.messages.at(-1)?.workflow_run_id).toBe("run-1");
  });

  it("installs a platform refusal account without changing activity or sidebar order", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockResolvedValueOnce([
      makeSummary("conv-2", "2026-01-01T00:00:30Z"),
      { ...makeSummary("conv-1"), message_preview: "Read README.md" },
    ]);
    await store.loadConversations("proj-1");
    vi.mocked(api.getConversation).mockResolvedValueOnce(makeDetail("conv-1"));
    await store.selectConversation("conv-1");
    const summaries = [...store.conversations];
    const lastActivity = store.activeConversation!.last_activity;

    store.appendRecordedMessage({
      id: "refusal-notice", position: 0, thread_id: "thread-1", turn_id: "refused-turn",
      role: "user", origin: "platform", content: "The model refused this request.",
      timestamp: "2026-01-01T00:01:00Z", turn_state: "refused", parts: [{ type: "text", text: "The model refused this request." }],
    }, "conv-1");

    expect(store.activeConversation!.messages.at(-1)?.id).toBe("refusal-notice");
    expect.soft(store.conversations.find(conversation => conversation.id === "conv-1")!.last_activity).toBe(lastActivity);
    expect.soft(store.conversations.map(conversation => conversation.id)).toEqual(["conv-2", "conv-1"]);
    expect.soft(store.activeConversation!.last_activity).toBe(lastActivity);
    expect.soft(store.conversations).toEqual(summaries);
  });

  it("appends a tool-only reply without patching the sidebar", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockResolvedValueOnce([
      makeSummary("conv-2", "2026-01-01T00:00:30Z"),
      { ...makeSummary("conv-1"), message_preview: "Read README.md" },
    ]);
    await store.loadConversations("proj-1");
    vi.mocked(api.getConversation).mockResolvedValueOnce(makeDetail("conv-1"));
    await store.selectConversation("conv-1");

    store.appendAssistantMessage({
      content: "",
      timestamp: "2026-01-01T00:01:00Z",
      turn_state: "completed",
      turn_id: "turn-1",
      parts: [{
        type: "tool_call",
        call: {
          call_id: "call-1",
          tool: "file_read",
          arguments: {},
          result: "contents",
          status: "success",
          duration_ms: 8,
          truncated: false,
          total_bytes: 8,
        },
      }],
    });

    expect(store.activeConversation!.messages.at(-1)).toMatchObject({
      content: "",
      parts: [{ type: "tool_call", call: expect.objectContaining({ call_id: "call-1" }) }],
    });
    expect(store.conversations).toEqual([
      makeSummary("conv-2", "2026-01-01T00:00:30Z"),
      { ...makeSummary("conv-1"), message_preview: "Read README.md" },
    ]);
  });

  it("marks the open request interrupted when approval times out before assistant text", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockResolvedValueOnce([makeSummary("conv-1")]);
    await store.loadConversations("proj-1");
    vi.mocked(api.getConversation).mockResolvedValueOnce(makeDetail("conv-1"));
    await store.selectConversation("conv-1");
    store.appendOptimisticUserMessage({
      content: "Use echo", timestamp: "2026-01-01T00:02:00Z",
    });
    const stream = createStreamingStore({ conversationStore: store });

    stream.handleServerEvent({
      type: "error", code: "approval_timeout",
      message: "approval timed out before tool execution; turn interrupted",
    });

    expect(store.conversations[0]).toEqual(makeSummary("conv-1"));
    expect(store.activeConversation!.messages).toHaveLength(1);
    expect(store.activeConversation!.messages[0].turn_state).toBe("interrupted");
  });
});

// ---------------------------------------------------------------------------
// refreshActiveConversation
// ---------------------------------------------------------------------------

describe("refreshActiveConversation", () => {
  it("re-fetches the active conversation from HTTP", async () => {
    const store = createConversationStore();
    vi.mocked(api.getConversation).mockResolvedValueOnce(makeDetail("conv-1"));
    await store.selectConversation("conv-1");

    const updated = {
      ...makeDetail("conv-1"),
      last_activity: "2026-01-02T00:00:00Z",
    };
    vi.mocked(api.getConversation).mockResolvedValueOnce(updated);
    await store.refreshActiveConversation();

    expect(store.activeConversation!.last_activity).toBe("2026-01-02T00:00:00Z");
    expect(api.getConversation).toHaveBeenCalledTimes(2);
  });

  it("is a no-op when there is no active conversation", async () => {
    const store = createConversationStore();
    await store.refreshActiveConversation();
    expect(api.getConversation).not.toHaveBeenCalled();
  });
});

describe("refreshConversationRecord", () => {
  const timestamp = "2026-04-07T12:00:00Z";
  const request = (id: string, content: string, client_id: string) => ({
    id, content, client_id, timestamp, role: "user" as const, turn_state: "completed" as const,
  });
  const held = {
    id: "queue-1", client_id: "earlier-send", content: "Held request", thread_id: "root",
    origin: "user" as const, queued_at: timestamp,
  };

  it.each([
    { source: "a drained request", earlier: request("drained-row", held.content, held.client_id), queued: [held] },
    { source: "another client", earlier: request("other-row", "Other request", "other-send"), queued: [] },
  ])("matches a recorded send past an unseen input from $source", async ({ earlier, queued }) => {
    const store = createConversationStore();
    const initial = { ...makeDetail("conv-1"), root_thread_id: "root", queued, messages: [
      request("opening-row", "Opening request", "opening-send"),
    ] };
    vi.mocked(api.getConversation).mockResolvedValueOnce(initial);
    await store.selectConversation(initial.id);
    store.appendOptimisticUserMessage({ client_id: "local-send", content: "New request", timestamp });

    const recorded = { ...initial, queued: [], messages: [
      ...initial.messages, earlier, request("recorded-row", "New request", "local-send"),
    ] };
    vi.mocked(api.getConversation).mockResolvedValue(recorded);
    for (let read = 0; read < 2; read += 1) {
      await store.refreshConversationRecord(initial.id, null, { reportFailure: true });
      expect(store.activeConversation?.messages).toEqual(recorded.messages);
      expect(store.activeConversation?.queued).toEqual([]);
    }
  });

  it("keeps an unconfirmed local send next to another client's identical request", async () => {
    const store = createConversationStore();
    const initial = makeDetail("conv-1");
    vi.mocked(api.getConversation).mockResolvedValueOnce(initial);
    await store.selectConversation(initial.id);
    store.appendOptimisticUserMessage({ client_id: "local-send", content: "Same text", timestamp });

    const other = request("other-row", "Same text", "other-send");
    vi.mocked(api.getConversation).mockResolvedValue({ ...initial, messages: [other] });
    await store.refreshConversationRecord(initial.id, null, { reportFailure: true });
    expect(store.activeConversation?.messages).toEqual([
      other, expect.objectContaining({ client_id: "local-send", turn_state: "pending" }),
    ]);
  });
});

// ---------------------------------------------------------------------------
// loadConversations — topic-scoped
// ---------------------------------------------------------------------------

describe("loadConversations (topic-scoped)", () => {
  it("passes the topicId through to the API", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockResolvedValueOnce([]);

    await store.loadConversations("proj-1");

    expect(api.listConversations).toHaveBeenCalledWith("proj-1");
  });

  it("replaces the conversation list when switching topics", async () => {
    const store = createConversationStore();

    // Load topic A — one conversation.
    vi.mocked(api.listConversations).mockResolvedValueOnce([
      makeSummary("conv-a1", "2026-01-01T00:00:00Z"),
    ]);
    await store.loadConversations("proj-a");
    expect(store.conversations.map((c) => c.id)).toEqual(["conv-a1"]);

    // Switch to topic B — result should replace topic A's list entirely.
    vi.mocked(api.listConversations).mockResolvedValueOnce([
      makeSummary("conv-b1", "2026-01-02T00:00:00Z"),
    ]);
    await store.loadConversations("proj-b");

    expect(store.conversations.map((c) => c.id)).toEqual(["conv-b1"]);
  });
});

// ---------------------------------------------------------------------------
// createConversation — topic-scoped
// ---------------------------------------------------------------------------

describe("createConversation (topic-scoped)", () => {
  it("passes the topicId through to the API", async () => {
    const store = createConversationStore();
    vi.mocked(api.createConversation).mockResolvedValueOnce({ permission_preset: "workspace", ask_before_changes: false,
      id: "new-conv",
      agent_id: "gateway",
      agent_display_name: "Swage default",
      topic_id: "proj-1",
      created_at: "2026-01-01T00:00:00Z",
      last_activity: "2026-01-01T00:00:00Z",
    });

    await store.createConversation("proj-1");

    expect(api.createConversation).toHaveBeenCalledWith(
      "proj-1",
      undefined,
      undefined,
      undefined,
      undefined,
    );
  });
});

// ---------------------------------------------------------------------------
// Threads and branches
// ---------------------------------------------------------------------------

describe("threads and branches", () => {
  function makeBranch(childThreadId: string, state = "idle") {
    return {
      child_thread_id: childThreadId,
      parent_thread_id: "root-1",
      branched_from_message_id: "msg-1",
      branched_from_preview: "What about the other approach?",
      state,
      created_at: "2026-01-01T00:00:00Z",
    };
  }

  function makeRootDetail(id: string) {
    return {
      ...makeDetail(id),
      root_thread_id: "root-1",
      messages: [
        {
          id: "msg-1",
          thread_id: "root-1",
          role: "user" as const,
          content: "first",
          timestamp: "2026-01-01T00:00:01Z",
          turn_state: "completed" as const,
        },
      ],
    };
  }

  it("selecting a conversation lands on the root thread with its branches listed", async () => {
    vi.mocked(api.getConversation).mockResolvedValue(makeRootDetail("conv-1"));
    vi.mocked(api.listBranches).mockResolvedValue([makeBranch("branch-1")]);
    const store = createConversationStore();

    await store.selectConversation("conv-1");

    expect(store.activeThreadId).toBeNull();
    expect(store.branches).toEqual([makeBranch("branch-1")]);
    expect(store.activeConversation?.messages.map((m) => m.content)).toEqual(["first"]);
  });

  it("selecting a branch shows that thread's messages without losing the conversation", async () => {
    vi.mocked(api.getConversation).mockResolvedValue(makeRootDetail("conv-1"));
    vi.mocked(api.listBranches).mockResolvedValue([makeBranch("branch-1")]);
    vi.mocked(api.getThread).mockResolvedValue({
      id: "branch-1",
      session_id: "conv-1",
      agent_id: "gateway",
      state: "idle",
      messages: [
        {
          id: "msg-1-copy",
          thread_id: "branch-1",
          role: "user",
          content: "first",
          timestamp: "2026-01-01T00:00:01Z",
          turn_state: "completed",
        },
        {
          id: "msg-b",
          thread_id: "branch-1",
          role: "assistant",
          content: "a different answer",
          timestamp: "2026-01-01T00:00:02Z",
          turn_state: "completed",
        },
      ],
      branch: makeBranch("branch-1"),
    });
    const store = createConversationStore();
    await store.selectConversation("conv-1");

    await store.selectThread!("branch-1");

    expect(api.getThread).toHaveBeenCalledWith("branch-1");
    expect(store.activeThreadId).toBe("branch-1");
    expect(store.activeConversation?.id).toBe("conv-1");
    expect(store.activeConversation?.messages.map((m) => m.content)).toEqual([
      "first",
      "a different answer",
    ]);

    // Back to the root: the conversation is re-read whole.
    await store.selectThread!(null);
    expect(store.activeThreadId).toBeNull();
    expect(store.activeConversation?.messages.map((m) => m.content)).toEqual(["first"]);
  });

  it("branching from a message creates the branch on the active thread and moves onto it", async () => {
    vi.mocked(api.getConversation).mockResolvedValue(makeRootDetail("conv-1"));
    vi.mocked(api.createBranch).mockResolvedValue(makeBranch("branch-2"));
    vi.mocked(api.getThread).mockResolvedValue({
      id: "branch-2",
      session_id: "conv-1",
      agent_id: "gateway",
      state: "idle",
      messages: [],
      branch: makeBranch("branch-2"),
    });
    const store = createConversationStore();
    await store.selectConversation("conv-1");

    await store.branchFrom!("msg-1");

    expect(api.createBranch).toHaveBeenCalledWith("conv-1", "root-1", "msg-1", false);
    expect(store.branches?.map((b) => b.child_thread_id)).toEqual(["branch-2"]);
    expect(store.activeThreadId).toBe("branch-2");
  });

  it("opens a branch made elsewhere in its conversation, and not in another", async () => {
    vi.mocked(api.getConversation).mockResolvedValue(makeRootDetail("conv-1"));
    vi.mocked(api.listBranches).mockResolvedValue([]);
    vi.mocked(api.getThread).mockResolvedValue({
      id: "branch-3",
      session_id: "conv-1",
      agent_id: "gateway",
      state: "processing",
      messages: [],
      branch: makeBranch("branch-3"),
    });
    const store = createConversationStore();
    await store.selectConversation("conv-1");

    await store.openBranch!("conv-2", makeBranch("branch-3"));
    expect(store.branches).toEqual([]);
    expect(store.activeThreadId).toBeNull();

    await store.openBranch!("conv-1", makeBranch("branch-3"));
    await store.openBranch!("conv-1", makeBranch("branch-3"));
    expect(store.branches?.map((b) => b.child_thread_id)).toEqual(["branch-3"]);
    expect(store.activeThreadId).toBe("branch-3");
  });

  it.each(["before", "after"] as const)(
    "keeps the request and reply once when they are recorded %s the branch snapshot",
    async (timing) => {
      const branch = makeBranch("branch-3");
      const request = {
        id: "branch-request", thread_id: "branch-3", turn_id: "turn-3", position: 1,
        role: "user" as const, origin: "user" as const, content: "A fresh request",
        timestamp: "2026-01-01T00:00:03Z", turn_state: "completed" as const, parts: [{ type: "text" as const, text: "A fresh request" }],
      };
      const reply = {
        id: "branch-reply", thread_id: "branch-3", turn_id: "turn-3", position: 2,
        role: "assistant" as const, origin: "assistant" as const, content: "A fresh reply",
        timestamp: "2026-01-01T00:00:04Z", turn_state: "completed" as const, parts: [{ type: "text" as const, text: "A fresh reply" }],
      };
      const response = Promise.withResolvers<Awaited<ReturnType<typeof api.getThread>>>();
      vi.mocked(api.getConversation).mockResolvedValue(makeRootDetail("conv-1"));
      vi.mocked(api.getThread).mockReturnValueOnce(response.promise);
      const onRecordRead = vi.fn();
      const store = createConversationStore(onRecordRead);
      await store.selectConversation("conv-1");
      onRecordRead.mockClear();

      const opening = store.openBranch!("conv-1", branch);
      store.appendRecordedMessage!(request, "conv-1");
      store.appendAssistantMessage(reply, "conv-1");
      response.resolve({
        id: "branch-3", session_id: "conv-1", agent_id: "gateway", state: "idle", branch,
        messages: timing === "before" ? [request, reply] : [],
      });
      await opening;

      expect(store.activeThreadId).toBe("branch-3");
      expect(store.activeConversation?.messages.map((row) => row.content)).toEqual([
        "A fresh request", "A fresh reply",
      ]);
      expect(onRecordRead.mock.calls.map(([, threadId]) => threadId)).toEqual(["branch-3"]);
    },
  );

  it("does not install a late branch read after the person chooses the main thread", async () => {
    const branch = makeBranch("branch-3");
    const response = Promise.withResolvers<Awaited<ReturnType<typeof api.getThread>>>();
    vi.mocked(api.getConversation).mockResolvedValue(makeRootDetail("conv-1"));
    vi.mocked(api.getThread).mockReturnValueOnce(response.promise);
    const store = createConversationStore();
    await store.selectConversation("conv-1");

    const opening = store.openBranch!("conv-1", branch);
    await store.selectThread!(null);
    response.resolve({ id: "branch-3", session_id: "conv-1", agent_id: "gateway", state: "idle", branch, messages: [] });
    await opening;

    expect(store.activeThreadId).toBeNull();
    expect(store.activeConversation?.messages.map((row) => row.content)).toEqual(["first"]);
  });

  it("finishes reading the branch when a return to the main thread fails", async () => {
    const branch = makeBranch("branch-3");
    const response = Promise.withResolvers<Awaited<ReturnType<typeof api.getThread>>>();
    const root = makeRootDetail("conv-1");
    vi.mocked(api.getConversation).mockResolvedValueOnce(root)
      .mockRejectedValueOnce(new Error("gateway unavailable"));
    vi.mocked(api.getThread).mockReturnValueOnce(response.promise);
    const store = createConversationStore();
    await store.selectConversation("conv-1");

    const opening = store.openBranch!("conv-1", branch);
    await expect(store.selectConversation("conv-1")).rejects.toThrow("gateway unavailable");
    response.resolve({
      id: "branch-3", session_id: "conv-1", agent_id: "gateway", state: "idle", branch,
      messages: root.messages.map((message) => ({ ...message, content: "On the branch" })),
    });
    await opening;

    expect(store.activeThreadId).toBe("branch-3");
    expect(store.activeConversation?.messages.map((row) => row.content)).toEqual(["On the branch"]);
  });

  it("a message appended while a branch is active belongs to that branch", async () => {
    vi.mocked(api.getConversation).mockResolvedValue(makeRootDetail("conv-1"));
    vi.mocked(api.listBranches).mockResolvedValue([makeBranch("branch-1")]);
    vi.mocked(api.getThread).mockResolvedValue({
      id: "branch-1",
      session_id: "conv-1",
      agent_id: "gateway",
      state: "idle",
      messages: [],
      branch: makeBranch("branch-1"),
    });
    const store = createConversationStore();
    await store.selectConversation("conv-1");
    await store.selectThread!("branch-1");

    store.appendOptimisticUserMessage({ content: "on the branch", timestamp: "2026-01-01T00:00:05Z" });

    expect(store.activeConversation?.messages.at(-1)).toMatchObject({
      content: "on the branch",
      thread_id: "branch-1",
    });
  });

  it.each(["create", "open"])("keeps a late branch reply out of a new session's main thread (%s)", async (action) => {
    const store = createConversationStore();
    const root = makeRootDetail("conv-1");
    const branch = makeBranch("branch-1");
    vi.mocked(api.createConversation).mockResolvedValue({ ...makeDetail(root.id), permission_preset: "workspace", ask_before_changes: false });
    vi.mocked(api.getConversation).mockResolvedValue(root);
    vi.mocked(api.createBranch).mockResolvedValue(branch);
    vi.mocked(api.getThread).mockResolvedValue({
      id: branch.child_thread_id, session_id: root.id, agent_id: "gateway", state: "idle", messages: [], branch,
    });
    await store.createConversation("default");
    if (action === "create") await store.branchFrom!("msg-1", true);
    else await store.openBranch!(root.id, branch);

    // Switch back while the branch is finishing. The root read is still
    // in flight when both threads receive live rows.
    const response = Promise.withResolvers<Awaited<ReturnType<typeof api.getConversation>>>();
    vi.mocked(api.getConversation).mockReturnValueOnce(response.promise);
    const returning = store.selectThread!(null);
    const reply = { timestamp: "2026-01-01T00:00:09Z", turn_state: "completed" as const };
    store.appendAssistantMessage({ ...reply, content: "branch reply", thread_id: branch.child_thread_id }, root.id);
    store.appendAssistantMessage({ ...reply, content: "main reply", thread_id: root.root_thread_id }, root.id);
    expect(store.activeConversation?.messages.map((row) => row.content)).toEqual(["main reply"]);
    response.resolve(root);
    await returning;
    expect(store.activeConversation?.messages.map((row) => row.content)).toEqual(["first", "main reply"]);
  });

  it("keeps replies for a branch the person has left out of the open thread", async () => {
    vi.mocked(api.getConversation).mockResolvedValue(makeRootDetail("conv-1"));
    vi.mocked(api.listConversations).mockResolvedValue([makeSummary("conv-1")]);
    const store = createConversationStore();
    await store.loadConversations("default");
    await store.selectConversation("conv-1");

    store.appendAssistantMessage(
      { content: "branch reply", timestamp: "2026-01-01T00:00:09Z", turn_state: "completed", thread_id: "branch-1" },
      "conv-1",
    );

    expect(store.activeConversation?.messages.map((m) => m.content)).toEqual(["first"]);

    store.appendAssistantMessage(
      { content: "root reply", timestamp: "2026-01-01T00:00:10Z", turn_state: "completed", thread_id: "root-1" },
      "conv-1",
    );
    expect(store.activeConversation?.messages.at(-1)).toMatchObject({ content: "root reply", thread_id: "root-1" });
  });

  it("abandoning the active branch marks it and returns to the root thread", async () => {
    vi.mocked(api.getConversation).mockResolvedValue(makeRootDetail("conv-1"));
    vi.mocked(api.listBranches).mockResolvedValue([makeBranch("branch-1")]);
    vi.mocked(api.getThread).mockResolvedValue({
      id: "branch-1",
      session_id: "conv-1",
      agent_id: "gateway",
      state: "idle",
      messages: [],
      branch: makeBranch("branch-1"),
    });
    vi.mocked(api.abandonThread).mockResolvedValue({
      id: "branch-1",
      session_id: "conv-1",
      agent_id: "gateway",
      state: "abandoned",
      messages: [],
      branch: makeBranch("branch-1", "abandoned"),
    });
    const store = createConversationStore();
    await store.selectConversation("conv-1");
    await store.selectThread!("branch-1");

    await store.abandonActiveBranch!();

    expect(api.abandonThread).toHaveBeenCalledWith("branch-1");
    expect(store.branches?.[0].state).toBe("abandoned");
    expect(store.activeThreadId).toBeNull();
    expect(store.activeConversation?.messages.map((m) => m.content)).toEqual(["first"]);
  });

  it("reads again the branches of the open conversation, for one made or set aside elsewhere", async () => {
    vi.mocked(api.getConversation).mockResolvedValue(makeRootDetail("conv-1"));
    vi.mocked(api.listBranches).mockResolvedValue([makeBranch("branch-1")]);
    vi.mocked(api.getThread).mockResolvedValue({
      id: "branch-1", session_id: "conv-1", agent_id: "gateway", state: "idle", messages: [], branch: makeBranch("branch-1"),
    });
    const store = createConversationStore();
    await store.selectConversation("conv-1");
    await store.selectThread!("branch-1");

    // An agent sets the branch in view aside and makes another.
    vi.mocked(api.listBranches).mockResolvedValue([makeBranch("branch-1", "abandoned"), makeBranch("branch-2")]);
    await store.refreshBranches!();

    expect(store.branches?.map((branch) => [branch.child_thread_id, branch.state]))
      .toEqual([["branch-1", "abandoned"], ["branch-2", "idle"]]);
    // The thread in view stays in view.
    expect(store.activeThreadId).toBe("branch-1");
  });

  it("keeps a branch made here while the branches were being read, and reads them once more", async () => {
    vi.mocked(api.getConversation).mockResolvedValue(makeRootDetail("conv-1"));
    vi.mocked(api.listBranches).mockResolvedValue([]);
    vi.mocked(api.getThread).mockResolvedValue({
      id: "branch-3", session_id: "conv-1", agent_id: "gateway", state: "idle", messages: [], branch: makeBranch("branch-3"),
    });
    const store = createConversationStore();
    await store.selectConversation("conv-1");

    // The list is read before the branch is made, and answers after it.
    let answer!: (branches: ReturnType<typeof makeBranch>[]) => void;
    vi.mocked(api.listBranches)
      .mockReturnValueOnce(new Promise((resolve) => { answer = resolve; }))
      .mockResolvedValue([makeBranch("branch-3")]);
    const reading = store.refreshBranches!();
    await store.openBranch!("conv-1", makeBranch("branch-3"));
    answer([]);
    await reading;

    expect(store.branches?.map((branch) => branch.child_thread_id)).toEqual(["branch-3"]);
    expect(api.listBranches).toHaveBeenCalledTimes(3);
  });

  it("reads the branches again once a conversation is open, for one made while it was being opened", async () => {
    vi.mocked(api.getConversation).mockResolvedValue(makeRootDetail("conv-1"));
    // The first read is answered before the branch is made, and arrives
    // after the gateway's signal of it.
    let answer!: (branches: ReturnType<typeof makeBranch>[]) => void;
    vi.mocked(api.listBranches)
      .mockReturnValueOnce(new Promise((resolve) => { answer = resolve; }))
      .mockResolvedValue([makeBranch("branch-1")]);
    const store = createConversationStore();
    expect(store.openingConversationId).toBeNull();
    const opened = store.selectConversation("conv-1");
    expect(store.openingConversationId).toBe("conv-1");

    const reading = store.refreshBranches!();
    await Promise.resolve();
    expect(api.listBranches).toHaveBeenCalledTimes(1);
    answer([]);
    await opened;
    await reading;

    expect(store.openingConversationId).toBeNull();
    expect(store.branches?.map((branch) => branch.child_thread_id)).toEqual(["branch-1"]);
    expect(api.listBranches).toHaveBeenCalledTimes(2);
  });

  it("leaves another conversation's branches alone when the one they were read for has been left", async () => {
    vi.mocked(api.getConversation).mockImplementation(async (id) => makeRootDetail(id));
    vi.mocked(api.listBranches).mockResolvedValue([]);
    const store = createConversationStore();
    await store.selectConversation("conv-1");

    let answer!: (branches: ReturnType<typeof makeBranch>[]) => void;
    vi.mocked(api.listBranches).mockReturnValueOnce(new Promise((resolve) => { answer = resolve; }));
    const reading = store.refreshBranches!();
    await store.selectConversation("conv-2");
    answer([makeBranch("branch-of-the-first")]);
    await reading;

    expect(store.branches).toEqual([]);
  });

  it("keeps what it read of the open conversation's branches when another fails to open meanwhile", async () => {
    vi.mocked(api.getConversation).mockImplementation(async (id) => makeRootDetail(id));
    vi.mocked(api.listBranches).mockResolvedValue([]);
    const store = createConversationStore();
    await store.selectConversation("conv-1");

    // The branches are being read when the person chooses another
    // conversation, which cannot be read: the first stays in view.
    let answer!: (branches: ReturnType<typeof makeBranch>[]) => void;
    vi.mocked(api.listBranches).mockReturnValueOnce(new Promise((resolve) => { answer = resolve; }));
    const reading = store.refreshBranches!();
    vi.mocked(api.getConversation).mockRejectedValueOnce(new Error("gateway unavailable"));
    await expect(store.selectConversation("conv-2")).rejects.toThrow("gateway unavailable");
    answer([makeBranch("made-elsewhere")]);
    await reading;

    expect(store.activeConversation?.id).toBe("conv-1");
    expect(store.branches?.map((branch) => branch.child_thread_id)).toEqual(["made-elsewhere"]);
  });

  it("abandoning with the root thread active does nothing", async () => {
    vi.mocked(api.getConversation).mockResolvedValue(makeRootDetail("conv-1"));
    const store = createConversationStore();
    await store.selectConversation("conv-1");

    await store.abandonActiveBranch!();

    expect(api.abandonThread).not.toHaveBeenCalled();
  });
});


describe("scope list isolation", () => {
  it("clears the old list immediately and ignores its late response", async () => {
    const store = createConversationStore();
    vi.mocked(api.listConversations).mockResolvedValueOnce([makeSummary("old")]);
    await store.loadConversations("old-topic");
    let releaseOld!: (rows: ReturnType<typeof makeSummary>[]) => void;
    vi.mocked(api.listConversations).mockImplementationOnce(() => new Promise(resolve => { releaseOld = resolve; }));
    const oldLoad = store.loadConversations("old-topic");
    let releaseNew!: (rows: ReturnType<typeof makeSummary>[]) => void;
    vi.mocked(api.listConversations).mockImplementationOnce(() => new Promise(resolve => { releaseNew = resolve; }));
    const newLoad = store.loadConversations("empty-topic");
    expect(store.conversations).toEqual([]);
    releaseOld([makeSummary("stale")]);
    await oldLoad;
    expect(store.conversations).toEqual([]);
    expect(store.isLoading).toBe(true);
    releaseNew([]);
    await newLoad;
    expect(store.conversations).toEqual([]);
    expect(store.isLoading).toBe(false);
  });
});

describe("live transcript settlement", () => {
  it("keeps a request failed after sending again when the provider returned no output", async () => {
    vi.mocked(api.getConversation).mockResolvedValue(makeDetail("conv-1"));
    const conversations = createConversationStore();
    await conversations.selectConversation("conv-1");
    const stream = createStreamingStore({ conversationStore: conversations });

    stream.startTurn("First request");
    const { client_id } = conversations.activeConversation!.messages[0]!;
    stream.handleServerEvent({ type: "request_recorded", session_id: "conv-1", message: {
      id: "request-1", client_id: client_id!, position: 0, thread_id: "conv-1-root", role: "user", content: "First request",
      timestamp: "2026-12-10T17:00:00Z", turn_id: "turn-1", turn_state: "pending",
    } } as Parameters<typeof stream.handleServerEvent>[0]);
    stream.handleServerEvent({ type: "error", code: "provider_error", message: "Provider unavailable" });
    stream.startTurn("Next request");

    expect(stream.turnError).toBeNull();
    expect(conversations.activeConversation?.messages).toEqual([
      expect.objectContaining({ role: "user", content: "First request", turn_state: "failed" }),
      expect.objectContaining({ role: "user", content: "Next request", turn_state: "pending" }),
    ]);
  });
});

describe("queued thread replies", () => {
  it("returns a restored input ahead of later arrivals", async () => {
    const first = { id: "first", thread_id: "main", origin: "user" as const,
      content: "first", queued_at: "2026-12-10T17:00:00Z", attachments: [] };
    const second = { ...first, id: "second", content: "second" };
    vi.mocked(api.getConversation).mockResolvedValue({
      ...makeDetail("conv-queue"), root_thread_id: "main", queued: [first],
    });
    const conversations = createConversationStore();
    await conversations.selectConversation("conv-queue");
    const stream = createStreamingStore({ conversationStore: conversations });

    stream.handleServerEvent({ type: "queue_drained", session_id: "conv-queue",
      turn_id: "stopped", thread_id: "main", queued_ids: [first.id] });
    stream.handleServerEvent({ type: "message_queued", session_id: "conv-queue", queued: second });
    stream.handleServerEvent({ type: "queue_restored", session_id: "conv-queue", inputs: [first] });

    expect(conversations.activeConversation?.queued?.map(input => input.id)).toEqual(["first", "second"]);
  });

  it("keeps queued branch replies out of Main and resets the destination for the following turn", async () => {
    vi.mocked(api.getConversation).mockResolvedValue({ ...makeDetail("conv-queue"), root_thread_id: "main-thread" });
    const conversations = createConversationStore();
    await conversations.selectConversation("conv-queue");
    const append = vi.spyOn(conversations, "appendAssistantMessage");
    const stream = createStreamingStore({ conversationStore: conversations });

    stream.handleServerEvent({ type: "queue_drained", session_id: "conv-queue", turn_id: "branch-turn", thread_id: "branch-thread", queued_ids: [] });
    stream.handleServerEvent({ type: "token", content: "branch reply" });
    stream.handleServerEvent({ type: "turn_complete", turn_id: "branch-turn" });

    expect(conversations.activeConversation?.messages).toEqual([]);
    expect(append).toHaveBeenLastCalledWith(expect.objectContaining({ content: "branch reply", thread_id: "branch-thread" }), "conv-queue");

    stream.handleServerEvent({ type: "queue_drained", session_id: "conv-queue", turn_id: "main-turn", thread_id: "main-thread", queued_ids: [] });
    stream.handleServerEvent({ type: "token", content: "main reply" });
    stream.handleServerEvent({ type: "turn_complete", turn_id: "main-turn" });

    expect(append).toHaveBeenLastCalledWith(expect.objectContaining({ content: "main reply", thread_id: "main-thread" }), "conv-queue");
    expect(conversations.activeConversation?.messages.map(message => message.content)).toEqual(["main reply"]);
  });
});
