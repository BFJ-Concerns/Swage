import type { OperatorSessionSummary } from "./protocol/OperatorSessionSummary";
import type { OperatorWorkflowRunSummary } from "./protocol/OperatorWorkflowRunSummary";

/** A run or a session at work, with the work it set going that is still running. */
export type RunningWork = (
  | { kind: "run"; run: OperatorWorkflowRunSummary }
  | { kind: "session"; session: OperatorSessionSummary }
) & { within: RunningWork[] };

/**
 * What is running, as a tree: a workflow's workers and the runs it started
 * are within the run, and a session another delegated to is within that
 * session. Runs come first, in the order given.
 */
export function runningWork(
  sessions: readonly OperatorSessionSummary[],
  runs: readonly OperatorWorkflowRunSummary[],
): RunningWork[] {
  const runItems = new Map(
    runs.map((run) => [run.id, { kind: "run" as const, run, within: [] as RunningWork[] }]),
  );
  const sessionItems = new Map(
    sessions.map((session) => [session.id, { kind: "session" as const, session, within: [] as RunningWork[] }]),
  );
  const outermost: RunningWork[] = [];
  for (const item of runItems.values()) {
    (runItems.get(item.run.parent_run_id ?? "")?.within ?? outermost).push(item);
  }
  // A worker's parent is the conversation that started the run, not the run.
  const holderOf = ({ workflow_worker: worker, parent_session_id: parent }: OperatorSessionSummary) =>
    worker ? runItems.get(worker.run_id) : sessionItems.get(parent ?? "");
  /** Whether a session's own line of parents leads back to it, as one that asked to be woken later is its own parent. */
  const leadsBack = (session: OperatorSessionSummary): boolean => {
    const passed = new Set<string>();
    let holder = holderOf(session);
    while (holder?.kind === "session" && !passed.has(holder.session.id)) {
      if (holder.session.id === session.id) return true;
      passed.add(holder.session.id);
      holder = holderOf(holder.session);
    }
    return false;
  };
  for (const item of sessionItems.values()) {
    ((leadsBack(item.session) ? undefined : holderOf(item.session))?.within ?? outermost).push(item);
  }
  return outermost;
}
