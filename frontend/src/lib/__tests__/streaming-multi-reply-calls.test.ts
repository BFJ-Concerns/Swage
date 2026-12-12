import { afterEach, expect, it, vi } from "vitest";
import { createConversationStore } from "../stores/conversations";
import { createStreamingStore } from "../stores/streaming";
import { getConversation, listBranches } from "../api/conversations";
import type { ServerEvent } from "../types";
import { callsOf } from "../message-parts";

vi.mock("../api/conversations", () => ({ getConversation: vi.fn(), listBranches: vi.fn() }));
vi.mock("../api/turns", () => ({ fetchTurnContext: vi.fn() }));

afterEach(() => {
  vi.resetAllMocks();
});

const call = (call_id: string) => ({
  call_id, tool: "lookup", arguments: {}, result: "found", status: "success",
  duration_ms: 1, truncated: false, total_bytes: null, parent_call_id: null, summary: null,
});

const reply = (id: string, position: number, content: string, callId: string): ServerEvent => ({
  type: "message_appended", session_id: "conversation",
  message: {
    id, position, thread_id: "thread-1", turn_id: "turn-1", role: "assistant", origin: "assistant",
    content, timestamp: "2026-12-10T05:00:01Z", turn_state: "completed",
    parts: [{ type: "tool_call", call: call(callId) }, { type: "text", text: content }], step_failure_notices: [],
  } as never,
});

it.each(["records first", "records last"] as const)(
  "a running turn's calls show once across its two recorded replies when the gateway %s",
  async (order) => {
    vi.mocked(getConversation).mockResolvedValue({
      id: "conversation", agent_id: "gateway", agent_display_name: "Swage default",
      topic_id: "topic-1", root_thread_id: "thread-1",
      created_at: "2026-12-10T05:00:00Z", last_activity: "2026-12-10T05:00:00Z",
      messages: [],
    });
    vi.mocked(listBranches).mockResolvedValue([]);
    const conversations = createConversationStore();
    await conversations.selectConversation("conversation");
    const streaming = createStreamingStore({ conversationStore: conversations });
    const send = (event: ServerEvent) => streaming.handleServerEvent(event, "conversation");

    send({ type: "turn_started", turn_id: "turn-1", thread_id: "thread-1" });
    for (const id of ["first", "second"]) {
      send({ type: "tool_start", call_id: id, tool: "lookup", arguments: {} } as ServerEvent);
      send({
        type: "tool_end", call_id: id, tool: "lookup", result: "found", status: "success",
        duration_ms: 1, truncated: false,
      } as ServerEvent);
    }
    send({ type: "token", content: "first reply second reply" });
    const recorded = [reply("reply-1", 0, "first reply", "first"), reply("reply-2", 1, "second reply", "second")];
    if (order === "records first") recorded.forEach(send);
    send({ type: "turn_complete", turn_id: "turn-1" } as ServerEvent);
    if (order === "records last") recorded.forEach(send);

    const messages = conversations.activeConversation?.messages ?? [];
    expect(messages.map((message) => [message.content, callsOf(message.parts ?? []).map((c) => c.call_id)])).toEqual([
      ["first reply", ["first"]],
      ["second reply", ["second"]],
    ]);
  },
);

it("a reused call id settles the call it ends, live and as recorded", async () => {
  vi.mocked(getConversation).mockResolvedValue({
    id: "conversation", agent_id: "gateway", agent_display_name: "Swage default",
    topic_id: "topic-1", root_thread_id: "thread-1",
    created_at: "2026-12-10T05:00:00Z", last_activity: "2026-12-10T05:00:00Z",
    messages: [],
  });
  vi.mocked(listBranches).mockResolvedValue([]);
  const conversations = createConversationStore();
  await conversations.selectConversation("conversation");
  const streaming = createStreamingStore({ conversationStore: conversations });
  const send = (event: ServerEvent) => streaming.handleServerEvent(event, "conversation");

  send({ type: "turn_started", turn_id: "turn-1", thread_id: "thread-1" });
  for (const output of ["call-1", "call-2"]) {
    send({ type: "tool_start", call_id: "reused", tool: "shell", arguments: { output } } as ServerEvent);
    send({
      type: "tool_end", call_id: "reused", tool: "shell", result: output, status: "success",
      duration_ms: 1, truncated: false,
    } as ServerEvent);
  }
  expect(streaming.activeToolCalls.map((call) => [call.arguments, call.result])).toEqual([
    [{ output: "call-1" }, "call-1"],
    [{ output: "call-2" }, "call-2"],
  ]);
});

it("a reused call id that a gate settles without a start leaves the earlier call as it ended", async () => {
  vi.mocked(getConversation).mockResolvedValue({
    id: "conversation", agent_id: "gateway", agent_display_name: "Swage default",
    topic_id: "topic-1", root_thread_id: "thread-1",
    created_at: "2026-12-10T05:00:00Z", last_activity: "2026-12-10T05:00:00Z",
    messages: [],
  });
  vi.mocked(listBranches).mockResolvedValue([]);
  const conversations = createConversationStore();
  await conversations.selectConversation("conversation");
  const streaming = createStreamingStore({ conversationStore: conversations });
  const send = (event: ServerEvent) => streaming.handleServerEvent(event, "conversation");

  send({ type: "turn_started", turn_id: "turn-1", thread_id: "thread-1" });
  send({ type: "tool_start", call_id: "reused", tool: "shell", arguments: { output: "call-1" } } as ServerEvent);
  send({
    type: "tool_end", call_id: "reused", tool: "shell", result: "call-1", status: "success",
    duration_ms: 1, truncated: false,
  } as ServerEvent);
  // A pre-tool hook blocks the second call: its end arrives with no start.
  send({
    type: "tool_end", call_id: "reused", tool: "shell", result: "blocked by a hook", status: "error",
    duration_ms: 0, truncated: false,
  } as ServerEvent);

  expect(streaming.activeToolCalls.map((call) => [call.arguments, call.result, call.status])).toEqual([
    [{ output: "call-1" }, "call-1", "success"],
    [null, "blocked by a hook", "error"],
  ]);
});
