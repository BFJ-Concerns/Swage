import type { SecurityCheck } from "./protocol/SecurityCheck";
import type { RelaxedCheck } from "./protocol/RelaxedCheck";

export const CHECK_LABELS: Record<SecurityCheck, string> = {
  sandbox: "Sandbox",
  approval_prompts: "Approval prompts",
  access_gate: "Access gate",
  session_preset: "Session preset",
  waits_for_yes: "What waits for your yes",
};
export function relaxedBy(entry: Pick<RelaxedCheck, "relaxed_by">): string {
  switch (entry.relaxed_by.kind) {
    case "install":
      return "relaxed by the install";
    case "topic":
      return "relaxed by this topic";
    case "agent":
      return `relaxed by agent ${entry.relaxed_by.agent_id}`;
  }
}
