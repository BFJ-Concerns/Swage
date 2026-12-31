// How a schedule and its runs are put into words, wherever they are shown.

import { channelName } from "./channel-names";
import type { Register } from "./components/StatusBadge.svelte";
import { messagePreview } from "./message-preview";
import { timeZoneWords } from "./person-time-zone";
import type { DeliveryTarget } from "./protocol/DeliveryTarget";
import type { GateDecision } from "./protocol/GateDecision";
import type { RunDelivery } from "./protocol/RunDelivery";
import type { Schedule } from "./protocol/Schedule";
import type { ScheduleRun } from "./protocol/ScheduleRun";
import type { ScheduleScript } from "./protocol/ScheduleScript";
import type { ScheduleSpec } from "./protocol/ScheduleSpec";
import type { ScriptResult } from "./protocol/ScriptResult";
import type { ScriptRun } from "./protocol/ScriptRun";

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
  const often = spec.kind === "cron"
    ? `At set times (${spec.cron}, ${clockWords(spec.time_zone)})`
    : everyWords(spec.every);
  return spec.times ? `${often}, ${spec.times === 1 ? "once" : `${spec.times} times`}` : often;
}

/** Which clock a time of day is read by: "Europe/London time", or "UTC" where no zone is named. */
function clockWords(zone: string | null | undefined): string {
  return !zone || zone === "UTC" ? "UTC" : `${timeZoneWords(zone)} time`;
}

function everyWords(every: string): string {
  const parts = intervalParts(every);
  if (!parts) return every;
  return parts.count === 1 ? `Every ${parts.unit}` : `Every ${parts.count} ${parts.unit}s`;
}

/** What a schedule is called where its whole instruction would be too long: the instruction's opening. */
export function scheduleName(schedule: Schedule, longest = 120): string {
  const words = messagePreview(schedule.message);
  return words.length > longest ? `${words.slice(0, longest - 1).trimEnd()}…` : words;
}

/** Why no run of a schedule can start, and what mends it; null when its agent is there. */
export function agentMissingWords(schedule: Schedule): string | null {
  if (!schedule.agent_missing) return null;
  return schedule.session.policy === "fresh"
    ? `The agent this schedule runs as, “${schedule.session.agent_id}”, has been deleted, so the schedule does not run. Restore the agent where it was deleted, or delete this schedule and make one that runs as another agent.`
    : "The agent of the session this schedule continues has been deleted, so the schedule does not run. Restore the agent where it was deleted, or delete this schedule and make one that continues another session.";
}

export const LOCAL_LOG = { kind: "local_storage" } as const;

/** The same for two descriptions of one destination, however their fields are ordered. */
export function targetKey(target: DeliveryTarget): string {
  if (target.kind === "channel") return JSON.stringify([target.kind, target.integration, target.account, target.conversation]);
  if (target.kind === "surface") return JSON.stringify([target.kind, target.surface_id]);
  if (target.kind === "webhook") return JSON.stringify([target.kind, target.url]);
  return JSON.stringify([target.kind]);
}

/** Match the gateway's destination order and count each target only once. */
export function scheduleDestinations(schedule: Schedule): DeliveryTarget[] {
  const { home_target, explicit_targets, store_local_output } = schedule.routing;
  const targets = [...(home_target ? [home_target] : []), ...(explicit_targets ?? [])];
  if (store_local_output) targets.push(LOCAL_LOG);
  return [...new Map(targets.map((target) => [targetKey(target), target])).values()];
}

/** Use the order of the schedule for Edit and the order of each run for its history. Paths and queries can contain keys. */
export function webAddresses(targets: DeliveryTarget[]): string[] {
  return [...new Set(targets.flatMap((target) => target.kind === "webhook" ? [target.url] : []))];
}

export function destinationWords(target: DeliveryTarget, addresses: string[] = []): string {
  if (target.kind === "channel") return `${channelName(target.integration)} · ${target.conversation} via ${target.account}`;
  if (target.kind === "surface") return `surface ${target.surface_id}`;
  if (target.kind === "local_storage") return "the gateway’s own log";
  const host = URL.canParse(target.url) ? new URL(target.url).host : "invalid address";
  const index = addresses.indexOf(target.url);
  return index < 0 ? host : `${host} (web address ${index + 1})`;
}

