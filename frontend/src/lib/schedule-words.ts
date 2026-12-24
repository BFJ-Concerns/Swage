// How a schedule and its runs are put into words, wherever they are shown.

import type { Register } from "./components/StatusBadge.svelte";
import type { Schedule } from "./protocol/Schedule";
import type { ScheduleRun } from "./protocol/ScheduleRun";
import type { ScheduleSpec } from "./protocol/ScheduleSpec";

export const INTERVAL_UNITS = ["second", "minute", "hour", "day"] as const;
export type IntervalUnit = (typeof INTERVAL_UNITS)[number];

/** A date and time as a person reads it: "11 Dec 2026, 14:00". */
export function momentWords(iso: string): string {
  return new Date(iso).toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}

/** The count and unit of an interval such as "every 5 minutes"; null when the text is not one. */
export function intervalParts(every: string): { count: number; unit: IntervalUnit } | null {
  const match = /^every\s+(\d+)\s+(second|minute|hour|day)s?$/.exec(every.trim());
  if (!match) return null;
  const count = Number(match[1]);
  return count > 0 ? { count, unit: match[2] as IntervalUnit } : null;
}

/** The interval text the gateway reads: "every 1 hour", "every 5 minutes". */
export function intervalText(count: number, unit: IntervalUnit): string {
  return `every ${count} ${unit}${count === 1 ? "" : "s"}`;
}

export function whenWords(spec: ScheduleSpec): string {
  if (spec.kind === "one_shot") return `Once, ${momentWords(spec.at)}`;
  if (spec.kind === "cron") return `At set times (${spec.cron})`;
  const parts = intervalParts(spec.every);
  if (!parts) return spec.every;
  return parts.count === 1 ? `Every ${parts.unit}` : `Every ${parts.count} ${parts.unit}s`;
}

export function scheduleStatusWords(schedule: Schedule): string {
  if (schedule.status === "paused") return "Paused";
  if (schedule.status === "completed") return "Finished";
  return "Active";
}

export function scheduleRegister(schedule: Schedule): Register {
  return schedule.status === "active" ? "calm" : "not-yet";
}

const RUN_STATE_WORDS: Record<ScheduleRun["state"], string> = {
  pending: "Waiting to start",
  running: "Running",
  completed: "Finished",
  completed_empty: "Finished, nothing said",
  failed: "Failed",
  skipped: "Skipped",
};

export function runStateWords(run: ScheduleRun): string {
  return RUN_STATE_WORDS[run.state];
}

/** What came of asking for a run now: a run goes on after the answer, so only one that never began has an outcome to tell. */
export function runNowWords(run: ScheduleRun): string {
  if (run.state === "skipped") return `The run was skipped. ${runOutcomeWords(run)}`;
  if (run.state === "failed") return `The run failed. ${runOutcomeWords(run)}`;
  return "Run started.";
}

export function runRegister(run: ScheduleRun): Register {
  if (run.state === "completed" || run.state === "completed_empty") return "calm";
  if (run.state === "failed") return "trouble";
  if (run.state === "running") return "in-motion";
  return "not-yet";
}

/** What started a run. */
export function runTriggerWords(run: ScheduleRun): string {
  return run.trigger === "manual" ? "Started by hand" : "Started on time";
}

/** What a run came to: what it said, why it failed, or why it was skipped. */
export function runOutcomeWords(run: ScheduleRun): string {
  if (run.state === "failed") return run.error_message ?? "The run failed and recorded no reason.";
  if (run.state === "skipped") {
    return run.skip_reason === "gate"
      ? run.gate?.reasoning?.trim() || "The check found nothing to do."
      : "The run before it was still going.";
  }
  if (run.state === "completed_empty") return "The agent finished without writing a reply.";
  return run.output_text ?? "";
}
