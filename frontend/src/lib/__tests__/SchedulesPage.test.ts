// @vitest-environment jsdom
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { buttonContaining, findButtonContaining } from "./fixtures/buttons";
import { mount, unmount, type ComponentProps } from "svelte";

import { ApiError } from "../api/error";
import SchedulesPage from "../components/SchedulesPage.svelte";
import * as workflowApi from "../api/workflows";
import * as operatorApi from "../api/operator";
import * as agentDefinitionsApi from "../api/agent-definitions";
import * as channelsApi from "../api/channels";
import * as sessionsApi from "../api/sessions";
import * as generated from "../protocol/client";
import type { ApprovalSummary } from "../protocol/ApprovalSummary";
import type { ChannelLinkResponse } from "../protocol/ChannelLinkResponse";
import type { RecentSession } from "../protocol/RecentSession";
import type { Schedule } from "../protocol/Schedule";
import type { ScheduleRun } from "../protocol/ScheduleRun";
import type { ScriptRun } from "../protocol/ScriptRun";
import type { ServerEvent } from "../types";
import { UNSETTLED_RUN_REFRESH_MS } from "../one-shot-runs";
import { browserTimeZone } from "../person-time-zone";
import { momentWords } from "../schedule-words";
import { makeSchedule } from "./fixtures/schedules";
import { makeAgentDefinition } from "./fixtures/agent-definitions";

// The gateway's signals, handed to whatever the mounted page registered.
const gatewaySignals: ((event: ServerEvent) => void)[] = [];

vi.mock("../api/work-surface", () => ({
  openSharedWorkSurfaceChannel: () => ({
    onSignal: (handler: (event: ServerEvent) => void) => gatewaySignals.push(handler),
    onReconnect: () => {},
    close: () => { gatewaySignals.length = 0; },
  }),
}));

vi.mock("../api/workflows", () => ({
  createSchedule: vi.fn(),
}));

vi.mock("../api/operator", () => ({
  listSchedules: vi.fn(),
  triggerSchedule: vi.fn(),
  pauseSchedule: vi.fn(),
  resumeSchedule: vi.fn(),
  stopScheduleScript: vi.fn(),
  sendScheduleRunAgain: vi.fn(),
  fetchScheduleRuns: vi.fn(),
  updateSchedule: vi.fn(),
  deleteSchedule: vi.fn(),
}));

vi.mock("../protocol/client", () => ({ listPendingQuestions: vi.fn() }));

vi.mock("../api/agent-definitions", () => ({
  listEffectiveAgentDefinitions: vi.fn(),
}));

vi.mock("../api/channels", () => ({
  listChannelLinks: vi.fn(),
}));

vi.mock("../api/sessions", () => ({
  listRecentSessions: vi.fn(),
}));

type MountedComponent = ReturnType<typeof mount>;

// jsdom lays nothing out, so it has no scrollIntoView; opening the form calls it.
const scrollIntoView = vi.fn();
beforeAll(() => {
  Object.defineProperty(Element.prototype, "scrollIntoView", { configurable: true, value: scrollIntoView });
});
afterAll(() => {
  Reflect.deleteProperty(Element.prototype, "scrollIntoView");
});