/** How sending to one destination went, and why where it did not arrive. */
export function deliveryWords(delivery: RunDelivery, addresses: string[] = []): string {
  const to = destinationWords(delivery.target, addresses);
  if (delivery.status === "sent") return `Sent to ${to}`;
  if (delivery.status === "not_sent") return `Not sent to ${to}, which takes no messages`;
  if (delivery.status === "sending") return `Being sent to ${to}`;
  if (delivery.status === "waiting") {
    return delivery.partly_received
      ? `Only the first part was sent to ${to}. Send again sends the rest.`
      : `Not sent to ${to} yet`;
  }
  if (delivery.status === "uncertain") {
    return `May have reached ${to}${problemWords(delivery)} Check there before sending it again.${partWords(delivery)}`;
  }
  return `Could not be sent to ${to}${problemWords(delivery)}${partWords(delivery)}`;
}

/** Whether a destination still lacks what a run was to send it, or may. */
export function canSendAgain({ status }: RunDelivery): boolean {
  return status === "failed" || status === "waiting" || status === "uncertain";
}

/**
 * Where Send again goes when a run lacks more than one destination, and which
 * it leaves; null when there is nothing to choose between.
 */
export function sendAgainWords(deliveries: RunDelivery[], addresses: string[] = []): string | null {
  const lacking = deliveries.filter(canSendAgain);
  if (lacking.length < 2 || !lacking.some((one) => one.next_to_send)) return null;
  const named = (next: boolean) =>
    new Intl.ListFormat("en-GB").format(
      lacking.filter((one) => Boolean(one.next_to_send) === next).map(({ target }) => destinationWords(target, addresses)),
    );
  const left = named(false);
  return `Send again goes to ${named(true)}.${left ? ` It leaves out ${left}, which may have it already, until nothing else is left to send.` : ""}`;
}

/** What a schedule last sent that did not arrive or may not have, and why; null when all of it did. */
export function undeliveredWords(schedule: Schedule, subject = "it"): string | null {
  const missed = schedule.undelivered?.deliveries ?? [];
  if (missed.length === 0) return null;
  const addresses = webAddresses(scheduleDestinations(schedule));
  return missed
    .map((delivery) => {
      const to = destinationWords(delivery.target, addresses);
      if (delivery.status === "waiting") {
        return delivery.partly_received
          ? `Only the first part of what ${subject} last had to send has reached ${to}.`
          : `What ${subject} last had to send has not been sent to ${to} yet.`;
      }
      const reached = delivery.status === "uncertain" ? "may not have reached" : "did not reach";
      if (delivery.partly_received) {
        return `The first part of what ${subject} last sent reached ${to}. The rest ${reached} it${problemWords(delivery)}`;
      }
      return `What ${subject} last sent ${reached} ${to}${problemWords(delivery)}`;
    })
    .join(" ");
}

function partWords(delivery: RunDelivery): string {
  return delivery.partly_received ? " The first part arrived. Send again sends the rest." : "";
}

function problemWords(delivery: RunDelivery): string {
  const problem = delivery.problem?.trim().replace(/\.$/, "");
  return problem ? `: ${problem}.` : ".";
}

export function scheduleStatusWords(schedule: Schedule): string {
  if (schedule.status === "paused") return "Paused";
  if (schedule.status === "completed") return "Finished";
  return "Active";
}

export function scheduleRegister(schedule: Schedule): Register {
  return schedule.status === "active" ? "calm" : "not-yet";
}

export function scriptWords(script: ScheduleScript): string {
  return script.then === "deliver_output" ? "Runs script only (does not wake agent)" : "Runs script first, then wakes agent if needed";
}

const SCRIPT_RESULT_WORDS: Record<ScriptResult, string> = {
  nothing_to_do: "found nothing to do",
  wake_agent: "finished",
  done: "completed",
  failed: "failed",
  stopped: "stopped before finishing",
};

/** When a script last ran and what came of it: "11 Dec 2026, 14:00, found nothing to do". */
export function scriptRunWords(run: ScriptRun): string {
  return `${momentWords(run.started_at)}, ${run.result ? SCRIPT_RESULT_WORDS[run.result] : "still running"}`;
}

/**
 * Said of a run whose script ended well and whose agent then started. A
 * script wakes the agent by not saying there is nothing to do, whatever it
 * wrote, so nothing here says that it found anything.
 */
export const SCRIPT_WOKE_AGENT = "The script ran first and did not say there was nothing to do, so the agent was woken.";

