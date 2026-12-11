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
    appendAssistantMessage: vi.fn((message: Omit<MessageView, "role">) => {
      messages.push({ role: "assistant", ...message });
    }),
  };
  const store = createStreamingStore({ conversationStore: conversationStore as never });
  const send = (...events: ServerEvent[]) => events.forEach((event) => store.handleServerEvent(event, CONVERSATION));
  const stream = () => store.streamFor!(CONVERSATION);
  return { store, send, stream, messages };
}

/** The parts as a reader would list them: passages, and calls by id and status. */
function listed(parts: readonly MessagePart[]): string[] {
  return parts.map((part) => part.type === "text" ? part.text : `${part.call.call_id}:${part.call.status ?? "running"}`);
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
