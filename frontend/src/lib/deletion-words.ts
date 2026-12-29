// What the page tells a person about a deletion: before it, what goes with
// the thing, and after it, what the gateway says it left behind or took
// besides.

import { messagePreview } from "./message-preview";
import type { DeletedSchedule } from "./protocol/DeletedSchedule";
import type { KeptFolder } from "./protocol/KeptFolder";
import { listed } from "./utils/listed";

// A schedule's message can run to paragraphs; a sentence that names it by
// that message takes only its opening.
const NAME_LENGTH = 80;

/** A schedule named by the message it sends, short enough to sit in a sentence. */
export function scheduleName(message: string): string {
  const words = messagePreview(message);
  const shown = words.length > NAME_LENGTH ? `${words.slice(0, NAME_LENGTH - 1).trimEnd()}…` : words;
  return `“${shown}”`;
}

/** The part of a deletion's answer a person is told of once the thing is gone. */
export interface DeletionAnswer {
  folders_kept: KeptFolder[];
  schedules_deleted: DeletedSchedule[];
  changes_kept: string[];
}

/**
 * What deleting a session or a topic did that the person could not see
 * happen: each folder left on the disk, with the gateway's reason, the
 * schedules deleted with it, and each change of an agent's that stays because
 * it could not be put back. Empty where there is nothing to tell.
 */
export function deletionOutcome(deleted: "session" | "topic", answer: DeletionAnswer): string[] {
  const lines = answer.folders_kept.map(({ path, because }) => {
    const reason = because.trim().replace(/\.$/, "");
    return `The folder ${path} was kept, because ${reason}.`;
  });
  const schedules = answer.schedules_deleted.map((schedule) => scheduleName(schedule.message));
  if (schedules.length === 1) {
    lines.push(`The schedule ${schedules[0]} was deleted with the ${deleted}.`);
  } else if (schedules.length > 1) {
    lines.push(`The schedules ${listed(schedules)} were deleted with the ${deleted}.`);
  }
  return [...lines, ...answer.changes_kept];
}
