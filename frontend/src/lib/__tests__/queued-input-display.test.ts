// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import MessageDisplay from "../components/MessageDisplay.svelte";
import { createConversationStore } from "../stores/conversations";
import { createStreamingStore } from "../stores/streaming";
import * as api from "../api/conversations";
import { makeConversationDetail } from "./fixtures/conversations";
import type { MessageView } from "../protocol/MessageView";

vi.mock("../api/conversations", () => ({ getConversation: vi.fn(), listBranches: vi.fn(), getThread: vi.fn() }));

let component: ReturnType<typeof mount> | undefined;
afterEach(() => {
  if (component) unmount(component);
  component = undefined;
  document.body.replaceChildren();
  vi.resetAllMocks();
});

async function openConversation() {
  vi.mocked(api.getConversation).mockResolvedValue(makeConversationDetail({ root_thread_id: "root-1" }));
  vi.mocked(api.listBranches).mockResolvedValue([]);
  const conversation = createConversationStore();
  await conversation.selectConversation("conv-1");
  const connection = { sendMessage: vi.fn() };
  const streaming = createStreamingStore({ conversationStore: conversation, connectionStore: connection });
  component = mount(MessageDisplay, { target: document.body, props: { store: conversation, streamingStore: streaming } });
  flushSync();
  return { conversation, streaming, connection };
}

