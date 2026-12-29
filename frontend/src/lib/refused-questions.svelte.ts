// The questions a conversation's calls met that were refused, or ran out, and
// that the person can still allow. They are read once a call that did not get
// what it asked for is drawn, and read again as another is or one is allowed.

import { listPendingQuestions } from "./protocol/client";
import type { ApprovalSummary } from "./protocol/ApprovalSummary";
import type { ToolCallView } from "./types";

export const REFUSED_QUESTIONS_CONTEXT = Symbol("refused-questions");

/** One value for two objects that differ only in the order of their keys. */
function canonical(value: unknown): string {
  return JSON.stringify(value, (_key, part: unknown) =>
    part !== null && typeof part === "object" && !Array.isArray(part)
      ? Object.fromEntries(Object.entries(part).sort(([a], [b]) => (a < b ? -1 : 1)))
      : part) ?? "";
}

function sameCall(question: ApprovalSummary, tool: string, args: unknown): boolean {
  return question.tool_name === tool && canonical(question.tool_arguments) === canonical(args);
}

export class RefusedQuestions {
  #questions = $state<ApprovalSummary[]>([]);
  #session: () => string | null;
  #readFor: string | null = null;
  #due = false;
  #reading = 0;

  constructor(session: () => string | null) {
    this.#session = session;
  }

  /** Read the list again, once for everything that asks in one go. */
  read(): void {
    if (this.#due) return;
    this.#due = true;
    queueMicrotask(async () => {
      this.#due = false;
      const session = this.#session();
      if (session !== this.#readFor) this.#questions = [];
      this.#readFor = session;
      if (session === null) return;
      const reading = ++this.#reading;
      try {
        const { approvals } = await listPendingQuestions(null, session);
        if (reading === this.#reading) this.#questions = approvals;
      } catch (error) {
        console.warn("Could not read what was refused in this conversation:", error);
      }
    });
  }

  /** Read the list again where a call drawn here has needed it. */
  readAgain(): void {
    if (this.#readFor !== null) this.read();
  }

  /** The question `call` met in `turnId`. The same call refused in another
   *  turn has a question of its own, which a yes here is not for. Where the
   *  question recorded which call raised it (`tool_call_id`), match by that so
   *  rewritten arguments and repeated identical calls in one turn each open
   *  their own question. */
  of(call: ToolCallView, turnId: string | undefined): ApprovalSummary | undefined {
    const byId = this.#questions.find(
      (question) => question.asked_in_turn === turnId && question.tool_call_id === call.call_id,
    );
    if (byId) return byId;
    return this.#questions.find((question) =>
      question.asked_in_turn === turnId && question.tool_call_id == null && (
        sameCall(question, call.tool, call.arguments) ||
        (call.admitted_as != null && sameCall(question, call.admitted_as.tool, call.admitted_as.arguments))));
  }
}
