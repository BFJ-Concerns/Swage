// The words the interface uses for a model call's record: what the call was
// for, how it fared with the provider's prompt cache, and what it cost; and
// for the calls a list cannot show, made by a program that sends its own
// requests.

import type { ModelCallPurpose } from "./protocol/ModelCallPurpose";
import type { ModelCallView } from "./protocol/ModelCallView";
import type { ProgramTurnCalls } from "./protocol/ProgramTurnCalls";
import type { PromptCacheVerdict } from "./protocol/PromptCacheVerdict";

const PURPOSES: Readonly<Record<ModelCallPurpose, string>> = {
  reply: "Agent's turn",
  conversation_summary: "Summary of earlier conversation",
  stall_diagnosis: "Diagnosis of a stalled conversation",
  delegation_brief: "Summary for a delegated agent",
  judge: "Judging a request",
  schedule_check: "Schedule's check before a run",
  workflow_wake_check: "Workflow run's wake check",
  model_check: "Checking model capabilities",
  plugin: "Plugin's own call",
};

/** What a call was for; a call whose record names no purpose says so. */
export function purposeWords(purpose: ModelCallPurpose | null | undefined): string {
  return purpose ? PURPOSES[purpose] ?? purpose : "Not recorded";
}

const CACHE_VERDICTS: Readonly<Record<PromptCacheVerdict, string>> = {
  served: "Served from cache",
  partly_served: "Partly served from cache",
  missed: "Cache missed",
  lapsed: "Cache had lapsed",
  changed: "Prompt had changed",
  nothing_to_read: "Nothing cached to read",
  unreported: "Cache not reported",
};

/** How a call fared with the cache it could expect. */
export function cacheVerdictWords(verdict: PromptCacheVerdict): string {
  return CACHE_VERDICTS[verdict] ?? verdict;
}

/** A count of tokens, grouped for reading. */
export function tokenCount(tokens: number): string {
  return tokens.toLocaleString("en-GB");
}

/**
 * How much of a call's input the provider's prompt cache served and wrote;
 * null where the provider said nothing of its cache.
 */
export function cachedInputWords(read: number | null | undefined, written: number | null | undefined): string | null {
  const parts: string[] = [];
  if (read != null) parts.push(`${tokenCount(read)} read from cache`);
  if (written != null) parts.push(`${tokenCount(written)} written to cache`);
  return parts.length > 0 ? parts.join(", ") : null;
}

// A US dollar in microcents, the unit costs are recorded in.
const MICROCENTS_PER_DOLLAR = 100_000_000;

/** A cost recorded in microcents, as dollars; small costs keep four decimal places. */
export function costWords(microcents: number): string {
  const dollars = microcents / MICROCENTS_PER_DOLLAR;
  if (dollars > 0 && dollars < 0.0001) return "under $0.0001";
  return `$${dollars.toFixed(dollars >= 1 ? 2 : 4)}`;
}

/**
 * A cost known only to be at least this much, never said as more than it
 * is; null where it is too small for its amount to show.
 */
export function leastCostWords(microcents: number): string | null {
  const shown = MICROCENTS_PER_DOLLAR / (microcents >= MICROCENTS_PER_DOLLAR ? 100 : 10_000);
  if (microcents < shown) return null;
  return `at least ${costWords(Math.floor(microcents / shown) * shown)}`;
}

/**
 * What a call that was sent cost. One that broke off may have used more than
 * its provider had reported by then.
 */
export function callCostWords({ cost_microcents: cost, outcome }: Pick<ModelCallView, "cost_microcents" | "outcome">): string | null {
  if (cost == null) return null;
  return outcome === "interrupted" || outcome === "failed" ? leastCostWords(cost) ?? "Unknown" : costWords(cost);
}

/** What a turn is known to have cost, as its context report gives it. */
export interface TurnCostFigures {
  // The whole cost in microcents; null where any part of it is unknown.
  costMicrocents?: number | null;
  // What is known of it; null where nothing is.
  knownCostMicrocents?: number | null;
  // More may yet be charged to the turn.
  costPending?: boolean;
}

/** What a turn cost: in full, at least, or that it is unknown or still to come. */
export function turnCostWords({ costMicrocents, knownCostMicrocents, costPending }: TurnCostFigures): string {
  if (costMicrocents != null) return costWords(costMicrocents);
  if (costPending) return "not final yet";
  // A known part too small to show says no more than that the cost is unknown.
  const least = knownCostMicrocents == null ? null : leastCostWords(knownCostMicrocents);
  return least ? `${least}; the cost of some model calls is unknown` : "unknown";
}

/** The tokens a call was reported to use; a count that is missing says so. */
export function tokensWords(input: number | null | undefined, output: number | null | undefined): string | null {
  if (input == null && output == null) return null;
  if (input == null) return `in not reported, ${tokenCount(output!)} out`;
  return `${tokenCount(input)} in, ${output == null ? "out not reported" : `${tokenCount(output)} out`}`;
}

/**
 * Why the calls of some turns are missing from a list, and what is known of
 * them: the turns ran in an installed program, which sends its own requests
 * to its model, so only what the program reported can be told.
 */
export function programTurnsWords(turns: ProgramTurnCalls): { missing: string; reported: string } {
  const provider = turns.provider_id ? ` (the provider ${turns.provider_id})` : "";
  const program = turns.program ?? `an installed program${provider}`;
  const described = turns.program
    ? `${turns.program}, a program installed on this computer that sends its own requests to its model`
    : `${program} that sends its own requests to its model`;
  const ran = turns.turns === 1 ? "1 turn here ran" : `${tokenCount(turns.turns)} turns here ran`;
  const missing = `${ran} in ${described}. Swage never sees those requests, so the model calls made in `
    + `${turns.turns === 1 ? "that turn" : "those turns"} are not in this list or its totals.`;

  const said = turns.program ?? "The program";
  if (turns.reported_calls === 0) {
    return { missing, reported: `${said} reported none of the calls it made.` };
  }
  // Tokens out are counted by the turn. They sit among the calls' figures
  // only where every turn has its count, and are told apart otherwise.
  const out = turns.output_tokens == null ? null : tokenCount(turns.output_tokens);
  const outOfEveryTurn = turns.output_turns === turns.turns;
  const parts: string[] = [];
  if (turns.input_tokens != null) parts.push(`${tokenCount(turns.input_tokens)} tokens in`);
  if (out != null && outOfEveryTurn) parts.push(`${out} out`);
  const cached = cachedInputWords(turns.cache_read_tokens, turns.cache_write_tokens);
  if (cached) parts.push(cached);
  const calls = turns.reported_calls === 1 ? "1 call" : `${tokenCount(turns.reported_calls)} calls`;
  const sizes = parts.length > 0 ? `: ${parts.join(", ")}` : "";
  const outOfSome = out != null && !outOfEveryTurn
    ? ` Tokens out are known for ${tokenCount(turns.output_turns)} of the ${tokenCount(turns.turns)} turns: ${out}.`
    : "";
  return {
    missing,
    reported: `${said} reported ${calls} of its own${sizes}. It may have made others it did not report.${outOfSome}`,
  };
}
