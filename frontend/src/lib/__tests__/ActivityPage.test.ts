// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";

import { compile } from "svelte/compiler";

import type { WorkSurfaceChannel } from "../api/work-surface";
import type { ServerEvent } from "../types";

import ActivityPage from "../components/ActivityPage.svelte";
import activityPageSource from "../components/ActivityPage.svelte?raw";
import * as operatorApi from "../api/operator";
import type { OperatorOverview } from "../types";
import { UNSETTLED_RUN_REFRESH_MS } from "../one-shot-runs";
import { momentWords } from "../schedule-words";
import { makeSchedule } from "./fixtures/schedules";

type MountedComponent = ReturnType<typeof mount>;

vi.mock("../api/operator", () => ({
  fetchAuditEvents: vi.fn(async () => ({ events: [], next_cursor: null })),
  fetchOperatorOverview: vi.fn(),
  fetchOperatorHistory: vi.fn(),
  fetchScheduleRuns: vi.fn(),
  approvePendingAction: vi.fn(),
  rejectPendingAction: vi.fn(),
  pauseSchedule: vi.fn(),
  resumeSchedule: vi.fn(),
  stopScheduleScript: vi.fn(),
  triggerSchedule: vi.fn(),
}));

// The gateway's signal channel, driven by the test. Every page mounts one;
// the module default never opens a socket here.
interface FakeChannel extends WorkSurfaceChannel {
  signal(event: ServerEvent): void;
  reconnect(): void;
  closed: boolean;
}

function fakeChannel(): FakeChannel {
  const handlers: ((event: ServerEvent) => void)[] = [];
  const reconnectHandlers: (() => void)[] = [];
  return {
    closed: false,
    onSignal: (handler) => handlers.push(handler),
    onReconnect: (handler) => reconnectHandlers.push(handler),
    close() { this.closed = true; },
    signal: (event) => handlers.forEach((handler) => handler(event)),
    reconnect: () => reconnectHandlers.forEach((handler) => handler()),
  };
}

vi.mock("../api/work-surface", () => ({
  openSharedWorkSurfaceChannel: () => fakeChannel(),
}));

function makeOverview(overrides: Partial<OperatorOverview> = {}): OperatorOverview {
  return {
    gateway: {
      status: "running",
      health: "busy",
      shutdown_requested: false,
      seconds_since_activity: 5,
      active_turn_count: 2,
      active_connection_count: 1,
    },
    workflow_runs: [],
    sessions: [
      {
        id: "conv-1",
        topic_id: "proj-1",
        topic_name: "default",
        created_at: "2026-04-07T12:00:00Z",
        last_activity: "2026-04-07T12:02:00Z",
        message_preview: "Busy session",
        has_interrupted_turn: false,
        has_active_connection: true,
        has_running_turn: true,
        awaiting_approval: false,
        agent_id: "gateway",
        agent_display_name: "Gateway",
        activity: "processing",
      },
    ],
    approvals: [
      {
        id: "approval-1",
        turn_id: "turn-1",
        agent_id: "gateway",
        subject: { kind: "tool_call", tool: "shell" },
        offered: ["once", "session", "everywhere"],
        tool_name: "shell",
        tool_arguments: { command: "make test" },
        prompt: "Allow shell command",
        timeout_at: "2026-04-07T12:10:00Z",
      },
    ],
    schedules: {
      schedules: [
        makeSchedule({
          message: "Daily digest",
          spec: { kind: "interval", every: "every 5 minutes" },
          session: { policy: "continuation", session_id: "conv-1" },
          creator: { kind: "agent", agent_id: "researcher" },
          gate: { model: "cheap", criteria: null },
          next_run_at: null,
          created_at: "2026-04-07T12:00:00Z",
          updated_at: "2026-04-07T12:00:00Z",
        }),
      ],
    },
    channels: {
      channels: [
        {
          integration: "dev_dm",
          status: "active",
          route_count: 1,
          delivery_count: 3,
          last_delivery_at: "2026-04-07T12:03:00Z",
        },
      ],
    },
    devices: [
      {
        device_id: "docker-a",
        label: "Build device",
        kind: "docker",
        workspace_root: "/srv/work",
        capabilities: ["shell"],
        registered_at: "2026-04-07T12:00:00Z",
        state: "connected",
        last_seen_at: "2026-04-07T12:03:00Z",
        disconnected_at: null,
      },
    ],
    ...overrides,
  };
}

async function settleUi(): Promise<void> {
  await Promise.resolve();
  await new Promise((resolve) => setTimeout(resolve, 0));
  await Promise.resolve();
}

/** The control a person reads by this name: its visible text, or its label. */
function buttonNamed(name: string, within: ParentNode = document): HTMLButtonElement | undefined {
  return [...within.querySelectorAll<HTMLButtonElement>("button")].find(
    (button) => (button.getAttribute("aria-label") ?? button.textContent?.trim()) === name,
  );
}

/** The page's section headed `heading`. */
function sectionHeaded(heading: string): HTMLElement {
  const section = [...document.querySelectorAll<HTMLElement>("section[aria-labelledby]")].find(
    (candidate) => document.getElementById(candidate.getAttribute("aria-labelledby")!)?.textContent?.startsWith(heading),
  );
  expect(section, `the ${heading} section is rendered`).toBeDefined();
  return section!;
}

/** The row whose title links to `href`. */
function rowLinkingTo(href: string): HTMLElement {
  const row = document.querySelector<HTMLElement>(`a.row-title[href="${href}"]`)?.closest<HTMLElement>("li");
  expect(row, `a row for ${href} is rendered`).toBeTruthy();
  return row!;
}

function badgeLabels(within: ParentNode): (string | undefined)[] {
  return [...within.querySelectorAll(".badge")].map((badge) => badge.textContent?.trim());
}

