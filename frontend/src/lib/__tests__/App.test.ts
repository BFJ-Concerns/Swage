// @vitest-environment jsdom
/**
 * Whole-shell coverage for the ambient channel's control path.
 *
 * AppLayout can only be driven through the props it is handed, so a test that
 * mounts it directly cannot reach the decisions App.svelte owns: which surface
 * a selected conversation lands the user on, and whether moving to a surface
 * keeps or drops the conversation socket. Those live in App.svelte's own
 * handlers, so these tests mount App itself and exercise the real controls,
 * with the HTTP and WebSocket boundaries mocked.
 */
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import * as workSurface from "../api/work-surface";
import type { ServerEvent } from "../types";
import App from "../../App.svelte";
import { abandonThread, createBranch, createConversation, deleteConversation, getConversation, getThread, listBranches, listConversations } from "../api/conversations";
import { listEffectiveAgentDefinitions } from "../api/agent-definitions";
import { makeAgentDefinition } from "./fixtures/agent-definitions";
import { listRecentSessions } from "../api/sessions";
import { DISPLAY_PREFERENCES_KEY } from "../display-preferences";
import type { WorkflowBoard } from "../protocol/WorkflowBoard";
import type { TurnState } from "../protocol/TurnState";
import type { RecentSession } from "../protocol/RecentSession";
import type { RecentSessionsEntry } from "../protocol/RecentSessionsEntry";
import { deleteTopic, listTopics } from "../api/topics";
import { fetchSettings } from "../api/settings";
import { createMaterial } from "../api/materials";
import { ApiError } from "../api/error";
import * as surfacesApi from "../api/surfaces";
import * as operatorApi from "../api/operator";
import type { WebSocketClient } from "../api/websocket";
import { keepsBetweenVisits, openShelf, type Shelf } from "../kept-in-browser";
import { openPage } from "../open-pages";
import { writeDraftText } from "../stores/drafts";
import { accessStatus } from "../protocol/client";
import { lockManager } from "./fixtures/locks";
import { emptySettings } from "./fixtures/settings";
import { MockWebSocket, installMockWebSocket, latestWs } from "./fixtures/websocket";

vi.mock("../api/gateway-socket", () => import("./fixtures/gateway-socket"));
// These journeys count the requests the page makes; following the display
// choices the gateway holds is proven in gateway-display-preferences.test.ts.
vi.mock("../gateway-display-preferences", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../gateway-display-preferences")>()),
  followGatewayDisplayPreferences: () => () => {},
}));

const topic = {
  id: "topic-1",
  name: "Default",
  description: "",
  is_default: true,
  slug: "default",
  effective_default_model: "test-model",
  created_at: "2026-08-29T09:00:00Z",
};

const summaries = [
  {
    id: "conv-1",
    agent_id: "gateway",
    agent_display_name: "Swage default",
    created_at: "2026-08-29T10:00:00Z",
    last_activity: "2026-08-29T10:00:00Z",
    message_preview: "Release checklist review",
    has_interrupted_turn: false,
  },
  {
    id: "conv-2",
    agent_id: "gateway",
    agent_display_name: "Swage default",
    created_at: "2026-08-29T10:05:00Z",
    last_activity: "2026-08-29T10:05:00Z",
    message_preview: "Ledger migration",
    has_interrupted_turn: false,
  },
];

/** Whether a notice says that a message sent in a session out of view did not go. */
function saysNotSentElsewhere(): boolean {
  return Array.from(document.querySelectorAll(".toast"))
    .some((notice) => /^A message you sent in (another|the) session\b.* was not sent\b/.test(notice.textContent?.trim() ?? ""));
}

function indexEntry(
  summary: (typeof summaries)[number],
  overrides: Partial<RecentSession> = {},
): RecentSessionsEntry {
  return {
    source: { kind: "conversation", session: {
      ...summary,
      topic_id: topic.id,
      topic_name: topic.name,
      origin: { kind: "direct" },
      has_running_turn: false,
      awaiting_approval: false,
      ...overrides,
    } },
    automated: [],
    last_activity: summary.last_activity,
  };
}

function detail(id: string) {
  return {
    root_thread_id: "root-1",
    id,
    agent_id: "gateway",
    agent_display_name: "Swage default",
    topic_id: topic.id,
    created_at: "2026-08-29T10:00:00Z",
    last_activity: "2026-08-29T10:00:00Z",
    messages: [
      {
        role: "user" as const,
        content: `History of ${id}`,
        timestamp: "2026-08-29T10:00:01Z",
        turn_state: "completed" as const,
      },
    ],
  };
}

const wsClient = {
  connect: vi.fn(),
  send: vi.fn(),
  disconnect: vi.fn(),
  onEvent: vi.fn(),
  onStatusChange: vi.fn(),
  hasWaitingFrames: vi.fn(() => false),
  onWaitingOver: vi.fn(),
  onMissing: vi.fn(),
  takeBackMessages: vi.fn(),
} satisfies WebSocketClient;

// The shell's host-sandbox notice reads its own route; these tests count
// the reads their subject makes, so it answers from here.
vi.mock("../protocol/client", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../protocol/client")>()),
  // The gateway names nothing for this browser to keep writing under.
  accessStatus: vi.fn(async () => ({ gated: false, mode: "token", admitted: true })),
  hostSandbox: vi.fn(async () => ({ sandbox_enabled: true })),
  getSetup: vi.fn(async () => ({ waiting: false, offered_first: "workspace", in_force: "workspace" })),
  getPermissionPreset: vi.fn(async () => ({ status: "current", preset: "workspace", ask_before_changes: false })),
  selectWebActions: vi.fn(async () => ({ modules: {} })),
  listReplyControls: vi.fn(async () => ({ controls: [] })),
  listLoginRequests: vi.fn(async () => ({ requests: [] })),
}));
// Most journeys drive the page through the stand-in above. One about the
// connection itself puts the real client here, over the mock socket.
let socketClient: () => WebSocketClient = () => wsClient;
const realClients: WebSocketClient[] = [];
vi.mock("../api/websocket", () => ({
  createWebSocketClient: () => socketClient(),
}));

// What the browser kept from an earlier visit to the page: nothing, save
// in the journeys that say what it held.
vi.mock("../kept-in-browser", async (importOriginal) => ({
  ...await importOriginal<typeof import("../kept-in-browser")>(),
  openShelf: vi.fn(async () => null),
}));

vi.mock("../api/topics", () => ({
  listTopics: vi.fn(async () => [topic]),
  getTopic: vi.fn(async () => topic),
  createTopic: vi.fn(),
  updateTopic: vi.fn(),
  deleteTopic: vi.fn(),
  setTopicsBaseUrl: vi.fn(),
  listTopicWorkspaces: vi.fn(async () => []),
  listTopicSessions: vi.fn(async () => []),
}));

vi.mock("../api/conversations", () => ({
  stopConversationTurn: vi.fn(async () => {}),
  setBaseUrl: vi.fn(),
  listConversations: vi.fn(async () => summaries),
  getConversation: vi.fn(async (id: string) => detail(id)),
  createConversation: vi.fn(),
  deleteConversation: vi.fn(),
  listBranches: vi.fn(async () => []),
  createBranch: vi.fn(),
  getThread: vi.fn(),
  abandonThread: vi.fn(),
}));

vi.mock("../api/materials", () => ({
  archiveMaterial: vi.fn(),
  createMaterial: vi.fn(),
  listAttachedMaterials: vi.fn(async () => []),
}));

vi.mock("../api/sessions", () => ({
  listRecentSessions: vi.fn(),
}));

vi.mock("../api/settings", () => ({
  fetchSettings: vi.fn(),
  fetchSettingsChoices: vi.fn(async () => ({ catalogues: [] })),
}));

vi.mock("../api/agent-definitions", () => ({
  listEffectiveAgentDefinitions: vi.fn(async () => []),
}));

vi.mock("../api/surfaces", () => ({
  setBaseUrl: vi.fn(),
  listSurfaces: vi.fn(async () => ({ surfaces: [] })),
  listLibrary: vi.fn(async () => ({ entries: [] })),
  getSurface: vi.fn(),
  createSurface: vi.fn(),
  writeSurfaceModule: vi.fn(),
}));

type MountedComponent = ReturnType<typeof mount>;

const places = 'nav[aria-label="Places"]';
const sessionIndex = 'section[aria-label="Sessions"]';
const sessionRegion = 'main section[aria-label="Session"]';
const surfacesPane = 'aside[aria-label="Surfaces"]';
const composer = 'textarea[aria-label="Message"]';
const toolCalls = 'button[aria-label^="Tool calls."]';

function textControl<T extends HTMLButtonElement | HTMLAnchorElement>(
  selector: string,
  label: string,
): T | undefined {
  return Array.from(document.querySelectorAll<T>(selector)).find(
    (candidate) => candidate.textContent?.trim() === label,
  );
}

function button(label: string, scope?: string): HTMLButtonElement | undefined {
  return textControl<HTMLButtonElement>(scope ? `${scope} button` : "button", label);
}

function sessionRow(preview: string): HTMLButtonElement | undefined {
  return Array.from(document.querySelectorAll<HTMLButtonElement>(`${sessionIndex} li button`))
    .find((row) => Array.from(row.querySelectorAll("span")).some(
      (span) => span.textContent?.trim() === preview,
    ));
}

function selectSession(preview: string): void {
  const row = sessionRow(preview);
  expect(row, `Session index row for "${preview}"`).toBeDefined();
  row!.click();
}

function changeSelection(selector: HTMLSelectElement, value: string): void {
  selector.value = value;
  selector.dispatchEvent(new Event("change", { bubbles: true }));
}

