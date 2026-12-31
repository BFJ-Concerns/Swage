// @vitest-environment jsdom
/** Behavioural coverage for the shell: its places, sessions, surfaces, and settings. */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { createClassComponent } from "svelte/legacy";
import AppLayout from "../components/AppLayout.svelte";
import { ApiError } from "../api/error";
import { parseRoute } from "../router";
import type { ConversationStore } from "../stores/conversations";
import type { ConnectionStore } from "../stores/connection";
import type { TopicStore } from "../stores/topics";
import type { StreamingStore } from "../stores/streaming";
import type { SurfacesStore } from "../stores/surfaces";
import { createSurfaceDrafts } from "../stores/surface-drafts";
import type { MessageView, Topic } from "../types";
import type { EffectiveAgentDefinitionResponse } from "../protocol/EffectiveAgentDefinitionResponse";
import type { RecentSession } from "../protocol/RecentSession";
import type { RecentSessionsEntry } from "../protocol/RecentSessionsEntry";
import {
  makeConversationDetail,
  makeConversationSummary,
} from "./fixtures/conversations";

import * as generated from "../protocol/client";
import * as operatorApi from "../api/operator";
import * as sessionsApi from "../api/sessions";

// The shell's host-sandbox notice reads its own route; these tests count
// the reads their subject makes, so it answers from here.
vi.mock("../protocol/client", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../protocol/client")>()),
  listBrowserPages: vi.fn(),
  viewBrowserPage: vi.fn(),
  closeBrowserPage: vi.fn(),
  hostSandbox: vi.fn(async () => ({ sandbox_enabled: true })),
  listLoginRequests: async () => ({ requests: [] }),
  listAgentQuestions: async () => ({ questions: [] }),
}));

vi.mock("../api/gateway-socket", () => import("./fixtures/gateway-socket"));

vi.mock("../api/sessions", () => ({
  listRecentSessions: vi.fn(async () => []),
}));

vi.mock("../api/operator", () => ({
  fetchOperatorOverview: vi.fn(),
  approvePendingAction: vi.fn(),
  rejectPendingAction: vi.fn(),
  listSchedules: vi.fn(async () => ({ schedules: [] })),
  triggerSchedule: vi.fn(),
  pauseSchedule: vi.fn(),
  resumeSchedule: vi.fn(),
  updateSchedule: vi.fn(),
  deleteSchedule: vi.fn(),
  fetchScheduleRuns: vi.fn(),
}));

type MountedComponent = ReturnType<typeof mount>;

function mockConversationStore(): ConversationStore {
  return {
    get conversations() {
      return [];
    },
    get activeConversation() {
      return null;
    },
    get isLoading() {
      return false;
    },
    loadConversations: async () => {},
    selectConversation: async () => {},
    createConversation: async () => {},
    deleteConversation: async () => {},
    appendOptimisticUserMessage: () => {},
    appendAssistantMessage: () => {},
    appendRecordedMessage: () => {},
    appendQueuedMessage: () => {},
    clearQueuedMessages: () => {},
    clearActiveConversation: () => {},
    refreshActiveConversation: async () => {},
  };
}

function mockConversationStoreWithMessages(
  messages: MessageView[],
): ConversationStore {
  const detail = makeConversationDetail({ topic_id: "default", messages });
  return {
    ...mockConversationStore(),
    get activeConversation() {
      return detail;
    },
  };
}

function mockConversationStoreWithSessions(
  previews: string[],
  activeIndex: number,
): ConversationStore {
  const summaries = previews.map((preview, index) =>
    makeConversationSummary({
      id: `conv-${index + 1}`,
      opening_message: preview,
    }),
  );
  const active = makeConversationDetail({
    id: summaries[activeIndex].id,
    topic_id: "default",
  });
  return {
    ...mockConversationStore(),
    get conversations() {
      return summaries;
    },
    get activeConversation() {
      return active;
    },
  };
}

function mockSurfacesStore(): SurfacesStore {
  const surface = {
    id: "surface-1",
    shape_only: false,
    session_id: "conv-1",
    title: "Release checklist",
    created_at: "2026-08-29T10:00:00Z",
    updated_at: "2026-08-29T10:00:00Z",
    modules: [
      {
        id: "module-1",
        kind: "document",
        position: 0,
        source: "Ship the gateway",
        revision: 0,
        updated_at: "2026-08-29T10:00:00Z",
        annotations: [],
      },
    ],
  };
  return {
    get surfaces() {
      return [
        {
          id: surface.id,
          title: surface.title,
          updated_at: surface.updated_at,
        },
      ];
    },
    get activeSurface() {
      return surface;
    },
    get library() {
      return [];
    },
    listRead: "read",
    selectedSurfaceId: surface.id,
    activeRead: "read",
    libraryRead: "read",
    drafts: createSurfaceDrafts(),
    saveToLibrary: async () => {},
    loadSurfaces: async () => {},
    openSurface: async () => {},
    closeSurface: () => {},
    createSurface: async () => surface,
    refreshLibrary: async () => {},
    writeModule: async () => ({ outcome: "written", module: surface.modules[0]! }),
    deleteModule: async () => {},
    restoreModule: async () => {},
    moveModule: async () => {},
    annotate: async () => {},
    updateAnnotation: async () => {},
    renameSurface: async () => {},
    resolveAnnotation: async () => {},
    removeAnnotation: async () => {},
    restoreAnnotation: async () => {},
    stopListening: () => {},
  };
}

function mockConnectionStore(): ConnectionStore {
  return {
    get status() {
      return "disconnected" as const;
    },
    get errorMessage() {
      return null;
    },
    hasLocalStream: () => false,
    connectTo: () => {},
    disconnect: () => {},
    sendMessage: () => {},
    onServerEvent: () => {},
  };
}

function mockStreamingStore(): StreamingStore {
  return {
    get isStreaming() {
      return false;
    },
    get activeTurnGeneration() {
      return 0;
    },
    get parts() {
      return [];
    },
    get streamedContent() {
      return "";
    },
    get turnError() {
      return null;
    },
    get turnStartedAt() {
      return null;
    },
    get activeToolCalls() {
      return [];
    },
    get providerRetry() {
      return null;
    },
    get pendingApproval() {
      return null;
    },
    get turnAwaitingAnswer() {
      return false;
    },
    handleServerEvent: () => {},
    startTurn: () => {},
    cancelTurn: async () => {},
    clearConnectionError: () => {},
    awaitQuestionReplay: () => {},
    reconcileAfterReconnect: () => {},
  };
}

function mockTopicStore(
  hasCurrentTopic = true,
  topicId = "default",
): TopicStore {
  const topic = {
    id: topicId,
    name: topicId,
    description: "",
    slug: topicId,
    created_at: "",
  };

  return {
    general: null,
    get topics() {
      return hasCurrentTopic ? [topic] : [];
    },
    get currentTopic() {
      return hasCurrentTopic ? topic : null;
    },
    get isLoading() {
      return false;
    },
    loadTopics: async () => {},
    selectTopic: async () => {},
    closeTopic: () => {},
    createTopic: async () => {},
    deleteTopic: async () => ({
      conversations_deleted: 0, conversations_stopped: [], workflow_runs_stopped: [],
      folders_removed: [], folders_kept: [], changes_kept: [], schedules_deleted: [],
    }),
  };
}


