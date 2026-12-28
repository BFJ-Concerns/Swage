import type { SessionOrigin } from "./protocol/SessionOrigin";
import type { SessionWorkflowWorker } from "./protocol/SessionWorkflowWorker";

/** What started a session, in the words the interface uses for it. */
export function originLabel(session: { origin: SessionOrigin }): string {
  switch (session.origin.kind) {
    case "schedule_run":
      return "Scheduled run";
    case "workflow_worker":
      return "Workflow worker";
    case "delegation":
      return "Delegated";
    case "memory_curation":
      return "Memory curation";
    case "direct":
      return "Conversation";
  }
}

/** What started a session and the agent it runs, said once where they are the same words. */
export function openedWords(session: { origin: SessionOrigin; agent_display_name: string }): string {
  const origin = originLabel(session);
  return origin === session.agent_display_name ? origin : `${origin} · ${session.agent_display_name}`;
}

/** The run a worker works for, by its name and what it was given. */
export function workedRun(worker: SessionWorkflowWorker): string {
  return worker.run_given ? `${worker.run_name}: ${worker.run_given}` : worker.run_name;
}

/**
 * A worker's session in a line of its own: what its run calls the work,
 * then the run, so that the workers of two runs of one workflow read apart.
 */
export function workerWords(worker: SessionWorkflowWorker): string {
  return `${worker.label ?? "Workflow worker"} · ${workedRun(worker)}`;
}
