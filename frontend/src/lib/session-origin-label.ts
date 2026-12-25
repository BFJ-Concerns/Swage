import type { SessionOrigin } from "./protocol/SessionOrigin";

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
