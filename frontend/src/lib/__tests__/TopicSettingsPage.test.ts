// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { mount, tick, unmount } from "svelte";
import { createClassComponent } from "svelte/legacy";
import { fromStore, writable } from "svelte/store";

import TopicSettingsPage from "../components/TopicSettingsPage.svelte";
import * as topicsApi from "../api/topics";
import * as surfacesApi from "../api/surfaces";
import type { SecuritySettingsResponse } from "../protocol/SecuritySettingsResponse";
import type { ServerEvent, Topic } from "../types";

// The gateway's signals, sent to every channel the page has open; undefined
// while it has none.
const signalHandlers = new Set<(event: ServerEvent) => void>();
let onSessionSignal: ((event: ServerEvent) => void) | undefined;
function listen(): void {
  onSessionSignal = signalHandlers.size
    ? (event) => [...signalHandlers].forEach((handler) => handler(event))
    : undefined;
}
vi.mock("../api/work-surface", () => ({
  openSharedWorkSurfaceChannel: () => {
    const own: ((event: ServerEvent) => void)[] = [];
    return {
      onSignal(handler: (event: ServerEvent) => void) { own.push(handler); signalHandlers.add(handler); listen(); },
      onReconnect() {},
      close() { own.forEach((handler) => signalHandlers.delete(handler)); listen(); },
    };
  },
}));

vi.mock("../api/topics", () => ({
  attachTopicWorkspace: vi.fn(),
  deleteTopic: vi.fn(),
  detachTopicWorkspace: vi.fn(),
  relinkTopicWorkspace: vi.fn(),
  listTopicSessions: vi.fn(),
  listTopicWorkspaces: vi.fn(),
  updateTopicWorkspaceTrust: vi.fn(),
  updateTopic: vi.fn(),
}));

vi.mock("../api/surfaces", () => ({
  addTopicDefaultSurface: vi.fn(),
  listLibrary: vi.fn(),
  listTopicDefaultSurfaces: vi.fn(),
  removeTopicDefaultSurface: vi.fn(),
}));

vi.mock("../api/settings", () => ({
  fetchTopicSecuritySettings: vi.fn(),
  saveTopicSecuritySettings: vi.fn(),
}));
import * as settingsApi from "../api/settings";

type MountedComponent = ReturnType<typeof mount>;

