// One line for a run of tool calls: what was run and how often, what is
// running now, what was stopped and what went wrong. The line stands in for
// the calls while they are folded away, so it names a failure itself and
// never leaves it to be found by opening the run. A call its turn's stop
// ended is said as stopped: somebody chose that, and nothing went wrong.
//
// Tools are named as they are registered.

import { childLeftIncomplete, childWasStopped, displayedTool, toolCallOutcome } from "./tool-call-outcome";
import type { ToolCallView } from "./types";

export interface ToolRunSummary {
  /** Each tool the settled calls ran, in the order first run, with how often. */
  ran: { tool: string; count: number }[];
  /** How many calls have settled. */
  settled: number;
  /** The latest call running now, where one is. */
  running: ToolCallView | null;
  /** All calls running now when more than one is active concurrently. */
  runningCalls?: ToolCallView[];
  /** The tools of the calls that went wrong, one entry a fault. */
  problems: string[];
  /** The run is one call, and the one fault is that call's own. */
  soleCallFailed: boolean;
  /** How many delegated agents somebody stopped. */
  stopped: number;
  /** The tools of the calls their turn's stop ended, one entry a stop. */
  stoppedCalls: string[];
  /** A stop that needs its own account, as when work is still ending. */
  stopDetails?: string[];
  /** Calls stopped before execution, including nested calls. */
  didNotRun: string[];
  /** The settled calls' time added up, or null where none reported any. */
  durationMs: number | null;
}

/** Count from the call's start, even in a view opened part-way through. */
export function countCallSeconds(start: number | undefined, show: (seconds: number) => void): () => void {
  const began = start ?? Date.now();
  const count = () => show(Math.max(0, Math.floor((Date.now() - began) / 1_000)));
  count();
  const timer = setInterval(count, 1_000);
  return () => clearInterval(timer);
}

/** The innermost active call, including a tool invoked by another tool. */
export function runningTool(calls: readonly ToolCallView[]): ToolCallView | null {
  const active = calls.findLast((call) => call.status == null);
  return active?.sub_calls?.length ? runningTool(active.sub_calls) ?? active : active ?? null;
}

/** Every active call in order, descending into any active nested call. */
export function runningTools(calls: readonly ToolCallView[]): ToolCallView[] {
  const active: ToolCallView[] = [];
  for (const call of calls) {
    if (call.status != null) continue;
    const nested = call.sub_calls?.length ? runningTools(call.sub_calls) : [];
    if (nested.length > 0) {
      active.push(...nested);
    } else {
      active.push(call);
    }
  }
  return active;
}

/** Distinct running tools in first-seen order, with how many of each are active. */
export function groupedRunningTools(calls: readonly ToolCallView[]): { tool: string; count: number }[] {
  const counts = new Map<string, number>();
  for (const call of calls) {
    const tool = displayedTool(call);
    counts.set(tool, (counts.get(tool) ?? 0) + 1);
  }
  return [...counts.entries()].map(([tool, count]) => ({ tool, count }));
}

/** All currently active calls from a summary, in order. */
export function activeRunningCalls(summary: ToolRunSummary): ToolCallView[] {
  return summary.runningCalls ?? (summary.running ? [summary.running] : []);
}

