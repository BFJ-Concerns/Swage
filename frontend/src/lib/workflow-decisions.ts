// The decisions a workflow run asks for, as its page and its card read them.
//
// A script asks in one of two ways. A hold names the question and the
// verdicts it takes, and the gateway checks the answer. A script can also
// post a `decision.needed` event carrying the same things with a nonce, and
// wait for a `decision.answer` event that echoes the nonce: the script
// checks that answer for itself. Both are one thing to the person who has
// to answer, so both are read here into one shape.

import { DECISION_ANSWER, DECISION_NEEDED } from "./api/workflow-runs";
import type { WorkflowFindingDisposition } from "./protocol/WorkflowFindingDisposition";
import type { WorkflowJournalEntry } from "./protocol/WorkflowJournalEntry";
import type { WorkflowRun } from "./protocol/WorkflowRun";
import type { WorkflowRunDetailResponse } from "./protocol/WorkflowRunDetailResponse";
import type { WorkflowRunEventSource } from "./protocol/WorkflowRunEventSource";
import type { WorkflowRunStanding } from "./protocol/WorkflowRunStanding";
import type { WorkflowRunState } from "./protocol/WorkflowRunState";

export interface RefusedAnswer {
  id: string;
  verdict: string;
  source: WorkflowRunEventSource;
  at: string;
}

export interface RunDecision {
  /** Stable for the life of the question, whichever way it was asked. */
  key: string;
  journalId: string;
  /** The hold to answer, where the question is a hold. */
  holdId: string | null;
  /** The nonce to echo, where the question was posted as an event. */
  nonce: string | null;
  /** The script's own name for where in its work the question arose. */
  stage: string | null;
  content: unknown;
  verdicts: string[];
  /** `closed` is a question the run ended, or moved on, without an answer to. */
  state: "open" | "answered" | "closed";
  verdict: string | null;
  note: string | null;
  dispositions: WorkflowFindingDisposition[];
  answeredBy: WorkflowRunEventSource | null;
  answeredAt: string | null;
  /** Which of the run's events the script took as the answer, where it asked by event. */
  answeringEvent: string | null;
  refused: RefusedAnswer[];
}

const ENDED: ReadonlySet<WorkflowRunState> = new Set(["completed", "failed", "cancelled"]);

/**
 * Whether a run can still take an answer. A parked or interrupted run
 * whose script is missing can never go on.
 */
export function runTakesAnswers({state, terminal_account: account}: Pick<WorkflowRun, "state" | "terminal_account">): boolean {
  return !ENDED.has(state) && !((state === "interrupted" || state === "parked") &&
    account?.ending.ending === "interrupted_without_resume");
}

function record(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : null;
}

function strings(value: unknown): string[] | null {
  return Array.isArray(value) && value.every((item) => typeof item === "string") ? value : null;
}

/** A question with a list of findings, offering to land, fix or park the work,
 * asks for a choice per finding. Any other structured question is left as it is. */
export function triageQuestion(decision: RunDecision) {
  const content = record(decision.content);
  if (!content || !Array.isArray(content.findings) ||
      !["land", "fix", "park"].every((verdict) => decision.verdicts.includes(verdict))) return null;
  const { findings, ...context } = content;
  const rounds = typeof context.fix_rounds_used === "string" && /^(\d+) of (\d+)$/.exec(context.fix_rounds_used);
  return {
    context,
    findings: findings.map((value: unknown) => ({ value, severe: record(value)?.severity === "severe" })),
    exhausted: !!rounds && Number(rounds[1]) >= Number(rounds[2]),
  };
}

/** A journalled event may have been posted by any client. */
function isDisposition(value: unknown): value is WorkflowFindingDisposition {
  const item = record(value);
  return !!item && Number.isInteger(item.finding) &&
    (item.disposition === "fix" || item.disposition === "accept-with-note" || item.disposition === "contract-question") &&
    (item.note == null || typeof item.note === "string");
}

/** An answer event a script took for the question with this nonce. */
function answerTo(
  journal: WorkflowJournalEntry[],
  questionIndex: number,
  nonce: string,
  verdicts: string[],
) {
  for (let index = questionIndex + 1; index < journal.length; index++) {
    const entry = journal[index];
    const result = entry.result;
    if (!result || result.kind !== "await_event" || result.event_kind !== DECISION_ANSWER) continue;
    const payload = record(result.payload);
    if (!payload || payload.nonce !== nonce) continue;
    // A script goes on waiting past a verdict it did not offer, or a note
    // that is not text, so neither is the answer it took. A null note is
    // one left out.
    const verdict = payload.verdict;
    if (typeof verdict !== "string" || !verdicts.includes(verdict)) continue;
    if (payload.note != null && typeof payload.note !== "string") continue;
    const note = typeof payload.note === "string" && payload.note.trim() !== "" ? payload.note : null;
    const dispositions = Array.isArray(payload.dispositions) ? payload.dispositions.filter(isDisposition) : [];
    return { entry, verdict, note, dispositions, source: result.source, event: String(result.seq) };
  }
  return null;
}

