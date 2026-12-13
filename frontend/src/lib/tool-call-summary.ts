// One line for a run of tool calls: what was run and how often, what is
// running now, and what went wrong. The line stands in for the calls while
// they are folded away, so it names a failure itself and never leaves it to
// be found by opening the run.
//
// Tools are named as they are registered. Nothing here knows one tool from
// another: a tool that is new tomorrow is counted and named like any other.

import { childLeftIncomplete, displayedTool, toolCallOutcome } from "./tool-call-outcome";
import type { ToolCallView } from "./types";

export interface ToolRunSummary {
  /** Each tool the settled calls ran, in the order first run, with how often. */
  ran: { tool: string; count: number }[];
  /** How many calls have settled. */
  settled: number;
  /** The call running now, where one is. */
  running: ToolCallView | null;
  /** The tools of the calls that went wrong, one entry a call. */
  problems: string[];
  /** The settled calls' time added up, or null where none reported any. */
  durationMs: number | null;
}

/** The innermost active call, including a tool invoked by another tool. */
export function runningTool(calls: readonly ToolCallView[]): ToolCallView | null {
  const active = calls.findLast((call) => call.status == null);
  return active?.sub_calls?.length ? runningTool(active.sub_calls) ?? active : active ?? null;
}

export function summariseToolRun(calls: readonly ToolCallView[], live: boolean): ToolRunSummary {
  const ran = new Map<string, number>();
  const problems: string[] = [];
  const running = live ? runningTool(calls) : null;
  let settled = 0;
  let durationMs: number | null = null;
  for (const call of calls) {
    const tool = displayedTool(call);
    if (call.status == null) {
      // A recorded call with no status never settled; only a live one is running.
      if (!live) problems.push(tool);
      continue;
    }
    settled += 1;
    ran.set(tool, (ran.get(tool) ?? 0) + 1);
    if (toolCallOutcome(call).problem !== null || childLeftIncomplete(call)) problems.push(tool);
    if (call.duration_ms != null) durationMs = (durationMs ?? 0) + call.duration_ms;
  }
  return {
    ran: [...ran.entries()].map(([tool, count]) => ({ tool, count })),
    settled,
    running,
    problems,
    durationMs,
  };
}

/** "once", "twice", "5 times". */
export function timesWords(count: number): string {
  return count === 1 ? "once" : count === 2 ? "twice" : `${count} times`;
}

/** The summary as one sentence, for a label a screen reader speaks. */
export function toolRunWords(summary: ToolRunSummary): string {
  const parts: string[] = [];
  if (summary.ran.length > 0) {
    parts.push(`Ran ${summary.ran.map(({ tool, count }) => `${tool} ${timesWords(count)}`).join(", ")}`);
  }
  if (summary.running) parts.unshift(`Running ${displayedTool(summary.running)}`);
  if (summary.problems.length > 0) {
    parts.push(`${summary.problems.length} went wrong: ${[...new Set(summary.problems)].join(", ")}`);
  }
  return parts.join("; ");
}

/** A duration as the page writes it: 140ms, 3.2s, 2m 05s. */
export function durationWords(ms: number): string {
  if (ms < 1_000) return `${Math.round(ms)}ms`;
  if (ms < 60_000) return `${(ms / 1_000).toFixed(1)}s`;
  const minutes = Math.floor(ms / 60_000);
  const seconds = Math.floor((ms % 60_000) / 1_000);
  return `${minutes}m ${String(seconds).padStart(2, "0")}s`;
}
