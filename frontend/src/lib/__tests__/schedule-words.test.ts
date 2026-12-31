import { describe, expect, it } from "vitest";
import { channelName } from "../channel-names";
import type { ScheduleRun } from "../protocol/ScheduleRun";
import type { ScriptRun } from "../protocol/ScriptRun";
import {
  agentMissingWords,
  deliveryWords,
  destinationWords,
  intervalParts,
  intervalText,
  momentWords,
  runDueWords,
  runNowWords,
  runOutcomeWords,
  runRegister,
  runStateWords,
  runTriggerWords,
  scheduleDestinations,
  scheduleName,
  scheduleRegister,
  scheduleStatusWords,
  scriptRunning,
  scriptRunWords,
  scriptTrouble,
  scriptWrote,
  LOCAL_LOG,
  sendAgainWords,
  undeliveredWords,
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

  it.each([
    ["every 1 hours", "Every hour"],
    ["every 5 minutes", "Every 5 minutes"],
    ["every weekday morning", "every weekday morning"],
  ])("describes the interval %j as %j", (every, words) => {
    expect(whenWords({ kind: "interval", every })).toBe(words);
  });

  it("names the clock a cron schedule goes by, UTC where it names no zone", () => {
    const cron = "0 0 9 * * *";
    expect(whenWords({ kind: "cron", cron, time_zone: "America/New_York" })).toContain("America/New York time");
    expect(whenWords({ kind: "cron", cron })).toContain("UTC");
  });

  it("says how many times a schedule runs where it stops by itself", () => {
    expect(whenWords({ kind: "interval", every: "every 2 hours", times: 3 })).toBe("Every 2 hours, 3 times");
    expect(whenWords({ kind: "cron", cron: "0 0 9 * * *", times: 5 })).toContain("5 times");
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

const SCRIPT_RUN: ScriptRun = {
  script: { command: "./check.sh", then: "wake_agent" },
  started_at: AT,
  ended_at: AT,
  result: "nothing_to_do",
  exit_code: 0,
  output: "",
  errors: "",
};

describe("script words", () => {
  it.each([
    ["nothing_to_do", "found nothing to do"],
    ["wake_agent", "finished"],
    ["done", "completed"],
    ["failed", "failed"],
    ["stopped", "stopped before finishing"],
    [null, "still running"],
  ] as const)("says when a script last ran and that it came to %s", (result, words) => {
    expect(scriptRunWords({ ...SCRIPT_RUN, result })).toBe(`${localMoment(AT)}, ${words}`);
  });

  it("puts what a script wrote and its errors together", () => {
    expect(scriptWrote({ ...SCRIPT_RUN, output: "two new\n", errors: " slow \n" })).toBe("two new\nslow");
    expect(scriptWrote(SCRIPT_RUN)).toBe("");
  });

  it("says why a script is failing until it is changed or works again", () => {
    const script = SCRIPT_RUN.script;
    const failed: ScriptRun = { ...SCRIPT_RUN, result: "failed", exit_code: 2, problem: "It ended with exit status 2." };

    // The gateway sends an absent limit as null.
    expect(scriptTrouble(makeSchedule({ script: { ...script, timeout_secs: null }, last_script_run: failed }))).toBe(
      "It ended with exit status 2.",
    );
    for (const mended of [
      makeSchedule({ script: { ...script, command: "./mended.sh" }, last_script_run: failed }),
      makeSchedule({ script, last_script_run: SCRIPT_RUN }),
      makeSchedule({ script, last_script_run: { ...failed, result: "stopped" } }),
      makeSchedule({ script }),
      makeSchedule({ script: null, last_script_run: failed }),
    ]) {
      expect(scriptTrouble(mended)).toBeNull();
    }
  });
});

const TELEGRAM = { kind: "channel", integration: "telegram", account: "bot", conversation: "42" } as const;

describe("destination words", () => {
  it("names a chat, and cuts a web address to its host", () => {
    expect(destinationWords(TELEGRAM)).toBe("Telegram · 42 via bot");
    expect(destinationWords({ kind: "webhook", url: "https://hooks.example.com/in?key=abc" })).toBe("hooks.example.com");
    expect(destinationWords({ kind: "webhook", url: "not an address" })).toBe("invalid address");
  });

  it("counts the log and other destinations once across routing fields", () => {
    const schedule = makeSchedule({
      routing: { deliver_to_origin: false, home_target: TELEGRAM, explicit_targets: [TELEGRAM, { kind: "local_storage" }], store_local_output: true },
    });
    expect(scheduleDestinations(schedule)).toEqual([TELEGRAM, { kind: "local_storage" }]);
    expect(scheduleDestinations(makeSchedule())).toEqual([{ kind: "local_storage" }]);
  });

  it("says what became of a delivery, and why where it did not arrive", () => {
    expect(deliveryWords({ position: 0, target: TELEGRAM, status: "sent", at: AT })).toBe("Sent to Telegram · 42 via bot");
    expect(deliveryWords({ position: 0, target: TELEGRAM, status: "failed", problem: "Telegram could not be reached.", at: AT })).toBe(
      "Could not be sent to Telegram · 42 via bot: Telegram could not be reached.",
    );
    expect(deliveryWords({ position: 0, target: TELEGRAM, status: "failed", problem: null, at: AT })).toBe(
      "Could not be sent to Telegram · 42 via bot.",
    );
  });

  it("says what may have arrived, what has yet to be sent and what arrived in part", () => {
    const at = { position: 0, target: TELEGRAM, at: AT };
    const uncertain = { ...at, status: "uncertain", problem: "Swage stopped before it was answered." } as const;
    expect(deliveryWords(uncertain)).toBe(
      "May have reached Telegram · 42 via bot: Swage stopped before it was answered. Check there before sending it again.",
    );
    expect(deliveryWords({ ...at, status: "waiting" })).toBe("Not sent to Telegram · 42 via bot yet");
    expect(deliveryWords({ ...at, status: "failed", problem: "Refused", partly_received: true })).toBe(
      "Could not be sent to Telegram · 42 via bot: Refused. The first part arrived. Send again sends the rest.",
    );
    const partly = { ...at, status: "waiting", partly_received: true } as const;
    expect(deliveryWords(partly)).toBe("Only the first part was sent to Telegram · 42 via bot. Send again sends the rest.");
    expect(undeliveredWords(makeSchedule({ undelivered: { run_id: "run-1", deliveries: [partly] } }))).toBe(
      "Only the first part of what it last had to send has reached Telegram · 42 via bot.",
    );
    expect(undeliveredWords(makeSchedule({ undelivered: { run_id: "run-1", deliveries: [uncertain, { ...at, status: "waiting" }] } }))).toBe(
      "What it last sent may not have reached Telegram · 42 via bot: Swage stopped before it was answered. " +
        "What it last had to send has not been sent to Telegram · 42 via bot yet.",
    );
  });

  it("says where Send again goes only where there is a choice", () => {
    const at = { target: TELEGRAM, at: AT };
    const web = { kind: "webhook", url: "https://a.example/key" } as const;
    const unsure = { ...at, position: 0, status: "uncertain" } as const;
    const refused = { ...at, position: 1, target: web, status: "failed", next_to_send: true } as const;
    const sent = { ...at, position: 2, target: LOCAL_LOG, status: "sent" } as const;
    expect(sendAgainWords([unsure, refused, sent])).toBe(
      "Send again goes to a.example. It leaves out Telegram · 42 via bot, which may have it already, until nothing else is left to send.",
    );
    expect(sendAgainWords([refused, { ...refused, position: 3, target: TELEGRAM }])).toBe(
      "Send again goes to a.example and Telegram · 42 via bot.",
    );
    expect(sendAgainWords([refused, sent])).toBeNull();
    // Nothing can be asked for while the run is still sending.
    expect(sendAgainWords([{ ...unsure, status: "waiting" }, { ...refused, next_to_send: false }])).toBeNull();
  });

  it("says what a schedule last sent that did not arrive", () => {
    const undelivered = {
      run_id: "run-1",
      deliveries: [{ position: 0, target: TELEGRAM, status: "failed", problem: "Telegram could not be reached", at: AT }],
    } as const;
    expect(undeliveredWords(makeSchedule({ undelivered: { ...undelivered, deliveries: [...undelivered.deliveries] } }))).toBe(
      "What it last sent did not reach Telegram · 42 via bot: Telegram could not be reached.",
    );
    expect(undeliveredWords(makeSchedule())).toBeNull();
  });
});

describe("a schedule's name and agent", () => {
  it("is called by the opening of a long instruction", () => {
    expect(scheduleName(makeSchedule())).toBe("Review the queue.");
    const name = scheduleName(makeSchedule({ message: "Read every message. ".repeat(20) }), 30);
    expect(name).toBe("Read every message. Read ever…");
  });

  it("says that its agent was deleted and what to do", () => {
    expect(agentMissingWords(makeSchedule())).toBeNull();
    const words = agentMissingWords(makeSchedule({ agent_missing: true }));
    expect(words).toContain("“gateway”, has been deleted");
    expect(words).toContain("Restore the agent where it was deleted, or delete this schedule");
  });

  it("knows when a script is running", () => {
    expect(scriptRunning(makeSchedule())).toBe(false);
    expect(scriptRunning(makeSchedule({ last_script_run: SCRIPT_RUN }))).toBe(false);
    expect(scriptRunning(makeSchedule({ last_script_run: { ...SCRIPT_RUN, ended_at: null, result: null } }))).toBe(true);
  });
});

describe("run words", () => {
  it.each([
    ["pending", "Waiting to start", "not-yet"],
    ["running", "Running", "in-motion"],
    ["completed", "Finished", "calm"],
    ["completed_empty", "Finished, nothing said", "calm"],
    ["failed", "Failed", "trouble"],
    ["stopped", "Stopped", "not-yet"],
    ["skipped", "Skipped", "not-yet"],
  ] as const)("gives a %s run the expected words and register", (state, words, register) => {
    const run = { ...RUN, state };

    expect(runStateWords(run)).toBe(words);
    expect(runRegister(run)).toBe(register);
  });

  it.each([
    ["manual", "Manual run"],
    ["agent", "Started by an agent"],
    ["tick", "Scheduled run"],
  ] as const)("explains how a %s run started", (trigger, words) => {
    expect(runTriggerWords({ ...RUN, trigger })).toBe(words);
  });

  it("says when a run was due only where it began well after that", () => {
    const due = "2026-12-11T09:00:00Z";
    expect(runDueWords({ ...RUN, scheduled_for: due })).toBe(`Due ${localMoment(due)}`);
    expect(runDueWords({ ...RUN, scheduled_for: "2026-12-11T14:03:04Z" })).toBeNull();
    expect(runDueWords(RUN)).toBeNull();
  });

  it("shows the recorded error for a failed run", () => {
    expect(runOutcomeWords({ ...RUN, state: "failed", error_message: "The queue could not be read." })).toBe(
      "The queue could not be read.",
    );
  });

  it("explains a failure with no recorded error", () => {
    expect(runOutcomeWords({ ...RUN, state: "failed", error_message: null })).toBe(
      "The run failed with no reason recorded.",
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
      "Previous run was still running.",
    );
  });

  it("explains a run whose script found nothing to do", () => {
    expect(runOutcomeWords({ ...RUN, state: "skipped", skip_reason: "script", script: SCRIPT_RUN })).toBe(
      "The script found nothing to do.",
    );
  });

  it("does not speak of an agent where the script was the whole job", () => {
    const script: ScriptRun = { ...SCRIPT_RUN, script: { command: "true", then: "deliver_output" }, result: "done" };

    expect(runOutcomeWords({ ...RUN, state: "completed_empty", output_text: "", script })).toBe(
      "The script had nothing to send.",
    );
  });

  it("shows a run at its script as under way", () => {
    const atItsScript = { ...RUN, script: { ...SCRIPT_RUN, ended_at: null, result: null } };

    expect(runStateWords(atItsScript)).toBe("Running its script");
    expect(runRegister(atItsScript)).toBe("in-motion");
    expect(runStateWords({ ...RUN, script: { ...SCRIPT_RUN, result: "wake_agent" } })).toBe("Waiting to start");
  });

  it("shows a run whose script was stopped as stopped and not as trouble", () => {
    const stopped = {
      ...RUN,
      state: "stopped",
      error_message: "You stopped the script before it finished.",
      script: { ...SCRIPT_RUN, result: "stopped" },
    } as const;

    expect(runStateWords(stopped)).toBe("Stopped");
    expect(runRegister(stopped)).toBe("not-yet");
    expect(runOutcomeWords(stopped)).toBe("You stopped the script before it finished.");
    expect(runNowWords(stopped)).toBe("You stopped the script before it finished.");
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
