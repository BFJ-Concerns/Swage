// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import MessageDisplay from "../components/MessageDisplay.svelte";
import { createConversationStore } from "../stores/conversations";
import { createStreamingStore } from "../stores/streaming";
import { createConnectionStore } from "../stores/connection";
import type { WebSocketClient } from "../api/websocket";
import * as api from "../api/conversations";
import { listReplyControls } from "../api/plugins";
import { makeConversationDetail } from "./fixtures/conversations";
import type { MessageView } from "../protocol/MessageView";
import type { ToolCallView } from "../protocol/ToolCallView";
import { callsOf } from "../message-parts";

vi.mock("../api/conversations", () => ({ getConversation: vi.fn(), listBranches: vi.fn(), getThread: vi.fn() }));
vi.mock("../api/plugins", async (importOriginal) => ({
  ...await importOriginal<typeof import("../api/plugins")>(),
  listReplyControls: vi.fn(),
}));

beforeEach(() => {
  vi.mocked(listReplyControls).mockResolvedValue([]);
});

let component: ReturnType<typeof mount> | undefined;
afterEach(() => {
  if (component) unmount(component);
  component = undefined;
  document.body.replaceChildren();
  vi.resetAllMocks();
});

async function openConversation(
  messages: ReturnType<typeof makeConversationDetail>["messages"] = [],
  sendBlockedReason?: () => string | null,
) {
  vi.mocked(api.getConversation).mockResolvedValue(makeConversationDetail({ root_thread_id: "root-1", messages }));
  vi.mocked(api.listBranches).mockResolvedValue([]);
  const conversation = createConversationStore();
  await conversation.selectConversation("conv-1");
  const connection = { sendMessage: vi.fn() };
  const streaming = createStreamingStore({ conversationStore: conversation, connectionStore: connection });
  component = mount(MessageDisplay, { target: document.body, props: { store: conversation, streamingStore: streaming, sendBlockedReason } });
  flushSync();
  return { conversation, streaming, connection };
}

function messageRows(label: string) {
  return document.querySelectorAll(`article[aria-label="${label}"]`);
}

function messageHeading(row: Element | undefined) {
  return row?.querySelector("header")?.textContent?.trim().replace(/\s+/g, " ");
}

function turnContextButtons() {
  return Array.from(document.querySelectorAll("button")).filter((button) => button.textContent?.trim() === "Turn context");
}

