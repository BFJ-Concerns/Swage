import type { RecentSession } from "./protocol/RecentSession";

/** What started a session, in the words the interface uses for it. */
export function originLabel(session: RecentSession): string {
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
