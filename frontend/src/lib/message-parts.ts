// A message as it is drawn: its passages of text and its tool calls, in the
// order they happened.
//
// A running turn's parts are built from its frames as they arrive, and a
// recorded message carries the same parts from the gateway, so one drawing
// serves both and a reply looks the same while it runs and once it is read
// back. A call another call made is held by the call that made it: nested
// under it (`sub_calls`) in a running turn, and listed after it, naming it
// (`parent_call_id`), in a recorded message.

import type { ServerEvent, ToolCallView } from "./types";

import type { MessagePart as WirePart } from "./protocol/MessagePart";

type Passage = Extract<WirePart, { text: string }>;
export type MessagePart = Exclude<WirePart, { type: "tool_call" }> | { type: "tool_call"; call: ToolCallView };

/** Skills, calls and reasoning share a fold, with an entry for each in arrival order. */
export type RunEntry = Exclude<MessagePart, { type: "text" }>;
export type DrawnPart =
  | Extract<Passage, { type: "text" }>
  | { type: "tool_calls"; entries: RunEntry[] };

type ToolStart = Extract<ServerEvent, { type: "tool_start" }>;
type ToolEnd = Extract<ServerEvent, { type: "tool_end" }>;

/** Skills can be in context before the agent produces any output. */
export function hasReplyOutput(parts: readonly MessagePart[]): boolean {
  return parts.some((part) => part.type !== "skills_loaded");
}

/** The parts' whole text. */
export function textOf(parts: readonly MessagePart[]): string {
  let text = "";
  for (const part of parts) if (part.type === "text") text += part.text;
  return text;
}

/** The calls the parts list, in order. */
export function callsOf(parts: readonly MessagePart[]): ToolCallView[] {
  return parts.flatMap((part) => part.type === "tool_call" ? [part.call] : []);
}

/** The parts of a message whose text came before the calls it carries. */
export function textThenCalls(text: string, calls: readonly ToolCallView[]): MessagePart[] {
  return [
    ...(text ? [{ type: "text" as const, text }] : []),
    ...calls.map((call) => ({ type: "tool_call" as const, call })),
  ];
}

/** The parts with each listed call replaced by what `change` makes of it. */
export function withCalls(
  parts: readonly MessagePart[],
  change: (call: ToolCallView) => ToolCallView,
): MessagePart[] {
  return parts.map((part) => part.type === "tool_call" ? { type: "tool_call", call: change(part.call) } : part);
}

/** Join adjacent fragments of the same kind without mixing reasoning into the answer. */
export function appendText(
  parts: readonly MessagePart[], text: string, type: Passage["type"] = "text",
): MessagePart[] {
  if (!text) return [...parts];
  const last = parts.at(-1);
  if (last?.type === type) return [...parts.slice(0, -1), { type, text: last.text + text }];
  return [...parts, { type, text }];
}

/**
 * A call has begun. A call another call made joins the latest call of its
 * parent's id; one whose parent is not among the parts is not drawn.
 */
export function startCall(parts: readonly MessagePart[], start: ToolStart): MessagePart[] {
  const call: ToolCallView = {
    call_id: start.call_id,
    tool: start.tool,
    arguments: start.arguments,
    result: null,
    status: null,
    duration_ms: null,
    truncated: false,
    total_bytes: null,
    parent_call_id: start.parent_call_id ?? null,
    summary: start.summary ?? null,
  };
  if (!start.parent_call_id) return [...parts, { type: "tool_call", call }];
  return inLatestCall(parts, start.parent_call_id, (parent) =>
    ({ ...parent, sub_calls: [...(parent.sub_calls ?? []), call] }));
}

/** A call has ended: the latest call of its id still running is settled. */
export function endCall(parts: readonly MessagePart[], end: ToolEnd): MessagePart[] {
  if (end.parent_call_id) {
    return inLatestCall(parts, end.parent_call_id, (parent) =>
      ({ ...parent, sub_calls: settled(parent.sub_calls ?? [], end) }));
  }
  const calls = callsOf(parts);
  const after = settled(calls, end);
  let listed = 0;
  const changed: MessagePart[] = parts.map((part) =>
    part.type === "tool_call" ? { type: "tool_call", call: after[listed++] } : part);
  // A call that ended with no start is a call of its own, where it ended.
  return [...changed, ...after.slice(calls.length).map((call) => ({ type: "tool_call" as const, call }))];
}

