/**
 * Tests for the running turn as the stream store holds it: its output in
 * the order its frames arrived, and the same turn sent again from its start
 * to a view that attaches while it runs.
 */
import { describe, expect, it, vi } from "vitest";

import { createStreamingStore } from "../stores/streaming";
import type { MessagePart } from "../message-parts";
import type { MessageView, ServerEvent } from "../types";

const CONVERSATION = "conv-1";

function openStore() {
  const messages: MessageView[] = [];
  const conversationStore = {
    activeConversation: { id: CONVERSATION, messages },
    appendOptimisticUserMessage: vi.fn(),
    settleUnansweredRequest: vi.fn(),
    appendAssistantMessage: vi.fn((message: Omit<MessageView, "role">) => {
      messages.push({ role: "assistant", ...message });
    }),
  };
  const store = createStreamingStore({ conversationStore: conversationStore as never });
  const send = (...events: ServerEvent[]) => events.forEach((event) => store.handleServerEvent(event, CONVERSATION));
  const stream = () => store.streamFor!(CONVERSATION);
  return { store, send, stream, messages, conversationStore };
}

/** The parts as a reader would list them: passages, and calls by id and status. */
function listed(parts: readonly MessagePart[]): string[] {
  return parts.map((part) => "text" in part ? part.text : part.type === "skills_loaded" ? part.names.join(", ") : `${part.call.call_id}:${part.call.status ?? "running"}`);
}

const attached = (running_turn_id?: string): ServerEvent => ({
  type: "attached", channels: ["tools", "retry"], heartbeat_interval_ms: 5_000, silence_limit_ms: 15_000,
  ...(running_turn_id ? { running_turn_id } : {}),
});
const started = (turn_id: string): ServerEvent => ({ type: "turn_started", turn_id, thread_id: "root-1" });
const token = (content: string): ServerEvent => ({ type: "token", content });
const toolStart = (call_id: string): ServerEvent => ({ type: "tool_start", call_id, tool: "file_list", arguments: {} });
const toolEnd = (call_id: string): ServerEvent => ({
  type: "tool_end", call_id, tool: "file_list", result: "listed", status: "success", duration_ms: 2, truncated: false,
});