/** The questions a script posted as events, in the order it asked them. */
function eventDecisions(detail: WorkflowRunDetailResponse): RunDecision[] {
  const live = runTakesAnswers(detail.run);
  const decisions: RunDecision[] = [];
  for (const [index, entry] of detail.journal.entries()) {
    const result = entry.result;
    if (!result || result.kind !== "event" || result.event_kind !== DECISION_NEEDED) continue;
    // Only the script's own question counts: an outside poster cannot put
    // a question on the page in the run's name.
    if (result.source.surface !== "script") continue;
    const payload = record(result.payload);
    const nonce = payload?.nonce;
    const verdicts = strings(payload?.options);
    if (!payload || typeof nonce !== "string" || nonce === "" || !verdicts || verdicts.length === 0) continue;
    const answer = answerTo(detail.journal, index, nonce, verdicts);
    decisions.push({
      key: `event:${nonce}`,
      journalId: entry.id,
      holdId: null,
      nonce,
      stage: typeof payload.stage === "string" && payload.stage !== "" ? payload.stage : null,
      content: payload.content ?? "",
      verdicts,
      state: answer ? "answered" : live ? "open" : "closed",
      verdict: answer?.verdict ?? null,
      note: answer?.note ?? null,
      dispositions: answer?.dispositions ?? [],
      answeredBy: answer?.source ?? null,
      answeredAt: answer?.entry.completed_at ?? null,
      answeringEvent: answer?.event ?? null,
      refused: [],
    });
  }
  return decisions;
}

/** Every decision in the order the script asked, as in Activity. */
export function runDecisions(detail: WorkflowRunDetailResponse): RunDecision[] {
  const live = runTakesAnswers(detail.run);
  const holds: RunDecision[] = detail.holds.map((hold) => ({
    key: `hold:${hold.id}`,
    journalId: hold.journal_entry_id,
    holdId: hold.id,
    nonce: null,
    stage: null,
    content: hold.content,
    verdicts: hold.verdicts,
    // An open hold on an ended run is one the ending has not closed yet.
    state: hold.state === "open" && !live ? "closed" : hold.state,
    verdict: hold.verdict ?? null,
    note: hold.note ?? null,
    dispositions: [],
    answeredBy: hold.answered_by ?? null,
    answeredAt: hold.answered_at ?? null,
    answeringEvent: null,
    refused: hold.rejections.map((rejection) => ({
      id: rejection.id,
      verdict: rejection.attempted_verdict,
      source: rejection.source,
      at: rejection.rejected_at,
    })),
  }));
  const positions = new Map(detail.journal.map((entry, index) => [entry.id, index]));
  const position = (decision: RunDecision) => positions.get(decision.journalId) ?? detail.journal.length;
  return [...holds, ...eventDecisions(detail)].sort((left, right) => position(left) - position(right));
}

/** Who gave an answer, as a reader would say it. */
export function describeAnswerer(source: WorkflowRunEventSource | null): string {
  if (!source) return "";
  if (source.surface === "agent") {
    const name = source.agent_display_name ?? source.agent_id;
    return name ? `agent ${name}` : "an agent";
  }
  if (source.surface === "operator") return "a person";
  return source.surface;
}

export type RunStandingTone = "going" | "waiting" | "done" | "trouble";

export interface RunStanding {
  label: string;
  tone: RunStandingTone;
  /** Whether the run has ended, so that nothing more will change it. */
  ended: boolean;
}

/** How a run stands, in a word or two, for a card that links to it. */
export function runStanding({ state, open_decisions: waiting, cannot_resume }: WorkflowRunStanding): RunStanding {
  if (cannot_resume) return { label: "Cannot resume", tone: "trouble", ended: true };
  switch (state) {
    case "completed":
      return { label: "Finished", tone: "done", ended: true };
    case "failed":
      return { label: "Failed", tone: "trouble", ended: true };
    case "cancelled":
      return { label: "Cancelled", tone: "done", ended: true };
    case "interrupted":
      return { label: "Interrupted", tone: "trouble", ended: false };
    case "running":
    case "parked": {
      if (waiting > 0) {
        return { label: waiting === 1 ? "Waiting for a decision" : `Waiting for ${waiting} decisions`, tone: "waiting", ended: false };
      }
      return state === "parked"
        ? { label: "Waiting", tone: "waiting", ended: false }
        : { label: "Running", tone: "going", ended: false };
    }
  }
}
