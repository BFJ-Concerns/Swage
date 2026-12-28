import { ApiError } from "./error";
import * as generated from "../protocol/client";
import type { WorkflowDecisionEventPayload } from "../protocol/WorkflowDecisionEventPayload";

/** Let stale run links render the absent state. */
export async function fetchWorkflowRunStanding(runId: string) {
  return readRun(() => generated.getWorkflowRunStanding(runId));
}

export async function fetchWorkflowRun(runId: string) {
  return readRun(() => generated.getWorkflowRun(runId));
}

async function readRun<T>(read: () => Promise<T>) {
  try {
    return await read();
  } catch (error) {
    if (error instanceof ApiError && error.status === 404) return null;
    throw error;
  }
}

export async function cancelWorkflowRun(runId: string): Promise<void> {
  await generated.cancelWorkflowRun(runId);
}

/** Relaunch a run the gateway stopped under, from where its record ends. */
export async function resumeWorkflowRun(runId: string): Promise<void> {
  await generated.resumeWorkflowRun(runId);
}

/** A note as it is sent: nothing where the person wrote nothing. */
function sentNote(note: string): string | undefined {
  const trimmed = note.trim();
  return trimmed === "" ? undefined : trimmed;
}

/** Answer a decision a run is holding for, with one of the verdicts it takes. */
export async function answerWorkflowRunHold(
  runId: string,
  holdId: string,
  verdict: string,
  note = "",
): Promise<void> {
  await generated.answerWorkflowRunHold(runId, { hold_id: holdId, verdict, note: sentNote(note) });
}

/** The kind of event a script posts to ask for a decision. */
export const DECISION_NEEDED = "decision.needed";
/** The kind of event that answers one, naming the question by its nonce. */
export const DECISION_ANSWER = "decision.answer";

/**
 * Answer a decision a run asked for as an event and is waiting on. Returns
 * which of the run's events the answer is: the script takes the first that
 * answers it, which may be another's.
 */
export async function answerWorkflowRunDecision(
  runId: string,
  nonce: string,
  verdict: string,
  note = "",
  dispositions: WorkflowDecisionEventPayload["dispositions"] = [],
): Promise<string> {
  const payload: WorkflowDecisionEventPayload = { nonce, verdict };
  const sent = sentNote(note);
  if (sent !== undefined) payload.note = sent;
  if (dispositions?.length) payload.dispositions = dispositions;
  const { event } = await generated.postWorkflowRunEvent(runId, { kind: DECISION_ANSWER, payload });
  return String(event.seq);
}