describe("a running turn's output", () => {
  it("replays the opening skills once and keeps them out of the answer text", () => {
    const { send, stream, messages } = openStore();
    const skills: ServerEvent = { type: "skills_loaded", turn_id: "one", names: ["research"] };
    send(attached(), started("one"), skills, { ...skills, turn_id: "other" });
    expect(listed(stream().parts)).toEqual(["research"]);
    send(attached("one"), { type: "turn_replay_started", turn_id: "one" },
      started("one"), skills, toolStart("read"), toolEnd("read"), token("Done"),
      { type: "turn_replay_ended", turn_id: "one" }, { type: "turn_complete", turn_id: "one" });
    expect(listed(messages[0].parts!)).toEqual(["research", "read:success", "Done"]);
    expect(messages[0].content).toBe("Done");
  });

  it("keeps opening skills on the unanswered request when the provider fails", () => {
    const { send, messages, conversationStore } = openStore();
    send(attached(), started("one"), { type: "skills_loaded", turn_id: "one", names: ["research"] },
      { type: "error", code: "agent_error", message: "Provider unavailable" });
    expect(messages).toEqual([]);
    expect(conversationStore.settleUnansweredRequest).toHaveBeenCalledWith(expect.objectContaining({
      turn_state: "failed", turn_id: "one", entries: [{ type: "skills_loaded", names: ["research"] }],
    }), CONVERSATION);
  });

  it("keeps overlapping searches paired when the first to start finishes first", () => {
    // A repeated provider id is replaced before dispatch. Follow those same
    // two ids through the live events, a fresh attachment and settlement.
    const live = openStore();
    const joined = openStore();
    const search = (call_id: string, query: string): ServerEvent =>
      ({ type: "tool_start", call_id, tool: "knowledge_search", arguments: { query } });
    const result = (call_id: string, text: string): ServerEvent =>
      ({ type: "tool_end", call_id, tool: "knowledge_search", result: text, status: "success", duration_ms: 1, truncated: false });
    const frames: ServerEvent[] = [
      started("one"), search("same", "a"), search("replacement", "b"),
      { type: "tool_start", call_id: "child", parent_call_id: "same", tool: "read", arguments: {} },
      { type: "tool_end", call_id: "child", parent_call_id: "same", tool: "read", result: "source a", status: "success", duration_ms: 1, truncated: false },
      { type: "tool_progress", call_id: "replacement", message: "Reading b" },
      result("same", "result a"),
    ];
    live.send(attached(), ...frames);
    joined.send(attached("one"), { type: "turn_replay_started", turn_id: "one" },
      ...frames, { type: "turn_replay_ended", turn_id: "one" });
    for (const view of [live, joined]) {
      expect(view.stream().activeToolCalls).toMatchObject([
        { arguments: { query: "a" }, result: "result a", sub_calls: [{ result: "source a" }] },
        { arguments: { query: "b" }, status: null, progress: "Reading b" },
      ]);
      view.send(result("replacement", "result b"), token("Done"), { type: "turn_complete", turn_id: "one" });
      expect(view.messages[0].parts).toMatchObject([
        { call: { arguments: { query: "a" }, result: "result a" } },
        { call: { arguments: { query: "b" }, result: "result b" } },
        { text: "Done" },
      ]);
    }
  });

  it("shows only the unfinished preview while the reply stays open after a result", () => {
    const live = openStore();
    const joined = openStore();
    const next: ServerEvent = { type: "tool_preparing", index: 5, tool: "file_list" };
    live.send(attached(), started("one"), { type: "tool_preparing", index: 3, tool: "file_list" }, next,
      { type: "tool_arguments", index: 5, content: "{", replace: false },
      { type: "tool_preparation_ended", index: 3 }, toolStart("first"));
    expect(live.stream().preparingTools).toMatchObject([{ index: 5, arguments: "{" }]);
    live.send(toolEnd("first"));
    joined.send(attached("one"), { type: "turn_replay_started", turn_id: "one" },
      started("one"), next, toolStart("first"), toolEnd("first"),
      { type: "tool_arguments", index: 5, content: "{", replace: true },
      { type: "turn_replay_ended", turn_id: "one" });
    for (const view of [live, joined]) {
      expect(listed(view.stream().parts)).toEqual(["first:success"]);
      expect(view.stream().preparingTools).toMatchObject([{ index: 5, arguments: "{" }]);
      view.send({ type: "tool_preparation_ended", index: 5 }, toolEnd("refused"));
      expect(view.stream().preparingTools).toEqual([]);
    }
  });

  it("replays provisional tool progress without recording a call or leaking it into another turn", () => {
    const { send, stream, messages } = openStore();
    const preparing = (index: number, tool: string): ServerEvent => ({ type: "tool_preparing", index, tool });
    const fragment = (index: number, content: string, replace = false): ServerEvent =>
      ({ type: "tool_arguments", index, content, replace });
    send(attached(), started("one"), preparing(0, "file_list"));
    expect(stream().preparingTools?.[0].tool).toBe("file_list");
    expect(stream().activeToolCalls).toEqual([]);
    send(attached("one"), { type: "turn_replay_started", turn_id: "one" },
      started("one"), preparing(1, "file_read"), fragment(1, '{"path":', true));
    expect(stream().preparingTools?.[0].tool).toBe("file_list");
    send({ type: "turn_replay_ended", turn_id: "one" });
    expect(stream().preparingTools?.[0].tool).toBe("file_read");
    send(preparing(2, "file_list"), fragment(1, '"a'), fragment(2, "{"),
      fragment(1, '{"path":"abc', true), fragment(2, '"path"'), fragment(1, '"}'));
    expect(stream().preparingTools).toEqual([
      { index: 1, tool: "file_read", arguments: '{"path":"abc"}', startedAt: expect.any(String) },
      { index: 2, tool: "file_list", arguments: '{"path"', startedAt: expect.any(String) },
    ]);
    send({ type: "tool_preparation_ended" }, fragment(1, "late"), toolStart("a"));
    expect(stream().preparingTools).toEqual([]);
    expect(listed(stream().parts)).toEqual(["a:running"]);
    send(toolEnd("a"), preparing(0, "file_write"),
      { type: "cancelled", turn_id: "one" }, started("two"));
    expect(stream().preparingTools).toEqual([]);
    expect(JSON.stringify(messages)).not.toContain("file_write");
  });

  it("dates what a replay says began by when it did, and keeps the dates it had", () => {
    vi.useFakeTimers({ now: Date.parse("2026-12-26T12:02:00Z") });
    try {
      const { send, stream } = openStore();
      send(attached("one"), { type: "turn_replay_started", turn_id: "one" },
        { type: "turn_started", turn_id: "one", thread_id: "root-1", began_ms_ago: 120_000 },
        { type: "context_compaction", active: true, began_ms_ago: 90_000 },
        { type: "context_compaction", active: false },
        { type: "tool_preparing", index: 0, tool: "file_read", began_ms_ago: 5_000 },
        { type: "turn_replay_ended", turn_id: "one" });
      expect(stream().turnStartedAt).toBe("2026-12-26T12:00:00.000Z");
      expect(stream().compactingSince).toBeNull();
      expect(stream().preparingTools?.[0].startedAt).toBe("2026-12-26T12:01:55.000Z");
      send({ type: "context_compaction", active: true, began_ms_ago: 30_000 });
      expect(stream().compactingSince).toBe("2026-12-26T12:01:30.000Z");

      // The same turn sent again to a window that has it is no new wait.
      vi.setSystemTime(Date.parse("2026-12-26T12:03:00Z"));
      send(attached("one"), { type: "turn_replay_started", turn_id: "one" },
        { type: "turn_started", turn_id: "one", thread_id: "root-1", began_ms_ago: 180_004 },
        { type: "turn_replay_ended", turn_id: "one" });
      expect(stream().turnStartedAt).toBe("2026-12-26T12:00:00.000Z");
      send({ type: "cancelled", turn_id: "one" },
        { type: "queue_drained", session_id: CONVERSATION, turn_id: "two", thread_id: "root-1", queued_ids: [] });
      expect(stream().turnStartedAt).toBe("2026-12-26T12:03:00.000Z");
    } finally {
      vi.useRealTimers();
    }
  });

  it("dates the turn by its recorded request in a window that is sent nothing of it", () => {
    const { send, stream, messages } = openStore();
    const recorded = (role: string, turn_id: string, timestamp: string, turn_state: MessageView["turn_state"]) =>
      messages.push({ role, turn_id, timestamp, turn_state, content: "", thread_id: "root-1" } as MessageView);
    recorded("user", "one", "2026-12-26T11:50:00Z", "completed");
    recorded("assistant", "one", "2026-12-26T11:51:00Z", "completed");
    expect(stream().turnStartedAt).toBeNull();
    recorded("user", "two", "2026-12-26T12:00:00Z", "processing");
    recorded("assistant", "two", "2026-12-26T12:01:00Z", "processing");
    expect(stream().turnStartedAt).toBe("2026-12-26T12:00:00Z");
    // What the gateway tells a window it follows the turn with comes first.
    send({ ...started("two"), began_ms_ago: 0 } as ServerEvent);
    expect(stream().turnStartedAt).not.toBe("2026-12-26T12:00:00Z");
  });

  it("keeps reasoning out of the answer through replay, more output and settlement", () => {
    const { send, stream, messages } = openStore();
    send(attached(), started("turn-1"), { type: "context_compaction", active: true });
    expect(stream().compactingSince).not.toBeNull();
    send({ type: "context_compaction", active: false }, { type: "reasoning", content: "Check" });
    expect(stream().compactingSince).toBeNull();
    expect(stream().parts).toEqual([{ type: "reasoning", text: "Check" }]);
    expect(stream().streamedContent).toBe("");
    send(attached("turn-1"), { type: "turn_replay_started", turn_id: "turn-1" },
      started("turn-1"), { type: "reasoning", content: "Checking" },
      { type: "turn_replay_ended", turn_id: "turn-1" },
      { type: "reasoning", content: " again." }, token("Yes."));
    expect(stream().streamedContent).toBe("Yes.");
    send({ type: "turn_complete", turn_id: "turn-1" });
    expect(messages[0]).toMatchObject({
      content: "Yes.",
      parts: [{ type: "reasoning", text: "Checking again." }, { type: "text", text: "Yes." }],
    });
  });

  it("is held in the order its frames arrived", () => {
    const { send, stream } = openStore();

    send(
      attached(), started("turn-1"),
      token("Looking "), token("first."), toolStart("a"), toolEnd("a"), toolStart("b"),
      token("Then the rest."), toolEnd("b"),
    );

    expect(listed(stream().parts)).toEqual(["Looking first.", "a:success", "b:success", "Then the rest."]);
    expect(stream().streamedContent).toBe("Looking first.Then the rest.");
    expect(stream().activeToolCalls.map((call) => call.call_id)).toEqual(["a", "b"]);
  });

  it("settles as a reply that carries the same parts", () => {
    const { send, stream, messages } = openStore();
    send(attached(), started("turn-1"), token("Before."), toolStart("a"), toolEnd("a"), token("After."));
    const drawn = listed(stream().parts);

    send({ type: "turn_complete", turn_id: "turn-1" });

    expect(stream().parts).toEqual([]);
    expect(messages).toHaveLength(1);
    expect(messages[0]).toMatchObject({ content: "Before.After.", turn_state: "completed", turn_id: "turn-1" });
    expect(listed(messages[0].parts ?? [])).toEqual(drawn);
  });
});

