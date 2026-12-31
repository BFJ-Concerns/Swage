import type { SecurityCheck } from "./protocol/SecurityCheck";
import type { RelaxedCheck } from "./protocol/RelaxedCheck";
import type { TopicResponse } from "./protocol/TopicResponse";

export const CHECK_LABELS: Record<SecurityCheck, string> = {
  sandbox: "Sandbox",
  approval_prompts: "Approval prompts",
  access_gate: "Access gate",
  session_preset: "How agents run",
  waits_for_yes: "Actions that always ask",
  local_sockets: "Local sockets",
  command_environment: "Command environment",
};
export function relaxedBy(entry: Pick<RelaxedCheck, "relaxed_by">): string {
  switch (entry.relaxed_by.kind) {
    case "install":
      return "relaxed by this installation";
    case "topic":
      return "relaxed by this topic";
    case "agent":
      return `relaxed by agent ${entry.relaxed_by.agent_id}`;
  }
}

/** What the install's page says of one topic's own checks. */
export interface TopicOwnChecks {
  id: string;
  name: string;
  slug: string;
  /** The checks the topic's own settings relax, whatever the install does. */
  relaxed: SecurityCheck[];
  /** Why the topic's checks could not be read, where they could not. */
  unread: string | null;
}

/**
 * The topics, the general scope among them, that relax a check of their own
 * or whose checks could not be read: what "in force for the install" leaves
 * unsaid. A check a topic only inherits relaxed from the install is the
 * install's, and is listed there.
 */
export function topicsWithOwnChecks(
  topics: Pick<TopicResponse, "id" | "name" | "slug" | "security" | "security_error">[],
): TopicOwnChecks[] {
  return topics.flatMap(({ id, name, slug, security, security_error }) => {
    const relaxed = (security?.relaxed ?? [])
      .filter((entry) => entry.relaxed_by.kind === "topic")
      .map((entry) => entry.check);
    const unread = security ? null : security_error ?? null;
    return relaxed.length > 0 || unread ? [{ id, name, slug, relaxed, unread }] : [];
  });
}