/**
 * What the check came to on a run it did not skip. A run also goes ahead
 * where the check's reply could not be read, and the gateway's reasoning
 * then says so, so this never says the check passed.
 */
export function checkWords(gate: GateDecision): string {
  return `The check did not skip this run. ${gate.reasoning.trim()}`;
}

/** What a script wrote, errors and all; empty when it wrote nothing. */
export function scriptWrote(run: ScriptRun): string {
  return [run.output, run.errors].map((text) => text.trim()).filter(Boolean).join("\n");
}

/** Why a schedule's script is failing; null when it is not, or has been changed since it failed. */
export function scriptTrouble(schedule: Schedule): string | null {
  const { script, last_script_run: last } = schedule;
  if (!script || last?.result !== "failed") return null;
  const unchanged =
    last.script.command === script.command &&
    last.script.then === script.then &&
    (last.script.timeout_secs ?? null) === (script.timeout_secs ?? null) &&
    (last.script.needs ?? []).join("\n") === (script.needs ?? []).join("\n");
  return unchanged ? (last.problem ?? "No reason recorded.") : null;
}

/** Whether a run is at its script, which comes before anything else it does. */
export function atItsScript(run: ScheduleRun): boolean {
  return run.state === "pending" && Boolean(run.script) && !run.script?.result;
}

/** Whether a script running for this schedule can be stopped. */
export function scriptRunning(schedule: Schedule): boolean {
  return Boolean(schedule.last_script_run) && !schedule.last_script_run?.result;
}

const RUN_STATE_WORDS: Record<ScheduleRun["state"], string> = {
  pending: "Waiting to start",
  running: "Running",
  completed: "Finished",
  completed_empty: "Finished, nothing said",
  failed: "Failed",
  stopped: "Stopped",
  skipped: "Skipped",
};

export function runStateWords(run: ScheduleRun): string {
  return atItsScript(run) ? "Running its script" : RUN_STATE_WORDS[run.state];
}

/** What came of asking for a run now: a run goes on after the answer, so only one that never began has an outcome to tell. */
export function runNowWords(run: ScheduleRun): string {
  if (run.state === "pending") return `${runStateWords(run)}.`;
  if (run.state === "skipped") return `The run was skipped. ${runOutcomeWords(run)}`;
  if (run.state === "stopped") return runOutcomeWords(run);
  if (run.state === "failed") return `The run failed. ${runOutcomeWords(run)}`;
  return "Run started.";
}

export function runRegister(run: ScheduleRun): Register {
  if (run.state === "completed" || run.state === "completed_empty") return "calm";
  if (run.state === "failed") return "trouble";
  if (run.state === "running" || atItsScript(run)) return "in-motion";
  return "not-yet";
}

const RUN_TRIGGER_WORDS: Record<ScheduleRun["trigger"], string> = {
  manual: "Manual run",
  agent: "Started by an agent",
  tick: "Scheduled run",
};

/** What started a run. */
export function runTriggerWords(run: Pick<ScheduleRun, "trigger">): string {
  return RUN_TRIGGER_WORDS[run.trigger];
}

/** Swage looks for what is due several times a second, so a run this far behind its time was held up. */
const LATE_MS = 60_000;

/** When a run was due, where it began well after that; null where it began on time or nothing set its time. */
export function runDueWords(run: Pick<ScheduleRun, "scheduled_for" | "created_at">): string | null {
  if (!run.scheduled_for) return null;
  const late = Date.parse(run.created_at) - Date.parse(run.scheduled_for);
  return late >= LATE_MS ? `Due ${momentWords(run.scheduled_for)}` : null;
}

/** What a run came to: what it said, why it failed, or why it was skipped. */
export function runOutcomeWords(run: ScheduleRun): string {
  if (run.state === "failed") return run.error_message ?? "The run failed with no reason recorded.";
  if (run.state === "stopped") return run.error_message ?? "Its script was stopped before it finished.";
  if (run.state === "skipped") {
    if (run.skip_reason === "script") return "The script found nothing to do.";
    return run.skip_reason === "gate"
      ? run.gate?.reasoning?.trim() || "The check found nothing to do."
      : "Previous run was still running.";
  }
  if (run.state === "completed_empty" && run.script?.script.then === "deliver_output") {
    return "The script had nothing to send.";
  }
  if (run.state === "completed_empty") return "The agent finished without writing a reply.";
  return run.output_text ?? "";
}