describe("a running turn sent again from its start", () => {
  it("catches up a view that attached while the turn ran, which then goes on receiving it", () => {
    const { send, stream } = openStore();

    send(
      attached("turn-1"),
      { type: "turn_replay_started", turn_id: "turn-1" },
      started("turn-1"), token("Looking first."), toolStart("a"), toolEnd("a"), toolStart("b"),
    );
    // Nothing is drawn of a replay until all of it is read.
    expect(stream().isStreaming).toBe(true);
    expect(stream().parts).toEqual([]);

    send({ type: "turn_replay_ended", turn_id: "turn-1" });
    expect(listed(stream().parts)).toEqual(["Looking first.", "a:success", "b:running"]);

    send(toolEnd("b"), token("Then "), token("the rest."));
    expect(listed(stream().parts)).toEqual(["Looking first.", "a:success", "b:success", "Then the rest."]);
  });

  it("keeps what a reconnecting view had drawn until the replay is whole, and draws each frame once", () => {
    const { send, stream } = openStore();
    send(attached(), started("turn-1"), token("Looking fir"));
    const generation = stream().activeTurnGeneration;

    // The socket dropped and a new one attached: the turn is sent again.
    send(
      attached("turn-1"),
      { type: "turn_replay_started", turn_id: "turn-1" },
      started("turn-1"), token("Looking first."), toolStart("a"),
    );
    expect(listed(stream().parts)).toEqual(["Looking fir"]);

    send({ type: "turn_replay_ended", turn_id: "turn-1" }, toolEnd("a"));

    expect(listed(stream().parts)).toEqual(["Looking first.", "a:success"]);
    expect(stream().isStreaming).toBe(true);
    expect(stream().activeTurnGeneration).toBe(generation);
  });

  it("draws a later turn's replay in place of the turn the view was following", () => {
    const { send, stream } = openStore();
    send(attached(), started("turn-1"), token("The first turn's text"));

    send(
      attached("turn-2"),
      { type: "turn_replay_started", turn_id: "turn-2" },
      started("turn-2"),
    );
    expect(stream().parts).toEqual([]);
    send(token("The second turn's."), { type: "turn_replay_ended", turn_id: "turn-2" });

    expect(listed(stream().parts)).toEqual(["The second turn's."]);
  });

  it("drops a replay its socket did not finish", () => {
    const { send, stream } = openStore();
    send(
      attached("turn-1"),
      { type: "turn_replay_started", turn_id: "turn-1" },
      started("turn-1"), token("Half of the rep"),
    );

    // That socket died; the next finds the turn still running.
    send(
      attached("turn-1"),
      { type: "turn_replay_started", turn_id: "turn-1" },
      started("turn-1"), token("Half of the replay, then all of it."),
      { type: "turn_replay_ended", turn_id: "turn-1" },
    );

    expect(listed(stream().parts)).toEqual(["Half of the replay, then all of it."]);
  });

  it("draws live output at once on a socket that replays nothing", () => {
    const { send, stream } = openStore();
    send(
      attached("turn-1"),
      { type: "turn_replay_started", turn_id: "turn-1" },
      started("turn-1"), token("Cut off"),
    );

    send(attached(), started("turn-2"), token("Live."));

    expect(listed(stream().parts)).toEqual(["Live."]);
  });

  it("settles a turn that ended inside its replay with all the replay carried", () => {
    const { send, stream, messages } = openStore();

    send(
      attached("turn-1"),
      { type: "turn_replay_started", turn_id: "turn-1" },
      started("turn-1"), token("All of it."), toolStart("a"), toolEnd("a"),
      { type: "error", code: "agent_error", message: "Model example: provider unavailable" },
    );

    expect(stream().isStreaming).toBe(false);
    expect(messages).toHaveLength(1);
    expect(messages[0]).toMatchObject({ content: "All of it.", turn_state: "failed" });
    expect(listed(messages[0].parts ?? [])).toEqual(["All of it.", "a:success"]);
    send({ type: "turn_replay_ended", turn_id: "turn-1" });
    expect(stream().parts).toEqual([]);
  });

  it("draws nothing of a replayed turn the record already shows ended", () => {
    const { store, send, stream } = openStore();
    send(attached(), started("turn-1"), token("Looking fir"));
    const generation = stream().activeTurnGeneration;
    send(
      attached("turn-1"),
      { type: "turn_replay_started", turn_id: "turn-1" },
      started("turn-1"), token("Looking first."),
    );

    // The record, read while the replay arrives, holds the turn's reply.
    store.reconcileAfterReconnect(generation, CONVERSATION, [{
      role: "assistant", turn_id: "turn-1", turn_state: "completed",
      content: "Looking first. Done.", timestamp: "2026-12-11T10:00:00Z",
    }], [], false);
    send(token(" Done."), { type: "turn_replay_ended", turn_id: "turn-1" });

    expect(stream().isStreaming).toBe(false);
    expect(stream().parts).toEqual([]);
  });

  it("adopts a new replayed turn instead of installing its output under a previous local turn", () => {
    const { store, send, stream, messages } = openStore();
    store.startTurn("First question");
    send(attached(), { type: "turn_started", turn_id: "turn-1", thread_id: "thread-1", client_id: "local-1" });
    send(token("Old turn."));

    // Socket dropped; turn-1 finished and another tab started turn-2 on thread-2.
    send(
      attached("turn-2"),
      { type: "turn_replay_started", turn_id: "turn-2" },
      { type: "turn_started", turn_id: "turn-2", thread_id: "thread-2", client_id: "other-tab-2" },
      token("New turn output."),
      { type: "turn_replay_ended", turn_id: "turn-2" },
    );

    expect(stream().isStreaming).toBe(true);
    expect(listed(stream().parts)).toEqual(["New turn output."]);

    send({ type: "turn_complete", turn_id: "turn-2" });
    expect(messages).toHaveLength(1);
    expect(messages[0]).toMatchObject({
      turn_id: "turn-2",
      thread_id: "thread-2",
      content: "New turn output.",
      turn_state: "completed",
    });
  });
});