async function flushUi(): Promise<void> {
  for (let attempt = 0; attempt < 12; attempt += 1) {
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

function buttonNamed(name: string, within: ParentNode = document): HTMLButtonElement {
  const button = Array.from(within.querySelectorAll("button")).find(
    (candidate) => candidate.textContent?.trim() === name,
  );
  if (!button) throw new Error(`Button not found: ${name}`);
  return button;
}

function inputLabelled(label: string): HTMLInputElement {
  const control = Array.from(document.querySelectorAll("label")).find(
    (candidate) => candidate.textContent?.trim().replace(/\s+/g, " ") === label,
  )?.control;
  if (!(control instanceof HTMLInputElement)) throw new Error(`Input not found: ${label}`);
  return control;
}

function listItemNamed(name: string): HTMLLIElement {
  const item = Array.from(document.querySelectorAll("li")).find(
    (candidate) => candidate.querySelector("strong")?.textContent?.trim() === name,
  );
  if (!item) throw new Error(`List item not found: ${name}`);
  return item;
}

function overviewValue(term: string): string | undefined {
  return Array.from(document.querySelectorAll("dt"))
    .find((label) => label.textContent === term)
    ?.nextElementSibling?.textContent?.trim();
}

const folderLabel = "Folder Browse or enter the full path on the gateway machine.";
const writeAccessLabel = "Agents may change files in it";

const topic: Topic = {
  id: "topic-1",
  name: "Research",
  slug: "research",
  description: "Research topic",
  created_at: "2026-05-26T10:00:00Z",
};

describe("TopicSettingsPage", () => {
  let component: MountedComponent | undefined;

  beforeEach(() => {
    vi.resetAllMocks();
    vi.mocked(topicsApi.listTopicWorkspaces).mockResolvedValue([
      {
        id: "workspace-1",
        topic_id: "topic-1",
        label: "Source",
        path: "/work/source",
        canonical_path: "/work/source",
        is_missing: false,
        permissions: ["read", "write"],
        is_trusted: true,
        is_default: true,
        created_at: "2026-05-26T10:00:00Z",
      },
    ]);
    vi.mocked(topicsApi.listTopicSessions).mockResolvedValue([
      {
        id: "session-1",
        agent_id: "gateway",
        agent_display_name: "Swage default",
        created_at: "2026-05-26T10:00:00Z",
        last_activity: "2026-05-26T10:05:00Z",
        message_preview: "Review the release",
        has_interrupted_turn: false,
      },
    ]);
  });

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.innerHTML = "";
  });

  it("submits the topic name from the About form without replacing its description", async () => {
    const onTopicsChanged = vi.fn();
    vi.mocked(topicsApi.updateTopic).mockResolvedValue({ ...topic, name: "Field Research" });
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, onTopicsChanged } });
    await flushUi();
    const name = inputLabelled("Topic name");
    expect(name.value).toBe("Research");
    name.value = "Field Research";
    name.dispatchEvent(new Event("input", { bubbles: true }));
    await tick();
    buttonNamed("Save").click();
    await vi.waitFor(() => expect(onTopicsChanged).toHaveBeenCalledOnce());
    expect(topicsApi.updateTopic).toHaveBeenCalledWith("topic-1", { name: "Field Research" });
  });

  it("keeps both Overview drafts typed after the save began", async () => {
    let answer!: (saved: Topic) => void;
    vi.mocked(topicsApi.updateTopic).mockReturnValueOnce(new Promise((resolve) => { answer = resolve; }));
    component = mount(TopicSettingsPage, { target: document.body, props: { topic } });
    await flushUi();
    const name = inputLabelled("Topic name");
    const about = document.querySelector<HTMLTextAreaElement>("#topic-about")!;
    for (const input of [name, about]) {
      input.value = "First";
      input.dispatchEvent(new Event("input", { bubbles: true }));
    }
    await tick();
    buttonNamed("Save").click();
    await tick();
    for (const input of [name, about]) {
      input.value += " continued";
      input.dispatchEvent(new Event("input", { bubbles: true }));
    }
    answer({ ...topic, name: "First", description: "First" });
    await flushUi();
    expect(name.value).toBe("First continued");
    expect(about.value).toBe("First continued");
    expect(buttonNamed("Save").disabled).toBe(false);
  });

  it("keeps a name changed back to its original value through the topic reload", async () => {
    const selected = writable(topic);
    const live = fromStore(selected);
    const updated = { ...topic, name: "Submitted" };
    let answer!: (saved: Topic) => void;
    vi.mocked(topicsApi.updateTopic).mockReturnValueOnce(new Promise((resolve) => { answer = resolve; }));
    component = mount(TopicSettingsPage, { target: document.body, props: {
      get topic() { return live.current; }, onTopicsChanged: () => selected.set(updated),
    } });
    await flushUi();
    const name = inputLabelled("Topic name");
    name.value = updated.name;
    name.dispatchEvent(new Event("input", { bubbles: true }));
    await tick();
    buttonNamed("Save").click();
    name.value = topic.name;
    name.dispatchEvent(new Event("input", { bubbles: true }));
    answer(updated);
    await flushUi();
    expect(name.value).toBe(topic.name);
    expect(buttonNamed("Save").disabled).toBe(false);
  });

  it("says what deleting the topic does to its sessions' files, its schedules and its running work", async () => {
    component = mount(TopicSettingsPage, { target: document.body, props: { topic } });
    await flushUi();
    const group = Array.from(document.querySelectorAll("section"))
      .find((section) => section.querySelector("h2")?.textContent === "Delete this topic")!;
    const lead = group.querySelector(".settings-group-lead")!.textContent;
    expect(lead).toContain("stops running work and deletes its sessions, surfaces, schedules, and Swage-created session folders");
    expect(lead).toContain("Attached folders are kept.");
    buttonNamed("Delete topic…").click();
    await flushUi();
    expect(group.textContent).toContain("Library entries saved from this topic");
    expect(group.textContent).toContain("New copies will have empty modules");
  });

  it("deletes the topic the way its owner gives, then leaves for another place", async () => {
    const steps: string[] = [];
    const deleteTopic = vi.fn(async (_id: string) => { steps.push("deleted"); });
    const onTopicsChanged = vi.fn(() => { steps.push("topics read"); });
    const onNavigate = vi.fn((path: string) => { steps.push(path); });
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, deleteTopic, onTopicsChanged, onNavigate } });
    await flushUi();

    buttonNamed("Delete topic…").click();
    await tick();
    expect(deleteTopic).not.toHaveBeenCalled();
    buttonNamed("Delete Research").click();
    await flushUi();

    expect(deleteTopic).toHaveBeenCalledExactlyOnceWith("topic-1");
    // The gateway's own call is the owner's to make.
    expect(topicsApi.deleteTopic).not.toHaveBeenCalled();
    expect(steps).toEqual(["deleted", "topics read", "/settings/providers"]);
  });

  it("stays on the topic and says why where it could not be deleted", async () => {
    const deleteTopic = vi.fn(async (_id: string) => { throw new Error("a session in it is being written to"); });
    const onNavigate = vi.fn();
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, deleteTopic, onNavigate } });
    await flushUi();

    buttonNamed("Delete topic…").click();
    await tick();
    buttonNamed("Delete Research").click();
    await flushUi();

    expect(onNavigate).not.toHaveBeenCalled();
    expect(document.body.textContent).toContain("a session in it is being written to");
  });

  it("labels latest failures and interruptions in topic sessions and leaves recovery unmarked", async () => {
    vi.mocked(topicsApi.listTopicSessions).mockResolvedValue([
      { id: "failed", agent_id: "gateway", agent_display_name: "Swage default", created_at: "2026-10-01T00:00:00Z", last_activity: "2026-10-01T00:00:00Z", message_preview: "Failed reply", has_interrupted_turn: false, latest_turn_state: "failed" },
      { id: "interrupted", agent_id: "gateway", agent_display_name: "Swage default", created_at: "2026-10-01T00:00:00Z", last_activity: "2026-10-01T00:00:00Z", message_preview: "Interrupted reply", has_interrupted_turn: true, latest_turn_state: "interrupted" },
      { id: "recovered", agent_id: "gateway", agent_display_name: "Swage default", created_at: "2026-10-01T00:00:00Z", last_activity: "2026-10-01T00:00:00Z", message_preview: "Recovered reply", has_interrupted_turn: true, latest_turn_state: "completed" },
    ]);
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "sessions" } });
    await flushUi();
    for (const [preview, label, opposite] of [
      ["Failed reply", "Last response failed", "Interrupted"],
      ["Interrupted reply", "Interrupted", "Last response failed"],
    ]) {
      const row = listItemNamed(preview);
      const marker = Array.from(row.querySelectorAll("span")).find(
        (span) => span.textContent?.trim() === label,
      );
      expect(marker).toBeDefined();
      expect(marker?.closest('[aria-hidden="true"]')).toBeNull();
      expect(marker?.hasAttribute("aria-label")).toBe(false);
      expect(row.textContent).not.toContain(opposite);
    }
    const recovered = listItemNamed("Recovered reply");
    expect(recovered.textContent).not.toContain("Last response failed");
    expect(recovered.textContent).not.toContain("Interrupted");
  });

  it("tells the workers of two runs of one workflow apart in a topic's sessions", async () => {
    const worker = (id: string, given: string, label: string | null) => ({
      id, agent_id: "__workflow_ephemeral__", agent_display_name: "Workflow worker",
      created_at: "2026-10-01T00:00:00Z", last_activity: "2026-10-01T00:00:00Z",
      message_preview: "Inspect the evidence.", has_interrupted_turn: false, latest_turn_state: "completed" as const,
      workflow_worker: { run_id: `run-${id}`, run_name: "survey", run_given: given, label },
    });
    vi.mocked(topicsApi.listTopicSessions).mockResolvedValue([
      worker("a", "Bath", "Read the sources"), worker("b", "Wells", null),
    ]);
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "sessions" } });
    await flushUi();
    const [first, second] = [...document.querySelectorAll(".ruled-list > li.record")].map((row) => row.textContent ?? "");
    expect(first).toContain("Read the sources");
    expect(first).toContain("Part of survey: Bath");
    expect(second).toContain("Inspect the evidence.");
    expect(second).toContain("Part of survey: Wells");
  });

  it("says that a topic session was stopped without marking it as trouble", async () => {
    vi.mocked(topicsApi.listTopicSessions).mockResolvedValue([
      { id: "stopped", agent_id: "gateway", agent_display_name: "Swage default", created_at: "2026-10-01T00:00:00Z", last_activity: "2026-10-01T00:00:00Z", message_preview: "Stopped reply", has_interrupted_turn: false, latest_turn_state: "cancelled" },
    ]);
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "sessions" } });
    await flushUi();
    const row = listItemNamed("Stopped reply");
    const words = Array.from(row.querySelectorAll("span")).find((span) => span.textContent?.trim() === "Stopped");
    expect(words).toBeDefined();
    expect(words?.classList.contains("outcome")).toBe(false);
  });

  it("shows a plain-text preview of a formatted session reply", async () => {
    vi.mocked(topicsApi.listTopicSessions).mockResolvedValue([
      {
        id: "session-1",
        agent_id: "gateway",
        agent_display_name: "Swage default",
        created_at: "2026-05-26T10:00:00Z",
        last_activity: "2026-05-26T10:05:00Z",
        message_preview: "Review **the release** and [read the notes](https://example.com/notes).",
        has_interrupted_turn: false,
      },
    ]);
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "sessions" } });
    await flushUi();

    const preview = "Review the release and read the notes.";
    const row = listItemNamed(preview);
    expect(row.querySelector("strong")?.childElementCount).toBe(0);
    expect(row.querySelector("a")).toBeNull();
  });

  it("refreshes outcomes when opening and while viewing the Sessions tab", async () => {
    const tab = writable<import("../router").TopicSettingsTab>("overview");
    const currentTab = fromStore(tab);
    const props = { topic, get tab() { return currentTab.current; } };
    component = mount(TopicSettingsPage, { target: document.body, props });
    await flushUi();
    vi.mocked(topicsApi.listTopicSessions).mockResolvedValue([
      { id: "session-1", agent_id: "gateway", agent_display_name: "Swage default", created_at: "2026-10-01T00:00:00Z", last_activity: "2026-10-01T00:00:00Z", message_preview: "Review the release", has_interrupted_turn: false, latest_turn_state: "failed" },
    ]);
    tab.set("sessions");
    await flushUi();
    const row = listItemNamed("Review the release");
    expect(row.textContent).toContain("Last response failed");
    expect(topicsApi.listTopicSessions).toHaveBeenCalledTimes(2);

    vi.mocked(topicsApi.listTopicSessions).mockResolvedValue([
      { id: "session-1", agent_id: "gateway", agent_display_name: "Swage default", created_at: "2026-10-01T00:00:00Z", last_activity: "2026-10-01T00:00:00Z", message_preview: "Review the release", has_interrupted_turn: false, latest_turn_state: "completed" },
    ]);
    expect(onSessionSignal).toBeDefined();
    onSessionSignal?.({ type: "session_updated", session_id: "session-1" });
    await flushUi();
    expect(listItemNamed("Review the release")).toBe(row);
    expect(row.textContent).toContain("Review the release");
    expect(row.textContent).not.toContain("Last response failed");

    // Away from the sessions tab, a session's signal reads no sessions.
    tab.set("overview");
    await flushUi();
    const reads = vi.mocked(topicsApi.listTopicSessions).mock.calls.length;
    onSessionSignal?.({ type: "session_updated", session_id: "session-1" });
    await flushUi();
    expect(topicsApi.listTopicSessions).toHaveBeenCalledTimes(reads);
  });

  it("loads workspace attachments when a directly opened topic arrives after mount", async () => {
    const selected = writable<Topic | null>(null);
    const selectedTopic = fromStore(selected);
    component = mount(TopicSettingsPage, {
      target: document.body,
      props: { get topic() { return selectedTopic.current; }, tab: "workspaces" },
    });
    await flushUi();
    expect(topicsApi.listTopicWorkspaces).not.toHaveBeenCalled();
    selected.set(topic);
    await vi.waitFor(() => expect(topicsApi.listTopicWorkspaces).toHaveBeenCalledWith(topic.id));
    await vi.waitFor(() => expect(document.body.textContent).toContain("/work/source"));
  });

  it("waits for the workspace load before showing an empty list", async () => {
    let finish!: (value: Awaited<ReturnType<typeof topicsApi.listTopicWorkspaces>>) => void;
    vi.mocked(topicsApi.listTopicWorkspaces).mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "workspaces" } });
    await flushUi();
    expect(document.body.textContent).toContain("Loading topic settings…");
    expect(document.body.textContent).not.toContain("No folders attached.");
    finish([]);
    await flushUi();
    expect(document.body.textContent).toContain("No folders attached.");
  });

  it("hides the empty workspace message while an attachment reload is pending", async () => {
    const attached: Awaited<ReturnType<typeof topicsApi.attachTopicWorkspace>> = {
      id: "workspace-2", topic_id: topic.id, label: "New source", path: "/work/new",
      canonical_path: "/work/new", is_missing: false, permissions: ["read"],
      is_trusted: false, is_default: true, created_at: "2026-05-26T10:00:00Z",
    };
    let finish!: (value: Awaited<ReturnType<typeof topicsApi.listTopicWorkspaces>>) => void;
    vi.mocked(topicsApi.listTopicWorkspaces).mockResolvedValueOnce([])
      .mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
    vi.mocked(topicsApi.attachTopicWorkspace).mockResolvedValueOnce(attached);
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "workspaces" } });
    await flushUi();
    expect(document.body.textContent).toContain("No folders attached.");
    const path = inputLabelled(folderLabel);
    path.value = attached.path;
    path.dispatchEvent(new Event("input", { bubbles: true }));
    await tick();
    buttonNamed("Attach folder").click();
    await flushUi();
    expect(topicsApi.attachTopicWorkspace).toHaveBeenCalledOnce();
    expect(topicsApi.listTopicWorkspaces).toHaveBeenCalledTimes(2);
    expect(document.body.textContent).toContain("Loading topic settings…");
    expect(document.body.textContent).not.toContain("No folders attached.");
    finish([attached]);
    await flushUi();
    expect(listItemNamed(attached.label).textContent).toContain(attached.path);
    expect(document.body.textContent).not.toContain("No folders attached.");
  });

  it("retries a failed load and shows the current working folder", async () => {
    vi.mocked(topicsApi.listTopicWorkspaces).mockRejectedValueOnce(new Error("Workspace load failed"));
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "workspaces" } });
    await flushUi();
    expect(document.body.textContent).toContain("Workspace load failed");
    const retry = buttonNamed("Reload", document.querySelector('[role="alert"]')!);
    let finish!: (value: Awaited<ReturnType<typeof topicsApi.listTopicWorkspaces>>) => void;
    vi.mocked(topicsApi.listTopicWorkspaces).mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
    retry.click();
    await flushUi();
    expect(document.querySelector('[role="alert"]')).toBeNull();
    expect(document.body.textContent).toContain("Loading topic settings…");
    finish([{
      id: "workspace-1", topic_id: topic.id, label: "Moved source", path: "/work/moved",
      canonical_path: "/work/moved", is_missing: false, permissions: ["read"], is_trusted: true,
      is_default: true, created_at: "2026-05-26T10:00:00Z",
    }]);
    await flushUi();
    const row = listItemNamed("Moved source");
    expect(row.textContent).toContain("/work/moved");
    expect(row.textContent?.replace(/\s+/g, " ")).toContain(
      "Trusted · agents may only read · the working folder",
    );
    expect(document.body.textContent).not.toContain("/work/source");
    expect(topicsApi.listTopicSessions).toHaveBeenCalledTimes(2);
    expect(document.querySelector('[role="alert"]')).toBeNull();
  });

  it("retries a failed refresh after a successful load", async () => {
    vi.mocked(topicsApi.detachTopicWorkspace).mockResolvedValue();
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "workspaces" } });
    await flushUi();
    expect(document.body.textContent).toContain("/work/source");
    vi.mocked(topicsApi.listTopicWorkspaces).mockRejectedValueOnce(new Error("Refresh failed"));
    buttonNamed("Detach", listItemNamed("Source")).click();
    await flushUi();
    expect(topicsApi.listTopicWorkspaces).toHaveBeenCalledTimes(2);
    expect(document.body.textContent).toContain("Refresh failed");
    const retry = buttonNamed("Reload", document.querySelector('[role="alert"]')!);
    vi.mocked(topicsApi.listTopicWorkspaces).mockResolvedValueOnce([]);
    retry.click();
    await flushUi();
    expect(topicsApi.listTopicWorkspaces).toHaveBeenCalledTimes(3);
    expect(topicsApi.listTopicSessions).toHaveBeenCalledTimes(3);
    expect(document.body.textContent).toContain("No folders attached.");
    expect(document.body.textContent).not.toContain("/work/source");
    expect(document.querySelector('[role="alert"]')).toBeNull();
  });

  it("shows the topic's effective default model in its overview", async () => {
    component = mount(TopicSettingsPage, { target: document.body, props: {
      topic: { ...topic, effective_default_model: "local:topic-model" }, tab: "overview",
    } });
    await flushUi();
    expect(overviewValue("Model")).toBe("local:topic-model");
  });

  it("calls the topic's default model by the name its owner gave it, with its key a pointer away", async () => {
    component = mount(TopicSettingsPage, { target: document.body, props: {
      topic: { ...topic, effective_default_model: "local:topic-model" }, tab: "overview",
      modelNames: { "local:topic-model": "Homelab fast one" },
    } });
    await flushUi();
    expect(overviewValue("Model")).toBe("Homelab fast one");
    const value = [...document.querySelectorAll("dd")].find((entry) => entry.textContent === "Homelab fast one")!;
    expect(value.title).toBe("local:topic-model");
  });

  it("loads topic-scoped data for the overview", async () => {
    component = mount(TopicSettingsPage, {
      target: document.body,
      props: { topic, tab: "overview" },
    });
    await flushUi();

    expect(topicsApi.listTopicWorkspaces).toHaveBeenCalledWith("topic-1");
    expect(topicsApi.listTopicSessions).toHaveBeenCalledWith("topic-1");
    expect(document.querySelector("h1")?.textContent).toBe("Research");
    expect(overviewValue("Folders")).toBe("1");
    expect(overviewValue("Sessions")).toBe("1");
  });

  it("shows the topic's security checks with what stands relaxed and saves its own overrides", async () => {
    vi.mocked(settingsApi.fetchTopicSecuritySettings).mockResolvedValue({
      available_tools: ["shell", "file_write"],
      scope: { kind: "topic", topic_id: "topic-1" },
      effective: { waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false,  sandbox_enabled: false, sandbox_network: "open" as const, access_gate: "token", require_approval: ["shell", "file_write"] },
      overrides: {},
      relaxed: [
        { check: "sandbox", relaxed_by: { kind: "install" }, detail: "The per-turn sandbox is off." },
      ],
    });
    vi.mocked(settingsApi.saveTopicSecuritySettings).mockResolvedValue({
      available_tools: ["shell", "file_write"],
      scope: { kind: "topic", topic_id: "topic-1" },
      effective: { waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false,  sandbox_enabled: true, sandbox_network: "open" as const, access_gate: "token", require_approval: ["shell", "file_write"] },
      overrides: { sandbox_enabled: true },
      relaxed: [],
    });
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "security" } });
    await flushUi();

    expect(document.body.textContent).toContain("Sandbox — relaxed by the install");
    expect(document.body.textContent).toContain("The per-turn sandbox is off.");
    expect(document.body.textContent).toContain("shell, file_write");

    const sandbox = document.querySelector('select[aria-label="Sandbox for this topic"]') as HTMLSelectElement;
    sandbox.value = "on";
    sandbox.dispatchEvent(new Event("change", { bubbles: true }));
    document.querySelector("form")?.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await flushUi();

    expect(settingsApi.saveTopicSecuritySettings).toHaveBeenCalledWith("topic-1", {
      sandbox_enabled: true,
      require_approval: undefined,
    });
    expect(document.body.textContent).toContain("Every shipped check is in force for this topic.");
  });

  it("refreshes the topic’s tools and bundles without losing an approval edit", async () => {
    const reading: SecuritySettingsResponse = {
      available_tools: ["shell", "file_write"], scope: { kind: "topic" as const, topic_id: topic.id },
      effective: { waits_for_yes: [], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false,  sandbox_enabled: true, sandbox_network: "open" as const, access_gate: "token" as const,
        require_approval: [{ tool: "shell", timeout: 12, timeout_policy: "interrupt" as const }] },
      overrides: { require_approval: [{ tool: "shell", timeout: 12, timeout_policy: "interrupt" }] }, relaxed: [],
    };
    vi.mocked(settingsApi.fetchTopicSecuritySettings).mockResolvedValue(reading);
    const revision = writable(0);
    const live = fromStore(revision);
    component = mount(TopicSettingsPage, { target: document.body, props: {
      topic, tab: "security", get settingsRevision() { return live.current; },
    } });
    await flushUi();
    const timeout = document.querySelector<HTMLInputElement>('[aria-label="Timeout for shell"]')!;
    timeout.focus();
    timeout.value = "27";
    timeout.dispatchEvent(new Event("input", { bubbles: true }));
    const refreshed: SecuritySettingsResponse = { ...reading,
      overrides: { require_approval: [{ tool: "shell", timeout: 48, timeout_policy: "interrupt" }, "file_write"] },
      available_tools: ["shell", "plugin_tool", "review_bundle"] };
    vi.mocked(settingsApi.fetchTopicSecuritySettings).mockResolvedValue(refreshed);
    revision.set(1);
    await flushUi();
    const options = document.querySelectorAll<HTMLOptionElement>('[aria-label="Tool to require approval"] option');
    expect([...options].map(option => option.value)).toEqual(["", "plugin_tool", "review_bundle"]);
    expect(timeout.value).toBe("27");
    expect(document.activeElement).toBe(timeout);
    timeout.dispatchEvent(new Event("change", { bubbles: true }));
    vi.mocked(settingsApi.saveTopicSecuritySettings).mockResolvedValue(refreshed);
    document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await flushUi();
    expect(settingsApi.saveTopicSecuritySettings).toHaveBeenCalledWith(topic.id, {
      list_baseline: { require_approval: reading.overrides.require_approval },
      require_approval: [{ tool: "shell", timeout: 27, timeout_policy: "interrupt" }],
    });
  });

  it("edits a topic approval timeout while preserving policy, and removes a tool", async () => {
    const reading: SecuritySettingsResponse = {
      available_tools: ["shell", "file_write"], scope: { kind: "topic" as const, topic_id: topic.id },
      effective: { waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false,  sandbox_enabled: true, sandbox_network: "open" as const, access_gate: "token" as const,
        require_approval: [{ tool: "shell", timeout: 12, timeout_policy: "interrupt" as const }] },
      overrides: { require_approval: [{ tool: "shell", timeout: 12, timeout_policy: "interrupt" }] }, relaxed: [],
    };
    vi.mocked(settingsApi.fetchTopicSecuritySettings).mockResolvedValue(reading);
    vi.mocked(settingsApi.saveTopicSecuritySettings).mockImplementation(async (_id, overrides) => {
      Object.assign(reading.overrides, JSON.parse(JSON.stringify(overrides)));
      // An override left unset (absent or null) leaves the effective value.
      const set = Object.fromEntries(Object.entries(reading.overrides).filter(([, value]) => value != null));
      reading.effective = { ...reading.effective, ...set };
      return JSON.parse(JSON.stringify(reading));
    });
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "security" } });
    await flushUi();
    const mode = document.querySelector<HTMLSelectElement>('[aria-label="Approval prompts for this topic"]')!;
    mode.value = "own"; mode.dispatchEvent(new Event("change", { bubbles: true })); await flushUi();
    expect(document.querySelector('[aria-label="Timeout for shell"]')).not.toBeNull();
    const timeout = document.querySelector<HTMLInputElement>('[aria-label="Timeout for shell"]')!;
    timeout.value = "27"; timeout.dispatchEvent(new Event("change", { bubbles: true })); await flushUi();
    document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await flushUi();
    expect(settingsApi.saveTopicSecuritySettings).toHaveBeenLastCalledWith(topic.id, {
      list_baseline: { require_approval: [{ tool: "shell", timeout: 12, timeout_policy: "interrupt" }] },
      sandbox_enabled: undefined, require_approval: [{ tool: "shell", timeout: 27, timeout_policy: "interrupt" }],
    });
    const picker = document.querySelector<HTMLSelectElement>('[aria-label="Tool to require approval"]')!;
    picker.value = "file_write"; picker.dispatchEvent(new Event("change", { bubbles: true })); await flushUi();
    Array.from(document.querySelectorAll("button")).find(button => button.textContent?.trim() === "Add tool")!.click();
    await flushUi();
    document.querySelector<HTMLButtonElement>('[aria-label="Remove file_write approval"]')!.click(); await flushUi();
    document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await flushUi();
    expect(vi.mocked(settingsApi.saveTopicSecuritySettings).mock.calls.at(-1)![1]).toEqual({});
    unmount(component);
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "security" } });
    await flushUi();
    expect(document.querySelector<HTMLInputElement>('[aria-label="Timeout for shell"]')?.value).toBe("27");
    document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await flushUi();
    expect(vi.mocked(settingsApi.saveTopicSecuritySettings).mock.calls.at(-1)![1]).toEqual({});
  });

  it("renders topic workspaces without global settings controls", async () => {
    component = mount(TopicSettingsPage, {
      target: document.body,
      props: { topic, tab: "workspaces" },
    });
    await flushUi();

    expect(document.body.textContent).toContain("Source");
    expect(document.body.textContent).toContain("/work/source");
    expect(document.body.textContent).toContain("Attached folders are trusted by default");
    expect(document.body.textContent).toContain("Untrusting a folder blocks access to both until you trust it again");
    const row = listItemNamed("Source");
    expect(buttonNamed("Stop trusting", row).disabled).toBe(false);
    expect(buttonNamed("Detach", row).disabled).toBe(false);
    expect(document.body.textContent).not.toContain("Providers");
  });

  it("attaches a workspace from settings and reloads the displayed attachments", async () => {
    vi.mocked(topicsApi.attachTopicWorkspace).mockResolvedValue({
      id: "workspace-2", topic_id: "topic-1", label: "New source", path: "/work/new", canonical_path: "/work/new", is_missing: false, permissions: ["read"], is_trusted: true, is_default: false, created_at: "2026-05-26T10:00:00Z",
    });
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "workspaces" } });
    await flushUi();
    const path = inputLabelled(folderLabel);
    path.value = "/work/new";
    path.dispatchEvent(new Event("input", { bubbles: true }));
    await tick();
    buttonNamed("Attach folder").click();
    await flushUi();
    expect(topicsApi.attachTopicWorkspace).toHaveBeenCalledWith("topic-1", { path: "/work/new", label: undefined, permissions: ["read", "write"] });
    expect(topicsApi.listTopicWorkspaces).toHaveBeenCalledTimes(2);
  });

  it("attaches the first folder with the access chosen for it", async () => {
    vi.mocked(topicsApi.listTopicWorkspaces).mockResolvedValue([]);
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "workspaces" } });
    await flushUi();
    const path = inputLabelled(folderLabel);
    path.value = "/work/first";
    path.dispatchEvent(new Event("input", { bubbles: true }));
    const checkboxes = document.querySelectorAll<HTMLInputElement>('input[type="checkbox"]');
    expect(checkboxes).toHaveLength(1);
    const writeAccess = inputLabelled(writeAccessLabel);
    expect(writeAccess.checked).toBe(true);
    writeAccess.click();
    await tick();
    buttonNamed("Attach folder").click();
    await flushUi();
    expect(topicsApi.attachTopicWorkspace).toHaveBeenCalledWith("topic-1", {
      path: "/work/first", label: undefined, permissions: ["read"],
    });
  });

  it("does not attach while the workspace list is unknown, so an existing working folder is never displaced", async () => {
    vi.mocked(topicsApi.listTopicWorkspaces).mockRejectedValue(new Error("workspace list unavailable"));
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "workspaces" } });
    await flushUi();
    expect(document.body.textContent).toContain("workspace list unavailable");
    const path = inputLabelled(folderLabel);
    path.value = "/work/orphan";
    path.dispatchEvent(new Event("input", { bubbles: true }));
    await flushUi();
    const attach = buttonNamed("Attach folder");
    expect(attach.disabled).toBe(true);
    attach.form!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await flushUi();
    expect(topicsApi.attachTopicWorkspace).not.toHaveBeenCalled();
  });

  it("resets the access choice once a workspace is attached", async () => {
    vi.mocked(topicsApi.attachTopicWorkspace).mockResolvedValue({
      id: "workspace-2", topic_id: "topic-1", label: "Second", path: "/work/second", canonical_path: "/work/second", is_missing: false, permissions: ["read"], is_trusted: true, is_default: false, created_at: "2026-05-26T10:00:00Z",
    });
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "workspaces" } });
    await flushUi();
    const path = inputLabelled(folderLabel);
    path.value = "/work/second";
    path.dispatchEvent(new Event("input", { bubbles: true }));
    inputLabelled(writeAccessLabel).click();
    await tick();
    buttonNamed("Attach folder").click();
    await flushUi();
    expect(topicsApi.attachTopicWorkspace).toHaveBeenCalledWith("topic-1", expect.objectContaining({ permissions: ["read"] }));
    expect(inputLabelled(writeAccessLabel).checked).toBe(true);
  });

  it("revokes trust through the workspace mutation API and reloads", async () => {
    vi.mocked(topicsApi.updateTopicWorkspaceTrust).mockResolvedValue({
      id: "workspace-1", topic_id: "topic-1", label: "Source", path: "/work/source", canonical_path: "/work/source", is_missing: false, permissions: ["read", "write"], is_trusted: false, is_default: true, created_at: "2026-05-26T10:00:00Z",
    });
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "workspaces" } });
    await flushUi();
    buttonNamed("Stop trusting", listItemNamed("Source")).click();
    await flushUi();
    expect(topicsApi.updateTopicWorkspaceTrust).toHaveBeenCalledWith("topic-1", "workspace-1", { is_trusted: false });
    expect(topicsApi.listTopicWorkspaces).toHaveBeenCalledTimes(2);
  });

  it("detaches a workspace through the workspace mutation API and reloads", async () => {
    vi.mocked(topicsApi.detachTopicWorkspace).mockResolvedValue();
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "workspaces" } });
    await flushUi();
    buttonNamed("Detach", listItemNamed("Source")).click();
    await flushUi();
    expect(topicsApi.detachTopicWorkspace).toHaveBeenCalledWith("topic-1", "workspace-1");
    expect(topicsApi.listTopicWorkspaces).toHaveBeenCalledTimes(2);
  });

  it("relinks a missing folder without detaching its attachment, including on refusal", async () => {
    const missing = {
      id: "workspace-1", topic_id: "topic-1", label: "Source", path: "/work/source",
      canonical_path: "/work/source", is_missing: true, permissions: ["read", "write"],
      is_trusted: true, is_default: true, created_at: "2026-05-26T10:00:00Z",
    };
    const moved = { ...missing, path: "/work/moved", canonical_path: "/work/moved", is_missing: false };
    vi.mocked(topicsApi.listTopicWorkspaces).mockResolvedValueOnce([missing]).mockResolvedValueOnce([moved]);
    vi.mocked(topicsApi.relinkTopicWorkspace).mockRejectedValueOnce(new Error("folder does not exist"))
      .mockResolvedValueOnce(moved);
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "workspaces" } });
    await flushUi();
    const input = document.querySelector<HTMLInputElement>('input[aria-label="Replacement path for Source, last at /work/source"]')!;
    expect(buttonNamed("Browse folders…", listItemNamed("Source")).getAttribute("aria-label"))
      .toBe("Browse folders… Replacement path for Source, last at /work/source");
    input.value = "/work/absent";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await flushUi();
    const relink = buttonNamed("Use this path", listItemNamed("Source"));
    relink.click();
    await flushUi();
    expect(topicsApi.relinkTopicWorkspace).toHaveBeenCalledWith("topic-1", "workspace-1", "/work/absent");
    expect(document.body.textContent).toContain("folder does not exist");
    expect(topicsApi.detachTopicWorkspace).not.toHaveBeenCalled();
    expect(topicsApi.attachTopicWorkspace).not.toHaveBeenCalled();

    input.value = "/work/moved";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await flushUi();
    relink.click();
    await flushUi();
    expect(topicsApi.relinkTopicWorkspace).toHaveBeenCalledWith("topic-1", "workspace-1", "/work/moved");
    expect(topicsApi.listTopicWorkspaces).toHaveBeenCalledTimes(2);
    expect(listItemNamed("Source").textContent).toContain("/work/moved");
    expect(listItemNamed("Source").textContent).not.toContain("/work/source");
    expect(document.querySelector('[aria-label^="Replacement path for Source"]')).toBeNull();
    expect(relink.isConnected).toBe(false);
    expect(topicsApi.detachTopicWorkspace).not.toHaveBeenCalled();
  });

  it("says where a folder's path leads now and offers that place to accept", async () => {
    const replaced = {
      id: "workspace-1", topic_id: "topic-1", label: "Source", path: "/work/source",
      canonical_path: "/work/source", is_missing: true, leads_to: "/srv/elsewhere", permissions: ["read", "write"],
      is_trusted: true, is_default: true, created_at: "2026-05-26T10:00:00Z",
    };
    vi.mocked(topicsApi.listTopicWorkspaces).mockResolvedValue([replaced]);
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "workspaces" } });
    await flushUi();
    expect(listItemNamed("Source").textContent).toContain("This path now points to /srv/elsewhere, not the folder you attached");
    buttonNamed("Use this path", listItemNamed("Source")).click();
    await flushUi();
    expect(topicsApi.relinkTopicWorkspace).toHaveBeenCalledWith("topic-1", "workspace-1", "/srv/elsewhere");
  });

  it("offers the place a folder's notice names now, and leaves a typed one as it is", async () => {
    const leadingTo = (leads_to: string) => ["Source", "Notes"].map((label, index) => ({
      id: `workspace-${index}`, topic_id: "topic-1", label, path: `/work/${label}`,
      canonical_path: `/work/${label}`, is_missing: true, leads_to,
      permissions: index === 0 ? ["read"] : ["read", "write"],
      is_trusted: true, is_default: false, created_at: "2026-05-26T10:00:00Z",
    }));
    vi.mocked(topicsApi.listTopicWorkspaces).mockResolvedValueOnce(leadingTo("/srv/first"))
      .mockResolvedValue(leadingTo("/srv/second"));
    vi.mocked(topicsApi.updateTopicWorkspaceTrust).mockResolvedValue(leadingTo("/srv/second")[0]);
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "workspaces" } });
    await flushUi();
    const place = (label: string) => document.querySelector<HTMLInputElement>(
      `input[aria-label="Replacement path for ${label}, last at /work/${label}"]`)!;
    expect(place("Source").value).toBe("/srv/first");
    place("Notes").value = "/work/typed";
    place("Notes").dispatchEvent(new Event("input", { bubbles: true }));

    // Any change made on the page reads the folders again.
    buttonNamed("Stop trusting", listItemNamed("Source")).click();
    await flushUi();
    expect(listItemNamed("Source").textContent).toContain("This path now points to /srv/second");
    expect(place("Source").value).toBe("/srv/second");
    expect(place("Notes").value).toBe("/work/typed");
    expect(listItemNamed("Source").textContent).toContain("Files there stay read-only.");
    expect(listItemNamed("Notes").textContent).not.toContain("Files there stay read-only.");

    buttonNamed("Use this path", listItemNamed("Source")).click();
    await flushUi();
    expect(topicsApi.relinkTopicWorkspace).toHaveBeenCalledWith("topic-1", "workspace-0", "/srv/second");
    // Cleared to type another, it stays clear.
    place("Source").value = "";
    place("Source").dispatchEvent(new Event("input", { bubbles: true }));
    await flushUi();
    expect(place("Source").value).toBe("");
  });

  it("retries only a failed surface-library load from the shared alert", async () => {
    const entry = {
      id: "entry-retry", name: "Recovered plan", description: "Planning notes",
      tags: [], origin_topic_deleted: false, created_at: "2026-10-19T10:00:00Z", updated_at: "2026-10-19T10:00:00Z",
    };
    vi.mocked(surfacesApi.listLibrary).mockRejectedValueOnce(new Error("Library unavailable"))
      .mockResolvedValueOnce({ entries: [entry] });
    vi.mocked(surfacesApi.listTopicDefaultSurfaces).mockResolvedValue({ entries: [] });
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "surfaces" } });
    await flushUi();
    expect(topicsApi.listTopicWorkspaces).toHaveBeenCalledOnce();
    expect(surfacesApi.listLibrary).toHaveBeenCalledOnce();
    expect(document.querySelectorAll('[role="alert"]')).toHaveLength(1);
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("Library unavailable");
    buttonNamed("Reload", document.querySelector('[role="alert"]')!).click();
    await flushUi();
    expect(surfacesApi.listLibrary).toHaveBeenCalledTimes(2);
    expect(document.querySelector('ul[aria-label="Surface library"] > li')?.textContent).toContain(entry.name);
    expect(document.querySelector('[role="alert"]')).toBeNull();
    expect(topicsApi.listTopicWorkspaces).toHaveBeenCalledOnce();
  });

  it("distinguishes a library that is still loading from an empty one", async () => {
    let finish!: (value: Awaited<ReturnType<typeof surfacesApi.listLibrary>>) => void;
    vi.mocked(surfacesApi.listLibrary).mockReturnValue(new Promise((resolve) => { finish = resolve; }));
    vi.mocked(surfacesApi.listTopicDefaultSurfaces).mockResolvedValue({ entries: [] });
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "surfaces" } });
    await flushUi();

    const library = document.querySelector('ul[aria-label="Surface library"]');
    expect(library?.textContent?.trim()).toBe("Loading library…");
    finish({ entries: [] });
    await flushUi();

    expect(library?.textContent?.trim()).toBe(
      "The library is empty. Save a surface from a session and it appears here.",
    );
  });

  it("designates a library surface as a topic default and saves the topic's tags", async () => {
    const standup = {
      id: "entry-1",
      name: "Standup",
      description: "Daily standup notes — use at the start of a working day.",
      tags: ["standup"],
      origin_topic_deleted: false,
      created_at: "2026-09-15T10:00:00Z", updated_at: "2026-09-15T10:00:00Z",
    };
    vi.mocked(surfacesApi.listLibrary).mockResolvedValue({ entries: [standup] });
    vi.mocked(surfacesApi.listTopicDefaultSurfaces).mockResolvedValue({ entries: [] });
    vi.mocked(surfacesApi.addTopicDefaultSurface).mockResolvedValue({ entries: [standup] });
    vi.mocked(topicsApi.updateTopic).mockResolvedValue({ ...topic, tags: ["ops", "daily"] });

    component = mount(TopicSettingsPage, {
      target: document.body,
      props: { topic, tab: "surfaces" },
    });
    await flushUi();

    expect(document.body.textContent).toContain("No default surfaces.");
    const libraryRow = document.querySelector('ul[aria-label="Surface library"] > li');
    expect(libraryRow?.textContent).toContain("use at the start of a working day");
    buttonNamed("Open in every new session", libraryRow!).click();
    await flushUi();

    expect(surfacesApi.addTopicDefaultSurface).toHaveBeenCalledWith("topic-1", "entry-1");
    expect(document.querySelector('[aria-label="Default surfaces"]')?.textContent).toContain("Standup");
    const library = document.querySelector('ul[aria-label="Surface library"]');
    expect(library?.textContent?.trim()).toBe("All library surfaces already open in new sessions.");
    expect(library?.querySelector("button")).toBeNull();

    const tags = document.querySelector<HTMLInputElement>('input[aria-label="Topic tags"]');
    if (!tags) throw new Error("tags input missing");
    tags.value = "ops, daily";
    tags.dispatchEvent(new Event("input", { bubbles: true }));
    await flushUi();
    buttonNamed("Save tags").click();
    await flushUi();

    expect(topicsApi.updateTopic).toHaveBeenCalledWith("topic-1", { tags: ["ops", "daily"], tags_baseline: [] });
    expect(document.querySelector('[role="status"]')?.textContent).toBe("Saved.");
  });

  it("saves the tags the person added and took away, and keeps one added elsewhere since the field was filled", async () => {
    vi.mocked(surfacesApi.listLibrary).mockResolvedValue({ entries: [] });
    vi.mocked(surfacesApi.listTopicDefaultSurfaces).mockResolvedValue({ entries: [] });
    const tagged = { ...topic, tags: ["ops", "weekly"] };
    // An agent tags the topic after the page read it.
    vi.mocked(topicsApi.updateTopic).mockResolvedValue({ ...tagged, tags: ["ops", "from-an-agent", "daily"] });
    component = mount(TopicSettingsPage, { target: document.body, props: { topic: tagged, tab: "surfaces" } });
    await flushUi();
    const tags = document.querySelector<HTMLInputElement>('input[aria-label="Topic tags"]')!;
    expect(tags.value).toBe("ops, weekly");
    expect(buttonNamed("Save tags").disabled).toBe(true);
    // The person takes one tag off and adds another.
    tags.value = "ops, daily";
    tags.dispatchEvent(new Event("input", { bubbles: true }));
    await flushUi();
    buttonNamed("Save tags").click();
    await flushUi();
    expect(topicsApi.updateTopic).toHaveBeenCalledWith("topic-1", { tags: ["ops", "daily"], tags_baseline: ["ops", "weekly"] });
    expect(tags.value).toBe("ops, from-an-agent, daily");
    expect(buttonNamed("Save tags").disabled).toBe(true);
  });

  it("keeps the separator for the next tag when another window adds a tag", async () => {
    vi.mocked(surfacesApi.listLibrary).mockResolvedValue({ entries: [] });
    vi.mocked(surfacesApi.listTopicDefaultSurfaces).mockResolvedValue({ entries: [] });
    const current = writable({ ...topic, tags: ["ops"] });
    const showing = fromStore(current);
    component = mount(TopicSettingsPage, { target: document.body, props: {
      get topic() { return showing.current; }, tab: "surfaces",
    } });
    await flushUi();
    const tags = document.querySelector<HTMLInputElement>('input[aria-label="Topic tags"]')!;
    tags.value += ", ";
    tags.dispatchEvent(new Event("input", { bubbles: true }));
    current.set({ ...topic, tags: ["ops", "remote"] });
    await flushUi();
    expect(tags.value).toBe("ops, ");
    tags.value += "daily";
    tags.dispatchEvent(new Event("input", { bubbles: true }));
    await flushUi();
    vi.mocked(topicsApi.updateTopic).mockResolvedValue({ ...topic, tags: ["ops", "remote", "daily"] });
    buttonNamed("Save tags").click();
    await flushUi();
    expect(topicsApi.updateTopic).toHaveBeenCalledWith(topic.id, { tags: ["ops", "daily"], tags_baseline: ["ops"] });
  });

  it("keeps tags typed after Save tags is pressed", async () => {
    vi.mocked(surfacesApi.listLibrary).mockResolvedValue({ entries: [] });
    vi.mocked(surfacesApi.listTopicDefaultSurfaces).mockResolvedValue({ entries: [] });
    let answer!: (saved: Topic) => void;
    vi.mocked(topicsApi.updateTopic).mockReturnValue(new Promise((resolve) => { answer = resolve; }));
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "surfaces" } });
    await flushUi();
    const tags = document.querySelector<HTMLInputElement>('input[aria-label="Topic tags"]')!;
    tags.value = "ops";
    tags.dispatchEvent(new Event("input", { bubbles: true }));
    await flushUi();
    buttonNamed("Save tags").click();
    await flushUi();
    tags.value = "ops, daily";
    tags.dispatchEvent(new Event("input", { bubbles: true }));
    answer({ ...topic, tags: ["ops", "remote"] });
    await flushUi();
    expect(tags.value).toBe("ops, daily");
    expect(topicsApi.updateTopic).toHaveBeenCalledWith("topic-1", { tags: ["ops"], tags_baseline: [] });
    vi.mocked(topicsApi.updateTopic).mockResolvedValue({ ...topic, tags: ["ops", "remote", "daily"] });
    await flushUi();
    buttonNamed("Save tags").click();
    await flushUi();
    expect(topicsApi.updateTopic).toHaveBeenLastCalledWith("topic-1", { tags: ["ops", "daily"], tags_baseline: ["ops"] });
    expect(tags.value).toBe("ops, remote, daily");
  });

  it("shows a default surface, and a library surface, that anyone else adds while the tab is open", async () => {
    const entry = (id: string, name: string) => ({
      id, name, description: `${name} notes`, tags: [], origin_topic_deleted: false, created_at: "2026-09-15T10:00:00Z", updated_at: "2026-09-15T10:00:00Z",
    });
    const [standup, retro] = [entry("entry-1", "Standup"), entry("entry-2", "Retro")];
    vi.mocked(surfacesApi.listLibrary).mockResolvedValue({ entries: [standup] });
    vi.mocked(surfacesApi.listTopicDefaultSurfaces).mockResolvedValue({ entries: [] });
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "surfaces" } });
    await flushUi();
    const defaults = () => document.querySelector('[aria-label="Default surfaces"]')?.textContent ?? "";
    const library = () => document.querySelector('ul[aria-label="Surface library"]')?.textContent ?? "";
    expect(defaults()).toContain("No default surfaces.");
    const tags = document.querySelector<HTMLInputElement>('input[aria-label="Topic tags"]')!;
    tags.value = "half typed";
    tags.dispatchEvent(new Event("input", { bubbles: true }));

    // An agent makes Standup a default of the topic.
    vi.mocked(surfacesApi.listTopicDefaultSurfaces).mockResolvedValue({ entries: [standup] });
    onSessionSignal?.({ type: "settings_changed" });
    await vi.waitFor(() => expect(defaults()).toContain("Standup"));
    expect(library()).not.toContain("Standup");

    // And saves another surface to the library.
    vi.mocked(surfacesApi.listLibrary).mockResolvedValue({ entries: [standup, retro] });
    onSessionSignal?.({ type: "library_updated", entry_id: "entry-2" });
    await vi.waitFor(() => expect(library()).toContain("Retro"));
    // What the person was typing stays as typed.
    expect(tags.value).toBe("half typed");

    // A signal about something else reads nothing.
    const reads = vi.mocked(surfacesApi.listLibrary).mock.calls.length;
    onSessionSignal?.({ type: "session_updated", session_id: "session-1" });
    await flushUi();
    expect(surfacesApi.listLibrary).toHaveBeenCalledTimes(reads);
  });

  it("shows on the way back a default surface, and a library surface, added while another tab was showing", async () => {
    const entry = (id: string, name: string) => ({
      id, name, description: `${name} notes`, tags: [], origin_topic_deleted: false, created_at: "2026-09-15T10:00:00Z", updated_at: "2026-09-15T10:00:00Z",
    });
    const [standup, retro] = [entry("entry-1", "Standup"), entry("entry-2", "Retro")];
    vi.mocked(surfacesApi.listLibrary).mockResolvedValue({ entries: [standup] });
    vi.mocked(surfacesApi.listTopicDefaultSurfaces).mockResolvedValue({ entries: [] });
    const page = createClassComponent({ component: TopicSettingsPage, target: document.body, props: { topic, tab: "surfaces" } });
    try {
      await flushUi();
      const defaults = () => document.querySelector('[aria-label="Default surfaces"]')?.textContent ?? "";
      const library = () => document.querySelector('ul[aria-label="Surface library"]')?.textContent ?? "";
      expect(defaults()).toContain("No default surfaces.");
      const tags = document.querySelector<HTMLInputElement>('input[aria-label="Topic tags"]')!;
      tags.value = "half typed";
      tags.dispatchEvent(new Event("input", { bubbles: true }));

      // The person turns to the topic's folders, and an agent makes Standup
      // a default of the topic and saves Retro to the library.
      page.$set({ tab: "workspaces" });
      await flushUi();
      const reads = vi.mocked(surfacesApi.listLibrary).mock.calls.length;
      vi.mocked(surfacesApi.listTopicDefaultSurfaces).mockResolvedValue({ entries: [standup] });
      vi.mocked(surfacesApi.listLibrary).mockResolvedValue({ entries: [standup, retro] });
      onSessionSignal?.({ type: "settings_changed" });
      onSessionSignal?.({ type: "library_updated", entry_id: "entry-2" });
      await flushUi();
      // Nothing is read for a tab that is not showing.
      expect(surfacesApi.listLibrary).toHaveBeenCalledTimes(reads);

      page.$set({ tab: "surfaces" });
      await vi.waitFor(() => expect(defaults()).toContain("Standup"));
      expect(library()).toContain("Retro");
      expect(library()).not.toContain("Standup");
      // What the person was typing stays as typed.
      expect(document.querySelector<HTMLInputElement>('input[aria-label="Topic tags"]')!.value).toBe("half typed");
    } finally {
      page.$destroy();
    }
  });

  it("shows a default surface added while the tab's first read was on its way", async () => {
    const standup = {
      id: "entry-1", name: "Standup", description: "Standup notes", tags: [], origin_topic_deleted: false,
      created_at: "2026-09-15T10:00:00Z", updated_at: "2026-09-15T10:00:00Z",
    };
    vi.mocked(surfacesApi.listLibrary).mockResolvedValue({ entries: [standup] });
    let answer!: (value: Awaited<ReturnType<typeof surfacesApi.listTopicDefaultSurfaces>>) => void;
    vi.mocked(surfacesApi.listTopicDefaultSurfaces)
      .mockReturnValueOnce(new Promise((resolve) => { answer = resolve; }))
      .mockResolvedValue({ entries: [standup] });
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "surfaces" } });
    await flushUi();
    const defaults = () => document.querySelector('[aria-label="Default surfaces"]')?.textContent ?? "";

    // The gateway answers the first read, then an agent makes Standup a
    // default before that answer has arrived.
    onSessionSignal?.({ type: "settings_changed" });
    await flushUi();
    expect(surfacesApi.listTopicDefaultSurfaces).toHaveBeenCalledOnce();
    answer({ entries: [] });
    await vi.waitFor(() => expect(defaults()).toContain("Standup"));
    expect(surfacesApi.listTopicDefaultSurfaces).toHaveBeenCalledTimes(2);
  });

  it("withdraws empty library and defaults notices after a refresh fails", async () => {
    vi.mocked(surfacesApi.listLibrary).mockResolvedValue({ entries: [] });
    vi.mocked(surfacesApi.listTopicDefaultSurfaces).mockResolvedValue({ entries: [] });
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "surfaces" } });
    await flushUi();
    expect(document.body.textContent).toContain("The library is empty.");
    vi.mocked(surfacesApi.listLibrary).mockRejectedValueOnce(new Error("Library unavailable"));
    onSessionSignal?.({ type: "library_updated", entry_id: "entry-1" });
    await vi.waitFor(() => expect(document.body.textContent).toContain("Library unavailable"));
    expect(document.body.textContent).not.toContain("The library is empty.");
    expect(document.body.textContent).not.toContain("start with no surfaces");
    onSessionSignal?.({ type: "settings_changed" });
    await vi.waitFor(() => expect(document.body.textContent).toContain("The library is empty."));
    expect(document.body.textContent).not.toContain("Library unavailable");
  });

  it("tries the tab's first read again at the gateway's next signal when it failed", async () => {
    vi.mocked(surfacesApi.listLibrary).mockRejectedValueOnce(new Error("Library unavailable"))
      .mockResolvedValue({ entries: [] });
    vi.mocked(surfacesApi.listTopicDefaultSurfaces).mockResolvedValue({ entries: [] });
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "surfaces" } });
    await flushUi();
    expect(document.body.textContent).toContain("Library unavailable");
    // The tags field takes typing while the lists are unread.
    const tags = document.querySelector<HTMLInputElement>('input[aria-label="Topic tags"]')!;
    tags.value = "half typed";
    tags.dispatchEvent(new Event("input", { bubbles: true }));

    onSessionSignal?.({ type: "library_updated", entry_id: "entry-1" });
    await vi.waitFor(() => expect(document.body.textContent).toContain("No default surfaces."));
    expect(document.body.textContent).not.toContain("Library unavailable");
    expect(tags.value).toBe("half typed");
  });

  it("drops whole a first read of the tab that a later visit's read has overtaken", async () => {
    const standup = {
      id: "entry-1", name: "Standup", description: "Standup notes", tags: [], origin_topic_deleted: false,
      created_at: "2026-09-15T10:00:00Z", updated_at: "2026-09-15T10:00:00Z",
    };
    // The first visit's read of the library is slow, and fails in the end.
    let fail!: (reason: Error) => void;
    vi.mocked(surfacesApi.listLibrary)
      .mockReturnValueOnce(new Promise((_, reject) => { fail = reject; }))
      .mockResolvedValue({ entries: [standup] });
    vi.mocked(surfacesApi.listTopicDefaultSurfaces).mockResolvedValue({ entries: [standup] });
    const page = createClassComponent({ component: TopicSettingsPage, target: document.body, props: { topic, tab: "surfaces" } });
    try {
      await flushUi();
      page.$set({ tab: "workspaces" });
      await flushUi();
      // The person comes back before it has answered, and this visit's read does.
      page.$set({ tab: "surfaces" });
      const defaults = () => document.querySelector('[aria-label="Default surfaces"]')?.textContent ?? "";
      await vi.waitFor(() => expect(defaults()).toContain("Standup"));
      const tags = document.querySelector<HTMLInputElement>('input[aria-label="Topic tags"]')!;
      tags.value = "half typed";
      tags.dispatchEvent(new Event("input", { bubbles: true }));

      fail(new Error("Library unavailable"));
      await flushUi();
      expect(document.body.textContent).not.toContain("Library unavailable");
      expect(defaults()).toContain("Standup");
      expect(tags.value).toBe("half typed");
    } finally {
      page.$destroy();
    }
  });

  it("reads no folders for a page closed while its first read was on its way", async () => {
    let finish!: (value: Awaited<ReturnType<typeof topicsApi.listTopicWorkspaces>>) => void;
    vi.mocked(topicsApi.listTopicWorkspaces).mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "workspaces" } });
    await flushUi();
    // A change is signalled before the first read has answered, and the
    // page closes while the read it owes waits for that answer.
    onSessionSignal?.({ type: "settings_changed" });
    await flushUi();
    unmount(component);
    component = undefined;
    finish([]);
    await flushUi();
    expect(topicsApi.listTopicWorkspaces).toHaveBeenCalledOnce();
  });

  it("distinguishes same-name defaults and choices by save time and origin", async () => {
    const times = ["2026-10-01T10:00:00Z", "2026-10-02T10:00:00Z"];
    // Each was renamed later, on one day: only the day it was saved tells them apart.
    const entries = times.map((created_at, i) => ({ id: String(i), name: "Plan", description: "Plan", tags: [], created_at, updated_at: "2026-11-05T09:00:00Z", origin_topic_deleted: false }));
    vi.mocked(surfacesApi.listLibrary).mockResolvedValue({ entries });
    vi.mocked(surfacesApi.listTopicDefaultSurfaces).mockResolvedValue({ entries: [entries[0]] });
    component = mount(TopicSettingsPage, { target: document.body, props: { topic, tab: "surfaces" } });
    await flushUi();
    for (const [label, savedAt] of [["Default surfaces", times[0]], ["Surface library", times[1]]]) {
      const rows = document.querySelectorAll(`ul[aria-label="${label}"] > li`);
      expect(rows).toHaveLength(1);
      const timestamp = rows[0].querySelector("time");
      expect(timestamp?.dateTime, `${label} row save time`).toBe(savedAt);
      const displayedTime = new Intl.DateTimeFormat(undefined, {
        dateStyle: "medium", timeStyle: "short",
      }).format(new Date(savedAt));
      expect(timestamp?.textContent).toBe(displayedTime);
      expect(rows[0].querySelector("strong")?.textContent).toBe("Plan");
      expect(rows[0].textContent).toContain(`Saved ${displayedTime} from General`);
    }
  });

  it("explains a missing topic without claiming a rename broke the address", async () => {
    component = mount(TopicSettingsPage, { target: document.body, props: { topic: null, tab: "overview" } });
    await flushUi();
    expect(document.body.textContent).toContain("Topic not found");
    expect(document.body.textContent).toContain("This topic does not exist.");
    expect(document.body.textContent).not.toContain("renamed");
  });

});
