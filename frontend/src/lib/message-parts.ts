// A message as it is drawn: its passages of text and its tool calls, in the
// order they happened.
//
// A running turn's parts are built from its frames as they arrive, and a
// recorded message carries the same parts from the gateway, so one drawing
// serves both and a reply looks the same while it runs and once it is read
// back. A call another call made is held by the call that made it, however
// deep: nested under it (`sub_calls`) in a running turn, and listed after
// it, naming it (`parent_call_id`), in a recorded message.

import type { ServerEvent, ToolCallView } from "./types";

import type { MessagePart as WirePart } from "./protocol/MessagePart";

type Passage = Extract<WirePart, { type: "text" | "reasoning" }>;
export type MessagePart = Exclude<WirePart, { type: "tool_call" }> | { type: "tool_call"; call: ToolCallView };

/** Skills, calls and reasoning share a fold, with an entry for each in arrival order. */
export type RunEntry = Exclude<MessagePart, { type: "text" | "board_post" }>;
export type DrawnPart =
  | Extract<WirePart, { type: "text" | "board_post" }>
  | { type: "tool_calls"; entries: RunEntry[] };

type ToolStart = Extract<ServerEvent, { type: "tool_start" }>;
type ToolProgress = Extract<ServerEvent, { type: "tool_progress" }>;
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
 * parent's id, at whatever depth that call is held; one whose parent is not
 * among the parts is not drawn. `now` is this page's clock as the frame is
 * read: a frame sent again says how long ago its call began.
 */
export function startCall(parts: readonly MessagePart[], start: ToolStart, now: number = Date.now()): MessagePart[] {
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
    started_at_ms: now - (start.began_ms_ago ?? 0),
  };
  if (!start.parent_call_id) return [...parts, { type: "tool_call", call }];
  return inLatestCall(parts, start.parent_call_id, (parent) =>
    ({ ...parent, sub_calls: [...(parent.sub_calls ?? []), call] }));
}

/** A running call said what it has done so far: its latest word stands. */
export function reportCall(parts: readonly MessagePart[], report: ToolProgress): MessagePart[] {
  return inLatestCall(parts, report.call_id, (call) =>
    call.status === null ? { ...call, progress: report.message } : call);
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

/**
 * The parts with the latest call of `callId` changed, wherever it is held:
 * among the parts, or under a call among them at any depth. The latest is
 * the last begun, so a call held by a later call is later than that call.
 */
function inLatestCall(
  parts: readonly MessagePart[],
  callId: string,
  change: (call: ToolCallView) => ToolCallView,
): MessagePart[] {
  for (let index = parts.length - 1; index >= 0; index--) {
    const part = parts[index];
    if (part.type !== "tool_call") continue;
    const changed = withLatestCall(part.call, callId, change);
    if (changed) return parts.map((other, at) => at === index ? { type: "tool_call", call: changed } : other);
  }
  return [...parts];
}

/** `call` with the latest call of `callId` it holds, or is, changed; null where it holds none. */
function withLatestCall(
  call: ToolCallView,
  callId: string,
  change: (call: ToolCallView) => ToolCallView,
): ToolCallView | null {
  const held = call.sub_calls ?? [];
  for (let index = held.length - 1; index >= 0; index--) {
    const changed = withLatestCall(held[index], callId, change);
    if (changed) return { ...call, sub_calls: held.map((other, at) => at === index ? changed : other) };
  }
  return call.call_id === callId ? change(call) : null;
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
    progress: undefined,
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
    if (part.type !== "board_post" && "text" in part && !/\S/.test(part.text)) continue;
    if (part.type === "text" || part.type === "board_post") {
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
 * Hang each call that names a parent under that parent, to any depth: a call
 * made by a call that was itself made by another hangs under its own parent,
 * which hangs under its own. A call id can recur within a turn, so a call
 * joins the latest call of its parent's id listed before it, else the first
 * listed after it. A call whose parent is not listed, or that could only
 * hang under a call it holds itself, is not drawn.
 */
export function nestCalls(calls: readonly ToolCallView[]): ToolCallView[] {
  const next = new Map<string, number>();
  const following: (number | undefined)[] = [];
  for (let index = calls.length - 1; index >= 0; index--) {
    const call = calls[index];
    if (call.parent_call_id) following[index] = next.get(call.parent_call_id);
    next.set(call.call_id, index);
  }
  const latest = new Map<string, number>();
  const children = new Map<number, number[]>();
  calls.forEach((call, index) => {
    if (call.parent_call_id) {
      const owner = latest.get(call.parent_call_id) ?? following[index];
      if (owner !== undefined) {
        const siblings = children.get(owner);
        if (siblings) siblings.push(index);
        else children.set(owner, [index]);
      }
    }
    latest.set(call.call_id, index);
  });
  // Each child has at most one parent. Starting only at roots leaves
  // orphans and cycles unreachable.
  const hung = (index: number): ToolCallView => {
    const nested = children.get(index);
    return nested
      ? { ...calls[index], sub_calls: [...(calls[index].sub_calls ?? []), ...nested.map(hung)] }
      : calls[index];
  };
  return calls.flatMap((call, index) => call.parent_call_id ? [] : [hung(index)]);
}