describe("ambient channel control path", () => {
  let component: MountedComponent | undefined;

  async function mountAppOnConversation(): Promise<void> {
    window.history.replaceState({}, "", "/conversations/conv-1");
    component = mount(App, { target: document.body });
    await vi.waitFor(() => {
      expect(document.querySelector(places)).not.toBeNull();
      expect(document.body.textContent).toContain("History of conv-1");
    });
  }

  beforeEach(() => {
    vi.mocked(listTopics).mockReset().mockResolvedValue([topic]);
    vi.mocked(listRecentSessions).mockReset().mockResolvedValue(summaries.map((summary) => indexEntry(summary)));
    vi.mocked(fetchSettings).mockReset().mockResolvedValue({
      ...emptySettings(),
      models: { "test-model": { provider_id: "local", model_id: "test-model", aliases: [] } },
      default_model: "test-model",
    });
    window.localStorage.clear();
    window.localStorage.setItem(DISPLAY_PREFERENCES_KEY, JSON.stringify({ background_field: "off" }));
    vi.clearAllMocks();
    installMockWebSocket();
  });

  afterEach(() => {
    if (component) {
      unmount(component);
      component = undefined;
    }
    // Closing the tab ends the page's connections; unmounting it does not. One
    // left waiting to dial again would open a socket seconds later, in the
    // middle of another test.
    for (const client of realClients.splice(0)) client.disconnect();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    vi.useRealTimers();
    document.body.replaceChildren();
    window.history.replaceState({}, "", "/");
  });

  it("offers no model switched off in Settings in the composer's model menu", async () => {
    vi.mocked(fetchSettings).mockResolvedValue({
      models: { "test-model": {}, "switched-off": { offered: false }, "listed/model": { from_listing: true } },
      default_model: "test-model",
    } as unknown as Awaited<ReturnType<typeof fetchSettings>>);
    await mountAppOnConversation();
    await vi.waitFor(() => {
      const menu = document.querySelector<HTMLSelectElement>('select[aria-label="Model"]');
      expect(Array.from(menu?.options ?? [], (option) => option.value).filter(Boolean).sort()).toEqual(["listed/model", "test-model"]);
    });
  });

  function scopedModels(agent: string, id: string, selectable = true) {
    return [makeAgentDefinition(agent, "topic", {
      selectable, model_catalogue: { offered: { [id]: id }, switched_off: [], default_model: id },
    })];
  }

  function modelOptions() {
    return Array.from(document.querySelector<HTMLSelectElement>('select[aria-label="Model"]')?.options ?? [])
      .filter((option) => option.value).map((option) => option.value);
  }

  it("replaces the scoped models even when the global settings refresh fails", async () => {
    const signal = mockSessionSignal();
    const definitions = vi.mocked(listEffectiveAgentDefinitions);
    definitions.mockResolvedValueOnce(scopedModels("gateway", "withdrawn"));
    await mountAppOnConversation();
    await vi.waitFor(() => expect(modelOptions()).toEqual(["withdrawn"]));
    definitions.mockResolvedValueOnce(scopedModels("gateway", "replacement"));
    vi.mocked(fetchSettings).mockRejectedValueOnce(new Error("Settings unavailable"));
    signal({ type: "settings_changed" });
    await vi.waitFor(() => expect(modelOptions()).toEqual(["replacement"]));
  });

  it("refreshes a helper's inherited model with Settings and sends without a local override", async () => {
    const signal = mockSessionSignal();
    const helper = {
      ...detail("conv-1"),
      inherited_model: { key: "parent", name: "Parent model", effort_choices: { levels: [] } },
    };
    const read = vi.mocked(getConversation).mockResolvedValue(helper);
    onTestFinished(() => { read.mockImplementation(async (id) => detail(id)); });
    const empty = [makeAgentDefinition("gateway", "topic", {
      model_catalogue: { offered: {}, switched_off: ["parent"] },
    })];
    vi.mocked(listEffectiveAgentDefinitions).mockResolvedValueOnce(empty);
    await mountAppOnConversation();
    wsClient.onStatusChange.mock.lastCall![0]("connected");
    const draft = fillDraft("Continue here");
    const send = () => document.querySelector<HTMLButtonElement>(".action.send")!;
    expect(send().disabled).toBe(false);
    expect(document.querySelector('[aria-label="Model"]')?.textContent).toContain("Parent model");

    read.mockResolvedValueOnce({
      ...helper, inherited_model: { ...helper.inherited_model, unavailable_reason: "switched off in Settings" },
    });
    vi.mocked(listEffectiveAgentDefinitions).mockResolvedValueOnce(empty);
    signal({ type: "settings_changed" });
    await vi.waitFor(() => expect(send().disabled).toBe(true));
    expect(draft.value).toBe("Continue here");
    vi.mocked(listEffectiveAgentDefinitions).mockResolvedValueOnce(empty);
    signal({ type: "settings_changed" });
    await vi.waitFor(() => expect(send().disabled).toBe(false));
    flushSync(() => send().click());
    const frame = wsClient.send.mock.lastCall?.[0];
    expect(frame).toMatchObject({ type: "send_message", content: "Continue here" });
    expect(frame).not.toHaveProperty("selected_model_id");
  });

  it("clears stale scoped options after a failed read and lets the composer refresh them", async () => {
    const signal = mockSessionSignal();
    const definitions = vi.mocked(listEffectiveAgentDefinitions);
    definitions.mockResolvedValueOnce(scopedModels("gateway", "withdrawn"));
    await mountAppOnConversation();
    await vi.waitFor(() => expect(modelOptions()).toEqual(["withdrawn"]));
    definitions.mockRejectedValueOnce(new Error("Catalogue unavailable"));
    signal({ type: "settings_changed" });
    await vi.waitFor(() => expect(modelOptions()).toEqual([]));
    const refresh = [...document.querySelectorAll("button")].find((button) => button.textContent === "Refresh models")!;
    definitions.mockResolvedValueOnce(scopedModels("gateway", "replacement"));
    refresh.click();
    await vi.waitFor(() => expect(modelOptions()).toEqual(["replacement"]));
  });

  it("reloads scoped models when opening another conversation in the same scope", async () => {
    const definitions = vi.mocked(listEffectiveAgentDefinitions);
    definitions.mockResolvedValueOnce(scopedModels("gateway", "before-edit"));
    await mountAppOnConversation();
    await vi.waitFor(() => expect(modelOptions()).toEqual(["before-edit"]));
    definitions.mockResolvedValueOnce(scopedModels("gateway", "after-edit"));
    selectSession("Ledger migration");
    await vi.waitFor(() => expect(document.body.textContent).toContain("History of conv-2"));
    await vi.waitFor(() => expect(modelOptions()).toEqual(["after-edit"]));
  });

  it("keeps an edit in place when its model is unavailable", async () => {
    vi.mocked(listConversations).mockResolvedValueOnce([
      { ...summaries[0], selected_model_id: "withdrawn" }, summaries[1],
    ]);
    vi.mocked(getConversation).mockResolvedValue({
      ...detail("conv-1"), selected_model_id: "withdrawn", root_thread_id: "root",
      messages: [{ ...detail("conv-1").messages[0], id: "original" } as ReturnType<typeof detail>["messages"][number]],
    });
    vi.mocked(listEffectiveAgentDefinitions).mockResolvedValue(scopedModels("gateway", "replacement"));
    vi.mocked(createBranch).mockRejectedValue(new Error("Unexpected branch creation"));
    onTestFinished(() => {
      vi.mocked(createBranch).mockReset();
      vi.mocked(getConversation).mockImplementation(async (id) => detail(id));
      vi.mocked(listEffectiveAgentDefinitions).mockResolvedValue([]);
    });
    await mountAppOnConversation();
    await vi.waitFor(() => expect(modelOptions()).toEqual(["replacement"]));
    const button = (label: string) => [...document.querySelectorAll("button")].find((item) => item.textContent?.trim() === label)!;
    button("Edit message").click();
    await tick();
    const edit = document.querySelector<HTMLTextAreaElement>('[aria-label="Edit message"]')!;
    flushSync(() => {
      edit.value = "A revised request";
      edit.dispatchEvent(new Event("input", { bubbles: true }));
      button("Send edited message").click();
    });
    await vi.waitFor(() => expect(document.body.textContent).toContain("Choose another model in the composer, then send again."));
    expect(createBranch).not.toHaveBeenCalled();
    expect(edit.value).toBe("A revised request");
    const branch = {
      child_thread_id: "edit-branch",
      parent_thread_id: "root",
      branched_from_message_id: "original",
      state: "idle",
      created_at: "2026-12-10T12:00:00Z",
    };
    vi.mocked(createBranch).mockResolvedValueOnce(branch);
    vi.mocked(getThread).mockResolvedValueOnce({
      id: branch.child_thread_id, session_id: "conv-1", agent_id: "gateway", state: "idle", messages: [],
    });
    wsClient.onStatusChange.mock.lastCall![0]("connected");
    const picker = document.querySelector<HTMLSelectElement>('[aria-label="Model"]')!;
    flushSync(() => {
      picker.value = "replacement";
      picker.dispatchEvent(new Event("change", { bubbles: true }));
    });
    button("Send edited message").click();
    await vi.waitFor(() => expect(wsClient.send.mock.lastCall?.[0]).toMatchObject({
      type: "send_message", content: "A revised request", selected_model_id: "replacement",
      thread_id: branch.child_thread_id,
    }));
    expect(createBranch).toHaveBeenCalledOnce();

  });

  it.each(["__workflow_ephemeral__", "deleted-agent"])("offers the scoped model for an existing %s session", async (agent) => {
    vi.mocked(getConversation).mockResolvedValue({
      ...detail("conv-1"), agent_id: agent, selected_model_id: "scoped",
    });
    onTestFinished(() => { vi.mocked(getConversation).mockImplementation(async (id) => detail(id)); });
    vi.mocked(listConversations).mockResolvedValueOnce([
      { ...summaries[0], agent_id: agent, selected_model_id: "scoped" }, summaries[1],
    ]);
    vi.mocked(listEffectiveAgentDefinitions).mockResolvedValueOnce([
      ...scopedModels("gateway", "gateway-model"),
      ...scopedModels(agent, "scoped", false),
    ]);
    await mountAppOnConversation();
    await vi.waitFor(() => expect(modelOptions()).toEqual(["scoped"]));
    wsClient.onStatusChange.mock.lastCall![0]("connected");
    const draft = fillDraft("Continue on the scoped model");
    flushSync(() => draft.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
    expect(wsClient.send.mock.lastCall?.[0]).toMatchObject({
      type: "send_message", content: "Continue on the scoped model",
    });
  });

  it.each([true, false])("restores a refused send and unlocks model selection with a client id present = %s", async (withId) => {
    await mountAppOnConversation();
    wsClient.onStatusChange.mock.lastCall![0]("connected");
    const draft = fillDraft("Keep this draft");
    flushSync(() => draft.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
    const sent = wsClient.send.mock.calls.map(([frame]) => frame).find((frame) => frame.type === "send_message");
    expect(sent?.type).toBe("send_message");
    const receive = wsClient.onEvent.mock.lastCall![0];
    flushSync(() => receive({
      type: "message_refused",
      client_id: withId && sent?.type === "send_message" ? sent.client_id : null,
      code: "request_failed",
      message: "That model is no longer offered.",
    }));
    expect(draft.value).toBe("Keep this draft");
    expect(document.querySelector<HTMLSelectElement>('[aria-label="Model"]')?.disabled).toBe(false);
    expect(document.body.textContent).toContain("That model is no longer offered.");
    expect([...document.querySelectorAll('[aria-label="Your message"]')].some((row) => row.textContent?.includes("Keep this draft"))).toBe(false);
    const picker = document.querySelector<HTMLSelectElement>('[aria-label="Model"]')!;
    flushSync(() => {
      picker.value = "test-model";
      picker.dispatchEvent(new Event("change", { bubbles: true }));
    });
    flushSync(() => document.querySelector<HTMLButtonElement>(".action.send")!.click());
    expect(wsClient.send.mock.lastCall?.[0]).toMatchObject({
      type: "send_message", content: "Keep this draft", selected_model_id: "test-model",
    });
  });

  it("keeps the conversation socket when the user opens and closes the surfaces pane", async () => {
    await mountAppOnConversation();
    wsClient.connect.mockClear();
    vi.mocked(getConversation).mockClear();

    button("Surfaces", sessionRegion)!.click();
    await vi.waitFor(() => {
      expect(button("Surfaces", sessionRegion)?.getAttribute("aria-pressed")).toBe("true");
      expect(document.querySelector(surfacesPane)).not.toBeNull();
      expect(document.querySelector(sessionRegion)?.textContent).toContain("History of conv-1");
    });

    document.querySelector<HTMLButtonElement>(`${surfacesPane} button[aria-label="Hide surfaces"]`)!.click();
    await vi.waitFor(() => {
      expect(button("Surfaces", sessionRegion)?.getAttribute("aria-pressed")).toBe("false");
      expect(document.querySelector(surfacesPane)).toBeNull();
      expect(document.querySelector(sessionRegion)?.textContent).toContain("History of conv-1");
    });
    expect(window.location.pathname).toBe("/conversations/conv-1");
    expect(wsClient.disconnect).not.toHaveBeenCalled();
    expect(wsClient.connect).not.toHaveBeenCalled();
    expect(getConversation).not.toHaveBeenCalled();
  });

  it("refreshes the scoped conversation labels and outcomes on gateway updates", async () => {
    const listeners: Array<(event: ServerEvent) => void> = [];
    vi.spyOn(workSurface, "openSharedWorkSurfaceChannel").mockImplementation(() => ({
      onSignal: (handler) => { listeners.push(handler); },
      onReconnect: () => {},
      close: () => {},
    }));
    const initial = { ...summaries[0], opening_message: "Check the launch", latest_turn_state: "failed" as const };
    const list = vi.mocked(listRecentSessions);
    const scopedList = vi.mocked(listConversations);
    list.mockResolvedValue([indexEntry(initial)]);
    scopedList.mockResolvedValueOnce([initial]);

    await mountAppOnConversation();
    changeSelection(document.querySelector<HTMLSelectElement>('select[aria-label="Show sessions from"]')!, topic.id);
    await tick();
    await vi.waitFor(() => {
      const row = sessionRow("Check the launch");
      expect(row?.textContent).toContain("Last response failed");
      expect(row?.getAttribute("aria-current")).toBe("true");
      expect(document.querySelector(`${sessionRegion} h1`)?.textContent).toBe("Check the launch");
    });

    button("Surfaces", sessionRegion)!.click();
    await vi.waitFor(() => expect(document.querySelector(surfacesPane)).not.toBeNull());
    list.mockClear();
    const updated = { ...initial, opening_message: "Read the launch plan", latest_turn_state: "completed" as const };
    list.mockResolvedValue([indexEntry(updated)]);
    scopedList.mockResolvedValueOnce([updated]);
    for (const listener of listeners) listener({ type: "session_updated", session_id: summaries[0].id });
    await vi.waitFor(() => {
      const row = sessionRow("Read the launch plan");
      expect(row?.getAttribute("aria-current")).toBe("true");
      expect(row?.textContent).not.toContain("Last response failed");
      expect(sessionRow("Check the launch")).toBeUndefined();
      expect(document.querySelector(`${sessionRegion} h1`)?.textContent).toBe("Read the launch plan");
    });
    expect(list).toHaveBeenCalledExactlyOnceWith(topic.id, false);
    expect(scopedList).toHaveBeenLastCalledWith(topic.id);
    expect(document.querySelector(surfacesPane)).not.toBeNull();
  });

  it("keeps the selected conversation socket while Activity opens", async () => {
    vi.spyOn(operatorApi, "fetchOperatorOverview").mockRejectedValue(new Error("operator service unavailable"));
    await mountAppOnConversation();
    wsClient.connect.mockClear();
    wsClient.disconnect.mockClear();

    button("Activity", places)!.click();
    await vi.waitFor(() => {
      expect(button("Activity", places)?.getAttribute("aria-current")).toBe("page");
      expect(document.querySelector("main h1")?.textContent).toBe("Activity");
    });

    expect(wsClient.disconnect).not.toHaveBeenCalled();
    expect(wsClient.connect).not.toHaveBeenCalled();
  });

  it.each([true, false])("shows the recovered conversation after reconnecting in Activity (surfaces open: %s)", async (openSurfaces) => {
    vi.spyOn(operatorApi, "fetchOperatorOverview").mockRejectedValue(new Error("operator service unavailable"));
    await mountAppOnConversation();
    const setStatus = wsClient.onStatusChange.mock.lastCall![0];
    setStatus("connected");
    if (openSurfaces) button("Surfaces", sessionRegion)!.click();

    button("Activity", places)!.click();
    await vi.waitFor(() => {
      expect(button("Activity", places)?.getAttribute("aria-current")).toBe("page");
      expect(document.querySelector(sessionRegion)).toBeNull();
      expect(document.querySelector(surfacesPane)).toBeNull();
    });
    wsClient.connect.mockClear();
    vi.mocked(getConversation).mockClear();

    const recovered = detail("conv-1");
    recovered.messages[0].content = "History updated while Activity was open";
    vi.mocked(getConversation).mockResolvedValueOnce(recovered);
    setStatus("reconnecting");
    setStatus("connected");
    expect(getConversation).toHaveBeenCalledExactlyOnceWith("conv-1");

    button("Sessions", places)!.click();
    await vi.waitFor(() => {
      expect(button("Sessions", places)?.getAttribute("aria-current")).toBe("page");
      expect(document.querySelector(sessionRegion)?.textContent).toContain("History updated while Activity was open");
      expect(button("Surfaces", sessionRegion)?.getAttribute("aria-pressed")).toBe(String(openSurfaces));
      expect(Boolean(document.querySelector(surfacesPane))).toBe(openSurfaces);
    });
    expect(wsClient.connect).not.toHaveBeenCalled();
    expect(wsClient.disconnect).not.toHaveBeenCalled();
  });

  it("cycles sessions in place, leaving the surfaces pane open", async () => {
    await mountAppOnConversation();
    button("Surfaces", sessionRegion)!.click();
    await vi.waitFor(() => expect(document.querySelector(surfacesPane)).not.toBeNull());

    selectSession("Ledger migration");

    await vi.waitFor(() => {
      expect(document.querySelector(sessionRegion)?.textContent).toContain("History of conv-2");
      expect(sessionRow("Ledger migration")?.getAttribute("aria-current")).toBe("true");
    });
    expect(button("Surfaces", sessionRegion)?.getAttribute("aria-pressed")).toBe("true");
    expect(document.querySelector(surfacesPane)).not.toBeNull();
    expect(wsClient.connect).toHaveBeenLastCalledWith("conv-2");
  });

  describe("the library and a session that is gone", () => {
    const library = 'section[aria-label="Surface library"]';
    const saved = {
      id: "entry-1", name: "Standup", description: "Notes for the morning call", tags: [],
      created_at: "2026-08-29T10:00:00Z", updated_at: "2026-08-29T10:00:00Z", origin_topic_deleted: false,
    };
    const gone = new ApiError(404, "not_found", "Conversation missing");

    beforeEach(() => {
      vi.mocked(surfacesApi.listLibrary).mockResolvedValue({ entries: [saved] });
      onTestFinished(() => {
        vi.mocked(surfacesApi.listLibrary).mockResolvedValue({ entries: [] });
        vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id));
      });
    });

    async function mountAtLibrary(address: string): Promise<void> {
      window.history.replaceState({}, "", address);
      component = mount(App, { target: document.body });
      await vi.waitFor(() => expect(document.querySelector(`${library} .entry-name`)?.textContent).toBe("Standup"));
    }

    it("offers no session to add to where the one its address names is gone", async () => {
      vi.mocked(getConversation).mockImplementation(async (id: string) => {
        if (id === "conv-gone") throw gone;
        return detail(id);
      });

      await mountAtLibrary("/library?session=conv-gone");

      await vi.waitFor(() => expect(window.location.pathname + window.location.search).toBe("/library"));
      expect(document.querySelector(library)?.textContent).toContain("Open a session to add one of these to it.");
      expect(button("Add to session", library)).toBeUndefined();
      expect(button("Back to session", library)?.isConnected).toBe(true);
      expect(document.body.textContent).toContain("That session no longer exists. It may have been deleted.");
    });

    it("stops offering a session the gateway turns out not to have, once an entry is added to it", async () => {
      await mountAtLibrary("/library?session=conv-1");
      vi.mocked(surfacesApi.createSurface).mockRejectedValueOnce(gone);

      flushSync(() => button("Add to session", library)!.click());

      await vi.waitFor(() => expect(window.location.pathname + window.location.search).toBe("/library"));
      expect(surfacesApi.createSurface).toHaveBeenCalledExactlyOnceWith("conv-1", "Standup", "entry-1");
      expect(button("Add to session", library)).toBeUndefined();
      expect(document.body.textContent).toContain("That session no longer exists. It may have been deleted.");
    });

    it("stops offering a session at the library once the person's own deletion of it has gone through", async () => {
      await mountAppOnConversation();
      button("Surfaces", sessionRegion)!.click();
      await vi.waitFor(() => expect(document.querySelector(surfacesPane)).not.toBeNull());
      const deleting = Promise.withResolvers<Awaited<ReturnType<typeof deleteConversation>>>();
      vi.mocked(deleteConversation).mockReturnValueOnce(deleting.promise);
      flushSync(() => document.querySelector<HTMLButtonElement>('[aria-label="Session actions"]')!.click());
      flushSync(() => button("Delete session…")!.click());
      await vi.waitFor(() => expect(button("Delete session")!.disabled).toBe(false));
      flushSync(() => button("Delete session")!.click());
      // To the library, before the deletion has answered.
      flushSync(() => button("Library", surfacesPane)!.click());
      await vi.waitFor(() => expect(button("Add to session", library)?.isConnected).toBe(true));
      expect(window.location.pathname + window.location.search).toBe("/library?session=conv-1");
      wsClient.disconnect.mockClear();

      deleting.resolve({ stopped_work: false, folders_removed: [], folders_kept: [], changes_kept: [], schedules_deleted: [] });

      await vi.waitFor(() => expect(window.location.pathname + window.location.search).toBe("/library"));
      await vi.waitFor(() => expect(button("Add to session", library)).toBeUndefined());
      // Its connection is let go with it, as when it is deleted in view.
      expect(wsClient.disconnect).toHaveBeenCalled();
      // The person deleted it themselves: nothing tells them it is gone.
      expect(document.body.textContent).not.toContain("no longer exists");
      expect(document.body.textContent).not.toContain("The session you had open was deleted.");
    });

    function deleteElsewhere(id: string): void {
      vi.mocked(getConversation).mockImplementation(async (asked: string) => {
        if (asked === id) throw gone;
        return detail(asked);
      });
    }

    it("stops offering a session deleted elsewhere after the page was reloaded at its library", async () => {
      const signal = mockSessionSignal();
      // Nothing is open and nothing is kept for the session: only the
      // library's address names it.
      await mountAtLibrary("/library?session=conv-2");
      await vi.waitFor(() => expect(button("Add to session", library)?.isConnected).toBe(true));

      deleteElsewhere("conv-2");
      signal({ type: "session_updated", session_id: "conv-2" });

      await vi.waitFor(() => expect(window.location.pathname + window.location.search).toBe("/library"));
      expect(button("Add to session", library)).toBeUndefined();
      expect(document.body.textContent).toContain("That session no longer exists. It may have been deleted.");
    });

    it("shows the rescued draft when the library was opened from the active session", async () => {
      const signal = mockSessionSignal();
      await mountAppOnConversation();
      button("Surfaces", sessionRegion)!.click();
      await vi.waitFor(() => expect(document.querySelector(surfacesPane)).not.toBeNull());
      flushSync(() => button("Library", surfacesPane)!.click());
      await vi.waitFor(() => expect(button("Add to session", library)?.isConnected).toBe(true));
      writeDraftText("conv-1", "Half a thought");
      deleteElsewhere("conv-1");
      signal({ type: "session_updated", session_id: "conv-1" });
      await vi.waitFor(() => expect(button("Open new conversation")?.isConnected).toBe(true));
    });

    it("says where the words kept for a session went when it is deleted elsewhere with only its library in view", async () => {
      const signal = mockSessionSignal();
      await mountAtLibrary("/library?session=conv-2");
      writeDraftText("conv-2", "Half a thought");

      deleteElsewhere("conv-2");
      signal({ type: "session_updated", session_id: "conv-2" });

      await vi.waitFor(() => expect(window.location.pathname + window.location.search).toBe("/library"));
      // The library stays in view, so the draft the words moved to is not.
      expect(document.body.textContent).toContain(
        "A message kept for a deleted session was moved to a new conversation draft.",
      );
      expect(button("Open new conversation")?.isConnected).toBe(true);
    });

    it("goes to the session the library's address names from Sessions in the rail, on a page reloaded there", async () => {
      await mountAtLibrary("/library?session=conv-2");

      flushSync(() => button("Sessions", places)!.click());

      await vi.waitFor(() => expect(document.querySelector(sessionRegion)?.textContent).toContain("History of conv-2"));
      expect(window.location.pathname).toBe("/conversations/conv-2");
      expect(createConversation).not.toHaveBeenCalled();
    });
  });

  function fillDraft(text: string): HTMLTextAreaElement {
    const draft = document.querySelector<HTMLTextAreaElement>(composer)!;
    flushSync(() => {
      draft.value = text;
      draft.dispatchEvent(new Event("input", { bubbles: true }));
    });
    return draft;
  }

  async function sendDraft(): Promise<void> {
    await tick();
    fillDraft("First message");
    flushSync(() => button("Send", sessionRegion)!.click());
  }

  it.each(["completed", "processing"] as const)(
    "shows one reply when returning to a %s turn after reconnecting off-screen",
    async (turnState) => {
      const session = { ...detail("conv-1"), root_thread_id: "root-1" };
      const getDetail = vi.mocked(getConversation);
      getDetail.mockResolvedValueOnce(session);
      await mountAppOnConversation();
      const setStatus = wsClient.onStatusChange.mock.lastCall![0];
      const receive = wsClient.onEvent.mock.lastCall![0];
      setStatus("connected");
      await sendDraft();
      const clientId = wsClient.send.mock.lastCall![0].client_id;
      expect(clientId).toEqual(expect.any(String));
      receive({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: clientId });
      const reply = "The reply finished off-screen.";
      receive({ type: "token", content: reply });
      await tick();
      expect(document.querySelector('[aria-label="Assistant message"]')?.textContent).toContain(reply);

      selectSession("Ledger migration");
      await vi.waitFor(() => expect(document.body.textContent).toContain("History of conv-2"));

      const request = {
        id: "request-1", role: "user" as const, content: "First message", thread_id: "root-1",
        turn_id: "turn-1", client_id: clientId, timestamp: "2026-08-29T10:00:02Z",
      };
      getDetail.mockResolvedValueOnce({ ...session, messages: [{ ...request, turn_state: "processing" }] });
      setStatus("reconnecting");
      setStatus("connected");
      expect(getDetail).toHaveBeenLastCalledWith("conv-1");
      await tick();

      // The fresh selection read may hold an ending the socket missed.
      getDetail.mockResolvedValueOnce({
        ...session,
        messages: [
          ...session.messages,
          { ...request, turn_state: turnState },
          ...(turnState === "completed" ? [{
            id: "reply-1", role: "assistant" as const, content: reply, thread_id: "root-1",
            turn_id: "turn-1", turn_state: turnState, timestamp: "2026-08-29T10:00:03Z",
          }] : []),
        ],
      });
      selectSession("Release checklist review");
      await vi.waitFor(() => expect(window.location.pathname).toBe("/conversations/conv-1"));
      await tick();
      const replies = () => document.querySelectorAll('[aria-label="Assistant message"]');
      await vi.waitFor(() => expect(replies()).toHaveLength(1));
      expect(replies()[0].textContent).toContain(reply);
      expect(replies()[0].classList.contains("streaming")).toBe(turnState === "processing");
      expect(Boolean(button("Send", sessionRegion))).toBe(turnState === "completed");

      if (turnState === "completed") {
        receive({ type: "token", content: "A late token from the finished reply." });
        await tick();
        expect(replies()).toHaveLength(1);

        const toolStart = { type: "tool_start", call_id: "call-1", tool: "test_tool", arguments: {} } as const;
        receive(toolStart);
        await tick();
        expect(document.querySelector(toolCalls)).toBeNull();

        receive({
          type: "tool_end", call_id: "call-1", tool: "test_tool", result: "done",
          status: "success", duration_ms: 1, truncated: false,
        });
        await tick();
        expect(document.querySelector(toolCalls)).toBeNull();
        receive({ type: "turn_complete", turn_id: "turn-1" });

        await sendDraft();
        const nextClientId = wsClient.send.mock.lastCall![0].client_id;
        receive({ type: "turn_started", turn_id: "turn-2", thread_id: "root-1", client_id: nextClientId });
        receive({ ...toolStart, call_id: "call-2" });
        receive({ type: "token", content: "A reply to the next request." });
        await tick();
        expect(replies()).toHaveLength(2);
        expect(replies()[1].textContent).toContain("A reply to the next request.");
        expect(document.querySelector(toolCalls)).not.toBeNull();
      }
    },
  );

  it("settles a finished turn when the person retries a failed reconnect read", async () => {
    const session = { ...detail("conv-1"), root_thread_id: "root-1" };
    const read = vi.mocked(getConversation);
    read.mockResolvedValueOnce(session);
    await mountAppOnConversation();
    const setStatus = wsClient.onStatusChange.mock.lastCall![0];
    const receive = wsClient.onEvent.mock.lastCall![0];
    setStatus("connected");
    await sendDraft();
    const clientId = wsClient.send.mock.lastCall![0].client_id;
    receive({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: clientId });
    receive({ type: "token", content: "Partial reply" });

    read.mockRejectedValueOnce(new Error("gateway unavailable"));
    setStatus("reconnecting");
    setStatus("connected");
    const retry = () => button("Reload", sessionRegion);
    await vi.waitFor(() => expect(retry()).toBeDefined());
    expect(button("Stop", sessionRegion)).not.toBeUndefined();

    const turn = { thread_id: "root-1", turn_id: "turn-1", turn_state: "completed" as const };
    read.mockResolvedValueOnce({
      ...session,
      messages: [
        { ...turn, id: "request-1", client_id: clientId, role: "user", content: "First message", timestamp: "2026-08-29T10:00:02Z" },
        { ...turn, id: "reply-1", role: "assistant", content: "Complete reply", timestamp: "2026-08-29T10:00:03Z" },
      ],
    });
    retry()!.click();

    await vi.waitFor(() => expect(button("Stop", sessionRegion)).toBeUndefined());
    expect(retry()).toBeUndefined();
    const replies = document.querySelectorAll('[aria-label="Assistant message"]');
    expect(replies).toHaveLength(1);
    expect(replies[0].textContent).toContain("Complete reply");
    expect(button("Send", sessionRegion)).not.toBeUndefined();
  });

  describe("a message that waits for its connection, on the real socket client", () => {
    const conversationSockets = (id: string) =>
      MockWebSocket.instances.filter((socket) => socket.url.includes(`/api/conversations/${id}/ws`));
    const messagesSentTo = (id: string) => conversationSockets(id)
      .flatMap((socket) => socket.sentMessages.map((frame) => JSON.parse(frame)))
      .filter((frame) => frame.type === "send_message")
      .map((frame) => frame.content);
    const refuse = (socket: MockWebSocket) => {
      socket.simulateOpen();
      socket.simulateMessage({ type: "error", code: "already_connected", message: "Already owned" });
    };
    const leaveAndReturn = async () => {
      selectSession("Ledger migration");
      await vi.waitFor(() => expect(document.body.textContent).toContain("History of conv-2"));
      selectSession("Release checklist review");
      await vi.waitFor(() => expect(sessionRow("Release checklist review")?.getAttribute("aria-current")).toBe("true"));
    };

    beforeEach(async () => {
      const actual = await vi.importActual<typeof import("../api/websocket")>("../api/websocket");
      socketClient = () => {
        const client = actual.createWebSocketClient({ wsBaseUrl: "ws://fixture" });
        realClients.push(client);
        return client;
      };
    });
    afterEach(() => { socketClient = () => wsClient; });

    /** Refused twice running, the second a second after the first: the banner shows, with Reconnect. */
    async function mountUnderAnotherTabsHold(): Promise<void> {
      await mountAppOnConversation();
      refuse(conversationSockets("conv-1")[0]);
      await vi.waitFor(() => expect(conversationSockets("conv-1")).toHaveLength(2), { timeout: 3_000 });
      refuse(conversationSockets("conv-1")[1]);
      await vi.waitFor(() => expect(button("Reconnect")).toBeDefined());
    }

    it.each([
      ["pressing Reconnect", async () => flushSync(() => button("Reconnect")!.click())],
      ["opening another session and coming back", leaveAndReturn],
    ])("sends it once after %s under the other-tab banner", async (_, act) => {
      await mountUnderAnotherTabsHold();
      await sendDraft();
      // The gateway is still asking the holder, which has gone quiet.
      expect(conversationSockets("conv-1")).toHaveLength(3);

      await act();
      conversationSockets("conv-1").at(-1)!.simulateAttached();
      await tick();

      expect(messagesSentTo("conv-1")).toEqual(["First message"]);
      expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("");
      expect(document.body.textContent).not.toContain("The request failed");
      expect(document.body.textContent).not.toContain("Provider settings");
      expect(document.body.textContent).not.toContain("Swage has no record of it");
    });

    it("gives it back with the reason when Reconnect finds the other tab still there", async () => {
      await mountUnderAnotherTabsHold();
      await sendDraft();
      flushSync(() => button("Reconnect")!.click());

      refuse(conversationSockets("conv-1").at(-1)!);
      const dialled = conversationSockets("conv-1").length;
      await vi.waitFor(() => expect(conversationSockets("conv-1")).toHaveLength(dialled + 1), { timeout: 3_000 });
      refuse(conversationSockets("conv-1").at(-1)!);

      await vi.waitFor(() => expect(document.body.textContent)
        .toContain("Your message was not sent, because this conversation is open in another tab."));
      expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("First message");
      expect(messagesSentTo("conv-1")).toEqual([]);
      expect(document.body.textContent).not.toContain("The request failed");
    });

    it("gives back on Stop a message still waiting after the turn it was sent behind has ended", async () => {
      const signal = mockSessionSignal();
      const request = {
        id: "request-1", role: "user" as const, content: "History of conv-1", thread_id: "root-1",
        turn_id: "turn-1", timestamp: "2026-08-29T10:00:01Z",
      };
      const read = vi.mocked(getConversation).mockImplementation(async (id: string) => ({
        ...detail(id), messages: [{ ...request, turn_state: "processing" as const }],
      }));
      onTestFinished(() => { read.mockImplementation(async (id: string) => detail(id)); });
      await mountAppOnConversation();
      await tick();
      fillDraft("Follow up");
      flushSync(() => button("Queue", sessionRegion)!.click());
      await tick();
      read.mockImplementation(async (id: string) => ({
        ...detail(id), messages: [{ ...request, turn_state: "completed" as const }],
      }));
      signal();
      await vi.waitFor(() => expect(document.querySelector(composer)?.getAttribute("placeholder")).toContain("Write"));
      await vi.waitFor(() => expect(document.querySelector('[aria-label="Waiting message"]')?.textContent).toContain("not sent yet"));
      await vi.waitFor(() => expect(read.mock.results.length).toBeGreaterThan(1));
      await tick();

      expect(button("Stop", sessionRegion)).toBeDefined();
      flushSync(() => button("Stop", sessionRegion)!.click());
      await vi.waitFor(() => expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("Follow up"));
      expect(document.body.textContent).toContain("because you pressed Stop");
      expect(button("Stop", sessionRegion)).toBeUndefined();

      conversationSockets("conv-1").at(-1)!.simulateAttached();
      await tick();
      expect(messagesSentTo("conv-1")).toEqual([]);
    });

    it.each([
      ["comes back before the connection is made", true],
      ["stays away", false],
    ])("sends a message behind a turn already running once, when the person opens another session and %s", async (_, returns) => {
      // The reply is being written when the conversation is opened: the
      // page knows the turn from the record alone.
      vi.mocked(getConversation).mockImplementation(async (id: string) => id !== "conv-1" ? detail(id) : {
        ...detail(id),
        messages: [{
          id: "request-1", role: "user" as const, content: "History of conv-1", thread_id: "root-1",
          turn_id: "turn-1", timestamp: "2026-08-29T10:00:01Z", turn_state: "processing" as const,
        }],
      });
      onTestFinished(() => { vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id)); });
      await mountAppOnConversation();
      await tick();
      fillDraft("Follow up");
      flushSync(() => document.querySelector<HTMLTextAreaElement>(composer)!
        .dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
      await tick();
      expect(document.querySelector('[aria-label="Waiting message"]')?.textContent).toContain("Follow up");
      expect(messagesSentTo("conv-1")).toEqual([]);

      selectSession("Ledger migration");
      await vi.waitFor(() => expect(document.body.textContent).toContain("History of conv-2"));
      if (returns) {
        selectSession("Release checklist review");
        await vi.waitFor(() => expect(sessionRow("Release checklist review")?.getAttribute("aria-current")).toBe("true"));
      }
      // The one dial still stands, and is admitted now.
      expect(conversationSockets("conv-1")).toHaveLength(1);
      conversationSockets("conv-1")[0].simulateAttached();
      await tick();

      expect(messagesSentTo("conv-1")).toEqual(["Follow up"]);
      // The connection stays for the gateway's word on the message, which
      // may be a refusal, and goes once it has come to a person elsewhere.
      const socket = conversationSockets("conv-1")[0];
      expect(socket.readyState).toBe(MockWebSocket.OPEN);
      const sent = socket.sentMessages.map((frame) => JSON.parse(frame))
        .find((frame) => frame.type === "send_message");
      socket.simulateMessage({ type: "message_queued", session_id: "conv-1", queued: {
        id: "held-1", origin: "user", client_id: sent.client_id, content: "Follow up",
        thread_id: "root-1", queued_at: "2026-08-29T10:00:02Z",
      } });
      await tick();
      expect(socket.readyState).toBe(returns ? MockWebSocket.OPEN : MockWebSocket.CLOSED);
    });

    it("keeps the connection of a session left behind when the message sent there starts its turn", async () => {
      vi.mocked(getConversation).mockImplementation(async (id: string) => id !== "conv-1" ? detail(id) : {
        ...detail(id),
        messages: [{
          id: "request-1", role: "user" as const, content: "History of conv-1", thread_id: "root-1",
          turn_id: "turn-1", timestamp: "2026-08-29T10:00:01Z", turn_state: "processing" as const,
        }],
      });
      onTestFinished(() => { vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id)); });
      await mountAppOnConversation();
      await tick();
      fillDraft("Follow up");
      flushSync(() => document.querySelector<HTMLTextAreaElement>(composer)!
        .dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
      await tick();
      selectSession("Ledger migration");
      await vi.waitFor(() => expect(document.body.textContent).toContain("History of conv-2"));
      const socket = conversationSockets("conv-1")[0];
      socket.simulateAttached();
      await tick();
      const sent = socket.sentMessages.map((frame) => JSON.parse(frame))
        .find((frame) => frame.type === "send_message");

      // The turn that ran has ended, and the gateway starts one on the message.
      socket.simulateMessage({ type: "turn_started", turn_id: "turn-2", thread_id: "root-1", client_id: sent.client_id });
      await tick();
      // Its reply, and anything it asks, still has a connection to arrive on.
      expect(socket.readyState).toBe(MockWebSocket.OPEN);

      socket.simulateMessage({ type: "turn_complete", turn_id: "turn-2" });
      await tick();
      expect(socket.readyState).toBe(MockWebSocket.CLOSED);
    });
  });

  it("gives back a message another tab's hold kept from being sent, and calls no part of the session unread", async () => {
    await mountAppOnConversation();
    const setStatus = wsClient.onStatusChange.mock.lastCall![0];
    const receive = wsClient.onEvent.mock.lastCall![0];
    setStatus("reconnecting");
    await sendDraft();
    const sent = wsClient.send.mock.lastCall![0];
    const reason = "Your message was not sent, because this conversation is open in another tab.";

    const reads = vi.mocked(getConversation).mock.calls.length;

    receive({ type: "message_refused", client_id: sent.client_id, code: "not_connected", message: reason });
    setStatus("error", "This conversation is open in another tab.");
    await vi.waitFor(() => expect(document.body.textContent).toContain(reason));
    // A read for the ending of a turn would say so only once it came back.
    await new Promise((resolve) => setTimeout(resolve));

    // No turn began, so there is no record of one to read.
    expect(getConversation).toHaveBeenCalledTimes(reads);
    expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("First message");
    expect(document.body.textContent).not.toContain("Some of this session could not be read");
    expect(document.body.textContent).not.toContain("Provider settings");
  });

  it("gives a message a plugin refused back to the box, and says in the conversation why it was refused", async () => {
    const signal = mockSessionSignal();
    await mountAppOnConversation();
    const setStatus = wsClient.onStatusChange.mock.lastCall![0];
    const receive = wsClient.onEvent.mock.lastCall![0];
    setStatus("connected");
    await sendDraft();
    const clientId = wsClient.send.mock.lastCall![0].client_id;
    const diagnostic = "config error: a plugin hook vetoed the inbound message: message_inbound: not this one";
    // The conversation keeps an account of the refusal, and none of the message.
    const words = "Your message was refused before it reached the agent, and it was not kept in this conversation.";
    const account = {
      id: "account-1", position: 1, thread_id: "root-1", turn_id: "turn-1", role: "user" as const, origin: "platform" as const,
      content: words, parts: [{ type: "text" as const, text: words }],
      timestamp: "2026-08-29T10:00:02Z", turn_state: "failed" as const,
      failure_message: diagnostic, refused_because: "not this one",
    };
    vi.mocked(getConversation).mockImplementation(async (id: string) => id !== "conv-1" ? detail(id) : {
      ...detail(id), messages: [...detail(id).messages, account],
    });
    onTestFinished(() => { vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id)); });

    // In the order the gateway tells it: the account, the message given back, the turn's end.
    receive({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: clientId });
    receive({ type: "message_appended", session_id: "conv-1", message: account });
    receive({
      type: "message_refused", client_id: clientId, code: "request_failed",
      message: "A plugin refused your message, so it did not reach the agent. The conversation says why.",
    });
    receive({ type: "turn_failed", turn_id: "turn-1", code: "request_failed", message: diagnostic });
    signal();

    await vi.waitFor(() => expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("First message"));
    await vi.waitFor(() => expect(document.body.textContent).toContain("not kept in this conversation"));
    await new Promise((resolve) => setTimeout(resolve));
    flushSync();
    // The message is in the box, and nowhere in the conversation as one on its way.
    expect(document.querySelector('[aria-label="Waiting message"]')).toBeNull();
    expect(document.querySelectorAll('[aria-label="Your message"]')).toHaveLength(1);
    expect(document.body.textContent).toContain("A plugin refused your message");
    // The conversation gives the plugin's reason, and sends nobody to the providers.
    const notices = Array.from(document.querySelectorAll(".turn-error p"), (notice) => notice.textContent);
    expect(notices).toHaveLength(1);
    expect(notices[0]).toContain("not this one");
    expect(document.body.textContent).not.toContain("Request failed");
    expect(document.body.textContent).not.toContain("Provider settings");

    // Nothing was left unsent there for another session to speak of.
    selectSession("Ledger migration");
    await vi.waitFor(() => expect(document.body.textContent).toContain("History of conv-2"));
    expect(document.body.textContent).not.toContain("was not sent");
  });

  it.each(["connected", "error"] as const)("checks again after the first read fails with socket status %s", async (status) => {
    await mountAppOnConversation();
    const setStatus = wsClient.onStatusChange.mock.lastCall![0];
    const read = vi.mocked(getConversation);
    setStatus("connected");
    await sendDraft();
    const first = wsClient.send.mock.lastCall![0].client_id;
    const receive = wsClient.onEvent.mock.lastCall![0];
    receive({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: first });
    receive({ type: "token", content: "Working on it." });
    const draft = fillDraft("Queued before disconnect");
    flushSync(() => draft.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
    const clientId = wsClient.send.mock.lastCall![0].client_id;
    const original = { ...detail("conv-1").messages[0], client_id: first, turn_id: "turn-1" };
    read.mockRejectedValueOnce(new Error("Offline")).mockResolvedValueOnce({
      ...detail("conv-1"), messages: [original], arriving: [clientId],
    }).mockResolvedValue({ ...detail("conv-1"), messages: [original] });
    onTestFinished(() => { read.mockImplementation(async (id) => detail(id)); });
    setStatus("reconnecting");
    setStatus(status);
    const row = () => document.querySelector('[aria-label="Waiting message"]');
    await vi.waitFor(() => expect(row()?.textContent).toContain("checking delivery"));
    expect(button("Send again")).toBeUndefined();
    await vi.waitFor(() => expect(row()?.textContent).toContain("not sent"), { timeout: 6_000 });
    expect(row()?.textContent).toContain("Queued before disconnect");
    expect(button("Send again")).toBeDefined();
  }, 8_000);

  it.each(["socket announcement", "queue read", "transcript read", "delivery failure"])(
    "updates a waiting message from a %s while a reply is live",
    async (source) => {
      await mountAppOnConversation();
      const setStatus = wsClient.onStatusChange.mock.lastCall![0];
      const receive = wsClient.onEvent.mock.lastCall![0];
      setStatus("connected");
      await sendDraft();
      const first = wsClient.send.mock.lastCall![0].client_id;
      receive({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: first });
      receive({ type: "token", content: "Working on it." });
      await tick();

      const draft = document.querySelector<HTMLTextAreaElement>(composer)!;
      flushSync(() => {
        draft.value = "A follow-up";
        draft.dispatchEvent(new Event("input", { bubbles: true }));
      });
      flushSync(() => draft.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
      await tick();
      const followUp = wsClient.send.mock.lastCall![0];
      expect(followUp).toMatchObject({ type: "send_message", content: "A follow-up" });
      const waiting = () => document.querySelector('[aria-label="Waiting message"]');
      expect(waiting()?.textContent).toContain("A follow-up");
      expect(waiting()?.querySelector("header .margin-note")?.textContent).toBe("sending");

      if (source === "delivery failure") {
        // The page could not send it: it comes back to the composer with
        // the reason, and the reply being written is left alone.
        const message = "Your message was not sent, because this page could not connect to the gateway.";
        receive({ type: "message_refused", client_id: followUp.client_id, code: "not_connected", message });
        receive({ type: "token", content: " Still answering." });
        await tick();
        expect(waiting()).toBeNull();
        expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("A follow-up");
        expect(document.body.textContent).toContain(message);
        expect(document.querySelector('[aria-label="Assistant message"]')?.textContent).toContain("Still answering.");
        expect(document.body.textContent).not.toContain("Provider settings");
        return;
      }

      const queued = {
        id: "queued-1", client_id: followUp.client_id, thread_id: "root-1", origin: "user" as const,
        content: "A follow-up", queued_at: "2026-12-08T00:00:00Z",
      };
      if (source === "socket announcement") {
        receive({ type: "message_queued", session_id: "conv-1", queued });
      } else {
        const getDetail = vi.mocked(getConversation);
        getDetail.mockImplementation(async (id: string) => {
          const record = detail(id);
          if (id !== "conv-1") return record;
          return {
            ...record,
            root_thread_id: "root-1",
            ...(source === "queue read" ? { queued: [queued] } : {
              messages: [...record.messages, {
                id: "request-2", client_id: followUp.client_id, thread_id: "root-1",
                role: "user", origin: "user", content: "A follow-up", timestamp: "2026-12-08T00:00:00Z",
                turn_id: "turn-2", turn_state: "completed",
              }],
            }),
          };
        });
        onTestFinished(() => { getDetail.mockImplementation(async (id: string) => detail(id)); });
        selectSession("Ledger migration");
        await vi.waitFor(() => expect(document.body.textContent).toContain("History of conv-2"));
        selectSession("Release checklist review");
      }
      await vi.waitFor(() => {
        const confirmed = document.querySelectorAll(source === "transcript read"
          ? '[aria-label="Your message"]' : '[aria-label="Queued message"]');
        expect([...confirmed].map((row) => row.textContent)).toEqual(
          expect.arrayContaining([expect.stringContaining("A follow-up")]),
        );
        expect(waiting()).toBeNull();
      });
    },
  );

  it.each(["abandoned", "idle"] as const)(
    "opens and scrolls to a branch source when both threads have that message position (%s)",
    async branchState => {
      const main = detail("conv-1");
      const message = { ...main.messages[0]!, position: 12 };
      vi.mocked(getConversation).mockResolvedValue({
        ...main, root_thread_id: "root-1", messages: [message],
      });
      vi.mocked(listBranches).mockResolvedValue([{
        child_thread_id: "branch-1", parent_thread_id: "root-1",
        branched_from_message_id: "m-0", branched_from_preview: null,
        state: branchState, created_at: "2026-08-29T10:00:01Z",
      }]);
      const readBranch = vi.mocked(getThread);
      const branchRecord = {
        id: "branch-1", session_id: "conv-1", agent_id: "gateway", state: branchState,
        messages: [{ ...message, content: "Cited statement", thread_id: "branch-1" }],
      };
      readBranch.mockResolvedValueOnce(branchRecord);
      if (branchState === "abandoned") readBranch.mockResolvedValueOnce(branchRecord);
      onTestFinished(() => {
        vi.mocked(getConversation).mockImplementation(async id => detail(id));
        vi.mocked(listBranches).mockResolvedValue([]);
      });

      const scrolledTo: string[] = [];
      const restoreScroll = Object.getOwnPropertyDescriptor(Element.prototype, "scrollIntoView");
      Object.defineProperty(Element.prototype, "scrollIntoView", {
        configurable: true,
        value(this: Element) { scrolledTo.push(this.id); },
      });
      onTestFinished(() => {
        if (restoreScroll) Object.defineProperty(Element.prototype, "scrollIntoView", restoreScroll);
        else Reflect.deleteProperty(Element.prototype, "scrollIntoView");
      });

      window.history.replaceState({}, "", "/conversations/conv-1?branch=branch-1#branch-branch-1-message-12");
      component = mount(App, { target: document.body });
      await vi.waitFor(() => {
        expect(readBranch).toHaveBeenCalledWith("branch-1");
        expect(document.querySelector(".source-target")?.textContent).toContain("Cited statement");
        expect(scrolledTo).toContain("branch-branch-1-message-12");
      });
      expect(document.getElementById("message-12")).toBeNull();

      if (branchState === "idle") {
        vi.mocked(abandonThread).mockResolvedValueOnce({ ...branchRecord, state: "abandoned" });
        document.querySelector<HTMLButtonElement>('button[aria-label="Abandon branch"]')!.click();
        await vi.waitFor(() => expect(document.getElementById("message-12")?.textContent)
          .toContain("History of conv-1"));
        expect(abandonThread).toHaveBeenCalledWith("branch-1");
        expect(window.location.pathname + window.location.search + window.location.hash)
          .toBe("/conversations/conv-1?branch=main");
        expect(document.querySelector(".source-target")).toBeNull();
        return;
      }

      expect(document.body.textContent).toContain("This branch is closed to new messages.");

      const threads = document.querySelector<HTMLSelectElement>('select[aria-label="Active thread"]')!;
      function selectThread(threadId: string) {
        threads.value = threadId;
        threads.dispatchEvent(new Event("change", { bubbles: true }));
      }

      const historyLength = window.history.length;
      selectThread("");
      await vi.waitFor(() => expect(document.getElementById("message-12")?.textContent)
        .toContain("History of conv-1"));
      expect(window.location.pathname + window.location.search + window.location.hash)
        .toBe("/conversations/conv-1?branch=main");

      selectThread("branch-1");
      await vi.waitFor(() => expect(document.getElementById("branch-branch-1-message-12")?.textContent)
        .toContain("Cited statement"));
      expect(window.location.search).toBe("?branch=branch-1");
      expect(window.location.hash).toBe("");
      expect(document.querySelector(".source-target")).toBeNull();
      expect(window.history.length).toBe(historyLength);

      const currentSession = document.querySelector<HTMLButtonElement>(`${sessionIndex} button[aria-current="true"]`);
      expect(currentSession).not.toBeNull();
      // Choosing the session already open names no thread: the branch in
      // view stays, and the address goes on saying which it is.
      currentSession!.click();
      await new Promise((resolve) => setTimeout(resolve));
      expect(window.location.search).toBe("?branch=branch-1");
      expect(threads.value).toBe("branch-1");
      expect(document.getElementById("branch-branch-1-message-12")?.textContent).toContain("Cited statement");
      expect(document.getElementById("message-12")).toBeNull();
    },
  );

  it("shows a branch's reply once when returning after its ending was missed off-screen", async () => {
    const session = { ...detail("conv-1"), root_thread_id: "root-1" };
    const getDetail = vi.mocked(getConversation);
    const branchThread = vi.mocked(getThread);
    vi.mocked(listBranches).mockResolvedValue([{
      child_thread_id: "branch-1", parent_thread_id: "root-1", branched_from_message_id: "m-0",
      branched_from_preview: "History of conv-1", state: "idle", created_at: "2026-08-29T10:00:01Z",
    }]);
    getDetail.mockImplementation(async (id: string) => id === "conv-1" ? session : detail(id));
    onTestFinished(() => {
      getDetail.mockImplementation(async (id: string) => detail(id));
      vi.mocked(listBranches).mockResolvedValue([]);
      branchThread.mockReset();
    });
    await mountAppOnConversation();
    const setStatus = wsClient.onStatusChange.mock.lastCall![0];
    const receive = wsClient.onEvent.mock.lastCall![0];
    setStatus("connected");

    const history = { ...session.messages[0], thread_id: "branch-1" };
    branchThread.mockResolvedValue({ messages: [history] } as never);
    const threads = () => document.querySelector<HTMLSelectElement>('select[aria-label="Active thread"]')!;
    await vi.waitFor(() => expect(threads()).not.toBeNull());
    threads().value = "branch-1";
    threads().dispatchEvent(new Event("change", { bubbles: true }));
    await vi.waitFor(() => expect(branchThread).toHaveBeenCalledWith("branch-1"));
    await tick();

    await sendDraft();
    const clientId = wsClient.send.mock.lastCall![0].client_id;
    expect(wsClient.send.mock.lastCall![0].thread_id).toBe("branch-1");
    receive({ type: "turn_started", turn_id: "turn-1", thread_id: "branch-1", client_id: clientId });
    const reply = "The branch reply finished off-screen.";
    receive({ type: "token", content: reply });
    await tick();

    selectSession("Ledger migration");
    await vi.waitFor(() => expect(document.body.textContent).toContain("History of conv-2"));

    const request = {
      id: "request-1", role: "user" as const, content: "First message", thread_id: "branch-1",
      turn_id: "turn-1", client_id: clientId, timestamp: "2026-08-29T10:00:02Z",
    };
    branchThread.mockResolvedValue({ messages: [history, { ...request, turn_state: "processing" }] } as never);
    setStatus("reconnecting");
    setStatus("connected");
    await vi.waitFor(() => expect(branchThread).toHaveBeenCalledTimes(2));
    await tick();

    // The return reads the branch's record, which holds the ending the socket missed.
    branchThread.mockResolvedValue({
      messages: [
        history,
        { ...request, turn_state: "completed" },
        {
          id: "reply-1", role: "assistant" as const, content: reply, thread_id: "branch-1",
          turn_id: "turn-1", turn_state: "completed", timestamp: "2026-08-29T10:00:03Z",
        },
      ],
    } as never);
    selectSession("Release checklist review");
    await vi.waitFor(() => expect(window.location.pathname).toBe("/conversations/conv-1"));
    await vi.waitFor(() => expect(button("Send", sessionRegion)).not.toBeUndefined());

    receive({ type: "token", content: "A late token from the finished reply." });
    await vi.waitFor(() => expect(threads()).not.toBeNull());
    threads().value = "branch-1";
    threads().dispatchEvent(new Event("change", { bubbles: true }));
    const replies = () => document.querySelectorAll('[aria-label="Assistant message"]');
    await vi.waitFor(() => expect(replies()).toHaveLength(1));
    await tick();
    expect(replies()).toHaveLength(1);
    expect(replies()[0].textContent).toContain(reply);
    expect(replies()[0].classList.contains("streaming")).toBe(false);
    expect(button("Send", sessionRegion)).not.toBeUndefined();
  });

  it.each(["failed", "processing"] as const)(
    "checks waiting sends again after an empty branch returns %s on reconnect",
    async (firstRead) => {
      const branch = {
        child_thread_id: "empty-branch", parent_thread_id: "root-1", branched_from_message_id: "m-0",
        state: "idle", created_at: "2026-08-29T10:00:01Z",
      };
      const held = {
        id: "held", client_id: "other-send", content: "Already held by the gateway",
        origin: "user" as const, attachments: [], thread_id: branch.child_thread_id,
        queued_at: "2026-08-29T10:00:02Z",
      };
      const readBranch = vi.mocked(getThread);
      const empty = {
        id: branch.child_thread_id, session_id: "conv-1", agent_id: "gateway",
        state: "idle", messages: [], queued: [held],
      };
      readBranch.mockResolvedValue(empty);
      vi.mocked(listBranches).mockResolvedValue([branch]);
      vi.mocked(getConversation).mockImplementation(async (id: string) => ({
        ...detail(id), root_thread_id: "root-1", queued: [held],
      }));
      onTestFinished(() => {
        vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id));
        vi.mocked(listBranches).mockResolvedValue([]);
        readBranch.mockReset();
      });
      await mountAppOnConversation();
      const setStatus = wsClient.onStatusChange.mock.lastCall![0];
      const receive = wsClient.onEvent.mock.lastCall![0];
      setStatus("connected");

      await sendDraft();
      receive({ type: "turn_started", turn_id: "main-turn", thread_id: "root-1", client_id: wsClient.send.mock.lastCall![0].client_id });

      function selectThread(threadId: string) {
        const selector = document.querySelector<HTMLSelectElement>('select[aria-label="Active thread"]')!;
        selector.value = threadId;
        selector.dispatchEvent(new Event("change", { bubbles: true }));
      }
      const waiting = () => Array.from(document.querySelectorAll('[aria-label="Waiting message"]'));
      function sendFollowUp(text: string) {
        const draft = fillDraft(text);
        flushSync(() => draft.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
      }
      selectThread(branch.child_thread_id);
      await vi.waitFor(() => expect(document.querySelector('[aria-label="Queued message"]')?.textContent).toContain(held.content));
      sendFollowUp("Waiting on this branch");
      expect(waiting()[0]?.textContent).toContain("Waiting on this branch");
      expect(waiting()[0]?.querySelector("header .margin-note")?.textContent).toBe("sending");

      if (firstRead === "failed") readBranch.mockRejectedValue(new Error("gateway unavailable"));
      else readBranch.mockResolvedValue({ ...empty, state: "processing" });
      readBranch.mockClear();
      setStatus("reconnecting");
      setStatus("connected", undefined, []);
      await vi.waitFor(() => expect(readBranch).toHaveBeenCalledOnce());
      await tick();
      expect(waiting()[0]?.querySelector("header .margin-note")?.textContent).toBe("checking delivery");
      expect(button("Send again")).toBeUndefined();

      sendFollowUp("Sent after reconnect");
      readBranch.mockResolvedValue(empty);
      if (firstRead === "failed") {
        expect(document.body.textContent).toContain("Some messages in this session could not be loaded, so the history or queue may be incomplete.");
        expect(button("Reload")).toBeDefined();
        button("Reload")!.click();
      } else {
        selectThread("");
        await vi.waitFor(() => expect(waiting()).toHaveLength(0));
        selectThread(branch.child_thread_id);
      }
      await vi.waitFor(() => expect(waiting()[0]?.querySelector("header .margin-note")?.textContent).toBe("not sent"));
      expect(button("Send again")).toBeDefined();
      expect(button("Clear")).toBeDefined();
      expect(document.querySelector('[aria-label="Queued message"]')?.textContent).toContain(held.content);
      expect(waiting()[1]?.textContent).toContain("Sent after reconnect");
      expect(waiting()[1]?.querySelector("header .margin-note")?.textContent).toBe("sending");
      expect(button("Reload")).toBeUndefined();
    },
  );

  it.each([
    ["has ended", false],
    ["still runs, and ends later", true],
  ])("still looks for a message lost with its connection when another is written as the page reconnects and the turn %s", async (_, running) => {
    vi.mocked(getConversation).mockImplementation(async (id: string) => ({ ...detail(id), root_thread_id: "root-1" }));
    onTestFinished(() => { vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id)); });
    await mountAppOnConversation();
    const setStatus = wsClient.onStatusChange.mock.lastCall![0];
    const receive = wsClient.onEvent.mock.lastCall![0];
    const waiting = () => Array.from(document.querySelectorAll('[aria-label="Waiting message"]'));
    const note = (row: Element | undefined) => row?.querySelector("header .margin-note")?.textContent;
    const sendFollowUp = (text: string) => {
      const draft = fillDraft(text);
      flushSync(() => draft.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
      return wsClient.send.mock.lastCall![0].client_id as string;
    };
    setStatus("connected");
    await sendDraft();
    const first = wsClient.send.mock.lastCall![0].client_id;
    receive({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: first });

    sendFollowUp("Lost with the connection");
    setStatus("reconnecting");
    const second = sendFollowUp("Written as the page reconnected");
    // The record holds neither follow-up, while the turn runs and once it has ended.
    const recordWith = (turnState: "processing" | "completed") => vi.mocked(getConversation).mockImplementation(async (id: string) => ({
      ...detail(id), root_thread_id: "root-1",
      messages: [...detail(id).messages, {
        id: "request-1", client_id: first, role: "user" as const, content: "First message", thread_id: "root-1",
        turn_id: "turn-1", timestamp: "2026-08-29T10:00:02Z", turn_state: turnState,
      }, ...(turnState === "processing" ? [] : [{
        id: "reply-1", role: "assistant" as const, content: "Done.", thread_id: "root-1",
        turn_id: "turn-1", timestamp: "2026-08-29T10:00:03Z", turn_state: "completed" as const,
      }])],
    }));
    recordWith(running ? "processing" : "completed");
    vi.mocked(getConversation).mockClear();
    setStatus("connected", undefined, [second]);

    if (running) {
      // A running turn may yet take a message the record lacks.
      await vi.waitFor(() => expect(getConversation).toHaveBeenCalled());
      await tick();
      expect(note(waiting()[0])).toBe("checking delivery");
      recordWith("completed");
      receive({ type: "turn_complete", turn_id: "turn-1" });
    }
    await vi.waitFor(() => expect(note(waiting()[0])).toBe("not sent"));
    expect(waiting()[0].textContent).toContain("Lost with the connection");
    expect(waiting()[0].textContent).toContain("This message did not arrive: Swage has no record of it.");
    // The one just written is the gateway's to answer for on this connection.
    expect(waiting()[1].textContent).toContain("Written as the page reconnected");
    expect(note(waiting()[1])).toBe("sending");
  });

  it("says that a message did not arrive where the gateway answered it with an error alone and the record lacks it", async () => {
    vi.mocked(getConversation).mockImplementation(async (id: string) => ({ ...detail(id), root_thread_id: "root-1" }));
    onTestFinished(() => { vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id)); });
    await mountAppOnConversation();
    wsClient.onStatusChange.mock.lastCall![0]("connected");
    await sendDraft();
    wsClient.onEvent.mock.lastCall![0]({ type: "error", code: "internal_error", message: "The sandbox could not be started." });
    const waiting = () => document.querySelector('[aria-label="Waiting message"]');
    await vi.waitFor(() => expect(waiting()?.querySelector("header .margin-note")?.textContent).toBe("not sent"));
    expect(waiting()!.textContent).toContain("This message did not arrive: Swage has no record of it.");
    expect(document.body.textContent).toContain("The sandbox could not be started.");
  });

  describe("what the browser kept from before the page was reloaded", () => {
    function shelfHolding(records: Record<string, unknown>): Shelf & {
      kept: Map<string, unknown>;
      changeElsewhere(key: string, value: unknown): void;
    } {
      const kept = new Map(Object.entries(records));
      const listeners: Array<(key: string) => void> = [];
      return {
        kept,
        entries: async () => new Map(kept),
        get: async (key) => kept.get(key),
        put: (key, value) => { kept.set(key, value); },
        remove: (key) => { kept.delete(key); },
        onChangedElsewhere: (listener) => { listeners.push(listener); },
        changeElsewhere(key, value) {
          if (value === undefined) kept.delete(key);
          else kept.set(key, value);
          for (const listener of listeners) listener(key);
        },
      };
    }
    const sent = { thread_id: null, timestamp: "2026-08-29T10:00:05Z" };

    async function mountWith(records: Record<string, unknown>) {
      const shelf = shelfHolding(records);
      vi.mocked(accessStatus).mockResolvedValue({ gated: false, mode: "token", admitted: true, kept_for: "this install" });
      // As the storage that stands in for the browser's says on opening.
      vi.mocked(openShelf).mockImplementation(async () => {
        keepsBetweenVisits.set(true);
        return shelf;
      });
      onTestFinished(() => {
        vi.mocked(accessStatus).mockResolvedValue({ gated: false, mode: "token", admitted: true });
        vi.mocked(openShelf).mockResolvedValue(null);
        keepsBetweenVisits.set(false);
      });
      await mountAppOnConversation();
      expect(openShelf).toHaveBeenCalledWith("this install");
      return shelf;
    }

    it("gives back a message that had not gone, with the reason, and sends nothing for it", async () => {
      await mountWith({
        "sent:waited": { ...sent, client_id: "waited", conversation_id: "conv-1", content: "Never left the page", state: "waiting" },
      });

      await vi.waitFor(() => expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("Never left the page"));
      expect(document.body.textContent).toContain(
        "Your message was not sent. Swage has no record of it. Send it again.",
      );
      expect(wsClient.send).not.toHaveBeenCalled();
    });

    // The record of conv-2 holds the message sent with the client id `arrived`.
    function recordHoldsArrived() {
      vi.mocked(getConversation).mockImplementation(async (id: string) => ({
        ...detail(id), root_thread_id: "root-1",
        messages: id !== "conv-2" ? detail(id).messages : [...detail(id).messages, {
          id: "request-2", turn_id: "turn-2", client_id: "arrived", role: "user" as const, content: "It did arrive", thread_id: "root-1",
          timestamp: "2026-08-29T10:00:05Z", turn_state: "completed" as const,
        }],
      }));
      onTestFinished(() => { vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id)); });
    }

    it("looks in the record for one that may have gone, and says where it did not arrive", async () => {
      recordHoldsArrived();
      const shelf = await mountWith({
        "sent:written": { ...sent, client_id: "written", conversation_id: "conv-1", content: "Written, and no word since", state: "written" },
        "sent:arrived": { ...sent, client_id: "arrived", conversation_id: "conv-2", content: "It did arrive", state: "written" },
        "not a send": { content: "ignored" },
      });

      const unsent = () => document.querySelector('[aria-label="Waiting message"]');
      await vi.waitFor(() => expect(unsent()?.querySelector("header .margin-note")?.textContent).toBe("not sent"));
      expect(unsent()!.textContent).toContain("Written, and no word since");
      // The one the record holds is no longer kept, and nothing is said of it.
      await vi.waitFor(() => expect(shelf.kept.has("sent:arrived")).toBe(false));
      expect(saysNotSentElsewhere()).toBe(false);
    });

    it("says so where one that may have gone did not arrive in a session not in view", async () => {
      recordHoldsArrived();
      await mountWith({
        "sent:lost": { ...sent, client_id: "lost", conversation_id: "conv-2", content: "Lost in the other session", state: "written" },
      });

      await vi.waitFor(() => expect(saysNotSentElsewhere()).toBe(true));
      flushSync(() => button("Open session")!.click());
      await vi.waitFor(() => expect(window.location.pathname).toBe("/conversations/conv-2"));
      const unsent = () => document.querySelector('[aria-label="Waiting message"]');
      await vi.waitFor(() => expect(unsent()?.textContent).toContain("Lost in the other session"));
      expect(unsent()!.querySelector("header .margin-note")?.textContent).toBe("not sent");
    });

    it("leaves a message on its way from another open tab to that tab, and looks for it once that tab is closed", async () => {
      Object.defineProperty(navigator, "locks", { configurable: true, value: lockManager() });
      onTestFinished(() => { Reflect.deleteProperty(navigator, "locks"); });
      const otherTab = openPage("the-other-tab");
      const shelf = await mountWith({
        "sent:on-its-way": {
          ...sent, client_id: "on-its-way", conversation_id: "conv-1", content: "Sent from the other tab",
          state: "written", page: "the-other-tab",
        },
        "sent:not-gone": {
          ...sent, client_id: "not-gone", conversation_id: "conv-1", content: "Waiting in the other tab",
          state: "waiting", page: "the-other-tab",
        },
      });
      await new Promise((resolve) => setTimeout(resolve, 20));
      expect(document.body.textContent).not.toContain("Sent from the other tab");
      expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("");
      expect(shelf.kept.get("sent:not-gone")).toEqual(expect.objectContaining({ state: "waiting" }));

      otherTab.close();
      const unsent = () => document.querySelector('[aria-label="Waiting message"]');
      await vi.waitFor(() => expect(unsent()?.querySelector("header .margin-note")?.textContent).toBe("not sent"));
      expect(unsent()!.textContent).toContain("Sent from the other tab");
      expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("Waiting in the other tab");
    });

    it("keeps a disconnected tab's message unsettled until the gateway can answer", async () => {
      Object.defineProperty(navigator, "locks", { configurable: true, value: lockManager() });
      onTestFinished(() => { Reflect.deleteProperty(navigator, "locks"); });
      const sender = openPage("disconnected");
      const url = "data:image/png;base64,aGVsbG8=";
      const saved = {
        ...sent, client_id: "waited", conversation_id: "conv-1", page: "disconnected",
        state: "waiting", content: "My plan", attachments: [{ kind: "image_url", url }],
      };
      const shelf = await mountWith({ "sent:waited": saved });
      const offline = new Error("Offline");
      const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
      const read = vi.mocked(getConversation).mockRejectedValue(offline);
      onTestFinished(() => {
        warn.mockRestore();
        read.mockImplementation(async (id) => detail(id));
      });
      sender.close();
      await vi.waitFor(() => expect(warn).toHaveBeenCalledWith(expect.any(String), offline));
      const waiting = document.querySelector('[aria-label="Waiting message"]');
      expect(waiting?.querySelector(".margin-note")?.textContent).toBe("checking delivery");
      expect(waiting?.querySelector("img")?.getAttribute("src")).toBe(url);
      expect(button("Send again")).toBeUndefined();
      expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("");
      expect(shelf.kept.get("sent:waited")).toEqual(saved);

      read.mockImplementation(async (id) => detail(id));
      await vi.waitFor(() => expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("My plan"),
        { timeout: 4_000 });
      expect(document.querySelector(`${sessionRegion} img[src="${url}"]`)).not.toBeNull();
      expect(document.body.textContent).toContain("Your message was not sent.");
      expect(document.body.textContent).not.toContain("may have arrived");
      expect(wsClient.send).not.toHaveBeenCalled();
    });

    it("lets other pages check a written message once this page has found it missing", async () => {
      const shelf = await mountWith({});
      const status = wsClient.onStatusChange.mock.lastCall![0];
      status("connected");
      await sendDraft();
      const key = "sent:" + wsClient.send.mock.lastCall![0].client_id;
      expect(shelf.kept.get(key)).toHaveProperty("page");
      status("reconnecting");
      status("connected");
      await vi.waitFor(() => expect(button("Send again")).toBeDefined());
      expect(shelf.kept.get(key)).toMatchObject({ state: "written", content: "First message" });
      expect(shelf.kept.get(key)).not.toHaveProperty("page");
    });

    it.each(["written", "waiting"] as const)(
      "recovers just the queued send after its open sender missed the acknowledgement and saved %s", async (state) => {
        Object.defineProperty(navigator, "locks", { configurable: true, value: lockManager() });
        const sender = openPage("sender");
        const read = vi.mocked(getConversation);
        onTestFinished(() => {
          sender.close();
          Reflect.deleteProperty(navigator, "locks");
          read.mockImplementation(async (id) => detail(id));
        });
        const message = {
          ...sent, conversation_id: "conv-1", page: "sender", client_id: "seen", content: "The photograph", state,
          attachments: [{ kind: "image_url" as const, url: "data:image/png;base64,YQ==" }],
        };
        const queue = { ...message, id: "queued", thread_id: "root-1", origin: "user" as const, queued_at: sent.timestamp };
        const idle = { ...detail("conv-1"), view: "sender" };
        const records = {
          "sent:seen": message,
          "sent:other": { ...message, client_id: "other", content: "Still on its way" },
        };
        // Exercise both orders of opening the page and the storage notification.
        read.mockResolvedValue({ ...idle, queued: [queue] });
        const shelf = await mountWith(state === "written" ? records : {});
        const setStatus = wsClient.onStatusChange.mock.lastCall![0];
        setStatus("connected");
        expect(document.querySelector('[aria-label="Queued message"]')?.textContent).toContain(message.content);
        expect(button("Send again")).toBeUndefined();
        setStatus("reconnecting");
        read.mockResolvedValue(idle);
        if (state === "waiting") {
          // The next read will already lack the queued input.
          for (const [key, value] of Object.entries(records)) shelf.changeElsewhere(key, value);
        }
        await vi.waitFor(() => expect(shelf.kept.get("sent:seen")).toHaveProperty("state", "held"));
        setStatus("connected");
        await vi.waitFor(() => expect(button("Send again")).toBeDefined());
        const waiting = document.querySelectorAll('[aria-label="Waiting message"]');
        expect(waiting).toHaveLength(1);
        expect(waiting[0].textContent).toContain("a plugin refused it");
        expect(waiting[0].querySelector("img")?.getAttribute("src")).toBe(message.attachments[0].url);
        expect(shelf.kept.get("sent:other")).toEqual(records["sent:other"]);
        expect(document.body.textContent).not.toContain("Still on its way");
        expect(wsClient.send).not.toHaveBeenCalled();
      },
    );

    it("recovers a live plugin refusal here while another tab still has the written send", async () => {
      Object.defineProperty(navigator, "locks", { configurable: true, value: lockManager() });
      onTestFinished(() => { Reflect.deleteProperty(navigator, "locks"); });
      const other = openPage("sender");
      onTestFinished(() => other.close());
      const shelf = await mountWith({
        "sent:waiting": {
          ...sent, client_id: "waiting", conversation_id: "conv-1", content: "Please check the picture",
          page: "sender", state: "written", attachments: [{ kind: "image_url", url: "data:image/png;base64,YQ==" }],
        },
      });
      wsClient.onStatusChange.mock.lastCall![0]("connected");
      const reason = "A plugin refused your message, so it did not reach the agent.";
      wsClient.onEvent.mock.lastCall![0]({
        type: "message_refused", client_id: "waiting", code: "request_failed", message: reason,
      });
      await vi.waitFor(() => expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("Please check the picture"));
      expect(document.body.textContent).toContain(reason);
      expect(shelf.kept.get("draft-pictures:conv-1")).toHaveLength(1);
      expect(shelf.kept.has("sent:waiting")).toBe(false);
    });

    it("saves a refused message as given back, with the plugin's reason, while another draft is in the box", async () => {
      Object.defineProperty(navigator, "locks", { configurable: true, value: lockManager() });
      onTestFinished(() => { Reflect.deleteProperty(navigator, "locks"); });
      const other = openPage("sender");
      onTestFinished(() => other.close());
      const shelf = await mountWith({
        "draft-text:conv-1": "Something else",
        "sent:waiting": {
          ...sent, client_id: "waiting", conversation_id: "conv-1", content: "Refused words", page: "sender", state: "written",
        },
      });
      wsClient.onStatusChange.mock.lastCall![0]("connected");
      const reason = "A plugin refused your message, so it did not reach the agent.";
      wsClient.onEvent.mock.lastCall![0]({
        type: "message_refused", client_id: "waiting", code: "request_failed", message: reason,
      });
      await vi.waitFor(() => expect(document.body.textContent).toContain(reason));
      expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("Something else");
      expect(shelf.kept.get("sent:waiting")).toEqual(expect.objectContaining({ state: "returned", reason }));
    });

    it("leaves a refused message refused when a read begun before the refusal comes back", async () => {
      Object.defineProperty(navigator, "locks", { configurable: true, value: lockManager() });
      onTestFinished(() => { Reflect.deleteProperty(navigator, "locks"); });
      const signal = mockSessionSignal();
      const other = openPage("sender");
      onTestFinished(() => other.close());
      const shelf = await mountWith({
        "draft-text:conv-1": "Something else",
        "sent:waiting": {
          ...sent, client_id: "waiting", conversation_id: "conv-1", content: "Refused words", page: "sender", state: "written",
        },
      });
      const receive = wsClient.onEvent.mock.lastCall![0];
      const late = Promise.withResolvers<Awaited<ReturnType<typeof getConversation>>>();
      const read = vi.mocked(getConversation);
      onTestFinished(() => { read.mockReset().mockImplementation(async (id) => detail(id)); });
      read.mockClear().mockReturnValueOnce(late.promise);
      signal();
      await vi.waitFor(() => expect(read).toHaveBeenCalled());

      const reason = "A plugin refused your message, so it did not reach the agent.";
      receive({ type: "messages_removed", session_id: "conv-1", message_ids: ["provisional"] });
      receive({ type: "message_refused", client_id: "waiting", code: "request_failed", message: reason });
      await tick();
      // The gateway had recorded the message before the plugin decided.
      late.resolve({ ...detail("conv-1"), messages: [...detail("conv-1").messages, {
        id: "provisional", role: "user", content: "Refused words", thread_id: "root-1",
        turn_id: "turn-1", client_id: "waiting", timestamp: sent.timestamp, turn_state: "pending",
      }] });
      await vi.waitFor(() => expect(document.body.textContent).toContain(reason));
      expect(Array.from(document.querySelectorAll('[aria-label="Your message"]'), (row) => row.textContent).join())
        .not.toContain("Refused words");
      expect(shelf.kept.get("sent:waiting")).toEqual(expect.objectContaining({ state: "returned", reason }));
    });

    it("keeps a cleared message cleared when the gateway's record is read while the browser is still clearing it", async () => {
      const signal = mockSessionSignal();
      const shelf = await mountWith({
        "sent:mine": { ...sent, client_id: "mine", conversation_id: "conv-1", state: "written", content: "Clear me" },
      });
      await vi.waitFor(() => expect(button("Clear")).toBeDefined());
      const cleared = Promise.withResolvers<boolean>();
      shelf.together = (changes) => { changes(); return cleared.promise; };
      flushSync(() => button("Clear")!.click());
      delete shelf.together;
      const read = vi.mocked(getConversation);
      onTestFinished(() => { read.mockReset().mockImplementation(async (id) => detail(id)); });
      read.mockClear().mockImplementation(async (id) => ({ ...detail(id), queued: [{
        id: "queued", client_id: "mine", thread_id: "root-1", origin: "user", content: "Clear me", queued_at: sent.timestamp,
      }] }));
      signal();
      await vi.waitFor(() => expect(document.querySelector('[aria-label="Queued message"]')).not.toBeNull());
      cleared.resolve(true);
      await tick();
      expect(shelf.kept.has("sent:mine")).toBe(false);
    });

    it("stops offering a branch's message to send again once the branch is seen working on it", async () => {
      const read = vi.mocked(getThread);
      const thread = { id: "branch-1", session_id: "conv-1", agent_id: "gateway", state: "idle", messages: [] };
      read.mockResolvedValue(thread);
      vi.mocked(listBranches).mockResolvedValue([{
        child_thread_id: "branch-1", parent_thread_id: "root-1", branched_from_message_id: "m",
        state: "processing", created_at: sent.timestamp,
      }]);
      onTestFinished(() => { read.mockReset(); vi.mocked(listBranches).mockResolvedValue([]); });
      await mountWith({ "sent:later": {
        ...sent, client_id: "later", conversation_id: "conv-1", thread_id: "branch-1", state: "written", content: "On the branch",
      } });
      await vi.waitFor(() => expect(button("Open branch")).toBeDefined());

      read.mockResolvedValue({ ...thread, state: "processing", messages: [{
        id: "row", role: "user", content: "On the branch", client_id: "later", thread_id: "branch-1",
        turn_id: "turn-later", turn_state: "processing", timestamp: sent.timestamp,
      }] });
      flushSync(() => button("Open branch")!.click());
      await vi.waitFor(() => expect(document.querySelector('[aria-label="Your message"]')?.textContent).toContain("On the branch"));
      expect(button("Send again")).toBeUndefined();
    });

    it("checks a refusal arriving through storage on an already open page, even with the sender open", async () => {
      Object.defineProperty(navigator, "locks", { configurable: true, value: lockManager() });
      onTestFinished(() => { Reflect.deleteProperty(navigator, "locks"); });
      const other = openPage("sender");
      onTestFinished(() => other.close());
      const shelf = await mountWith({});
      const kept = {
        ...sent, client_id: "late", conversation_id: "conv-1", content: "A picture from another tab",
        attachments: [{ kind: "image_url" as const, url: "data:image/png;base64,YQ==" }], page: "sender",
      };
      const read = vi.mocked(getConversation);
      onTestFinished(() => { read.mockImplementation(async (id) => detail(id)); });
      read.mockClear().mockResolvedValue({
        ...detail("conv-1"), view: "sender",
        queued: [{ ...kept, id: "queued", thread_id: "root-1", origin: "user", queued_at: sent.timestamp }],
      });
      shelf.changeElsewhere("sent:late", { ...kept, state: "written" });
      shelf.changeElsewhere("sent:late", { ...kept, state: "held" });
      await vi.waitFor(() => expect(document.querySelector('[aria-label="Queued message"]')?.textContent).toContain(kept.content));
      expect(button("Send again")).toBeUndefined();
      read.mockResolvedValue({ ...detail("conv-1"), view: "sender" });
      // The page with the connection heard why, and saved it with the message.
      const reason = "A plugin refused your message, so it did not reach the agent. The conversation says why.";
      shelf.changeElsewhere("sent:late", { ...kept, state: "returned", reason });
      // This page finds the message gone from the record, and gives it back
      // for the reason Swage gave, not one of its own guessing.
      await vi.waitFor(() => expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe(kept.content));
      expect(document.body.textContent).toContain(reason);
      expect(document.querySelector('[aria-label="Queued message"]')).toBeNull();
      expect(document.querySelector('[aria-label="Waiting message"]')).toBeNull();
      expect(shelf.kept.get("draft-pictures:conv-1")).toHaveLength(1);
    });

    it("checks a storage change that overtakes a read begun on takeover", async () => {
      Object.defineProperty(navigator, "locks", { configurable: true, value: lockManager() });
      onTestFinished(() => { Reflect.deleteProperty(navigator, "locks"); });
      const other = openPage("sender");
      const kept = {
        ...sent, client_id: "late", conversation_id: "conv-1", content: "Overtaken", page: "sender", state: "written",
      };
      const shelf = await mountWith({ "sent:late": kept });
      const snapshot = new Map(shelf.kept);
      const delayed = Promise.withResolvers<Map<string, unknown>>();
      const entries = vi.spyOn(shelf, "entries").mockReturnValueOnce(delayed.promise);
      other.close();
      await vi.waitFor(() => expect(entries).toHaveBeenCalled());
      shelf.changeElsewhere("sent:late", { ...kept, content: "Latest words" });
      delayed.resolve(snapshot);
      await vi.waitFor(() => expect(document.querySelector('[aria-label="Waiting message"]')?.textContent).toContain("Latest words"));
      expect(button("Send again")).toBeDefined();
    });

    it("checks a held message even while the tab that missed its refusal still has the socket", async () => {
      Object.defineProperty(navigator, "locks", { configurable: true, value: lockManager() });
      onTestFinished(() => { Reflect.deleteProperty(navigator, "locks"); });
      const other = openPage("sender");
      const read = vi.mocked(getConversation).mockImplementation(async (id) => ({ ...detail(id), view: "sender" }));
      onTestFinished(() => { other.close(); read.mockImplementation(async (id) => detail(id)); });
      await mountWith({
        "sent:held": {
          ...sent, client_id: "held", conversation_id: "conv-1", content: "Refused while away",
          state: "held", page: "sender",
        },
      });
      await vi.waitFor(() => expect(document.body.textContent).toContain("Refused while away"));
      expect(button("Send again")).toBeDefined();
      expect(document.body.textContent).toContain("a plugin refused it");
    });

    it("checks a provisional row again if the plugin refuses it with no further event", async () => {
      let deciding = true;
      const read = vi.mocked(getConversation).mockImplementation(async (id) => ({
        ...detail(id),
        messages: deciding ? [...detail(id).messages, {
          id: "pending", role: "user" as const, content: "Check before sending", thread_id: "root-1",
          turn_id: "batch", client_id: "held", timestamp: sent.timestamp, turn_state: "pending" as const,
        }] : detail(id).messages,
      }));
      onTestFinished(() => { read.mockImplementation(async (id) => detail(id)); });
      await mountWith({
        "sent:held": {
          ...sent, client_id: "held", conversation_id: "conv-1", content: "Check before sending", state: "held",
        },
      });
      await vi.waitFor(() => expect(document.body.textContent).toContain("Check before sending"));
      expect(button("Send again")).toBeUndefined();
      deciding = false;
      await vi.waitFor(() => expect(button("Send again")).toBeDefined(), { timeout: 4_000 });
      expect(document.body.textContent).toContain("a plugin refused it");
    });

    it.each(["turn ending", "session update", "no further event"])(
      "checks a missed refusal again after the rest of its batch runs, with %s", async (ending) => {
        const signal = mockSessionSignal();
        Object.defineProperty(navigator, "locks", { configurable: true, value: lockManager() });
        onTestFinished(() => { Reflect.deleteProperty(navigator, "locks"); });
        const other = openPage("sender");
        const picture = { kind: "image_url", url: "data:image/png;base64,aGVsbG8=" };
        let running = true;
        const read = vi.mocked(getConversation).mockImplementation(async (id: string) => ({
          ...detail(id),
          messages: [...detail(id).messages, {
            id: "kept", role: "user" as const, content: "Run this one", thread_id: "root-1",
            turn_id: "batch", client_id: "admitted", timestamp: sent.timestamp,
            turn_state: running ? "processing" as const : "completed" as const,
          }],
        }));
        onTestFinished(() => { read.mockImplementation(async (id) => detail(id)); });
        const held = { ...sent, conversation_id: "conv-1", state: "held", page: "sender" };
        const shelf = await mountWith({
          "sent:refused": { ...held, client_id: "refused", content: "The other one", attachments: [picture] },
          "sent:admitted": { ...held, client_id: "admitted", content: "Run this one" },
        });
        wsClient.onStatusChange.mock.lastCall![0]("connected");
        await tick();
        read.mockClear();
        other.close();
        await vi.waitFor(() => expect(read).toHaveBeenCalledWith("conv-1"));
        await tick();
        expect(button("Send again")).toBeUndefined();
        running = false;
        if (ending === "turn ending") wsClient.onEvent.mock.lastCall![0]({ type: "turn_complete", turn_id: "batch" });
        if (ending === "session update") signal({ type: "session_updated", session_id: "conv-1" });

        const waiting = () => document.querySelector('[aria-label="Waiting message"]');
        await vi.waitFor(() => expect(waiting()?.textContent).toContain("The other one"), {
          timeout: ending === "no further event" ? 4_000 : 1_000,
        });
        expect(waiting()?.textContent).toContain("a plugin refused it");
        expect(waiting()?.querySelector("img")?.getAttribute("src")).toBe(picture.url);
        expect(shelf.kept.has("sent:admitted")).toBe(false);
        expect(button("Send again")).toBeDefined();
      },
    );

    it("warns that a silent tab may still send and leaves its waiting message alone", async () => {
      const shelf = await mountWith({
        "sent:silent": {
          ...sent, client_id: "silent", conversation_id: "conv-1", content: "In a frozen tab",
          state: "waiting", page: "not-answering",
        },
      });
      await vi.waitFor(() => expect(document.body.textContent).toContain("Your message may have arrived."), {
        timeout: 4_000,
      });
      const waiting = document.querySelector('[aria-label="Waiting message"]')!;
      expect(waiting.querySelector("header .margin-note")?.textContent).toBe("delivery uncertain");
      expect(waiting.textContent).toContain("In a frozen tab");
      expect(shelf.kept.get("sent:silent")).toEqual(expect.objectContaining({ state: "waiting" }));
      expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("");
      expect(wsClient.send).not.toHaveBeenCalled();
    });

    it("does not offer a message back while the gateway is still taking it in, and reads the record again", async () => {
      let arriving = ["slow"];
      vi.mocked(getConversation).mockImplementation(async (id: string) => ({ ...detail(id), arriving }));
      onTestFinished(() => { vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id)); });
      await mountWith({
        "sent:slow": {
          ...sent, client_id: "slow", conversation_id: "conv-1", content: "Sent just before the reload", state: "written",
        },
      });
      const unsent = () => document.querySelector('[aria-label="Waiting message"]');
      await vi.waitFor(() => expect(unsent()?.textContent).toContain("Sent just before the reload"));
      await new Promise((resolve) => setTimeout(resolve, 20));
      expect(unsent()!.querySelector("header .margin-note")?.textContent).not.toBe("not sent");
      expect(button("Send again")).toBeUndefined();

      // The gateway stopped before it had taken the message in.
      arriving = [];
      await vi.waitFor(() => expect(unsent()!.querySelector("header .margin-note")?.textContent).toBe("not sent"), {
        timeout: 4_000,
      });
    });

    it("puts a queued message back in the message box, with its picture, where a plugin refuses it", async () => {
      const shelf = await mountWith({});
      wsClient.onStatusChange.mock.lastCall![0]("connected");
      await sendDraft();
      const receive = wsClient.onEvent.mock.lastCall![0];
      const first = wsClient.send.mock.lastCall![0];
      receive({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: first.client_id });
      receive({ type: "token", content: "Working on it" });
      await tick();

      const url = "data:image/png;base64,aGVsbG8=";
      shelf.changeElsewhere("draft-pictures:conv-1", [{ id: "p-1", name: "plan.png", url }]);
      await vi.waitFor(() => expect(document.querySelector(`${sessionRegion} img[src="${url}"]`)).not.toBeNull());
      fillDraft("And this plan");
      flushSync(() => button("Queue", sessionRegion)!.click());
      const { client_id: clientId } = wsClient.send.mock.lastCall![0];
      expect(clientId).not.toBe(first.client_id);
      const attachments = [{ kind: "image_url" as const, url }];
      const whole = { origin: "user" as const, client_id: clientId, thread_id: "root-1", content: "And this plan", attachments };
      receive({ type: "message_queued", session_id: "conv-1", queued: {
        ...whole, id: "queued-1", queued_at: "2026-08-29T10:00:02Z",
      } });
      await tick();
      expect(shelf.kept.get(`sent:${clientId}`)).toEqual(expect.objectContaining({ state: "held", attachments }));
      expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("");

      const reason = "A plugin refused your message, so it did not reach the agent.";
      receive({ type: "turn_complete", turn_id: "turn-1" });
      receive({ type: "queued_message_sent", session_id: "conv-1", queued_id: "queued-1", message: {
        ...whole, id: "msg-2", position: 2, turn_id: "turn-2", role: "user", parts: [],
        timestamp: "2026-08-29T10:00:02Z", turn_state: "pending",
      } });
      receive({
        type: "queue_drained", session_id: "conv-1", turn_id: "turn-2", thread_id: "root-1", queued_ids: ["queued-1"],
      });
      receive({ type: "messages_removed", session_id: "conv-1", message_ids: ["msg-2"] });
      receive({ type: "message_refused", client_id: clientId, code: "request_failed", message: reason });

      await vi.waitFor(() => expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("And this plan"));
      expect(document.body.textContent).toContain(reason);
      expect(shelf.kept.get("draft-pictures:conv-1")).toEqual([expect.objectContaining({ url })]);
      expect(shelf.kept.has(`sent:${clientId}`)).toBe(false);
    });

    it("keeps the words of another session deleted elsewhere when a topic is deleted here", async () => {
      const inOtherTopic = (id: string) => ({ ...detail(id), ...(id === "conv-3" ? { topic_id: "topic-2" } : {}) });
      vi.mocked(getConversation).mockImplementation(async (id: string) => inOtherTopic(id));
      onTestFinished(() => { vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id)); });
      const shelf = await mountWith({
        "draft-text:conv-2": "Half written in this topic",
        "draft-text:conv-3": "Half written in another topic",
      });
      flushSync(() => document.querySelector<HTMLButtonElement>('button[title="Open this topic\'s settings"]')!.click());
      await vi.waitFor(() => expect(button("Delete topic…")).toBeTruthy());
      const answer = Promise.withResolvers<Awaited<ReturnType<typeof deleteTopic>>>();
      vi.mocked(deleteTopic).mockReturnValueOnce(answer.promise);
      flushSync(() => button("Delete topic…")!.click());
      flushSync(() => button(`Delete ${topic.name}`)!.click());
      await vi.waitFor(() => expect(deleteTopic).toHaveBeenCalled());

      // While this topic goes, another tab deletes the session in the other one.
      vi.mocked(getConversation).mockImplementation(async () => {
        throw new ApiError(404, "not_found", "Conversation missing");
      });
      answer.resolve({
        conversations_deleted: 2, conversations_stopped: [], workflow_runs_stopped: [],
        folders_removed: [], folders_kept: [], changes_kept: [], schedules_deleted: [],
      });

      await vi.waitFor(() => expect(document.body.textContent).toContain(
        "A message kept for a deleted session was moved to a new conversation draft.",
      ));
      expect(shelf.kept.get("draft-text:unstarted")).toBe("Half written in another topic");
      expect(shelf.kept.has("draft-text:conv-2")).toBe(false);
      expect(shelf.kept.has("draft-text:conv-3")).toBe(false);
    });

    it("says of a message that did not go in another session, and opens that session", async () => {
      await mountWith({
        "sent:elsewhere": {
          ...sent, client_id: "elsewhere", conversation_id: "conv-2", content: "Refused in the other session",
          state: "returned", reason: "The chosen model is switched off in Settings.",
        },
      });

      // The session is named as the list of sessions names it.
      await vi.waitFor(() => expect(document.body.textContent).toContain(
        "A message you sent in the session “Ledger migration” was not sent. It is saved there so you can send it again.",
      ));
      flushSync(() => button("Open session")!.click());
      await vi.waitFor(() => expect(window.location.pathname).toBe("/conversations/conv-2"));
      await vi.waitFor(() => expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("Refused in the other session"));
      expect(document.body.textContent).toContain("The chosen model is switched off in Settings.");
      expect(saysNotSentElsewhere()).toBe(false);
    });

    it("names the message itself where the session it did not go in has no name yet", async () => {
      await mountWith({
        "sent:first": {
          ...sent, client_id: "first", conversation_id: "conv-unnamed", content: "Start on the **parser**",
          state: "returned", reason: "The chosen model is switched off in Settings.",
        },
      });

      await vi.waitFor(() => expect(document.body.textContent).toContain(
        "A message you sent in another session was not sent: “Start on the parser”. It is saved there so you can send it again.",
      ));
      flushSync(() => button("Open session")!.click());
      await vi.waitFor(() => expect(window.location.pathname).toBe("/conversations/conv-unnamed"));
    });
 
    it("offers nothing back for a session that has been deleted since", async () => {
      vi.mocked(getConversation).mockImplementation(async (id: string) => {
        if (id === "conv-2") throw new ApiError(404, "not_found", "Conversation missing");
        return detail(id);
      });
      onTestFinished(() => { vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id)); });
      const shelf = await mountWith({
        "sent:gone": {
          ...sent, client_id: "gone", conversation_id: "conv-2", content: "Refused in a session since deleted",
          state: "returned", reason: "The chosen model is switched off in Settings.",
        },
        "sent:waited": { ...sent, client_id: "waited", conversation_id: "conv-1", content: "Never left the page", state: "waiting" },
      });

      // The session still there has its message back; the deleted one says nothing.
      await vi.waitFor(() => expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("Never left the page"));
      expect(saysNotSentElsewhere()).toBe(false);
      expect(shelf.kept.has("sent:gone")).toBe(false);
    });

    async function confirmSessionDeletion() {
      flushSync(() => document.querySelector<HTMLButtonElement>('[aria-label="Session actions"]')!.click());
      flushSync(() => button("Delete session…")!.click());
      // The question waits to learn which schedules run in the session.
      await vi.waitFor(() => expect(button("Delete session")!.disabled).toBe(false));
      flushSync(() => button("Delete session")!.click());
    }

    it("forgets a message that did not go when the person deletes its session", async () => {
      const shelf = await mountWith({
        "sent:written": { ...sent, client_id: "written", conversation_id: "conv-1", content: "Written, and no word since", state: "written" },
      });
      const unsent = () => document.querySelector('[aria-label="Waiting message"]');
      await vi.waitFor(() => expect(unsent()?.querySelector("header .margin-note")?.textContent).toBe("not sent"));
      expect(shelf.kept.has("sent:written")).toBe(true);

      vi.mocked(deleteConversation).mockResolvedValue({
        stopped_work: false, folders_removed: [], folders_kept: [], changes_kept: [], schedules_deleted: [],
      });
      await confirmSessionDeletion();

      await vi.waitFor(() => expect(shelf.kept.has("sent:written")).toBe(false));
      expect(saysNotSentElsewhere()).toBe(false);
    });

    it.each(["session", "missing session", "topic"])(
      "can inherit another tab's send after deleting its %s here", async (target) => {
        Object.defineProperty(navigator, "locks", { configurable: true, value: lockManager() });
        const sender = openPage("sender");
        const read = vi.mocked(getConversation);
        onTestFinished(() => {
          sender.close();
          Reflect.deleteProperty(navigator, "locks");
          read.mockImplementation(async (id) => detail(id));
        });
        const send = {
          ...sent, conversation_id: "conv-1", client_id: "other", page: "sender", content: "Keep the plan",
          state: "waiting", attachments: [{ kind: "image_url", url: "data:image/png;base64,YQ==" }],
        };
        const shelf = await mountWith({ "sent:other": send });
        const missing = new ApiError(404, "not_found", "Conversation missing");
        if (target === "topic") {
          vi.mocked(deleteTopic).mockResolvedValueOnce({
            conversations_deleted: 1, conversations_stopped: ["conv-1"], workflow_runs_stopped: [],
            folders_removed: [], folders_kept: [], changes_kept: [], schedules_deleted: [],
          });
          flushSync(() => document.querySelector<HTMLButtonElement>(`button[title="Open this topic's settings"]`)!.click());
          await vi.waitFor(() => expect(button("Delete topic…")).toBeDefined());
          flushSync(() => button("Delete topic…")!.click());
          flushSync(() => button(`Delete ${topic.name}`)!.click());
          await vi.waitFor(() => expect(window.location.pathname).toBe("/settings/providers"));
        } else {
          if (target === "missing session") vi.mocked(deleteConversation).mockRejectedValueOnce(missing);
          else vi.mocked(deleteConversation).mockResolvedValueOnce({
            stopped_work: false, folders_removed: [], folders_kept: [], changes_kept: [], schedules_deleted: [],
          });
          await confirmSessionDeletion();
          await vi.waitFor(() => expect(window.location.pathname).not.toBe("/conversations/conv-1"));
        }
        expect(shelf.kept.get("sent:other")).toEqual(send);
        read.mockImplementation(async (id) => {
          if (id === "conv-1") throw missing;
          return detail(id);
        });
        // The sender can flush its write after the other tab deleted the session.
        shelf.changeElsewhere("sent:other", { ...send, state: "written" });
        await tick();
        sender.close();
        await vi.waitFor(() => expect(shelf.kept.get("draft-text:unstarted")).toBe(send.content));
        expect(shelf.kept.get("draft-pictures:unstarted")).toEqual([expect.objectContaining({ url: send.attachments[0].url })]);
        expect(shelf.kept.has("sent:other")).toBe(false);
        expect(wsClient.send).not.toHaveBeenCalled();
      },
    );

    it("does not block startup on a slow check for a kept message in another conversation", async () => {
      const slow = Promise.withResolvers<ReturnType<typeof detail>>();
      vi.mocked(getConversation).mockImplementation(async (id: string) => {
        if (id === "conv-slow") return slow.promise;
        return detail(id);
      });
      onTestFinished(() => {
        slow.resolve(detail("conv-slow"));
        vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id));
      });

      await mountWith({
        "sent:slow": {
          ...sent,
          client_id: "slow",
          conversation_id: "conv-slow",
          content: "Kept in a slow session",
          state: "written",
        },
      });

      // The page has left the loading splash and opened conv-1 while conv-slow is still pending.
      expect(document.querySelector(".splash")).toBeNull();
      expect(document.querySelector<HTMLTextAreaElement>(composer)).not.toBeNull();

      slow.resolve(detail("conv-slow"));
      await vi.waitFor(() => expect(saysNotSentElsewhere()).toBe(true));
    });

    it("checks a saved waiting message again when its branch is processing without a row yet", async () => {
      const read = vi.mocked(getThread);
      const thread = { id: "branch-1", session_id: "conv-1", agent_id: "gateway", state: "processing", messages: [] };
      read.mockResolvedValue(thread);
      onTestFinished(() => { read.mockReset(); });
      const saved = {
        ...sent, client_id: "later", conversation_id: "conv-1", thread_id: "branch-1",
        state: "waiting", content: "On the branch",
      };
      const shelf = await mountWith({ "sent:later": saved });
      await vi.waitFor(() => expect(read).toHaveBeenCalledWith("branch-1"));
      await tick();
      expect(button("Open branch")).toBeUndefined();
      expect(shelf.kept.get("sent:later")).toEqual(saved);

      read.mockResolvedValue({ ...thread, state: "idle", messages: [{
        ...saved, role: "user", turn_id: "turn-later", turn_state: "completed",
      }] });
      await vi.waitFor(() => expect(shelf.kept.has("sent:later")).toBe(false), { timeout: 4_000 });
      expect(button("Open branch")).toBeUndefined();
    });

    it("shows a notice for a message given back on another branch of the conversation in view", async () => {
      vi.mocked(getThread).mockResolvedValueOnce({
        id: "branch-1", session_id: "conv-1", agent_id: "gateway", state: "idle", messages: [],
      });
      await mountWith({
        "sent:on-branch": {
          client_id: "on-branch",
          conversation_id: "conv-1",
          thread_id: "branch-1",
          content: "Refused on branch 1",
          timestamp: "2026-08-29T10:00:05Z",
          state: "returned",
          reason: "Model switched off.",
        },
      });

      await vi.waitFor(() => expect(document.body.textContent).toContain(
        "A message you sent on another branch was not sent. It is saved there so you can send it again.",
      ));
      expect(button("Open branch")).toBeDefined();

      flushSync(() => document.querySelector<HTMLButtonElement>('[aria-label="Dismiss notice"]')!.click());
      expect(document.body.textContent).not.toContain("A message you sent on another branch was not sent.");
    });

    it("shows a second notice in the same conversation after the first message's notice is dismissed", async () => {
      await mountWith({
        "sent:first": {
          ...sent, client_id: "first", conversation_id: "conv-2", content: "First refused",
          state: "returned", reason: "First refusal.",
        },
        "sent:second": {
          ...sent, client_id: "second", conversation_id: "conv-2", content: "Second refused",
          state: "returned", reason: "Second refusal.",
        },
      });

      await vi.waitFor(() => expect(
        document.querySelectorAll('[aria-label="Dismiss notice"]').length,
      ).toBe(2));
      flushSync(() => document.querySelector<HTMLButtonElement>('[aria-label="Dismiss notice"]')!.click());
      expect(document.querySelectorAll('[aria-label="Dismiss notice"]').length).toBe(1);
    });

    it("looks again for a written message in a conversation that was still working on reload once its turn finishes", async () => {
      const signal = mockSessionSignal();
      let working = true;
      vi.mocked(getConversation).mockImplementation(async (id: string) => {
        if (id !== "conv-2") return detail(id);
        return {
          ...detail(id),
          root_thread_id: "root-2",
          messages: [{
            id: "req-1", role: "user" as const, content: "Still running", thread_id: "root-2",
            timestamp: "2026-08-29T10:00:00Z", turn_state: working ? "processing" as const : "completed" as const,
          }],
        };
      });
      onTestFinished(() => { vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id)); });

      await mountWith({
        "sent:during-turn": {
          ...sent, client_id: "during-turn", conversation_id: "conv-2", content: "Sent while conv-2 was busy",
          state: "written",
        },
      });

      // While conv-2 is still processing, the message cannot yet be called missing.
      await new Promise((resolve) => setTimeout(resolve, 20));
      expect(saysNotSentElsewhere()).toBe(false);

      // Turn finishes on the gateway -> session_updated arrives -> App re-checks conv-2 without opening it.
      working = false;
      signal({ type: "session_updated", session_id: "conv-2" });
      await vi.waitFor(() => expect(saysNotSentElsewhere()).toBe(true));
    });

    it("rescues a message just given back when the open session is deleted in another window", async () => {
      const signal = mockSessionSignal();
      await mountWith({
        "sent:just-given-back": {
          ...sent,
          client_id: "just-given-back",
          conversation_id: "conv-1",
          content: "Written carefully before delete",
          state: "written",
        },
      });
      const unsent = () => document.querySelector('[aria-label="Waiting message"]');
      await vi.waitFor(() => expect(unsent()?.querySelector("header .margin-note")?.textContent).toBe("not sent"));

      // Another window deletes conv-1: gateway now answers 404.
      vi.mocked(getConversation).mockImplementation(async (id: string) => {
        if (id === "conv-1") throw new ApiError(404, "not_found", "Conversation missing");
        return detail(id);
      });
      onTestFinished(() => { vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id)); });
      signal({ type: "session_updated", session_id: "conv-1" });

      await vi.waitFor(() => expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toContain(
        "Written carefully before delete",
      ));
    });

    it("rescues a returned message when its off-screen conversation is deleted elsewhere", async () => {
      const signal = mockSessionSignal();
      const shelf = await mountWith({
        "sent:offscreen-returned": {
          ...sent,
          client_id: "offscreen-returned",
          conversation_id: "conv-2",
          content: "Returned in conv-2 before external delete",
          attachments: [{ kind: "image_url", url: "data:image/png;base64,aGVsbG8=" }],
          state: "returned",
          reason: "Model switched off.",
        },
      });
      await vi.waitFor(() => expect(saysNotSentElsewhere()).toBe(true));

      // An agent or another window deletes conv-2 while conv-1 is open here.
      vi.mocked(getConversation).mockImplementation(async (id: string) => {
        if (id === "conv-2") throw new ApiError(404, "not_found", "Conversation missing");
        return detail(id);
      });
      onTestFinished(() => { vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id)); });
      signal({ type: "session_updated", session_id: "conv-2" });

      await vi.waitFor(() => expect(document.body.textContent).toContain(
        "A message kept for a deleted session was moved to a new conversation draft.",
      ));
      expect(saysNotSentElsewhere()).toBe(false);
      expect(shelf.kept.has("sent:offscreen-returned")).toBe(false);

      flushSync(() => button("Open new conversation")!.click());
      await vi.waitFor(() => expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toContain(
        "Returned in conv-2 before external delete",
      ));
    });

    it.each(["while the page is open", "before the page was opened"])(
      "rescues a message put back in the message box when its conversation, out of view, is deleted elsewhere %s",
      async (when) => {
        const signal = mockSessionSignal();
        const remove = () => vi.mocked(getConversation).mockImplementation(async (id: string) => {
          if (id === "conv-2") throw new ApiError(404, "not_found", "Conversation missing");
          return detail(id);
        });
        onTestFinished(() => { vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id)); });
        if (when === "before the page was opened") remove();
        const picture = { id: "p-1", name: "Attachment 1", url: "data:image/png;base64,aGVsbG8=" };
        const shelf = await mountWith({
          "draft-text:conv-2": "Put back in the box in conv-2",
          "draft-pictures:conv-2": [picture],
        });
        if (when === "while the page is open") {
          remove();
          signal({ type: "session_updated", session_id: "conv-2" });
        }

        await vi.waitFor(() => expect(document.body.textContent).toContain(
          "A message kept for a deleted session was moved to a new conversation draft.",
        ));
        expect([...shelf.kept.keys()].filter((key) => key.endsWith(":conv-2"))).toEqual([]);
        expect(shelf.kept.get("draft-pictures:unstarted")).toEqual([picture]);
        flushSync(() => button("Open new conversation")!.click());
        await vi.waitFor(() => expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe(
          "Put back in the box in conv-2",
        ));
      },
    );

    it("lets words in the message box of a session, out of view, go with the topic deleted here", async () => {
      const signal = mockSessionSignal();
      const shelf = await mountWith({ "draft-text:conv-2": "Half written in conv-2" });
      flushSync(() => document.querySelector<HTMLButtonElement>('button[title="Open this topic\'s settings"]')!.click());
      await vi.waitFor(() => expect(button("Delete topic…")).toBeTruthy());
      const answer = Promise.withResolvers<Awaited<ReturnType<typeof deleteTopic>>>();
      vi.mocked(deleteTopic).mockReturnValueOnce(answer.promise);
      flushSync(() => button("Delete topic…")!.click());
      flushSync(() => button(`Delete ${topic.name}`)!.click());

      // The topic's sessions go first, and the gateway says so as they do.
      vi.mocked(getConversation).mockImplementation(async () => {
        throw new ApiError(404, "not_found", "Conversation missing");
      });
      onTestFinished(() => { vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id)); });
      const reads = vi.mocked(getConversation).mock.calls.length;
      signal({ type: "session_updated", session_id: "conv-2" });
      await vi.waitFor(() => expect(vi.mocked(getConversation).mock.calls.slice(reads)).toContainEqual(["conv-2"]));
      await new Promise((resolve) => setTimeout(resolve, 0));
      answer.resolve({
        conversations_deleted: 2, conversations_stopped: [], workflow_runs_stopped: [],
        folders_removed: [], folders_kept: [], changes_kept: [], schedules_deleted: [],
      });

      await vi.waitFor(() => expect(window.location.pathname).toBe("/settings/providers"));
      expect(document.body.textContent).not.toContain("moved to a new conversation draft");
      expect([...shelf.kept.keys()].filter((key) => key.startsWith("draft-text:"))).toEqual([]);
    });

    it.each([true, false])("ends a stopped turn whose messages went back to the queue, its ending heard: %s", async (heard) => {
      const signal = mockSessionSignal();
      await mountWith({});
      wsClient.onStatusChange.mock.lastCall![0]("connected");
      const receive = wsClient.onEvent.mock.lastCall![0];
      const input = { origin: "user" as const, client_id: "mine", thread_id: "root-1", content: "Held words" };
      receive({ type: "queued_message_sent", session_id: "conv-1", queued_id: "queued-1", message: {
        ...input, id: "msg-1", position: 2, turn_id: "turn-2", role: "user", parts: [],
        timestamp: sent.timestamp, turn_state: "pending",
      } });
      receive({ type: "queue_drained", session_id: "conv-1", turn_id: "turn-2", thread_id: "root-1", queued_ids: ["queued-1"] });
      await tick();

      const read = vi.mocked(getConversation);
      onTestFinished(() => { read.mockReset().mockImplementation(async (id) => detail(id)); });
      read.mockClear().mockImplementation(async (id) => ({
        ...detail(id), queued: [{ ...input, id: "queued-1", queued_at: sent.timestamp }],
      }));
      flushSync(() => button("Stop", sessionRegion)!.click());
      await vi.waitFor(() => expect(read).toHaveBeenCalled());
      if (heard) receive({ type: "cancelled", turn_id: "turn-2" });
      else signal();

      await vi.waitFor(() => expect(button("Send", sessionRegion)).toBeDefined());
      await vi.waitFor(() => expect(document.querySelector('[aria-label="Queued message"]')?.textContent).toContain("Held words"));
      await new Promise((resolve) => setTimeout(resolve, 20));
      expect(document.body.textContent).not.toContain("could not be loaded");
      expect(document.querySelector('[aria-label="Your message"]')?.textContent).not.toContain("Held words");
    });

    it("gives back a message, with its picture, that was stopped before the gateway held it", async () => {
      const shelf = await mountWith({
        "draft-pictures:conv-1": [{ id: "p-1", name: "plan.png", url: "data:image/png;base64,aGVsbG8=" }],
      });
      wsClient.onStatusChange.mock.lastCall![0]("connected");
      await sendDraft();
      const receive = wsClient.onEvent.mock.lastCall![0];
      const { client_id: clientId } = wsClient.send.mock.lastCall![0];
      receive({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1", client_id: clientId });
      await tick();
      // The answer to Stop comes back before the turn's own ending does.
      const reads = vi.mocked(getConversation).mock.calls.length;
      flushSync(() => button("Stop", sessionRegion)!.click());
      await vi.waitFor(() => expect(vi.mocked(getConversation).mock.calls.length).toBeGreaterThan(reads));
      receive({ type: "cancelled", turn_id: "turn-1" });

      const given = () => document.querySelector('[aria-label="Waiting message"]');
      await vi.waitFor(() => expect(given()?.textContent).toContain(
        "Your message was not sent, because its turn was stopped first.",
      ));
      expect(document.body.textContent).not.toContain("Some of this session could not be read");
      expect(given()!.textContent).toContain("First message");
      expect(given()!.querySelector("img")?.getAttribute("src")).toBe("data:image/png;base64,aGVsbG8=");
      expect(shelf.kept.get(`sent:${clientId}`)).toEqual(expect.objectContaining({
        content: "First message", attachments: [{ kind: "image_url", url: "data:image/png;base64,aGVsbG8=" }],
      }));
    });

    it("drops a message another tab deals with while the gateway is slow to answer for its conversation", async () => {
      const slow = Promise.withResolvers<ReturnType<typeof detail>>();
      vi.mocked(getConversation).mockImplementation((id: string) =>
        id === "conv-2" ? slow.promise : Promise.resolve(detail(id)));
      onTestFinished(() => { vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id)); });
      const shelf = await mountWith({
        "sent:slow": { ...sent, client_id: "slow", conversation_id: "conv-2", content: "Restored in tab 1", state: "returned", reason: "Refused." },
      });
      shelf.changeElsewhere("sent:slow", undefined);
      await tick();
      slow.resolve(detail("conv-2"));
      await slow.promise;
      await new Promise((resolve) => setTimeout(resolve, 0));
      await tick();
      expect(saysNotSentElsewhere()).toBe(false);
    });

    it("rescues the send inherited after a deleted session’s draft exactly once", async () => {
      Object.defineProperty(navigator, "locks", { configurable: true, value: lockManager() });
      onTestFinished(() => { Reflect.deleteProperty(navigator, "locks"); });
      const sender = openPage("original");
      const read = vi.mocked(getConversation);
      read.mockImplementation(async (id) => {
        if (id === "lost") throw new ApiError(404, "not_found", "Conversation missing");
        return detail(id);
      });
      onTestFinished(() => { read.mockImplementation(async (id) => detail(id)); });
      const shelf = await mountWith({
        "draft-text:lost": "Later draft",
        "sent:early": {
          ...sent, client_id: "early", conversation_id: "lost", content: "Before deletion",
          state: "waiting", page: "original", attachments: [{ kind: "image_url", url: "data:image/png;base64,AAAA" }],
        },
      });
      const draft = () => shelf.kept.get("draft-text:unstarted");
      await vi.waitFor(() => expect(draft()).toBe("Later draft"));
      sender.close();
      await vi.waitFor(() => expect(draft()).toBe("Later draft\n\nBefore deletion"));
      expect(shelf.kept.get("draft-pictures:unstarted")).toHaveLength(1);
      expect(shelf.kept.has("sent:early")).toBe(false);
    });

    it("reports a failed move from a deleted session and retries only what still needs moving", async () => {
      const signal = mockSessionSignal();
      const shelf = await mountWith({
        "draft-text:conv-2": "Keep this",
        "sent:mine": { ...sent, client_id: "mine", conversation_id: "conv-2", state: "written", content: "Used elsewhere" },
      });
      await vi.waitFor(() => expect(button("Open session")).toBeDefined());
      const read = vi.mocked(getConversation);
      read.mockImplementation(async (id) => {
        if (id === "conv-2") throw new ApiError(404, "not_found", "Conversation missing");
        return detail(id);
      });
      onTestFinished(() => { read.mockImplementation(async (id) => detail(id)); });
      shelf.together = () => Promise.resolve(false);
      signal({ type: "session_updated", session_id: "conv-2" });
      await vi.waitFor(() => expect(button("Retry move")).toBeDefined());
      expect(shelf.kept.has("draft-text:unstarted")).toBe(false);
      shelf.changeElsewhere("sent:mine", undefined);
      await vi.waitFor(() => expect(button("Open session")).toBeUndefined());
      delete shelf.together;
      flushSync(() => button("Retry move")!.click());
      expect(shelf.kept.get("draft-text:unstarted")).toBe("Keep this");
      expect(shelf.kept.has("draft-text:conv-2")).toBe(false);
    });

    it("reports a failed Clear and lets the person retry it", async () => {
      const shelf = await mountWith({
        "sent:mine": { ...sent, client_id: "mine", conversation_id: "conv-1", state: "written", content: "Try clearing me" },
      });
      await vi.waitFor(() => expect(button("Clear")).toBeDefined());
      shelf.together = () => Promise.resolve(false);
      flushSync(() => button("Clear")!.click());
      await vi.waitFor(() => expect(document.body.textContent).toContain("could not clear this message"));
      expect(shelf.kept.has("sent:mine")).toBe(true);
      delete shelf.together;
      flushSync(() => button("Clear")!.click());
      expect(shelf.kept.has("sent:mine")).toBe(false);
      expect(document.body.textContent).not.toContain("Try clearing me");
    });

    it("rescues a kept message at startup when its conversation was already deleted elsewhere", async () => {
      vi.mocked(getConversation).mockImplementation(async (id: string) => {
        if (id === "conv-gone") throw new ApiError(404, "not_found", "Conversation missing");
        return detail(id);
      });
      onTestFinished(() => { vi.mocked(getConversation).mockImplementation(async (id: string) => detail(id)); });

      const shelf = await mountWith({
        "sent:gone-at-startup": {
          ...sent,
          client_id: "gone-at-startup",
          conversation_id: "conv-gone",
          content: "Kept before conv-gone vanished",
          state: "returned",
          reason: "Gateway stopped.",
        },
      });

      await vi.waitFor(() => expect(document.body.textContent).toContain(
        "A message kept for a deleted session was moved to a new conversation draft.",
      ));
      expect(shelf.kept.has("sent:gone-at-startup")).toBe(false);
      flushSync(() => button("Open new conversation")!.click());
      await vi.waitFor(() => expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toContain(
        "Kept before conv-gone vanished",
      ));
    });

    it("drops a returned message and its notice when another tab removes it, without restoring it on open", async () => {
      const shelf = await mountWith({
        "sent:handled-in-tab-1": {
          ...sent,
          client_id: "handled-in-tab-1",
          conversation_id: "conv-2",
          content: "Already handled in tab 1",
          state: "returned",
          reason: "Model switched off.",
        },
      });
      await vi.waitFor(() => expect(saysNotSentElsewhere()).toBe(true));

      // Tab 1 opened conv-2, restored and sent/cleared the message, removing its sent: key.
      shelf.changeElsewhere("sent:handled-in-tab-1", undefined);
      await vi.waitFor(() => expect(saysNotSentElsewhere()).toBe(false));

      // Opening conv-2 in this tab must not restore the already-handled message.
      selectSession("Ledger migration");
      await vi.waitFor(() => expect(document.body.textContent).toContain("History of conv-2"));
      expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("");
    });
  });

  function mockSessionSignal() {
    const listeners: Array<(event: ServerEvent) => void> = [];
    vi.spyOn(workSurface, "openSharedWorkSurfaceChannel").mockReturnValue({
      onSignal: (handler) => { listeners.push(handler); },
      onReconnect: () => {},
      close: () => {},
    });
    return (event: ServerEvent = { type: "session_updated", session_id: "conv-1" }) => listeners.forEach((listener) =>
      listener(event),
    );
  }

  it.each([
    { sequence: "a refresh starts before the send", refreshBeforeSend: true, settleBeforeRefresh: false },
    { sequence: "a refresh starts after the send", refreshBeforeSend: false, settleBeforeRefresh: false },
    { sequence: "an older refresh returns after the turn settles", refreshBeforeSend: true, settleBeforeRefresh: true },
  ])("keeps the local request when $sequence", async ({ refreshBeforeSend, settleBeforeRefresh }) => {
    const signal = mockSessionSignal();
    await mountAppOnConversation();
    const getDetail = vi.mocked(getConversation);
    getDetail.mockClear();
    const { promise, resolve } = Promise.withResolvers<ReturnType<typeof detail>>();
    getDetail.mockReturnValue(promise);
    const requestText = () => Array.from(
      document.querySelectorAll('[aria-label="Your message"]'),
      (row) => row.textContent,
    ).join("\n");

    try {
      if (refreshBeforeSend) {
        signal();
        expect(getDetail).toHaveBeenCalledExactlyOnceWith("conv-1");
      }
      await sendDraft();
      await tick();
      expect(wsClient.send).toHaveBeenCalledWith(expect.objectContaining({
        type: "send_message", content: "First message",
      }));
      expect(requestText()).toContain("First message");
      if (!refreshBeforeSend) signal();
      if (settleBeforeRefresh) {
        const setStatus = wsClient.onStatusChange.mock.lastCall![0];
        const receive = wsClient.onEvent.mock.lastCall![0];
        setStatus("connected");
        receive({ type: "token", content: "The turn finished" });
        receive({ type: "turn_complete", turn_id: "turn-1" });
        setStatus("reconnecting");
        await tick();
        expect(document.querySelector('[aria-label="Assistant message"]')?.textContent)
          .toContain("The turn finished");
      }

      // The detail was read before the pending socket sent the request.
      resolve(detail("conv-1"));
      await promise;
      await tick();

      expect(requestText()).toContain("First message");
      expect(getDetail).toHaveBeenCalledTimes(refreshBeforeSend ? 1 : 0);
    } finally {
      getDetail.mockImplementation(async (id) => detail(id));
    }
  });

  it("refreshes a turn running in another tab until it settles", async () => {
    const signal = mockSessionSignal();
    await mountAppOnConversation();
    const initial = detail("conv-1");
    const running = {
      ...initial,
      messages: [{ ...initial.messages[0], content: "Sent from another tab", turn_state: "processing" as const }],
    };
    vi.mocked(getConversation)
      .mockResolvedValueOnce(running)
      .mockResolvedValueOnce({
        ...running,
        messages: [
          { ...running.messages[0], turn_state: "completed" },
          { role: "assistant", content: "Reply from the gateway", timestamp: "2026-08-29T10:00:02Z", turn_state: "completed" },
        ],
      });

    signal();
    await vi.waitFor(() => expect(document.querySelector('[aria-label="Your message"]')?.textContent)
      .toContain("Sent from another tab"));
    signal();
    await vi.waitFor(() => expect(document.querySelector('[aria-label="Assistant message"]')?.textContent)
      .toContain("Reply from the gateway"));
  });

  it.each([null, "alternate-model"])("creates a conversation in place with model choice %s", async (choice) => {
    vi.mocked(fetchSettings).mockResolvedValueOnce({
      ...emptySettings(),
      models: {
        "test-model": { provider_id: "local", model_id: "test-model", aliases: [] },
        "alternate-model": { provider_id: "local", model_id: "alternate-model", aliases: [] },
      },
      default_model: "test-model",
    });
    await mountAppOnConversation();
    button("Surfaces", sessionRegion)!.click();
    await vi.waitFor(() => {
      expect(button("Surfaces", sessionRegion)?.getAttribute("aria-pressed")).toBe("true");
    });

    vi.mocked(createConversation).mockResolvedValueOnce({ permission_preset: "workspace", ask_before_changes: false,
      id: "conv-new",
      agent_id: "gateway",
      agent_display_name: "Swage default",
      topic_id: topic.id,
      selected_model_id: choice,
      created_at: "2026-08-29T10:10:00Z",
      last_activity: "2026-08-29T10:10:00Z",
    });

    button("New session", sessionIndex)!.click();
    const picker = () => document.querySelector<HTMLSelectElement>(`${sessionRegion} select[aria-label="Model"]`);
    await vi.waitFor(() => expect(picker()?.value).toBe("test-model"));
    if (choice) {
      flushSync(() => {
        picker()!.value = choice;
        picker()!.dispatchEvent(new Event("change", { bubbles: true }));
      });
    }
    await sendDraft();

    await vi.waitFor(() => {
      expect(window.location.pathname).toBe("/conversations/conv-new");
    });
    expect(createConversation).toHaveBeenCalledWith(topic.id, choice, null, null, null);
    expect(wsClient.connect).toHaveBeenLastCalledWith("conv-new");
    expect(document.querySelector(surfacesPane)).not.toBeNull();
    expect(document.body.textContent).not.toContain("History of conv-1");
    expect(button("Surfaces", sessionRegion)?.getAttribute("aria-pressed")).toBe("true");
  });

  it("filters the session index by topic without changing the open session or its socket", async () => {
    const empty = { ...topic, id: "empty-topic", name: "Empty", slug: "empty" };
    vi.mocked(listTopics).mockResolvedValue([topic, empty]);
    await mountAppOnConversation();
    expect(sessionRow("Release checklist review")?.getAttribute("aria-current")).toBe("true");
    wsClient.connect.mockClear();
    wsClient.disconnect.mockClear();
    vi.mocked(getConversation).mockClear();

    const pendingRead = Promise.withResolvers<RecentSessionsEntry[]>();
    vi.mocked(listRecentSessions).mockReturnValueOnce(pendingRead.promise).mockResolvedValueOnce([]);
    changeSelection(document.querySelector<HTMLSelectElement>('select[aria-label="Show sessions from"]')!, empty.id);
    await vi.waitFor(() => {
      expect(listRecentSessions).toHaveBeenLastCalledWith(empty.id, false);
      expect(document.querySelector(`${sessionIndex} [role="status"]`)?.textContent).toBe("Loading sessions…");
      expect(sessionRow("Release checklist review")).toBeUndefined();
    });
    pendingRead.resolve([]);
    await vi.waitFor(() => {
      expect(document.querySelector(sessionIndex)?.textContent).toContain("No sessions in this topic yet.");
    });

    expect(document.querySelector(sessionRegion)?.textContent).toContain("History of conv-1");
    expect(button("Default", sessionRegion)).toBeDefined();
    expect(window.location.pathname).toBe("/conversations/conv-1");
    expect(wsClient.disconnect).not.toHaveBeenCalled();
    expect(wsClient.connect).not.toHaveBeenCalled();
    expect(getConversation).not.toHaveBeenCalled();
  });

  it("starts a session in the topic chosen in the draft when the first message is sent", async () => {
    const research = { ...topic, id: "topic-research", name: "Research", slug: "research" };
    vi.mocked(listTopics).mockResolvedValue([topic, research]);
    await mountAppOnConversation();
    button("New session", sessionIndex)!.click();

    const draftTopic = () => document.querySelector<HTMLSelectElement>("select#draft-topic");
    await vi.waitFor(() => expect(draftTopic()?.value).toBe(topic.id));
    changeSelection(draftTopic()!, research.id);
    await vi.waitFor(() => {
      expect(draftTopic()?.selectedOptions[0]?.textContent).toBe("Research");
      expect(window.location.pathname).toBe("/");
    });
    expect(createConversation).not.toHaveBeenCalled();
    expect(sessionRow("Release checklist review")).toBeDefined();
    expect(document.querySelector<HTMLSelectElement>('select[aria-label="Show sessions from"]')?.value).toBe("");

    vi.mocked(createConversation).mockResolvedValueOnce({
      ...detail("conv-research"),
      topic_id: research.id,
      permission_preset: "workspace", ask_before_changes: false,
    });
    await sendDraft();

    await vi.waitFor(() => {
      expect(window.location.pathname).toBe("/conversations/conv-research");
      expect(button("Research", sessionRegion)).toBeDefined();
    });
    expect(createConversation).toHaveBeenCalledExactlyOnceWith(research.id, null, null, null, null);
    expect(wsClient.connect).toHaveBeenLastCalledWith("conv-research");
  });

  it("starts a session under the topic's permissions until the person picks one, which a change of topic keeps", async () => {
    const research = { ...topic, id: "topic-research", name: "Research", slug: "research" };
    vi.mocked(listTopics).mockResolvedValue([topic, research]);
    vi.mocked(listEffectiveAgentDefinitions).mockImplementation(async (topicId) => [
      makeAgentDefinition("assistant", "built_in", {
        is_default: true,
        session_start: {
          permission_preset: topicId === research.id ? "takes_what_it_needs" : "workspace",
          ask_before_changes: false,
          sandbox_enabled: true,
        },
      }),
    ]);
    await mountAppOnConversation();
    button("New session", sessionIndex)!.click();

    const draftTopic = () => document.querySelector<HTMLSelectElement>("select#draft-topic")!;
    const permissions = () => document.querySelector<HTMLSelectElement>(`${sessionRegion} select[aria-label="Permissions"]`)!;
    await vi.waitFor(() => expect(permissions().value).toBe("workspace"));
    changeSelection(draftTopic(), research.id);
    await vi.waitFor(() => expect(permissions().value).toBe("takes_what_it_needs"));

    changeSelection(permissions(), "unrestricted_but_asks");
    await vi.waitFor(() => expect(permissions().value).toBe("unrestricted_but_asks"));
    changeSelection(draftTopic(), topic.id);
    await vi.waitFor(() => expect(draftTopic().value).toBe(topic.id));
    expect(permissions().value).toBe("unrestricted_but_asks");

    vi.mocked(createConversation).mockResolvedValueOnce({
      ...detail("conv-picked"),
      topic_id: topic.id,
      permission_preset: "unrestricted_but_asks",
      ask_before_changes: false,
    });
    await sendDraft();
    await vi.waitFor(() => expect(window.location.pathname).toBe("/conversations/conv-picked"));
    expect(createConversation).toHaveBeenCalledExactlyOnceWith(
      topic.id, null, null, null,
      { preset: "unrestricted_but_asks", ask_before_changes: false, confirmed: false },
    );

    // The next session starts from its topic again.
    button("New session", sessionIndex)!.click();
    await vi.waitFor(() => expect(permissions().value).toBe("workspace"));
  });

  it("does not install a delayed creation after selecting a session in another topic", async () => {
    const other = { ...topic, id: "topic-2", name: "Other", slug: "other" };
    vi.mocked(listTopics).mockResolvedValue([topic, other]);
    vi.mocked(listRecentSessions).mockResolvedValue([
      indexEntry(summaries[0]),
      indexEntry(summaries[1], { topic_id: other.id, topic_name: other.name }),
    ]);
    await mountAppOnConversation();
    let release!: (value: Awaited<ReturnType<typeof createConversation>>) => void;
    vi.mocked(createConversation).mockImplementationOnce(() => new Promise(resolve => { release = resolve; }));
    button("New session", sessionIndex)!.click();
    await sendDraft();
    await vi.waitFor(() => expect(createConversation).toHaveBeenCalled());
    vi.mocked(getConversation).mockResolvedValueOnce({ ...detail("conv-2"), agent_id: "gateway", agent_display_name: "Swage default", topic_id: other.id });
    selectSession("Ledger migration");
    await vi.waitFor(() => expect(window.location.pathname).toBe("/conversations/conv-2"));
    release({ permission_preset: "workspace", ask_before_changes: false,  id: "late", topic_id: topic.id, agent_id: "gateway", agent_display_name: "Swage default", selected_model_id: null, created_at: "", last_activity: "" });
    await new Promise(resolve => setTimeout(resolve, 20));
    expect(window.location.pathname).toBe("/conversations/conv-2");
    expect(document.body.textContent).toContain("History of conv-2");
    expect(button("Other", sessionRegion)).toBeDefined();
    expect(sessionRow("Ledger migration")?.getAttribute("aria-current")).toBe("true");
  });

  it("does not install a delayed creation after selecting another session in the same topic", async () => {
    await mountAppOnConversation();
    let release!: (value: Awaited<ReturnType<typeof createConversation>>) => void;
    vi.mocked(createConversation).mockImplementationOnce(() => new Promise(resolve => { release = resolve; }));
    button("New session", sessionIndex)!.click();
    await sendDraft();
    await vi.waitFor(() => expect(createConversation).toHaveBeenCalled());
    selectSession("Ledger migration");
    await vi.waitFor(() => expect(window.location.pathname).toBe("/conversations/conv-2"));
    release({ id: "late", topic_id: topic.id, agent_id: "gateway", agent_display_name: "Swage default", selected_model_id: null, permission_preset: "workspace", ask_before_changes: false, created_at: "", last_activity: "" });
    await new Promise(resolve => setTimeout(resolve, 20));
    expect(window.location.pathname).toBe("/conversations/conv-2");
    expect(document.body.textContent).toContain("History of conv-2");
    expect(sessionRow("Ledger migration")?.getAttribute("aria-current")).toBe("true");
  });

  it("sends a new session's first message to that session when New session is pressed straight after Send", async () => {
    await mountAppOnConversation();
    let release!: (value: Awaited<ReturnType<typeof createConversation>>) => void;
    vi.mocked(createConversation).mockImplementationOnce(() => new Promise(resolve => { release = resolve; }));
    button("New session", sessionIndex)!.click();
    await sendDraft();
    await vi.waitFor(() => expect(createConversation).toHaveBeenCalled());
    // The session is still being made when the person starts the next one.
    button("New session", sessionIndex)!.click();
    await tick();
    wsClient.send.mockClear();
    release({ id: "late", topic_id: topic.id, agent_id: "gateway", agent_display_name: "Swage default", selected_model_id: null, permission_preset: "workspace", ask_before_changes: false, created_at: "", last_activity: "" });

    // The message goes to the session it was sent in, over that session's connection.
    await vi.waitFor(() => expect(wsClient.send).toHaveBeenCalledWith(
      expect.objectContaining({ type: "send_message", content: "First message" }),
    ));
    expect(wsClient.connect).toHaveBeenCalledWith("late");
    // The person is still where they went, and the box there is theirs to write in.
    expect(window.location.pathname).toBe("/");
    await vi.waitFor(() => expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe(""));
    expect(createConversation).toHaveBeenCalledOnce();
  });

  it("gives a first message back in its own session, and says so, where it could not be sent after the person moved on", async () => {
    await mountAppOnConversation();
    let release!: (value: Awaited<ReturnType<typeof createConversation>>) => void;
    vi.mocked(createConversation).mockImplementationOnce(() => new Promise(resolve => { release = resolve; }));
    button("New session", sessionIndex)!.click();
    await sendDraft();
    await vi.waitFor(() => expect(createConversation).toHaveBeenCalled());
    button("New session", sessionIndex)!.click();
    await tick();
    wsClient.send.mockClear();
    release({ id: "late", topic_id: topic.id, agent_id: "gateway", agent_display_name: "Swage default", selected_model_id: null, permission_preset: "workspace", ask_before_changes: false, created_at: "", last_activity: "" });
    await vi.waitFor(() => expect(wsClient.send).toHaveBeenCalledWith(expect.objectContaining({ type: "send_message" })));
    const sentAs = wsClient.send.mock.lastCall![0].client_id;

    // The gateway will not take it.
    wsClient.onEvent.mock.lastCall![0]({
      type: "message_refused", client_id: sentAs, code: "request_failed",
      message: "The chosen model is switched off in Settings.",
    });

    // The person is told where they are, by the message's own words: the session has no name yet.
    await vi.waitFor(() => expect(document.body.textContent).toContain(
      "A message you sent in another session was not sent: “First message”.",
    ));
    expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("");
    flushSync(() => button("Open session")!.click());
    await vi.waitFor(() => expect(window.location.pathname).toBe("/conversations/late"));
    await vi.waitFor(() => expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("First message"));
    expect(document.body.textContent).toContain("The chosen model is switched off in Settings.");
  });

  it("says that a first message was not sent where its session could not be made after the person moved on", async () => {
    await mountAppOnConversation();
    let fail!: (reason: unknown) => void;
    vi.mocked(createConversation).mockImplementationOnce(() => new Promise((_resolve, reject) => { fail = reject; }));
    button("New session", sessionIndex)!.click();
    await sendDraft();
    await vi.waitFor(() => expect(createConversation).toHaveBeenCalled());
    button("New session", sessionIndex)!.click();
    await tick();
    fail(new ApiError(422, "validation_error", "Choose an available agent"));

    // One notice says why no session was made, that the message did not go, and where it is.
    await vi.waitFor(() => expect(document.querySelector('.toast[role="alert"]')?.textContent).toContain(
      "Could not create session: Choose an available agent. Your message was not sent. It is still in the message box of a new session.",
    ));
    expect(document.querySelector<HTMLTextAreaElement>(composer)!.value).toBe("First message");
    expect(wsClient.send).not.toHaveBeenCalledWith(expect.objectContaining({ type: "send_message" }));
  });

  it("does not install a session created for a chosen file after the person has moved on", async () => {
    await mountAppOnConversation();
    let release!: (value: Awaited<ReturnType<typeof createConversation>>) => void;
    vi.mocked(createConversation).mockImplementationOnce(() => new Promise(resolve => { release = resolve; }));
    button("New session", sessionIndex)!.click();
    await tick();
    const input = document.querySelector<HTMLInputElement>('input[type="file"][aria-label="Attach images or files"]')!;
    Object.defineProperty(input, "files", { configurable: true, value: [new File(["notes"], "notes.txt", { type: "text/plain" })] });
    flushSync(() => input.dispatchEvent(new Event("change", { bubbles: true })));
    await vi.waitFor(() => expect(createConversation).toHaveBeenCalled());
    selectSession("Ledger migration");
    await vi.waitFor(() => expect(window.location.pathname).toBe("/conversations/conv-2"));
    release({ id: "late", topic_id: topic.id, agent_id: "gateway", agent_display_name: "Swage default", selected_model_id: null, permission_preset: "workspace", ask_before_changes: false, created_at: "", last_activity: "" });
    await new Promise(resolve => setTimeout(resolve, 20));
    expect(window.location.pathname).toBe("/conversations/conv-2");
    expect(document.body.textContent).toContain("History of conv-2");
    expect(wsClient.connect).not.toHaveBeenCalledWith("late");
    expect(createMaterial).not.toHaveBeenCalled();
  });

  it("shows a structured creation error while keeping the conversation usable", async () => {
    await mountAppOnConversation();
    vi.mocked(createConversation).mockRejectedValueOnce(new ApiError(422, "validation_error", "Choose an available agent"));
    button("New session", sessionIndex)!.click();
    await sendDraft();
    await vi.waitFor(() => {
      expect(document.querySelector('[role="alert"]')?.textContent ?? "").toContain("Could not create session: Choose an available agent");
    });
    expect(document.querySelector<HTMLTextAreaElement>(composer)?.value).toBe("First message");
    expect(window.location.pathname).toBe("/");
  });

  it("reports a failed selection locally and retains the existing conversation", async () => {
    await mountAppOnConversation();
    vi.mocked(getConversation).mockRejectedValueOnce(new ApiError(404, "not_found", "Conversation missing"));
    selectSession("Ledger migration");
    await vi.waitFor(() => {
      expect(document.querySelector('[role="alert"]')?.textContent ?? "").toContain("Could not open session: Conversation missing");
    });
    expect(document.querySelector(sessionRegion)?.textContent).toContain("History of conv-1");
    expect(sessionRow("Release checklist review")?.getAttribute("aria-current")).toBe("true");
    expect(window.location.pathname).toBe("/conversations/conv-1");
    expect(document.body.textContent).not.toContain("The gateway did not answer");
    expect(document.querySelector(composer)).not.toBeNull();
  });

  it("keeps a deep-link server error local instead of declaring the gateway unreachable", async () => {
    window.history.replaceState({}, "", "/conversations/unavailable");
    vi.mocked(getConversation).mockRejectedValueOnce(new ApiError(503, "internal_error", "Conversation temporarily unavailable"));
    component = mount(App, { target: document.body });
    await vi.waitFor(() => {
      expect(document.querySelector('[role="alert"]')?.textContent ?? "").toContain("Could not open session: Conversation temporarily unavailable");
    });
    expect(document.body.textContent).not.toContain("The gateway did not answer");
    expect(document.querySelector(`${sessionRegion} h1`)?.textContent).toBe("New session");
    expect(document.querySelector(composer)).not.toBeNull();
    expect(window.location.pathname).toBe("/");
  });

  it("routes a workflow run URL into the run view and requests that run", async () => {
    window.history.replaceState({}, "", "/workflow-runs/run-route");
    const fetch = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(
        JSON.stringify({
          run: { id: "run-route", script_name: "Nightly ledger review", state: "running", interruptions: [] },
          journal: [],
          holds: [],
        }),
        { status: 200 },
      ),
    );
    component = mount(App, { target: document.body });

    await vi.waitFor(() => {
      expect(document.querySelector("main h2")?.textContent).toBe("Nightly ledger review");
    });
    expect(fetch).toHaveBeenCalledExactlyOnceWith("/api/workflow-runs/run-route", { method: "GET" });
  });
  function runResponse(id: string, state = "running") {
    const ended = ["completed", "failed", "cancelled"].includes(state);
    return new Response(JSON.stringify({ run: { id, state, interruptions: [], created_at: "2026-09-02T10:00:00Z", terminal_account: ended ? { ending: state === "failed" ? { ending: "threw", error: "timer threw" } : state === "cancelled" ? { ending: "cancelled" } : { ending: "returned" }, workers: { done: [], failed: [], cut_short: [], unsettled: [] }, settled_at: "2026-09-02T10:05:00Z" } : null }, journal: [], holds: [] }), { status: 200 });
  }

  function openRunView(id: string) {
    vi.useFakeTimers();
    window.history.replaceState({}, "", `/workflow-runs/${id}`);
    component = mount(App, { target: document.body });
    flushSync();
    // Connect the shared signal socket while the shell is still initialising.
    latestWs().simulateOpen();
  }

  it("refreshes an open run on its change signal and catches up on reconnect", async () => {
    const fetch = vi.spyOn(globalThis, "fetch")
      .mockImplementationOnce(async () => runResponse("live"))
      .mockImplementationOnce(async () => runResponse("live", "parked"))
      .mockImplementationOnce(async () => runResponse("live", "completed"));
    openRunView("live");
    await vi.advanceTimersByTimeAsync(0);
    expect(document.querySelector(".run .state")?.textContent).toBe("running");

    const socket = latestWs();
    socket.simulateMessage({ type: "workflow_run_updated", run_id: "another-run" });
    await vi.advanceTimersByTimeAsync(10_000);
    expect(fetch).toHaveBeenCalledTimes(1);

    socket.simulateMessage({ type: "workflow_run_updated", run_id: "live" });
    await vi.advanceTimersByTimeAsync(0);
    expect(document.querySelector(".run .state")?.textContent).toBe("parked");

    socket.simulateUnexpectedClose();
    await vi.advanceTimersByTimeAsync(1000);
    const replacement = latestWs();
    expect(replacement).not.toBe(socket);
    replacement.simulateOpen();
    await vi.advanceTimersByTimeAsync(0);
    expect(document.querySelector(".ending-line")?.textContent).toBe("Returned");
    expect(fetch).toHaveBeenCalledTimes(3);
  });

  it("follows worker waits on the open board when the rest of the run is quiet", async () => {
    const scroll = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "scrollIntoView");
    HTMLElement.prototype.scrollIntoView = vi.fn();
    onTestFinished(() => {
      if (scroll) Object.defineProperty(HTMLElement.prototype, "scrollIntoView", scroll);
      else Reflect.deleteProperty(HTMLElement.prototype, "scrollIntoView");
    });
    let turn_state: TurnState = "pending";
    let available = true;
    const run_id = "proofs";
    const board = (): WorkflowBoard => ({
      ended: false,
      directory: { run_id, addressed_turns: "next_turn", members: [
        { id: "me", address: "operator", responsibility: "Ask", role: { kind: "operator" }, available: true },
        ...["writer", "checker"].map(id => ({
          id, address: id, responsibility: id, available, role: { kind: "worker" as const, worker_id: id },
        })),
      ] },
      followers: [],
      posts: [{
        run_id, id: "proof", seq: 1, author_id: "me", source: { surface: "operator" },
        posted_at: "2026-12-30T00:00:00Z",
        post: { request_id: "ask", destination: { kind: "open", title: "Proof" }, body: "Ready for print?",
          addressed: [{ kind: "question", member_id: "writer" }, { kind: "question", member_id: "checker" }] },
      }],
      deliveries: [
        { run_id, member_id: "writer", post_id: "proof", reason: "question",
          delivery: { kind: "sent", turn_id: "write", turn_state, joined: true, notice_only: false } },
        { run_id, member_id: "checker", post_id: "proof", reason: "question",
          delivery: { kind: "unconfirmed", turn_id: "check", turn_state, via: "adapter" } },
      ],
    });
    vi.spyOn(globalThis, "fetch").mockImplementation(async url => String(url).endsWith("/board")
      ? Response.json(board())
      : Response.json({ ...await runResponse(run_id).json(), has_board: true }));
    openRunView("proofs#board/asked");
    const receipts = async (text: string) => {
      await vi.advanceTimersByTimeAsync(0);
      const rows = [...document.querySelectorAll("#board p.meta")];
      for (const address of ["writer", "checker"]) {
        const row = rows.find(row => row.textContent?.includes(address))!;
        expect(row.textContent).toContain(text);
        expect(row.textContent).toContain(address === "writer" ? "Full post sent" : "wasn’t confirmed");
        expect(row.textContent?.includes("No answer yet")).toBe(available);
        expect(row.classList.contains("missed")).toBe(address === "checker");
      }
    };
    await receipts("Waiting to start");
    const update = () => latestWs().simulateMessage({ type: "workflow_run_updated", run_id });
    for (const [state, text] of [
      ["processing", "Still working"], ["awaiting_approval", "Waiting for approval"],
      ["processing", "Still working"],
      ["delegating", "Waiting for a helper"], ["completed", "Turn finished"],
    ] as const) {
      turn_state = state;
      update();
      await receipts(text);
    }
    available = false;
    update();
    await receipts("Worker closed without answering");
  });

  it("recovers a failed terminal refresh without another signal", async () => {
    const fetch = vi.spyOn(globalThis, "fetch")
      .mockImplementationOnce(async () => runResponse("recovering"))
      .mockImplementationOnce(async () => new Response("Unavailable", { status: 503 }))
      .mockImplementationOnce(async () => runResponse("recovering", "completed"));
    openRunView("recovering");
    await vi.advanceTimersByTimeAsync(0);
    expect(document.querySelector(".run .state")?.textContent).toBe("running");

    latestWs().simulateMessage({ type: "workflow_run_updated", run_id: "recovering" });
    await vi.advanceTimersByTimeAsync(0);
    expect(document.querySelector('.run [role="alert"]')?.textContent).toContain("Unavailable");
    await vi.advanceTimersByTimeAsync(999);
    expect(fetch).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(1);
    expect(document.querySelector(".ending-line")?.textContent).toBe("Returned");
    await vi.advanceTimersByTimeAsync(30_000);
    expect(fetch).toHaveBeenCalledTimes(3);
  });

  it("rereads after a run signal received during an outstanding read", async () => {
    const firstRead = Promise.withResolvers<Response>();
    const fetch = vi.spyOn(globalThis, "fetch")
      .mockReturnValueOnce(firstRead.promise)
      .mockImplementationOnce(async () => runResponse("in-flight", "cancelled"));
    openRunView("in-flight");
    await vi.advanceTimersByTimeAsync(0);
    expect(fetch).toHaveBeenCalledTimes(1);

    const socket = latestWs();
    socket.simulateMessage({ type: "workflow_run_updated", run_id: "in-flight" });
    socket.simulateMessage({ type: "lagged", dropped: 1 });
    expect(fetch).toHaveBeenCalledTimes(1);
    firstRead.resolve(runResponse("in-flight"));
    await vi.advanceTimersByTimeAsync(0);
    expect(document.querySelector(".ending-line")?.textContent).toBe("Cancelled");
    expect(fetch).toHaveBeenCalledTimes(2);
  });

  it("releases the run subscription and ignores a pending read when leaving the route", async () => {
    const openChannel = workSurface.openSharedWorkSurfaceChannel;
    const subscribe = vi.spyOn(workSurface, "openSharedWorkSurfaceChannel").mockImplementation(() => {
      const subscription = openChannel();
      vi.spyOn(subscription, "close");
      return subscription;
    });
    const pendingRead = Promise.withResolvers<Response>();
    let runSubscription: workSurface.WorkSurfaceChannel | undefined;
    const fetch = vi.spyOn(globalThis, "fetch")
      .mockImplementationOnce(async () => {
        // The run view registers its subscription before starting its first GET.
        runSubscription = subscribe.mock.results.at(-1)?.value;
        return runResponse("leaving");
      })
      .mockReturnValueOnce(pendingRead.promise);
    openRunView("leaving");
    await vi.advanceTimersByTimeAsync(0);
    expect(document.querySelector(".run .state")?.textContent).toBe("running");
    expect(runSubscription?.close).not.toHaveBeenCalled();

    const update = { type: "workflow_run_updated", run_id: "leaving" };
    const socket = latestWs();
    socket.simulateMessage(update);
    socket.simulateMessage(update);
    expect(fetch).toHaveBeenCalledTimes(2);

    window.history.pushState({}, "", "/");
    window.dispatchEvent(new PopStateEvent("popstate"));
    await vi.advanceTimersByTimeAsync(0);
    expect(document.querySelector(".workflow-run")).toBeNull();
    expect(runSubscription?.close).toHaveBeenCalledOnce();
    expect(socket.readyState).toBe(MockWebSocket.OPEN);

    socket.simulateMessage(update);
    pendingRead.resolve(runResponse("leaving", "completed"));
    await vi.advanceTimersByTimeAsync(0);
    expect(document.querySelector(".workflow-run")).toBeNull();
    expect(fetch).toHaveBeenCalledTimes(2);

    await unmount(component!);
    component = undefined;
    expect(socket.readyState).toBe(MockWebSocket.CLOSED);
  });

  it.each([
    ["launching conversation", "Parent session", "parent-session"],
    ["terminal worker", "Recorded worker", "worker-session"],
    ["worker detail", "Worker session", "worker-session"],
    ["earlier attempt", "Attempt 1 session", "earlier-session"],
  ])("opens the %s from a run page as its conversation", async (_label, linkLabel, sessionId) => {
    window.history.replaceState({}, "", "/workflow-runs/linked-run");
    const returned = JSON.parse(await runResponse("linked-run", "completed").text());
    returned.run.dispatching_session_id = "parent-session";
    returned.run.terminal_account.workers.done = [{ journal_entry_id: "entry-worker", seq: 0, label: "Recorded worker", redispatch_causes: [] }];
    returned.journal = [{ id: "entry-worker", kind: "agent_call", status: "completed", agent_call: {
      session_id: "worker-session", termination: { termination: "settled" },
      usage: { availability: "unavailable", reason: "provider_reported_no_usage" },
      dispatch: { prompt: "Recorded prompt", grants: null, attempts: [
        { cause: { cause: "first" }, opened_at: "2026-09-02T10:00:00Z", model: "earlier-model", effort: "low", session_id: "earlier-session", turn_id: "earlier-turn" },
        { cause: { cause: "after_interruption" }, opened_at: "2026-09-02T10:01:00Z", model: "later-model", effort: "high", session_id: "worker-session", turn_id: "worker-turn" },
      ] }, provider_rounds: [],
    } }];
    vi.spyOn(globalThis, "fetch").mockImplementation(async () => new Response(JSON.stringify(returned), { status: 200 }));
    component = mount(App, { target: document.body });
    const link = () => textControl<HTMLAnchorElement>("main a[href]", linkLabel);
    await vi.waitFor(() => expect(link()?.getAttribute("href")).toBe(`/conversations/${sessionId}`));
    link()!.click();
    await vi.waitFor(() => expect(document.querySelector(sessionRegion)?.textContent).toContain(`History of ${sessionId}`));
    expect(window.location.pathname).toBe(`/conversations/${sessionId}`);
    expect(getConversation).toHaveBeenCalledWith(sessionId);
    expect(wsClient.connect).toHaveBeenCalledWith(sessionId);
    expect(document.querySelector(".workflow-run")).toBeNull();
  });

  it("returns to an already selected launching conversation from Activity", async () => {
    await mountAppOnConversation();
    // The destination selection must work even if the Activity read fails.
    vi.spyOn(operatorApi, "fetchOperatorOverview").mockRejectedValue(new Error("operator service unavailable"));
    button("Activity", places)!.click();
    await vi.waitFor(() => expect(button("Activity", places)?.getAttribute("aria-current")).toBe("page"));
    window.history.pushState({}, "", "/workflow-runs/existing-parent");
    vi.spyOn(globalThis, "fetch").mockImplementation(async () => {
      const returned = JSON.parse(await runResponse("existing-parent", "completed").text());
      returned.run.dispatching_session_id = "conv-1";
      return new Response(JSON.stringify(returned), { status: 200 });
    });
    window.dispatchEvent(new PopStateEvent("popstate"));
    const link = () => textControl<HTMLAnchorElement>("main a[href]", "Parent session");
    await vi.waitFor(() => expect(link()?.getAttribute("href")).toBe("/conversations/conv-1"));
    link()!.click();
    await vi.waitFor(() => expect(document.querySelector(sessionRegion)?.textContent).toContain("History of conv-1"));
    expect(window.location.pathname).toBe("/conversations/conv-1");
    expect(button("Sessions", places)?.getAttribute("aria-current")).toBe("page");
  });

});
