// @vitest-environment jsdom
/**
 * The session index: order, grouping beneath a source, the topic
 * filter as a membership change, the archived view, and the disclosure
 * that collapses a group's automated sessions.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import { createClassComponent } from "svelte/legacy";

import SessionIndex from "../components/SessionIndex.svelte";
import * as sessionsApi from "../api/sessions";
import type { RecentSession } from "../protocol/RecentSession";
import type { RecentSessionsEntry } from "../protocol/RecentSessionsEntry";
import type { ServerEvent } from "../types";

// A stand-in for the server end of the work-surface channel: `emit` pushes
// into whatever the list subscribed with, and nothing after `close`, as the
// real channel delivers nothing once closed.
function fakeChannel() {
  const handlers: ((event: ServerEvent) => void)[] = [];
  const reconnectHandlers: (() => void)[] = [];
  const channel = {
    closed: false,
    onSignal(handler: (event: ServerEvent) => void) {
      handlers.push(handler);
    },
    onReconnect(handler: () => void) {
      reconnectHandlers.push(handler);
    },
    reconnect() {
      for (const handler of reconnectHandlers) handler();
    },
    close() {
      channel.closed = true;
    },
    emit(event: ServerEvent) {
      if (channel.closed) return;
      for (const handler of handlers) handler(event);
    },
  };
  return channel;
}

vi.mock("../api/sessions", () => ({
  listRecentSessions: vi.fn(),
}));

type MountedComponent = ReturnType<typeof mount>;

function makeSession(overrides: Partial<RecentSession> = {}): RecentSession {
  return {
    id: "conv-1",
    topic_name: "General",
    agent_id: "gateway",
    agent_display_name: "Gateway",
    origin: { kind: "direct" },
    created_at: "2026-09-15T08:00:00Z",
    last_activity: "2026-09-15T08:00:00Z",
    message_preview: "Plan the release",
    has_interrupted_turn: false,
    has_running_turn: false,
    awaiting_approval: false,
    ...overrides,
  };
}

function conversationEntry(
  session: RecentSession,
  automated: RecentSession[] = [],
): RecentSessionsEntry {
  return {
    source: { kind: "conversation", session },
    last_activity: automated[0]?.last_activity ?? session.last_activity,
    automated,
  };
}

async function settle(): Promise<void> {
  for (let i = 0; i < 6; i += 1) {
    await Promise.resolve();
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
  flushSync();
}

function buttonNamed(name: string, within: ParentNode = document): HTMLButtonElement {
  const button = Array.from(within.querySelectorAll("button")).find(
    (candidate) => candidate.textContent?.replace(/\s+/g, " ").trim() === name,
  );
  if (!button) throw new Error(`Button not found: ${name}`);
  return button;
}

// Session buttons also include metadata in their name. Use the preview text
// to identify a row independently of the status or time being tested.
function sessionButton(preview: string, within: ParentNode = document): HTMLButtonElement {
  for (const button of within.querySelectorAll("button")) {
    if (button.querySelector(".preview")?.textContent === preview) return button;
  }
  throw new Error(`Session button not found: ${preview}`);
}

function automatedSessions(): HTMLUListElement | null {
  return document.querySelector('ul[aria-label="Automated sessions"]');
}

function topicFilter(): HTMLSelectElement {
  return document.querySelector<HTMLSelectElement>('select[aria-label="Show sessions from"]')!;
}

function filterByTopic(topicId: string): void {
  const filter = topicFilter();
  flushSync(() => {
    filter.value = topicId;
    filter.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

describe("SessionIndex", () => {
  let component: MountedComponent | undefined;

  beforeEach(() => {
    vi.mocked(sessionsApi.listRecentSessions).mockReset();
    localStorage.clear();
  });

  afterEach(() => {
    if (component) {
      unmount(component);
      component = undefined;
    }
    document.body.replaceChildren();
  });

  it("starts a new session from the index", async () => {
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([]);
    const onNewSession = vi.fn();
    const onSelectSession = vi.fn();
    component = mount(SessionIndex, { target: document.body, props: { onNewSession, onSelectSession } });
    await settle();

    flushSync(() => buttonNamed("New session").click());
    expect(onNewSession).toHaveBeenCalledExactlyOnceWith();
    expect(onSelectSession).not.toHaveBeenCalled();
  });

  it.each([
    ["parent", "Parent session", "Child session"],
    ["child", "Child session", "Parent session"],
  ])("marks the %s session as current", async (activeSessionId, current, other) => {
    const parent = makeSession({ id: "parent", message_preview: "Parent session" });
    const child = makeSession({
      id: "child",
      message_preview: "Child session",
      origin: { kind: "delegation", parent_session_id: parent.id },
      has_running_turn: true,
    });
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([conversationEntry(parent, [child])]);
    component = mount(SessionIndex, { target: document.body, props: { activeSessionId } });
    await settle();

    expect(sessionButton(current).getAttribute("aria-current")).toBe("true");
    expect(sessionButton(other).hasAttribute("aria-current")).toBe(false);
  });

  it("reads a session held on the person's approval as waiting on them, not running", async () => {
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([
      conversationEntry(makeSession({ id: "held", message_preview: "Held reply", has_running_turn: true, awaiting_approval: true, latest_turn_state: "awaiting_approval" })),
      conversationEntry(makeSession({ id: "busy", message_preview: "Busy reply", has_running_turn: true, latest_turn_state: "processing" })),
    ]);
    component = mount(SessionIndex, { target: document.body });
    await settle();
    const held = sessionButton("Held reply");
    const busy = sessionButton("Busy reply");
    expect(held.querySelector(".state-words")?.textContent).toBe("Waiting for your answer");
    expect(held.textContent).not.toContain("Running");
    expect(busy.querySelector(".state-words")?.textContent).toBe("Running");
    expect(busy.textContent).not.toContain("Waiting for your answer");
  });

  it("labels the latest failed and interrupted responses and clears markers after recovery", async () => {
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([
      conversationEntry(makeSession({ id: "failed", message_preview: "Failed direct reply", latest_turn_state: "failed" })),
      conversationEntry(makeSession({ id: "interrupted", message_preview: "Interrupted direct reply", latest_turn_state: "interrupted" })),
      conversationEntry(makeSession({ id: "recovered", message_preview: "Recovered direct reply", has_interrupted_turn: true, latest_turn_state: "completed" })),
      { source: { kind: "schedule", id: "schedule", message: "Nightly" }, last_activity: "2026-10-01T00:00:00Z",
        automated: [makeSession({ id: "scheduled-failure", message_preview: "Failed scheduled reply", latest_turn_state: "failed", origin: { kind: "schedule_run", schedule_id: "schedule" } })] },
    ]);
    component = mount(SessionIndex, { target: document.body });
    await settle();
    for (const [preview, label, opposite] of [
      ["Failed direct reply", "Last response failed", "Interrupted"],
      ["Interrupted direct reply", "Interrupted", "Last response failed"],
    ]) {
      const row = sessionButton(preview);
      expect(row.querySelector(".state-words")?.textContent).toBe(label);
      expect(row.textContent).not.toContain(opposite);
    }
    expect(sessionButton("Recovered direct reply").querySelector(".state-words")).toBeNull();
    flushSync(() => sessionButton("Nightly").click());
    const scheduled = sessionButton("Failed scheduled reply", automatedSessions()!);
    expect(scheduled.querySelector(".state-words")?.textContent).toBe("Last response failed");
  });

  it("says that a session was stopped without marking it as trouble", async () => {
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([
      conversationEntry(makeSession({ id: "stopped", message_preview: "Stopped reply", latest_turn_state: "cancelled" })),
      conversationEntry(makeSession({ id: "failed", message_preview: "Failed reply", latest_turn_state: "failed" })),
    ]);
    component = mount(SessionIndex, { target: document.body });
    await settle();
    const stopped = sessionButton("Stopped reply");
    expect(stopped.querySelector(".state-words")?.textContent).toBe("Stopped");
    expect(stopped.querySelector(".trouble")).toBeNull();
    expect(sessionButton("Failed reply").querySelector(".trouble")).not.toBeNull();
  });

  it("updates the mounted list through failure, visibility restore and reconnect", async () => {
    vi.useFakeTimers();
    let hidden = false;
    const visibility = vi.spyOn(document, "hidden", "get").mockImplementation(() => hidden);
    const channel = fakeChannel();
    try {
      const load = vi.mocked(sessionsApi.listRecentSessions);
      const preview = "Plan the release";
      const session = makeSession({ id: "conv-1", message_preview: preview, has_running_turn: true });
      const worker = makeSession({ id: "worker-1", origin: { kind: "delegation", parent_session_id: session.id }, has_running_turn: true });
      const entry = (changes: Partial<RecentSession>) => [conversationEntry({ ...session, ...changes }, [worker])];
      load.mockResolvedValue(entry({ latest_turn_state: "pending" }));

      component = mount(SessionIndex, {
        target: document.body,
        props: {
          channelFactory: () => channel,
          topics: [{ id: "research", name: "Research", description: "", slug: "research", created_at: "" }],
        },
      });
      await vi.runOnlyPendingTimersAsync();
      expect(sessionButton(preview).querySelector(".state-words")?.textContent).toBe("Running");
      expect(sessionButton(preview).textContent).not.toContain("Last response failed");
      filterByTopic("research");
      await vi.runOnlyPendingTimersAsync();
      const disclosure = buttonNamed("1 automated session · Running");
      expect(disclosure.getAttribute("aria-expanded")).toBe("true");
      flushSync(() => disclosure.click());
      expect(disclosure.getAttribute("aria-expanded")).toBe("false");

      const signal = { type: "session_updated", session_id: session.id } as const;
      const before = load.mock.calls.length;
      load.mockResolvedValue(entry({ latest_turn_state: "failed", has_running_turn: false }));
      channel.emit(signal);
      channel.emit(signal);
      await vi.runOnlyPendingTimersAsync();
      expect(load).toHaveBeenCalledTimes(before + 1);
      expect(load).toHaveBeenLastCalledWith("research", false);
      expect(sessionButton(preview).querySelector(".state-words")?.textContent).toBe("Last response failed");
      expect(buttonNamed("1 automated session · Running")).toBe(disclosure);
      expect(disclosure.getAttribute("aria-expanded")).toBe("false");

      hidden = true;
      document.dispatchEvent(new Event("visibilitychange"));
      load.mockResolvedValue(entry({ latest_turn_state: "completed", has_running_turn: false, topic_name: "Fieldwork" }));
      channel.emit({ type: "settings_changed" });
      await vi.runOnlyPendingTimersAsync();
      expect(load).toHaveBeenCalledTimes(before + 1);
      hidden = false;
      document.dispatchEvent(new Event("visibilitychange"));
      await vi.runOnlyPendingTimersAsync();
      expect(sessionButton(preview).querySelector(".topic-label")?.textContent).toBe("Fieldwork");
      expect(sessionButton(preview).querySelector(".state-words")).toBeNull();

      load.mockResolvedValue(entry({ latest_turn_state: "interrupted", has_running_turn: false }));
      channel.reconnect();
      await vi.runOnlyPendingTimersAsync();
      expect(sessionButton(preview).querySelector(".state-words")?.textContent).toBe("Interrupted");

      channel.emit(signal);
      unmount(component);
      component = undefined;
      expect(channel.closed).toBe(true);
      await vi.runOnlyPendingTimersAsync();
      expect(load).toHaveBeenCalledTimes(before + 3);
    } finally {
      visibility.mockRestore();
      vi.useRealTimers();
    }
  });

  it("lists every scope's sessions in the order the gateway gave, automated ones nested beneath their source", async () => {
    const worker = makeSession({
      id: "worker-1",
      topic_name: "Research",
      topic_id: "topic-research",
      agent_id: "builder",
      agent_display_name: "Builder",
      origin: { kind: "workflow_worker", run_id: "run-1" },
      message_preview: null,
      last_activity: "2026-09-15T09:00:00Z",
    });
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValueOnce([
      conversationEntry(
        makeSession({ id: "conv-dispatcher", topic_name: "Research", topic_id: "topic-research", message_preview: "Ship it" }),
        [worker],
      ),
      conversationEntry(makeSession({ id: "conv-general", message_preview: "Quiet chat" })),
    ]);
    const onSelectSession = vi.fn();

    component = mount(SessionIndex, {
      target: document.body,
      props: { topics: [{ id: "topic-research", name: "Research", description: "", slug: "research", created_at: "" }], onSelectSession },
    });
    await settle();

    expect(sessionsApi.listRecentSessions).toHaveBeenCalledWith(null, false);
    const previews = Array.from(document.querySelectorAll(".entries > li > button .preview")).map((el) => el.textContent?.trim());
    expect(previews).toEqual(["Ship it", "Quiet chat"]);
    expect(automatedSessions()).toBeNull();
    const disclosure = document.querySelector<HTMLButtonElement>(".group-summary")!;
    flushSync(() => disclosure.click());
    const nested = automatedSessions()!;
    expect(sessionButton("Ship it").closest("li")).toBe(nested.parentElement);
    const workerButton = sessionButton("Workflow worker", nested);
    expect(workerButton.textContent).toContain("Workflow worker · Builder");

    flushSync(() => workerButton.click());
    expect(onSelectSession).toHaveBeenCalledWith("worker-1");
  });

  it("tells two runs' workers apart by their run and names one with no agent of its own", async () => {
    const worker = (id: string, given: string, label: string | null) => makeSession({
      id, agent_id: "__workflow_ephemeral__", agent_display_name: "Workflow worker",
      origin: { kind: "workflow_worker", run_id: `run-${id}` }, message_preview: "Inspect the evidence.",
      has_running_turn: true, workflow_worker: { run_id: `run-${id}`, run_name: "survey", run_given: given, label },
    });
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([
      conversationEntry(makeSession(), [worker("a", "Bath", "Read the sources"), worker("b", "Wells", null)]),
      {
        source: { kind: "workflow_run", id: "run-c", label: "survey" },
        last_activity: "2026-09-15T08:00:00Z",
        automated: [worker("c", "York", null)],
      },
    ]);
    component = mount(SessionIndex, { target: document.body });
    await settle();
    for (const group of document.querySelectorAll<HTMLButtonElement>('.group-summary[aria-expanded="false"]')) flushSync(() => group.click());
    const [first, second, third] = [...document.querySelectorAll(".automated button")].map((row) => row.textContent);
    expect(first).toContain("Read the sources");
    expect(first).toContain("Part of survey: Bath");
    expect(second).toContain("Inspect the evidence.");
    expect(second).toContain("Part of survey: Wells");
    // Its group is the run's own, so the row need not say it again.
    expect(third).not.toContain("Part of");
    expect(document.body.textContent).toContain("Workflow worker");
    expect(document.body.textContent).not.toContain("__workflow_ephemeral__");
  });

  it("tells apart two runs of one workflow that no conversation started, by what each was given", async () => {
    const group = (id: string, given: string | null) => ({
      source: { kind: "workflow_run" as const, id, label: "survey", given },
      last_activity: "2026-09-15T08:00:00Z",
      automated: [makeSession({
        id: `worker-${id}`, origin: { kind: "workflow_worker", run_id: id }, message_preview: "Inspect the evidence.",
        workflow_worker: { run_id: id, run_name: "survey", run_given: given, label: null },
      })],
    });
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([group("run-a", "Bath"), group("run-b", "Wells"), group("run-c", null)]);
    component = mount(SessionIndex, { target: document.body });
    await settle();
    const heads = [...document.querySelectorAll(".entries > li > .row")].map((row) => row.textContent);
    expect(heads[0]).toContain("survey");
    expect(heads[0]).toContain("Bath");
    expect(heads[1]).toContain("Wells");
    expect(heads[0]).not.toBe(heads[1]);
    expect(heads[2]).toContain("survey");
  });

  it("names a worker's run where the conversation that started it is gone", async () => {
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([
      conversationEntry(makeSession({
        agent_id: "__workflow_ephemeral__", agent_display_name: "Workflow worker",
        origin: { kind: "workflow_worker", run_id: "run-a" },
        workflow_worker: { run_id: "run-a", run_name: "survey", run_given: "Bath", label: "Read the sources" },
      })),
      conversationEntry(makeSession({ id: "own", message_preview: "Plan the trip" })),
    ]);
    component = mount(SessionIndex, { target: document.body });
    await settle();
    const [worker, own] = [...document.querySelectorAll(".entries > li")].map((row) => row.textContent);
    expect(worker).toContain("Read the sources");
    expect(worker).toContain("Part of survey: Bath");
    expect(worker).toContain("Workflow worker");
    expect(own).not.toContain("Part of");
  });

  it("narrows to a topic with the filter and returns to all sessions", async () => {
    const general = conversationEntry(makeSession({ id: "a", message_preview: "General conversation" }));
    const ops = conversationEntry(makeSession({ id: "b", topic_id: "topic-ops", topic_name: "Ops", message_preview: "Ops conversation" }));
    vi.mocked(sessionsApi.listRecentSessions)
      .mockResolvedValueOnce([general, ops])
      .mockResolvedValueOnce([ops])
      .mockResolvedValueOnce([general, ops]);

    component = mount(SessionIndex, {
      target: document.body,
      props: { topics: [{ id: "topic-ops", name: "Ops", description: "", slug: "ops", created_at: "" }] },
    });
    await settle();
    expect(document.querySelectorAll(".entry")).toHaveLength(2);

    filterByTopic("topic-ops");
    await settle();
    expect(sessionsApi.listRecentSessions).toHaveBeenLastCalledWith("topic-ops", false);
    expect(document.querySelectorAll(".entry")).toHaveLength(1);
    expect(sessionButton("Ops conversation")).toBeDefined();
    expect(topicFilter().selectedOptions[0]?.text).toBe("Ops");

    filterByTopic("");
    await settle();
    expect(sessionsApi.listRecentSessions).toHaveBeenLastCalledWith(null, false);
    expect(document.querySelectorAll(".entry")).toHaveLength(2);
    expect(topicFilter().selectedOptions[0]?.text).toBe("All topics");
  });

  it("returns to every topic's sessions, and says why, when the topic it is filtered by is deleted elsewhere", async () => {
    const general = conversationEntry(makeSession({ id: "a", message_preview: "General conversation" }));
    vi.mocked(sessionsApi.listRecentSessions)
      .mockResolvedValueOnce([general])
      .mockResolvedValueOnce([])
      .mockResolvedValue([general]);
    const ops = { id: "topic-ops", name: "Ops", description: "", slug: "ops", created_at: "" };
    const index = createClassComponent({ component: SessionIndex, target: document.body, props: { topics: [ops] } });
    try {
      await settle();
      filterByTopic("topic-ops");
      await settle();
      expect(document.querySelectorAll(".entry")).toHaveLength(0);

      // Another client deletes the topic, and the list of topics is read again.
      index.$set({ topics: [] });
      await settle();
      expect(sessionsApi.listRecentSessions).toHaveBeenLastCalledWith(null, false);
      expect(topicFilter().selectedOptions[0]?.text).toBe("All topics");
      expect(sessionButton("General conversation")).toBeDefined();
      expect(document.querySelector('[role="status"]')?.textContent)
        .toBe("That topic was deleted. Showing sessions from all topics.");

      // The notice is about that change, and goes with the next choice.
      filterByTopic("");
      await settle();
      expect(document.querySelector('[role="status"]')).toBeNull();
    } finally {
      index.$destroy();
    }
  });

  it("distinguishes an empty topic from an empty index", async () => {
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([]);
    component = mount(SessionIndex, {
      target: document.body,
      props: { topics: [{ id: "ops", name: "Ops", description: "", slug: "ops", created_at: "" }] },
    });
    await settle();

    filterByTopic("ops");
    await settle();
    expect(sessionsApi.listRecentSessions).toHaveBeenLastCalledWith("ops", true);
    expect(document.querySelector('section[aria-label="Sessions"] p')?.textContent?.trim()).toBe("No sessions in this topic yet.");
  });

  it("announces loading and clears the status once sessions arrive", async () => {
    const response = Promise.withResolvers<RecentSessionsEntry[]>();
    vi.mocked(sessionsApi.listRecentSessions).mockReturnValue(response.promise);
    component = mount(SessionIndex, { target: document.body });
    flushSync();
    expect(document.querySelector('[role="status"]')?.textContent).toBe("Loading sessions…");

    response.resolve([conversationEntry(makeSession())]);
    await settle();
    expect(document.querySelector('[role="status"]')).toBeNull();
    expect(sessionButton("Plan the release")).toBeDefined();
  });

  it("offers the archive for an empty topic only when that topic has archived sessions", async () => {
    vi.mocked(sessionsApi.listRecentSessions).mockImplementation(async (topic, archived) =>
      topic === "ops" && archived ? [conversationEntry(makeSession({ archived_at: "2026-09-01T00:00:00Z" }))] : [],
    );
    component = mount(SessionIndex, {
      target: document.body,
      props: { topics: [{ id: "ops", name: "Ops", description: "", slug: "ops", created_at: "" }] },
    });
    await settle();
    expect(document.body.textContent).toContain("No sessions yet.");
    filterByTopic("ops");
    await settle();
    expect(document.body.textContent).toContain("All sessions in this topic are archived.");
    flushSync(() => buttonNamed("Show archived").click());
    await settle();
    expect(sessionButton("Plan the release")).toBeDefined();
  });

  it("shows the archived sessions on request and lets one be resumed from there", async () => {
    vi.mocked(sessionsApi.listRecentSessions)
      .mockResolvedValueOnce([])
      .mockResolvedValue([
        conversationEntry(makeSession({ id: "old", message_preview: "From last month", archived_at: "2026-09-01T00:00:00Z" })),
      ]);
    const onSelectSession = vi.fn();

    component = mount(SessionIndex, { target: document.body, props: { onSelectSession } });
    await settle();
    expect(document.querySelector("section p")?.textContent?.trim()).toContain("All sessions are archived.");

    flushSync(() => buttonNamed("Show archived").click());
    await settle();
    expect(sessionsApi.listRecentSessions).toHaveBeenLastCalledWith(null, true);
    expect(document.querySelector('section[aria-label="Archived sessions"] h2')?.textContent).toBe("Archived");
    expect(buttonNamed("Show current").getAttribute("aria-pressed")).toBe("true");
    const archived = sessionButton("From last month");
    expect(archived.closest("li")?.classList.contains("archived")).toBe(true);

    flushSync(() => archived.click());
    expect(onSelectSession).toHaveBeenCalledWith("old");
  });

  it("refreshes a schedule heading when only its instructions change", async () => {
    const channel = fakeChannel();
    const entry = scheduleEntry();
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValueOnce([entry]).mockResolvedValueOnce([
      { ...entry, source: { kind: "schedule", id: "sched-1", message: "New instructions" } },
    ]);
    component = mount(SessionIndex, { target: document.body, props: { channelFactory: () => channel } });
    await settle();
    channel.emit({ type: "schedules_changed" });
    await settle();
    expect(document.body.textContent).toContain("New instructions");
  });

  it("names a schedule by its instruction and toggles its runs rather than opening it as a session", async () => {
    const run = makeSession({ id: "run-session", origin: { kind: "schedule_run", schedule_id: "sched-1" }, message_preview: "Inbox summarised" });
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValueOnce([
      { source: { kind: "schedule", id: "sched-1", message: "Summarise the inbox" }, last_activity: run.last_activity, automated: [run] },
    ]);
    const onSelectSession = vi.fn();

    component = mount(SessionIndex, { target: document.body, props: { onSelectSession } });
    await settle();

    const source = sessionButton("Summarise the inbox");
    expect(automatedSessions()).toBeNull();
    flushSync(() => source.click());
    expect(onSelectSession).not.toHaveBeenCalled();
    expect(automatedSessions()?.textContent).toContain("Scheduled run");
  });
});

const BRIEF =
  "Check the nightly build at /home/ops/builds/nightly/artefacts/reports/summary and post the result to the team\nThen tidy up.";

function scheduleEntry(latest: Partial<RecentSession> = {}): RecentSessionsEntry {
  const automated = Array.from({ length: 11 }, (_, index) =>
    makeSession({
      id: `run-${index}`,
      origin: { kind: "schedule_run", schedule_id: "sched-1" },
      message_preview: `Run ${index}`,
      ...(index === 0 ? latest : {}),
    }),
  );
  return {
    source: { kind: "schedule", id: "sched-1", message: BRIEF },
    last_activity: "2026-10-05T09:00:00Z",
    automated,
  };
}

async function render(entries: RecentSessionsEntry[]): Promise<MountedComponent> {
  vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue(entries);
  const component = mount(SessionIndex, { target: document.body, props: {} });
  await tick();
  await Promise.resolve();
  flushSync();
  return component;
}

// The disclosure line with its whitespace collapsed, read whole so a wrong
// count or state cannot pass as a substring.
function summaryText(): string {
  return (document.querySelector(".group-summary")?.textContent ?? "").replace(/\s+/g, " ").trim();
}

function childRows(): number {
  return automatedSessions()?.querySelectorAll("li").length ?? 0;
}

function scheduleHeading(): HTMLButtonElement {
  const heading = document.querySelector<HTMLButtonElement>("button[title][aria-expanded]");
  expect(heading).not.toBeNull();
  return heading!;
}

describe("SessionIndex schedule groups", () => {
  let component: MountedComponent | undefined;

  beforeEach(() => {
    vi.mocked(sessionsApi.listRecentSessions).mockReset();
    localStorage.clear();
  });

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
  });

  it("opens while a run is active and lets the heading fold and reopen the runs", async () => {
    component = await render([scheduleEntry({ has_running_turn: true })]);

    expect(childRows()).toBe(11);
    expect(summaryText()).toBe("11 runs · Running");

    const heading = scheduleHeading();
    expect(heading.disabled).toBe(false);
    expect(heading.getAttribute("aria-expanded")).toBe("true");
    flushSync(() => heading.click());
    expect(childRows()).toBe(0);
    expect(heading.getAttribute("aria-expanded")).toBe("false");

    flushSync(() => heading.click());
    expect(childRows()).toBe(11);
    expect(heading.getAttribute("aria-expanded")).toBe("true");
  });

  it("summarises a schedule whose latest run waits on the person as waiting on them", async () => {
    component = await render([scheduleEntry({ has_running_turn: true, awaiting_approval: true })]);
    expect(summaryText()).toBe("11 runs · Waiting for your answer");
  });

  it("labels the group by the brief's first line cut at a word boundary, keeping the full brief as its title", async () => {
    component = await render([scheduleEntry()]);

    const heading = scheduleHeading();
    const label = heading.querySelector(".preview")?.textContent ?? "";
    expect(label).toBe("Check the nightly build at…");
    expect(heading.title).toBe(BRIEF);
  });

  it("reports a run with neither flag as ended, not completed", async () => {
    component = await render([scheduleEntry({ has_interrupted_turn: true, latest_turn_state: "interrupted" })]);
    expect(summaryText()).toBe("11 runs · Interrupted");
    unmount(component);
    document.body.replaceChildren();

    component = await render([scheduleEntry()]);
    expect(summaryText()).toMatch(/^11 runs · Last run ended \S.*$/);
    expect(summaryText()).not.toMatch(/complete|finished/i);
  });

  it("remembers each group's choice across visits", async () => {
    const conversation: RecentSessionsEntry = {
      source: { kind: "conversation", session: makeSession({ id: "conv-1" }) },
      last_activity: "2026-10-05T08:00:00Z",
      automated: [makeSession({ id: "run-100", origin: { kind: "delegation", parent_session_id: "conv-1" }, has_running_turn: true })],
    };
    component = await render([conversation]);
    expect(childRows()).toBe(1);
    flushSync(() => buttonNamed("1 automated session · Running").click());
    expect(childRows()).toBe(0);
    unmount(component);
    document.body.replaceChildren();

    component = await render([conversation]);
    expect(childRows()).toBe(0);
    unmount(component);
    document.body.replaceChildren();

    component = await render([scheduleEntry()]);
    expect(childRows()).toBe(0);
    scheduleHeading().click();
    flushSync();
    expect(childRows()).toBe(11);
    unmount(component);
    document.body.replaceChildren();

    component = await render([scheduleEntry()]);
    expect(childRows()).toBe(11);
  });
});

describe("SessionIndex message previews", () => {
  let component: MountedComponent | undefined;

  beforeEach(() => {
    vi.mocked(sessionsApi.listRecentSessions).mockReset();
    localStorage.clear();
  });
  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
  });

  it("renders the source message as plain text", async () => {
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValueOnce([
      conversationEntry(makeSession({ message_preview: "**Amber Cabinet** - **Size:** `120 × 60 cm`" })),
    ]);
    component = mount(SessionIndex, { target: document.body, props: { onSelectSession: vi.fn() } });
    await settle();
    expect(document.querySelector(".entries > li > button .preview")?.textContent).toBe("Amber Cabinet - Size: 120 × 60 cm");
  });

  it("uses the opening message to identify a session when the latest message differs", async () => {
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([
      conversationEntry(makeSession({ opening_message: "**Start the build**", message_preview: "Build completed" })),
    ]);
    component = mount(SessionIndex, { target: document.body });
    await settle();

    expect(document.querySelector(".entries > li > button .preview")?.textContent).toBe("Start the build");
  });

  it("renders a nested session's link label without its destination", async () => {
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValueOnce([
      conversationEntry(makeSession(), [makeSession({ id: "child", origin: { kind: "delegation", parent_session_id: "conv-1" }, message_preview: "[Open child](swage://session/child-id)" })]),
    ]);
    component = mount(SessionIndex, { target: document.body, props: { onSelectSession: vi.fn() } });
    await settle();
    flushSync(() => document.querySelector<HTMLButtonElement>(".group-summary")!.click());
    expect(automatedSessions()?.querySelector(".preview")?.textContent).toBe("Open child");
  });
});

describe("SessionIndex outcome history and empty schedules", () => {
  let component: MountedComponent | undefined;

  async function flushRender(): Promise<void> {
    await tick();
    await Promise.resolve();
    flushSync();
  }

  beforeEach(() => {
    vi.mocked(sessionsApi.listRecentSessions).mockReset();
    localStorage.clear();
  });

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
  });

  it("labels earlier interruptions as history rather than the latest run state", async () => {
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([{
      source: { kind: "schedule", id: "schedule", message: "Nightly" },
      last_activity: "2026-10-01T00:00:00Z",
      automated: [makeSession({ latest_turn_state: "completed", has_interrupted_turn: true })],
    }]);
    component = mount(SessionIndex, { target: document.body });
    await flushRender();
    expect(summaryText()).toBe("1 run · Completed · earlier run interrupted");
  });

  it("keeps an empty schedule disabled and collapsed even with a saved expansion", async () => {
    localStorage.setItem("swage:recent-session-groups", JSON.stringify({ "schedule:empty": true }));
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([{
      source: { kind: "schedule", id: "empty", message: "No runs yet" },
      last_activity: "2026-10-01T00:00:00Z", automated: [],
    }]);
    component = mount(SessionIndex, { target: document.body });
    await flushRender();
    const heading = sessionButton("No runs yet");
    expect(heading.disabled).toBe(true);
    expect(heading.getAttribute("aria-expanded")).toBe("false");
    heading.click();
    flushSync();
    expect(document.querySelector('.group-summary')).toBeNull();
    expect(automatedSessions()).toBeNull();
  });
});