function inLatestCall(
  parts: readonly MessagePart[],
  callId: string,
  change: (call: ToolCallView) => ToolCallView,
): MessagePart[] {
  const latest = parts.findLastIndex((part) => part.type === "tool_call" && part.call.call_id === callId);
  return parts.map((part, index) =>
    index === latest && part.type === "tool_call" ? { type: "tool_call", call: change(part.call) } : part);
}

function settled(calls: ToolCallView[], end: ToolEnd): ToolCallView[] {
  const ending = {
    call_id: end.call_id,
    tool: end.tool,
    result: end.result,
    status: end.status,
    execution: end.execution,
    admitted_as: end.admitted_as,
    duration_ms: end.duration_ms,
    truncated: end.truncated,
    total_bytes: end.total_bytes ?? null,
    parent_call_id: end.parent_call_id ?? null,
  };
  // A call id can recur within a turn: the end settles the latest call of
  // its id still running.
  const running = calls.findLastIndex((call) => call.call_id === end.call_id && call.status === null);
  if (running >= 0) {
    return calls.map((call, index) => index === running ? { ...call, ...ending } : call);
  }
  // A call a gate settled — a hook that blocked it, an approval denied —
  // ends with no start, and is a call of its own beside any settled call
  // of its id.
  return [...calls, { arguments: null, ...ending }];
}

/** Only visible answer text separates runs of reasoning and tool calls. */
export function drawingOf(parts: readonly MessagePart[]): DrawnPart[] {
  const drawn: DrawnPart[] = [];
  let run: RunEntry[] = [];
  const endRun = () => {
    if (run.length > 0) drawn.push(drawnRun(run));
    run = [];
  };
  for (const part of parts) {
    if ("text" in part && !/\S/.test(part.text)) continue;
    if (part.type === "text") {
      endRun();
      drawn.push(part);
    } else {
      run.push(part);
    }
  }
  endRun();
  return drawn;
}

// Reuse unchanged runs so each new fragment redraws only the end of a reply.
const drawnRuns = new WeakMap<RunEntry, { run: RunEntry[]; drawn: DrawnPart }>();

function drawnRun(run: RunEntry[]): DrawnPart {
  const kept = drawnRuns.get(run[0]);
  if (kept && kept.run.length === run.length && kept.run.every((part, index) => part === run[index])) {
    return kept.drawn;
  }
  // Recorded calls can list their children separately. Keep the top-level
  // calls in place among the reasoning as we fold the children into them.
  const calls = nestCalls(callsOf(run));
  let index = 0;
  const entries: RunEntry[] = [];
  for (const entry of run) {
    if (entry.type !== "tool_call") entries.push(entry);
    else if (!entry.call.parent_call_id) entries.push({ type: "tool_call", call: calls[index++] });
  }
  const drawn: DrawnPart = { type: "tool_calls", entries };
  drawnRuns.set(run[0], { run, drawn });
  return drawn;
}

/**
 * The drawing, ending on a passage: an empty one is added where it ends on
 * calls or holds nothing, for what is drawn after everything else in a reply
 * (how its turn ended, the cursor of one still running).
 */
export function endingOnPassage(drawn: DrawnPart[]): DrawnPart[] {
  return drawn.at(-1)?.type === "text" ? drawn : [...drawn, { type: "text", text: "" }];
}

/**
 * Hang each call that names a parent under that parent. A call id can recur
 * within a turn, so a call joins the latest call of its parent's id listed
 * before it, else the first listed after it.
 */
export function nestCalls(calls: readonly ToolCallView[]): ToolCallView[] {
  const enclosing = (index: number): number => {
    const parent = calls[index].parent_call_id;
    let before = -1;
    for (let other = index - 1; other >= 0; other--) {
      if (!calls[other].parent_call_id && calls[other].call_id === parent) { before = other; break; }
    }
    return before >= 0 ? before : calls.findIndex((call, other) =>
      other > index && !call.parent_call_id && call.call_id === parent);
  };
  const made = new Map<number, ToolCallView[]>();
  calls.forEach((call, index) => {
    if (!call.parent_call_id) return;
    const owner = enclosing(index);
    if (owner >= 0) made.set(owner, [...(made.get(owner) ?? []), call]);
  });
  return calls.flatMap((call, index) => {
    if (call.parent_call_id) return [];
    const nested = made.get(index);
    return [nested ? { ...call, sub_calls: [...(call.sub_calls ?? []), ...nested] } : call];
  });
}