function topicNamed(id: string): Topic {
  return { id, name: id, description: "", slug: id, created_at: "" };
}

/** A topic store listing `topics`, with `current` (or none) in scope. */
function topicStoreWith(topics: Topic[], current: Topic | null): TopicStore {
  return {
    ...mockTopicStore(),
    get topics() {
      return topics;
    },
    get currentTopic() {
      return current;
    },
  };
}

function agentDefinition(
  overrides: Partial<EffectiveAgentDefinitionResponse> & { id: string; display_name: string },
): EffectiveAgentDefinitionResponse {
  return {
    description: "",
    instructions: "",
    model_id: null,
    tool_permissions: null,
    skills: [],
    output_schema: null,
    output_max_retries: null,
    light_work: false,
    is_builtin: false,
    selectable: true,
    source_scope: "global",
    ...overrides,
  };
}

function recentSession(overrides: Partial<RecentSession> = {}): RecentSession {
  return {
    id: "conv-1",
    topic_id: "default",
    topic_name: "default",
    agent_id: "gateway",
    agent_display_name: "Swage default",
    origin: { kind: "direct" },
    created_at: "2026-08-29T10:00:00Z",
    last_activity: "2026-08-29T10:00:00Z",
    opening_message: "Release checklist review",
    has_interrupted_turn: false,
    has_running_turn: false,
    awaiting_approval: false,
    ...overrides,
  };
}

function listedSessions(sessions: RecentSession[]): RecentSessionsEntry[] {
  return sessions.map((session) => ({
    source: { kind: "conversation", session },
    last_activity: session.last_activity,
    automated: [],
  }));
}

/** Lets the session index's read of the list settle into the page. */
async function settle(): Promise<void> {
  await vi.waitFor(() => {
    expect(document.querySelector('[aria-label="Sessions"] [role="status"]')).toBeNull();
  });
  flushSync();
}

interface MountOptions {
  hasCurrentTopic?: boolean;
  topicStore?: TopicStore;
  // A session about to start: the composer is open in this scope.
  // Defaults to a pending start in the mock topic.
  pendingStart?: { topicId: string | null; agentId: string | null } | null;
  onStartSession?: (choice: { topicId: string | null; agentId: string | null }) => void;
  onCreateTopic?: (name: string) => Promise<string>;
  onNavigate?: (path: string) => void;
  routePath?: string;
  agentDefinitions?: EffectiveAgentDefinitionResponse[];
  modelOptions?: string[];
  streamingStore?: StreamingStore;
  conversationStore?: ConversationStore;
  onNewConversation?: () => void;
  surfacesStore?: SurfacesStore;
  surfacesOpen?: boolean;
  onSetSurfacesOpen?: (open: boolean) => void;
}

function mountLayout(options: MountOptions = {}): MountedComponent {
  return mount(AppLayout, {
    target: document.body,
    props: {
      conversationStore: options.conversationStore ?? mockConversationStore(),
      connectionStore: mockConnectionStore(),
      streamingStore: options.streamingStore ?? mockStreamingStore(),
      topicStore: options.topicStore ?? mockTopicStore(options.hasCurrentTopic ?? true),
      pendingStart:
        options.pendingStart === undefined
          ? {
              topicId: (options.hasCurrentTopic ?? true) ? "default" : null,
              agentId: null,
            }
          : options.pendingStart,
      onStartSession: options.onStartSession,
      onCreateTopic: options.onCreateTopic,
      onRetry: () => {},
      onNavigate: options.onNavigate,
      route: options.routePath ? parseRoute(options.routePath) : undefined,
      agentDefinitions: options.agentDefinitions ?? [],
      modelOptions: options.modelOptions,
      onNewConversation: options.onNewConversation,
      surfacesStore: options.surfacesStore,
      surfacesOpen: options.surfacesOpen,
      onSetSurfacesOpen: options.onSetSurfacesOpen,
    },
  });
}

function buttonNamed(name: string, within: ParentNode = document): HTMLButtonElement {
  const button = Array.from(within.querySelectorAll("button")).find(
    (candidate) =>
      candidate.getAttribute("aria-label") === name ||
      candidate.textContent?.trim() === name,
  );
  if (!(button instanceof HTMLButtonElement)) {
    throw new Error(`Button "${name}" was not rendered`);
  }
  return button;
}

/** A place on the shell's rail: Sessions, Activity, Schedules or Settings. */
function placeButton(label: string): HTMLButtonElement {
  const rail = document.querySelector('nav[aria-label="Places"]');
  if (!rail) throw new Error("The rail of places was not rendered");
  return buttonNamed(label, rail);
}

function settingsLink(label: string): HTMLAnchorElement {
  const index = document.querySelector('nav[aria-label="Settings pages"]');
  const link = Array.from(index?.querySelectorAll("a") ?? []).find(
    (candidate) => candidate.textContent?.trim() === label,
  );
  if (!(link instanceof HTMLAnchorElement)) {
    throw new Error(`Settings link "${label}" was not rendered`);
  }
  return link;
}

/** The form control a visible label names. */
function labelledControl<T extends HTMLElement>(label: string): T {
  const element = Array.from(document.querySelectorAll("label")).find(
    (candidate) => candidate.textContent?.trim() === label && candidate.htmlFor,
  );
  const control = element ? document.getElementById(element.htmlFor) : null;
  if (!control) throw new Error(`No control labelled "${label}"`);
  return control as T;
}

/** A listed session in the index, found by the words that name it. */
function listedSession(preview: string): HTMLButtonElement {
  const row = Array.from(sessionIndex()?.querySelectorAll("button") ?? []).find(
    (button) => button.querySelector(".preview")?.textContent === preview,
  );
  if (!row) throw new Error(`Session "${preview}" is not listed`);
  return row;
}

function sessionIndex(): Element | null {
  return document.querySelector('section[aria-label="Sessions"]');
}

function typeMessage(text: string, within: ParentNode = document): void {
  const message = within.querySelector(
    'textarea[aria-label="Message"]',
  ) as HTMLTextAreaElement;
  message.value = text;
  message.dispatchEvent(new Event("input", { bubbles: true }));
  flushSync();
}

function chooseOption(select: HTMLSelectElement, value: string): void {
  select.value = value;
  select.dispatchEvent(new Event("change", { bubbles: true }));
  flushSync();
}