async function flushUi(): Promise<void> {
  for (let attempt = 0; attempt < 8; attempt += 1) {
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

function setFieldValue(field: HTMLInputElement | HTMLTextAreaElement, value: string): void {
  field.value = value;
  field.dispatchEvent(new Event("input", { bubbles: true }));
}

/** The form field whose label starts with the given words. */
function fieldLabelled(words: string): HTMLInputElement | HTMLTextAreaElement {
  const label = [...document.querySelectorAll("label")].find((candidate) =>
    candidate.textContent?.trim().startsWith(words),
  );
  const control = label?.control;
  if (!(control instanceof HTMLInputElement || control instanceof HTMLTextAreaElement)) {
    throw new Error(`No field labelled: ${words}`);
  }
  return control;
}

function chooseTimeZone(zone: string): void {
  const select = document.querySelector<HTMLSelectElement>("#schedule-time-zone")!;
  select.value = zone;
  select.dispatchEvent(new Event("change", { bubbles: true }));
}

/** The switch named by the element its aria-labelledby points at. */
function switchNamed(words: string): HTMLElement {
  const control = [...document.querySelectorAll<HTMLElement>('[role="switch"]')].find((candidate) => {
    const labelId = candidate.getAttribute("aria-labelledby");
    return labelId && document.getElementById(labelId)?.textContent?.trim().startsWith(words);
  });
  if (!control) throw new Error(`No switch named: ${words}`);
  return control;
}

/** Each schedule in the page's list of schedules. */
function scheduleItems(): HTMLLIElement[] {
  return [...document.querySelectorAll<HTMLLIElement>('ul[aria-label="Schedules"] > li')];
}

function scheduleItem(instruction: string): HTMLLIElement {
  const item = scheduleItems().find((candidate) => candidate.textContent?.includes(instruction));
  if (!item) throw new Error(`No schedule listed for: ${instruction}`);
  return item;
}

/** The value a schedule states for one of its facts ("When", "Where", "Made by", ...). */
function fact(item: Element, term: string): string | undefined {
  const entry = [...item.querySelectorAll("dl dt")].find((dt) => dt.textContent?.trim() === term);
  return entry?.nextElementSibling?.textContent?.trim();
}

/** The status shown beside a schedule's instruction. */
function statusOf(item: Element): string | undefined {
  return item.querySelector(".schedule-top .badge")?.textContent?.trim();
}

function buttonIn(item: Element, name: string): HTMLButtonElement | undefined {
  return [...item.querySelectorAll("button")].find((button) => button.textContent?.trim() === name);
}

const SCHEDULE: Schedule = makeSchedule({ gate: { model: "cheap", criteria: null } });

const RUN: ScheduleRun = {
  id: "run-1",
  schedule_id: "schedule-1",
  trigger: "manual",
  state: "completed",
  skip_reason: null,
  scheduled_for: null,
  session_id: "session-1",
  session_deleted: false,
  turn_id: "turn-1",
  gate: null,
  output_text: "did the thing",
  error_message: null,
  created_at: "2026-01-01T00:30:00Z",
  started_at: "2026-01-01T00:30:00Z",
  completed_at: "2026-01-01T00:30:05Z",
};

const LINK: ChannelLinkResponse = {
  integration: "telegram",
  account: "bot",
  conversation: "42",
  topic_id: "topic-1",
  agent_id: "gateway",
  linked_at: "2026-01-01T00:00:00Z",
  updated_at: "2026-01-01T00:00:00Z",
};

const TELEGRAM = { kind: "channel", integration: "telegram", account: "bot", conversation: "42" } as const;

const EMPTY_RUN: ScheduleRun = {
  ...RUN,
  id: "run-empty",
  state: "completed_empty",
  output_text: "",
};

describe("SchedulesPage", () => {
  let component: MountedComponent | undefined;

  beforeEach(() => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [SCHEDULE] });
    vi.mocked(generated.listPendingQuestions).mockResolvedValue({ approvals: [] });
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({ runs: [RUN] });
    vi.mocked(operatorApi.triggerSchedule).mockResolvedValue({
      run: { ...RUN, id: "run-2" },
    });
    vi.mocked(operatorApi.pauseSchedule).mockResolvedValue(undefined);
    vi.mocked(operatorApi.resumeSchedule).mockResolvedValue(undefined);
    vi.mocked(operatorApi.updateSchedule).mockResolvedValue(undefined);
    vi.mocked(operatorApi.deleteSchedule).mockResolvedValue(undefined);
    vi.mocked(operatorApi.sendScheduleRunAgain).mockResolvedValue(undefined);
    vi.mocked(channelsApi.listChannelLinks).mockResolvedValue([LINK]);
    vi.mocked(agentDefinitionsApi.listEffectiveAgentDefinitions).mockResolvedValue([
      makeAgentDefinition("gateway", "built_in"),
    ]);
  });

  afterEach(() => {
    if (component) {
      unmount(component);
      component = undefined;
    }
    while (document.body.firstChild) {
      document.body.removeChild(document.body.firstChild);
    }
    vi.clearAllMocks();
  });

  function render(props: Partial<ComponentProps<typeof SchedulesPage>> = {}): void {
    component = mount(SchedulesPage, {
      target: document.body,
      props: { topicId: "topic-1", ...props },
    });
  }

  it("shows the full cron expression and its clock on a saved schedule", async () => {
    const cron = "0 30 9 * * Mon-Fri *";
    const weekdays = makeSchedule({ spec: { kind: "cron", cron } });
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [weekdays] });
    render();
    await flushUi();
    const when = fact(scheduleItem(weekdays.message), "When");
    expect(when).toContain(cron);
    expect(when).toContain("UTC");
  });

  it("makes a schedule for set times by the person's own clock unless they choose another", async () => {
    vi.mocked(workflowApi.createSchedule).mockResolvedValue(SCHEDULE);
    render();
    await flushUi();
    for (const chosen of [undefined, "Asia/Tokyo"]) {
      vi.mocked(workflowApi.createSchedule).mockClear();
      buttonContaining("New schedule").click();
      await flushUi();
      setFieldValue(fieldLabelled("Instruction"), "Write the morning report.");
      buttonContaining("At set times").click();
      await flushUi();
      setFieldValue(document.querySelector<HTMLInputElement>('input[aria-label="Cron expression"]')!, "0 0 9 * * *");
      if (chosen) chooseTimeZone(chosen);
      await flushUi();
      buttonContaining("Create schedule").click();
      await flushUi();
      expect(vi.mocked(workflowApi.createSchedule).mock.calls[0]?.[0].spec).toEqual({
        kind: "cron", cron: "0 0 9 * * *", time_zone: chosen ?? browserTimeZone(),
      });
    }
  });

  it("keeps a schedule made before on UTC while its cron expression is changed", async () => {
    const daily = makeSchedule({ spec: { kind: "cron", cron: "0 0 9 * * *" } });
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [daily] });
    render();
    await flushUi();
    buttonIn(scheduleItem(daily.message), "Edit")!.click();
    await flushUi();
    expect(document.querySelector<HTMLSelectElement>("#schedule-time-zone")!.value).toBe("UTC");
    setFieldValue(document.querySelector<HTMLInputElement>('input[aria-label="Cron expression"]')!, "0 0 10 * * *");
    buttonContaining("Save changes").click();
    await flushUi();
    expect(operatorApi.updateSchedule).toHaveBeenCalledWith(daily.id, {
      expected_updated_at: daily.updated_at, spec: { kind: "cron", cron: "0 0 10 * * *", time_zone: "UTC" },
    });
  });

  it("moves a schedule to another time zone without its expression being typed again", async () => {
    const daily = makeSchedule({ spec: { kind: "cron", cron: "0 0 9 * * *", times: 5 }, times_left: 2 });
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [daily] });
    render();
    await flushUi();
    buttonIn(scheduleItem(daily.message), "Edit")!.click();
    await flushUi();
    chooseTimeZone("Europe/London");
    buttonContaining("Save changes").click();
    await flushUi();
    expect(operatorApi.updateSchedule).toHaveBeenCalledWith(daily.id, {
      expected_updated_at: daily.updated_at,
      spec: { kind: "cron", cron: "0 0 9 * * *", time_zone: "Europe/London", times: 5 },
    });
  });

  it("starts a schedule again once it has made all its runs", async () => {
    const finished = makeSchedule({
      status: "completed", spec: { kind: "interval", every: "every 1 hour", times: 3 }, times_left: 0, next_run_at: null,
    });
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [finished] });
    render();
    await flushUi();
    expect(statusOf(scheduleItem(finished.message))).toBe("Finished");
    buttonIn(scheduleItem(finished.message), "Start again")!.click();
    await flushUi();
    expect(operatorApi.resumeSchedule).toHaveBeenCalledWith(finished.id);
  });

  it("makes a schedule that stops after a number of runs, and shows how many are left", async () => {
    const counted = makeSchedule({ spec: { kind: "interval", every: "every 1 hour", times: 3 }, times_left: 2 });
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [counted] });
    vi.mocked(workflowApi.createSchedule).mockResolvedValue(counted);
    render();
    await flushUi();
    expect(fact(scheduleItem(counted.message), "When")).toContain("3 times");
    expect(fact(scheduleItem(counted.message), "Runs left")).toBe("2");

    buttonContaining("New schedule").click();
    await flushUi();
    setFieldValue(fieldLabelled("Instruction"), "Check the queue.");
    setFieldValue(fieldLabelled("Stop after"), "0");
    buttonContaining("Create schedule").click();
    await flushUi();
    expect(workflowApi.createSchedule).not.toHaveBeenCalled();
    expect(document.querySelector("form [role='alert']")?.textContent).toContain("1 or more");

    setFieldValue(fieldLabelled("Stop after"), "3");
    buttonContaining("Create schedule").click();
    await flushUi();
    expect(vi.mocked(workflowApi.createSchedule).mock.calls[0]?.[0].spec).toEqual({
      kind: "interval", every: "every 1 hour", times: 3,
    });
  });

  it("keeps the form opened while another save finishes", async () => {
    const other = makeSchedule({ id: "other", message: "Other instructions" });
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [SCHEDULE, other] });
    const save = Promise.withResolvers<void>();
    vi.mocked(operatorApi.updateSchedule).mockReturnValueOnce(save.promise);
    render();
    await flushUi();
    buttonIn(scheduleItem(SCHEDULE.message), "Edit")!.click();
    await flushUi();
    setFieldValue(fieldLabelled("Instruction"), "First edit");
    buttonContaining("Save changes").click();
    await flushUi();
    buttonIn(scheduleItem(other.message), "Edit")!.click();
    await flushUi();
    setFieldValue(fieldLabelled("Instruction"), "Unfinished draft");
    save.resolve();
    await flushUi();
    expect(fieldLabelled("Instruction").value).toBe("Unfinished draft");
  });

  it("shows a pending manual run even if refreshing the schedule list fails", async () => {
    vi.mocked(operatorApi.triggerSchedule).mockResolvedValueOnce({ run: { ...RUN, state: "pending" } });
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValueOnce({ runs: [{ ...RUN, state: "pending" }] });
    render();
    await flushUi();
    vi.mocked(operatorApi.listSchedules).mockRejectedValueOnce(new Error("List unavailable"));
    const item = scheduleItem(SCHEDULE.message);
    buttonIn(item, "Run now")!.click();
    await flushUi();
    expect(document.querySelector('[role="status"]')?.textContent).toMatch(/waiting/i);
    expect(item.querySelector("ol")?.textContent).toContain("Waiting to start");
    expect(document.body.textContent).toContain("List unavailable");
  });

  it("uses the instructions for a check with only whitespace as its condition", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [
      { ...SCHEDULE, gate: { model: "cheap", criteria: "   " } },
    ] });
    render();
    await flushUi();
    expect(fact(scheduleItem(SCHEDULE.message), "Check")).toContain("from the instructions");
  });

  it("retries the agents for a topic after leaving it during a failed read", async () => {
    const read = Promise.withResolvers<ReturnType<typeof makeAgentDefinition>[]>();
    vi.mocked(agentDefinitionsApi.listEffectiveAgentDefinitions)
      .mockImplementation((scope) => scope === "other" ? read.promise : Promise.resolve([makeAgentDefinition("gateway", "built_in")]));
    render({ topics: [{ id: "other", name: "Other", slug: "other", description: "", created_at: "" }] });
    await flushUi();
    buttonContaining("New schedule").click();
    await flushUi();
    const topic = document.querySelector<HTMLSelectElement>("form select:not([aria-label])")!;
    const choose = async (id: string) => {
      topic.value = id;
      topic.dispatchEvent(new Event("change", { bubbles: true }));
      await flushUi();
    };
    await choose("other");
    await choose("");
    read.reject(new Error("Read failed"));
    await flushUi();
    vi.mocked(agentDefinitionsApi.listEffectiveAgentDefinitions)
      .mockResolvedValue([makeAgentDefinition("writer", "topic", { display_name: "Reporter" })]);
    await choose("other");
    expect(document.querySelector("form")?.textContent).toContain("Reporter");
  });

  it("keeps the draft and reads the latest schedule when a save conflicts at the gateway", async () => {
    render();
    await flushUi();
    buttonIn(scheduleItem(SCHEDULE.message), "Edit")!.click();
    await flushUi();
    setFieldValue(fieldLabelled("Instruction"), "My draft");
    vi.mocked(operatorApi.updateSchedule).mockRejectedValueOnce(new ApiError(409, "conflict", "Superseded"));
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [
      { ...SCHEDULE, message: "Their edit", updated_at: "2026-03-01T00:00:00Z" },
    ] });
    buttonContaining("Save changes").click();
    await flushUi();
    expect(fieldLabelled("Instruction").value).toBe("My draft");
    expect(document.querySelector("form [role=alert]")?.textContent).toMatch(/reopen/i);
    expect(scheduleItem("Their edit")).toBeTruthy();
  });

  it("keeps a paused draft for review when another tab resumes the schedule", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{ ...SCHEDULE, status: "paused" }] });
    render();
    await flushUi();
    buttonIn(scheduleItem(SCHEDULE.message), "Edit")!.click();
    await flushUi();
    setFieldValue(fieldLabelled("Instruction"), "My draft");
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [
      { ...SCHEDULE, status: "active", updated_at: "2026-03-01T00:00:00Z" },
    ] });
    for (const signal of gatewaySignals) signal({ type: "schedules_changed" });
    await flushUi();
    buttonContaining("Save changes").click();
    await flushUi();
    expect(operatorApi.updateSchedule).not.toHaveBeenCalled();
    expect(fieldLabelled("Instruction").value).toBe("My draft");
    expect(document.querySelector("form [role=alert]")?.textContent).toMatch(/paused|resumed/i);
  });

  it("does not replace someone else's change to the instructions while editing", async () => {
    render();
    await flushUi();
    buttonIn(scheduleItem(SCHEDULE.message), "Edit")!.click();
    await flushUi();
    setFieldValue(fieldLabelled("Instruction"), "My draft");
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [
      { ...SCHEDULE, message: "Their edit", updated_at: "2026-03-01T00:00:00Z" },
    ] });
    for (const signal of gatewaySignals) signal({ type: "schedules_changed" });
    await flushUi();
    buttonContaining("Save changes").click();
    await flushUi();
    expect(operatorApi.updateSchedule).not.toHaveBeenCalled();
    expect(fieldLabelled("Instruction").value).toBe("My draft");
    expect(document.querySelector("form [role=alert]")?.textContent).toMatch(/changed/i);
  });

  it("offers what a schedule asked for and was refused, on that schedule", async () => {
    const other = makeSchedule({ id: "schedule-2", message: "Water the plants" });
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [SCHEDULE, other] });
    vi.mocked(generated.listPendingQuestions).mockResolvedValue({
      approvals: [{
        id: "q1", session_id: "session-1", agent_id: "gateway",
        subject: { kind: "location", path: "/srv/photos", access: "write" },
        offered: ["schedule", "once"], prompt: "Let the assistant read and change /srv/photos?",
        schedule_id: SCHEDULE.id,
      } as ApprovalSummary],
    });
    render();
    await flushUi();
    expect(generated.listPendingQuestions).toHaveBeenCalledWith(null, null, true);
    const asked = scheduleItem(SCHEDULE.message);
    expect(asked.textContent).toContain("Read and write /srv/photos");
    expect(buttonIn(scheduleItem("Water the plants"), "Allow after all")).toBeUndefined();
    buttonIn(asked, "Allow after all")!.click();
    await flushUi();
    expect(asked.textContent).toContain("Let the assistant read and change /srv/photos?");
  });

  it.each([false, true])("hides a paused schedule's next run while retaining an active schedule's (gated: %s)", async (gated) => {
    const nextRun = "2026-01-01T01:00:00Z";
    const paused = makeSchedule({
      id: "paused-schedule",
      message: "Paused reminder",
      status: "paused",
      spec: { kind: "interval", every: "every 1 minutes" },
      gate: gated ? { model: "cheap", criteria: null } : null,
      next_run_at: nextRun,
    });
    const active = {
      ...paused,
      id: "active-schedule",
      message: "Active reminder",
      status: "active" as const,
    };
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [paused, active] });
    render();
    await flushUi();

    const pausedItem = scheduleItem("Paused reminder");
    const activeItem = scheduleItem("Active reminder");
    expect(fact(activeItem, "Next run")).toBe(momentWords(nextRun));
    expect(fact(pausedItem, "Next run")).toBeUndefined();
    expect(pausedItem.textContent).not.toContain(momentWords(nextRun));
  });

  it("shows the whole of a schedule's check without editing it", async () => {
    const criteria = "There is a letter nobody has answered.\nLeave out the newsletters.";
    const checked = makeSchedule({
      id: "checked",
      message: "Answer the letters",
      gate: {
        model: "cheap",
        criteria,
        observations: [{ kind: "file", path: "inbox/today.txt" }, { kind: "file", path: "inbox/late.txt" }],
      },
    });
    const plain = makeSchedule({ id: "plain", message: "Water the plants", gate: { model: "cheap", criteria: null } });
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [checked, plain] });
    render();
    await flushUi();
    const check = fact(scheduleItem("Answer the letters"), "Check")!;
    for (const part of ["cheap", criteria, "inbox/today.txt", "inbox/late.txt"]) expect(check).toContain(part);
    expect(fact(scheduleItem("Water the plants"), "Check")).toContain("from the instructions");
  });

  it("lists schedules with their status and run history", async () => {
    render();
    await flushUi();

    expect(operatorApi.listSchedules).toHaveBeenCalled();
    const item = scheduleItem("Review the queue.");
    expect(statusOf(item)).toBe("Active");
    expect(fact(item, "When")).toBe("Every hour");

    const showRuns = buttonIn(item, "Show runs")!;
    expect(showRuns.getAttribute("aria-expanded")).toBe("false");
    showRuns.click();
    await flushUi();

    expect(operatorApi.fetchScheduleRuns).toHaveBeenCalledWith("schedule-1");
    expect(showRuns.getAttribute("aria-expanded")).toBe("true");
    const runs = item.querySelector('ol[aria-label="Runs of “Review the queue.”, newest first"]');
    expect(runs?.textContent).toContain("did the thing");
    expect(runs?.textContent).toContain("Manual run");
    expect(runs?.querySelector("a")?.getAttribute("href")).toBe("/conversations/session-1");

    buttonIn(item, "Hide runs")!.click();
    await flushUi();
    expect(item.querySelector("ol")).toBeNull();
  });

  it("reads the schedules again when the gateway says work began elsewhere", async () => {
    render();
    await flushUi();
    expect(statusOf(scheduleItem("Review the queue."))).toBe("Active");

    // The schedule fired on the gateway's clock and was paused by its own run.
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{ ...SCHEDULE, status: "paused" }] });
    for (const signal of gatewaySignals) signal({ type: "session_updated", session_id: "session-1" });
    await vi.waitFor(() => expect(statusOf(scheduleItem("Review the queue."))).toBe("Paused"));
    expect(operatorApi.listSchedules).toHaveBeenCalledTimes(2);

    // A signal about something a schedule cannot have started reads nothing.
    for (const signal of gatewaySignals) signal({ type: "surface_updated", session_id: "session-1", surface_id: "surface-1" } as ServerEvent);
    await flushUi();
    expect(operatorApi.listSchedules).toHaveBeenCalledTimes(2);
  });

  it("attributes each schedule to its creator", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({
      schedules: [
        SCHEDULE,
        {
          ...SCHEDULE,
          id: "schedule-2",
          message: "Agent sweep.",
          creator: { kind: "agent", agent_id: "researcher" },
        },
      ],
    });
    render();
    await flushUi();

    expect(fact(scheduleItem("Review the queue."), "Created by")).toBe("you");
    expect(fact(scheduleItem("Agent sweep."), "Created by")).toBe("the agent researcher");
  });

  it("names the maker in the topic that made the schedule, even when the same id runs it elsewhere", async () => {
    vi.mocked(agentDefinitionsApi.listEffectiveAgentDefinitions).mockResolvedValue([
      makeAgentDefinition("reader", "topic", { display_name: "News reader" }),
    ]);
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{
      ...SCHEDULE, session: { policy: "fresh", topic_id: "target", agent_id: "reader" },
      creator: { kind: "agent", agent_id: "reader" }, creator_display_name: "Book reader",
    }] });
    render();
    await flushUi();
    const item = scheduleItem(SCHEDULE.message);
    expect(fact(item, "Where")).toContain("News reader");
    expect(fact(item, "Created by")).toBe("the agent Book reader");
  });

  it("names agents by their display names where their definitions are known", async () => {
    vi.mocked(agentDefinitionsApi.listEffectiveAgentDefinitions).mockResolvedValue([
      makeAgentDefinition("gateway", "built_in", { display_name: "Assistant" }),
      makeAgentDefinition("researcher", "global", { display_name: "Researcher" }),
    ]);
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({
      schedules: [
        {
          ...SCHEDULE,
          session: { policy: "fresh", agent_id: "gateway" },
          creator_display_name: "Researcher",
          creator: { kind: "agent", agent_id: "researcher" },
        },
      ],
    });
    render();
    await flushUi();

    const item = scheduleItem("Review the queue.");
    expect(fact(item, "Where")).toBe("A new session each time, in General, as Assistant");
    expect(fact(item, "Created by")).toBe("the agent Researcher");
  });

  it("shows the complete fresh-session target from another selected topic", async () => {
    // Agent `gateway` creates a schedule that runs as a different agent.
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({
      schedules: [
        {
          ...SCHEDULE,
          session: { policy: "fresh", topic_id: "target-topic", agent_id: "researcher" },
          creator: { kind: "agent", agent_id: "gateway" },
        },
      ],
    });
    vi.mocked(agentDefinitionsApi.listEffectiveAgentDefinitions).mockResolvedValue([]);
    render({
      topicId: "viewing-topic",
      topics: [
        {
          id: "target-topic",
          name: "Research",
          slug: "research",
          description: "",
         
          created_at: "2026-01-01T00:00:00Z",
        },
      ],
    });
    await flushUi();

    // The execution target and creator are both explicit, even though this
    // schedule is being viewed from a different topic.
    const item = scheduleItem("Review the queue.");
    expect(fact(item, "Where")).toBe("A new session each time, in Research, as researcher");
    expect(fact(item, "Created by")).toBe("the agent gateway");
  });

  it("says a fresh-session target's topic no longer exists when it is not among the topics", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({
      schedules: [
        {
          ...SCHEDULE,
          session: { policy: "fresh", topic_id: "unknown-topic", agent_id: "gateway" },
        },
      ],
    });
    render({ topicId: "viewing-topic", topics: [] });
    await flushUi();

    expect(fact(scheduleItem("Review the queue."), "Where")).toBe(
      "A new session each time, in a topic that no longer exists, as gateway",
    );
  });

  it("links to the specific continuation-session target", async () => {
    const onNavigate = vi.fn();
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({
      schedules: [
        {
          ...SCHEDULE,
          session: { policy: "continuation", session_id: "session-target" },
        },
      ],
    });
    render({ topicId: "viewing-topic", onNavigate });
    await flushUi();

    const item = scheduleItem("Review the queue.");
    const link = [...item.querySelectorAll("a")].find((anchor) => anchor.textContent?.trim() === "Continues a session");
    expect(link?.getAttribute("href")).toBe("/conversations/session-target");
    link!.click();
    expect(onNavigate).toHaveBeenCalledWith("/conversations/session-target");
  });

  it("says a run's session was deleted in place of a link that would open nothing", async () => {
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({
      runs: [{ ...RUN, id: "run-gone", session_id: "session-gone", session_deleted: true }, RUN],
    });
    render();
    await flushUi();

    const item = scheduleItem("Review the queue.");
    buttonIn(item, "Show runs")!.click();
    await flushUi();

    const runs = [...item.querySelectorAll("ol .run")];
    expect(runs).toHaveLength(2);
    const gone = runs.filter((run) => run.textContent?.includes("Session deleted"));
    expect(gone).toHaveLength(1);
    expect(gone[0].querySelector("a")).toBeNull();
    // A run whose session is still there keeps its link, and only that one.
    const links = [...item.querySelectorAll("ol .run a")].map((link) => link.getAttribute("href"));
    expect(links).toEqual(["/conversations/session-1"]);
  });

  it("renders a reply in the runs list as sanitised Markdown", async () => {
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({
      runs: [{ ...RUN, output_text: "**Three** checks passed. <script>bad()</script>" }],
    });
    render();
    await flushUi();
    const item = scheduleItem("Review the queue.");
    item.querySelector<HTMLButtonElement>('button[aria-expanded="false"]')!.click();
    await flushUi();
    expect(item.querySelector(".run-outcome strong")?.textContent).toBe("Three");
    expect(item.querySelector(".run-outcome script")).toBeNull();
  });

  it("opens a session an agent's reply links to, as the conversation does", async () => {
    const child = "0f9e6b9a-3c58-4f7e-9d7a-5a8c1c2f4b10";
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({
      runs: [{ ...RUN, output_text: `Handed to [the reviewer](swage://session/${child}).` }],
    });
    const onNavigate = vi.fn();
    render({ onNavigate });
    await flushUi();
    const item = scheduleItem("Review the queue.");
    buttonIn(item, "Show runs")!.click();
    await flushUi();
    const link = item.querySelector<HTMLAnchorElement>(".run-outcome.reply a")!;
    expect(link.getAttribute("href")).toBe(`/conversations/${child}`);
    link.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, button: 0 }));
    expect(onNavigate).toHaveBeenCalledExactlyOnceWith(`/conversations/${child}`);
  });

  it("shows empty successful runs as a visible non-outcome", async () => {
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({ runs: [EMPTY_RUN] });
    render();
    await flushUi();

    const item = scheduleItem("Review the queue.");
    buttonIn(item, "Show runs")!.click();
    await flushUi();

    const runs = item.querySelector("ol");
    expect(runs?.textContent).toContain("Finished, nothing said");
    expect(runs?.textContent).toContain("The agent finished without writing a reply.");
  });

  it("distinguishes reading, a failed read and an empty history, then follows a gate skip", async () => {
    const read = Promise.withResolvers<{ runs: ScheduleRun[] }>();
    vi.mocked(operatorApi.fetchScheduleRuns).mockReturnValueOnce(read.promise).mockResolvedValueOnce({ runs: [] });
    render();
    await flushUi();
    const item = scheduleItem(SCHEDULE.message);
    buttonIn(item, "Show runs")!.click();
    await flushUi();
    expect(item.textContent).toContain("Loading runs");
    expect(item.textContent).not.toContain("It has not run yet");
    read.reject(new Error("History unavailable"));
    await flushUi();
    expect(item.textContent).toContain("History unavailable");
    expect(item.textContent).not.toContain("It has not run yet");
    buttonIn(item, "Reload runs")!.click();
    await flushUi();
    expect(item.textContent).toContain("It has not run yet");
    expect(item.textContent).not.toContain("History unavailable");

    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{ ...SCHEDULE, status: "paused" }] });
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({ runs: [{ ...RUN, state: "skipped", skip_reason: "gate" }] });
    for (const signal of gatewaySignals) signal({ type: "schedules_changed" });
    await flushUi();
    expect(statusOf(item)).toBe("Paused");
    expect(item.querySelector("ol")?.textContent).toContain("Skipped");
  });

  it("ignores an older history response that arrives after a schedule signal", async () => {
    const earlier = Promise.withResolvers<{ runs: ScheduleRun[] }>();
    vi.mocked(operatorApi.fetchScheduleRuns).mockReturnValueOnce(earlier.promise);
    render();
    await flushUi();
    const item = scheduleItem(SCHEDULE.message);
    buttonIn(item, "Show runs")!.click();
    for (const signal of gatewaySignals) signal({ type: "schedules_changed" });
    await flushUi();
    expect(item.textContent).toContain("did the thing");
    earlier.resolve({ runs: [] });
    await flushUi();
    expect(item.textContent).toContain("did the thing");
  });

  it("keeps following the run below an overlap skip", async () => {
    vi.useFakeTimers();
    try {
      const skip = { ...RUN, id: "newer", state: "skipped", skip_reason: "overlap" } as const;
      vi.mocked(operatorApi.fetchScheduleRuns)
        .mockResolvedValueOnce({ runs: [{ ...RUN, state: "running", output_text: null }, skip] })
        .mockResolvedValue({ runs: [RUN, skip] });
      render();
      await vi.advanceTimersByTimeAsync(0);
      const item = scheduleItem(SCHEDULE.message);
      buttonIn(item, "Show runs")!.click();
      await vi.advanceTimersByTimeAsync(0);
      expect(item.textContent).toContain("Running");
      await vi.advanceTimersByTimeAsync(UNSETTLED_RUN_REFRESH_MS);
      expect(item.textContent).toContain("did the thing");
      expect(item.textContent).not.toContain("Running");
    } finally {
      vi.useRealTimers();
    }
  });

  it.each([
    [null, "It has not run yet."],
    ["2026-01-01T00:00:00Z", "No runs remain in the history."],
  ] as const)("describes an empty history with last run %s", async (last_run_at, words) => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{ ...SCHEDULE, last_run_at }] });
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({ runs: [] });
    render();
    await flushUi();

    const item = scheduleItem("Review the queue.");
    buttonIn(item, "Show runs")!.click();
    await flushUi();

    expect(item.querySelector("ol")?.textContent?.trim()).toBe(words);
  });

  it("says when nothing is scheduled", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [] });
    render();
    await flushUi();

    expect(scheduleItems()).toHaveLength(0);
    expect(document.body.textContent).toContain("Nothing is scheduled");
  });

  it("shows why the schedules could not be read", async () => {
    vi.mocked(operatorApi.listSchedules).mockRejectedValue(new Error("gateway unreachable"));
    render();
    await flushUi();

    expect(document.querySelector('[role="alert"]')?.textContent).toContain("gateway unreachable");
    expect(document.body.textContent).not.toContain("Nothing is scheduled");
  });

  it("runs a schedule now through the trigger endpoint", async () => {
    render();
    await flushUi();

    const item = scheduleItem("Review the queue.");
    buttonIn(item, "Run now")!.click();
    await flushUi();

    expect(operatorApi.triggerSchedule).toHaveBeenCalledWith("schedule-1");
    expect(document.querySelector('[role="status"]')?.textContent).toContain("Run started.");
    expect(buttonIn(item, "Hide runs")).toBeDefined();
  });

  it.each([
    ["running", "Run started."],
    ["skipped", "The run was skipped."],
    ["failed", "The run failed."],
  ] as const)("says what came of asking for a run that is %s", async (state, words) => {
    vi.mocked(operatorApi.triggerSchedule).mockResolvedValueOnce({ run: { ...RUN, id: "run-2", state } });
    render();
    await flushUi();

    buttonIn(scheduleItem("Review the queue."), "Run now")!.click();
    await flushUi();

    expect(document.querySelector('[role="status"]')?.textContent).toContain(words);
  });

  it("pauses an active schedule and resumes a paused one", async () => {
    const paused = makeSchedule({ id: "paused-schedule", message: "Paused reminder", status: "paused" });
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [SCHEDULE, paused] });
    render();
    await flushUi();

    const active = scheduleItem("Review the queue.");
    expect(buttonIn(active, "Resume")).toBeUndefined();
    buttonIn(active, "Pause")!.click();
    await flushUi();
    expect(operatorApi.pauseSchedule).toHaveBeenCalledWith("schedule-1");

    const pausedItem = scheduleItem("Paused reminder");
    expect(statusOf(pausedItem)).toBe("Paused");
    expect(buttonIn(pausedItem, "Pause")).toBeUndefined();
    buttonIn(pausedItem, "Resume")!.click();
    await flushUi();
    expect(operatorApi.resumeSchedule).toHaveBeenCalledWith("paused-schedule");
    expect(operatorApi.listSchedules).toHaveBeenCalledTimes(3);
  });

  it("deletes a schedule only once the deletion is confirmed", async () => {
    render();
    await flushUi();

    const item = scheduleItem("Review the queue.");
    buttonIn(item, "Delete")!.click();
    await flushUi();
    expect(operatorApi.deleteSchedule).not.toHaveBeenCalled();
    const confirm = item.querySelector('[role="group"][aria-label="Delete this schedule"]');
    expect(confirm?.textContent).toContain("Delete this schedule and its run history?");

    buttonIn(confirm!, "Cancel")!.click();
    await flushUi();
    expect(item.querySelector('[aria-label="Delete this schedule"]')).toBeNull();
    expect(operatorApi.deleteSchedule).not.toHaveBeenCalled();

    buttonIn(item, "Delete")!.click();
    await flushUi();
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [] });
    buttonIn(item.querySelector('[aria-label="Delete this schedule"]')!, "Delete")!.click();
    await flushUi();

    expect(operatorApi.deleteSchedule).toHaveBeenCalledWith("schedule-1");
    expect(document.querySelector('[role="status"]')?.textContent).toContain("Schedule deleted.");
    expect(scheduleItems()).toHaveLength(0);
  });

  it("shows why an action on a schedule did not go through", async () => {
    vi.mocked(operatorApi.pauseSchedule).mockRejectedValue(new Error("schedule is locked"));
    render();
    await flushUi();

    buttonIn(scheduleItem("Review the queue."), "Pause")!.click();
    await flushUi();

    expect(document.querySelector('[role="alert"]')?.textContent).toContain("schedule is locked");
  });

  it("creates a fresh schedule without a topic from the general scope", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [] });
    vi.mocked(workflowApi.createSchedule).mockResolvedValue(SCHEDULE);
    render({ topicId: null });
    await flushUi();

    buttonContaining("New schedule").click();
    await flushUi();
    expect(document.activeElement).toBe(fieldLabelled("Instruction"));
    expect(scrollIntoView).toHaveBeenCalled();
    setFieldValue(fieldLabelled("Instruction"), "Check the queue.");
    buttonContaining("Create schedule").click();
    await flushUi();

    expect(agentDefinitionsApi.listEffectiveAgentDefinitions).toHaveBeenLastCalledWith(null);
    const request = vi.mocked(workflowApi.createSchedule).mock.calls[0]?.[0];
    expect(request?.message).toBe("Check the queue.");
    expect(request?.spec).toEqual({ kind: "interval", every: "every 1 hour" });
    expect(request?.session).toEqual({ policy: "fresh", agent_id: "gateway" });
    expect(request?.gate).toBeNull();
    expect(document.querySelector('[role="status"]')?.textContent).toContain(
      `Schedule created. First run: ${momentWords(SCHEDULE.next_run_at!)}.`,
    );
    expect(document.querySelector("form")).toBeNull();
  });

  it("starts a new schedule's sessions in the page's topic", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [] });
    vi.mocked(workflowApi.createSchedule).mockResolvedValue(SCHEDULE);
    render({
      topicId: "topic-1",
      topics: [
        { id: "topic-1", name: "Work", slug: "work", description: "", created_at: "2026-01-01T00:00:00Z" },
      ],
    });
    await flushUi();

    buttonContaining("New schedule").click();
    await flushUi();
    setFieldValue(fieldLabelled("Instruction"), "Check the queue.");
    buttonContaining("Create schedule").click();
    await flushUi();

    expect(agentDefinitionsApi.listEffectiveAgentDefinitions).toHaveBeenCalledWith("topic-1");
    const request = vi.mocked(workflowApi.createSchedule).mock.calls[0]?.[0];
    expect(request?.session).toEqual({ policy: "fresh", topic_id: "topic-1", agent_id: "gateway" });
  });

  it("blocks a schedule with no instruction before submitting", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [] });
    render();
    await flushUi();

    buttonContaining("New schedule").click();
    await flushUi();
    buttonContaining("Create schedule").click();
    await flushUi();

    expect(workflowApi.createSchedule).not.toHaveBeenCalled();
    expect(document.querySelector("form [role='alert']")?.textContent).toContain(
      "Enter instructions for the agent.",
    );
  });

  it("sends the files a gate should look at, one per line, relative to the workspace", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [] });
    vi.mocked(workflowApi.createSchedule).mockResolvedValue(SCHEDULE);
    render();
    await flushUi();

    buttonContaining("New schedule").click();
    await flushUi();
    setFieldValue(fieldLabelled("Instruction"), "Work the inbox.");
    const gateToggle = switchNamed("Check first");
    expect(gateToggle.getAttribute("aria-checked")).toBe("false");
    gateToggle.click();
    await flushUi();
    expect(gateToggle.getAttribute("aria-checked")).toBe("true");
    setFieldValue(fieldLabelled("Model"), "cheap");
    setFieldValue(fieldLabelled("Files it reads before deciding"), "inbox/todo.txt\n\n  notes.md  \n");
    buttonContaining("Create schedule").click();
    await flushUi();

    const request = vi.mocked(workflowApi.createSchedule).mock.calls[0]?.[0];
    expect(request?.gate).toEqual({
      model: "cheap",
      criteria: null,
      observations: [
        { kind: "file", path: "inbox/todo.txt" },
        { kind: "file", path: "notes.md" },
      ],
    });
  });

  it("shows a gate's declaration flags on its schedule, so unobserved criteria are visible before the first fire", async () => {
    const message =
      "This gate declares no files to observe, so its criteria are decided against the schedule's own record alone.";
    const flagged = makeSchedule({
      id: "flagged",
      message: "Work the inbox.",
      gate: { model: "cheap", criteria: "run only when inbox/todo.txt is non-empty" },
      gate_warnings: [{ kind: "unobserved_criteria", message }],
    });
    const seeing = makeSchedule({
      id: "seeing",
      message: "Watch the inbox.",
      gate: {
        model: "cheap",
        criteria: "run only when inbox/todo.txt is non-empty",
        observations: [{ kind: "file", path: "inbox/todo.txt" }],
      },
    });
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [flagged, seeing] });
    render();
    await flushUi();

    const flaggedItem = scheduleItem("Work the inbox.");
    const seeingItem = scheduleItem("Watch the inbox.");
    expect(flaggedItem.querySelector('[role="note"]')?.textContent?.trim()).toBe(message);
    expect(seeingItem.querySelector('[role="note"]')).toBeNull();
  });

  it("blocks a ticked gate with a blank model before submitting", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [] });
    render();
    await flushUi();

    buttonContaining("New schedule").click();
    await flushUi();
    setFieldValue(fieldLabelled("Instruction"), "Do a thing.");
    switchNamed("Check first").click();
    await flushUi();
    buttonContaining("Create schedule").click();
    await flushUi();

    expect(workflowApi.createSchedule).not.toHaveBeenCalled();
    expect(document.body.textContent).toContain("Enter a model for the check, or turn the check off.");
  });

  it("makes a schedule whose script can wake the agent or be the whole job", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [] });
    vi.mocked(workflowApi.createSchedule).mockResolvedValue(SCHEDULE);
    render();
    await flushUi();

    buttonContaining("New schedule").click();
    await flushUi();
    setFieldValue(fieldLabelled("Instruction"), "Work the inbox.");
    switchNamed("Check first").click();
    await flushUi();
    setFieldValue(fieldLabelled("Model"), "cheap");
    switchNamed("Run a script first").click();
    await flushUi();
    buttonContaining("Create schedule").click();
    await flushUi();
    expect(workflowApi.createSchedule).not.toHaveBeenCalled();
    expect(document.querySelector("form [role='alert']")?.textContent).toContain("Enter a script, or turn it off.");

    setFieldValue(fieldLabelled("Script"), "cd inbox\nls");
    setFieldValue(fieldLabelled("Time limit in seconds"), "30");
    setFieldValue(fieldLabelled("What it needs"), " folder:~/letters\n\nsite:example.org\n");
    buttonContaining("Create schedule").click();
    await flushUi();
    expect(vi.mocked(workflowApi.createSchedule).mock.calls[0]?.[0]).toMatchObject({
      script: {
        command: "cd inbox\nls",
        then: "wake_agent",
        timeout_secs: 30,
        needs: ["folder:~/letters", "site:example.org"],
      },
      gate: { model: "cheap" },
    });

    buttonContaining("New schedule").click();
    await flushUi();
    setFieldValue(fieldLabelled("Instruction"), "Report the disk.");
    switchNamed("Check first").click();
    switchNamed("Run a script first").click();
    await flushUi();
    setFieldValue(fieldLabelled("Script"), "df -h /");
    buttonContaining("Send what it wrote").click();
    await flushUi();
    // No agent is woken, so there is nothing to check first.
    expect(() => switchNamed("Check first")).toThrow();
    buttonContaining("Create schedule").click();
    await flushUi();
    expect(vi.mocked(workflowApi.createSchedule).mock.calls[1]?.[0]).toMatchObject({
      script: { command: "df -h /", then: "deliver_output", timeout_secs: null, needs: [] },
      gate: null,
    });
  });

  it("says why a schedule was not saved and keeps what was written", async () => {
    vi.mocked(workflowApi.createSchedule).mockRejectedValue(new Error("validation error: The script holds a stored secret."));
    render();
    await flushUi();

    buttonContaining("New schedule").click();
    await flushUi();
    setFieldValue(fieldLabelled("Instruction"), "Work the inbox.");
    switchNamed("Run a script first").click();
    await flushUi();
    setFieldValue(fieldLabelled("Script"), "login swordfish");
    buttonContaining("Create schedule").click();
    await flushUi();

    expect(document.querySelector("form [role='alert']")?.textContent).toBe("The script holds a stored secret.");
    expect(fieldLabelled("Script").value).toBe("login swordfish");
  });

  it("lists a schedule whose script names one need twice", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({
      schedules: [
        {
          ...SCHEDULE,
          script: { command: "./check.sh", then: "deliver_output", timeout_secs: 20, needs: ["site:example.org", "site:example.org"] },
        },
      ],
    });
    render();
    await flushUi();
    expect(scheduleItem(SCHEDULE.message).textContent).toContain("It needs site:example.org");
  });

  it("changes a schedule's script, and drops the check when the script becomes the whole job", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({
      schedules: [
        {
          ...SCHEDULE,
          script: { command: "./check.sh", then: "wake_agent", timeout_secs: 20, needs: ["folder:~/letters"] },
        },
      ],
    });
    render();
    await flushUi();
    expect(scheduleItem(SCHEDULE.message).textContent).toContain("It needs folder:~/letters.");
    const change = async () => {
      buttonIn(scheduleItem(SCHEDULE.message), "Edit")!.click();
      await flushUi();
    };

    await change();
    expect(fieldLabelled("Script").value).toBe("./check.sh");
    expect(fieldLabelled("Time limit in seconds").value).toBe("20");
    expect(fieldLabelled("What it needs").value).toBe("folder:~/letters");
    buttonContaining("Save changes").click();
    await flushUi();
    expect(operatorApi.updateSchedule).not.toHaveBeenCalled();

    await change();
    buttonContaining("Send what it wrote").click();
    await flushUi();
    buttonContaining("Save changes").click();
    await flushUi();
    expect(operatorApi.updateSchedule).toHaveBeenLastCalledWith(SCHEDULE.id, {
      expected_updated_at: SCHEDULE.updated_at,
      gate: { action: "clear" },
      script: {
        action: "set",
        command: "./check.sh",
        then: "deliver_output",
        timeout_secs: 20,
        needs: ["folder:~/letters"],
      },
    });

    await change();
    switchNamed("Run a script first").click();
    await flushUi();
    buttonContaining("Save changes").click();
    await flushUi();
    expect(operatorApi.updateSchedule).toHaveBeenLastCalledWith(SCHEDULE.id, { expected_updated_at: SCHEDULE.updated_at, script: { action: "clear" } });
  });

  it("shows what a schedule's script is, when it last ran, what it wrote and that it failed", async () => {
    const script = { command: "./check.sh --all", then: "wake_agent" } as const;
    const failed: ScriptRun = {
      script,
      started_at: "2026-01-01T00:30:00Z",
      ended_at: "2026-01-01T00:30:01Z",
      result: "failed",
      exit_code: 4,
      output: "looking",
      errors: "no such queue",
      problem: "It ended with exit status 4.",
    };
    const scripted = { ...SCHEDULE, script, last_script_run: failed };
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [scripted] });
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({
      runs: [{ ...RUN, state: "failed", session_id: null, output_text: null, error_message: "The schedule's script failed.", script: failed }],
    });
    render();
    await flushUi();

    const item = scheduleItem(SCHEDULE.message);
    expect(fact(item, "Script last ran")).toBe(`${momentWords(failed.started_at)}, failed`);
    expect(item.querySelector(".notice.error")?.textContent).toContain("It ended with exit status 4.");
    const read = [...item.querySelectorAll("details")];
    expect(read[0]?.querySelector("pre")?.textContent).toBe("./check.sh --all");
    expect(read[1]?.open).toBe(true);
    expect(read[1]?.querySelector("pre")?.textContent).toBe("looking\nno such queue");
    buttonIn(item, "Show runs")!.click();
    await flushUi();
    expect(item.querySelector("ol pre")?.textContent).toBe("looking\nno such queue");

    vi.mocked(operatorApi.listSchedules).mockResolvedValue({
      schedules: [{ ...scripted, last_script_run: { ...failed, result: "nothing_to_do", problem: null } }],
    });
    for (const signal of gatewaySignals) signal({ type: "schedules_changed" });
    await flushUi();
    expect(fact(item, "Script last ran")).toBe(`${momentWords(failed.started_at)}, found nothing to do`);
    expect(item.querySelector(".notice.error")).toBeNull();
  });

  it("stops a running script from the schedule and from its run, and keeps the schedule", async () => {
    const script = { command: "./long.sh", then: "deliver_output" } as const;
    const running: ScriptRun = {
      script, started_at: "2026-01-01T00:30:00Z", ended_at: null, result: null, exit_code: null, output: "", errors: "",
    };
    const stopped: ScriptRun = { ...running, ended_at: "2026-01-01T00:31:00Z", result: "stopped" };
    const list = (last: ScriptRun, run: Partial<ScheduleRun>) => {
      vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{ ...SCHEDULE, script, last_script_run: last }] });
      vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({
        runs: [{ ...RUN, session_id: null, output_text: null, script: last, ...run }],
      });
    };
    list(running, { state: "pending" });
    render();
    await flushUi();
    const item = scheduleItem(SCHEDULE.message);
    buttonIn(item, "Show runs")!.click();
    await flushUi();

    const controls = () => [...item.querySelectorAll("button")].filter((button) => button.textContent?.trim() === "Stop script");
    expect(controls().map((button) => Boolean(button.closest("ol")))).toEqual([false, true]);
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{ ...SCHEDULE, script: null, last_script_run: running }] });
    for (const signal of gatewaySignals) signal({ type: "schedules_changed" });
    await flushUi();
    expect(controls().map((button) => Boolean(button.closest("ol")))).toEqual([false, true]);
    vi.mocked(operatorApi.stopScheduleScript).mockImplementation(async () => {
      list(stopped, { state: "stopped", error_message: "You stopped the script before it finished." });
    });
    controls()[1].click();
    await flushUi();

    expect(operatorApi.stopScheduleScript).toHaveBeenCalledExactlyOnceWith(SCHEDULE.id);
    expect(controls()).toEqual([]);
    expect(document.querySelector("[role='status']")?.textContent).toContain("The schedule is unchanged.");
    const run = item.querySelector("ol li")!;
    expect(run.textContent).toContain("Stopped");
    expect(run.querySelector(".run-outcome")?.classList.contains("failed")).toBe(false);
    expect(fact(item, "Script last ran")).toBe(`${momentWords(running.started_at)}, stopped before finishing`);
    expect(item.querySelector(".notice.error")).toBeNull();
  });

  it("sends a new schedule's output to the linked chat and web address chosen for it", async () => {
    vi.mocked(workflowApi.createSchedule).mockResolvedValue(SCHEDULE);
    render();
    await flushUi();
    buttonContaining("New schedule").click();
    await flushUi();
    setFieldValue(fieldLabelled("Instruction"), "Report the disk.");
    fieldLabelled("Telegram · 42").click();
    setFieldValue(fieldLabelled("Web address"), "hooks.example.com");
    await flushUi();
    buttonContaining("Create schedule").click();
    await flushUi();
    expect(workflowApi.createSchedule).not.toHaveBeenCalled();
    expect(document.querySelector("form [role='alert']")?.textContent).toContain("Give the web address in full");

    setFieldValue(fieldLabelled("Web address"), "https://hooks.example.com/in");
    buttonContaining("Create schedule").click();
    await flushUi();
    expect(vi.mocked(workflowApi.createSchedule).mock.calls[0]?.[0].routing).toEqual({
      deliver_to_origin: false,
      explicit_targets: [TELEGRAM, { kind: "webhook", url: "https://hooks.example.com/in" }],
      store_local_output: true,
    });
  });

  it.each(["home", "explicit", "flag", "all"])("keeps the local log (%s) when editing a web address", async (source) => {
    const log = { kind: "local_storage" } as const;
    const address = { kind: "webhook", url: "https://hooks.example/old" } as const;
    const routing = {
      deliver_to_origin: false,
      home_target: source === "home" || source === "all" ? log : null,
      explicit_targets: source === "explicit" || source === "all" ? [address, log] : [address],
      store_local_output: source === "flag" || source === "all",
    };
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{ ...SCHEDULE, routing }] });
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({ runs: [
      { ...RUN, deliveries: [{ position: 0, target: log, status: "sent", at: RUN.created_at }] },
    ] });
    render();
    await flushUi();
    const item = scheduleItem(SCHEDULE.message);
    expect(fact(item, "Output goes to")?.match(/the gateway’s own log/g)).toHaveLength(1);
    buttonIn(item, "Show runs")!.click();
    await flushUi();
    expect(item.querySelector("ol li")?.textContent).toContain("Sent to the gateway’s own log");
    buttonIn(item, "Edit")!.click();
    await flushUi();
    expect((fieldLabelled("the gateway’s own log") as HTMLInputElement).checked).toBe(true);
    setFieldValue(fieldLabelled("Web address 1"), "https://hooks.example/new");
    buttonContaining("Save changes").click();
    await flushUi();
    expect(operatorApi.updateSchedule).toHaveBeenCalledExactlyOnceWith(SCHEDULE.id, {
      expected_updated_at: SCHEDULE.updated_at,
      expected_routing: routing,
      routing: { deliver_to_origin: false, explicit_targets: [{ kind: "webhook", url: "https://hooks.example/new" }], store_local_output: true },
    });
  });

  it("sends to a second web address once one is added", async () => {
    const first = { kind: "webhook", url: "https://hooks.example/one" } as const;
    const routing = { deliver_to_origin: false, explicit_targets: [first], store_local_output: false };
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{ ...SCHEDULE, routing }] });
    render();
    await flushUi();
    buttonIn(scheduleItem(SCHEDULE.message), "Edit")!.click();
    await flushUi();
    buttonContaining("Add web address").click();
    await flushUi();
    expect(document.activeElement).toBe(fieldLabelled("Web address 2"));
    // The empty field is the one to fill, however often it is asked for.
    buttonContaining("Add web address").click();
    await flushUi();
    expect(document.body.textContent).not.toContain("Web address 3");
    setFieldValue(fieldLabelled("Web address 2"), "https://hooks.example/two");
    buttonContaining("Save changes").click();
    await flushUi();
    expect(operatorApi.updateSchedule).toHaveBeenCalledExactlyOnceWith(SCHEDULE.id, {
      expected_updated_at: SCHEDULE.updated_at,
      expected_routing: routing,
      routing: { ...routing, explicit_targets: [first, { kind: "webhook", url: "https://hooks.example/two" }] },
    });
  });

  it.each(["add", "remove", "replace"])("keeps concurrent destination changes on save (%s)", async (change) => {
    const old = { kind: "webhook", url: "https://hooks.example/old" } as const;
    const other = { kind: "webhook", url: "https://hooks.example/other" } as const;
    const added = { kind: "webhook", url: "https://hooks.example/added" } as const;
    const before = { deliver_to_origin: false, explicit_targets: change === "remove" ? [old, other, TELEGRAM] : [old], store_local_output: change === "remove" };
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{ ...SCHEDULE, routing: before }] });
    render();
    await flushUi();
    buttonIn(scheduleItem(SCHEDULE.message), "Edit")!.click();
    await flushUi();
    const latest = {
      deliver_to_origin: false,
      home_target: change === "add" ? TELEGRAM : null,
      explicit_targets: change === "add" ? [old, added] : [change === "replace" ? other : old],
      store_local_output: change === "add",
    };
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{ ...SCHEDULE, routing: latest }] });
    for (const signal of gatewaySignals) signal({ type: "schedules_changed" });
    await flushUi();
    const replacement = { kind: "webhook", url: "https://hooks.example/new" };
    setFieldValue(fieldLabelled("Web address 1"), replacement.url);
    buttonContaining("Save changes").click();
    await flushUi();
    if (change === "replace") {
      expect(operatorApi.updateSchedule).not.toHaveBeenCalled();
      expect(document.querySelector("form [role='alert']")?.textContent).toContain("destination changed");
      expect(fieldLabelled("Web address 1").value).toBe(replacement.url);
      return;
    }
    expect(operatorApi.updateSchedule).toHaveBeenCalledExactlyOnceWith(SCHEDULE.id, {
      expected_updated_at: SCHEDULE.updated_at,
      expected_routing: latest,
      routing: {
        deliver_to_origin: false, store_local_output: change === "add",
        explicit_targets: change === "add" ? [replacement, TELEGRAM, added] : [replacement],
      },
    });
  });

  it("asks for a destination when the log is cleared and keeps the replacement alone", async () => {
    render();
    await flushUi();
    buttonIn(scheduleItem(SCHEDULE.message), "Edit")!.click();
    await flushUi();
    fieldLabelled("the gateway’s own log").click();
    await flushUi();
    buttonContaining("Save changes").click();
    await flushUi();
    expect(operatorApi.updateSchedule).not.toHaveBeenCalled();
    expect(document.querySelector("form [role='alert']")?.textContent).toContain("Choose a destination");
    fieldLabelled("Telegram · 42").click();
    await flushUi();
    buttonContaining("Save changes").click();
    await flushUi();
    expect(operatorApi.updateSchedule).toHaveBeenCalledExactlyOnceWith(SCHEDULE.id, {
      expected_updated_at: SCHEDULE.updated_at,
      expected_routing: SCHEDULE.routing,
      routing: { deliver_to_origin: false, explicit_targets: [TELEGRAM], store_local_output: false },
    });
  });

  it("removes the log only when deselected and keeps the home chat", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [
      { ...SCHEDULE, routing: { deliver_to_origin: false, home_target: TELEGRAM, store_local_output: true } },
    ] });
    render();
    await flushUi();
    buttonIn(scheduleItem(SCHEDULE.message), "Edit")!.click();
    await flushUi();
    fieldLabelled("the gateway’s own log").click();
    await flushUi();
    buttonContaining("Save changes").click();
    await flushUi();
    expect(operatorApi.updateSchedule).toHaveBeenCalledExactlyOnceWith(SCHEDULE.id, {
      expected_updated_at: SCHEDULE.updated_at,
      expected_routing: { deliver_to_origin: false, home_target: TELEGRAM, store_local_output: true },
      routing: { deliver_to_origin: false, explicit_targets: [TELEGRAM], store_local_output: false },
    });
  });

  it("shows where a schedule's output goes, and changes that alone", async () => {
    const surface = { kind: "surface", surface_id: "surface-1" } as const;
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({
      schedules: [{ ...SCHEDULE, routing: { deliver_to_origin: false, explicit_targets: [TELEGRAM, surface], store_local_output: false } }],
    });
    render();
    await flushUi();
    const item = scheduleItem(SCHEDULE.message);
    expect(fact(item, "Output goes to")).toBe("Telegram · 42 via bot, surface surface-1");

    buttonIn(item, "Edit")!.click();
    await flushUi();
    const chat = fieldLabelled("Telegram · 42") as HTMLInputElement;
    expect(chat.checked).toBe(true);
    chat.click();
    await flushUi();
    buttonContaining("Save changes").click();
    await flushUi();
    expect(operatorApi.updateSchedule).toHaveBeenCalledWith(SCHEDULE.id, {
      expected_updated_at: SCHEDULE.updated_at,
      expected_routing: { deliver_to_origin: false, explicit_targets: [TELEGRAM, surface], store_local_output: false },
      routing: { deliver_to_origin: false, explicit_targets: [surface], store_local_output: false },
    });
  });

  it("distinguishes destinations across the card, form and run even when delivery order differs", async () => {
    const targets = [
      { kind: "webhook", url: "https://hooks.example/private-a" },
      { kind: "webhook", url: "https://hooks.example/private-b" },
      { kind: "surface", surface_id: "inbox" },
      { kind: "surface", surface_id: "archive" },
      TELEGRAM, { ...TELEGRAM, account: "second" },
    ] as const;
    const missed = { position: 1, target: targets[1], status: "failed", at: RUN.created_at } as const;
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{
      ...SCHEDULE, routing: { deliver_to_origin: false, explicit_targets: [...targets], store_local_output: true },
      undelivered: { run_id: RUN.id, deliveries: [missed] },
    }] });
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({ runs: [
      { ...RUN, deliveries: targets.toReversed().map((target, position) =>
        target === targets[1] ? missed : { position, target, status: "sent" as const, at: RUN.created_at }) },
      { ...RUN, id: "local", deliveries: [{ position: 0, target: { kind: "local_storage" }, status: "sent", at: RUN.created_at }] },
    ] });
    render();
    await flushUi();
    const item = scheduleItem(SCHEDULE.message);
    const labels = ["hooks.example (web address 1)", "hooks.example (web address 2)", "surface inbox", "surface archive", "Telegram · 42 via bot", "Telegram · 42 via second"];
    expect(fact(item, "Output goes to")).toBe([...labels, "the gateway’s own log"].join(", "));
    expect(item.querySelector(".notice.error")?.textContent).toContain(labels[1]);
    buttonIn(item, "Show runs")!.click();
    await flushUi();
    const [local, run] = item.querySelectorAll("ol li");
    expect(local.textContent).toContain("Sent to the gateway’s own log");
    for (const label of labels) expect(run.textContent).toContain(label);
    expect(run.textContent).toContain("Could not be sent to hooks.example (web address 1)");
    expect(run.textContent).toContain("Now web address 2 on the schedule.");
    expect(item.textContent).not.toContain("private-");
    buttonIn(item, "Edit")!.click();
    await flushUi();
    expect(fieldLabelled("Web address 1").value).toBe(targets[0].url);
    expect(fieldLabelled("Web address 2").value).toBe(targets[1].url);
    for (const name of labels.slice(2)) expect((fieldLabelled(name) as HTMLInputElement).checked).toBe(true);
    setFieldValue(fieldLabelled("Web address 2"), "");
    buttonContaining("Save changes").click();
    await flushUi();
    expect(operatorApi.updateSchedule).toHaveBeenCalledWith(SCHEDULE.id, {
      expected_updated_at: SCHEDULE.updated_at,
      expected_routing: { deliver_to_origin: false, explicit_targets: [...targets], store_local_output: true },
      routing: { deliver_to_origin: false, explicit_targets: [...targets.slice(2), targets[0]], store_local_output: true },
    });
  });

  it("says how to link a chat where none is linked", async () => {
    vi.mocked(channelsApi.listChannelLinks).mockResolvedValue([]);
    render();
    await flushUi();
    expect(fact(scheduleItem(SCHEDULE.message), "Output goes to")).toBe("the gateway’s own log");
    buttonContaining("New schedule").click();
    await flushUi();
    expect(document.querySelector('form a[href="/settings/channels"]')?.textContent).toBe("Link one");
  });

  it("keeps each run’s web address numbers when the first destination is removed", async () => {
    const removed = { kind: "webhook", url: "https://hooks.example/private-a" } as const;
    const kept = { kind: "webhook", url: "https://hooks.example/private-b" } as const;
    const failed = { position: 1, target: kept, status: "failed", problem: "Status 429", next_to_send: true, at: RUN.created_at } as const;
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{
      ...SCHEDULE, routing: { deliver_to_origin: false, explicit_targets: [kept], store_local_output: false },
      undelivered: { run_id: RUN.id, deliveries: [failed] },
    }] });
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({ runs: [
      { ...RUN, id: "gap", state: "failed", deliveries: [
        { position: 0, target: removed, status: "uncertain", problem: "it did not answer in time", at: RUN.created_at }, failed,
      ] },
      { ...RUN, state: "failed", error_message: "Web address 2 refused the message.", deliveries: [
        { position: 0, target: removed, status: "sent", at: RUN.created_at }, failed,
      ] },
      { ...RUN, id: "later", deliveries: [{ position: 0, target: kept, status: "sent", at: RUN.created_at }] },
    ] });
    render();
    await flushUi();
    const item = scheduleItem(SCHEDULE.message);
    buttonIn(item, "Show runs")!.click();
    await flushUi();
    const [later, run, gap] = item.querySelectorAll("ol li");
    expect(later.textContent).toContain("Sent to hooks.example (web address 1)");
    expect(run.textContent).toContain("Web address 2 refused the message.");
    expect(run.textContent).toContain("Sent to hooks.example (web address 1)");
    expect(run.textContent).not.toContain("Send again will still send here");
    expect(gap.textContent).toContain("May have reached hooks.example (web address 1): it did not answer in time.");
    for (const row of [run, gap]) {
      expect(row.textContent).toContain("Removed from this schedule.");
      expect(row.textContent).toContain("Could not be sent to hooks.example (web address 2)");
      expect(row.textContent).toContain("Now web address 1 on the schedule.");
    }
    expect(item.textContent).not.toContain("private-");
  });

  it("says that output did not arrive, on the schedule and its run, and sends it again", async () => {
    const missed = { position: 0, target: TELEGRAM, status: "failed", problem: "Telegram could not be reached", next_to_send: true, at: RUN.created_at } as const;
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({
      schedules: [{ ...SCHEDULE, routing: { deliver_to_origin: false, explicit_targets: [TELEGRAM], store_local_output: false }, undelivered: { run_id: RUN.id, deliveries: [missed] } }],
    });
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({
      runs: [{ ...RUN, state: "failed", error_message: "This run could not send its output.", deliveries: [missed, { ...missed, position: 1, target: { kind: "webhook", url: "https://example.org/private" }, problem: "Unavailable" }] }],
    });
    render();
    await flushUi();
    const item = scheduleItem(SCHEDULE.message);
    expect(item.querySelector(".notice.error")?.textContent).toContain("What it last sent did not reach Telegram · 42");
    expect(buttonIn(item, "Send again")).toBeUndefined();
    buttonIn(item, "Review destinations")!.click();
    await flushUi();
    expect(operatorApi.sendScheduleRunAgain).not.toHaveBeenCalled();
    const run = item.querySelector("ol li")!;
    expect(run.textContent).toContain("example.org");
    expect(run.textContent).not.toContain("private");
    expect(run.textContent?.match(/Removed from this schedule/g)).toHaveLength(1);
    expect(run.textContent).toContain("Could not be sent to Telegram · 42 via bot: Telegram could not be reached.");
    // What was to be sent is still there to read.
    expect(run.textContent).toContain("did the thing");
    expect(run.textContent!.indexOf("Send again")).toBeLessThan(run.textContent!.indexOf("did the thing"));

    vi.mocked(operatorApi.sendScheduleRunAgain).mockImplementation(async () => {
      vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [SCHEDULE] });
      vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({
        runs: [{ ...RUN, deliveries: [{ position: 0, target: TELEGRAM, status: "sent", at: RUN.created_at }] }],
      });
    });
    buttonIn(run, "Send again")!.click();
    await flushUi();
    expect(operatorApi.sendScheduleRunAgain).toHaveBeenCalledExactlyOnceWith(SCHEDULE.id, RUN.id, { expected: [{ position: 0, at: RUN.created_at }, { position: 1, at: RUN.created_at }] });
    expect(item.querySelector(".notice.error")).toBeNull();
    expect(item.querySelector("ol li")?.textContent).toContain("Sent to Telegram · 42");
    expect(buttonIn(item, "Send again")).toBeUndefined();
  });

  it("refreshes the card and open history when a retry reaches only one destination", async () => {
    const first = { kind: "webhook", url: "https://first.example/report" } as const;
    const second = { kind: "webhook", url: "https://second.example/report" } as const;
    const routing = { deliver_to_origin: false, explicit_targets: [first, second], store_local_output: false };
    const failed = { position: 0, target: first, status: "failed", problem: "Unavailable", next_to_send: true, at: RUN.created_at } as const;
    const before = [failed, { ...failed, position: 1, target: second }];
    const words = "second.example refused the message with status 429.";
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({
      schedules: [{ ...SCHEDULE, routing, undelivered: { run_id: RUN.id, deliveries: before } }],
    });
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({
      runs: [{ ...RUN, state: "failed", error_message: "Both refused the message.", deliveries: before }],
    });
    render();
    await flushUi();
    const item = scheduleItem(SCHEDULE.message);
    buttonIn(item, "Review destinations")!.click();
    await flushUi();
    vi.mocked(operatorApi.sendScheduleRunAgain).mockImplementation(async () => {
      const missed = { ...failed, position: 1, target: second, problem: "Status 429" };
      vi.mocked(operatorApi.listSchedules).mockResolvedValue({
        schedules: [{ ...SCHEDULE, routing, undelivered: { run_id: RUN.id, deliveries: [missed] } }],
      });
      vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({
        runs: [{ ...RUN, state: "failed", error_message: words, deliveries: [{ ...failed, status: "sent", next_to_send: false }, missed] }],
      });
      throw new Error(words);
    });
    buttonIn(item, "Send again")!.click();
    await flushUi();
    expect(item.querySelector(".run-outcome")?.textContent).toBe(words);
    expect(item.querySelector(".notice.error")?.textContent).not.toContain("first.example");
    expect(item.querySelector(".notice.error")?.textContent).toContain("second.example");
    expect(item.textContent).toContain("Sent to first.example");
    expect(item.textContent).not.toContain("Both refused");
    expect(document.body.textContent).not.toContain("this time it arrived");
  });

  it("says where Send again goes and sends to one destination alone when asked", async () => {
    const unsure = { kind: "webhook", url: "https://unsure.example/private" } as const;
    const refuses = { kind: "webhook", url: "https://refuses.example/private" } as const;
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{
      ...SCHEDULE, routing: { deliver_to_origin: false, explicit_targets: [unsure, refuses], store_local_output: false },
    }] });
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({ runs: [{ ...RUN, state: "failed", error_message: "Not all of it arrived.", deliveries: [
      { position: 0, target: unsure, status: "uncertain", problem: "it did not answer", at: RUN.created_at },
      { position: 1, target: refuses, status: "failed", problem: "Status 503", next_to_send: true, at: RUN.created_at },
    ] }] });
    render();
    await flushUi();
    const item = scheduleItem(SCHEDULE.message);
    buttonIn(item, "Show runs")!.click();
    await flushUi();
    expect(item.querySelector("ol li")!.textContent).toContain(
      "Send again goes to refuses.example (web address 2). It leaves out unsure.example (web address 1), which may have it already, until nothing else is left to send.",
    );
    buttonIn(item, "Send again")!.click();
    await flushUi();
    expect(operatorApi.sendScheduleRunAgain).toHaveBeenCalledExactlyOnceWith(SCHEDULE.id, RUN.id, { expected: [{ position: 1, at: RUN.created_at }] });
    vi.mocked(operatorApi.sendScheduleRunAgain).mockClear();
    const alone = item.querySelector<HTMLButtonElement>('button[aria-label="Send again to unsure.example (web address 1) only"]')!;
    vi.mocked(operatorApi.sendScheduleRunAgain).mockResolvedValue();
    alone.click();
    await flushUi();
    expect(operatorApi.sendScheduleRunAgain).toHaveBeenCalledExactlyOnceWith(SCHEDULE.id, RUN.id, { destination: 0, expected: [{ position: 0, at: RUN.created_at }] });
  });

  it("says that a schedule's agent was deleted and what to do", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{ ...SCHEDULE, agent_missing: true }] });
    render();
    await flushUi();
    expect(scheduleItem(SCHEDULE.message).querySelector(".notice.error")?.textContent).toContain(
      "The agent this schedule runs as, “gateway”, has been deleted",
    );
  });

  it("heads a schedule by the opening of a long instruction, with the whole a click away", async () => {
    const long = `Read the inbox folder. ${"Summarise each new message in a line. ".repeat(10)}`.trim();
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{ ...SCHEDULE, message: long }] });
    render();
    await flushUi();
    const item = scheduleItem("Read the inbox folder.");
    expect(item.querySelector(".instruction")?.textContent?.length).toBeLessThanOrEqual(120);
    expect(item.querySelector("details .whole-instruction")?.textContent).toBe(long);
  });

  it("formats an agent's reply and leaves a script's output as it was written", async () => {
    const script = { command: "./report.sh", then: "deliver_output" } as const;
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({
      runs: [
        {
          ...RUN, id: "run-script", session_id: null, output_text: "# Report\n**2** files",
          script: { script, started_at: RUN.created_at, ended_at: RUN.created_at, result: "done", exit_code: 0, output: "# Report\n**2** files\n", errors: "" },
        },
        { ...RUN, id: "run-agent", output_text: "**Three** items <img src=x onerror=alert(1)>" },
      ],
    });
    render();
    await flushUi();
    const item = scheduleItem(SCHEDULE.message);
    buttonIn(item, "Show runs")!.click();
    await flushUi();
    const [agentRun, scriptRun] = item.querySelectorAll("ol li.run");
    expect(agentRun.querySelector("strong")?.textContent).toBe("Three");
    expect(agentRun.querySelector("[onerror]")).toBeNull();
    // A line that opens with "# " is the script's own, never a heading.
    expect(scriptRun.querySelector(".run-outcome")?.textContent).toBe("# Report\n**2** files");
    expect(scriptRun.querySelector("h1, h2, strong")).toBeNull();
  });

  it("does not say a run woke the agent where the check turned it down", async () => {
    const script = { command: "./check.sh", then: "wake_agent" } as const;
    const woke: ScriptRun = {
      script, started_at: RUN.created_at, ended_at: RUN.created_at, result: "wake_agent", exit_code: 0, output: "", errors: "",
    };
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({
      runs: [
        {
          ...RUN, id: "run-skipped", state: "skipped", skip_reason: "gate", session_id: null, output_text: null, script: woke,
          gate: { model: "cheap", verdict: "skip", reasoning: "Nothing new." },
        },
        { ...RUN, id: "run-woke", script: woke },
      ],
    });
    render();
    await flushUi();
    const item = scheduleItem(SCHEDULE.message);
    buttonIn(item, "Show runs")!.click();
    await flushUi();
    const [wokeRun, skippedRun] = item.querySelectorAll("ol li.run");
    // The script wrote nothing, so the page says only what it did not say.
    expect(wokeRun.textContent).toContain("The script ran first and did not say there was nothing to do, so the agent was woken.");
    expect(wokeRun.textContent).not.toContain("found work");
    expect(skippedRun.textContent).not.toContain("the agent was woken");
  });

  it("says of a check that let a run go ahead only that it did not skip it", async () => {
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({
      runs: [
        // As the gateway records a reply it could not read (`parse_gate_reply`).
        {
          ...RUN, id: "run-unread",
          gate: { model: "cheap", verdict: "run", reasoning: "The check's reply could not be read, so the run went ahead: I cannot decide." },
        },
        { ...RUN, id: "run-decided", gate: { model: "cheap", verdict: "run", reasoning: "Two new files are in the inbox." } },
      ],
    });
    render();
    await flushUi();
    const item = scheduleItem(SCHEDULE.message);
    buttonIn(item, "Show runs")!.click();
    await flushUi();
    const [decided, unread] = item.querySelectorAll("ol li.run");
    expect(unread.textContent).toContain(
      "The check did not skip this run. The check's reply could not be read, so the run went ahead: I cannot decide.",
    );
    expect(decided.textContent).toContain("The check did not skip this run. Two new files are in the inbox.");
    expect(item.textContent).not.toContain("passed");
  });

  it("leaves one-shot seconds and the gate alone when editing the instruction", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [
      { ...SCHEDULE, spec: { kind: "one_shot", at: "2030-04-01T11:15:43.123Z" } },
    ] });
    render();
    await flushUi();
    buttonIn(scheduleItem(SCHEDULE.message), "Edit")!.click();
    await flushUi();
    expect(document.querySelector<HTMLInputElement>('input[type="datetime-local"]')?.value).toContain(":43");
    setFieldValue(fieldLabelled("Instruction"), "Check again.");
    buttonContaining("Save changes").click();
    await flushUi();
    expect(operatorApi.updateSchedule).toHaveBeenCalledWith(SCHEDULE.id, { expected_updated_at: SCHEDULE.updated_at, message: "Check again." });
  });

  it("re-arms a changed interval without overwriting the instruction or gate", async () => {
    render();
    await flushUi();
    buttonIn(scheduleItem(SCHEDULE.message), "Edit")!.click();
    await flushUi();
    setFieldValue(fieldLabelled("Every"), "3");
    buttonContaining("Save changes").click();
    await flushUi();
    expect(operatorApi.updateSchedule).toHaveBeenCalledWith(SCHEDULE.id, { expected_updated_at: SCHEDULE.updated_at, spec: { kind: "interval", every: "every 3 hours" } });
  });

  it("names a schedule in its own topic while the form uses another topic", async () => {
    vi.mocked(agentDefinitionsApi.listEffectiveAgentDefinitions).mockImplementation(async (scope) => [
      makeAgentDefinition("gateway", "topic", { display_name: scope === "topic-1" ? "Writer" : "Reader" }),
    ]);
    render({ topicId: "topic-2" });
    await flushUi();
    buttonContaining("New schedule").click();
    await flushUi();
    expect(document.querySelector("form")?.textContent).toContain("Reader");
    expect(fact(scheduleItem(SCHEDULE.message), "Where")).toContain("Writer");
    for (const signal of gatewaySignals) signal({ type: "schedules_changed" });
    await flushUi();
    expect(agentDefinitionsApi.listEffectiveAgentDefinitions).toHaveBeenCalledTimes(2);
    vi.mocked(agentDefinitionsApi.listEffectiveAgentDefinitions).mockResolvedValue([
      makeAgentDefinition("gateway", "topic", { display_name: "Editor" }),
    ]);
    for (const signal of gatewaySignals) signal({ type: "agent_definitions_changed" });
    await flushUi();
    expect(fact(scheduleItem(SCHEDULE.message), "Where")).toContain("Editor");
  });

  it("changes a schedule from a form filled with what it does now", async () => {
    render();
    await flushUi();

    buttonIn(scheduleItem("Review the queue."), "Edit")!.click();
    await flushUi();

    expect(document.querySelector("form h2")?.textContent).toBe("Edit schedule");
    expect(fieldLabelled("Instruction").value).toBe("Review the queue.");
    expect(fieldLabelled("Every").value).toBe("1");
    const gateToggle = switchNamed("Check first");
    expect(gateToggle.getAttribute("aria-checked")).toBe("true");
    expect(fieldLabelled("Model").value).toBe("cheap");
    // Where it runs is fixed once a schedule is made.
    expect(document.querySelector("form")?.textContent).toContain(
      "A new session each time, in a topic that no longer exists, as gateway",
    );
    expect(findButtonContaining("Continue a session")).toBeUndefined();

    setFieldValue(fieldLabelled("Instruction"), "Review the whole queue.");
    gateToggle.click();
    await flushUi();
    buttonContaining("Save changes").click();
    await flushUi();

    expect(workflowApi.createSchedule).not.toHaveBeenCalled();
    expect(operatorApi.updateSchedule).toHaveBeenCalledWith("schedule-1", {
      expected_updated_at: SCHEDULE.updated_at,
      message: "Review the whole queue.",
      gate: { action: "clear" },
    });
    expect(document.querySelector('[role="status"]')?.textContent).toContain("Schedule updated.");
    expect(document.querySelector("form")).toBeNull();
  });

  it("offers automated sessions, named by what started them, as sessions to continue", async () => {
    const session = (changes: Partial<RecentSession>): RecentSession => ({
      id: "conversation",
      topic_name: "General",
      agent_id: "gateway",
      agent_display_name: "Swage default",
      origin: { kind: "direct" },
      created_at: "2026-09-15T08:00:00Z",
      last_activity: "2026-09-15T08:00:00Z",
      opening_message: "Plan the release",
      has_interrupted_turn: false,
      has_running_turn: false,
      awaiting_approval: false,
      ...changes,
    });
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([
      {
        source: { kind: "conversation", session: session({}) },
        last_activity: "2026-09-15T08:00:00Z",
        automated: [session({ id: "delegated", origin: { kind: "delegation", parent_session_id: "conversation" }, opening_message: "Check the changelog" })],
      },
      {
        source: { kind: "schedule", id: "schedule-1", message: "Review the queue." },
        last_activity: "2026-09-15T07:00:00Z",
        automated: [session({ id: "scheduled", origin: { kind: "schedule_run", schedule_id: "schedule-1" }, opening_message: null, message_preview: null })],
      },
    ]);
    render();
    await flushUi();

    buttonContaining("New schedule").click();
    await flushUi();
    buttonContaining("Continue a session").click();
    await flushUi();

    const choices = [...document.querySelectorAll<HTMLOptionElement>('select[aria-label="Session to continue"] option')];
    expect(choices.map((choice) => [choice.value, choice.textContent])).toEqual([
      ["", "Choose a session"],
      ["conversation", "Plan the release · General"],
      ["delegated", `Delegated · Check the changelog · General · ${momentWords(session({}).created_at)}`],
      ["scheduled", `Scheduled run · General · ${momentWords(session({}).created_at)}`],
    ]);

    // A steady stream of updates must not keep the picker on its first reading.
    const slow = Promise.withResolvers<Awaited<ReturnType<typeof sessionsApi.listRecentSessions>>>();
    const later = Promise.withResolvers<Awaited<ReturnType<typeof sessionsApi.listRecentSessions>>>();
    vi.mocked(sessionsApi.listRecentSessions).mockReturnValueOnce(slow.promise).mockReturnValueOnce(later.promise);
    for (let count = 0; count < 2; count++) {
      for (const signal of gatewaySignals) signal({ type: "session_updated", session_id: "conversation" });
      await flushUi();
    }
    slow.resolve([]);
    await flushUi();
    expect(document.querySelectorAll('select[aria-label="Session to continue"] option')).toHaveLength(1);
    later.resolve([]);
    await flushUi();

    const repeated = (id: string) => session({
      id, origin: { kind: "schedule_run", schedule_id: "schedule-1" }, opening_message: null, message_preview: "Done",
    });
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([{
      source: { kind: "conversation", session: session({}) },
      last_activity: session({}).last_activity,
      automated: [
        repeated("run-a"), repeated("run-b"),
        session({ id: "curator", origin: { kind: "memory_curation", attended_session_id: "conversation" } }),
      ],
    }]);
    for (const signal of gatewaySignals) signal({ type: "session_updated", session_id: "run-b" });
    await flushUi();
    const refreshed = [...document.querySelectorAll<HTMLOptionElement>('select[aria-label="Session to continue"] option')];
    expect(refreshed.map((choice) => choice.value)).toEqual(["", "conversation", "run-a", "run-b"]);
    expect(refreshed[2].textContent).not.toBe(refreshed[3].textContent);

    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([]);
    buttonContaining("A new session each time").click();
    await flushUi();
    buttonContaining("Continue a session").click();
    await flushUi();
    expect(document.querySelectorAll('select[aria-label="Session to continue"] option')).toHaveLength(1);
  });

  it("closes the form without saving when cancelled", async () => {
    render();
    await flushUi();

    buttonContaining("New schedule").click();
    await flushUi();
    expect(document.querySelector("form")).not.toBeNull();
    expect(findButtonContaining("New schedule")).toBeUndefined();
    buttonContaining("Cancel").click();
    await flushUi();

    expect(document.querySelector("form")).toBeNull();
    expect(workflowApi.createSchedule).not.toHaveBeenCalled();
  });
});