describe("queued input display", () => {
  it.each([false, true])("shows a queued branch stream only on its destination while switching views (tokens: %s)", async (tokens) => {
    const { conversation, streaming } = await openConversation();
    vi.mocked(api.getThread).mockResolvedValue({ id: "branch-1", session_id: "conv-1", agent_id: "gateway", state: "idle", messages: [] });
    flushSync(() => streaming.handleServerEvent({ type: "queue_drained", thread_id: "branch-1", session_id: "conv-1", turn_id: "branch-turn", queued_ids: [] }));
    expect(messageRows("Assistant message"), "Main must not show the branch's generating bubble").toHaveLength(0);
    const branchToken = () => streaming.handleServerEvent({ type: "token", content: "branch reply" }, "conv-1");
    if (tokens) flushSync(branchToken);
    expect(document.body.textContent, "Main must not show branch tokens").not.toContain("branch reply");
    await conversation.selectThread!("branch-1");
    flushSync();
    expect(Array.from(messageRows("Assistant message"), messageHeading)).toEqual([tokens ? "Assistant writing" : "Assistant preparing"]);
    if (!tokens) {
      expect(document.body.textContent).not.toContain("branch reply");
      flushSync(branchToken);
    }
    expect(Array.from(messageRows("Assistant message"), messageHeading)).toEqual(["Assistant writing"]);
    expect(document.body.textContent).toContain("branch reply");
    await conversation.selectThread!(null);
    flushSync();
    expect(messageRows("Assistant message")).toHaveLength(0);
    expect(document.body.textContent).not.toContain("branch reply");
    flushSync(() => streaming.handleServerEvent({ type: "turn_complete", turn_id: "branch-turn" }, "conv-1"));
    flushSync(() => streaming.handleServerEvent({ type: "queue_drained", thread_id: "root-1", session_id: "conv-1", turn_id: "main-turn", queued_ids: [] }));
    expect(Array.from(messageRows("Assistant message"), messageHeading)).toEqual(["Assistant preparing"]);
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
      id: `recorded-${index}`, position: index, thread_id: "root-1", turn_id: "drained-turn",
      role: "user", origin: "user", content, attachments: [],
      timestamp: "2026-10-04T20:24:30.049508158Z", turn_state: null, parts: [{ type: "text", text: content }],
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

  it("opens the tool call group in a reply started by draining the queue", async () => {
    const { streaming } = await openConversation();
    flushSync(() => {
      streaming.handleServerEvent({ type: "queue_drained", thread_id: "root-1", session_id: "conv-1", turn_id: "queued-turn", queued_ids: [] });
      streaming.handleServerEvent({ type: "tool_start", call_id: "call-1", tool: "shell", arguments: { command: "echo ok" } }, "conv-1");
    });
    const [reply] = messageRows("Assistant message");
    const group = reply?.querySelector<HTMLButtonElement>('button[aria-label="Tool calls. Running shell. Show the calls"]');
    expect(group).toBeDefined();
    expect(group?.getAttribute("aria-expanded")).toBe("false");
    const callsId = group!.getAttribute("aria-controls")!;
    expect(document.getElementById(callsId)).toBeNull();

    flushSync(() => group!.click());
    expect(group?.getAttribute("aria-expanded")).toBe("true");
    expect(group?.getAttribute("aria-label")).toBe("Tool calls. Running shell. Hide the calls");
    const calls = document.getElementById(callsId)?.querySelectorAll("button");
    expect(calls).toHaveLength(1);
    expect(calls?.[0]?.textContent).toContain("shell");
  });

  it("shows the completed call once before a correction while the reply continues", async () => {
    const { streaming } = await openConversation();
    const turn = { turn_id: "working", thread_id: "root-1" };
    const start = { call_id: "read", tool: "file_read", arguments: { path: "README.md" } };
    const call = { ...start, status: "success", result: "contents", duration_ms: 4, truncated: false, total_bytes: 8 };
    const first: MessageView = {
      ...turn, id: "initial", role: "user", origin: "user", turn_state: "processing",
      position: 0, content: "Read it", timestamp: "2026-10-04T20:24:00Z", parts: [{ type: "text", text: "Read it" }],
    };
    const correction: MessageView = {
      ...first, position: 1, id: "correction", content: "Summarise it", parts: [{ type: "text", text: "Summarise it" }],
    };
    flushSync(() => {
      streaming.handleServerEvent({ type: "turn_started", ...turn });
      streaming.handleServerEvent({ type: "request_recorded", session_id: "conv-1", message: first });
      streaming.handleServerEvent({ type: "tool_start", ...start });
      streaming.handleServerEvent({ type: "tool_end", ...call });
      streaming.handleServerEvent({ type: "request_recorded", session_id: "conv-1",
        message: { ...first, parts: [...first.parts, { type: "tool_call", call }] } });
      streaming.handleServerEvent({ type: "queued_message_sent", session_id: "conv-1",
        queued_id: correction.id, message: correction });
      streaming.handleServerEvent({ type: "token", content: "The file says" });
    });
    const [original, next] = messageRows("Your message");
    const group = 'button[aria-label^="Tool calls."]';
    expect(original.querySelector(group)).not.toBeNull();
    expect(next.textContent).toContain("Summarise it");
    expect(document.querySelectorAll(group)).toHaveLength(1);
    expect(messageRows("Assistant message")[0].textContent).toContain("The file says");

    // A refreshed record can reach the page before the turn's last frame.
    flushSync(() => streaming.handleServerEvent({
      type: "message_appended", session_id: "conv-1", message: {
        ...correction, id: "saved", role: "assistant", origin: "assistant", position: 2,
        content: "The file says", parts: [{ type: "text", text: "The file says" }],
      },
    }));
    expect(messageRows("Assistant message")).toHaveLength(1);
    expect(messageRows("Assistant message")[0].textContent).toContain("The file says");
    expect(document.querySelectorAll(group)).toHaveLength(1);
  });

  it.each(["steered", "sent unconfirmed", "drained first", "recorded first"])("reports where a correction arrived once, including replay (%s)", async (order) => {
    const { streaming } = await openConversation();
    const turn = { turn_id: "working", thread_id: "root-1" };
    const queued = {
      id: "correction", steer_turn_id: turn.turn_id, thread_id: turn.thread_id,
      content: "Check the other folder", origin: "user" as const, queued_at: "2026-10-04T20:25:00Z",
    };
    flushSync(() => {
      streaming.handleServerEvent({ type: "turn_started", ...turn });
      streaming.handleServerEvent({ type: "token", content: "Looking now" });
      streaming.handleServerEvent({ type: "message_queued", session_id: "conv-1", queued });
    });
    expect(messageRows("Queued message")[0].textContent).toContain("waiting to steer");
    const unconfirmed = order === "sent unconfirmed";
    const steered = unconfirmed || order === "steered";
    const row: MessageView = {
      id: steered ? queued.id : "later-message", thread_id: turn.thread_id,
      turn_id: steered ? turn.turn_id : "next", position: 1, role: "user", origin: "user",
      content: queued.content, timestamp: queued.queued_at, turn_state: "processing",
      parts: [{ type: "text", text: queued.content }],
      steer_turn_id: turn.turn_id, ...(unconfirmed ? { steering_sent_to: "Antigravity" } : {}),
    };
    const drain = () => streaming.handleServerEvent({
      type: "queue_drained", session_id: "conv-1", turn_id: "next", thread_id: turn.thread_id, queued_ids: [queued.id],
    });
    const receipt = () => streaming.handleServerEvent({
      type: "queued_message_sent", session_id: "conv-1", queued_id: queued.id, message: row,
    });
    if (!steered) flushSync(() => streaming.handleServerEvent({ type: "turn_complete", turn_id: turn.turn_id }));
    if (order === "drained first") flushSync(drain);
    flushSync(receipt);
    if (order === "recorded first") flushSync(drain);
    flushSync(() => {
      receipt();
      streaming.handleServerEvent({ type: "request_recorded", session_id: "conv-1", message: row });
    });
    expect(messageRows("Queued message")).toHaveLength(0);
    expect(messageRows("Your message")).toHaveLength(1);
    const shown = messageRows("Your message")[0].textContent;
    expect(shown).toContain(queued.content);
    expect(shown).toContain(unconfirmed ? "Sent to Antigravity" : steered ? "Steered this turn" : "Sent from the queue");
    if (unconfirmed) expect(shown).not.toContain("Steered this turn");
    expect(streaming.streamFor("conv-1").turnId).toBe(row.turn_id);
    if (steered) expect(streaming.streamedContent).toBe("Looking now");
  });

  it("shows a sent correction without claiming the model read it after reload", async () => {
    await openConversation([{
      id: "once", thread_id: "root-1", turn_id: "stopped", position: 1, role: "user", origin: "user",
      content: "Try the other file", timestamp: "2026-10-04T20:25:00Z", turn_state: "cancelled",
      parts: [{ type: "text", text: "Try the other file" }], steering_sent_to: "Antigravity", steer_turn_id: "stopped",
    }]);
    const shown = messageRows("Your message")[0].textContent;
    expect(shown).toContain("Sent to Antigravity");
    expect(shown).toContain("doesn’t confirm");
    expect(shown).not.toContain("Steered this turn");
  });

  it("keeps the first ping visible when the second identical send queues", async () => {
    const { streaming, connection } = await openConversation();
    streaming.startTurn("ping");
    streaming.startTurn("ping");
    flushSync(() => streaming.handleServerEvent({ type: "message_queued", session_id: "conv-1", queued: {
      id: "second-ping", client_id: connection.sendMessage.mock.calls[1][5], content: "ping", origin: "user", attachments: [], thread_id: "root-1", queued_at: "2026-10-04T20:25:00Z",
    }}));
    expect(Array.from(messageRows("Your message"), (row) => row.querySelector(".message-content")?.textContent?.trim())).toEqual(["ping"]);
    const [held] = messageRows("Queued message");
    expect(messageRows("Queued message")).toHaveLength(1);
    expect(held?.querySelector(".message-content")?.textContent?.trim()).toBe("ping");
    expect(messageHeading(held)).toBe("You held for the next turn");
  });

  it("keeps an unconfirmed send available when its model blocks a resend", async () => {
    const { streaming, connection } = await openConversation([], () => "Choose another model.");
    flushSync(() => {
      streaming.startTurn("First request");
      streaming.startTurn("Unconfirmed follow-up");
      // The record read after reconnecting holds no trace of the send.
      streaming.reconcileWaitingSends("conv-1", null, [], [], new Set([connection.sendMessage.mock.lastCall![5]]));
    });
    const retry = [...document.querySelectorAll("button")].find((button) => button.textContent === "Send again")!;
    expect(retry.disabled).toBe(true);
    retry.click();
    expect(connection.sendMessage).toHaveBeenCalledTimes(2);
    expect(document.querySelector('[aria-label="Waiting message"]')?.textContent).toContain("Unconfirmed follow-up");
  });

  it("shows an image refusal in the turn summary", async () => {
    const reason = "the selected model does not read images";
    await openConversation([{
      id: "refused", role: "user", content: "See this image", timestamp: "2026-10-04T20:25:00Z",
      turn_state: "failed", failure_message: `validation error: ${reason}`,
    }]);
    expect(document.querySelector(".turn-error p")?.textContent).toBe(reason);
  });

  it("gives a request that failed before any reply its recorded identity and cause", async () => {
    const { streaming, connection } = await openConversation();
    streaming.startTurn("/review the plan");
    const clientId = connection.sendMessage.mock.calls[0][5];
    const recorded: MessageView = {
      id: "recorded", client_id: clientId, position: 0, thread_id: "root-1", turn_id: "refused-turn", role: "user", origin: "user",
      content: "the plan", attachments: [], timestamp: "2026-10-04T20:25:00Z", turn_state: "failed",
      parts: [{ type: "text", text: "the plan" }], failure_message: "config error: unreadable agent config",
    };
    flushSync(() => {
      streaming.handleServerEvent({ type: "request_recorded", session_id: "conv-1", message: recorded }, "conv-1");
      streaming.handleServerEvent({ type: "error", code: "invalid_config", message: "config error: unreadable agent config" }, "conv-1");
    });
    const rows = Array.from(document.querySelectorAll('[aria-label="Your message"]'));
    expect(rows.map((row) => row.querySelector(".message-content")?.textContent?.trim())).toEqual(["the plan"]);
    expect(document.body.textContent).toContain("config error: unreadable agent config");
    expect(turnContextButtons()).toHaveLength(1);
  });

  it("reconciles a recorded request with the row a reopened view loaded, and takes its ended turn's account", async () => {
    const loaded: MessageView = {
      id: "recorded", thread_id: "root-1", turn_id: "sent-turn", position: 0, role: "user", origin: "user",
      content: "check the build", attachments: [], timestamp: "2026-10-04T20:25:00Z", turn_state: "pending", parts: [{ type: "text", text: "check the build" }],
    };
    vi.mocked(api.getConversation).mockResolvedValue(makeConversationDetail({
      root_thread_id: "root-1",
      messages: [{ ...loaded, role: "user", client_id: loaded.client_id ?? undefined, parts: [{ type: "text", text: loaded.content }] }],
    }));
    vi.mocked(api.listBranches).mockResolvedValue([]);
    const conversation = createConversationStore();
    await conversation.selectConversation("conv-1");
    const streaming = createStreamingStore({ conversationStore: conversation, connectionStore: { sendMessage: vi.fn() } });
    component = mount(MessageDisplay, { target: document.body, props: { store: conversation, streamingStore: streaming } });
    flushSync();

    // The client that sent it is another tab; this one only knows the row.
    const failedCall = { call_id: "call-1", tool: "shell", arguments: {}, result: "exit 1", status: "error", truncated: false } as ToolCallView;
    flushSync(() => streaming.handleServerEvent({ type: "request_recorded", session_id: "conv-1", message: { client_id: "the-sending-tab",
      ...loaded, turn_state: "failed", parts: [{ type: "text", text: loaded.content }, { type: "tool_call", call: failedCall }],
      failure_message: "provider error: upstream returned 500",
    } }, "conv-1"));
    const [row] = conversation.activeConversation!.messages;
    expect({ id: row!.id, turn_state: row!.turn_state, failure_message: row!.failure_message, calls: callsOf(row!.parts ?? []).map((c) => c.call_id) })
      .toEqual({ id: "recorded", turn_state: "failed", failure_message: "provider error: upstream returned 500", calls: ["call-1"] });
    expect(document.body.textContent).toContain("provider error: upstream returned 500");
  });

  it("keeps the view's live turn state while the recorded request's turn still runs", async () => {
    const { conversation, streaming, connection } = await openConversation();
    streaming.startTurn("my secret plan");
    const clientId = connection.sendMessage.mock.calls[0][5];
    const before = conversation.activeConversation!.messages[0]!.turn_state;
    flushSync(() => streaming.handleServerEvent({ type: "request_recorded", session_id: "conv-1", message: { client_id: clientId,
      id: "recorded", thread_id: "root-1", turn_id: "live-turn", position: 0, role: "user", origin: "user", content: "my [redacted] plan",
      attachments: [], timestamp: "2026-10-04T20:25:00Z", turn_state: "processing", parts: [{ type: "text", text: "my [redacted] plan" }],
    } }, "conv-1"));
    const [row] = conversation.activeConversation!.messages;
    expect({ id: row!.id, content: row!.content, turn_state: row!.turn_state })
      .toEqual({ id: "recorded", content: "my [redacted] plan", turn_state: before });
  });

  it("shows another client's recorded request beside a pending send, leaving the send alone", async () => {
    const { conversation, streaming } = await openConversation();
    streaming.startTurn("mine");
    flushSync(() => streaming.handleServerEvent({ type: "request_recorded", session_id: "conv-1", message: { client_id: "someone-else",
      id: "theirs", thread_id: "root-1", turn_id: "their-turn", position: 0, role: "user", origin: "user", content: "theirs",
      attachments: [], timestamp: "2026-10-04T20:25:00Z", turn_state: "failed", parts: [{ type: "text", text: "theirs" }],
    } }, "conv-1"));
    expect(conversation.activeConversation?.messages.map(({ content, turn_id }) => ({ content, turn_id })))
      .toEqual([{ content: "mine", turn_id: undefined }, { content: "theirs", turn_id: "their-turn" }]);
  });

  it.each([true, false])("settles a failed second request by its turn, leaving the first reply and another client's request (recorded first: %s)", async (recordedFirst) => {
    const { conversation, streaming, connection } = await openConversation();
    const states = () => conversation.activeConversation?.messages.map(({ role, content, turn_state }) => ({ role, content, turn_state }));
    // Each row the view adds is keyed by its time.
    vi.useFakeTimers({ toFake: ["Date"] });
    let minute = 20;
    const tick = () => vi.setSystemTime(new Date(`2026-10-04T20:${minute++}:00Z`));
    tick();
    flushSync(() => {
      streaming.startTurn("first");
      tick();
      streaming.handleServerEvent({
        type: "turn_started", turn_id: "turn-1", thread_id: "root-1",
        client_id: connection.sendMessage.mock.lastCall![5],
      }, "conv-1");
      streaming.handleServerEvent({ type: "token", content: "answer" }, "conv-1");
      streaming.handleServerEvent({ type: "turn_complete", turn_id: "turn-1" }, "conv-1");
    });
    flushSync(() => {
      tick();
      streaming.startTurn("second");
      // Another view's request, still running, joins as the gateway records it.
      streaming.handleServerEvent({ type: "message_appended", session_id: "conv-1", message: {
        id: "theirs", thread_id: "root-1", turn_id: "turn-3", role: "user", origin: "user", content: "theirs", position: 2,
        attachments: [], timestamp: "2026-10-04T20:26:00Z", turn_state: "processing", parts: [{ type: "text", text: "theirs" }],
      } }, "conv-1");
    });
    vi.useRealTimers();
    const sent = conversation.activeConversation!.messages.find((message) => message.content === "second")!;
    const recorded = () => streaming.handleServerEvent({ type: "request_recorded", session_id: "conv-1", message: { client_id: sent.client_id,
      id: "second-row", position: 1, thread_id: "root-1", turn_id: "turn-2", role: "user", origin: "user", content: "second",
      attachments: [], timestamp: "2026-10-04T20:27:00Z", turn_state: "failed", failure_message: "refused", parts: [{ type: "text", text: "second" }],
    } }, "conv-1");
    flushSync(() => {
      if (recordedFirst) recorded();
      streaming.handleServerEvent({ type: "turn_failed", turn_id: "turn-2", code: "agent_error", message: "refused" }, "conv-1");
      if (!recordedFirst) recorded();
    });
    expect(streaming.isStreaming).toBe(false);
    const firstShown = states()?.[0];
    expect(firstShown?.content).toBe("first");
    expect(states()).toEqual([
      firstShown,
      { role: "assistant", content: "answer", turn_state: "completed" },
      { role: "user", content: "second", turn_state: "failed" },
      { role: "user", content: "theirs", turn_state: "processing" },
    ]);
    // A later ending for another view's turn settles that turn's request alone.
    flushSync(() => streaming.handleServerEvent({
      type: "request_recorded", session_id: "conv-1", message: {
        id: "theirs", thread_id: "root-1", turn_id: "turn-3", role: "user", origin: "user", content: "theirs",
 position: 2,        timestamp: "2026-10-04T20:26:00Z", turn_state: "cancelled", parts: [{ type: "text", text: "theirs" }],
      },
    }, "conv-1"));
    expect(states()?.slice(1).map(({ turn_state }) => turn_state)).toEqual(["completed", "failed", "cancelled"]);
    expect(states()?.[0]).toEqual(firstShown);
  });

  it("shows a queued message as recorded once the hooks rewrite it, and how its failed turn ended", async () => {
    const { streaming } = await openConversation();
    const row: MessageView = {
      id: "recorded", thread_id: "root-1", turn_id: "queued-turn", position: 0, role: "user", origin: "user",
      content: "RAW queued request", attachments: [], timestamp: "2026-10-04T20:25:00Z", turn_state: "pending", parts: [{ type: "text", text: "RAW queued request" }],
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
        ...row, content: "CANONICAL queued request", parts: [{ type: "text", text: "CANONICAL queued request" }],
        turn_state: "failed", failure_message: "config error: unreadable agent config",
      } }, "conv-1");
    });
    expect(streaming.isStreaming).toBe(false);
    expect(shown()).toEqual(["CANONICAL queued request"]);
    expect(document.body.textContent).toContain("config error: unreadable agent config");
    expect(turnContextButtons()).toHaveLength(1);
  });

  it("drops a queued message an inbound hook vetoed, keeping the refusal notice", async () => {
    const { streaming } = await openConversation();
    const row: MessageView = {
      id: "vetoed", thread_id: "root-1", turn_id: "queued-turn", position: 0, role: "user", origin: "user",
      content: "the refused text", attachments: [], timestamp: "2026-10-04T20:25:00Z", turn_state: "pending", parts: [{ type: "text", text: "the refused text" }],
    };
    const notice: MessageView = {
      ...row, id: "notice", origin: "platform", content: "Your message was refused before it reached the agent.",
      parts: [{ type: "text", text: "Your message was refused before it reached the agent." }],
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
      id: "recorded", thread_id: "root-1", turn_id: "next-turn", position: 0, role: "user",
      origin: "user", content: queued.content, timestamp: queued.queued_at,
      turn_state: "pending", parts: [{ type: "text", text: queued.content }],
    };
    flushSync(() => streaming.handleServerEvent({
      type: "queued_message_sent", session_id: "conv-1", queued_id: queued.id, message: { ...message, client_id: clientId },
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
    const queued = [["root-1", "Follow up on main"], ["branch-1", "Follow up on branch"]].map(
      ([thread_id, content]) => ({ id: thread_id, thread_id, content, origin: "user" as const, queued_at: "2026-10-04T20:25:00Z" }),
    );
    vi.mocked(api.getThread).mockResolvedValue({
      id: "branch-1", session_id: "conv-1", agent_id: "gateway", state: "idle",
      queued,
      messages: [{ id: "ancestor", thread_id: "branch-1", role: "user", content: "Previous message", timestamp: "2026-10-04T20:24:00Z", turn_state: null, parts: [{ type: "text", text: "Previous message" }] }],
    });
    streaming.startTurn("First question");
    flushSync(() => {
      for (const input of queued) {
        streaming.handleServerEvent({ type: "message_queued", session_id: "conv-1", queued: input });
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
    vi.mocked(api.getConversation).mockResolvedValue(makeConversationDetail({ root_thread_id: "root-1", messages: [] }));
    vi.mocked(api.listBranches).mockResolvedValue([]);
    const conversation = createConversationStore();
    await conversation.selectConversation("conv-1");
    const sentFrames: Array<{ sessionId: string; frame: Record<string, unknown> }> = [];
    const connection = createConnectionStore({
      wsClientFactory: () => {
        let connectedId = "";
        const ws: WebSocketClient = {
          connect: vi.fn((id: string) => { connectedId = id; }),
          disconnect: vi.fn(),
          send: vi.fn((event) => {
            const frame = JSON.parse(JSON.stringify(event)) as Record<string, unknown>;
            if (frame.type === "send_message") {
              sentFrames.push({ sessionId: connectedId, frame });
            }
            return true;
          }),
          onEvent: vi.fn(),
          onStatusChange: vi.fn(),
          hasWaitingFrames: vi.fn(() => false),
          onWaitingOver: vi.fn(),
          onMissing: vi.fn(),
          takeBackMessages: vi.fn(),
        };
        return ws;
      },
    });
    const streaming = createStreamingStore({ conversationStore: conversation, connectionStore: connection });
    component = mount(MessageDisplay, { target: document.body, props: { store: conversation, streamingStore: streaming } });
    flushSync();

    expect(streaming.isStreaming).toBe(false);
    streaming.startTurn("follow up");
    expect(sentFrames).toEqual([
      {
        sessionId: "conv-1",
        frame: expect.objectContaining({
          type: "send_message",
          content: "follow up",
          client_id: expect.any(String),
          no_question_shown: true,
        }),
      },
    ]);
    expect(sentFrames[0].frame.answering_approval_id).toBeUndefined();
    const queued = { id: "queued-1", client_id: sentFrames[0].frame.client_id as string, content: "follow up", origin: "user" as const, attachments: [], thread_id: "root-1", queued_at: "2026-10-04T20:25:00Z" };
    flushSync(() => {
      streaming.handleServerEvent({ type: "message_queued", session_id: "conv-1", queued });
      streaming.handleServerEvent({ type: "message_queued", session_id: "conv-1", queued });
    });
    expect(conversation.activeConversation?.messages.filter((row) => row.content === "follow up")).toHaveLength(0);
    expect(document.querySelectorAll('[aria-label="Queued message"]')).toHaveLength(1);
    expect(document.body.textContent?.match(/follow up/g)).toHaveLength(1);
    expect(messageHeading(messageRows("Queued message")[0])).toBe("You held for the next turn");
    flushSync(() => streaming.handleServerEvent({ type: "token", content: "running reply" }, "conv-1"));
    expect(document.body.textContent).toContain("running reply");
  });
});

describe("recorded turn endings", () => {
  const timestamp = "2026-10-04T20:25:00Z";
  const request = {
    id: "recorded-request", position: 1, thread_id: "root-1", turn_id: "old-turn",
    role: "user", origin: "user", content: "Run the command",
    timestamp, turn_state: "awaiting_approval", parts: [{ type: "text", text: "Run the command" }],
  } satisfies MessageView;

  it("places a request missing at reload before the reply the view already received", async () => {
    const { conversation, streaming } = await openConversation([{
      id: "earlier-reply", role: "assistant", thread_id: "root-1", turn_id: "earlier-turn",
      content: "Earlier reply", timestamp: "2026-10-04T20:24:00Z", turn_state: "completed",
    }]);
    const clientId = "original-send";
    const recorded = { ...request, client_id: clientId, turn_state: "completed" } satisfies MessageView;

    flushSync(() => {
      streaming.handleServerEvent({
        type: "turn_started", turn_id: request.turn_id, thread_id: request.thread_id, client_id: clientId,
      }, "conv-1");
      streaming.handleServerEvent({ type: "token", content: "The command ran." }, "conv-1");
      streaming.handleServerEvent({ type: "turn_complete", turn_id: request.turn_id }, "conv-1");
    });
    const recover = () => streaming.handleServerEvent({
      type: "request_recorded", session_id: "conv-1", message: recorded,
    }, "conv-1");
    flushSync(recover);
    flushSync(recover);

    expect(conversation.activeConversation?.messages.map(({ content }) => content))
      .toEqual(["Earlier reply", request.content, "The command ran."]);
    expect(conversation.activeConversation?.messages[1]?.id).toBe(recorded.id);
  });

  it.each([false, true])("keeps the platform failure notice when adopting the request (already recorded: %s)", async (alreadyRecorded) => {
    const { conversation, streaming, connection } = await openConversation();
    streaming.startTurn(request.content);
    const clientId = connection.sendMessage.mock.calls[0][5];
    const recorded = { ...request, client_id: clientId, turn_state: "failed" } satisfies MessageView;
    const notice = {
      ...recorded, client_id: undefined, id: "failure-notice", position: 2, origin: "platform",
      content: "The provider could not complete this response.",
      parts: [{ type: "text", text: "The provider could not complete this response." }],
    } satisfies MessageView;
    const reconcile = () => streaming.handleServerEvent({
      type: "request_recorded", session_id: "conv-1", message: recorded,
    }, "conv-1");
    flushSync(() => {
      if (alreadyRecorded) reconcile();
      streaming.handleServerEvent({ type: "message_appended", session_id: "conv-1", message: notice }, "conv-1");
      reconcile();
    });

    expect(conversation.activeConversation?.messages.map(({ id }) => id)).toEqual([recorded.id, notice.id]);
    expect(document.querySelectorAll('[aria-label="Your message"]')).toHaveLength(1);
    expect(document.body.textContent).toContain(notice.content);
  });

  it("replaces a reopened view's live Stop state with the stored partial reply and tools", async () => {
    const { conversation, streaming } = await openConversation([{ ...request, role: "user" }]);
    const tool = {
      call_id: "shell-1", tool: "shell", arguments: { command: "echo ok" },
      result: null, status: "cancelled", duration_ms: null, truncated: false, total_bytes: null,
    } as const;
    flushSync(() => {
      streaming.handleServerEvent({
        type: "approval_required", approval_id: "approval-1", turn_id: "old-turn", agent_id: "gateway",
        subject: { kind: "unsandboxed" }, offered: ["once"], prompt: "Approve?",
        context: {}, timeout_policy: "interrupt",
      }, "conv-1");
      streaming.handleServerEvent({ type: "token", content: "Partial" }, "conv-1");
      streaming.handleServerEvent({ type: "tool_start", call_id: tool.call_id, tool: tool.tool, arguments: tool.arguments }, "conv-1");
      streaming.handleServerEvent({ type: "cancelled", turn_id: "old-turn" }, "conv-1");
    });
    expect(document.body.textContent).not.toContain("Stopped before a reply.");

    flushSync(() => {
      streaming.handleServerEvent({
        type: "request_recorded", session_id: "conv-1", message: { ...request, turn_state: "cancelled" },
      }, "conv-1");
      streaming.handleServerEvent({
        type: "message_appended", session_id: "conv-1", message: {
          ...request, id: "stored-reply", position: 2, role: "assistant", origin: "assistant", content: "Partial",
          timestamp: "2026-10-04T20:26:00Z", turn_state: "cancelled",
          parts: [{ type: "tool_call", call: tool }, { type: "text", text: "Partial" }],
        },
      }, "conv-1");
    });
    expect(conversation.activeConversation?.messages.map((row) => row.id)).toEqual(["recorded-request", "stored-reply"]);
    expect(callsOf(conversation.activeConversation?.messages[1]?.parts ?? [])[0]?.status).toBe("cancelled");
    expect(streaming.pendingApproval).toBeNull();
    expect(streaming.streamFor?.("conv-1").isStreaming).toBe(false);
    expect(streaming.streamedContent).toBe("");
    expect(streaming.activeToolCalls).toEqual([]);
    const [reply] = messageRows("Assistant message");
    expect(messageRows("Assistant message")).toHaveLength(1);
    expect(reply?.textContent).toContain("Partial");
    expect(reply?.textContent).toContain("Stopped before the reply was finished.");
    expect(document.body.textContent).not.toContain("Stopped before a reply.");
  });

  it("keeps a newer unacknowledged send separate from an older turn's ending", async () => {
    const { conversation, streaming, connection } = await openConversation();
    flushSync(() => {
      streaming.startTurn("New request");
      streaming.handleServerEvent({ type: "cancelled", turn_id: "old-turn" }, "conv-1");
      streaming.handleServerEvent({
        type: "request_recorded", session_id: "conv-1", message: { ...request, client_id: "previous-client", turn_state: "cancelled" },
      }, "conv-1");
    });
    expect(streaming.isStreaming).toBe(true);
    expect(conversation.activeConversation?.messages.find((row) => row.content === "New request")?.turn_state).toBe("pending");
    const clientId = connection.sendMessage.mock.calls[0][5];
    flushSync(() => {
      streaming.handleServerEvent({ type: "turn_started", client_id: clientId, turn_id: "new-turn", thread_id: "root-1" }, "conv-1");
      streaming.handleServerEvent({ type: "token", content: "New answer" }, "conv-1");
      streaming.handleServerEvent({ type: "turn_complete", turn_id: "new-turn" }, "conv-1");
      streaming.handleServerEvent({
        type: "request_recorded", session_id: "conv-1", message: { client_id: clientId,
          ...request, id: "new-request", position: 2, turn_id: "new-turn", content: "New request", turn_state: "completed",
        },
      }, "conv-1");
    });
    expect(streaming.isStreaming).toBe(false);
    expect(conversation.activeConversation?.messages.find((row) => row.content === "New request")?.turn_state).toBe("completed");
    expect(conversation.activeConversation?.messages.find((row) => row.content === "New answer")?.turn_state).toBe("completed");
  });

  it("clears the old stream after reconnect even when a later queued input failed", async () => {
    const { conversation, streaming, connection } = await openConversation();
    streaming.startTurn(request.content);
    const clientId = connection.sendMessage.mock.calls[0][5];
    streaming.handleServerEvent({ type: "turn_started", client_id: clientId, turn_id: "old-turn", thread_id: "root-1" }, "conv-1");
    streaming.handleServerEvent({ type: "token", content: "Partial" }, "conv-1");
    const recovered = makeConversationDetail({ root_thread_id: "root-1", messages: [
      { ...request, role: "user", turn_state: "completed", client_id: clientId },
      { ...request, id: "recorded-reply", role: "assistant", origin: "assistant", content: "Partial reply",
        parts: [{ type: "text", text: "Partial reply" }], turn_state: "completed" },
      { ...request, id: "next-request", turn_id: "next-turn", role: "user", content: "Queued input",
        parts: [{ type: "text", text: "Queued input" }], turn_state: "failed", failure_message: "Model not available" },
    ] });
    flushSync(() => {
      conversation.replaceActiveConversationIfCurrent?.(recovered);
      streaming.reconcileAfterReconnect(streaming.activeTurnGeneration, "conv-1", recovered.messages, []);
    });
    expect(streaming.streamedContent).toBe("");
    expect(streaming.streamFor?.("conv-1").isStreaming).toBe(false);
    expect(messageRows("Assistant message")).toHaveLength(1);
    expect(messageRows("Assistant message")[0]?.textContent).toContain("Partial reply");
    expect(document.body.textContent).toContain("Model not available");
  });
});
