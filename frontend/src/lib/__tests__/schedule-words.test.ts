import { describe, expect, it } from "vitest";
import { channelName } from "../channel-names";
import type { ScheduleRun } from "../protocol/ScheduleRun";
import {
  intervalParts,
  intervalText,
  momentWords,
  runOutcomeWords,
  runRegister,
  runStateWords,
  runTriggerWords,
  scheduleRegister,
  scheduleStatusWords,
  whenWords,
} from "../schedule-words";
import { makeSchedule } from "./fixtures/schedules";

const AT = "2026-12-11T14:03:05Z";
const RUN: ScheduleRun = {
  id: "run-1",
  schedule_id: "schedule-1",
  trigger: "tick",
  state: "pending",
  session_deleted: false,
  created_at: AT,
};

function localMoment(iso: string): string {
  return new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" }).format(new Date(iso));
}

describe("interval words", () => {
  it.each([
    ["second", "seconds"],
    ["minute", "minutes"],
    ["hour", "hours"],
    ["day", "days"],
  ] as const)("round-trips singular and plural intervals in %ss", (unit, plural) => {
    const singularText = intervalText(1, unit);
    const pluralText = intervalText(5, unit);

    expect(singularText).toBe(`every 1 ${unit}`);
    expect(pluralText).toBe(`every 5 ${plural}`);
    expect(intervalParts(singularText)).toEqual({ count: 1, unit });
    expect(intervalParts(pluralText)).toEqual({ count: 5, unit });
  });

  it("reads intervals with extra whitespace and a multi-digit count", () => {
    expect(intervalParts("  every\t12  hours  ")).toEqual({ count: 12, unit: "hour" });
  });

  it.each([
    "",
    "daily",
    "every hour",
    "every 1.5 hours",
    "every -2 days",
    "every 2 weeks",
    "every 0 hours",
    "every 5 minutes-ish",
  ])("rejects invalid interval text %j", (every) => {
    expect(intervalParts(every)).toBeNull();
  });
});

describe("schedule words", () => {
  it("shows the local date and short time for an instant", () => {
    expect(momentWords(AT)).toBe(localMoment(AT));
  });

  it("shows a one-shot schedule as a single local date and time", () => {
    expect(whenWords({ kind: "one_shot", at: AT })).toBe(`Once, ${localMoment(AT)}`);
  });

  it("includes the cron expression for a schedule that runs at set times", () => {
    expect(whenWords({ kind: "cron", cron: "0 30 9 * * Mon-Fri *" })).toBe("At set times (0 30 9 * * Mon-Fri *)");
  });

  it.each([
    ["every 1 hours", "Every hour"],
    ["every 5 minutes", "Every 5 minutes"],
    ["every weekday morning", "every weekday morning"],
  ])("describes the interval %j as %j", (every, words) => {
    expect(whenWords({ kind: "interval", every })).toBe(words);
  });

  it.each([
    ["active", "Active", "calm"],
    ["paused", "Paused", "not-yet"],
    ["completed", "Finished", "not-yet"],
  ] as const)("gives a %s schedule the expected words and register", (status, words, register) => {
    const schedule = makeSchedule({ status });

    expect(scheduleStatusWords(schedule)).toBe(words);
    expect(scheduleRegister(schedule)).toBe(register);
  });
});

describe("run words", () => {
  it.each([
    ["pending", "Waiting to start", "not-yet"],
    ["running", "Running", "in-motion"],
    ["completed", "Finished", "calm"],
    ["completed_empty", "Finished, nothing said", "calm"],
    ["failed", "Failed", "trouble"],
    ["skipped", "Skipped", "not-yet"],
  ] as const)("gives a %s run the expected words and register", (state, words, register) => {
    const run = { ...RUN, state };

    expect(runStateWords(run)).toBe(words);
    expect(runRegister(run)).toBe(register);
  });

  it.each([
    ["manual", "Started by hand"],
    ["tick", "Started on time"],
  ] as const)("explains how a %s run started", (trigger, words) => {
    expect(runTriggerWords({ ...RUN, trigger })).toBe(words);
  });

  it("shows the recorded error for a failed run", () => {
    expect(runOutcomeWords({ ...RUN, state: "failed", error_message: "The queue could not be read." })).toBe(
      "The queue could not be read.",
    );
  });

  it("explains a failure with no recorded error", () => {
    expect(runOutcomeWords({ ...RUN, state: "failed", error_message: null })).toBe(
      "The run failed and recorded no reason.",
    );
  });

  it("shows why the gate skipped a run", () => {
    const gate = { model: "gate-model", verdict: "skip", reasoning: "The queue is empty." } as const;

    expect(runOutcomeWords({ ...RUN, state: "skipped", skip_reason: "gate", gate })).toBe("The queue is empty.");
  });

  it("explains a gate skip with no recorded decision", () => {
    expect(runOutcomeWords({ ...RUN, state: "skipped", skip_reason: "gate", gate: null })).toBe(
      "The check found nothing to do.",
    );
  });

  it("explains a gate skip when the recorded reasoning is empty", () => {
    const gate = { model: "gate-model", verdict: "skip", reasoning: "" } as const;

    expect(runOutcomeWords({ ...RUN, state: "skipped", skip_reason: "gate", gate })).toBe(
      "The check found nothing to do.",
    );
  });

  it("explains a run skipped because the previous run was still going", () => {
    expect(runOutcomeWords({ ...RUN, state: "skipped", skip_reason: "overlap" })).toBe(
      "The run before it was still going.",
    );
  });

  it("explains a run that finished without a reply", () => {
    expect(runOutcomeWords({ ...RUN, state: "completed_empty", output_text: "" })).toBe(
      "The agent finished without writing a reply.",
    );
  });

  it("shows the reply from a completed run", () => {
    expect(runOutcomeWords({ ...RUN, state: "completed", output_text: "Three items need review." })).toBe(
      "Three items need review.",
    );
  });

  it.each(["pending", "running"] as const)("shows no outcome for a %s run with no recorded output", (state) => {
    expect(runOutcomeWords({ ...RUN, state })).toBe("");
  });
});

describe("channel names", () => {
  it.each([
    ["telegram", "Telegram"],
    ["dev_dm", "Development direct messages"],
    ["dev_thread", "Development threads"],
    ["future_chat", "future_chat"],
    ["constructor", "constructor"],
  ])("shows %s as %j", (integration, name) => {
    expect(channelName(integration)).toBe(name);
  });
});
