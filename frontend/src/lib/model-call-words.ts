// The words the interface uses for a model call's record: what the call was
// for, how it fared with the provider's prompt cache, and what it cost.

import type { ModelCallPurpose } from "./protocol/ModelCallPurpose";
import type { PromptCacheVerdict } from "./protocol/PromptCacheVerdict";

const PURPOSES: Readonly<Record<ModelCallPurpose, string>> = {
  reply: "Agent's turn",
  conversation_summary: "Summary of earlier conversation",
  stall_diagnosis: "Diagnosis of a stalled conversation",
  delegation_brief: "Summary for a delegated agent",
  judge: "Judging a request",
  schedule_check: "Schedule's check before a run",
  workflow_wake_check: "Workflow run's wake check",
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