describe("AppLayout shell navigation", () => {
  let component: MountedComponent | undefined;

  beforeEach(() => {
    window.localStorage.clear();
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([]);
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue({
      gateway: {
        status: "running",
        health: "healthy",
        shutdown_requested: false,
        seconds_since_activity: 0,
        active_turn_count: 0,
        active_connection_count: 0,
      },
      workflow_runs: [],
      sessions: [],
      approvals: [],
      schedules: { schedules: [] },
      channels: { channels: [] },
      devices: [],
    });
  });

  afterEach(() => {
    if (component) {
      unmount(component);
      component = undefined;
    }
    document.body.replaceChildren();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  function browserLayout() {
    vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
    vi.mocked(generated.viewBrowserPage).mockImplementation(() => new Promise(() => {}));
    const onNavigate = vi.fn();
    const layout = createClassComponent({
      component: AppLayout,
      target: document.body,
      props: {
        conversationStore: mockConversationStoreWithMessages([]),
        connectionStore: mockConnectionStore(),
        streamingStore: mockStreamingStore(),
        topicStore: mockTopicStore(),
        route: parseRoute("/conversations/conv-1"),
        onNavigate,
        onRetry: () => {},
      },
    });
    function conversation(session = 1) {
      layout.$set({
        route: parseRoute(`/conversations/conv-${session}`),
        conversationStore: mockConversationStoreWithSessions(["First", "Second"], session - 1),
      });
      flushSync();
    }
    async function open(id: string, session: number | null = 1) {
      vi.mocked(generated.viewBrowserPage).mockClear();
      vi.mocked(generated.listBrowserPages).mockResolvedValueOnce({
        pages: session === null ? [] : [{ id, session_id: `conv-${session}`, site: "https://example.org", opened_at: "2026-12-24T10:00:00Z" }],
      });
      layout.$set({ route: parseRoute(`/browser/${id}`) });
      flushSync();
      await vi.waitFor(() => expect(generated.viewBrowserPage).toHaveBeenCalledWith(id, null));
    }
    async function close(button: string, withheld: boolean, session = 1) {
      onNavigate.mockClear();
      vi.mocked(generated.closeBrowserPage).mockResolvedValueOnce({ agent_pictures_withheld: withheld });
      buttonNamed(button).click();
      await vi.waitFor(() => expect(onNavigate).toHaveBeenCalledWith(`/conversations/conv-${session}`));
      conversation(session);
    }
    return { open, close, conversation, destroy: () => layout.$destroy() };
  }

  describe("pictures withheld after hand-back", () => {
    const notice = "no pictures until that page closes";
    let browser: ReturnType<typeof browserLayout>;
    beforeEach(async () => {
      browser = browserLayout();
      await browser.open("first");
      await browser.close("Hand back to agent", true);
      expect(document.body.textContent).toContain(notice);
    });
    afterEach(() => browser.destroy());

    it("reports a restriction learnt only at hand-back again after dismissal", async () => {
      flushSync(() => buttonNamed("Dismiss").click());
      expect(document.body.textContent).not.toContain(notice);
      await browser.open("again");
      await browser.close("Hand back to agent", true);
      expect(document.body.textContent).toContain(notice);
    });

    it.each(["Close without finishing", "Hand back to agent"])("removes the earlier notice after %s with no restriction", async (button) => {
      await browser.open("fresh");
      await browser.close(button, false);
      expect(document.body.textContent).not.toContain(notice);
    });

    it("clears the notice when the person leaves the page open", async () => {
      await browser.open("left-open");
      browser.conversation();
      expect(document.body.textContent).not.toContain(notice);
    });

    it("clears the notice even when the page has ended", async () => {
      vi.mocked(generated.viewBrowserPage).mockRejectedValueOnce(new ApiError(404, "not_found", "This page has ended."));
      await browser.open("ended");
      await vi.waitFor(() => expect(document.body.textContent).toContain("This page has ended."));
      browser.conversation();
      expect(document.body.textContent).not.toContain(notice);
    });

    it("retires only the notice for a handed-back page missing from the open list", async () => {
      await browser.open("other", 2);
      await browser.close("Hand back to agent", true, 2);
      vi.mocked(generated.viewBrowserPage).mockRejectedValueOnce(new ApiError(404, "not_found", "This page has ended."));
      await browser.open("first", null);
      await vi.waitFor(() => expect(document.body.textContent).toContain("This page has ended."));
      browser.conversation(1);
      expect(document.body.textContent).not.toContain(notice);
      browser.conversation(2);
      expect(document.body.textContent).toContain(notice);
    });

    it("retires the notice on leaving the conversation for another session", () => {
      browser.conversation(2);
      expect(document.body.textContent).not.toContain(notice);
      browser.conversation();
      expect(document.body.textContent).not.toContain(notice);
    });

    it("keeps the two conversations' notices independent", async () => {
      await browser.open("other", 2);
      await browser.close("Hand back to agent", true, 2);
      expect(document.body.textContent).toContain(notice);
      await browser.open("other-again", 2);
      await browser.close("Close without finishing", false, 2);
      expect(document.body.textContent).not.toContain(notice);
      browser.conversation();
      expect(document.body.textContent).toContain(notice);
    });
  });

  it("shows every place on the rail while settings are open without a session", () => {
    component = mountLayout({ pendingStart: null, hasCurrentTopic: false, routePath: "/settings/providers" });

    for (const place of ["Sessions", "Activity", "Schedules", "Settings"]) {
      expect(placeButton(place)).toBeInstanceOf(HTMLButtonElement);
    }
  });

  it("shows the session index beside a new session's composer when nothing is in view", () => {
    component = mountLayout({ hasCurrentTopic: false, pendingStart: null });

    expect(sessionIndex()).not.toBeNull();
    expect(buttonNamed("New session", sessionIndex()!)).toBeInstanceOf(HTMLButtonElement);
    expect(document.querySelector('textarea[aria-label="Message"]')).not.toBeNull();
    expect(document.querySelector('nav[aria-label="Places"]')).not.toBeNull();
    // The unstarted session offers the general scope first.
    const options = Array.from(
      labelledControl<HTMLSelectElement>("Topic").options,
    ).map((option) => option.textContent);
    expect(options[0]).toBe("General (default)");
  });

  it("places the new-session control above the listed sessions so a growing list cannot push it down", async () => {
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue(
      listedSessions([recentSession()]),
    );
    component = mountLayout({ hasCurrentTopic: false, pendingStart: null });
    await settle();

    const start = buttonNamed("New session", sessionIndex()!);
    const listed = listedSession("Release checklist review");
    expect(
      start.compareDocumentPosition(listed) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
  });

  it("moves an unstarted session into the chosen topic without creating a conversation", () => {
    const onStartSession = vi.fn();
    const conversationStore = mockConversationStore();
    const createConversation = vi.spyOn(conversationStore, "createConversation");
    const general = topicNamed("default");
    component = mountLayout({
      conversationStore,
      topicStore: topicStoreWith([general, topicNamed("research")], general),
      onStartSession,
    });

    chooseOption(labelledControl<HTMLSelectElement>("Topic"), "research");

    expect(onStartSession).toHaveBeenCalledWith({
      topicId: "research",
      agentId: null,
    });
    expect(createConversation).not.toHaveBeenCalled();
  });

  it("moves an unstarted session into a topic named for it", async () => {
    const onStartSession = vi.fn();
    const onCreateTopic = vi.fn(async () => "fresh-topic");
    component = mountLayout({ onStartSession, onCreateTopic });

    const topic = labelledControl<HTMLSelectElement>("Topic");
    const newTopic = Array.from(topic.options).find(
      (option) => option.textContent === "New topic…",
    )!;
    chooseOption(topic, newTopic.value);
    const name = labelledControl<HTMLInputElement>("Name the new topic");
    name.value = "Fresh topic";
    name.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    flushSync(() => buttonNamed("Create topic").click());

    await vi.waitFor(() => {
      expect(onStartSession).toHaveBeenCalledWith({ topicId: "fresh-topic", agentId: null });
    });
    expect(onCreateTopic).toHaveBeenCalledWith("Fresh topic");
  });

  it("names the session's topic in its header and links it to the topic's settings", () => {
    const onNavigate = vi.fn();
    component = mountLayout({
      onNavigate,
      conversationStore: mockConversationStoreWithMessages([]),
    });

    const header = document.querySelector('section[aria-label="Session"] header')!;
    flushSync(() => buttonNamed("default", header).click());
    expect(onNavigate).toHaveBeenCalledWith("/settings/topic/default/overview");
  });

  it("opens the renamed default topic from a session that carries no topic id", () => {
    const onNavigate = vi.fn();
    const general = { ...topicNamed("scope-id"), slug: "general", name: "Everyday", isGeneral: true };
    component = mountLayout({
      onNavigate,
      topicStore: { ...mockTopicStore(false), general },
      conversationStore: mockConversationStoreWithMessages([]),
    });
    const header = document.querySelector('section[aria-label="Session"] header')!;
    flushSync(() => buttonNamed("Everyday", header).click());
    expect(onNavigate).toHaveBeenCalledWith("/settings/topic/general/overview");
  });

  it("names General while its settings are unavailable", () => {
    component = mountLayout({
      hasCurrentTopic: false,
      pendingStart: null,
      conversationStore: mockConversationStoreWithMessages([]),
    });

    const facts = document.querySelector('section[aria-label="Session"] header .facts');
    expect(facts?.textContent).toContain("General");
    expect(facts?.querySelector("button")).toBeNull();
  });

  it("shows the unstarted session's scope in its topic picker", () => {
    const general = component = mountLayout({ hasCurrentTopic: false });
    flushSync();
    expect(labelledControl<HTMLSelectElement>("Topic").value).toBe("");
    unmount(general);
    document.body.replaceChildren();

    component = mountLayout();
    flushSync();
    expect(labelledControl<HTMLSelectElement>("Topic").value).toBe("default");
  });

  it("offers every one of sixty topics to an unstarted session and starts in a late one", () => {
    const topics = Array.from({ length: 60 }, (_, i) => ({
      ...topicNamed(`t-${i}`),
      name: `Topic ${i}`,
    }));
    const onStartSession = vi.fn();
    component = mountLayout({
      topicStore: topicStoreWith(topics, null),
      pendingStart: { topicId: null, agentId: null },
      onStartSession,
    });

    const topic = labelledControl<HTMLSelectElement>("Topic");
    const names = Array.from(topic.options).map((option) => option.textContent);
    expect(names[0]).toBe("General (default)");
    expect(names).toContain("Topic 59");
    chooseOption(topic, "t-59");
    expect(onStartSession).toHaveBeenCalledWith({ topicId: "t-59", agentId: null });
  });

  it("opens the shared library at its address and returns to the session from it", () => {
    const onNavigate = vi.fn();
    component = mountLayout({
      onNavigate,
      routePath: "/library",
      surfacesStore: mockSurfacesStore(),
    });

    expect(
      document.querySelector('[aria-label="Surface library"]'),
    ).not.toBeNull();
    expect(placeButton("Sessions").getAttribute("aria-current")).toBe("page");
    flushSync(() => buttonNamed("Close library").click());
    expect(onNavigate).toHaveBeenCalledWith("/");
  });

  it("goes back from the library to the session its address names, on a page reloaded there", () => {
    const onNavigate = vi.fn();
    // A reload at the library opens no session: only the address knows it.
    component = mountLayout({
      onNavigate,
      routePath: "/library?session=conv-9",
      surfacesStore: mockSurfacesStore(),
    });

    expect(document.body.textContent).not.toContain("Open a session to add one of these to it.");
    flushSync(() => buttonNamed("Close library").click());
    expect(onNavigate).toHaveBeenCalledExactlyOnceWith("/conversations/conv-9");
  });

  it("goes from the library to the session its address names by Sessions in the rail, as Back to session does", () => {
    const onNavigate = vi.fn();
    const onStartSession = vi.fn();
    // A reload at the library opens no session: only the address knows it.
    component = mountLayout({
      onNavigate,
      onStartSession,
      routePath: "/library?session=conv-9",
      surfacesStore: mockSurfacesStore(),
    });

    flushSync(() => placeButton("Sessions").click());

    // Not the front door, where the next message would start another session.
    expect(onNavigate).toHaveBeenCalledExactlyOnceWith("/conversations/conv-9");
    expect(onStartSession).not.toHaveBeenCalled();
  });

  it("acts from the library on the session that is open, and puts an address that names another right", () => {
    const onNavigate = vi.fn();
    // As after the browser's Back from a second session: the address still
    // names the first, and the second is the one open.
    component = mountLayout({
      onNavigate,
      routePath: "/library?session=conv-9",
      surfacesStore: mockSurfacesStore(),
      conversationStore: mockConversationStoreWithMessages([]),
    });
    flushSync();

    // The address is put right where it stands, so a reload acts on the same session.
    expect(onNavigate).toHaveBeenCalledExactlyOnceWith("/library?session=conv-1", { replace: true });
    flushSync(() => buttonNamed("Close library").click());
    expect(onNavigate).toHaveBeenLastCalledWith("/conversations/conv-1");
  });

  it("leaves a library address alone that names the open session", () => {
    const onNavigate = vi.fn();
    component = mountLayout({
      onNavigate,
      routePath: "/library?session=conv-1",
      surfacesStore: mockSurfacesStore(),
      conversationStore: mockConversationStoreWithMessages([]),
    });
    flushSync();

    expect(onNavigate).not.toHaveBeenCalled();
  });

  it("renders the sessions place with its index, messages, and composer", () => {
    component = mountLayout();

    expect(sessionIndex()).not.toBeNull();
    expect(
      document.querySelector('[aria-label="Conversation messages"]'),
    ).not.toBeNull();
    expect(
      document.querySelector('textarea[aria-label="Message"]'),
    ).not.toBeNull();
  });

  it("says the conversation is opening while the address names one not yet in view", () => {
    component = mountLayout({ routePath: "/conversations/conv-9" });

    expect(
      Array.from(document.querySelectorAll('[role="status"]')).some(
        (status) => status.textContent === "Opening session…",
      ),
    ).toBe(true);
    expect(document.querySelector('textarea[aria-label="Message"]')).toBeNull();
  });

  it("loads one shared record for the workflow run account and journal", async () => {
    const fetchSpy = vi
      .spyOn(globalThis, "fetch")
      .mockResolvedValue(new Response("", { status: 404 }));
    component = mountLayout({ routePath: "/workflow-runs/run%201" });

    await vi.waitFor(() => {
      expect(fetchSpy).toHaveBeenCalledOnce();
    });
    expect(fetchSpy).toHaveBeenCalledWith("/api/workflow-runs/run%201", { method: "GET" });
    const page = document.querySelector("main.workflow-run")!;
    await vi.waitFor(() => {
      expect(page.textContent).toContain("Workflow run not found.");
    });
    expect(page.textContent).not.toContain("HTTP 404");
  });

  it("offers the shipped default and effective definitions when starting a conversation", () => {
    component = mountLayout({
      agentDefinitions: [
        agentDefinition({
          id: "gateway",
          display_name: "Built-in assistant",
          is_builtin: true,
          source_scope: "built_in",
        }),
        agentDefinition({ id: "researcher", display_name: "Researcher", instructions: "cite" }),
      ],
    });

    const options = Array.from(
      document.querySelectorAll('select[aria-label="Agent"] option'),
    ).map((option) => option.textContent);
    expect(options).toEqual(["Built-in assistant", "Researcher"]);
  });

  it("starts a new session from the index without eagerly creating a conversation", () => {
    const conversationStore = mockConversationStore();
    const createConversation = vi.spyOn(
      conversationStore,
      "createConversation",
    );
    const onNewConversation = vi.fn();
    component = mountLayout({
      conversationStore,
      onNewConversation,
      agentDefinitions: [
        agentDefinition({ id: "researcher", display_name: "Researcher", instructions: "cite" }),
      ],
    });
    flushSync(() => buttonNamed("New session", sessionIndex()!).click());

    expect(onNewConversation).toHaveBeenCalledOnce();
    expect(createConversation).not.toHaveBeenCalled();
  });

  it("does not retain an agent when the selected topic changes", () => {
    const conversationStore = mockConversationStore();
    const createConversation = vi.spyOn(
      conversationStore,
      "createConversation",
    );
    const layout = createClassComponent({
      component: AppLayout,
      target: document.body,
      props: {
        conversationStore,
        connectionStore: mockConnectionStore(),
        streamingStore: mockStreamingStore(),
        topicStore: mockTopicStore(),
        pendingStart: { topicId: "default", agentId: null },
        onRetry: () => {},
        agentDefinitions: [
          agentDefinition({
            id: "topic-one-agent",
            display_name: "Topic one agent",
            source_scope: "topic",
          }),
        ],
      },
    });
    chooseOption(
      document.querySelector('select[aria-label="Agent"]') as HTMLSelectElement,
      "topic-one-agent",
    );

    layout.$set({ topicStore: mockTopicStore(true, "second-topic") });
    flushSync();

    const cleared = document.querySelector(
      'select[aria-label="Agent"]',
    ) as HTMLSelectElement;
    expect(cleared.value).toBe("");
    flushSync(() => buttonNamed("New session", sessionIndex()!).click());
    expect(createConversation).not.toHaveBeenCalled();
    layout.$destroy();
  });

  it("clears a selected agent when refreshed definitions remove it", () => {
    const startTurn = vi.fn();
    const researcher = agentDefinition({
      id: "researcher",
      display_name: "Researcher",
      instructions: "cite",
    });
    const layout = createClassComponent({
      component: AppLayout,
      target: document.body,
      props: {
        conversationStore: mockConversationStore(),
        connectionStore: mockConnectionStore(),
        streamingStore: { ...mockStreamingStore(), startTurn },
        topicStore: mockTopicStore(),
        pendingStart: { topicId: "default", agentId: null },
        onRetry: () => {},
        agentDefinitions: [researcher],
      },
    });
    chooseOption(
      document.querySelector('select[aria-label="Agent"]') as HTMLSelectElement,
      researcher.id,
    );

    layout.$set({ agentDefinitions: [] });
    flushSync();

    expect(
      (
        document.querySelector(
          'select[aria-label="Agent"]',
        ) as HTMLSelectElement
      ).value,
    ).toBe("");
    typeMessage("Use the refreshed definitions");
    buttonNamed("Send").click();
    expect(startTurn).toHaveBeenCalledWith(
      "Use the refreshed definitions",
      null,
      null,
      null,
      undefined,
      expect.any(Function),
    );
    layout.$destroy();
  });

  it("keeps the composer and Stop beside a question the turn waits on", () => {
    // The waiting question measures its height via a Svelte dimension binding.
    vi.stubGlobal("ResizeObserver", class {
      observe() {}
      unobserve() {}
      disconnect() {}
    });
    component = mountLayout({
      streamingStore: {
        ...mockStreamingStore(),
        get isStreaming() {
          return true;
        },
        get pendingApproval() {
          return {
            approval_id: "approval-1",
            turn_id: "turn-1",
            agent_id: "gateway",
            subject: { kind: "tool_call" as const, tool: "shell" },
            offered: ["once" as const],
            tool_name: "shell",
            tool_arguments: { command: "make" },
            prompt: "Approval required to execute tool: shell",
            timeout_at: null,
            timeout_policy: "reject",
          };
        },
      },
    });
    flushSync();

    expect(document.querySelector('[role="dialog"][aria-label="Your answer is needed"]')).not.toBeNull();
    expect(document.querySelector('textarea[aria-label="Message"]')).not.toBeNull();
    expect(buttonNamed("Stop")).toBeInstanceOf(HTMLButtonElement);
  });

  it("passes the selected agent when the first message creates a conversation", () => {
    const startTurn = vi.fn();
    component = mountLayout({
      streamingStore: { ...mockStreamingStore(), startTurn },
      agentDefinitions: [
        agentDefinition({ id: "researcher", display_name: "Researcher", instructions: "cite" }),
      ],
    });
    chooseOption(
      document.querySelector('select[aria-label="Agent"]') as HTMLSelectElement,
      "researcher",
    );
    typeMessage("Hello");
    buttonNamed("Send").click();

    expect(startTurn).toHaveBeenCalledWith("Hello", null, "researcher", null, undefined, expect.any(Function));
  });

  function openHelper(
    offered: Record<string, string>,
    unavailable_reason?: string,
    selected_model_id?: string,
  ) {
    const startTurn = vi.fn();
    const detail = makeConversationDetail({
      agent_id: "helper", topic_id: "default", selected_model_id,
      inherited_model: {
        key: "conversation", name: "Parent model",
        effort_choices: { levels: ["high"] }, unavailable_reason,
      },
    });
    component = mountLayout({
      pendingStart: null,
      conversationStore: { ...mockConversationStore(), activeConversation: detail },
      streamingStore: { ...mockStreamingStore(), startTurn },
      agentDefinitions: [agentDefinition({
        id: "helper", display_name: "Helper",
        model_catalogue: {
          offered, switched_off: offered.conversation ? [] : ["conversation"],
          default_model: Object.keys(offered)[0],
          effort_choices: { conversation: { levels: ["low"] } },
        },
      })],
    });
    flushSync();
    typeMessage("Carry on");
    return { startTurn, send: buttonNamed("Send"), picker: document.querySelector('[aria-label="Model"]') as HTMLSelectElement };
  }

  it.each<Record<string, string>>([{}, { installation: "Installation default" }])(
    "lets a helper answer on its inherited model when its own catalogue offers %j",
    (offered) => {
      const { picker, send, startTurn } = openHelper(offered);
      expect(send.disabled).toBe(false);
      expect(document.querySelector(".model-guidance")).toBeNull();
      expect(picker.selectedOptions[0].textContent).toContain("Parent model");
      expect(document.querySelector('[aria-label="Effort"]')?.textContent).toContain("High");
      send.click();
      expect(startTurn).toHaveBeenCalledWith("Carry on", null, null, null, undefined, expect.any(Function));
    },
  );

  it("keeps the inherited provider distinct from a helper model with the same key", () => {
    const { picker, send, startTurn } = openHelper({ conversation: "Local model" });
    expect(picker.selectedOptions[0].textContent).toContain("Parent model");
    chooseOption(picker, "conversation");
    expect(document.querySelector('[aria-label="Effort"]')?.textContent).toContain("Low");
    chooseOption(picker, "");
    expect(document.querySelector('[aria-label="Effort"]')?.textContent).toContain("High");
    send.click();
    expect(startTurn).toHaveBeenCalledWith("Carry on", null, null, null, undefined, expect.any(Function));
  });

  it("requires a choice when the inherited model was switched off at its source", () => {
    const { picker, send, startTurn } = openHelper({ conversation: "Local model" }, "switched off in Settings");
    expect(send.disabled).toBe(true);
    expect(document.querySelector(".model-guidance")?.textContent).toContain("switched off");
    chooseOption(picker, "conversation");
    expect(send.disabled).toBe(false);
    send.click();
    expect(startTurn).toHaveBeenCalledWith("Carry on", "conversation", null, null, undefined, expect.any(Function));
  });

  it("uses an explicit choice from the session list ahead of the previous inherited model", () => {
    const { picker, send, startTurn } = openHelper({ conversation: "Local model" }, undefined, "conversation");
    expect(picker.selectedOptions[0].textContent).toBe("Local model");
    expect(document.querySelector('[aria-label="Effort"]')?.textContent).toContain("Low");
    send.click();
    expect(startTurn).toHaveBeenCalledWith("Carry on", null, null, null, undefined, expect.any(Function));
  });

  it.each([
    ["a switched-off model", "writer", true, ""],
    ["an offered catalogue key", "local/f", false, "local/f"],
    ["a model no longer offered", "gone", true, ""],
    ["an unmatched legacy choice that is now offered", "local/e", true, ""],
  ])("judges a conversation whose model is %s by the catalogue key it names", (_case, selected, asksForModel, shown) => {
    const startTurn = vi.fn();
    const conversation = {
      id: "open-conversation",
      topic_id: "default",
      selected_model_id: asksForModel && selected === "local/e" ? null : selected,
      unmatched_model_choice: asksForModel && selected === "local/e" ? selected : null,
      agent_id: "gateway",
      agent_display_name: "Swage default",
      created_at: "",
      last_activity: "",
      messages: [],
    };
    component = mount(AppLayout, {
      target: document.body,
      props: {
        conversationStore: {
          ...mockConversationStore(),
          get activeConversation() {
            return conversation;
          },
        },
        connectionStore: mockConnectionStore(),
        streamingStore: { ...mockStreamingStore(), startTurn },
        topicStore: mockTopicStore(),
        pendingStart: null,
        onRetry: () => {},
        modelOptions: ["local/e", "local/f"],
        switchedOffModels: ["writer"],
        modelCatalogueReady: true,
        defaultModelId: "local/f",
        agentDefinitions: [],
      },
    });
    flushSync();
    const picker = document.querySelector('[aria-label="Model"]') as HTMLSelectElement;
    typeMessage("Carry on");
    const send = buttonNamed("Send");
    if (asksForModel) {
      expect(picker.value).toBe("");
      expect(document.querySelector(".model-guidance")?.textContent).toContain(
        conversation.unmatched_model_choice ? "could not be matched to a model in Settings after an upgrade" :
          selected === "writer" ? "switched off in Settings" : "no longer offered",
      );
      expect(document.querySelector(".model-guidance")?.textContent).toContain(selected);
      expect(send.disabled).toBe(true);
      if (conversation.unmatched_model_choice) {
        chooseOption(picker, selected);
        expect(send.disabled).toBe(false);
        send.click();
        expect(startTurn).toHaveBeenCalledWith("Carry on", selected, null, null, undefined, expect.any(Function));
      }
    } else {
      expect(picker.value).toBe(shown);
      expect(document.querySelector(".model-guidance")).toBeNull();
      send.click();
      // The conversation's own model is not overwritten by the menu's.
      expect(startTurn).toHaveBeenCalledWith("Carry on", null, null, null, undefined, expect.any(Function));
    }
  });

  it("clears effort after the active conversation changes before the next new conversation", () => {
    const startTurn = vi.fn();
    const firstConversation = {
      id: "first-conversation",
      topic_id: "default",
      selected_model_id: null,
      agent_id: "gateway",
      agent_display_name: "Swage default",
      created_at: "",
      last_activity: "",
      messages: [],
    };
    const secondConversation = {
      ...firstConversation,
      id: "second-conversation",
    };
    const conversationStore: ConversationStore = {
      ...mockConversationStore(),
      get activeConversation() {
        return null;
      },
    };
    const layout = createClassComponent({
      component: AppLayout,
      target: document.body,
      props: {
        conversationStore,
        connectionStore: mockConnectionStore(),
        streamingStore: { ...mockStreamingStore(), startTurn },
        topicStore: mockTopicStore(),
        pendingStart: { topicId: "default", agentId: null },
        onRetry: () => {},
        modelOptions: ["e2e-model"],
        modelEffortChoices: { "e2e-model": { levels: ["low", "high"] } },
        agentDefinitions: [
          agentDefinition({ id: "researcher", display_name: "Researcher" }),
        ],
      },
    });
    chooseOption(
      document.querySelector('[aria-label="Effort"]') as HTMLSelectElement,
      "high",
    );

    layout.$set({
      conversationStore: {
        ...conversationStore,
        get activeConversation() {
          return firstConversation;
        },
      },
    });
    flushSync();
    layout.$set({
      conversationStore: {
        ...conversationStore,
        get activeConversation() {
          return secondConversation;
        },
      },
    });
    flushSync();
    layout.$set({ conversationStore });
    flushSync();

    typeMessage("Use the new conversation default");
    buttonNamed("Send").click();

    expect(startTurn).toHaveBeenCalledWith(
      "Use the new conversation default",
      null,
      null,
      null,
      undefined,
      expect.any(Function),
    );
    layout.$destroy();
  });

  it("marks Sessions as the current place while a session is in view", () => {
    component = mountLayout();

    expect(placeButton("Sessions").getAttribute("aria-current")).toBe("page");
    for (const other of ["Activity", "Schedules", "Settings"]) {
      expect(placeButton(other).hasAttribute("aria-current")).toBe(false);
    }
  });

  it.each([
    ["Activity", "/activity"],
    ["Schedules", "/schedules"],
    ["Settings", "/settings/providers"],
  ])("goes to %s from its place on the rail", (label, path) => {
    const onNavigate = vi.fn();
    component = mountLayout({ onNavigate });

    flushSync(() => placeButton(label).click());

    expect(onNavigate).toHaveBeenCalledWith(path);
  });

  it("returns to the session in view from the Sessions place", () => {
    const onNavigate = vi.fn();
    component = mountLayout({
      onNavigate,
      routePath: "/activity",
      conversationStore: mockConversationStoreWithMessages([]),
    });

    flushSync(() => placeButton("Sessions").click());

    expect(onNavigate).toHaveBeenCalledWith("/conversations/conv-1");
  });

  it("renders the activity page at its address and marks its place", () => {
    component = mountLayout({ routePath: "/activity" });

    expect(document.querySelector("main h1")?.textContent).toBe("Activity");
    expect(placeButton("Activity").getAttribute("aria-current")).toBe("page");
    expect(sessionIndex()).toBeNull();
  });

  it("renders the schedules page at its address and marks its place", () => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response("[]", { status: 200 }));
    component = mountLayout({ routePath: "/schedules" });

    expect(document.querySelector("main h1")?.textContent).toBe("Schedules");
    expect(placeButton("Schedules").getAttribute("aria-current")).toBe("page");
    expect(sessionIndex()).toBeNull();
  });

  it.each(["/settings/providers", "/settings/topic/default/overview"])(
    "marks Settings, rather than Sessions, while %s is open and leaves it from the rail",
    (routePath) => {
      const onNavigate = vi.fn();
      component = mountLayout({ onNavigate, routePath });

      expect(placeButton("Settings").getAttribute("aria-current")).toBe("page");
      expect(placeButton("Sessions").hasAttribute("aria-current")).toBe(false);
      expect(placeButton("Activity").hasAttribute("aria-current")).toBe(false);
      flushSync(() => placeButton("Sessions").click());

      expect(onNavigate).toHaveBeenCalledWith("/");
    },
  );

  it.each(["providers", "generation", "voice", "agents", "skills", "commands", "memory", "plugins", "turn-graph", "tools", "security", "logins", "recovery", "channels", "devices", "appearance", "accessibility"])(
    "reaches the %s settings page from the settings index", (page) => {
      const onNavigate = vi.fn();
      component = mountLayout({ onNavigate, routePath: "/settings/providers" });
      const links = Array.from(document.querySelectorAll<HTMLAnchorElement>('nav[aria-label="Settings pages"] a'));
      expect(links.map((link) => link.getAttribute("href"))).toContain(`/settings/${page}`);
      for (const link of links) flushSync(() => link.click());
      expect(onNavigate).toHaveBeenCalledWith(`/settings/${page}`);
    },
  );

  it("marks the settings page in view in the settings index", () => {
    component = mountLayout({ routePath: "/settings/channels" });

    expect(settingsLink("Channels").getAttribute("aria-current")).toBe("page");
    expect(settingsLink("Providers").hasAttribute("aria-current")).toBe(false);
  });

  it("opens Channels from the settings index", () => {
    const onNavigate = vi.fn();
    component = mountLayout({ onNavigate, routePath: "/settings/providers" });
    flushSync(() => settingsLink("Channels").click());
    expect(onNavigate).toHaveBeenCalledWith("/settings/channels");
  });

  it("navigates to the agent definitions settings page", () => {
    const onNavigate = vi.fn();
    component = mountLayout({ onNavigate, routePath: "/settings/providers" });

    flushSync(() => settingsLink("Agents").click());

    expect(onNavigate).toHaveBeenCalledWith("/settings/agents");
  });

  it("navigates to the command and skill settings pages", () => {
    const onNavigate = vi.fn();
    component = mountLayout({ onNavigate, routePath: "/settings/providers" });

    flushSync(() => settingsLink("Commands").click());
    flushSync(() => settingsLink("Skills").click());

    expect(onNavigate).toHaveBeenNthCalledWith(1, "/settings/commands");
    expect(onNavigate).toHaveBeenNthCalledWith(2, "/settings/skills");
  });

  it("lists every topic in the settings index and opens its page", () => {
    const onNavigate = vi.fn();
    component = mountLayout({ onNavigate, routePath: "/settings/providers" });

    flushSync(() => settingsLink("default").click());

    expect(onNavigate).toHaveBeenCalledWith("/settings/topic/default/overview");
  });

  it("opens a topic created from the settings index at its own settings", async () => {
    const onNavigate = vi.fn();
    const created = topicNamed("fresh");
    const topics: Topic[] = [topicNamed("default")];
    const onCreateTopic = vi.fn(async () => {
      topics.push(created);
      return created.id;
    });
    component = mountLayout({
      onNavigate,
      onCreateTopic,
      topicStore: topicStoreWith(topics, topics[0]),
      routePath: "/settings/providers",
    });
    const index = document.querySelector('nav[aria-label="Settings pages"]')!;

    flushSync(() => buttonNamed("New topic", index).click());
    const name = index.querySelector('input[aria-label="New topic name"]') as HTMLInputElement;
    name.value = "fresh";
    name.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    flushSync(() => buttonNamed("Create topic", index).click());

    await vi.waitFor(() => {
      expect(onNavigate).toHaveBeenCalledWith("/settings/topic/fresh/overview");
    });
    expect(onCreateTopic).toHaveBeenCalledWith("fresh");
  });

  it("navigates to a topic's folders from its settings page tabs", () => {
    const onNavigate = vi.fn();
    component = mountLayout({
      onNavigate,
      routePath: "/settings/topic/default/overview",
    });
    const tabs = document.querySelector(
      'nav[aria-label="This topic’s settings"]',
    )!;

    flushSync(() => buttonNamed("Folders", tabs).click());

    expect(onNavigate).toHaveBeenCalledWith(
      "/settings/topic/default/workspaces",
    );
  });

  it("opens global settings from the rail with nothing in view", () => {
    const onNavigate = vi.fn();
    component = mountLayout({
      hasCurrentTopic: false,
      pendingStart: null,
      onNavigate,
    });

    flushSync(() => placeButton("Settings").click());

    expect(onNavigate).toHaveBeenCalledWith("/settings/providers");
  });

  it("renders global settings with the settings index in place of the session index", () => {
    component = mountLayout({
      hasCurrentTopic: false,
      pendingStart: null,
      routePath: "/settings/providers",
    });

    expect(document.querySelector('[aria-label="Settings"]')).not.toBeNull();
    expect(document.querySelector('nav[aria-label="Settings pages"]')).not.toBeNull();
    expect(sessionIndex()).toBeNull();
  });
});

describe("surfaces beside the conversation", () => {
  let component: MountedComponent | undefined;

  beforeEach(() => {
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([]);
  });

  afterEach(() => {
    if (component) {
      unmount(component);
      component = undefined;
    }
    document.body.replaceChildren();
  });

  function surfacesPane(): Element | null {
    return document.querySelector('aside[aria-label="Surfaces"]');
  }

  it("loads surface titles for the conversation even with the pane closed", async () => {
    const surfacesStore = mockSurfacesStore();
    const load = vi.spyOn(surfacesStore, "loadSurfaces");
    component = mountLayout({
      surfacesStore, surfacesOpen: false,
      conversationStore: mockConversationStoreWithMessages([]),
    });
    await vi.waitFor(() => expect(load).toHaveBeenCalledExactlyOnceWith("conv-1", { titlesOnly: true }));
    expect(surfacesPane()).toBeNull();
  });

  it("shows the session's surfaces beside its conversation", () => {
    component = mountLayout({
      surfacesOpen: true,
      surfacesStore: mockSurfacesStore(),
      conversationStore: mockConversationStoreWithMessages([
        {
          role: "user",
          content: "Draft the checklist",
          timestamp: "2026-08-29T10:00:01Z",
          turn_state: "completed",
        },
      ]),
    });

    // The surface is genuinely on screen...
    expect(
      surfacesPane()?.querySelector('[aria-label="Surface"] h3')?.textContent,
    ).toBe("Release checklist");
    // ...and so is the conversation, with its composer.
    const conversation = document.querySelector('main section[aria-label="Session"]');
    expect(conversation?.textContent).toContain("Draft the checklist");
    expect(
      conversation?.querySelector('textarea[aria-label="Message"]'),
    ).not.toBeNull();
  });

  it("shows and hides the surfaces from the session and the pane", () => {
    const onSetSurfacesOpen = vi.fn();
    const conversationStore = mockConversationStoreWithMessages([]);
    const closed = component = mountLayout({
      surfacesStore: mockSurfacesStore(),
      conversationStore,
      onSetSurfacesOpen,
    });
    expect(surfacesPane()).toBeNull();
    const toggle = buttonNamed("Surfaces", document.querySelector('section[aria-label="Session"] header')!);
    expect(toggle.getAttribute("aria-pressed")).toBe("false");
    flushSync(() => toggle.click());
    expect(onSetSurfacesOpen).toHaveBeenLastCalledWith(true);
    unmount(closed);
    document.body.replaceChildren();

    component = mountLayout({
      surfacesOpen: true,
      surfacesStore: mockSurfacesStore(),
      conversationStore,
      onSetSurfacesOpen,
    });
    flushSync(() => buttonNamed("Hide surfaces", surfacesPane()!).click());
    expect(onSetSurfacesOpen).toHaveBeenLastCalledWith(false);
  });

  it("offers no surfaces control where the session has no surfaces to show", () => {
    component = mountLayout({ conversationStore: mockConversationStoreWithMessages([]) });

    const header = document.querySelector('section[aria-label="Session"] header')!;
    expect(() => buttonNamed("Surfaces", header)).toThrow();
  });

  it("sends from the conversation while its surfaces are open", () => {
    const startTurn = vi.fn();
    component = mountLayout({
      surfacesOpen: true,
      surfacesStore: mockSurfacesStore(),
      conversationStore: mockConversationStoreWithMessages([]),
      streamingStore: { ...mockStreamingStore(), startTurn },
    });
    expect(surfacesPane()).not.toBeNull();
    typeMessage("Add a rollback step");
    buttonNamed("Send").click();

    expect(startTurn).toHaveBeenCalledWith(
      "Add a rollback step",
      null,
      null,
      null,
      undefined,
      expect.any(Function),
    );
  });

  it("keeps the conversation and its history as its surfaces open and close", () => {
    const conversationStore = mockConversationStoreWithMessages([
      {
        role: "user",
        content: "What is left to ship?",
        timestamp: "2026-08-29T10:00:01Z",
        turn_state: "completed",
      },
    ]);
    const selectConversation = vi.spyOn(
      conversationStore,
      "selectConversation",
    );
    const loadConversations = vi.spyOn(conversationStore, "loadConversations");
    const refreshActiveConversation = vi.spyOn(
      conversationStore,
      "refreshActiveConversation",
    );
    const layout = createClassComponent({
      component: AppLayout,
      target: document.body,
      props: {
        conversationStore,
        connectionStore: mockConnectionStore(),
        streamingStore: mockStreamingStore(),
        topicStore: mockTopicStore(),
        pendingStart: { topicId: "default", agentId: null },
        onRetry: () => {},
        surfacesOpen: false,
        surfacesStore: mockSurfacesStore(),
      },
    });
    const conversationText = () =>
      document.querySelector('main section[aria-label="Session"]')?.textContent;
    expect(conversationText()).toContain("What is left to ship?");

    layout.$set({ surfacesOpen: true });
    flushSync();

    expect(surfacesPane()).not.toBeNull();
    expect(conversationText()).toContain("What is left to ship?");
    expect(selectConversation).not.toHaveBeenCalled();
    expect(loadConversations).not.toHaveBeenCalled();
    expect(refreshActiveConversation).not.toHaveBeenCalled();

    layout.$set({ surfacesOpen: false });
    flushSync();

    expect(surfacesPane()).toBeNull();
    expect(conversationText()).toContain("What is left to ship?");
    expect(selectConversation).not.toHaveBeenCalled();
    layout.$destroy();
  });

  it("switches to another session from the index while the surfaces stay open", async () => {
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue(
      listedSessions([
        recentSession({ id: "conv-1", opening_message: "Release checklist review" }),
        recentSession({ id: "conv-2", opening_message: "Ledger migration" }),
      ]),
    );
    const conversationStore = mockConversationStoreWithSessions(
      ["Release checklist review", "Ledger migration"],
      0,
    );
    const selectConversation = vi.spyOn(
      conversationStore,
      "selectConversation",
    );
    component = mountLayout({
      surfacesOpen: true,
      surfacesStore: mockSurfacesStore(),
      conversationStore,
    });
    await settle();

    expect(
      listedSession("Release checklist review").getAttribute("aria-current"),
    ).toBe("true");
    flushSync(() => listedSession("Ledger migration").click());

    // Reached from where the person was standing: the surface is still on
    // screen, so switching cost no surface.
    expect(selectConversation).toHaveBeenCalledWith("conv-2");
    expect(
      surfacesPane()?.querySelector('[aria-label="Surface"] h3')?.textContent,
    ).toBe("Release checklist");
  });

  it("opens the surface the URL names and keeps the address in step with the one opened", () => {
    const onNavigate = vi.fn();
    const surfacesStore = mockSurfacesStore();
    const openSurface = vi.spyOn(surfacesStore, "openSurface");
    component = mountLayout({
      surfacesOpen: true,
      surfacesStore,
      onNavigate,
      conversationStore: mockConversationStoreWithMessages([]),
      routePath: "/conversations/conv-1/surfaces/surface-1",
    });
    flushSync();

    // The routed surface is already the open one, so nothing is refetched...
    expect(openSurface).not.toHaveBeenCalled();
    // ...and choosing it from the list addresses it.
    const list = document.querySelector('nav[aria-label="This session\'s surfaces"]')!;
    flushSync(() => buttonNamed("Release checklist", list).click());
    expect(onNavigate).toHaveBeenCalledWith(
      "/conversations/conv-1/surfaces/surface-1",
    );
  });

  it("reaches the library from the session's surfaces", () => {
    const onNavigate = vi.fn();
    component = mountLayout({
      surfacesOpen: true,
      surfacesStore: mockSurfacesStore(),
      onNavigate,
      conversationStore: mockConversationStoreWithMessages([]),
    });

    flushSync(() => buttonNamed("Library", surfacesPane()!).click());
    // The address says which session it was opened from, for the way back.
    expect(onNavigate).toHaveBeenCalledWith("/library?session=conv-1");
  });

  it("starts a new session from the index while the surfaces are open", () => {
    const onNewConversation = vi.fn();
    component = mountLayout({
      surfacesOpen: true,
      surfacesStore: mockSurfacesStore(),
      conversationStore: mockConversationStoreWithSessions(
        ["Release checklist review"],
        0,
      ),
      onNewConversation,
    });
    expect(surfacesPane()).not.toBeNull();

    flushSync(() => buttonNamed("New session", sessionIndex()!).click());

    expect(onNewConversation).toHaveBeenCalledOnce();
  });
});