export function summariseToolRun(calls: readonly ToolCallView[], live: boolean): ToolRunSummary {
  const ran = new Map<string, number>();
  const problems: string[] = [];
  const didNotRun: string[] = [];
  const stoppedCalls: string[] = [];
  const stopDetails = new Set<string>();
  const runningCalls = live ? runningTools(calls) : [];
  const running = runningCalls.length > 0 ? runningCalls[runningCalls.length - 1] : null;
  let settled = 0;
  let stopped = 0;
  let faultsAtTop = 0;
  let durationMs: number | null = null;
  // Only top-level calls contribute to totals. Nested failures still
  // matter even when the enclosing tool returned successfully. `within`
  // says what has already been counted for a call around this one: a stop
  // ends a call and every call it had made, and a call that failed or never
  // settled leaves the calls it had made unsettled, so each is said once.
  function account(call: ToolCallView, topLevel: boolean, within: "stop" | "fault" | null): void {
    const tool = displayedTool(call);
    let inside = within;
    if (call.status == null) {
      if (!live) {
        if (within === null) {
          problems.push(tool);
          if (topLevel) faultsAtTop += 1;
        }
        inside = within ?? "fault";
      }
    } else {
      const outcome = toolCallOutcome(call);
      // Storage settles every unfinished descendant as interrupted.
      // That row describes the same cut-off as its enclosing call. A
      // child's own error, refusal or expiry still counts independently.
      if (call.status === "interrupted" && within !== null) {
        inside = within;
      } else if (outcome.stopped !== null) {
        if (tool === "administrator_command") {
          stopDetails.add(outcome.stopped);
        } else if (within !== "stop") {
          stoppedCalls.push(tool);
        }
        inside = "stop";
      } else if (outcome.didNotRun) {
        didNotRun.push(tool);
        inside = "fault";
      } else if (outcome.problem !== null || childLeftIncomplete(call)) {
        if (tool === "administrator_command" && outcome.problem) stopDetails.add(outcome.problem);
        problems.push(tool);
        if (topLevel) faultsAtTop += 1;
        inside = "fault";
      } else if (childWasStopped(call)) {
        stopped += 1;
        inside = "stop";
      }
      if (topLevel) {
        settled += 1;
        const startUnknown = tool === "administrator_command" && call.execution?.stage === "unknown";
        if (!outcome.didNotRun && outcome.stopped === null && !startUnknown) ran.set(tool, (ran.get(tool) ?? 0) + 1);
        if (call.duration_ms != null) durationMs = (durationMs ?? 0) + call.duration_ms;
      }
    }
    for (const child of call.sub_calls ?? []) account(child, false, inside);
  }
  for (const call of calls) account(call, true, null);
  return {
    ran: [...ran.entries()].map(([tool, count]) => ({ tool, count })),
    settled,
    running,
    runningCalls: runningCalls.length > 1 ? runningCalls : undefined,
    problems,
    soleCallFailed: calls.length === 1 && problems.length === 1 && faultsAtTop === 1,
    stopped,
    stoppedCalls,
    stopDetails: stopDetails.size ? [...stopDetails] : undefined,
    didNotRun,
    durationMs,
  };
}

/** "once", "twice", "5 times". */
export function timesWords(count: number): string {
  return count === 1 ? "once" : count === 2 ? "twice" : `${count} times`;
}

export function didNotRunWords(summary: ToolRunSummary): string {
  return `${summary.didNotRun.length} did not run: ${[...new Set(summary.didNotRun)].join(", ")}`;
}

export function stoppedWords(summary: ToolRunSummary): string {
  return summary.stopped === 1 ? "The agent was stopped" : `${summary.stopped} agents were stopped`;
}

/** The tools of the calls a stop ended, each named once. */
export function stoppedTools(summary: ToolRunSummary): string[] {
  return [...new Set(summary.stoppedCalls)];
}

/** The summary as one sentence, for a label a screen reader speaks. */
export function toolRunWords(summary: ToolRunSummary): string {
  const parts: string[] = [];
  if (summary.ran.length > 0) {
    parts.push(`Ran ${summary.ran.map(({ tool, count }) => `${tool} ${timesWords(count)}`).join(", ")}`);
  }
  const active = activeRunningCalls(summary);
  if (active.length === 1) {
    const { progress } = active[0];
    parts.unshift(`Running ${displayedTool(active[0])}${progress ? `: ${progress}` : ""}`);
  } else if (active.length > 1) {
    const grouped = groupedRunningTools(active)
      .map(({ tool, count }) => (count === 1 ? tool : `${count} ${tool}`))
      .join(", ");
    parts.unshift(`Running ${grouped}`);
  }
  if (summary.stoppedCalls.length > 0) parts.push(`Stopped ${stoppedTools(summary).join(", ")}`);
  if (summary.stopDetails) parts.push(...summary.stopDetails);
  if (summary.didNotRun.length) parts.push(didNotRunWords(summary));
  if (summary.stopped > 0) parts.push(stoppedWords(summary));
  if (summary.problems.length > 0) {
    parts.push(`${summary.problems.length} ${summary.problems.length === 1 ? "problem" : "problems"}: ${[...new Set(summary.problems)].join(", ")}`);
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
