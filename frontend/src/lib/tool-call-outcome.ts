// How a tool call ended, in the words the page says it in. One reading, so a
// call's own line and the line that sums up a run of calls agree.

import type { ToolCallView } from "./types";

export interface ToolCallOutcome {
  /** The call was stopped before it ran: refused, denied, expired or blocked. */
  didNotRun: boolean;
  /** What went wrong, or null where nothing did. */
  problem: string | null;
  /**
   * How far the call had got when its turn was stopped, or null where no
   * stop ended it. A stop is somebody's choice, so it is never a problem.
   */
  stopped: string | null;
  /** The call was cancelled or interrupted, so its result is the account of how it ended. */
  cutShort: boolean;
}

/** The tool a call ran as: the one it was admitted as where a hook rewrote it. */
export function displayedTool(call: ToolCallView): string {
  return call.admitted_as?.tool ?? call.tool;
}

export function toolCallOutcome(call: ToolCallView): ToolCallOutcome {
  const execution = call.execution;
  const didNotRun = execution
    ? execution.completion === "not_run"
    : ["approved", "blocked", "expired", "refused", "rejected", "waiting"].includes(call.status ?? "");
  const cutShort = call.status === "cancelled" || call.status === "interrupted" || execution?.outcome === "cancelled";
  return { didNotRun, cutShort, problem: problemOf(call, didNotRun), stopped: stopOf(call, didNotRun) };
}

/**
 * Whether the call ended because its turn was stopped. A turn that was cut
 * off with nobody choosing to stop it leaves its call interrupted, and a
 * question nobody answered says so itself.
 */
function stoppedWithItsTurn(call: ToolCallView): boolean {
  if (call.status === "interrupted" || call.status === "expired" || call.status === "rejected") return false;
  return call.status === "cancelled" || call.execution?.outcome === "cancelled";
}

function stopOf(call: ToolCallView, didNotRun: boolean): string | null {
  // A stopped agent is said in its own words beside the call.
  if (childWasStopped(call) || !stoppedWithItsTurn(call)) return null;
  if (didNotRun) return "Stopped before it ran.";
  if (displayedTool(call) === "administrator_command") {
    switch (termination(call)) {
      case "ended": return "The administrator command ended.";
      case "ending": return "The administrator command was still ending when Swage replied.";
      default: return "Stop requested. The administrator command may still be running.";
    }
  }
  return "Stopped part-way. It may not have finished.";
}

function termination(call: ToolCallView): unknown {
  let result: unknown = call.result;
  if (typeof result === "string") {
    try {
      result = JSON.parse(result);
    } catch {
      return null;
    }
  }
  return result && typeof result === "object" && "termination" in result ? result.termination : null;
}

function problemOf(call: ToolCallView, didNotRun: boolean): string | null {
  const execution = call.execution;
  // A Stop is somebody's choice, and is said beside the call instead.
  if (childWasStopped(call) || stoppedWithItsTurn(call)) return null;
  if (call.status === "approved" && didNotRun) return null;
  if (call.status === "expired" && didNotRun) return "Approval expired. The call did not run.";
  if (call.status === "rejected" && didNotRun) return "Approval denied. The call did not run.";
  if (call.status === "waiting" && didNotRun) return "Left with you to answer. The call did not run.";
  if (didNotRun) {
    if (call.status === "interrupted") return "Interrupted before the call ran.";
    if (execution?.outcome === "refused" || call.status === "blocked" || call.status === "refused") {
      return "Call refused. It did not run.";
    }
    return "The call did not run.";
  }
  if (execution?.outcome === "rejected" && execution.completion === "confirmed") {
    return "The call ran and its result was rejected.";
  }
  if (call.status === "interrupted") return "Call interrupted. Completion unconfirmed.";
  if (execution?.completion === "unknown") return "Call completion unconfirmed.";
  return call.status === "error" ? "Call failed." : null;
}

/** A delegated child somebody stopped before it answered. */
export function childWasStopped(call: ToolCallView): boolean {
  return displayedTool(call) === "delegate" && call.result !== null && typeof call.result === "object" &&
    "stopped" in call.result && call.result.stopped === true;
}

/** A delegated child that answered, but not in full. */
export function childLeftIncomplete(call: ToolCallView): boolean {
  return displayedTool(call) === "delegate" && call.status === "success" &&
    call.result !== null && typeof call.result === "object" &&
    "incomplete_reason" in call.result && typeof call.result.incomplete_reason === "string";
}