describe("passed one-shot cards", () => {
  let component: MountedComponent | undefined;
  const schedule = makeSchedule({
    status: "completed",
    spec: { kind: "one_shot", at: "2026-01-01T00:00:00Z" },
    next_run_at: null,
  });
  const older: ScheduleRun = {
    id: "older", schedule_id: schedule.id, trigger: "tick", state: "completed",
    session_deleted: false,
    created_at: "2026-01-01T00:00:00Z",
  };
  const latest: ScheduleRun = {
    ...older, id: "latest", state: "failed", created_at: "2026-01-01T00:01:00Z",
    error_message: "405 Method Not Allowed",
  };
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({ runs: [older, latest] });
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [schedule] });
    vi.mocked(agentDefinitionsApi.listEffectiveAgentDefinitions).mockResolvedValue([]);
  });
  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
  });
  function mountPage(): void {
    component = mount(SchedulesPage, { target: document.body, props: { topicId: null } });
  }
  async function renderCard(): Promise<Element> {
    mountPage();
    await flushUi();
    return scheduleItems()[0]!;
  }
  const status = () => statusOf(scheduleItems()[0]!);
  it.each([
    ["failed", "Failed"],
    ["running", "Running"],
    ["completed_empty", "Finished, nothing said"],
  ] as const)("shows the newest %s run on the unopened card", async (state, words) => {
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({ runs: [older, { ...latest, state }] });
    const card = await renderCard();
    expect(statusOf(card)).toBe(words);
    expect(card.querySelector("ol")).toBeNull();
  });
  it("keeps the missing-agent explanation beside Run again", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{ ...schedule, agent_missing: true }] });
    const card = await renderCard();
    expect(card.textContent).toContain("Restore the agent where it was deleted");
    expect(buttonIn(card, "Run again")).toBeDefined();
  });
  it("runs the passed one-shot again through the manual trigger", async () => {
    vi.mocked(operatorApi.triggerSchedule).mockResolvedValue({ run: { ...latest, state: "completed" } });
    const card = await renderCard();
    const runAgain = buttonIn(card, "Run again");
    expect(runAgain).toBeDefined();
    expect(buttonIn(card, "Resume")).toBeUndefined();
    runAgain!.click();
    await flushUi();
    expect(operatorApi.triggerSchedule).toHaveBeenCalledWith(schedule.id);
    expect(operatorApi.resumeSchedule).not.toHaveBeenCalled();
  });
  it("keeps the lifecycle badge when a passed one-shot has no runs", async () => {
    vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({ runs: [] });
    const card = await renderCard();
    expect(statusOf(card)).toBe("Finished");
  });
  it("offers only Run again for an active passed one-shot", async () => {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [{ ...schedule, status: "active" }] });
    const card = await renderCard();
    const actions = [...card.querySelectorAll("button")]
      .map(button => button.textContent?.trim())
      .filter(label => !["Edit", "Show runs", "Hide runs", "Delete"].includes(label ?? ""));
    expect(actions).toEqual(["Run again"]);
  });
  it("re-reads a running card's history until the run settles", async () => {
    vi.useFakeTimers();
    try {
      vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValueOnce({ runs: [older, { ...latest, state: "running" }] });
      mountPage();
      await vi.advanceTimersByTimeAsync(0);
      expect(status()).toBe("Running");
      await vi.advanceTimersByTimeAsync(UNSETTLED_RUN_REFRESH_MS);
      expect(status()).toBe("Failed");
      const reads = vi.mocked(operatorApi.fetchScheduleRuns).mock.calls.length;
      await vi.advanceTimersByTimeAsync(UNSETTLED_RUN_REFRESH_MS * 3);
      expect(vi.mocked(operatorApi.fetchScheduleRuns).mock.calls.length).toBe(reads);
    } finally {
      vi.useRealTimers();
    }
  });
  it("shows a manual rerun as running while its trigger is in flight", async () => {
    vi.useFakeTimers();
    try {
      let finish!: () => void;
      vi.mocked(operatorApi.triggerSchedule).mockReturnValue(new Promise((resolve) => {
        finish = () => resolve({ run: { ...latest, id: "rerun", state: "completed" } });
      }));
      mountPage();
      await vi.advanceTimersByTimeAsync(0);
      expect(status()).toBe("Failed");
      buttonIn(scheduleItems()[0]!, "Run again")!.click();
      await vi.advanceTimersByTimeAsync(0);
      const rerun: ScheduleRun = { ...latest, id: "rerun", state: "running", created_at: "2026-01-01T00:02:00Z" };
      vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({ runs: [older, latest, rerun] });
      await vi.advanceTimersByTimeAsync(UNSETTLED_RUN_REFRESH_MS);
      expect(status()).toBe("Running");
      vi.mocked(operatorApi.fetchScheduleRuns).mockResolvedValue({ runs: [older, latest, { ...rerun, state: "completed" }] });
      finish();
      await vi.advanceTimersByTimeAsync(0);
      expect(status()).toBe("Finished");
    } finally {
      vi.useRealTimers();
    }
  });
  it("retries a failed re-read of a running card", async () => {
    vi.useFakeTimers();
    try {
      vi.mocked(operatorApi.fetchScheduleRuns)
        .mockResolvedValueOnce({ runs: [older, { ...latest, state: "running" }] })
        .mockRejectedValueOnce(new Error("gateway unreachable"));
      mountPage();
      await vi.advanceTimersByTimeAsync(0);
      await vi.advanceTimersByTimeAsync(UNSETTLED_RUN_REFRESH_MS);
      expect(document.body.textContent).toContain("gateway unreachable");
      expect(status()).toBe("Running");
      await vi.advanceTimersByTimeAsync(UNSETTLED_RUN_REFRESH_MS);
      expect(status()).toBe("Failed");
    } finally {
      vi.useRealTimers();
    }
  });
});