describe("queued input display", () => {
  it.each([false, true])("shows a queued branch stream only on its destination while switching views (tokens: %s)", async (tokens) => {
    const { conversation, streaming } = await openConversation();
    vi.mocked(api.getThread).mockResolvedValue({ id: "branch-1", session_id: "conv-1", agent_id: "gateway", state: "idle", messages: [] });
    flushSync(() => streaming.handleServerEvent({ type: "queue_drained", thread_id: "branch-1", session_id: "conv-1", turn_id: "branch-turn", queued_ids: [] }));
    if (!tokens) expect(document.querySelector(".message.streaming"), "Main must not show the branch's generating bubble").toBeNull();
    flushSync(() => streaming.handleServerEvent({ type: "token", content: "branch reply" }, "conv-1"));
    expect(document.body.textContent, "Main must not show branch tokens").not.toContain("branch reply");
    await conversation.selectThread!("branch-1");
    flushSync();
    expect(document.querySelector(".message.streaming")).not.toBeNull();
    expect(document.body.textContent).toContain("branch reply");
    await conversation.selectThread!(null);
    flushSync();
    expect(document.querySelector(".message.streaming")).toBeNull();
    expect(document.body.textContent).not.toContain("branch reply");
    flushSync(() => streaming.handleServerEvent({ type: "turn_complete", turn_id: "branch-turn" }, "conv-1"));
    flushSync(() => streaming.handleServerEvent({ type: "queue_drained", thread_id: "root-1", session_id: "conv-1", turn_id: "main-turn", queued_ids: [] }));
    expect(document.querySelector(".message.streaming")).not.toBeNull();
    flushSync(() => streaming.handleServerEvent({ type: "token", content: "main reply" }, "conv-1"));
    expect(document.body.textContent).toContain("main reply");
    await conversation.selectThread!("branch-1");
    flushSync();
    expect(document.body.textContent).not.toContain("main reply");
  });

  it("appends three drained rows with a shared timestamp and follows the reply without remounting", async () => {
    const { streaming } = await openConversation();
    const contents = ["first input", "second input", "third input"];
    const rows: MessageView[] = contents.map((content, index) => ({
      id: `recorded-${index}`, thread_id: "root-1", turn_id: "drained-turn",
      role: "user", origin: "user", content, attachments: [],
      timestamp: "2026-10-04T20:24:30.049508158Z", turn_state: null, tool_calls: [],
    }));
    expect(() => flushSync(() => {
      for (const message of rows) streaming.handleServerEvent({ type: "message_appended", session_id: "conv-1", message });
      streaming.handleServerEvent({ type: "queue_drained", thread_id: "root-1", session_id: "conv-1", turn_id: "drained-turn", queued_ids: [] });
      streaming.handleServerEvent({ type: "token", content: "shared reply" }, "conv-1");
    })).not.toThrow();
    expect(Array.from(document.querySelectorAll('[aria-label="Your message"]')).map((row) => row.querySelector(".message-content")?.textContent?.trim())).toEqual(contents);
    expect(document.body.textContent).toContain("shared reply");
    flushSync(() => streaming.handleServerEvent({ type: "turn_complete", turn_id: "drained-turn" }, "conv-1"));
    expect(document.querySelectorAll('[aria-label="Your message"]')).toHaveLength(3);
    expect(document.querySelectorAll('[aria-label="Assistant message"]')).toHaveLength(1);
  });

  it("keeps the first ping visible when the second identical send queues", async () => {
    const { streaming, connection } = await openConversation();
    streaming.startTurn("ping");
    streaming.startTurn("ping");
    flushSync(() => streaming.handleServerEvent({ type: "message_queued", session_id: "conv-1", queued: {
      id: "second-ping", client_id: connection.sendMessage.mock.calls[1][5], content: "ping", origin: "user", attachments: [], thread_id: "root-1", queued_at: "2026-10-04T20:25:00Z",
    }}));
    const contents = (label: string) => Array.from(document.querySelectorAll(`[aria-label="${label}"]`)).map(row => row.querySelector(".message-content")?.textContent?.trim());
    expect({ messages: contents("Your message"), queued: contents("Queued message"), labelled: document.body.textContent?.includes("You · queued") })
      .toEqual({ messages: ["ping"], queued: ["ping"], labelled: true });
  });

  it("gives a request that failed before any reply its recorded identity and cause", async () => {
    const { streaming, connection } = await openConversation();
    streaming.startTurn("/review the plan");
    const clientId = connection.sendMessage.mock.calls[0][5];
    const recorded: MessageView = {
      id: "recorded", thread_id: "root-1", turn_id: "refused-turn", role: "user", origin: "user",
      content: "the plan", attachments: [], timestamp: "2026-10-04T20:25:00Z", turn_state: "failed",
      tool_calls: [], failure_message: "config error: unreadable agent config",
    };
    flushSync(() => {
      streaming.handleServerEvent({ type: "request_recorded", session_id: "conv-1", client_id: clientId, message: recorded }, "conv-1");
      streaming.handleServerEvent({ type: "error", code: "invalid_config", message: "config error: unreadable agent config" }, "conv-1");
    });
    const rows = Array.from(document.querySelectorAll('[aria-label="Your message"]'));
    expect(rows.map((row) => row.querySelector(".message-content")?.textContent?.trim())).toEqual(["the plan"]);
    expect(document.body.textContent).toContain("config error: unreadable agent config");
    expect(document.querySelectorAll("button.context-link")).toHaveLength(1);
  });

  it("reconciles a recorded request with the row a reopened view loaded, and takes its ended turn's account", async () => {
    const loaded: MessageView = {
      id: "recorded", thread_id: "root-1", turn_id: "sent-turn", role: "user", origin: "user",
      content: "check the build", attachments: [], timestamp: "2026-10-04T20:25:00Z", turn_state: "pending", tool_calls: [],
    };
    vi.mocked(api.getConversation).mockResolvedValue(makeConversationDetail({ root_thread_id: "root-1", messages: [{ ...loaded, role: "user", tool_calls: [] }] }));
    vi.mocked(api.listBranches).mockResolvedValue([]);
    const conversation = createConversationStore();
    await conversation.selectConversation("conv-1");
    const streaming = createStreamingStore({ conversationStore: conversation, connectionStore: { sendMessage: vi.fn() } });
    component = mount(MessageDisplay, { target: document.body, props: { store: conversation, streamingStore: streaming } });
    flushSync();

    // The client that sent it is another tab; this one only knows the row.
    const failedCall = { call_id: "call-1", tool: "shell", arguments: {}, result: "exit 1", status: "error", truncated: false } as MessageView["tool_calls"][number];
    flushSync(() => streaming.handleServerEvent({ type: "request_recorded", session_id: "conv-1", client_id: "the-sending-tab", message: {
      ...loaded, turn_state: "failed", tool_calls: [failedCall], failure_message: "provider error: upstream returned 500",
    } }, "conv-1"));
    const [row] = conversation.activeConversation!.messages;
    expect({ id: row!.id, turn_state: row!.turn_state, failure_message: row!.failure_message, calls: row!.tool_calls?.map((c) => c.call_id) })
      .toEqual({ id: "recorded", turn_state: "failed", failure_message: "provider error: upstream returned 500", calls: ["call-1"] });
    expect(document.body.textContent).toContain("provider error: upstream returned 500");
  });

  it("keeps the view's live turn state while the recorded request's turn still runs", async () => {
    const { conversation, streaming, connection } = await openConversation();
    streaming.startTurn("my secret plan");
    const clientId = connection.sendMessage.mock.calls[0][5];
    const before = conversation.activeConversation!.messages[0]!.turn_state;
    flushSync(() => streaming.handleServerEvent({ type: "request_recorded", session_id: "conv-1", client_id: clientId, message: {
      id: "recorded", thread_id: "root-1", turn_id: "live-turn", role: "user", origin: "user", content: "my [redacted] plan",
      attachments: [], timestamp: "2026-10-04T20:25:00Z", turn_state: "processing", tool_calls: [],
    } }, "conv-1"));
    const [row] = conversation.activeConversation!.messages;
    expect({ id: row!.id, content: row!.content, turn_state: row!.turn_state })
      .toEqual({ id: "recorded", content: "my [redacted] plan", turn_state: before });
  });

  it("leaves a pending send alone when another client's request settles", async () => {
    const { conversation, streaming } = await openConversation();
    streaming.startTurn("mine");
    flushSync(() => streaming.handleServerEvent({ type: "request_recorded", session_id: "conv-1", client_id: "someone-else", message: {
      id: "theirs", thread_id: "root-1", turn_id: "their-turn", role: "user", origin: "user", content: "theirs",
      attachments: [], timestamp: "2026-10-04T20:25:00Z", turn_state: "failed", tool_calls: [],
    } }, "conv-1"));
    expect(conversation.activeConversation?.messages.map(({ content, turn_id }) => ({ content, turn_id })))
      .toEqual([{ content: "mine", turn_id: undefined }]);
  });

  it("shows a queued message as recorded once the hooks rewrite it, and how its failed turn ended", async () => {
    const { streaming } = await openConversation();
    const row: MessageView = {
      id: "recorded", thread_id: "root-1", turn_id: "queued-turn", role: "user", origin: "user",
      content: "RAW queued request", attachments: [], timestamp: "2026-10-04T20:25:00Z", turn_state: "pending", tool_calls: [],
    };
    flushSync(() => {
      streaming.handleServerEvent({ type: "queued_message_sent", session_id: "conv-1", queued_id: "held", message: row }, "conv-1");
      streaming.handleServerEvent({ type: "queue_drained", session_id: "conv-1", thread_id: "root-1", turn_id: "queued-turn", queued_ids: ["held"] }, "conv-1");
      streaming.handleServerEvent({ type: "request_recorded", session_id: "conv-1", message: { ...row, content: "CANONICAL queued request" } }, "conv-1");
    });
    const shown = () => Array.from(document.querySelectorAll('[aria-label="Your message"]')).map((r) => r.querySelector(".message-content")?.textContent?.trim());
    expect(shown()).toEqual(["CANONICAL queued request"]);
    expect(streaming.isStreaming).toBe(true);

    flushSync(() => {
      streaming.handleServerEvent({ type: "error", code: "invalid_config", message: "config error: unreadable agent config" }, "conv-1");
      streaming.handleServerEvent({ type: "request_recorded", session_id: "conv-1", message: {
        ...row, content: "CANONICAL queued request", turn_state: "failed", failure_message: "config error: unreadable agent config",
      } }, "conv-1");
    });
    expect(streaming.isStreaming).toBe(false);
    expect(shown()).toEqual(["CANONICAL queued request"]);
    expect(document.body.textContent).toContain("config error: unreadable agent config");
    expect(document.querySelectorAll("button.context-link")).toHaveLength(1);
  });

  it("drops a queued message an inbound hook vetoed, keeping the refusal notice", async () => {
    const { streaming } = await openConversation();
    const row: MessageView = {
      id: "vetoed", thread_id: "root-1", turn_id: "queued-turn", role: "user", origin: "user",
      content: "the refused text", attachments: [], timestamp: "2026-10-04T20:25:00Z", turn_state: "pending", tool_calls: [],
    };
    const notice: MessageView = {
      ...row, id: "notice", origin: "platform", content: "Your message was refused before it reached the agent.",
      turn_state: "failed", failure_message: "config error: a plugin hook vetoed the inbound message",
    };
    flushSync(() => {
      streaming.handleServerEvent({ type: "queued_message_sent", session_id: "conv-1", queued_id: "held", message: row }, "conv-1");
      streaming.handleServerEvent({ type: "queue_drained", session_id: "conv-1", thread_id: "root-1", turn_id: "queued-turn", queued_ids: ["held"] }, "conv-1");
      streaming.handleServerEvent({ type: "messages_removed", session_id: "conv-1", message_ids: ["vetoed"] }, "conv-1");
      streaming.handleServerEvent({ type: "message_appended", session_id: "conv-1", message: notice }, "conv-1");
      streaming.handleServerEvent({ type: "error", code: "invalid_config", message: notice.failure_message! }, "conv-1");
    });
    expect(document.body.textContent).not.toContain("the refused text");
    expect(document.body.textContent).toContain("Your message was refused before it reached the agent.");
    expect(streaming.isStreaming).toBe(false);
  });

  it("replaces the optimistic send when its queued acknowledgement arrives after drain", async () => {
    const { streaming, connection } = await openConversation();
    streaming.startTurn("a late acknowledgement");
    const clientId = connection.sendMessage.mock.calls[0][5];
    const queued = {
      id: "held", client_id: clientId, thread_id: "root-1", content: "a late acknowledgement",
      origin: "user" as const, queued_at: "2026-10-04T20:25:00Z",
    };
    const message: MessageView = {
      id: "recorded", thread_id: "root-1", turn_id: "next-turn", role: "user",
      origin: "user", content: queued.content, timestamp: queued.queued_at,
      turn_state: "pending", tool_calls: [],
    };
    flushSync(() => streaming.handleServerEvent({
      type: "queued_message_sent", session_id: "conv-1", queued_id: queued.id, client_id: clientId, message,
    }));
    expect(document.querySelectorAll('[aria-label="Your message"]')).toHaveLength(1);
    flushSync(() => {
      streaming.handleServerEvent({
        type: "queue_drained", session_id: "conv-1", thread_id: "root-1",
        turn_id: "next-turn", queued_ids: [queued.id],
      });
      streaming.handleServerEvent({ type: "message_queued", session_id: "conv-1", queued });
    });
    expect(document.querySelectorAll('[aria-label="Your message"]')).toHaveLength(1);
    expect(document.querySelector('[aria-label="Queued message"]')).toBeNull();
    expect(document.body.textContent?.match(/a late acknowledgement/g)).toHaveLength(1);
  });

  it("shows each held message only on its own thread", async () => {
    const { conversation, streaming } = await openConversation();
    vi.mocked(api.getThread).mockResolvedValue({
      id: "branch-1", session_id: "conv-1", agent_id: "gateway", state: "idle",
      messages: [{ id: "ancestor", thread_id: "branch-1", role: "user", content: "Previous message", timestamp: "2026-10-04T20:24:00Z", turn_state: null, tool_calls: [] }],
    });
    streaming.startTurn("First question");
    flushSync(() => {
      for (const [thread_id, content] of [["root-1", "Follow up on main"], ["branch-1", "Follow up on branch"]]) {
        streaming.handleServerEvent({
          type: "message_queued", session_id: "conv-1",
          queued: { id: thread_id, thread_id, content, origin: "user", queued_at: "2026-10-04T20:25:00Z" },
        });
      }
    });
    const held = () => document.querySelector('[aria-label="Queued message"]')?.textContent;
    expect(held()).toContain("Follow up on main");
    expect(document.body.textContent).not.toContain("Follow up on branch");
    await conversation.selectThread!("branch-1");
    flushSync();
    expect(held()).toContain("Follow up on branch");
    expect(document.body.textContent).not.toContain("Follow up on main");
  });

  it("shows a send once as queued when the page opened during a turn has no local stream", async () => {
    const { conversation, streaming, connection } = await openConversation();
    expect(streaming.isStreaming).toBe(false);
    streaming.startTurn("follow up");
    expect(connection.sendMessage).toHaveBeenCalledWith("conv-1", "follow up", undefined, undefined, null, expect.any(String));
    const queued = { id: "queued-1", client_id: connection.sendMessage.mock.calls[0][5], content: "follow up", origin: "user" as const, attachments: [], thread_id: "root-1", queued_at: "2026-10-04T20:25:00Z" };
    flushSync(() => {
      streaming.handleServerEvent({ type: "message_queued", session_id: "conv-1", queued });
      streaming.handleServerEvent({ type: "message_queued", session_id: "conv-1", queued });
    });
    expect(conversation.activeConversation?.messages.filter((row) => row.content === "follow up")).toHaveLength(0);
    expect(document.querySelectorAll('[aria-label="Queued message"]')).toHaveLength(1);
    expect(document.body.textContent?.match(/follow up/g)).toHaveLength(1);
    expect(document.body.textContent).toContain("You · queued");
    flushSync(() => streaming.handleServerEvent({ type: "token", content: "running reply" }, "conv-1"));
    expect(document.body.textContent).toContain("running reply");
  });
});