describe("ActivityPage", () => {
  let component: MountedComponent | undefined;

  beforeEach(() => {
    vi.clearAllMocks();
  });

  afterEach(() => {
    if (component) {
      unmount(component);
      component = undefined;
    }

    document.head.querySelectorAll("style").forEach((style) => style.remove());
    while (document.body.firstChild) {
      document.body.removeChild(document.body.firstChild);
    }
  });

  it.each([
    ["cancelled", "Stopped"],
    ["failed", "Failed"],
    ["interrupted", "Cut off"],
  ] as const)("renders the %s session ending badge", async (ending, words) => {
    const overview = makeOverview();
    overview.sessions[0] = { ...overview.sessions[0], has_running_turn: false, has_interrupted_turn: false, ending };
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(overview);
    component = mount(ActivityPage, { target: document.body });
    await settleUi();
    const row = rowLinkingTo("/conversations/conv-1");
    expect(sectionHeaded("Last active").contains(row)).toBe(true);
    const labels = badgeLabels(row);
    expect(labels).toContain(words);
    if (ending !== "interrupted") expect(labels).not.toContain("Cut off");
  });

  function liveFleet(): OperatorOverview {
    const overview = makeOverview();
    overview.sessions[0] = { ...overview.sessions[0], id: "child-1", agent_id: "researcher", agent_display_name: "Researcher", parent_session_id: "parent-1" };
    overview.workflow_runs = [
      { id: "run-1", name: "Research sweep", state: "running", agent_id: "researcher", agent_display_name: "Researcher", questions: [], parent_session_id: "parent-1", activity: "Executing", started_at: "2026-04-07T12:00:00Z" },
      { id: "run-2", name: "Second sweep", state: "running", agent_id: "researcher", agent_display_name: "Researcher", questions: [], parent_session_id: "parent-1", activity: "Executing", started_at: "2026-04-07T12:00:01Z" },
    ];
    return overview;
  }

  it("keeps parked workflows cancellable outside Running and links a settled child to its parent", async () => {
    const overview = liveFleet();
    const child = { ...overview.sessions[0], has_running_turn: false };
    overview.sessions = [child, { ...child, id: "parent-1", parent_session_id: null, message_preview: "Plan the release" }];
    overview.workflow_runs = [{ ...overview.workflow_runs[0], state: "parked" }];
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(overview);
    component = mount(ActivityPage, { target: document.body });
    await settleUi();
    expect(sectionHeaded("Running").textContent).toContain("Nothing is running.");
    const waiting = sectionHeaded("Waiting workflows");
    expect(waiting.contains(rowLinkingTo("/workflow-runs/run-1"))).toBe(true);
    expect(buttonNamed("Cancel run", waiting)).toBeDefined();
    const link = rowLinkingTo("/conversations/child-1").querySelector('a[href="/conversations/parent-1"]');
    expect(link?.textContent).toContain("Plan the release");
  });

  it("lists a run Swage stopped under, with a way to cancel it", async () => {
    const overview = liveFleet();
    overview.sessions = [];
    overview.workflow_runs = [{ ...overview.workflow_runs[0], state: "interrupted" }];
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(overview);
    component = mount(ActivityPage, { target: document.body });
    await settleUi();
    const row = rowLinkingTo("/workflow-runs/run-1");
    expect(sectionHeaded("Waiting workflows").contains(row)).toBe(true);
    expect(badgeLabels(row)).toEqual(["Interrupted"]);
    expect(buttonNamed("Cancel run", row)).toBeDefined();
  });

  it("attributes live runs and child sessions and sends their wind-down commands", async () => {
    vi.useFakeTimers();
    const channel = fakeChannel();
    const overview = liveFleet();
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(overview);
    const onNavigate = vi.fn();
    const fetch = vi.fn(async () => new Response(null, { status: 204 }));
    vi.stubGlobal("fetch", fetch);
    try {
      component = mount(ActivityPage, { target: document.body, props: { onNavigate, channelFactory: () => channel } });
      await vi.advanceTimersByTimeAsync(0);
      const running = sectionHeaded("Running");
      const run = rowLinkingTo("/workflow-runs/run-1");
      expect(running.contains(run)).toBe(true);
      expect(run.textContent).toContain("Research sweep");
      expect(run.textContent).toContain("Workflow run");
      expect(run.textContent).toContain("Researcher");
      expect(run.querySelector("a:not(.row-title)")?.textContent).toMatch(/^From\s+Session parent-1$/);
      expect(run.querySelector("a:not(.row-title)")?.getAttribute("href")).toBe("/conversations/parent-1");
      expect(badgeLabels(run)).toEqual(["Running"]);
      const child = rowLinkingTo("/conversations/child-1");
      expect(running.contains(child)).toBe(true);
      expect(child.textContent).toContain("Researcher");
      expect(child.querySelector("a:not(.row-title)")?.getAttribute("href")).toBe("/conversations/parent-1");
      expect(child.textContent).toContain("Session parent-1");

      // Stop goes to the gateway's route, not through a conversation socket
      // another client may hold.
      const stop = buttonNamed("Stop", child);
      expect(stop).toBeDefined();
      flushSync(() => stop!.click());
      await vi.waitFor(() => expect(fetch).toHaveBeenCalledWith("/api/conversations/child-1/cancel", { method: "POST", headers: { "x-swage-page-request": "1" } }));
      await vi.advanceTimersByTimeAsync(0);
      expect(child.querySelector('[role="alert"]')).toBeNull();

      // Each cancelled run keeps its own account link once it leaves the
      // running work.
      for (const id of ["run-1", "run-2"]) {
        const cancel = buttonNamed("Cancel run", rowLinkingTo(`/workflow-runs/${id}`));
        expect(cancel).toBeDefined();
        flushSync(() => cancel!.click());
        await vi.waitFor(() => expect(fetch).toHaveBeenCalledWith(`/api/workflow-runs/${id}/cancel`, { method: "POST", headers: { "x-swage-page-request": "1" } }));
        await vi.advanceTimersByTimeAsync(0);
      }
      expect(sectionHeaded("Running").textContent).toContain("Cancellation requested.");
      vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue({ ...overview, sessions: [], workflow_runs: [] });
      channel.signal({ type: "workflow_run_updated", run_id: "run-1" });
      await vi.advanceTimersByTimeAsync(100);
      expect(document.querySelector('a.row-title[href="/workflow-runs/run-1"]')).toBeNull();
      expect(sectionHeaded("Running").textContent).toContain("Nothing is running.");
      expect(sectionHeaded("Running").textContent).not.toContain("Cancellation requested.");
      const accountLinks = Array.from(sectionHeaded("Last active").querySelectorAll<HTMLAnchorElement>('a[href^="/workflow-runs/"]'));
      expect(accountLinks.map((link) => link.textContent)).toEqual(["Second sweep", "Research sweep"]);
      expect(accountLinks.map((link) => link.getAttribute("href"))).toEqual(["/workflow-runs/run-2", "/workflow-runs/run-1"]);
      expect(document.body.textContent).not.toContain("Run cancelled.");
      flushSync(() => accountLinks[1].click());
      expect(onNavigate).toHaveBeenCalledWith("/workflow-runs/run-1");
      expect(document.querySelector('a[href="/conversations/child-1"]')).toBeNull();
    } finally {
      vi.unstubAllGlobals();
      vi.useRealTimers();
    }
  });

  it("lists two runs of one workflow by when each started, what it is about and whose each worker is", async () => {
    const overview = makeOverview();
    const [session] = overview.sessions;
    const worker = (id: string, run: number, label: string, given: string) => ({
      ...session, id, message_preview: "Synthesise the findings.", parent_session_id: "conv-1",
      workflow_worker: { run_id: `run-${run}`, run_name: "research-sweep", run_given: given, label },
    });
    overview.sessions = [
      worker("worker-2", 2, "synthesise", "Tunnels"),
      session,
      worker("worker-1", 1, "synthesise", "Bridges"),
      // A worker's own delegate works for it, and through it for its run.
      { ...session, id: "child-1", message_preview: "Check the dates.", parent_session_id: "worker-1" },
    ];
    const run = { name: "research-sweep", state: "running", questions: [], agent_id: "gateway", agent_display_name: "Gateway", parent_session_id: "conv-1", activity: "Executing" };
    const today = (time: string) => new Date(`${new Date().toDateString()} ${time}`).toISOString();
    overview.workflow_runs = [
      { ...run, id: "run-2", given: "Tunnels", started_at: today("09:00:07") },
      { ...run, id: "run-1", given: "Bridges", started_at: today("09:00:05") },
      { ...run, id: "run-3", name: "fact-check", given: null, parent_run_id: "run-2", started_at: today("09:00:09") },
    ];
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(overview);
    const fetch = vi.fn(async () => new Response(null, { status: 204 }));
    vi.stubGlobal("fetch", fetch);
    try {
      component = mount(ActivityPage, { target: document.body });
      await settleUi();
      const list = sectionHeaded("Running").querySelector("ul")!;
      const outermost = [...list.children].map((row) => row.querySelector("a.row-title")!.getAttribute("href"));
      expect(outermost).toEqual(["/workflow-runs/run-1", "/workflow-runs/run-2", "/conversations/conv-1"]);

      const [first, second] = ["run-1", "run-2"].map((id) => rowLinkingTo(`/workflow-runs/${id}`));
      expect(first.querySelector(".row-given")?.textContent).toBe("Bridges");
      expect(second.querySelector(".row-given")?.textContent).toBe("Tunnels");
      const started = (row: HTMLElement) => row.querySelector(".row-meta time")!;
      expect(started(first).getAttribute("datetime")).toBe(today("09:00:05"));
      expect(started(first).textContent).toMatch(/9:00:05/);
      expect(started(second).textContent).toMatch(/9:00:07/);

      expect(first.contains(rowLinkingTo("/conversations/worker-1"))).toBe(true);
      expect(second.contains(rowLinkingTo("/conversations/worker-2"))).toBe(true);
      expect(second.contains(rowLinkingTo("/workflow-runs/run-3"))).toBe(true);
      expect(rowLinkingTo("/conversations/worker-1").contains(rowLinkingTo("/conversations/child-1"))).toBe(true);
      expect(rowLinkingTo("/conversations/worker-1").querySelector(".row-title")?.textContent).toBe("synthesise");

      // Only the run's own row cancels it, so nothing cancels it unseen.
      expect([...first.querySelectorAll("button")].map((button) => button.textContent?.trim()))
        .toEqual(["Cancel run", "Stop"]);
      const cancel = buttonNamed("Cancel run", second)!;
      const about = document.getElementById(cancel.getAttribute("aria-describedby")!);
      expect(about?.textContent).toContain("Tunnels");
      flushSync(() => cancel.click());
      await vi.waitFor(() => expect(fetch).toHaveBeenCalledWith("/api/workflow-runs/run-2/cancel", expect.anything()));
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("keeps every session within reach of its Stop when their parents lead back to them", async () => {
    const overview = makeOverview();
    const [session] = overview.sessions;
    const running = (id: string, parent_session_id: string) => ({ ...session, id, message_preview: id, parent_session_id });
    overview.sessions = [
      // One that asked to be woken later is its own parent.
      running("self-woken", "self-woken"),
      running("delegate", "self-woken"),
      running("first", "second"),
      running("second", "first"),
      running("helper", "second"),
    ];
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(overview);
    component = mount(ActivityPage, { target: document.body });
    await settleUi();

    const section = sectionHeaded("Running");
    const list = section.querySelector("ul")!;
    expect([...list.children].map((row) => row.querySelector("a.row-title")!.textContent))
      .toEqual(["self-woken", "first", "second"]);
    const row = (id: string) => rowLinkingTo(`/conversations/${id}`);
    for (const { id } of overview.sessions) {
      expect(section.contains(row(id))).toBe(true);
      expect(buttonNamed("Stop", row(id))).toBeDefined();
    }
    expect(row("self-woken").contains(row("delegate"))).toBe(true);
    expect(row("second").contains(row("helper"))).toBe(true);
    // Its own title is the only link to itself.
    expect(row("self-woken").querySelectorAll('a[href="/conversations/self-woken"]')).toHaveLength(1);
  });

  it("lists waiting runs by when each started, each with a way to the run that started it", async () => {
    const overview = makeOverview();
    const run = { name: "research-sweep", state: "parked", questions: [], activity: "Waiting", parent_run_id: "run-1" };
    overview.workflow_runs = [
      { ...run, id: "run-3", started_at: "2026-04-07T12:00:09Z" },
      { ...run, id: "run-2", started_at: "2026-04-07T12:00:05Z" },
      { ...run, id: "run-1", state: "running", parent_run_id: null, started_at: "2026-04-07T12:00:00Z" },
    ];
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(overview);
    component = mount(ActivityPage, { target: document.body });
    await settleUi();
    const rows = [...sectionHeaded("Waiting workflows").querySelectorAll("li")];
    expect(rows.map((row) => row.querySelector("a.row-title")!.getAttribute("href")))
      .toEqual(["/workflow-runs/run-2", "/workflow-runs/run-3"]);
    for (const row of rows) {
      expect(row.querySelector('a[href="/workflow-runs/run-1"]')?.textContent).toBe("Parent run");
    }
  });

  it("puts a run stopped on a question under Waiting on you, with what it asks", async () => {
    const overview = makeOverview({ approvals: [] });
    const run = { name: "research-sweep", state: "parked", activity: "Waiting", questions: [], started_at: "2026-04-07T12:00:05Z" };
    overview.sessions[0] = { ...overview.sessions[0], opening_message: "Survey the **bridges**", message_preview: "Started two runs." };
    overview.workflow_runs = [
      {
        ...run, id: "run-1", given: "Bridges", parent_session_id: "conv-1",
        questions: [{ stage: "verify", asks: "Publish the **findings**?" }, { stage: null, asks: null }],
      },
      { ...run, id: "run-2", given: "Tunnels" },
    ];
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(overview);
    const fetch = vi.fn(async () => new Response(null, { status: 204 }));
    vi.stubGlobal("fetch", fetch);
    const onNavigate = vi.fn();
    try {
      component = mount(ActivityPage, { target: document.body, props: { onNavigate } });
      await settleUi();
      const waiting = sectionHeaded("Waiting on you");
      expect(waiting.querySelector("h2 .tag")?.textContent).toBe("1");
      expect(waiting.textContent).not.toContain("Nothing is waiting on you.");
      const [row] = waiting.querySelectorAll("li");
      expect(row.textContent).toContain("Bridges");
      expect(row.textContent).toContain("verify: Publish the findings?");
      expect(row.textContent).toContain("It asks for a decision.");
      expect(row.querySelector('a[href="/conversations/conv-1"]')?.textContent).toBe("From Survey the bridges");

      const waitingElsewhere = sectionHeaded("Waiting workflows");
      expect(waitingElsewhere.querySelector('a[href="/workflow-runs/run-1"]')).toBeNull();
      expect(waitingElsewhere.querySelector('a[href="/workflow-runs/run-2"]')).not.toBeNull();

      flushSync(() => row.querySelector<HTMLAnchorElement>(".actions a")!.click());
      expect(onNavigate).toHaveBeenCalledWith("/workflow-runs/run-1");
      flushSync(() => buttonNamed("Cancel run", row)!.click());
      await vi.waitFor(() => expect(fetch).toHaveBeenCalledWith("/api/workflow-runs/run-1/cancel", expect.anything()));
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("keeps the agent and the parent run beside a run inside another that is stopped on a question", async () => {
    const overview = makeOverview({ approvals: [] });
    const run = { name: "research-sweep", state: "running", activity: "Executing", questions: [], started_at: "2026-04-07T12:00:05Z" };
    overview.workflow_runs = [
      { ...run, id: "run-1", agent_id: "researcher", agent_display_name: "Researcher", parent_session_id: "conv-1" },
      {
        ...run, id: "run-2", name: "fact-check", state: "parked", activity: "Waiting", parent_run_id: "run-1",
        agent_id: "researcher", agent_display_name: "Researcher",
        questions: [{ stage: null, asks: "Publish the findings?" }],
      },
    ];
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(overview);
    component = mount(ActivityPage, { target: document.body });
    await settleUi();
    const [row] = sectionHeaded("Waiting on you").querySelectorAll("li");
    expect(row.textContent).toContain("Publish the findings?");
    expect(row.textContent).toContain("Researcher");
    expect(row.querySelector('a[href="/workflow-runs/run-1"]')?.textContent).toBe("Parent run");
  });

  it("links a question that a turn waits on to the conversation that asked", async () => {
    const overview = makeOverview();
    overview.sessions[0] = {
      ...overview.sessions[0], agent_id: "__workflow_ephemeral__", agent_display_name: "Workflow worker",
      workflow_worker: { run_id: "run-1", run_name: "research-sweep", run_given: "Bridges" },
    };
    // The question is the turn's: it names the conversation beside its owner.
    overview.approvals[0] = {
      ...overview.approvals[0], agent_id: "__workflow_ephemeral__", conversation_id: "conv-1",
    } as OperatorOverview["approvals"][number];
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(overview);
    component = mount(ActivityPage, { target: document.body });
    await settleUi();
    const waiting = sectionHeaded("Waiting on you");
    expect(waiting.querySelector('a[href="/conversations/conv-1"]')?.textContent).toBe("Open session");
    expect(waiting.textContent).toContain("asked by Workflow worker");
    expect(waiting.textContent).toContain("Part of research-sweep: Bridges");
  });

  it("names a workflow's worker, and its run, beside what the worker asks", async () => {
    const overview = makeOverview();
    overview.sessions[0] = {
      ...overview.sessions[0], agent_id: "__workflow_ephemeral__", agent_display_name: "Workflow worker",
      workflow_worker: { run_id: "run-1", run_name: "research-sweep", run_given: "Bridges" },
    };
    overview.approvals[0] = {
      ...overview.approvals[0], agent_id: "__workflow_ephemeral__", session_id: "conv-1",
    } as OperatorOverview["approvals"][number];
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(overview);
    component = mount(ActivityPage, { target: document.body });
    await settleUi();
    expect(sectionHeaded("Waiting on you").textContent).toContain("asked by Workflow worker");
    expect(sectionHeaded("Waiting on you").textContent).toContain("Part of research-sweep: Bridges");
    expect(document.body.textContent).not.toContain("__workflow_ephemeral__");
  });

  it("names the run of a worker that has finished", async () => {
    const overview = makeOverview();
    overview.sessions[0] = {
      ...overview.sessions[0], has_running_turn: false,
      workflow_worker: { run_id: "run-1", run_name: "research-sweep", run_given: "Bridges" },
    };
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(overview);
    component = mount(ActivityPage, { target: document.body });
    await settleUi();
    const row = rowLinkingTo("/conversations/conv-1");
    expect(sectionHeaded("Last active").contains(row)).toBe(true);
    expect(row.querySelector(".row-title")?.textContent).toBe("Busy session");
    expect(row.querySelector('a[href="/workflow-runs/run-1"]')?.textContent?.trim()).toBe("Part of research-sweep: Bridges");
  });

  it("cancels the run a session belongs to rather than stopping the session alone", async () => {
    const overview = makeOverview();
    overview.sessions[0] = { ...overview.sessions[0], workflow_worker: { run_id: "run-9", run_name: "Research sweep", run_given: "Bridges", label: "search:1" } };
    overview.workflow_runs = [
      { id: "run-10", name: "Parked sweep", state: "parked", questions: [], parent_run_id: "run-9", activity: "Waiting", started_at: "2026-04-07T12:00:00Z" },
    ];
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(overview);
    const fetch = vi.fn(async () => new Response(null, { status: 204 }));
    vi.stubGlobal("fetch", fetch);
    try {
      component = mount(ActivityPage, { target: document.body });
      await settleUi();
      const parked = rowLinkingTo("/workflow-runs/run-10");
      expect(badgeLabels(parked)).toEqual(["Waiting"]);
      expect(parked.querySelector('a[href="/workflow-runs/run-9"]')?.textContent).toBe("Parent run");

      const session = rowLinkingTo("/conversations/conv-1");
      expect(session.querySelector(".row-title")?.textContent).toBe("search:1");
      expect(session.querySelector('a[href="/workflow-runs/run-9"]')?.textContent?.trim())
        .toBe("Part of Research sweep: Bridges");
      expect(buttonNamed("Stop", session)).toBeUndefined();
      flushSync(() => buttonNamed("Cancel run", session)!.click());
      await vi.waitFor(() => expect(fetch).toHaveBeenCalledWith("/api/workflow-runs/run-9/cancel", { method: "POST", headers: { "x-swage-page-request": "1" } }));
      await vi.waitFor(() => expect(sectionHeaded("Running").textContent).toContain("Cancellation requested."));
      expect(sectionHeaded("Running").textContent).not.toContain("Run cancelled.");
      expect(sectionHeaded("Running").querySelector('a[href="/workflow-runs/run-9"]')?.textContent).toBe("View run");
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("keeps a session running and says why when its Stop is refused", async () => {
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(liveFleet());
    const fetch = vi.fn(async () => new Response(
      JSON.stringify({ code: "conflict", message: "Nothing is running in this conversation to stop." }),
      { status: 409, headers: { "Content-Type": "application/json" } },
    ));
    vi.stubGlobal("fetch", fetch);
    try {
      component = mount(ActivityPage, { target: document.body });
      await settleUi();
      flushSync(() => buttonNamed("Stop", rowLinkingTo("/conversations/child-1"))!.click());
      await vi.waitFor(() => expect(rowLinkingTo("/conversations/child-1").querySelector('[role="alert"]')?.textContent)
        .toContain("Nothing is running in this conversation to stop."));
      const child = rowLinkingTo("/conversations/child-1");
      expect(badgeLabels(child)).toContain("Running");
      expect(buttonNamed("Stop", child)?.disabled).toBe(false);
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it.each([
    ["manual", "Manual run"], ["tick", "Scheduled run"], ["agent", "Started by an agent"],
  ] as const)("names the %s trigger the same way as Schedules", async (trigger, label) => {
    const overview = makeOverview();
    overview.sessions[0] = {
      ...overview.sessions[0],
      source: "Schedule schedule-1",
      origin: { kind: "schedule_run", schedule_id: "schedule-1" },
      schedule_trigger: trigger,
    };
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(overview);
    component = mount(ActivityPage, { target: document.body });
    await settleUi();
    expect(rowLinkingTo("/conversations/conv-1").textContent).toContain(label);
  });

  it("shows progress even when another signal arrives during every overview read", async () => {
    vi.useFakeTimers();
    const channel = fakeChannel();
    const slow = Promise.withResolvers<ReturnType<typeof makeOverview>>();
    const later = Promise.withResolvers<ReturnType<typeof makeOverview>>();
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValueOnce(liveFleet())
      .mockReturnValueOnce(slow.promise).mockReturnValueOnce(later.promise);
    try {
      component = mount(ActivityPage, { target: document.body, props: { channelFactory: () => channel } });
      await vi.advanceTimersByTimeAsync(0);
      channel.signal({ type: "schedules_changed" });
      await vi.advanceTimersByTimeAsync(150);
      channel.signal({ type: "schedules_changed" });
      await vi.advanceTimersByTimeAsync(150);
      const changed = liveFleet();
      changed.sessions[0].topic_name = "Fieldwork";
      slow.resolve(changed);
      await vi.advanceTimersByTimeAsync(150);
      expect(document.body.textContent).toContain("Fieldwork");
      later.resolve(liveFleet());
      await vi.advanceTimersByTimeAsync(150);
      expect(document.body.textContent).not.toContain("Fieldwork");
    } finally {
      vi.useRealTimers();
    }
  });

  it("follows the gateway's signals without a refresh", async () => {
    vi.useFakeTimers();
    const channel = fakeChannel();
    const overview = liveFleet();
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(overview);
    try {
      component = mount(ActivityPage, { target: document.body, props: { channelFactory: () => channel } });
      await vi.advanceTimersByTimeAsync(0);
      expect(badgeLabels(rowLinkingTo("/conversations/child-1"))).toContain("Running");

      // Nothing changes on a timer: reads follow signals.
      const reads = vi.mocked(operatorApi.fetchOperatorOverview).mock.calls.length;
      await vi.advanceTimersByTimeAsync(UNSETTLED_RUN_REFRESH_MS * 2);
      expect(operatorApi.fetchOperatorOverview).toHaveBeenCalledTimes(reads);

      // A child settling elsewhere reaches the open page.
      vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue({
        ...overview,
        sessions: [{ ...overview.sessions[0], has_running_turn: false, ending: "failed", activity: "idle" }],
      });
      channel.signal({ type: "session_updated", session_id: "child-1" });
      channel.signal({ type: "session_updated", session_id: "parent-1" });
      await vi.advanceTimersByTimeAsync(100);
      expect(operatorApi.fetchOperatorOverview).toHaveBeenCalledTimes(reads + 1);
      const settled = rowLinkingTo("/conversations/child-1");
      expect(sectionHeaded("Last active").contains(settled)).toBe(true);
      expect(badgeLabels(settled)).toEqual(["Failed"]);
      expect(settled.querySelector("button")).toBeNull();

      vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue({
        ...overview,
        sessions: [{ ...overview.sessions[0], topic_name: "Fieldwork" }],
      });
      channel.signal({ type: "settings_changed" });
      await vi.advanceTimersByTimeAsync(100);
      expect(rowLinkingTo("/conversations/child-1").textContent).toContain("Fieldwork");

      // A run ending, a run parking, a dropped burst and a reconnect each
      // re-read the page.
      vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue({ ...overview, workflow_runs: [] });
      channel.signal({ type: "workflow_run_updated", run_id: "run-1" });
      await vi.advanceTimersByTimeAsync(100);
      expect(document.querySelector('a[href="/workflow-runs/run-1"]')).toBeNull();
      channel.signal({ type: "workflow_run_updated", run_id: "run-2" });
      await vi.advanceTimersByTimeAsync(100);
      channel.signal({ type: "lagged", dropped: 3 });
      await vi.advanceTimersByTimeAsync(100);
      channel.reconnect();
      await vi.advanceTimersByTimeAsync(100);
      expect(operatorApi.fetchOperatorOverview).toHaveBeenCalledTimes(reads + 6);

      // Deleting an agent can stop a schedule before its next run.
      vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue({
        ...overview,
        schedules: { schedules: [makeSchedule({ message: "Read the news.", agent_missing: true })] },
      });
      channel.signal({ type: "agent_definitions_changed" });
      await vi.advanceTimersByTimeAsync(100);
      expect(document.body.textContent).toContain("Read the news.” does not run");

      // Signals that say nothing about running work are ignored.
      channel.signal({ type: "library_updated", entry_id: "entry-1" });
      await vi.advanceTimersByTimeAsync(100);
      expect(operatorApi.fetchOperatorOverview).toHaveBeenCalledTimes(reads + 7);

      unmount(component);
      component = undefined;
      expect(channel.closed).toBe(true);
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps a refused Cancel's reason through the reloads signals cause", async () => {
    vi.useFakeTimers();
    const channel = fakeChannel();
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(liveFleet());
    vi.stubGlobal("fetch", vi.fn(async () => new Response(null, { status: 409 })));
    try {
      component = mount(ActivityPage, { target: document.body, props: { channelFactory: () => channel } });
      await vi.advanceTimersByTimeAsync(0);
      flushSync(() => buttonNamed("Cancel run", rowLinkingTo("/workflow-runs/run-1"))!.click());
      await vi.advanceTimersByTimeAsync(0);
      const alert = () => document.querySelector('[role="alert"]')?.textContent ?? "";
      expect(alert()).toContain("HTTP 409");

      channel.signal({ type: "session_updated", session_id: "child-1" });
      await vi.advanceTimersByTimeAsync(100);
      expect(operatorApi.fetchOperatorOverview).toHaveBeenCalledTimes(2);
      expect(alert()).toContain("HTTP 409");
    } finally {
      vi.unstubAllGlobals();
      vi.useRealTimers();
    }
  });

  it("shows a request waiting on the person as it arrives, and its session as waiting on them", async () => {
    vi.useFakeTimers();
    const channel = fakeChannel();
    const overview = { ...liveFleet(), approvals: [] };
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(overview);
    try {
      component = mount(ActivityPage, { target: document.body, props: { channelFactory: () => channel } });
      await vi.advanceTimersByTimeAsync(0);
      expect(sectionHeaded("Waiting on you").textContent).toContain("Nothing is waiting on you.");

      vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue({
        ...overview,
        sessions: [{ ...overview.sessions[0], awaiting_approval: true, activity: "awaiting_approval" }],
        approvals: makeOverview().approvals,
      });
      channel.signal({ type: "session_updated", session_id: "child-1" });
      await vi.advanceTimersByTimeAsync(100);
      const waiting = sectionHeaded("Waiting on you");
      expect(waiting.textContent).not.toContain("Nothing is waiting on you.");
      expect(waiting.textContent).toContain("Allow shell command");
      const labels = badgeLabels(rowLinkingTo("/conversations/child-1"));
      expect(labels).toContain("Waiting on you");
      expect(labels).not.toContain("Running");
    } finally {
      vi.useRealTimers();
    }
  });

  it.each([false, true])("counts only an active schedule's next run in the schedules line (gated: %s)", async (gated) => {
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
      next_run_at: "2026-01-01T02:00:00Z",
    };
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(
      makeOverview({ schedules: { schedules: [paused, active] } }),
    );
    component = mount(ActivityPage, { target: document.body });
    await settleUi();

    const line = () => document.querySelector('a[href="/schedules"]')?.textContent ?? "";
    expect(line()).toContain(`1 active · 1 paused · next run ${momentWords(active.next_run_at)}`);
    expect(line()).not.toContain(momentWords(nextRun));

    unmount(component);
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(
      makeOverview({ schedules: { schedules: [paused] } }),
    );
    component = mount(ActivityPage, { target: document.body });
    await settleUi();
    expect(line()).toContain("0 active · 1 paused");
    expect(line()).not.toContain("next run");
  });

  it("summarises schedules, channels and devices with a way to where each is set up", async () => {
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValueOnce(makeOverview());
    const onNavigate = vi.fn();

    component = mount(ActivityPage, { target: document.body, props: { onNavigate } });
    await settleUi();

    const elsewhere = sectionHeaded("Set up elsewhere");
    const place = (href: string) => elsewhere.querySelector<HTMLAnchorElement>(`a[href="${href}"]`);
    expect(place("/schedules")?.textContent).toContain("Schedules");
    expect(place("/schedules")?.textContent).toContain("1 active");
    expect(place("/settings/channels")?.textContent).toContain("Development direct messages active, 1 linked chat");
    expect(place("/settings/devices")?.textContent).toContain("1 connected");
    expect(place("/settings/devices")?.textContent).not.toContain("No other device is attached.");
    expect(sectionHeaded("Waiting on you").textContent).toContain("Allow shell command");

    flushSync(() => place("/settings/devices")!.click());
    expect(onNavigate).toHaveBeenCalledWith("/settings/devices");
  });

  it("says when nothing is scheduled, no channel is set up and no other device is attached", async () => {
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValueOnce(
      makeOverview({ schedules: { schedules: [] }, channels: { channels: [] }, devices: [] }),
    );
    component = mount(ActivityPage, { target: document.body });
    await settleUi();

    const elsewhere = sectionHeaded("Set up elsewhere").textContent;
    expect(elsewhere).toContain("Nothing is scheduled.");
    expect(elsewhere).toContain("No channel is set up.");
    expect(elsewhere).toContain("No devices connected.");
  });

  it("states the gateway's health and names what counts against it, with where to mend it", async () => {
    const overview = makeOverview({
      channels: {
        channels: [{ integration: "dev_dm", status: "degraded", route_count: 2, delivery_count: 0, last_delivery_at: null }],
      },
    });
    overview.gateway = { ...overview.gateway, health: "degraded", shutdown_requested: true };
    overview.devices[0] = { ...overview.devices[0], state: "disconnected" };
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValueOnce(overview);
    component = mount(ActivityPage, { target: document.body });
    await settleUi();

    const gateway = document.querySelector(".gateway")!;
    expect(badgeLabels(gateway)).toEqual(["Needs attention"]);
    expect(gateway.textContent?.replace(/\s+/g, " ")).toContain("2 turns running · 1 window open");
    expect(document.querySelector('[role="status"]')?.textContent).toContain("The gateway is shutting down.");

    const notices = [...document.querySelectorAll(".notice.warning")];
    const device = notices.find((notice) => notice.textContent?.includes("Build device is not connected."));
    expect(device?.querySelector("a")?.getAttribute("href")).toBe("/settings/devices");
    const channel = notices.find((notice) => notice.textContent?.includes("Development direct messages is not delivering."));
    expect(channel?.querySelector("a")?.getAttribute("href")).toBe("/settings/channels");
    expect(document.querySelector('a[href="/settings/devices"]:not(.notice a)')?.textContent).toContain("0 connected · 1 away");
  });

  it("names a schedule whose script is failing, with the way to it", async () => {
    const script = { command: "./check.sh", then: "wake_agent" } as const;
    const failing = makeSchedule({
      message: "Watch the inbox.",
      script,
      last_script_run: {
        script, started_at: "2026-01-01T00:00:00Z", ended_at: "2026-01-01T00:00:01Z",
        result: "failed", exit_code: 2, output: "", errors: "", problem: "It ended with exit status 2.",
      },
    });
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValueOnce(
      makeOverview({ schedules: { schedules: [failing] } }),
    );
    component = mount(ActivityPage, { target: document.body });
    await settleUi();

    const notice = [...document.querySelectorAll(".notice.warning")].find((entry) =>
      entry.textContent?.includes("The script for the schedule “Watch the inbox.” is failing."),
    );
    expect(notice?.querySelector("a")?.getAttribute("href")).toBe("/schedules");
  });

  it("names a finished one-off whose script failed, a schedule without its agent and one whose output did not arrive", async () => {
    const script = { command: "./check.sh", then: "wake_agent" } as const;
    const target = { kind: "channel", integration: "telegram", account: "bot", conversation: "42" } as const;
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValueOnce(
      makeOverview({ schedules: { schedules: [
        makeSchedule({
          id: "once", message: "Move the files.", status: "completed", script,
          last_script_run: {
            script, started_at: "2026-01-01T00:00:00Z", ended_at: "2026-01-01T00:00:01Z",
            result: "failed", exit_code: 2, output: "", errors: "", problem: "It ended with exit status 2.",
          },
        }),
        makeSchedule({ id: "gone", message: "Read the news.", agent_missing: true, status: "completed", spec: { kind: "one_shot", at: "2026-01-01T00:00:00Z" } }),
        makeSchedule({
          id: "unsent", message: "Report the disk.",
          undelivered: { run_id: "run-1", deliveries: [{ position: 0, target, status: "failed", partly_received: true, problem: "Telegram refused the rest", at: "2026-01-01T00:00:00Z" }] },
        }),
        makeSchedule({
          id: "unknown", message: "Report the load.",
          routing: { store_local_output: false, deliver_to_origin: false, explicit_targets: [
            { kind: "webhook", url: "https://example.org/one" },
            { kind: "webhook", url: "https://example.org/private" },
          ] },
          undelivered: { run_id: "run-2", deliveries: [{ position: 1, target: { kind: "webhook", url: "https://example.org/private" }, status: "uncertain", problem: "No answer", at: "2026-01-01T00:00:00Z" }] },
        }),
      ] } }),
    );
    component = mount(ActivityPage, { target: document.body });
    await settleUi();

    const notices = [...document.querySelectorAll(".notice.warning")].map((entry) => entry.textContent);
    for (const words of [
      "The script for the schedule “Move the files.” is failing.",
      "The schedule “Read the news.” does not run, because its agent has been deleted.",
      "Report the disk.",
      "Report the load.",
    ]) {
      expect(notices.some((notice) => notice?.includes(words))).toBe(true);
    }
    const partial = notices.find((text) => text?.includes("Report the disk."));
    expect(partial).toMatch(/first part.*Telegram · 42 via bot/i);
    expect(partial).toContain("Telegram refused the rest");
    const uncertain = notices.find((text) => text?.includes("Report the load."));
    expect(uncertain).toContain("may not have reached example.org (web address 2)");
    expect(uncertain).toContain("No answer");
    expect(uncertain).not.toContain("private");
  });

  it("lists a schedule's running script, counts it and stops it", async () => {
    const script = { command: "./long.sh", then: "deliver_output" } as const;
    const overview = makeOverview({ sessions: [], workflow_runs: [], schedules: { schedules: [
      makeSchedule({
        message: "Report the disk.", script: null,
        last_script_run: { script, started_at: "2026-01-01T00:00:00Z", output: "", errors: "" },
      }),
    ] } });
    overview.gateway.active_turn_count = 0;
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(overview);
    component = mount(ActivityPage, { target: document.body });
    await settleUi();

    expect(document.querySelector(".gateway")?.textContent).toContain("1 script running");
    const section = sectionHeaded("Running");
    expect(section.textContent).toContain("Report the disk.");
    expect(section.textContent).not.toContain("Nothing is running.");
    flushSync(() => buttonNamed("Stop script", section)!.click());
    await settleUi();
    expect(operatorApi.stopScheduleScript).toHaveBeenCalledExactlyOnceWith("schedule-1");
  });

  it("says why the activity could not be read and reads it again on request", async () => {
    vi.mocked(operatorApi.fetchOperatorOverview)
      .mockRejectedValueOnce(new Error("gateway unreachable"))
      .mockResolvedValueOnce(makeOverview());
    component = mount(ActivityPage, { target: document.body });
    await settleUi();

    expect(document.querySelector('[role="alert"]')?.textContent).toContain("gateway unreachable");
    const again = buttonNamed("Reload");
    expect(again).toBeDefined();
    flushSync(() => again!.click());
    await settleUi();

    expect(operatorApi.fetchOperatorOverview).toHaveBeenCalledTimes(2);
    expect(document.querySelector('[role="alert"]')).toBeNull();
    expect(sectionHeaded("Waiting on you").textContent).toContain("Allow shell command");
  });

  it("opens the read-only record on demand", async () => {
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValueOnce(makeOverview());
    vi.mocked(operatorApi.fetchOperatorHistory).mockResolvedValueOnce({
      configuration_changes: [],
      variant_selections: [],
      assembly_reports: [],
    });
    component = mount(ActivityPage, { target: document.body });
    await settleUi();

    expect(operatorApi.fetchOperatorHistory).not.toHaveBeenCalled();
    const record = buttonNamed("Record");
    expect(record).toBeDefined();
    expect(record!.getAttribute("aria-pressed")).toBe("false");
    flushSync(() => record!.click());
    await settleUi();

    expect(record!.getAttribute("aria-pressed")).toBe("true");
    expect(buttonNamed("Now")?.getAttribute("aria-pressed")).toBe("false");
    expect(operatorApi.fetchOperatorHistory).not.toHaveBeenCalled();
    expect(document.querySelector('[aria-label="Record"]')).not.toBeNull();
    expect(document.querySelector("section[aria-labelledby]")).toBeNull();
    flushSync(() => buttonNamed("Setting changes")!.click());
    await settleUi();
    expect(operatorApi.fetchOperatorHistory).toHaveBeenCalledOnce();
    expect(document.body.textContent).toContain("No setting has been changed.");
  });

  it("can allow any administrator command for each machine and login on one schedule", async () => {
    const targets = [
      { destination: "sam@nas", login: "Storage" },
      { destination: "lee@desktop", login: "Office" },
    ];
    const needs = (command: string[]) => targets.map(target => ({
      item: { kind: "administrator_command" as const, ...target, command },
    }));
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(makeOverview({ approvals: [{
      id: "weekly", session_id: "conv-1", agent_id: "gateway", prompt: "Set up weekly updates?",
      subject: { kind: "schedule_needs", schedule_id: "s1", needs: needs(["/usr/bin/update"]) },
      alternatives: [{ kind: "schedule_needs", schedule_id: "s1", needs: needs([]) }],
      offered: ["schedule"],
    }] }));
    component = mount(ActivityPage, { target: document.body });
    await settleUi();
    const waiting = sectionHeaded("Waiting on you");
    const [exact, any] = waiting.querySelectorAll<HTMLInputElement>('input[type="radio"]');
    expect(exact.checked).toBe(true);
    expect(waiting.textContent).toContain("/usr/bin/update");
    expect(any.labels![0].textContent).toMatch(/any administrator command.*sam@nas.*Storage.*any administrator command.*lee@desktop.*Office/i);
    flushSync(() => any.click());
    flushSync(() => buttonNamed("Allow")!.click());
    await settleUi();
    expect(operatorApi.approvePendingAction).toHaveBeenCalledWith("weekly", "allowed from the activity page", "schedule", 0);
  });

  it("keeps a schedule's folder question without a run to resume to a single use", async () => {
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(makeOverview({ approvals: [{
      id: "folder", session_id: "conv-1", agent_id: "gateway", prompt: "Read the notes?",
      subject: { kind: "location", path: "/notes", access: "read" },
      schedule_id: "s1", offered: ["schedule", "once"],
    }] }));
    component = mount(ActivityPage, { target: document.body });
    await settleUi();
    const once = sectionHeaded("Waiting on you").querySelector('option[value="once"]');
    expect(once?.textContent).toBe("just this once");
  });

  it("allows a waiting question from the activity page", async () => {
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(makeOverview());
    vi.mocked(operatorApi.approvePendingAction).mockResolvedValueOnce();

    component = mount(ActivityPage, { target: document.body });
    await settleUi();

    const reach = sectionHeaded("Waiting on you").querySelector("select")!;
    reach.value = "session";
    flushSync(() => reach.dispatchEvent(new Event("change", { bubbles: true })));
    const approve = buttonNamed("Allow");
    expect(approve).toBeDefined();
    flushSync(() => approve!.dispatchEvent(new MouseEvent("click", { bubbles: true })));
    await settleUi();
    expect(operatorApi.approvePendingAction).toHaveBeenCalledWith(
      "approval-1",
      "allowed from the activity page",
      "session",
    );
    expect(operatorApi.fetchOperatorOverview).toHaveBeenCalledTimes(2);
  });

  it("denies a waiting question from the activity page", async () => {
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(makeOverview());
    vi.mocked(operatorApi.rejectPendingAction).mockResolvedValueOnce();

    component = mount(ActivityPage, { target: document.body });
    await settleUi();

    flushSync(() => buttonNamed("Don’t allow")!.click());
    await settleUi();
    expect(operatorApi.rejectPendingAction).toHaveBeenCalledWith("approval-1", "denied from the activity page");
    expect(operatorApi.approvePendingAction).not.toHaveBeenCalled();
  });

  it("answers a question with exactly the scopes it offers and shows the call", async () => {
    const overview = makeOverview();
    const fallback = {
      ...overview.approvals[0],
      id: "approval-2",
      subject: { kind: "unsandboxed" as const },
      offered: ["session" as const],
      tool_name: null,
      tool_arguments: null,
      prompt: "Run this turn without the sandbox?",
    };
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue({
      ...overview,
      approvals: [overview.approvals[0], fallback],
    });
    vi.mocked(operatorApi.approvePendingAction).mockResolvedValueOnce();

    component = mount(ActivityPage, { target: document.body });
    await settleUi();

    const labels = Array.from(sectionHeaded("Waiting on you").querySelectorAll("button")).map(
      (button) => button.textContent?.trim(),
    );
    expect(labels).toEqual([
      "Allow",
      "Don’t allow",
      "Run without the sandbox",
      "Don’t run",
    ]);
    expect(document.querySelector('[aria-label="Call arguments"]')?.textContent).toContain(
      '"command": "make test"',
    );

    const runUnsandboxed = buttonNamed("Run without the sandbox");
    flushSync(() => runUnsandboxed!.dispatchEvent(new MouseEvent("click", { bubbles: true })));
    await settleUi();
    expect(operatorApi.approvePendingAction).toHaveBeenCalledWith(
      "approval-2",
      "allowed from the activity page",
      "session",
    );
  });
});

describe("ActivityPage session summaries", () => {
  let component: MountedComponent | undefined;
  let stylesheet: HTMLStyleElement | undefined;

  beforeEach(() => vi.clearAllMocks());
  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    stylesheet?.remove();
    stylesheet = undefined;
    document.body.replaceChildren();
  });

  it.each([
    ["**Amber Cabinet** - **Size:** `120 × 60 cm`", "Amber Cabinet - Size: 120 × 60 cm"],
    ["## Ingredients\n\n| Name | ID |\n| --- | --- |\n| Lentils | 42 |", "Ingredients Name ID Lentils 42"],
    ["[Open child](swage://session/child-id)", "Open child"],
  ])("renders the session's latest message as plain text: %s", async (source, expected) => {
    const overview = makeOverview();
    overview.sessions[0].message_preview = source;
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValueOnce(overview);
    component = mount(ActivityPage, { target: document.body });
    await settleUi();
    const row = rowLinkingTo("/conversations/conv-1");
    expect(row.querySelector(".row-title")?.textContent).toBe(expected);
    expect(row.querySelector(".row-meta")?.textContent).toContain("default");
  });

  it("keeps a long session summary to one line", async () => {
    const overview = makeOverview();
    overview.sessions[0].message_preview = Array.from({ length: 300 }, (_, i) => `Line ${i}: **${"Amber".repeat(50)}**`).join("\n");
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValueOnce(overview);
    component = mount(ActivityPage, { target: document.body });
    await settleUi();

    // Vitest does not install Svelte's component CSS. Install the compiled
    // stylesheet under the scope class the mounted title carries, so the
    // assertions read styles applied to its real DOM.
    const summary = document.querySelector<HTMLElement>("a.row-title")!;
    const scope = Array.from(summary.classList).find((name) => name.startsWith("svelte-"));
    expect(scope).toBeDefined();
    const { css } = compile(activityPageSource, { filename: "ActivityPage.svelte" });
    stylesheet = document.createElement("style");
    stylesheet.textContent = (css?.code ?? "").replace(/svelte-[a-z0-9]+/g, scope!);
    document.head.append(stylesheet);

    const style = getComputedStyle(summary);
    expect(style.display).toBe("block");
    expect(style.overflow).toBe("hidden");
    expect(style.whiteSpace).toBe("nowrap");
    expect(style.getPropertyValue("text-overflow")).toBe("ellipsis");
  });
});
