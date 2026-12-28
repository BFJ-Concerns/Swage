// HTTP API client for turn-level records: the assembled-context report.
//
// A turn's context report is the stored account of how its context was
// built — which elements contributed, at what token cost, with what
// compaction and warnings. The gateway records it at assembly time; this
// client only ever reads it back.

export function setBaseUrl(url: string): void {
  generated.setClientBaseUrl(url);
}

import type { AssemblyReport } from "../protocol/AssemblyReport";
import type { TurnChange } from "../protocol/TurnChange";
import type { TurnIsolationView } from "../protocol/TurnIsolationView";
import * as generated from "../protocol/client";
import { ApiError } from "./error";
import type { TurnCostFigures } from "../model-call-words";

export type TurnContextReport = AssemblyReport;

/** A turn's recorded context report, and whether the turn is still running. */
export interface TurnContextRecord extends TurnCostFigures {
  report: TurnContextReport;
  // The turn has not ended, so its record is still being written.
  running: boolean;
  // Whether its commands ran sandboxed; null until its tools were set up.
  isolation: TurnIsolationView | null;
  // What plugins and saved workflows changed, in the order they changed it.
  changes?: TurnChange[];
}

/**
 * Fetch the assembled-context report recorded for a turn.
 *
 * Returns null when no report was recorded — older turns and turns that
 * failed before assembly have none, and the inspector renders that state
 * rather than treating it as an error.
 */
export async function fetchTurnContext(
  turnId: string,
): Promise<TurnContextRecord | null> {
  try {
    const context = await generated.getTurnContext(turnId);
    return {
      report: context.report,
      running: context.running,
      isolation: context.execution_isolation ?? null,
      costMicrocents: context.cost_microcents ?? null,
      knownCostMicrocents: context.known_cost_microcents ?? null,
      costPending: context.cost_pending,
      changes: context.changes ?? [],
    };
  } catch (error) {
    if (error instanceof ApiError && error.status === 404) {
      return null;
    }
    throw error;
  }
}
