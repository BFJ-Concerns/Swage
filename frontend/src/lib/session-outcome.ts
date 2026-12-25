import type { TurnState } from "./protocol/TurnState";

/** How the latest turn ended, where it ended without finishing; a newer turn supersedes it. */
export function sessionOutcomeLabel(state: TurnState | null | undefined): string | null {
  if (state === "failed") return "Last response failed";
  if (state === "interrupted") return "Interrupted";
  if (state === "cancelled") return "Stopped";
  return null;
}

/** Whether that ending is trouble to look into. A Stop is somebody's choice. */
export function sessionInTrouble(state: TurnState | null | undefined): boolean {
  return state === "failed" || state === "interrupted";
}
