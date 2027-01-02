// @vitest-environment jsdom
/**
 * App-level integration tests.
 *
 * These tests mount the real root component and let it wire the actual stores,
 * router, and child components together. Only the network boundary is mocked:
 * HTTP API clients and the WebSocket client factory.
 *
 * The goal is to prove user journeys rather than isolated implementation details:
 *   - startup restores a deep-linked conversation
 *   - creating a conversation updates URL and connection state
 *   - sending a message flows through optimistic UI, streaming, and completion
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";

import App from "../App.svelte";
import * as agentDefinitionsApi from "../lib/api/agent-definitions";
import * as conversationsApi from "../lib/api/conversations";
import * as materialsApi from "../lib/api/materials";
import * as operatorApi from "../lib/api/operator";
import * as sessionsApi from "../lib/api/sessions";
import * as settingsApi from "../lib/api/settings";
import * as topicsApi from "../lib/api/topics";
import * as workSurface from "../lib/api/work-surface";
import { ApiError } from "../lib/api/error";
import {
  makeConversationDetail,
  makeConversationSummary,
} from "../lib/__tests__/fixtures/conversations";
import type { EffectiveAgentDefinitionResponse } from "../lib/protocol/EffectiveAgentDefinitionResponse";
import type { Effort } from "../lib/protocol/Effort";
import type { RecentSessionsEntry } from "../lib/protocol/RecentSessionsEntry";
import type {
  ClientEvent,
  ConnectionStatus,
  ConversationDetail,
  ConversationResponse,
  ConversationSummary,
  OperatorOverview,
  Topic,
  ServerEvent,
  WorkspaceAttachment,
  SettingsResponse,
} from "../lib/types";

type MountedComponent = ReturnType<typeof mount>;

vi.mock("../lib/protocol/client", async (importOriginal) => ({
  ...await importOriginal<typeof import("../lib/protocol/client")>(),
  listLoginRequests: async () => ({ requests: [] }),
  listAgentQuestions: async () => ({ questions: [] }),
  selectWebActions: async () => ({ modules: {} }),
}));

const websocketHarness = vi.hoisted(() => {
  type HarnessClient = {
    connect: ReturnType<typeof vi.fn>;
    send: ReturnType<typeof vi.fn<(event: ClientEvent) => void>>;
    disconnect: ReturnType<typeof vi.fn>;
    onEvent: ReturnType<typeof vi.fn>;
    onStatusChange: ReturnType<typeof vi.fn>;
    hasWaitingFrames(): boolean;
    onWaitingOver: ReturnType<typeof vi.fn>;
    onMissing: ReturnType<typeof vi.fn>;
    fireEvent(event: ServerEvent): void;
    fireStatus(status: ConnectionStatus): void;
    fireMissing(): void;
  };
  const clients: HarnessClient[] = [];
  const clientsByConversation = new Map<string, HarnessClient>();

  function createClient(): HarnessClient {
    let eventHandler: ((event: ServerEvent) => void) | null = null;
    let statusHandler: ((status: ConnectionStatus) => void) | null = null;
    let missingHandler: (() => void) | null = null;
    const client: HarnessClient = {
      connect: vi.fn((conversationId: string) => {
        clientsByConversation.set(conversationId, client);
      }),
      send: vi.fn<(event: ClientEvent) => void>(),
      disconnect: vi.fn(),
      onEvent: vi.fn((handler: (event: ServerEvent) => void) => {
        eventHandler = handler;
      }),
      onStatusChange: vi.fn((handler: (status: ConnectionStatus) => void) => {
        statusHandler = handler;
      }),
      hasWaitingFrames: () => false,
      onWaitingOver: vi.fn(),
      onMissing: vi.fn((handler: () => void) => {
        missingHandler = handler;
      }),
      fireEvent(event: ServerEvent) {
        eventHandler?.(event);
      },
      fireStatus(status: ConnectionStatus) {
        statusHandler?.(status);
      },
      fireMissing() {
        missingHandler?.();
      },
    };
    clients.push(client);
    return client;
  }

  return {
    get client() {
      return clients.at(-1)!;
    },
    clientFor(conversationId: string) {
      return clientsByConversation.get(conversationId);
    },
    factory: vi.fn(createClient),
    submittedClientId(conversationId?: string) {
      const client = conversationId ? clientsByConversation.get(conversationId) : clients.at(-1);
      const event = client?.send.mock.lastCall?.[0];
      if (event?.type !== "send_message" || !event.client_id) throw new Error("No submitted client ID");
      return event.client_id;
    },
    fireEvent(event: ServerEvent, conversationId?: string) {
      (conversationId
        ? clientsByConversation.get(conversationId)
        : clients[0]
      )?.fireEvent(event);
    },
    acknowledgeTurn(turnId: string, conversationId?: string) {
      const client = conversationId ? clientsByConversation.get(conversationId) : clients[0];
      const sent = client?.send.mock.calls.findLast(([event]) => event.type === "send_message")?.[0];
      if (sent?.type !== "send_message" || !sent.client_id) {
        throw new Error("No client request to acknowledge");
      }
      client?.fireEvent({
        type: "turn_started",
        client_id: sent.client_id,
        turn_id: turnId,
        thread_id: sent.thread_id ?? "root-thread",
      });
    },
    fireStatus(status: ConnectionStatus, conversationId?: string) {
      (conversationId
        ? clientsByConversation.get(conversationId)
        : clients[0]
      )?.fireStatus(status);
    },
    reset() {
      clients.length = 0;
      clientsByConversation.clear();
      this.factory.mockClear();
    },
  };
});

vi.mock("../lib/api/topics", () => ({
  listTopics: vi.fn(),
  createTopic: vi.fn(),
  updateTopic: vi.fn(),
  deleteTopic: vi.fn(),
  listTopicWorkspaces: vi.fn(),
  attachTopicWorkspace: vi.fn(),
  detachTopicWorkspace: vi.fn(),
  relinkTopicWorkspace: vi.fn(),
  listTopicSessions: vi.fn(),
}));

vi.mock("../lib/api/conversations", () => ({
  listConversations: vi.fn(),
  createConversation: vi.fn(),
  getConversation: vi.fn(),
  deleteConversation: vi.fn(),
  listBranches: vi.fn(),
  createBranch: vi.fn(),
  getThread: vi.fn(),
  abandonThread: vi.fn(),
  getConversationEffort: vi.fn(),
  setConversationEffort: vi.fn(),
}));

vi.mock("../lib/api/agent-definitions", () => ({
  listEffectiveAgentDefinitions: vi.fn(),
}));

vi.mock("../lib/api/materials", () => ({
  listTopicMaterials: vi.fn(),
  listAttachedMaterials: vi.fn(),
  createMaterial: vi.fn(),
}));

vi.mock("../lib/api/sessions", () => ({
  listRecentSessions: vi.fn(),
}));

vi.mock("../lib/api/operator", () => ({
  fetchOperatorOverview: vi.fn(),
  approvePendingAction: vi.fn(),
  rejectPendingAction: vi.fn(),
  pauseSchedule: vi.fn(),
  resumeSchedule: vi.fn(),
  fetchScheduleRuns: vi.fn(),
  listSchedules: vi.fn(),
}));

vi.mock("../lib/api/settings", () => ({
  describeProviderCapabilities: vi.fn(async (request: { protocol: string }) => ({
    sends_earlier_reasoning: request.protocol !== "plugin" && request.protocol !== "codex",
    effort_choices: {},
  })),
  discoverModels: vi.fn(),
  fetchSettings: vi.fn(),
  fetchSettingsChoices: vi.fn(),
  fetchProviderSecrets: vi.fn(),
  fetchProviderWrappers: vi.fn(async () => ({ file: "", saved: [], restart_required: false, offered: [] })),
  restartGateway: vi.fn(),
  saveSettings: vi.fn(),
}));

vi.mock("../lib/api/websocket", () => ({
  createWebSocketClient: websocketHarness.factory,
}));

function makeTopic(overrides: Partial<Topic> = {}): Topic {
  return {
    id: "proj-default",
    name: "default",
    description: "",
    slug: "default",
    created_at: "2026-04-07T12:00:00Z",
    ...overrides,
  };
}

function makeWorkspaceAttachment(
  overrides: Partial<WorkspaceAttachment> = {},
): WorkspaceAttachment {
  return {
    id: "workspace-1",
    topic_id: "proj-default",
    label: "Codebase",
    path: "/missing/codebase",
    canonical_path: "/missing/codebase",
    is_missing: false,
    is_default: true,
    permissions: ["read", "write"],
    is_trusted: true,
    created_at: "2026-04-07T12:00:00Z",
    ...overrides,
  };
}

function makeSettings(
  models: SettingsResponse["models"] = {},
): SettingsResponse {
  const defaultModel = Object.keys(models)[0] ?? "";
  return {
    revision: { gateway_run: "9f1c7c0e-52a4-4d0c-8f0e-3a5b1d2c4e6f", number: 0 },
    providers: defaultModel
      ? {
          local: {
            protocol: "openai",
            base_url: "http://provider.test/v1",
            has_credential: true,
            command: null,
            state_dir: null,
          },
        }
      : {},
    default_provider: defaultModel ? "local" : "",
    models,
    model_effort_choices: {},
    default_model: defaultModel,
    default_model_automatic: false,
    listed_model_counts: {},
    generation_presets: {},
    tools: {
      max_identical_failures: 3,
      shell_timeout_secs: 30,
      python_execute: {
        enabled: true,
        timeout_secs: 30,
        startup_timeout_secs: 10,
        idle_ttl_secs: 60,
        warm_target: 1,
        max_workers: 1,
        runtime_policy: "bundled_then_system",
        runtime_path: null,
      },
      max_output_bytes: 100_000,
      search: null,
      browser: {
        binary_path: null,
        page_idle_secs: 300,
        process_idle_secs: 600,
        max_snapshot_bytes: 40_000,
        screenshots: "actions",
        allow_hosts: [],
      },
      allow: ["*"],
      deny: [],
      bundles: {},
      require_approval: [],
    },
    hitl: { timeout: 300, timeout_policy: "reject" },
    sandbox: { enabled: true, allow_degraded_execution: false, network: "open", egress_hosts: [], environment_passthrough: [], local_sockets: [] },
    context: { diagnose_failures: true, assembly: "default", alternatives: [], timeout: 5, budget: null },
    pricing: { models: {} },
    observability: { force_on: false },
    communication: {
      context_transfer: {
        mode: "none",
        allowed_fields: [],
        summary_budget: null,
        targets: {},
      },
      message_ttl_secs: 86_400,
      expiry_interval_secs: 60,
    },
    display: {},
    sessions: { archive_after_days: 7, max_delegation_depth: 4 },
    memory: { curator: true, curator_idle_minutes: 10 },
    logins: { save_command: "", read_command: "", remove_command: "" },
    attachments: { accepted_schemes: ["https", "data"] },
    connections: { old_servers: [] },
    voice: {},
    restart_required: false,
    can_restart: false,
  };
}

function makeOperatorOverview(
  overrides: Partial<OperatorOverview> = {},
): OperatorOverview {
  return {
    gateway: {
      status: "running",
      health: "healthy",
      shutdown_requested: false,
      seconds_since_activity: 3,
      active_turn_count: 1,
      active_connection_count: 1,
    },
    workflow_runs: [],
    sessions: [
      {
        id: "conv-ops",
        topic_id: "proj-default",
        topic_name: "default",
        created_at: "2026-04-07T12:00:00Z",
        last_activity: "2026-04-07T12:04:00Z",
        message_preview: "Operator view",
        has_interrupted_turn: false,
        has_active_connection: true,
        has_running_turn: true,
        awaiting_approval: false,
        agent_id: "gateway",
        agent_display_name: "Swage default",
        activity: "processing",
      },
    ],
    approvals: [],
    schedules: { schedules: [] },
    channels: {
      channels: [
        {
          integration: "dev_dm",
          status: "active",
          route_count: 1,
          delivery_count: 2,
          last_delivery_at: "2026-04-07T12:04:00Z",
        },
      ],
    },
    devices: [
      {
        device_id: "local",
        label: "Local device",
        kind: "local",
        workspace_root: "/tmp/swage",
        capabilities: [],
        registered_at: "2026-04-07T12:00:00Z",
        state: "connected",
        last_seen_at: null,
        disconnected_at: null,
      },
    ],
    ...overrides,
  };
}

function makeAgentDefinition(
  overrides: Partial<EffectiveAgentDefinitionResponse> = {},
): EffectiveAgentDefinitionResponse {
  return {
    id: "agent-1",
    display_name: "Agent one",
    description: "",
    instructions: "",
    model_id: null,
    tool_permissions: {},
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

async function settleUi(): Promise<void> {
  for (let attempt = 0; attempt < 12; attempt += 1) {
    await Promise.resolve();
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

async function waitForText(text: string): Promise<void> {
  const deadline = Date.now() + 5_000;
  while (Date.now() < deadline) {
    await settleUi();
    if (document.body.textContent?.includes(text)) {
      return;
    }
  }

  throw new Error(`Timed out waiting for text: ${text}`);
}

function setPath(path: string): void {
  window.history.replaceState(null, "", path);
}

/** The form control a visible label names. */
function labelledControl<T extends HTMLElement>(text: string): T | null {
  const label = Array.from(document.querySelectorAll("label")).find(
    (candidate) => candidate.textContent?.trim() === text,
  );
  return label?.htmlFor ? (document.getElementById(label.htmlFor) as T | null) : null;
}

/**
 * The topic of the session in view while it has not started. Swage opens on
 * a session ready for its first message; nothing is created until it is sent.
 */
function draftTopicSelect(): HTMLSelectElement | null {
  return labelledControl<HTMLSelectElement>("Topic");
}

/** Moves the unstarted session in view into a topic, or into no topic. */
async function chooseDraftTopic(topicId: string | null): Promise<void> {
  const topicSelect = draftTopicSelect();
  if (!topicSelect) throw new Error("the draft's topic control is not on screen");
  flushSync(() => {
    topicSelect.value = topicId ?? "";
    topicSelect.dispatchEvent(new Event("change", { bubbles: true }));
  });
  await settleUi();
}

/** A button in the rail of places: Sessions, Activity, Schedules, Settings. */
function placeButton(name: string): HTMLButtonElement | undefined {
  return Array.from(
    document.querySelectorAll<HTMLButtonElement>('nav[aria-label="Places"] button'),
  ).find((button) => button.textContent?.trim() === name);
}

function sessionIndex(): Element | null {
  return document.querySelector('section[aria-label="Sessions"]');
}

/** The session index's row for the session its words name. */
function sessionRow(words: string): HTMLButtonElement | undefined {
  return Array.from(
    sessionIndex()?.querySelectorAll<HTMLButtonElement>("button.row") ?? [],
  ).find((row) => row.textContent?.includes(words));
}

function newSessionButton(): HTMLButtonElement | undefined {
  return Array.from(
    sessionIndex()?.querySelectorAll<HTMLButtonElement>("button") ?? [],
  ).find((button) => button.textContent?.trim() === "New session");
}

/** The session in view: its header, transcript and composer. */
function sessionSection(): Element | null {
  return document.querySelector('section[aria-label="Session"]');
}

function recentSession(
  id: string,
  preview: string,
  topic: Topic = makeTopic(),
): RecentSessionsEntry {
  return {
    source: {
      kind: "conversation",
      session: {
        id,
        topic_id: topic.id,
        topic_name: topic.name,
        agent_id: "gateway",
        agent_display_name: "Swage default",
        origin: { kind: "direct" },
        created_at: "2026-09-15T08:00:00Z",
        last_activity: "2026-09-15T09:00:00Z",
        message_preview: preview,
        has_interrupted_turn: false,
        has_running_turn: false,
        awaiting_approval: false,
      },
    },
    last_activity: "2026-09-15T09:00:00Z",
    automated: [],
  };
}

describe("App", () => {
  let component: MountedComponent | undefined;

  beforeEach(() => {
    websocketHarness.reset();
    // Discard unused one-shot responses as well as calls between journeys.
    vi.resetAllMocks();
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([]);
    // Swage opens on a session ready for its first message, which reads the
    // general scope's list; scopes a journey does not name have no sessions.
    vi.mocked(conversationsApi.listConversations).mockResolvedValue([]);
    setPath("/");
    delete window.swageDesktop;
    localStorage.clear();
    vi.mocked(materialsApi.listTopicMaterials).mockResolvedValue([]);
    vi.mocked(materialsApi.listAttachedMaterials).mockResolvedValue([]);
    // Selecting a conversation lists its branches beside its detail; these
    // journeys run on conversations that have none.
    vi.mocked(conversationsApi.listBranches).mockResolvedValue([]);
    vi.mocked(conversationsApi.getConversation).mockImplementation(async id =>
      makeConversationDetail({ id }));
    vi.mocked(
      agentDefinitionsApi.listEffectiveAgentDefinitions,
    ).mockResolvedValue([]);
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(
      makeOperatorOverview(),
    );
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({
      secrets: [],
      problems: [], managed_backend: { status: "ready", detail: "", key_source: null },
    });
    vi.mocked(settingsApi.fetchSettingsChoices).mockResolvedValue({ catalogues: [] });
    vi.mocked(settingsApi.fetchSettings).mockRejectedValue(
      new Error("settings are not configured in this test"),
    );
    // TopicPicker fetches workspace/session detail on card selection — return
    // empty arrays by default so the picker renders without errors. Individual
    // tests can override these mocks if they exercise the detail panel.
    vi.mocked(topicsApi.listTopicWorkspaces).mockResolvedValue([]);
    vi.mocked(topicsApi.listTopicSessions).mockResolvedValue([]);
  });

  afterEach(async () => {
    if (component) {
      unmount(component);
      component = undefined;
      await settleUi();
    }

    while (document.body.firstChild) {
      document.body.removeChild(document.body.firstChild);
    }

    setPath("/");
    localStorage.clear();
  });

  it("opens on a session in no topic regardless of a previously open topic", async () => {
    const restoredTopic = makeTopic({ id: "proj-restored", name: "Restored" });
    localStorage.setItem("swage:active-topic", restoredTopic.id);
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([
      makeTopic(),
      restoredTopic,
    ]);

    component = mount(App, { target: document.body });
    await settleUi();

    // The page opens on an unstarted session in the general scope, with
    // every session listed beside it. No topic's conversations are loaded
    // until a session brings that topic into view.
    expect(conversationsApi.listConversations).toHaveBeenCalled();
    expect(
      vi.mocked(conversationsApi.listConversations).mock.calls.every(([topicId]) => topicId === null),
    ).toBe(true);
    expect(sessionIndex()).not.toBeNull();
    expect(draftTopicSelect()?.value).toBe("");
    expect(conversationsApi.createConversation).not.toHaveBeenCalled();
  });

  it("starts a general-assistant session from the opening page and creates it on the first message", async () => {
    const created: ConversationResponse = { permission_preset: "workspace", ask_before_changes: false,
      id: "conv-general",
      agent_id: "gateway",
      agent_display_name: "Swage default",
      created_at: "2026-04-07T12:03:00Z",
      last_activity: "2026-04-07T12:03:00Z",
    };
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([makeTopic()]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([]);
    vi.mocked(conversationsApi.createConversation).mockResolvedValueOnce(
      created,
    );

    component = mount(App, { target: document.body });
    await settleUi();

    // The shell opens in the general scope with the composer, and nothing
    // has been created yet.
    const topic = draftTopicSelect();
    expect(topic?.value).toBe("");
    expect(topic?.selectedOptions[0]?.textContent).toBe("General (default)");
    expect(conversationsApi.createConversation).not.toHaveBeenCalled();
    expect(
      agentDefinitionsApi.listEffectiveAgentDefinitions,
    ).toHaveBeenCalledWith(null);

    const textarea = document.querySelector<HTMLTextAreaElement>("textarea");
    flushSync(() => {
      textarea!.value = "Hello, general assistant";
      textarea!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() =>
      document.querySelector<HTMLButtonElement>(".action.send")!.click(),
    );
    await settleUi();

    expect(conversationsApi.createConversation).toHaveBeenCalledWith(
      null,
      null,
      null,
      null,
      null,
    );
    expect(window.location.pathname).toBe("/conversations/conv-general");
    expect(websocketHarness.client.connect).toHaveBeenCalledWith(
      "conv-general",
    );
  });

  it("records the agent chosen in an unstarted session after moving it to a topic", async () => {
    const topic = makeTopic();
    const agent = makeAgentDefinition({ id: "topic-reviewer", display_name: "Topic reviewer" });
    let finishLoadingSessions!: (sessions: ConversationSummary[]) => void;
    const sessions = new Promise<ConversationSummary[]>((resolve) => {
      finishLoadingSessions = resolve;
    });
    vi.mocked(topicsApi.listTopics).mockResolvedValue([topic]);
    vi.mocked(conversationsApi.listConversations).mockImplementation(
      async (topicId) => (topicId === topic.id ? sessions : []),
    );
    vi.mocked(agentDefinitionsApi.listEffectiveAgentDefinitions).mockImplementation(
      async (topicId) => topicId === topic.id ? [agent] : [],
    );
    vi.mocked(conversationsApi.createConversation).mockResolvedValueOnce({ permission_preset: "workspace", ask_before_changes: false,
      id: "conv-topic-reviewer",
      topic_id: topic.id,
      agent_id: agent.id,
      agent_display_name: agent.display_name,
      created_at: "2026-04-07T12:03:00Z",
      last_activity: "2026-04-07T12:03:00Z",
    });

    vi.mocked(conversationsApi.getConversation).mockResolvedValueOnce(makeConversationDetail({
      id: "conv-topic-reviewer", topic_id: topic.id, agent_id: agent.id, agent_display_name: agent.display_name,
    }));

    component = mount(App, { target: document.body });
    await settleUi();

    await chooseDraftTopic(topic.id);
    expect(conversationsApi.listConversations).toHaveBeenCalledWith(topic.id);
    expect(draftTopicSelect()?.value).toBe(topic.id);

    // The topic's agents are offered once its scope has loaded.
    finishLoadingSessions([]);
    await waitForText(agent.display_name);
    const agentPicker = () => sessionSection()?.querySelector<HTMLSelectElement>(
      'select[aria-label="Agent"]',
    );
    expect(Array.from(agentPicker()!.options, (option) => option.value)).toContain(agent.id);
    flushSync(() => {
      agentPicker()!.value = agent.id;
      agentPicker()!.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await settleUi();
    expect(conversationsApi.createConversation).not.toHaveBeenCalled();
    expect(agentPicker()?.value).toBe(agent.id);

    sendDraft();
    await settleUi();

    expect(conversationsApi.createConversation).toHaveBeenCalledExactlyOnceWith(
      topic.id, null, agent.id, null,
      null,
    );
    expect(window.location.pathname).toBe("/conversations/conv-topic-reviewer");
    expect(document.querySelector('[aria-label="Session agent"]')?.textContent).toBe(agent.display_name);
  });

  it("sends a first message to the session made for it, and keeps that session out of the scope the user moved to meanwhile", async () => {
    const topic = makeTopic();
    let resolveCreation: (value: ConversationResponse) => void = () => {};
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([topic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValue([]);
    vi.mocked(conversationsApi.createConversation).mockReturnValueOnce(
      new Promise<ConversationResponse>((resolve) => {
        resolveCreation = resolve;
      }),
    );

    component = mount(App, { target: document.body });
    await settleUi();
    await chooseDraftTopic(topic.id);

    // The first message starts creating a session in the topic...
    const textarea = document.querySelector<HTMLTextAreaElement>("textarea");
    flushSync(() => {
      textarea!.value = "Start in the topic";
      textarea!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() =>
      document.querySelector<HTMLButtonElement>(".action.send")!.click(),
    );
    await settleUi();
    expect(conversationsApi.createConversation).toHaveBeenCalledWith(
      topic.id,
      null,
      null,
      null,
      null,
    );

    // ...and the user moves the unstarted session out of the topic before
    // it settles.
    await chooseDraftTopic(null);

    resolveCreation({ permission_preset: "workspace", ask_before_changes: false,
      id: "conv-late",
      agent_id: "gateway",
      agent_display_name: "Swage default",
      topic_id: topic.id,
      created_at: "2026-04-07T12:03:00Z",
      last_activity: "2026-04-07T12:03:00Z",
    });
    await settleUi();

    // The late session is not activated where the user now stands.
    expect(window.location.pathname).toBe("/");
    expect(draftTopicSelect()?.value).toBe("");
    // The message goes to the session it was sent in, and leaves the box.
    expect(websocketHarness.clientFor("conv-late")!.send).toHaveBeenCalledWith(
      expect.objectContaining({ type: "send_message", content: "Start in the topic" }),
    );
    expect(document.querySelector<HTMLTextAreaElement>("textarea")!.value).toBe("");
  });

  it("moves an unstarted session into a topic created from its topic choice", async () => {
    const created = makeTopic({ id: "proj-tides", name: "Tides", slug: "tides" });
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([makeTopic()]);
    vi.mocked(topicsApi.createTopic).mockResolvedValueOnce(created);
    vi.mocked(conversationsApi.createConversation).mockResolvedValueOnce({
      permission_preset: "workspace", ask_before_changes: false,
      id: "conv-tides",
      topic_id: created.id,
      agent_id: "gateway",
      agent_display_name: "Swage default",
      created_at: "2026-04-07T12:03:00Z",
      last_activity: "2026-04-07T12:03:00Z",
    });

    component = mount(App, { target: document.body });
    await settleUi();

    const topicSelect = draftTopicSelect()!;
    const newTopic = Array.from(topicSelect.options).find(
      (option) => option.textContent === "New topic…",
    );
    expect(newTopic).toBeDefined();
    flushSync(() => {
      topicSelect.value = newTopic!.value;
      topicSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });
    // Asking for a new topic names it first; the session stays where it was.
    expect(topicSelect.value).toBe("");
    const name = labelledControl<HTMLInputElement>("Name the new topic")!;
    expect(name).not.toBeNull();
    flushSync(() => {
      name.value = "Tides";
      name.dispatchEvent(new Event("input", { bubbles: true }));
    });
    const createButton = Array.from(document.querySelectorAll<HTMLButtonElement>("button")).find(
      (button) => button.textContent?.trim() === "Create topic",
    )!;
    flushSync(() => createButton.click());
    await settleUi();

    expect(topicsApi.createTopic).toHaveBeenCalledWith({ name: "Tides" });
    expect(labelledControl("Name the new topic")).toBeNull();
    expect(draftTopicSelect()?.value).toBe(created.id);
    expect(conversationsApi.listConversations).toHaveBeenCalledWith(created.id);
    expect(conversationsApi.createConversation).not.toHaveBeenCalled();

    sendDraft();
    await settleUi();
    expect(conversationsApi.createConversation).toHaveBeenCalledExactlyOnceWith(
      created.id, null, null, null,
      null,
    );
    expect(window.location.pathname).toBe("/conversations/conv-tides");
  });

  it("sends nothing, to either conversation, from a send refused while an effort change was on its way", async () => {
    const topic = makeTopic({ effective_default_model: "levels-model" });
    const first = makeConversationSummary({ id: "conv-first", message_preview: "First session" });
    const second = makeConversationSummary({ id: "conv-second", message_preview: "Second session" });
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([topic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValue([first, second]);
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([
      recentSession(first.id, "First session", topic),
      recentSession(second.id, "Second session", topic),
    ]);
    vi.mocked(conversationsApi.getConversation).mockImplementation(async (id) =>
      makeConversationDetail({ id, topic_id: topic.id, selected_model_id: "levels-model", effort: "low" }));
    vi.mocked(conversationsApi.getConversationEffort).mockResolvedValue("low");
    let land!: (effort: Effort | null) => void;
    vi.mocked(conversationsApi.setConversationEffort).mockReturnValue(new Promise((resolve) => { land = resolve; }));
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue({
      ...makeSettings({
        "levels-model": {
          provider_id: "local", model_id: "levels-model", aliases: [], generation_preset: null, default_effort: null,
        },
      }),
      model_effort_choices: { "levels-model": { levels: ["low", "high"] } },
    });

    window.history.pushState(null, "", `/conversations/${first.id}`);
    component = mount(App, { target: document.body });
    await settleUi();
    const effort = document.querySelector<HTMLSelectElement>('select[aria-label="Effort"]')!;
    flushSync(() => {
      effort.value = "high";
      effort.dispatchEvent(new Event("change", { bubbles: true }));
    });
    const textarea = document.querySelector<HTMLTextAreaElement>("textarea")!;
    flushSync(() => {
      textarea.value = "Only for first";
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() => document.querySelector<HTMLButtonElement>(".action.send")!.click());

    flushSync(() => sessionRow("Second session")!.click());
    await settleUi();
    expect(window.location.pathname).toBe(`/conversations/${second.id}`);
    land("high");
    await settleUi();

    for (const id of [first.id, second.id]) {
      expect(websocketHarness.clientFor(id)?.send ?? vi.fn()).not.toHaveBeenCalledWith(
        expect.objectContaining({ type: "send_message" }),
      );
    }
  });

  it("keeps a first message out of the session opened while its own was being made, and sends it to its own", async () => {
    const topic = makeTopic();
    const destination = makeConversationSummary({ id: "destination", message_preview: "Existing session" });
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([topic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValue([destination]);
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([
      recentSession(destination.id, "Existing session", topic),
    ]);
    vi.mocked(conversationsApi.getConversation).mockResolvedValue(
      makeConversationDetail({ id: destination.id, topic_id: topic.id }),
    );
    let finishCreation!: (value: ConversationResponse) => void;
    vi.mocked(conversationsApi.createConversation).mockReturnValueOnce(
      new Promise((resolve) => { finishCreation = resolve; }),
    );

    component = mount(App, { target: document.body });
    await settleUi();
    await chooseDraftTopic(topic.id);
    sendDraft();
    expect(conversationsApi.createConversation).toHaveBeenCalledTimes(1);

    flushSync(() => sessionRow("Existing session")!.click());
    await settleUi();
    expect(window.location.pathname).toBe("/conversations/destination");
    const client = websocketHarness.clientFor(destination.id)!;
    expect(client.connect).toHaveBeenCalledWith(destination.id);

    finishCreation({
      permission_preset: "workspace", ask_before_changes: false,
      id: "superseded",
      topic_id: topic.id,
      agent_id: "gateway",
      agent_display_name: "Swage default",
      created_at: "2026-04-07T12:03:00Z",
      last_activity: "2026-04-07T12:03:00Z",
    });
    await settleUi();

    expect(window.location.pathname).toBe("/conversations/destination");
    expect(document.querySelector(".message-display")).not.toBeNull();
    expect(document.body.textContent).not.toContain("Could not create a conversation");
    expect(client.send).not.toHaveBeenCalledWith(expect.objectContaining({ type: "send_message" }));
    expect(websocketHarness.clientFor("superseded")!.send).toHaveBeenCalledWith(
      expect.objectContaining({ type: "send_message" }),
    );
  });

  it("lists every session beside the opening page and resumes one from it", async () => {
    const defaultTopic = makeTopic();
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValueOnce([
      recentSession("conv-recent", "Pick up where we left off", defaultTopic),
    ]);
    vi.mocked(conversationsApi.getConversation).mockResolvedValue(
      makeConversationDetail({ id: "conv-recent", topic_id: defaultTopic.id }),
    );
    vi.mocked(conversationsApi.listConversations).mockImplementation(async (topicId) =>
      topicId === defaultTopic.id
        ? [makeConversationSummary({ id: "conv-recent", message_preview: "Pick up where we left off" })]
        : [],
    );

    component = mount(App, { target: document.body });
    await waitForText("Pick up where we left off");
    expect(sessionsApi.listRecentSessions).toHaveBeenCalledWith(null, false);
    // The session list sits beside an unstarted session.
    expect(draftTopicSelect()).not.toBeNull();

    const row = sessionRow("Pick up where we left off");
    if (!row) throw new Error("recent session row missing");
    flushSync(() => row.click());
    await settleUi();

    expect(window.location.pathname).toBe("/conversations/conv-recent");
    expect(websocketHarness.client.connect).toHaveBeenCalledWith("conv-recent");
    expect(conversationsApi.listConversations).toHaveBeenCalledWith(
      defaultTopic.id,
    );
    expect(draftTopicSelect()).toBeNull();
    // The session carries its topic, which leads to that topic's settings.
    const topicLink = sessionSection()?.querySelector<HTMLButtonElement>(
      'button[title="Open this topic\'s settings"]',
    );
    expect(topicLink?.textContent).toBe(defaultTopic.name);
    expect(sessionRow("Pick up where we left off")?.getAttribute("aria-current")).toBe("true");
  });

  it("connects exactly once when popstate selects a different conversation", async () => {
    const defaultTopic = makeTopic();
    const first = makeConversationSummary({ id: "conv-first" });
    const second = makeConversationSummary({ id: "conv-second" });

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      first,
      second,
    ]);
    vi.mocked(conversationsApi.getConversation).mockImplementation(async (id) =>
      makeConversationDetail({ id }),
    );

    setPath(`/conversations/${first.id}`);
    window.history.pushState(null, "", `/conversations/${second.id}`);
    const historyLength = window.history.length;
    component = mount(App, { target: document.body });
    await settleUi();

    expect(window.history.length).toBe(historyLength);
    expect(websocketHarness.client.connect).toHaveBeenCalledTimes(1);
    expect(websocketHarness.client.connect).toHaveBeenLastCalledWith(second.id);

    websocketHarness.client.connect.mockClear();
    setPath(`/conversations/${first.id}`);
    window.dispatchEvent(new PopStateEvent("popstate"));
    await settleUi();

    expect(window.location.pathname).toBe(`/conversations/${first.id}`);
    await vi.waitFor(() =>
      expect(websocketHarness.client.connect).toHaveBeenCalledTimes(1),
    );
    expect(websocketHarness.client.connect).toHaveBeenCalledWith(first.id);
  });

  it("connects the shown deep link even when its scope list fails", async () => {
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([makeTopic()]);
    vi.mocked(conversationsApi.getConversation).mockResolvedValue(
      makeConversationDetail({ id: "conv-linked", messages: [{
        role: "assistant", content: "Visible linked conversation",
        timestamp: "2026-04-07T12:01:00Z", turn_state: "completed",
      }] }),
    );
    vi.mocked(conversationsApi.listConversations).mockRejectedValueOnce(new Error("Scope list unavailable"));
    setPath("/conversations/conv-linked");
    component = mount(App, { target: document.body });
    await settleUi();

    expect(document.querySelector(".message-display")?.textContent).toContain("Visible linked conversation");
    expect(websocketHarness.clientFor("conv-linked")).toBeDefined();
    expect(websocketHarness.clientFor("conv-linked")!.connect).toHaveBeenCalledWith("conv-linked");
    expect(document.body.textContent).toContain("Scope list unavailable");
  });

  it("restores a deep-linked conversation on startup and opens its WebSocket", async () => {
    const defaultTopic = makeTopic();
    const linkedConversation = makeConversationSummary({
      id: "conv-linked",
      opening_message: "Deep-linked conversation",
    });

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      makeConversationSummary({ id: "conv-other", message_preview: "Other" }),
      linkedConversation,
    ]);
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([
      recentSession("conv-other", "Other", defaultTopic),
      recentSession("conv-linked", "Deep-linked conversation", defaultTopic),
    ]);
    vi.mocked(conversationsApi.getConversation).mockResolvedValue(
      makeConversationDetail({
        id: "conv-linked",
        messages: [
          {
            role: "assistant",
            content: "Restored from URL",
            timestamp: "2026-04-07T12:01:00Z",
            turn_state: "completed",
          },
        ],
      }),
    );

    window.history.pushState(null, "", "/conversations/conv-linked");
    const historyLength = window.history.length;
    component = mount(App, { target: document.body });
    await settleUi();

    expect(topicsApi.listTopics).toHaveBeenCalledTimes(1);
    expect(conversationsApi.listConversations).toHaveBeenCalledWith(
      defaultTopic.id,
    );
    expect(conversationsApi.getConversation).toHaveBeenCalledWith(
      "conv-linked",
    );
    expect(websocketHarness.client.connect).toHaveBeenCalledTimes(1);
    expect(websocketHarness.client.connect).toHaveBeenCalledWith("conv-linked");
    expect(window.location.pathname).toBe("/conversations/conv-linked");

    const current = sessionIndex()?.querySelector('button.row[aria-current="true"]');
    expect(current?.textContent).toContain("Deep-linked conversation");
    expect(sessionSection()?.querySelector("h1")?.textContent).toBe("Deep-linked conversation");
    expect(document.querySelector(".message-display")?.textContent).toContain(
      "Restored from URL",
    );

    const popped = new Promise<void>((resolve) => {
      window.addEventListener("popstate", () => resolve(), { once: true });
    });
    window.history.back();
    await popped;
    await settleUi();

    expect(websocketHarness.client.connect).toHaveBeenCalledTimes(1);
    expect(window.location.pathname).toBe("/");
    expect(window.history.length).toBe(historyLength);

    // Back at the root, an unstarted session is in view in place of the
    // conversation, and nothing in the list is marked as in view.
    expect(draftTopicSelect()).not.toBeNull();
    expect(document.querySelector(".message-display")?.textContent).not.toContain(
      "Restored from URL",
    );
    expect(sessionIndex()?.querySelector('button.row[aria-current="true"]')).toBeNull();
  });

  it.each([false, true])("keeps session agent names across topics and reload when definitions fail: %s", async (failDefinitions) => {
    const firstTopic = makeTopic({ id: "first-topic", name: "First" });
    const secondTopic = makeTopic({ id: "second-topic", name: "Second" });
    vi.mocked(topicsApi.listTopics).mockResolvedValue([firstTopic, secondTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValue([]);
    vi.mocked(conversationsApi.getConversation).mockImplementation(async (id) =>
      makeConversationDetail({
        id,
        topic_id: id === "first-session" ? firstTopic.id : secondTopic.id,
        agent_id: "shared-reader",
        agent_display_name: id === "first-session" ? "First reader" : "Second reader",
      }),
    );
    let finishDefinitions!: () => void;
    vi.mocked(agentDefinitionsApi.listEffectiveAgentDefinitions).mockImplementation(async (topicId) => {
      if (topicId === firstTopic.id) return [makeAgentDefinition({ id: "shared-reader", display_name: "First reader" })];
      await new Promise<void>((resolve) => { finishDefinitions = resolve; });
      if (failDefinitions) throw new Error("second topic definitions unavailable");
      return [makeAgentDefinition({ id: "shared-reader", display_name: "Second reader" })];
    });
    setPath("/conversations/first-session");
    component = mount(App, { target: document.body });
    const label = () => document.querySelector('[aria-label="Session agent"]')?.textContent;
    await vi.waitFor(() => expect(label()).toBe("First reader"));
    setPath("/conversations/second-session");
    window.dispatchEvent(new PopStateEvent("popstate"));
    await vi.waitFor(() => expect(finishDefinitions).toBeTypeOf("function"));
    await vi.waitFor(() => expect(label()).toBe("Second reader"));
    finishDefinitions();
    await settleUi();
    expect(label()).toBe("Second reader");

    unmount(component);
    component = undefined;
    vi.mocked(agentDefinitionsApi.listEffectiveAgentDefinitions).mockResolvedValue([]);
    component = mount(App, { target: document.body });
    await vi.waitFor(() => expect(label()).toBe("Second reader"));
  });

  it("keeps the gateway available when startup agent inventory loading fails", async () => {
    const defaultTopic = makeTopic();
    const linkedConversation = makeConversationSummary({ id: "conv-linked" });
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      linkedConversation,
    ]);
    vi.mocked(conversationsApi.getConversation).mockResolvedValue(
      makeConversationDetail({ id: linkedConversation.id }),
    );
    vi.mocked(
      agentDefinitionsApi.listEffectiveAgentDefinitions,
    ).mockRejectedValueOnce(new Error("agent inventory unavailable"));
    window.history.replaceState(
      null,
      "",
      `/conversations/${linkedConversation.id}`,
    );

    component = mount(App, { target: document.body });
    await settleUi();

    expect(
      agentDefinitionsApi.listEffectiveAgentDefinitions,
    ).toHaveBeenCalledWith(defaultTopic.id);
    expect(sessionIndex()).not.toBeNull();
    expect(sessionSection()).not.toBeNull();
    expect(document.querySelector(".error-screen")).toBeNull();
  });

  it("falls back to the root with a notice for a stale deep link", async () => {
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([makeTopic()]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([]);
    vi.mocked(conversationsApi.getConversation).mockRejectedValueOnce(
      new Error("HTTP 404 from GET /api/conversations/stale-id"),
    );

    window.history.replaceState(null, "", "/conversations/stale-id");
    component = mount(App, { target: document.body });
    await settleUi();

    expect(conversationsApi.getConversation).toHaveBeenCalledWith("stale-id");
    expect(window.location.pathname).toBe("/");
    expect(document.querySelector('[role="alert"]')?.textContent).toContain(
      "That session no longer exists. It may have been deleted.",
    );
    expect(websocketHarness.clientFor("stale-id")).toBeUndefined();
    await chooseDraftTopic("proj-default");
    expect(
      document.querySelector<HTMLTextAreaElement>(
        'textarea[aria-label="Message"]',
      ),
    ).not.toBeNull();
  });

  it("shows the not-found notice when popstate restores a deleted conversation", async () => {
    let popstateHandler: EventListener | null = null;
    const addEventListener = window.addEventListener.bind(window);
    const addEventListenerSpy = vi
      .spyOn(window, "addEventListener")
      .mockImplementation(
        (
          type: string,
          listener: EventListenerOrEventListenerObject,
          options?: boolean | AddEventListenerOptions,
        ) => {
          if (type === "popstate") {
            popstateHandler =
              typeof listener === "function"
                ? listener
                : (event) => listener.handleEvent(event);
            return;
          }
          addEventListener(type, listener, options);
        },
      );

    const deletedConversation = makeConversationSummary({ id: "deleted-id" });
    const replacementConversation: ConversationResponse = { permission_preset: "workspace", ask_before_changes: false,
      id: "replacement-id",
      agent_id: "gateway",
      agent_display_name: "Swage default",
      topic_id: "proj-default",
      created_at: "2026-04-07T12:03:00Z",
      last_activity: "2026-04-07T12:03:00Z",
    };
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([makeTopic()]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      deletedConversation,
    ]);
    vi.mocked(conversationsApi.getConversation)
      .mockResolvedValueOnce(
        makeConversationDetail({
          id: deletedConversation.id,
          messages: [
            {
              role: "assistant",
              content: "Present before server-side deletion",
              timestamp: "2026-04-07T12:01:00Z",
              turn_state: "completed",
            },
          ],
        }),
      )
      .mockRejectedValueOnce(
        new Error("HTTP 404 from GET /api/conversations/deleted-id"),
      );
    vi.mocked(conversationsApi.createConversation).mockResolvedValueOnce(
      replacementConversation,
    );

    setPath(`/conversations/${deletedConversation.id}`);
    component = mount(App, { target: document.body });
    await settleUi();
    addEventListenerSpy.mockRestore();

    expect(document.querySelector(".message-display")?.textContent).toContain(
      "Present before server-side deletion",
    );
    expect(websocketHarness.client.connect).toHaveBeenCalledTimes(1);

    expect(popstateHandler).not.toBeNull();
    setPath("/");
    popstateHandler!(new PopStateEvent("popstate"));
    await settleUi();
    setPath(`/conversations/${deletedConversation.id}`);
    popstateHandler!(new PopStateEvent("popstate"));
    await settleUi();

    expect(conversationsApi.getConversation).toHaveBeenCalledTimes(2);
    expect(conversationsApi.getConversation).toHaveBeenLastCalledWith(
      "deleted-id",
    );
    expect(window.location.pathname).toBe("/");
    expect(document.querySelector('[role="alert"]')?.textContent).toContain(
      "That session no longer exists. It may have been deleted.",
    );
    expect(
      websocketHarness.clientFor(deletedConversation.id)?.connect,
    ).toHaveBeenCalledTimes(1);
    expect(
      websocketHarness.clientFor(deletedConversation.id)?.disconnect,
    ).toHaveBeenCalledOnce();
    expect(document.body.textContent).not.toContain(
      "Present before server-side deletion",
    );

    const dismissButton = document.querySelector<HTMLButtonElement>(
      'button[aria-label="Dismiss notice"]',
    );
    expect(dismissButton).not.toBeNull();
    flushSync(() => dismissButton!.click());

    const textarea = document.querySelector<HTMLTextAreaElement>(
      'textarea[aria-label="Message"]',
    );
    expect(textarea).not.toBeNull();
    flushSync(() => {
      textarea!.value = "Continue after recovery";
      textarea!.dispatchEvent(new Event("input", { bubbles: true }));
    });

    const sendButton =
      document.querySelector<HTMLButtonElement>(".action.send");
    expect(sendButton).not.toBeNull();
    flushSync(() => sendButton!.click());
    await settleUi();

    expect(conversationsApi.createConversation).toHaveBeenCalledWith(
      "proj-default",
      null,
      null,
      null,
      null,
    );
    expect(
      websocketHarness.clientFor(replacementConversation.id)?.connect,
    ).toHaveBeenCalledWith(replacementConversation.id);
  });

  it("shows the not-found notice when popstate restores a stale ID with no active conversation", async () => {
    let popstateHandler: EventListener | null = null;
    const addEventListener = window.addEventListener.bind(window);
    const addEventListenerSpy = vi
      .spyOn(window, "addEventListener")
      .mockImplementation(
        (
          type: string,
          listener: EventListenerOrEventListenerObject,
          options?: boolean | AddEventListenerOptions,
        ) => {
          if (type === "popstate") {
            popstateHandler =
              typeof listener === "function"
                ? listener
                : (event) => listener.handleEvent(event);
            return;
          }
          addEventListener(type, listener, options);
        },
      );

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([makeTopic()]);
    component = mount(App, { target: document.body });
    await settleUi();
    addEventListenerSpy.mockRestore();

    vi.mocked(conversationsApi.getConversation).mockRejectedValueOnce(
      new Error("HTTP 404 from GET /api/conversations/stale-id"),
    );
    expect(popstateHandler).not.toBeNull();
    setPath("/conversations/stale-id");
    popstateHandler!(new PopStateEvent("popstate"));
    await settleUi();

    expect(conversationsApi.getConversation).toHaveBeenCalledWith("stale-id");
    expect(window.location.pathname).toBe("/");
    expect(document.querySelector('[role="alert"]')?.textContent).toContain(
      "That session no longer exists. It may have been deleted.",
    );
    expect(websocketHarness.clientFor("stale-id")).toBeUndefined();
  });

  it("keeps the active conversation when its route existence check fails transiently", async () => {
    let popstateHandler: EventListener | null = null;
    const addEventListener = window.addEventListener.bind(window);
    const addEventListenerSpy = vi
      .spyOn(window, "addEventListener")
      .mockImplementation(
        (
          type: string,
          listener: EventListenerOrEventListenerObject,
          options?: boolean | AddEventListenerOptions,
        ) => {
          if (type === "popstate") {
            popstateHandler =
              typeof listener === "function"
                ? listener
                : (event) => listener.handleEvent(event);
            return;
          }
          addEventListener(type, listener, options);
        },
      );
    const activeConversation = makeConversationSummary({ id: "active-id" });
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([makeTopic()]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      activeConversation,
    ]);
    vi.mocked(conversationsApi.getConversation)
      .mockResolvedValueOnce(
        makeConversationDetail({
          id: activeConversation.id,
          messages: [
            {
              role: "assistant",
              content: "Still active after gateway trouble",
              timestamp: "2026-04-07T12:01:00Z",
              turn_state: "completed",
            },
          ],
        }),
      )
      .mockRejectedValueOnce(
        new Error("HTTP 503 from GET /api/conversations/active-id"),
      );

    setPath(`/conversations/${activeConversation.id}`);
    component = mount(App, { target: document.body });
    await settleUi();
    addEventListenerSpy.mockRestore();

    expect(popstateHandler).not.toBeNull();
    setPath("/settings/providers");
    popstateHandler!(new PopStateEvent("popstate"));
    await settleUi();
    setPath(`/conversations/${activeConversation.id}`);
    popstateHandler!(new PopStateEvent("popstate"));
    await settleUi();

    expect(window.location.pathname).toBe(
      `/conversations/${activeConversation.id}`,
    );
    expect(document.querySelector(".message-display")?.textContent).toContain(
      "Still active after gateway trouble",
    );
    expect(document.querySelector('[role="alert"]')).toBeNull();
    expect(websocketHarness.client.disconnect).not.toHaveBeenCalled();
  });

  it("keeps an effort changed in a conversation across a visit to Settings and browser Back", async () => {
    let popstateHandler: EventListener | null = null;
    const addEventListener = window.addEventListener.bind(window);
    const addEventListenerSpy = vi
      .spyOn(window, "addEventListener")
      .mockImplementation(
        (
          type: string,
          listener: EventListenerOrEventListenerObject,
          options?: boolean | AddEventListenerOptions,
        ) => {
          if (type === "popstate") {
            popstateHandler =
              typeof listener === "function"
                ? listener
                : (event) => listener.handleEvent(event);
            return;
          }
          addEventListener(type, listener, options);
        },
      );
    const topic = makeTopic({ effective_default_model: "levels-model" });
    const conversation = makeConversationSummary({ id: "conv-effort" });
    // The gateway's own record of the conversation's effort.
    let stored: Effort | null = "low";
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([topic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValue([conversation]);
    vi.mocked(conversationsApi.getConversation).mockImplementation(async () =>
      makeConversationDetail({
        id: conversation.id, topic_id: topic.id, selected_model_id: "levels-model", effort: stored,
      }));
    vi.mocked(conversationsApi.getConversationEffort).mockImplementation(async () => stored);
    vi.mocked(conversationsApi.setConversationEffort).mockImplementation(async (_id, effort) => {
      stored = effort;
      return stored;
    });
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue({
      ...makeSettings({
        "levels-model": {
          provider_id: "local", model_id: "levels-model", aliases: [], generation_preset: null, default_effort: null,
        },
      }),
      model_effort_choices: { "levels-model": { levels: ["low", "high"] } },
    });

    window.history.pushState(null, "", `/conversations/${conversation.id}`);
    component = mount(App, { target: document.body });
    await settleUi();
    const effort = () => document.querySelector<HTMLSelectElement>('select[aria-label="Effort"]')!;
    expect(effort().value).toBe("low");

    for (const [chosen, shown] of [["high", "high"], ["", ""]] as const) {
      flushSync(() => {
        effort().value = chosen;
        effort().dispatchEvent(new Event("change", { bubbles: true }));
      });
      await settleUi();
      expect(effort().value).toBe(shown);

      flushSync(() => placeButton("Settings")!.click());
      await settleUi();
      expect(window.location.pathname).toBe("/settings/providers");
      setPath(`/conversations/${conversation.id}`);
      popstateHandler!(new PopStateEvent("popstate"));
      await settleUi();
      expect(effort().value).toBe(shown);
    }
    addEventListenerSpy.mockRestore();
  });

  it("shows the end of an effort change made before a visit to Settings once it lands after browser Back", async () => {
    for (const outcome of ["land", "refuse"] as const) {
      let popstateHandler: EventListener | null = null;
      const addEventListener = window.addEventListener.bind(window);
      const addEventListenerSpy = vi
        .spyOn(window, "addEventListener")
        .mockImplementation(
          (
            type: string,
            listener: EventListenerOrEventListenerObject,
            options?: boolean | AddEventListenerOptions,
          ) => {
            if (type === "popstate") {
              popstateHandler =
                typeof listener === "function"
                  ? listener
                  : (event) => listener.handleEvent(event);
              return;
            }
            addEventListener(type, listener, options);
          },
        );
      const topic = makeTopic({ effective_default_model: "levels-model" });
      const conversation = makeConversationSummary({ id: `conv-held-${outcome}` });
      // The gateway's own record of the conversation's effort.
      let stored: Effort | null = "low";
      vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([topic]);
      vi.mocked(conversationsApi.listConversations).mockResolvedValue([conversation]);
      vi.mocked(conversationsApi.getConversation).mockImplementation(async () =>
        makeConversationDetail({
          id: conversation.id, topic_id: topic.id, selected_model_id: "levels-model", effort: stored,
        }));
      vi.mocked(conversationsApi.getConversationEffort).mockImplementation(async () => stored);
      let land!: () => void;
      let refuse!: () => void;
      vi.mocked(conversationsApi.setConversationEffort).mockImplementation((_id, effort) =>
        new Promise((resolve, reject) => {
          land = () => { stored = effort; resolve(effort); };
          refuse = () => reject(new Error("gateway away"));
        }));
      vi.mocked(settingsApi.fetchSettings).mockResolvedValue({
        ...makeSettings({
          "levels-model": {
            provider_id: "local", model_id: "levels-model", aliases: [], generation_preset: null, default_effort: null,
          },
        }),
        model_effort_choices: { "levels-model": { levels: ["low", "high"] } },
      });

      window.history.pushState(null, "", `/conversations/${conversation.id}`);
      component = mount(App, { target: document.body });
      await settleUi();
      const effort = () => document.querySelector<HTMLSelectElement>('select[aria-label="Effort"]')!;
      flushSync(() => {
        effort().value = "high";
        effort().dispatchEvent(new Event("change", { bubbles: true }));
      });
      flushSync(() => placeButton("Settings")!.click());
      await settleUi();
      setPath(`/conversations/${conversation.id}`);
      popstateHandler!(new PopStateEvent("popstate"));
      await settleUi();
      expect(effort().value).toBe("low");

      if (outcome === "land") land();
      else refuse();
      await settleUi();
      if (outcome === "land") {
        expect(effort().value).toBe("high");
        expect(document.body.textContent).not.toContain("Could not change effort");
      } else {
        expect(effort().value).toBe("low");
        expect(document.body.textContent).toContain("Could not change effort: gateway away");
      }
      expect(document.body.textContent).not.toContain("Updating effort…");
      unmount(component);
      component = undefined;
      addEventListenerSpy.mockRestore();
    }
  });

  it("renders the conversation and removes Settings after browser Back", async () => {
    let popstateHandler: EventListener | null = null;
    const addEventListener = window.addEventListener.bind(window);
    const addEventListenerSpy = vi
      .spyOn(window, "addEventListener")
      .mockImplementation(
        (
          type: string,
          listener: EventListenerOrEventListenerObject,
          options?: boolean | AddEventListenerOptions,
        ) => {
          if (type === "popstate") {
            popstateHandler =
              typeof listener === "function"
                ? listener
                : (event) => listener.handleEvent(event);
            return;
          }
          addEventListener(type, listener, options);
        },
      );
    const defaultTopic = makeTopic();
    const linkedConversation = makeConversationSummary({
      id: "conv-settings-back",
      message_preview: "Settings return journey",
    });

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      linkedConversation,
    ]);
    vi.mocked(conversationsApi.getConversation).mockResolvedValue(
      makeConversationDetail({
        id: linkedConversation.id,
        messages: [
          {
            role: "assistant",
            content: "Conversation restored after Back",
            timestamp: "2026-04-07T12:01:00Z",
            turn_state: "completed",
          },
        ],
      }),
    );

    window.history.pushState(
      null,
      "",
      `/conversations/${linkedConversation.id}`,
    );
    component = mount(App, { target: document.body });
    await settleUi();

    const settingsButton = placeButton("Settings");
    expect(settingsButton).toBeDefined();
    flushSync(() => settingsButton!.click());
    await settleUi();

    expect(window.location.pathname).toBe("/settings/providers");
    expect(document.querySelector('[aria-label="Settings"]')).not.toBeNull();

    const conversationFetchCount = vi.mocked(conversationsApi.getConversation)
      .mock.calls.length;
    const websocketConnectCount =
      websocketHarness.client.connect.mock.calls.length;

    expect(popstateHandler).not.toBeNull();
    setPath(`/conversations/${linkedConversation.id}`);
    popstateHandler!(new PopStateEvent("popstate"));
    await settleUi();

    expect(window.location.pathname).toBe(
      `/conversations/${linkedConversation.id}`,
    );
    expect(sessionSection()).not.toBeNull();
    expect(document.querySelector(".message-display")?.textContent).toContain(
      "Conversation restored after Back",
    );
    expect(document.querySelector('[aria-label="Settings"]')).toBeNull();
    expect(conversationsApi.getConversation).toHaveBeenCalledTimes(
      conversationFetchCount + 1,
    );
    expect(websocketHarness.client.connect).toHaveBeenCalledTimes(
      websocketConnectCount,
    );
    addEventListenerSpy.mockRestore();
  });

  it("connects exactly once when a conversation is picked from the session index", async () => {
    const defaultTopic = makeTopic();
    const selected = makeConversationSummary({
      id: "conv-picked",
      message_preview: "Pick me",
    });

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValue([
      selected,
    ]);
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([
      recentSession(selected.id, "Pick me", defaultTopic),
    ]);
    vi.mocked(conversationsApi.getConversation).mockResolvedValueOnce(
      makeConversationDetail({ id: selected.id }),
    );

    component = mount(App, { target: document.body });
    await settleUi();

    const selectButton = sessionRow("Pick me");
    expect(selectButton).toBeDefined();
    flushSync(() => selectButton!.click());
    await settleUi();

    const selectedClient = websocketHarness.clientFor(selected.id);
    expect(selectedClient?.connect).toHaveBeenCalledTimes(1);
    expect(selectedClient?.connect).toHaveBeenCalledWith(selected.id);
  });

  it("shows desktop shell context when the electron bridge is present", async () => {
    window.swageDesktop = {
      shell: "electron",
      mode: "desktop",
      gatewayUrl: "http://127.0.0.1:8787",
      managedGateway: true,
      versions: {
        chrome: "136.0.0.0",
        electron: "36.0.0",
        node: "22.0.0",
      },
    };

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([makeTopic()]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([]);

    component = mount(App, { target: document.body });
    await settleUi();

    // The rail of places says the app runs its own gateway.
    expect(
      document.querySelector('nav[aria-label="Places"]')?.textContent,
    ).toContain("Own gateway");
  });

  it.each(["topic-a", "topic-b"])("shows %s's default without requesting it explicitly", async (model) => {
    const selectedTopic = makeTopic({ effective_default_model: model });
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([selectedTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValue([]);
    const entry = { provider_id: "local", model_id: "wire", aliases: [], generation_preset: null, default_effort: null };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(makeSettings({
      global: entry, "topic-a": entry,
    }));
    vi.mocked(agentDefinitionsApi.listEffectiveAgentDefinitions).mockResolvedValue([
      makeAgentDefinition({
        id: "gateway",
        display_name: "Assistant",
        source_scope: "built_in",
        is_builtin: true,
        is_default: true,
        model_catalogue: {
          offered: { global: "Global", [model]: "Topic default", "scoped-alternative": "Scoped alternative" },
          default_model: model,
          switched_off: [],
        },
      }),
    ]);
    vi.mocked(conversationsApi.createConversation).mockResolvedValueOnce({ permission_preset: "workspace", ask_before_changes: false,
      id: "created-topic-session", topic_id: selectedTopic.id, agent_id: "gateway",
      agent_display_name: "Swage default",
      created_at: "2026-10-15T00:00:00Z", last_activity: "2026-10-15T00:00:00Z",
    });
    component = mount(App, { target: document.body });
    await settleUi();
    await chooseDraftTopic(selectedTopic.id);
    const picker = document.querySelector<HTMLSelectElement>('[aria-label="Model"]');
    expect(picker?.value).toBe(model);
    expect(Array.from(picker!.options, (option) => option.value)).toContain("scoped-alternative");
    const textarea = document.querySelector("textarea")!;
    flushSync(() => {
      textarea.value = "Use the topic model";
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() => (document.querySelector(".action.send") as HTMLButtonElement).click());
    await settleUi();
    expect(conversationsApi.createConversation).toHaveBeenCalledWith(selectedTopic.id, null, null, null, null);
  });

  const NO_MODEL_GUIDANCE = "No models are enabled.";

  /** Chooses the default model on the Providers settings page. */
  function chooseDefaultModel(modelId: string) {
    const select = labelledControl<HTMLSelectElement>("Default model");
    if (!select) throw new Error("the default model control is not on screen");
    flushSync(() => {
      select.value = modelId;
      select.dispatchEvent(new Event("change", { bubbles: true }));
    });
  }

  it.each([
    { model: "global", error: null },
    { model: null, error: null },
    { model: null, error: "sessions.max_delegation_depth must be at least 1" },
  ])("shows the topic model or its unavailability ($model, $error)", async ({ model, error }) => {
    const selectedTopic = makeTopic({
      effective_default_model: model,
      configuration_error: error,
    });
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([selectedTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([]);
    const entry = { provider_id: "local", model_id: "wire", aliases: [], generation_preset: null, default_effort: null };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValueOnce(makeSettings({ global: entry }));
    if (model) vi.mocked(conversationsApi.createConversation).mockResolvedValueOnce({ permission_preset: "workspace", ask_before_changes: false,
      id: "created-topic-session", topic_id: selectedTopic.id, agent_id: "gateway",
      agent_display_name: "Swage default",
      created_at: "2026-10-15T00:00:00Z", last_activity: "2026-10-15T00:00:00Z",
    });
    component = mount(App, { target: document.body });
    await settleUi();
    await chooseDraftTopic(selectedTopic.id);
    const picker = document.querySelector<HTMLSelectElement>('[aria-label="Model"]');
    const offered = Array.from(picker?.options ?? []).map(option => option.value);
    expect(offered).toEqual(model ? ["global"] : []);
    if (model) {
      expect(picker?.value).toBe("global");
    } else if (error) {
      expect(document.querySelector(".model-guidance[role=alert]")?.textContent).toBe(error);
      expect(document.body.textContent).not.toContain(NO_MODEL_GUIDANCE);
    } else {
      expect(document.body.textContent).toContain(NO_MODEL_GUIDANCE);
    }
    const textarea = document.querySelector("textarea")!;
    flushSync(() => {
      textarea.value = "Use the inherited model";
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });
    const send = document.querySelector<HTMLButtonElement>(".action.send")!;
    expect(send.disabled).toBe(!model);
    flushSync(() => send.click());
    flushSync(() => textarea.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
    await settleUi();
    if (model) expect(conversationsApi.createConversation).toHaveBeenCalledWith(selectedTopic.id, null, null, null, null);
    else expect(conversationsApi.createConversation).not.toHaveBeenCalled();
  });

  it("submits the refreshed inherited topic default after a settings save", async () => {
    const topic = makeTopic({ effective_default_model: "old-model" });
    const entry = { provider_id: "local", model_id: "wire", aliases: [], generation_preset: null };
    const before = makeSettings({
      "old-model": { ...entry, model_id: "old-model" },
      "new-model": { ...entry, model_id: "new-model" },
    });
    before.default_model = "old-model";
    const saved = structuredClone(before);
    saved.default_model = "new-model";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValueOnce(before).mockResolvedValueOnce(before).mockResolvedValue(saved);
    vi.mocked(settingsApi.saveSettings).mockResolvedValue(saved);
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([topic]).mockResolvedValueOnce([{ ...topic, effective_default_model: "new-model" }]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValue([]);
    vi.mocked(conversationsApi.createConversation).mockResolvedValueOnce({ permission_preset: "workspace", ask_before_changes: false,
      id: "created-topic-session", topic_id: topic.id, agent_id: "gateway",
      agent_display_name: "Swage default",
      created_at: "2026-10-15T00:00:00Z", last_activity: "2026-10-15T00:00:00Z",
    });
    component = mount(App, { target: document.body });
    await settleUi();
    await chooseDraftTopic(topic.id);
    flushSync(() => placeButton("Settings")!.click());
    await settleUi();
    await vi.waitFor(() => expect(labelledControl("Default model")).not.toBeNull());
    chooseDefaultModel("new-model");
    await expect.poll(() => document.body.textContent, { timeout: 2000 }).toContain("Saved. Changes apply to new turns.");
    // Back to the unstarted session, still in its topic.
    flushSync(() => placeButton("Sessions")!.click());
    await settleUi();
    expect(draftTopicSelect()?.value).toBe(topic.id);
    const textarea = document.querySelector("textarea")!;
    flushSync(() => {
      textarea.value = "Use the saved default";
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() => document.querySelector<HTMLButtonElement>(".action.send")!.click());
    await settleUi();
    expect(conversationsApi.createConversation).toHaveBeenCalledWith(topic.id, null, null, null, null);
  });

  function sendDraft() {
    const textarea = document.querySelector<HTMLTextAreaElement>("textarea")!;
    flushSync(() => {
      textarea.value = "My first message";
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() => document.querySelector<HTMLButtonElement>(".action.send")!.click());
  }

  it("creates a conversation with the model and effort chosen in the composer", async () => {
    const topic = makeTopic({ effective_default_model: "default-model" });
    const defaultModel = {
      provider_id: "local",
      model_id: "default-model",
      aliases: [],
      generation_preset: null,
      default_effort: null,
    };
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([topic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([]);
    vi.mocked(settingsApi.fetchSettings).mockResolvedValueOnce({
      ...makeSettings({
        "default-model": defaultModel,
        "chosen-model": { ...defaultModel, model_id: "chosen-model", default_effort: "low" },
      }),
      model_effort_choices: {
        "default-model": { levels: ["low", "high"] },
        "chosen-model": { levels: ["low", "high"] },
      },
    });
    vi.mocked(conversationsApi.createConversation).mockResolvedValueOnce({
      permission_preset: "workspace", ask_before_changes: false,
      id: "conv-with-overrides",
      topic_id: topic.id,
      agent_id: "gateway",
      agent_display_name: "Swage default",
      created_at: "2026-04-07T12:03:00Z",
      last_activity: "2026-04-07T12:03:00Z",
    });

    component = mount(App, { target: document.body });
    await settleUi();
    await chooseDraftTopic(topic.id);

    const model = document.querySelector<HTMLSelectElement>('select[aria-label="Model"]')!;
    expect(model.value).toBe("default-model");
    flushSync(() => {
      model.value = "chosen-model";
      model.dispatchEvent(new Event("change", { bubbles: true }));
    });
    const effort = document.querySelector<HTMLSelectElement>('select[aria-label="Effort"]')!;
    expect(effort.value).toBe("");
    flushSync(() => {
      effort.value = "high";
      effort.dispatchEvent(new Event("change", { bubbles: true }));
    });
    sendDraft();

    await vi.waitFor(() => {
      expect(conversationsApi.createConversation).toHaveBeenCalledExactlyOnceWith(
        topic.id, "chosen-model", null, "high",
        null,
      );
      expect(window.location.pathname).toBe("/conversations/conv-with-overrides");
    });
  });

  it("creates and navigates on the first send from a New session draft", async () => {
    const defaultTopic = makeTopic({ effective_default_model: "local:reasoning" });
    const created: ConversationResponse = { permission_preset: "workspace", ask_before_changes: false,
      id: "conv-new",
      agent_id: "gateway",
      agent_display_name: "Swage default",
      topic_id: defaultTopic.id,
      created_at: "2026-04-07T12:03:00Z",
      last_activity: "2026-04-07T12:03:00Z",
    };

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([]);
    vi.mocked(conversationsApi.createConversation).mockResolvedValueOnce(
      created,
    );
    vi.mocked(settingsApi.fetchSettings).mockResolvedValueOnce(
      makeSettings({
        "local:reasoning": {
          provider_id: "local",
          model_id: "reasoning",
          aliases: [],
          context_window: 128_000,
          generation_preset: null,
          default_effort: "low",
          capabilities: { reasoning_replay: "off" },
        },
      }),
    );

    component = mount(App, { target: document.body });
    await settleUi();
    await chooseDraftTopic(defaultTopic.id);

    // A new session starts in the topic in view.
    const newButton = newSessionButton();
    expect(newButton).toBeDefined();

    flushSync(() => newButton!.click());
    await settleUi();
    expect(conversationsApi.createConversation).not.toHaveBeenCalled();
    sendDraft();

    await settleUi();
    expect(conversationsApi.createConversation).toHaveBeenCalledWith(
      defaultTopic.id, null, null, null,
      null,
    );
    expect(websocketHarness.client.connect).toHaveBeenCalledTimes(1);
    expect(websocketHarness.client.connect).toHaveBeenCalledWith("conv-new");
    expect(window.location.pathname).toBe("/conversations/conv-new");
    expect(document.querySelector(".message-display")).not.toBeNull();
  });

  it("offers the agent choice in each draft opened by New session", async () => {
    const defaultTopic = makeTopic();
    const existing = makeConversationSummary({ id: "conv-existing" });
    const createdFromChannel: ConversationResponse = { permission_preset: "workspace", ask_before_changes: false,
      id: "conv-channel-new",
      agent_id: "gateway",
      agent_display_name: "Swage default",
      topic_id: defaultTopic.id,
      created_at: "2026-04-07T12:03:00Z",
      last_activity: "2026-04-07T12:03:00Z",
    };
    const createdFromSidebar: ConversationResponse = { permission_preset: "workspace", ask_before_changes: false,
      id: "conv-sidebar-new",
      agent_id: "gateway",
      agent_display_name: "Swage default",
      topic_id: defaultTopic.id,
      created_at: "2026-04-07T12:04:00Z",
      last_activity: "2026-04-07T12:04:00Z",
    };

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      existing,
    ]);
    vi.mocked(conversationsApi.getConversation).mockImplementation(async id =>
      makeConversationDetail({ id, topic_id: defaultTopic.id }));
    vi.mocked(conversationsApi.createConversation)
      .mockResolvedValueOnce(createdFromChannel)
      .mockResolvedValueOnce(createdFromSidebar);
    vi.mocked(
      agentDefinitionsApi.listEffectiveAgentDefinitions,
    ).mockResolvedValue([
      makeAgentDefinition({
        id: "gateway",
        display_name: "Swage default",
        is_builtin: true,
        selectable: true,
      }),
      makeAgentDefinition({
        id: "picker-witness",
        display_name: "Picker witness",
      }),
    ]);
    setPath(`/conversations/${existing.id}`);

    component = mount(App, { target: document.body });
    await settleUi();

    expect(document.querySelector('select[aria-label="Agent"]')).toBeNull();
    // From the existing session, and again from the one the first draft created.
    for (const index of [0, 1]) {
      flushSync(() => newSessionButton()!.click());
      await settleUi();
      expect(conversationsApi.createConversation).toHaveBeenCalledTimes(index);
      const picker = document.querySelector<HTMLSelectElement>('select[aria-label="Agent"]')!;
      flushSync(() => {
        picker.value = "picker-witness";
        picker.dispatchEvent(new Event("change", { bubbles: true }));
      });
      sendDraft();
      await settleUi();
      expect(conversationsApi.createConversation).toHaveBeenCalledTimes(index + 1);
      expect(conversationsApi.createConversation).toHaveBeenLastCalledWith(
        defaultTopic.id, null, "picker-witness", null, null,
      );
      expect(window.location.pathname).toBe(
        `/conversations/${[createdFromChannel, createdFromSidebar][index]!.id}`,
      );
    }
  });

  it("connects exactly once when the composer auto-creates a conversation", async () => {
    const defaultTopic = makeTopic();
    const created: ConversationResponse = { permission_preset: "workspace", ask_before_changes: false,
      id: "conv-auto",
      agent_id: "gateway",
      agent_display_name: "Swage default",
      topic_id: defaultTopic.id,
      created_at: "2026-04-07T12:03:00Z",
      last_activity: "2026-04-07T12:03:00Z",
    };

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([]);
    vi.mocked(conversationsApi.createConversation).mockResolvedValueOnce(
      created,
    );

    component = mount(App, { target: document.body });
    await settleUi();
    await chooseDraftTopic(defaultTopic.id);

    const textarea = document.querySelector<HTMLTextAreaElement>("textarea");
    expect(textarea).not.toBeNull();
    flushSync(() => {
      textarea!.value = "Start from the composer";
      textarea!.dispatchEvent(new Event("input", { bubbles: true }));
    });

    const sendButton =
      document.querySelector<HTMLButtonElement>(".action.send");
    expect(sendButton).not.toBeNull();
    flushSync(() => sendButton!.click());
    await settleUi();

    expect(websocketHarness.client.connect).toHaveBeenCalledTimes(1);
    expect(websocketHarness.client.connect).toHaveBeenCalledWith(created.id);
  });

  it("creates the conversation under the agent chosen in the composer", async () => {
    const defaultTopic = makeTopic();
    const created: ConversationResponse = { permission_preset: "workspace", ask_before_changes: false,
      id: "conv-agent",
      agent_id: "gateway",
      agent_display_name: "Swage default",
      topic_id: defaultTopic.id,
      created_at: "2026-04-07T12:03:00Z",
      last_activity: "2026-04-07T12:03:00Z",
    };

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([]);
    vi.mocked(conversationsApi.createConversation).mockResolvedValueOnce(
      created,
    );
    vi.mocked(
      agentDefinitionsApi.listEffectiveAgentDefinitions,
    ).mockResolvedValue([
      makeAgentDefinition({
        id: "swage-default",
        display_name: "Swage default",
        is_builtin: true,
        selectable: true,
      }),
      makeAgentDefinition({ id: "reviewer", display_name: "Review companion" }),
    ]);

    component = mount(App, { target: document.body });
    await settleUi();
    await chooseDraftTopic(defaultTopic.id);

    const picker = document.querySelector<HTMLSelectElement>(
      'select[aria-label="Agent"]',
    );
    expect(picker).not.toBeNull();
    expect(Array.from(picker!.options, (option) => option.value)).toEqual([
      "",
      "reviewer",
    ]);

    flushSync(() => {
      picker!.value = "reviewer";
      picker!.dispatchEvent(new Event("change", { bubbles: true }));
    });

    const textarea = document.querySelector<HTMLTextAreaElement>("textarea");
    expect(textarea).not.toBeNull();
    flushSync(() => {
      textarea!.value = "Review the release checklist";
      textarea!.dispatchEvent(new Event("input", { bubbles: true }));
    });

    const sendButton =
      document.querySelector<HTMLButtonElement>(".action.send");
    expect(sendButton).not.toBeNull();
    flushSync(() => sendButton!.click());
    await settleUi();

    // One send from an empty topic yields a conversation governed by the
    // definition the picker was left on.
    expect(conversationsApi.createConversation).toHaveBeenCalledWith(
      defaultTopic.id,
      null,
      "reviewer",
      null,
      null,
    );
    expect(window.location.pathname).toBe("/conversations/conv-agent");
  });

  it("retains the selected conversation subscription while visiting Activity", async () => {
    const defaultTopic = makeTopic();
    const linked = makeConversationSummary({ id: "conv-surface" });

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      linked,
    ]);
    vi.mocked(conversationsApi.getConversation).mockResolvedValueOnce(
      makeConversationDetail({ id: linked.id }),
    );

    setPath(`/conversations/${linked.id}`);
    component = mount(App, { target: document.body });
    await settleUi();
    websocketHarness.client.connect.mockClear();

    const activity = placeButton("Activity");
    expect(activity).toBeDefined();
    flushSync(() => activity!.click());
    await settleUi();
    expect(window.location.pathname).toBe("/activity");

    const sessions = placeButton("Sessions");
    expect(sessions).toBeDefined();
    flushSync(() => sessions!.click());
    await settleUi();

    expect(window.location.pathname).toBe(`/conversations/${linked.id}`);
    expect(sessionSection()).not.toBeNull();
    expect(websocketHarness.client.connect).not.toHaveBeenCalled();
  });

  it("connects exactly once when manual retry is requested", async () => {
    const defaultTopic = makeTopic();
    const linked = makeConversationSummary({ id: "conv-retry" });

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      linked,
    ]);
    vi.mocked(conversationsApi.getConversation).mockResolvedValueOnce(
      makeConversationDetail({ id: linked.id }),
    );

    setPath(`/conversations/${linked.id}`);
    component = mount(App, { target: document.body });
    await settleUi();
    websocketHarness.client.connect.mockClear();
    websocketHarness.fireStatus("error");
    await settleUi();

    const retry = Array.from(
      document.querySelectorAll<HTMLButtonElement>('[role="status"] button'),
    ).find((button) => button.textContent?.trim() === "Reconnect");
    expect(retry).toBeDefined();
    flushSync(() => retry!.click());
    await settleUi();

    expect(websocketHarness.client.connect).toHaveBeenCalledTimes(1);
    expect(websocketHarness.client.connect).toHaveBeenCalledWith(linked.id);
  });

  it("follows saved send choices during work and keeps the question for its own controls", async ({ onTestFinished }) => {
    // The waiting question measures the space it occupies above the composer.
    vi.stubGlobal("ResizeObserver", class {
      observe() {}
      disconnect() {}
    });
    onTestFinished(() => { vi.unstubAllGlobals(); });
    await withSignals(async (signal) => {
      const model = { provider_id: "local", model_id: "wire", aliases: [], generation_preset: null };
      const settings = makeSettings({ model });
      vi.mocked(settingsApi.fetchSettings).mockResolvedValue({ ...settings, busy_send: "queue" });
      vi.mocked(topicsApi.listTopics).mockResolvedValue([makeTopic({ effective_default_model: "model" })]);
      vi.mocked(conversationsApi.listConversations).mockResolvedValue([makeConversationSummary({ id: reconnectId })]);
      setPath("/conversations/" + reconnectId);
      component = mount(App, { target: document.body });
      await settleUi();
      websocketHarness.fireStatus("connected");
      submitReconnectMessage("First request");
      websocketHarness.acknowledgeTurn("working");
      websocketHarness.fireEvent({ type: "steering_available", turn_id: "working", thread_id: rootThread });
      websocketHarness.fireEvent({
        type: "approval_required", approval_id: "ask", turn_id: "working", agent_id: "gateway",
        subject: { kind: "tool_call", tool: "shell" }, offered: ["once"], tool_name: "shell",
        prompt: "May I run this command?", timeout_policy: "reject",
      });
      await settleUi();
      const field = document.querySelector<HTMLTextAreaElement>('textarea[aria-label="Message"]')!;
      const button = (name: string) => Array.from(document.querySelectorAll("button"))
        .find((control) => control.textContent?.trim() === name);
      const type = () => flushSync(() => {
        field.value = "allow";
        field.dispatchEvent(new Event("input", { bubbles: true }));
      });
      for (const primary of ["Queue", "Steer"]) {
        if (primary === "Steer") {
          vi.mocked(settingsApi.fetchSettings).mockResolvedValue({ ...settings, busy_send: "steer" });
          signal({ type: "settings_changed" });
          await settleUi();
        }
        const other = primary === "Steer" ? "Queue" : "Steer";
        expect(button("Stop")).toBeDefined();
        expect(button(primary)?.disabled).toBe(true);
        expect(button(other)?.disabled).toBe(true);
        expect(button(primary)?.getAttribute("aria-keyshortcuts")).toBe("Enter");
        expect(button(other)?.getAttribute("aria-keyshortcuts")).toBe("Alt+Enter");
        expect(document.body.textContent).toContain("Alt+Enter");
        for (const key of ["Enter", "Alt+Enter", "click", "Enter"]) {
          type();
          const previous = websocketHarness.submittedClientId();
          flushSync(() => {
            if (key === "click") button(other)!.click();
            else field.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", altKey: key === "Alt+Enter", bubbles: true }));
          });
          const action = key === "Enter" ? primary : other;
          expect(websocketHarness.submittedClientId()).not.toBe(previous);
          expect(websocketHarness.client.send).toHaveBeenLastCalledWith({
            type: "send_message", client_id: expect.any(String), content: "allow", no_question_shown: true,
            ...(action === "Steer" ? { steer_turn_id: "working" } : { queue_only: true }),
          });
          expect(field.value).toBe("");
        }
        expect(document.querySelector('[aria-label="Your answer is needed"] button')).not.toBeNull();
      }
    });
  });

  it("sends a message and finalises a streamed reply through the full app stack", async () => {
    const defaultTopic = makeTopic();

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      makeConversationSummary({
        id: "conv-stream",
        message_preview: "Earlier message",
      }),
    ]);
    vi.mocked(conversationsApi.getConversation).mockResolvedValueOnce(
      makeConversationDetail({ id: "conv-stream" }),
    );

    setPath("/conversations/conv-stream");
    component = mount(App, { target: document.body });
    await settleUi();

    websocketHarness.fireStatus("connected");

    const textarea = document.querySelector(
      "textarea",
    ) as HTMLTextAreaElement | null;
    expect(textarea).not.toBeNull();

    flushSync(() => {
      textarea!.value = "Hello from the app";
      textarea!.dispatchEvent(new Event("input", { bubbles: true }));
    });

    const sendButton = document.querySelector(
      ".action.send",
    ) as HTMLButtonElement | null;
    expect(sendButton).not.toBeNull();

    flushSync(() => sendButton!.click());
    await settleUi();

    expect(websocketHarness.client.send).toHaveBeenCalledWith({
      type: "send_message",
      client_id: expect.any(String),
      content: "Hello from the app",
      no_question_shown: true,
    });
    expect(document.querySelector(".message-display")?.textContent).toContain(
      "Hello from the app",
    );
    expect(document.querySelector(".action.stop")).not.toBeNull();

    websocketHarness.acknowledgeTurn("turn-123");
    websocketHarness.fireEvent({ type: "token", content: "Streamed " });
    websocketHarness.fireEvent({ type: "token", content: "reply." });
    await settleUi();

    expect(document.querySelector(".message-display")?.textContent).toContain(
      "Streamed reply.",
    );

    websocketHarness.fireEvent({
      type: "turn_complete",
      turn_id: "turn-123",
    });
    await settleUi();

    expect(document.querySelector(".action.stop")).toBeNull();
    expect(document.querySelector(".message-display")?.textContent).toContain(
      "Streamed reply.",
    );
  });

  it("keeps a live stream on its conversation when another conversation is selected", async () => {
    const defaultTopic = makeTopic();

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      makeConversationSummary({
        id: "conv-a",
        message_preview: "Conversation A",
      }),
      makeConversationSummary({
        id: "conv-b",
        message_preview: "Conversation B",
      }),
    ]);
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([
      recentSession("conv-a", "Conversation A", defaultTopic),
      recentSession("conv-b", "Conversation B", defaultTopic),
    ]);
    vi.mocked(conversationsApi.getConversation)
      .mockResolvedValueOnce(makeConversationDetail({ id: "conv-a" }))
      .mockResolvedValueOnce(makeConversationDetail({ id: "conv-b" }))
      .mockResolvedValueOnce(
        makeConversationDetail({
          id: "conv-a",
          messages: [
            {
              role: "assistant",
              content: "Reply for A while B is selected",
              timestamp: "2026-04-07T12:04:00Z",
              turn_state: "completed",
              turn_id: "turn-a",
            },
          ],
        }),
      );

    setPath("/conversations/conv-a");
    component = mount(App, { target: document.body });
    await settleUi();
    websocketHarness.fireStatus("connected");

    const textarea = document.querySelector<HTMLTextAreaElement>("textarea");
    flushSync(() => {
      textarea!.value = "Keep this reply with A";
      textarea!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() =>
      document.querySelector<HTMLButtonElement>(".action.send")!.click(),
    );
    websocketHarness.acknowledgeTurn("turn-a", "conv-a");
    websocketHarness.fireEvent({ type: "token", content: "Reply for A" });
    await settleUi();

    const aClient = websocketHarness.clientFor("conv-a")!;
    aClient.connect.mockClear();
    aClient.disconnect.mockClear();
    flushSync(() => sessionRow("Conversation B")!.click());
    await settleUi();

    const bClient = websocketHarness.clientFor("conv-b")!;
    expect(bClient).toBeDefined();
    expect(bClient.connect).toHaveBeenCalledWith("conv-b");
    expect(aClient.disconnect).not.toHaveBeenCalled();
    expect(
      document.querySelector(".message-display")?.textContent,
    ).not.toContain("Reply for A");
    expect(document.querySelector(".action.stop")).toBeNull();
    expect(document.querySelector(".action.send")).not.toBeNull();

    // A's socket remains live after B becomes the visible conversation. Its
    // event must retain that ownership at the App wiring seam rather than be
    // attributed to whichever conversation happens to be selected.
    websocketHarness.fireEvent(
      { type: "token", content: " while B is selected" },
      "conv-a",
    );
    await settleUi();
    expect(
      document.querySelector(".message-display")?.textContent,
    ).not.toContain("while B is selected");

    const BTextarea = document.querySelector<HTMLTextAreaElement>("textarea");
    flushSync(() => {
      BTextarea!.value = "Message for B";
      BTextarea!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() =>
      document.querySelector<HTMLButtonElement>(".action.send")!.click(),
    );
    expect(bClient.send).toHaveBeenLastCalledWith({
      type: "send_message",
      client_id: expect.any(String),
      content: "Message for B",
      no_question_shown: true,
    });
    expect(document.querySelector(".action.stop")).not.toBeNull();

    websocketHarness.acknowledgeTurn("turn-b", "conv-b");
    websocketHarness.fireEvent(
      { type: "token", content: "Reply for B" },
      "conv-b",
    );
    await settleUi();
    expect(document.querySelector(".message-display")?.textContent).toContain(
      "Reply for B",
    );

    websocketHarness.fireEvent(
      { type: "turn_complete", turn_id: "turn-b" },
      "conv-b",
    );
    await settleUi();
    expect(document.querySelector(".message-display")?.textContent).toContain(
      "Reply for B",
    );
    expect(document.querySelector(".action.stop")).toBeNull();

    // A completes while B remains selected. The real App wiring must settle
    // A, release its retained socket, and leave B's connection usable.
    websocketHarness.fireEvent(
      { type: "turn_complete", turn_id: "turn-a" },
      "conv-a",
    );
    await settleUi();

    expect(aClient.disconnect).toHaveBeenCalledOnce();
    expect(bClient.disconnect).not.toHaveBeenCalled();
    expect(document.querySelector(".message-display")?.textContent).toContain(
      "Reply for B",
    );
    expect(document.querySelector(".action.send")).not.toBeNull();

    flushSync(() => sessionRow("Conversation A")!.click());
    await settleUi();

    expect(document.querySelector(".message-display")?.textContent).toContain(
      "Reply for A while B is selected",
    );
    expect(document.querySelector(".action.stop")).toBeNull();
  });

  it("returns to a still-streaming conversation after clearing the route without replacing its client", async () => {
    const defaultTopic = makeTopic();

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      makeConversationSummary({ id: "conv-a" }),
      makeConversationSummary({ id: "conv-b" }),
    ]);
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([
      recentSession("conv-a", "Conversation A", defaultTopic),
      recentSession("conv-b", "Conversation B", defaultTopic),
    ]);
    vi.mocked(conversationsApi.getConversation)
      .mockResolvedValueOnce(makeConversationDetail({ id: "conv-a" }))
      .mockResolvedValueOnce(makeConversationDetail({ id: "conv-b" }))
      .mockResolvedValueOnce(makeConversationDetail({ id: "conv-a" }));

    setPath("/conversations/conv-a");
    component = mount(App, { target: document.body });
    await settleUi();
    websocketHarness.fireStatus("connected");

    const textarea = document.querySelector<HTMLTextAreaElement>("textarea");
    flushSync(() => {
      textarea!.value = "Keep streaming";
      textarea!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() =>
      document.querySelector<HTMLButtonElement>(".action.send")!.click(),
    );
    websocketHarness.fireEvent(
      { type: "token", content: "First A token" },
      "conv-a",
    );
    await settleUi();

    const aClient = websocketHarness.clientFor("conv-a")!;
    aClient.connect.mockClear();
    flushSync(() => sessionRow("Conversation B")!.click());
    await settleUi();
    flushSync(() => newSessionButton()!.click());
    await settleUi();
    flushSync(() => sessionRow("Conversation A")!.click());
    await settleUi();

    expect(websocketHarness.clientFor("conv-a")).toBe(aClient);
    expect(aClient.connect).not.toHaveBeenCalled();
    expect(aClient.disconnect).not.toHaveBeenCalled();
    websocketHarness.fireEvent(
      { type: "token", content: " Second A token" },
      "conv-a",
    );
    await settleUi();
    expect(document.querySelector(".message-display")?.textContent).toContain(
      "First A token Second A token",
    );
    expect(document.querySelector(".action.stop")).not.toBeNull();
  });

  it("reconciles an off-screen reconnect with its owner without changing B", async () => {
    const defaultTopic = makeTopic();
    let resolveRecovery!: (conversation: ConversationDetail) => void;
    const recovery = new Promise<ConversationDetail>((resolve) => {
      resolveRecovery = resolve;
    });

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      makeConversationSummary({ id: "conv-a" }),
      makeConversationSummary({ id: "conv-b" }),
    ]);
    vi.mocked(sessionsApi.listRecentSessions).mockResolvedValue([
      recentSession("conv-a", "Conversation A", defaultTopic),
      recentSession("conv-b", "Conversation B", defaultTopic),
    ]);
    vi.mocked(conversationsApi.getConversation)
      .mockResolvedValueOnce(makeConversationDetail({ id: "conv-a" }))
      .mockResolvedValueOnce(makeConversationDetail({ id: "conv-b" }))
      .mockReturnValueOnce(recovery)
      .mockResolvedValueOnce(makeConversationDetail({ id: "conv-a" }));

    setPath("/conversations/conv-a");
    component = mount(App, { target: document.body });
    await settleUi();
    websocketHarness.fireStatus("connected");

    const textarea = document.querySelector<HTMLTextAreaElement>("textarea");
    flushSync(() => {
      textarea!.value = "A needs recovery";
      textarea!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() =>
      document.querySelector<HTMLButtonElement>(".action.send")!.click(),
    );
    websocketHarness.fireEvent(
      { type: "token", content: "Partial A" },
      "conv-a",
    );
    await settleUi();

    flushSync(() => sessionRow("Conversation B")!.click());
    await settleUi();
    const bClient = websocketHarness.clientFor("conv-b")!;
    bClient.disconnect.mockClear();
    websocketHarness.fireStatus("reconnecting", "conv-a");
    websocketHarness.fireStatus("connected", "conv-a");
    await settleUi();

    expect(
      document.querySelector(".message-display")?.textContent,
    ).not.toContain("Partial A");
    expect(document.querySelector(".action.stop")).toBeNull();
    expect(document.querySelector(".action.send")).not.toBeNull();

    expect(bClient.disconnect).not.toHaveBeenCalled();

    // Return to A before its reconnect snapshot resolves. The ordinary
    // selection fetch is older; the recovery must replace it when it lands.
    flushSync(() => sessionRow("Conversation A")!.click());
    await settleUi();
    resolveRecovery(
      makeConversationDetail({
        id: "conv-a",
        messages: [
          {
            id: "request-a",
            client_id: websocketHarness.submittedClientId("conv-a"),
            role: "user",
            content: "A needs recovery",
            timestamp: "2026-04-07T12:03:00Z",
            turn_state: "completed",
            turn_id: "turn-a",
          },
          {
            role: "assistant",
            content: "Recovered A",
            timestamp: "2026-04-07T12:04:00Z",
            turn_state: "completed",
            turn_id: "turn-a",
          },
        ],
      }),
    );
    await settleUi();
    expect(document.querySelector(".message-display")?.textContent).toContain(
      "Recovered A",
    );
    expect(document.querySelector(".action.stop")).toBeNull();
  });

  it("keeps the live conversation subscription while Activity opens", async () => {
    const defaultTopic = makeTopic();

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      makeConversationSummary({ id: "conv-a" }),
    ]);
    vi.mocked(conversationsApi.getConversation).mockResolvedValueOnce(
      makeConversationDetail({ id: "conv-a" }),
    );

    setPath("/conversations/conv-a");
    component = mount(App, { target: document.body });
    await settleUi();
    websocketHarness.fireStatus("connected");

    const textarea = document.querySelector<HTMLTextAreaElement>("textarea");
    flushSync(() => {
      textarea!.value = "Keep the subscription";
      textarea!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() =>
      document.querySelector<HTMLButtonElement>(".action.send")!.click(),
    );
    websocketHarness.fireEvent({ type: "token", content: "Still live" });
    await settleUi();

    websocketHarness.client.connect.mockClear();
    websocketHarness.client.disconnect.mockClear();
    vi.mocked(operatorApi.fetchOperatorOverview).mockClear();
    flushSync(() => placeButton("Activity")!.click());
    await settleUi();
    expect(document.querySelector("main h1")?.textContent).toBe("Activity");

    expect(operatorApi.fetchOperatorOverview).toHaveBeenCalledOnce();
    expect(websocketHarness.client.disconnect).not.toHaveBeenCalled();
    expect(websocketHarness.client.connect).not.toHaveBeenCalled();
  });

  const reconnectId = "conv-reconnect";
  const rootThread = "root-thread";
  const branchThread = "branch-thread";
  const reconnectDetail = (overrides: Partial<ConversationDetail> = {}) =>
    makeConversationDetail({ id: reconnectId, root_thread_id: rootThread, ...overrides });
  const requestText = (content: string) =>
    Array.from(document.querySelectorAll('[aria-label="Your message"]')).find(
      (row) => row.textContent?.includes(content),
    );

  async function openForReconnect(initial = reconnectDetail()) {
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([makeTopic()]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      makeConversationSummary({ id: reconnectId }),
    ]);
    vi.mocked(conversationsApi.getConversation).mockResolvedValue(initial);
    setPath(`/conversations/${reconnectId}`);
    component = mount(App, { target: document.body });
    await vi.waitFor(() => expect(websocketHarness.clientFor(reconnectId)).toBeDefined());
    websocketHarness.fireStatus("connected");
  }

  function submitReconnectMessage(content: string) {
    const textarea = document.querySelector<HTMLTextAreaElement>("textarea")!;
    flushSync(() => {
      textarea.value = content;
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() => document.querySelector<HTMLButtonElement>(".action.send")!.click());
    expect(websocketHarness.client.send).toHaveBeenLastCalledWith(expect.objectContaining({ content }));
    return websocketHarness.submittedClientId();
  }

  function reconnectConversation() {
    websocketHarness.fireStatus("reconnecting");
    websocketHarness.fireStatus("connected");
  }

  function queuedInput(id: string, thread_id = rootThread) {
    return { id, thread_id, origin: "user" as const, content: id, queued_at: "2026-04-07T12:00:04Z" };
  }

  it("keeps a send and a queue arrival made during an idle reconnect read", async () => {
    await openForReconnect(reconnectDetail({ queued: [queuedInput("Previously held")] }));
    const read = Promise.withResolvers<ConversationDetail>();
    vi.mocked(conversationsApi.getConversation).mockReturnValueOnce(read.promise);
    reconnectConversation();
    expect(conversationsApi.getConversation).toHaveBeenCalledTimes(2);

    submitReconnectMessage("Sent after reconnect");
    websocketHarness.fireEvent({
      type: "message_queued", session_id: reconnectId, queued: queuedInput("Newly held"),
    });
    read.resolve(reconnectDetail());
    await settleUi();

    // Because a queued message was held on the thread when this message was
    // sent, it waits behind the queue rather than jumping ahead of it.
    const waiting = document.querySelector('[aria-label="Waiting message"]');
    expect.soft(waiting?.textContent).toContain("Sent after reconnect");
    const queue = document.querySelector('[aria-label="Queued message"]');
    expect(queue?.textContent).toContain("Newly held");
  });

  const recoveredRequest = {
    id: "request-1", thread_id: rootThread, role: "user" as const, origin: "user" as const,
    content: "Recover the whole turn", timestamp: "2026-04-07T12:00:01Z", turn_id: "turn-1",
  };
  it("drops a vetoed queue drain on reconnect and keeps a message that arrives during the read", async () => {
    const initial = reconnectDetail({ queued: [queuedInput("Vetoed request")] });
    await openForReconnect(initial);
    const drained = {
      id: "drained-request", position: 0, thread_id: rootThread, turn_id: "vetoed-turn",
      role: "user" as const, origin: "user", content: "Vetoed request", timestamp: "2026-04-07T12:00:05Z",
      turn_state: "pending", parts: [{ type: "text", text: "Vetoed request" }],
    } satisfies import("../lib/protocol/MessageView").MessageView;
    websocketHarness.fireEvent({
      type: "queued_message_sent", session_id: reconnectId, queued_id: "Vetoed request", message: drained,
    });
    await vi.waitFor(() => expect(requestText(drained.content)).toBeDefined());

    const refusal = {
      ...drained, id: "veto-notice", origin: "platform" as const, turn_state: "failed" as const,
      content: "Your message was refused before it reached the agent.",
      parts: [{ type: "text" as const, text: "Your message was refused before it reached the agent." }],
    };
    const read = Promise.withResolvers<ConversationDetail>();
    vi.mocked(conversationsApi.getConversation).mockReturnValueOnce(read.promise);
    reconnectConversation();

    const later = {
      ...refusal, id: "later-notice", position: 1, turn_id: "later-turn", timestamp: "2026-04-07T12:00:06Z",
      content: "A new notice arrived during the read.",
      parts: [{ type: "text" as const, text: "A new notice arrived during the read." }],
    };
    websocketHarness.fireEvent({ type: "message_appended", session_id: reconnectId, message: later });
    read.resolve(reconnectDetail({ messages: [refusal] }));

    const transcript = document.querySelector(".message-display")!;
    await vi.waitFor(() => expect(transcript.textContent).toContain(refusal.content));
    expect(requestText(drained.content)).toBeUndefined();
    expect(transcript.textContent).toContain(later.content);
  });

  const recoveredTool = {
    call_id: "call-1", tool: "recorded_tool", arguments: {}, result: "Recorded effect",
    status: "success", duration_ms: 2, truncated: false, total_bytes: null,
  };

  it.each([
    { state: "completed", event: { type: "turn_complete", turn_id: "turn-1" } },
    { state: "cancelled", event: { type: "cancelled", turn_id: "turn-1" } },
    { state: "failed", event: { type: "turn_failed", turn_id: "turn-1", code: "agent_error", message: "Provider failed" } },
  ] as const)("recovers the recorded $state turn after a socket misses part of it", async ({ state, event }) => {
    await openForReconnect();
    const clientId = submitReconnectMessage(recoveredRequest.content);
    websocketHarness.acknowledgeTurn("turn-1");
    websocketHarness.fireEvent({ type: "token", content: "Visible before disconnect" });

    const processing = Promise.withResolvers<ConversationDetail>();
    const recorded = reconnectDetail({
      messages: [
        { ...recoveredRequest, client_id: clientId, turn_state: state },
        {
          id: "reply-1", thread_id: rootThread, role: "assistant", origin: "assistant",
          turn_id: "turn-1", timestamp: "2026-04-07T12:00:02Z", turn_state: state,
          content: "Visible before disconnect and the missed text",
          parts: [
            { type: "tool_call", call: recoveredTool },
            { type: "text", text: "Visible before disconnect and the missed text" },
          ],
        },
        {
          id: "notice-1", thread_id: rootThread, role: "user", origin: "platform",
          turn_id: "turn-1", timestamp: "2026-04-07T12:00:03Z", turn_state: state,
          content: "Notice recorded while disconnected",
          ...(state === "failed" ? { failure_message: "Provider failed" } : {}),
        },
      ],
      queued: [queuedInput("Held after this turn")],
    });
    vi.mocked(conversationsApi.getConversation).mockReturnValueOnce(processing.promise).mockResolvedValue(recorded);
    reconnectConversation();
    websocketHarness.fireEvent(event);
    await settleUi();

    // The first read captured processing even though the terminal read saw the whole account.
    processing.resolve(reconnectDetail({ messages: [{ ...recoveredRequest, client_id: clientId, turn_state: "processing" }] }));
    await settleUi();

    const transcript = document.querySelector(".message-display")!;
    const request = requestText(recoveredRequest.content);
    expect.soft(request?.querySelector('[aria-label="Branch from this message"]') ?? null).not.toBeNull();
    expect.soft(transcript.textContent).toContain("the missed text");
    // The turn's tool calls are folded into one line that names each tool.
    expect.soft(transcript.querySelector('button[aria-label^="Tool calls."]')?.textContent ?? "").toContain("recorded_tool");
    expect.soft(transcript.textContent).toContain("Notice recorded while disconnected");
    const order = transcript.textContent ?? "";
    expect.soft(order.indexOf("the missed text")).toBeLessThan(order.indexOf("Notice recorded while disconnected"));
    expect.soft(document.querySelector('[aria-label="Queued message"]')?.textContent ?? "").toContain("Held after this turn");
    expect.soft(document.querySelectorAll('[aria-label="Assistant message"]')).toHaveLength(1);
    expect(document.querySelector(".action.send")).not.toBeNull();
  });

  const branch = {
    child_thread_id: branchThread, parent_thread_id: rootThread, branched_from_message_id: "request-1",
    state: "idle", created_at: "2026-04-07T12:00:00Z",
  };
  const branchDetail = {
    id: branchThread, session_id: reconnectId, agent_id: "gateway", state: "idle",
    messages: [{ ...recoveredRequest, id: "branch-request", content: "Branch history", thread_id: branchThread, turn_state: "completed" as const }],
  };

  async function switchReconnectThread(threadId: string, expected: string) {
    const picker = document.querySelector<HTMLSelectElement>('[aria-label="Active thread"]')!;
    flushSync(() => {
      picker.value = threadId;
      picker.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await vi.waitFor(() => expect(requestText(expected)).toBeDefined());
  }

  it("refreshes the selected branch transcript and the session queue together on reconnect", async () => {
    vi.mocked(conversationsApi.listBranches).mockResolvedValue([branch]);
    const initialQueue = [queuedInput("Stale branch queue", branchThread)];
    vi.mocked(conversationsApi.getThread).mockResolvedValue({ ...branchDetail, queued: initialQueue });
    await openForReconnect(reconnectDetail({ queued: initialQueue }));
    await switchReconnectThread(branchThread, "Branch history");
    expect(document.querySelector('[aria-label="Queued message"]')?.textContent).toContain("Stale branch queue");

    // The queue changed between snapshots. The branch transcript and the
    // session queue returned with it describe the same instant.
    vi.mocked(conversationsApi.getConversation).mockResolvedValue(reconnectDetail({
      messages: [{ ...recoveredRequest, content: "Root history" }],
      queued: initialQueue,
    }));
    vi.mocked(conversationsApi.getThread).mockResolvedValue({
      ...branchDetail, messages: [{ ...branchDetail.messages[0], content: "Updated branch history" }],
      queued: [queuedInput("Current branch queue", branchThread), queuedInput("Only on root")],
    });
    reconnectConversation();
    await vi.waitFor(() => expect(requestText("Updated branch history")).toBeDefined());

    expect(requestText("Root history")).toBeUndefined();
    const queue = document.querySelectorAll('[aria-label="Queued message"]');
    expect(queue).toHaveLength(1);
    expect(queue[0].textContent).toContain("Current branch queue");

    // An omitted queue means it emptied. The older root read cannot refill it.
    vi.mocked(conversationsApi.getThread).mockResolvedValue({
      ...branchDetail, messages: [{ ...branchDetail.messages[0], content: "Branch after drain" }],
    });
    reconnectConversation();
    await vi.waitFor(() => expect(requestText("Branch after drain")).toBeDefined());
    expect(document.querySelector('[aria-label="Queued message"]')).toBeNull();
  });

  it("keeps a reconnected root reply off the branch selected during the turn", async () => {
    vi.mocked(conversationsApi.listBranches).mockResolvedValue([branch]);
    vi.mocked(conversationsApi.getThread).mockResolvedValue(branchDetail);
    await openForReconnect();
    const clientId = submitReconnectMessage(recoveredRequest.content);
    websocketHarness.acknowledgeTurn("turn-1");
    websocketHarness.fireEvent({ type: "token", content: "Root fragment" });
    await switchReconnectThread(branchThread, "Branch history");

    const processing = Promise.withResolvers<ConversationDetail>();
    const terminal = Promise.withResolvers<ConversationDetail>();
    vi.mocked(conversationsApi.getConversation)
      .mockReturnValueOnce(processing.promise)
      .mockReturnValueOnce(terminal.promise);
    reconnectConversation();
    websocketHarness.fireEvent({ type: "turn_complete", turn_id: "turn-1" });
    await settleUi();
    expect(document.querySelector(".message-display")?.textContent).not.toContain("Root fragment");

    const recorded = reconnectDetail({
      messages: [
        { ...recoveredRequest, client_id: clientId, turn_state: "completed" },
        {
          id: "root-reply", thread_id: rootThread, role: "assistant", turn_id: "turn-1",
          timestamp: "2026-04-07T12:00:02Z", turn_state: "completed", content: "The complete root reply",
        },
      ],
    });
    terminal.resolve(recorded);
    processing.resolve(reconnectDetail({ messages: [{ ...recoveredRequest, client_id: clientId, turn_state: "processing" }] }));
    vi.mocked(conversationsApi.getConversation).mockResolvedValue(recorded);
    await settleUi();
    expect(document.querySelector(".message-display")?.textContent).not.toContain("The complete root reply");
    await switchReconnectThread("", recoveredRequest.content);
    expect(document.querySelector(".message-display")?.textContent).toContain("The complete root reply");
  });

  it("recovers an older turn when the replacement socket first announces its queued successor", async () => {
    await openForReconnect();
    const clientId = submitReconnectMessage(recoveredRequest.content);
    websocketHarness.acknowledgeTurn("turn-1");
    websocketHarness.fireEvent({ type: "token", content: "Older reply fragment" });

    const processing = Promise.withResolvers<ConversationDetail>();
    vi.mocked(conversationsApi.getConversation).mockReturnValueOnce(processing.promise).mockResolvedValue(reconnectDetail({
      messages: [
        { ...recoveredRequest, client_id: clientId, turn_state: "completed" },
        {
          id: "reply-1", thread_id: rootThread, role: "assistant", turn_id: "turn-1",
          timestamp: "2026-04-07T12:00:02Z", turn_state: "completed", content: "The recovered older reply",
        },
      ],
    }));
    reconnectConversation();
    websocketHarness.fireEvent({
      type: "queue_drained", session_id: reconnectId, thread_id: rootThread,
      turn_id: "successor", queued_ids: ["queued-input"],
    });
    websocketHarness.fireEvent({ type: "token", content: "The queued reply is streaming" });
    processing.resolve(reconnectDetail({ messages: [{ ...recoveredRequest, client_id: clientId, turn_state: "processing" }] }));

    const transcript = document.querySelector(".message-display")!;
    await vi.waitFor(() => expect(transcript.textContent).toContain("The recovered older reply"));
    expect(transcript.textContent).toContain("The queued reply is streaming");
    expect(document.querySelector(".action.stop")).not.toBeNull();
  });

  const INCOMPLETE_RECORD_NOTICE =
    "Some messages in this session could not be loaded, so the history or queue may be incomplete.";
  it("shows a usable partial reply when the reconnect record cannot be read", async () => {
    const listeners: Array<(event: ServerEvent) => void> = [];
    const signals = vi.spyOn(workSurface, "openSharedWorkSurfaceChannel").mockReturnValue({
      onSignal: (listener) => { listeners.push(listener); },
      onReconnect: () => {},
      close: () => {},
    });
    try {
      await openForReconnect();
      const clientId = submitReconnectMessage(recoveredRequest.content);
      websocketHarness.acknowledgeTurn("turn-1");
      websocketHarness.fireEvent({ type: "token", content: "Only the visible part" });
      vi.mocked(conversationsApi.getConversation).mockRejectedValue(new Error("Connection interrupted"));
      reconnectConversation();
      websocketHarness.fireEvent({ type: "turn_complete", turn_id: "turn-1" });
      await settleUi();

      const transcript = document.querySelector(".message-display")!;
      expect(transcript.textContent).toContain("Only the visible part");
      expect(requestText(recoveredRequest.content)).toBeDefined();
      expect(document.querySelector(".action.send")).not.toBeNull();
      expect(transcript.textContent).toContain(INCOMPLETE_RECORD_NOTICE);

      submitReconnectMessage("A send after the read failed");
      vi.mocked(conversationsApi.getConversation).mockResolvedValue(reconnectDetail({
        messages: [
          { ...recoveredRequest, client_id: clientId, turn_state: "completed" },
          {
            id: "reply-1", thread_id: rootThread, role: "assistant", turn_id: "turn-1",
            timestamp: "2026-04-07T12:00:02Z", turn_state: "completed", content: "The complete reply",
          },
        ],
      }));
      for (const listener of listeners) listener({ type: "session_updated", session_id: reconnectId });
      await vi.waitFor(() => expect(transcript.textContent).toContain("The complete reply"));
      expect(transcript.textContent).not.toContain(INCOMPLETE_RECORD_NOTICE);
      expect(requestText("A send after the read failed")).toBeDefined();
      expect(document.querySelector(".action.stop")).not.toBeNull();
    } finally {
      signals.mockRestore();
    }
  });

  it("shows a reply that ended in another tab while its conversation was being opened in this one", async () => {
    const listeners: Array<(event: ServerEvent) => void> = [];
    const signals = vi.spyOn(workSurface, "openSharedWorkSurfaceChannel").mockReturnValue({
      onSignal: (listener) => { listeners.push(listener); },
      onReconnect: () => {},
      close: () => {},
    });
    const branches = Promise.withResolvers<[]>();
    try {
      vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([makeTopic()]);
      vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
        makeConversationSummary({ id: reconnectId }),
      ]);
      // The record is read while the reply is still being written, in the
      // tab that holds the conversation.
      vi.mocked(conversationsApi.getConversation).mockResolvedValue(reconnectDetail({
        messages: [{ ...recoveredRequest, turn_state: "processing" }],
      }));
      vi.mocked(conversationsApi.listBranches).mockReturnValueOnce(branches.promise);
      setPath(`/conversations/${reconnectId}`);
      component = mount(App, { target: document.body });
      await vi.waitFor(() => expect(conversationsApi.listBranches).toHaveBeenCalled());

      // The reply ends before this tab has the conversation in view, and
      // the gateway's signal of it comes while the rest is still being read.
      vi.mocked(conversationsApi.getConversation).mockResolvedValue(reconnectDetail({
        messages: [
          { ...recoveredRequest, turn_state: "completed" },
          {
            id: "reply-1", thread_id: rootThread, role: "assistant", turn_id: "turn-1",
            timestamp: "2026-04-07T12:00:02Z", turn_state: "completed", content: "The reply finished elsewhere",
          },
        ],
      }));
      for (const listener of listeners) listener({ type: "session_updated", session_id: reconnectId });
      await settleUi();
      branches.resolve([]);
      await vi.waitFor(() => expect(websocketHarness.clientFor(reconnectId)).toBeDefined());
      // The other tab holds the conversation: this one's socket is refused.
      websocketHarness.fireStatus("error");

      await vi.waitFor(() => expect(document.querySelector(".message-display")?.textContent)
        .toContain("The reply finished elsewhere"));
      expect(requestText(recoveredRequest.content)).toBeDefined();
    } finally {
      branches.resolve([]);
      signals.mockRestore();
    }
  });

  it("settles a followed turn from the record once another tab holds its conversation", async () => {
    const listeners: Array<(event: ServerEvent) => void> = [];
    const signals = vi.spyOn(workSurface, "openSharedWorkSurfaceChannel").mockReturnValue({
      onSignal: (listener) => { listeners.push(listener); },
      onReconnect: () => {},
      close: () => {},
    });
    try {
      await openForReconnect();
      const clientId = submitReconnectMessage(recoveredRequest.content);
      websocketHarness.acknowledgeTurn("turn-1");
      websocketHarness.fireEvent({ type: "token", content: "Seen before the drop" });
      vi.mocked(conversationsApi.getConversation).mockResolvedValue(reconnectDetail({
        messages: [{ ...recoveredRequest, client_id: clientId, turn_id: "turn-1", turn_state: "processing" }],
      }));

      // The socket drops, and the redial finds another tab holding the
      // conversation. The turn is still running there.
      websocketHarness.fireStatus("reconnecting");
      websocketHarness.fireStatus("error");
      await settleUi();
      expect(document.querySelector(".action.stop")).not.toBeNull();

      vi.mocked(conversationsApi.getConversation).mockResolvedValue(reconnectDetail({
        messages: [
          { ...recoveredRequest, client_id: clientId, turn_id: "turn-1", turn_state: "completed" },
          {
            id: "reply-1", thread_id: rootThread, role: "assistant", turn_id: "turn-1",
            timestamp: "2026-04-07T12:00:02Z", turn_state: "completed", content: "The reply finished elsewhere",
          },
        ],
      }));
      for (const listener of listeners) listener({ type: "session_updated", session_id: reconnectId });

      const transcript = document.querySelector(".message-display")!;
      await vi.waitFor(() => expect(transcript.textContent).toContain("The reply finished elsewhere"));
      expect(transcript.textContent).not.toContain("Seen before the drop");
      expect(document.querySelector(".action.stop")).toBeNull();
      expect(document.querySelector(".action.send")).not.toBeNull();
    } finally {
      signals.mockRestore();
    }
  });

  it.each([
    { sequence: "the processing read returns before completion", lateProcessing: false, nextTurn: false },
    { sequence: "the processing read returns after completion", lateProcessing: true, nextTurn: false },
    { sequence: "the completed reply arrives during a newer turn", lateProcessing: false, nextTurn: true },
  ])("recovers the full reply when $sequence", async ({ lateProcessing, nextTurn }) => {
    const id = "conv-reconnect";
    const turnId = "interrupted-stream";
    const request = {
      id: "request-1",
      role: "user" as const,
      content: "Recover the whole reply",
      timestamp: "2026-04-07T12:00:01Z",
      turn_id: turnId,
    };

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([makeTopic()]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      makeConversationSummary({ id }),
    ]);
    const { promise: read, resolve: finishRead } = Promise.withResolvers<ConversationDetail>();
    const { promise: recorded, resolve: finishRecordingRead } = Promise.withResolvers<ConversationDetail>();
    vi.mocked(conversationsApi.getConversation)
      .mockResolvedValueOnce(makeConversationDetail({ id }))
      .mockReturnValueOnce(read)
      .mockReturnValueOnce(recorded);
    setPath(`/conversations/${id}`);
    component = mount(App, { target: document.body });
    await settleUi();
    websocketHarness.fireStatus("connected");

    function submit(text: string) {
      const textarea = document.querySelector<HTMLTextAreaElement>("textarea")!;
      flushSync(() => {
        textarea.value = text;
        textarea.dispatchEvent(new Event("input", { bubbles: true }));
      });
      flushSync(() => document.querySelector<HTMLButtonElement>(".action.send")!.click());
    }
    submit(request.content);
    const clientId = websocketHarness.submittedClientId();
    const processing = makeConversationDetail({
      id, messages: [{ ...request, client_id: clientId, turn_state: "processing" }],
    });
    const completed = makeConversationDetail({
      id, messages: [
        { ...request, client_id: clientId, turn_state: "completed" },
        {
          id: "reply-1", role: "assistant", content: "First half. Second half.",
          timestamp: "2026-04-07T12:00:02Z", turn_id: turnId, turn_state: "completed",
        },
      ],
    });
    websocketHarness.acknowledgeTurn(turnId);
    websocketHarness.fireEvent({ type: "token", content: "First half. " });
    await settleUi();
    expect(document.querySelector('[aria-label="Assistant message"]')?.textContent).toContain("First half.");

    websocketHarness.fireStatus("reconnecting");
    websocketHarness.fireStatus("connected");
    expect(conversationsApi.getConversation).toHaveBeenCalledTimes(2);
    if (!lateProcessing) {
      finishRead(processing);
      await settleUi();
    }
    websocketHarness.fireEvent({ type: "turn_complete", turn_id: turnId });
    await settleUi();
    if (nextTurn) {
      submit("A newer request");
      websocketHarness.fireEvent({ type: "token", content: "A newer reply is streaming" });
    }
    finishRecordingRead(completed);
    await settleUi();
    if (lateProcessing) {
      finishRead(processing);
      await settleUi();
    }

    const replies = document.querySelectorAll('[aria-label="Assistant message"]');
    expect(replies).toHaveLength(nextTurn ? 2 : 1);
    expect(replies[0].textContent).toContain("First half. Second half.");
    if (nextTurn) {
      expect(replies[1].textContent).toContain("A newer reply is streaming");
      expect(document.querySelector(".action.stop")).not.toBeNull();
    } else {
      expect(document.querySelector(".action.stop")).toBeNull();
    }
  });

  it("keeps a newer stream live when reconnect refresh completes late", async () => {
    const defaultTopic = makeTopic();
    let resolveReconnectRefresh!: (conversation: ConversationDetail) => void;
    const reconnectRefresh = new Promise<ConversationDetail>((resolve) => {
      resolveReconnectRefresh = resolve;
    });

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      makeConversationSummary({ id: "conv-reconnect" }),
    ]);
    vi.mocked(conversationsApi.getConversation)
      .mockResolvedValueOnce(makeConversationDetail({ id: "conv-reconnect" }))
      .mockReturnValueOnce(reconnectRefresh)
      .mockRejectedValueOnce(new Error("Terminal read interrupted"));

    setPath("/conversations/conv-reconnect");
    component = mount(App, { target: document.body });
    await settleUi();
    websocketHarness.fireStatus("connected");

    const textarea = document.querySelector<HTMLTextAreaElement>("textarea");
    expect(textarea).not.toBeNull();
    flushSync(() => {
      textarea!.value = "Turn active before reconnect";
      textarea!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() =>
      document.querySelector<HTMLButtonElement>(".action.send")!.click(),
    );
    websocketHarness.acknowledgeTurn("older-turn");
    websocketHarness.fireEvent({
      type: "token",
      content: "Older live content",
    });
    await settleUi();

    websocketHarness.fireStatus("reconnecting");
    websocketHarness.fireStatus("connected");
    expect(conversationsApi.getConversation).toHaveBeenCalledTimes(2);

    websocketHarness.fireEvent({
      type: "turn_complete",
      turn_id: "older-turn",
    });
    await settleUi();
    flushSync(() => {
      textarea!.value = "New turn while refresh is pending";
      textarea!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() =>
      document.querySelector<HTMLButtonElement>(".action.send")!.click(),
    );
    websocketHarness.acknowledgeTurn("newer-turn");
    websocketHarness.fireEvent({ type: "token", content: "New live content" });
    await settleUi();

    resolveReconnectRefresh(
      makeConversationDetail({
        id: "conv-reconnect",
        messages: [
          {
            role: "assistant",
            content: "Recovered older response",
            timestamp: "2026-04-07T12:04:00Z",
            turn_state: "completed",
            turn_id: "older-turn",
          },
        ],
      }),
    );
    await settleUi();

    expect(document.querySelector(".action.stop")).not.toBeNull();
    expect(document.querySelector(".message-display")?.textContent).toContain(
      "New live content",
    );
  });

  it("refreshes saved models before returning to the conversation and sending", async () => {
    const configured = makeSettings({
      "local/existing-model": {
        provider_id: "local",
        model_id: "existing-model",
        aliases: [],
        generation_preset: null,
      },
      "local/new-model": {
        provider_id: "local",
        model_id: "new-model",
        aliases: [],
        generation_preset: null,
      },
    });
    const saved = structuredClone(configured);
    saved.default_model = "local/new-model";
    vi.mocked(settingsApi.fetchSettings)
      .mockResolvedValueOnce(makeSettings())
      .mockResolvedValueOnce(configured)
      .mockResolvedValueOnce(saved)
      .mockResolvedValueOnce(saved)
      .mockRejectedValueOnce(new Error("transient catalogue failure"));
    vi.mocked(settingsApi.saveSettings)
      .mockResolvedValueOnce(saved)
      .mockResolvedValueOnce(configured);
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([makeTopic({ effective_default_model: null })]).mockResolvedValueOnce([makeTopic({ effective_default_model: "local/new-model" })]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([
      makeConversationSummary({ id: "conv-settings-model" }),
    ]);
    vi.mocked(conversationsApi.getConversation).mockResolvedValueOnce(
      makeConversationDetail({ id: "conv-settings-model" }),
    );

    setPath("/conversations/conv-settings-model");
    component = mount(App, { target: document.body });
    await settleUi();
    expect(document.body.textContent).toContain(NO_MODEL_GUIDANCE);

    flushSync(() => placeButton("Settings")!.click());
    await settleUi();
    await vi.waitFor(() => expect(labelledControl("Default model")).not.toBeNull());
    chooseDefaultModel("local/new-model");
    await expect.poll(() => document.body.textContent, { timeout: 2000 }).toContain(
      "Saved. Changes apply to new turns.",
    );

    flushSync(() => placeButton("Sessions")!.click());
    await settleUi();
    expect(window.location.pathname).toBe("/conversations/conv-settings-model");
    const composerModel = () =>
      document.querySelector<HTMLSelectElement>('select[aria-label="Model"]')?.selectedOptions[0]?.textContent?.trim();
    expect(composerModel()).toBe("Default · local/new-model");

    const textarea = document.querySelector<HTMLTextAreaElement>("textarea");
    flushSync(() => {
      textarea!.value = "Send with the newly saved model";
      textarea!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    const sendButton =
      document.querySelector<HTMLButtonElement>(".action.send");
    expect(sendButton?.disabled).toBe(false);
    flushSync(() => sendButton!.click());
    await settleUi();

    expect(settingsApi.fetchSettings).toHaveBeenCalledTimes(3);
    expect(websocketHarness.client.send).toHaveBeenCalledWith({
      type: "send_message",
      client_id: expect.any(String),
      content: "Send with the newly saved model",
      no_question_shown: true,
    });
    websocketHarness.acknowledgeTurn("first-model-turn");
    websocketHarness.fireEvent({
      type: "turn_complete",
      turn_id: "first-model-turn",
    });
    await settleUi();

    flushSync(() => placeButton("Settings")!.click());
    await settleUi();
    await vi.waitFor(() => expect(labelledControl("Default model")).not.toBeNull());
    chooseDefaultModel("local/existing-model");
    await expect.poll(() => document.body.textContent, { timeout: 2000 }).toContain(
      "Saved. Changes apply to new turns.",
    );
    expect(document.body.textContent).not.toContain(
      "transient catalogue failure",
    );
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(2);
    expect(settingsApi.fetchSettings).toHaveBeenCalledTimes(5);

    flushSync(() => placeButton("Sessions")!.click());
    await settleUi();
    expect(composerModel()).toBe("Default · local/new-model");

    const retainedTextarea =
      document.querySelector<HTMLTextAreaElement>("textarea");
    const retainedSendButton =
      document.querySelector<HTMLButtonElement>(".action.send");
    flushSync(() => {
      retainedTextarea!.value = "Send after the failed catalogue refresh";
      retainedTextarea!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(retainedSendButton?.disabled).toBe(false);
    flushSync(() => retainedSendButton!.click());
    await settleUi();

    expect(websocketHarness.client.send).toHaveBeenLastCalledWith({
      type: "send_message",
      client_id: expect.any(String),
      content: "Send after the failed catalogue refresh",
      no_question_shown: true,
    });
  });

  it("opens Activity from the rail of places and renders the overview", async () => {
    const defaultTopic = makeTopic();

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([]);
    vi.mocked(operatorApi.fetchOperatorOverview).mockResolvedValue(
      makeOperatorOverview(),
    );
    component = mount(App, { target: document.body });
    await settleUi();

    const activityButton = placeButton("Activity");
    expect(activityButton).toBeDefined();

    flushSync(() => activityButton!.click());
    await settleUi();
    expect(document.querySelector("main h1")?.textContent).toBe("Activity");
    expect(activityButton!.getAttribute("aria-current")).toBe("page");

    expect(operatorApi.fetchOperatorOverview).toHaveBeenCalled();
    // A line each for the channels and the devices, by what each is called.
    expect(document.body.textContent).toContain(
      "Development direct messages active, 1 linked chat",
    );
    expect(document.body.textContent).toContain("1 connected");
  });

  it("shows missing topic workspaces in the topic's settings and relinks them", async () => {
    const defaultTopic = makeTopic({ name: "Topic" });
    const missingWorkspace = makeWorkspaceAttachment({ is_missing: true });
    const relinkedWorkspace = makeWorkspaceAttachment({
      path: "/srv/topic",
      canonical_path: "/srv/topic",
      is_missing: false,
    });

    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([defaultTopic]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([]);
    vi.mocked(topicsApi.listTopicWorkspaces)
      .mockResolvedValueOnce([missingWorkspace])
      .mockResolvedValueOnce([relinkedWorkspace]);
    vi.mocked(topicsApi.relinkTopicWorkspace).mockResolvedValueOnce(
      relinkedWorkspace,
    );

    setPath("/settings/topic/default/workspaces");
    component = mount(App, { target: document.body });
    await waitForText("This folder is no longer at this path.");

    const relinkInput = document.querySelector<HTMLInputElement>(
      'input[aria-label="Replacement path for Codebase, last at /missing/codebase"]',
    );
    expect(relinkInput).not.toBeNull();
    flushSync(() => {
      relinkInput!.value = "/srv/topic";
      relinkInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });

    const relinkButton = Array.from(
      document.querySelectorAll<HTMLButtonElement>("button"),
    ).find((button) => button.textContent?.trim() === "Use this path");
    expect(relinkButton).toBeDefined();
    flushSync(() => relinkButton!.click());
    await settleUi();

    expect(topicsApi.relinkTopicWorkspace).toHaveBeenCalledWith(
      defaultTopic.id,
      missingWorkspace.id,
      "/srv/topic",
    );
    expect(topicsApi.detachTopicWorkspace).not.toHaveBeenCalled();
    expect(topicsApi.attachTopicWorkspace).not.toHaveBeenCalled();
  });

  it("shows a topic and a folder made by anyone else, in each view already open, once the gateway signals the change", async () => {
    const listeners: Array<(event: ServerEvent) => void> = [];
    const signals = vi.spyOn(workSurface, "openSharedWorkSurfaceChannel").mockReturnValue({
      onSignal: (listener) => { listeners.push(listener); },
      onReconnect: () => {},
      close: () => {},
    });
    const settingsChanged = () => { for (const listener of listeners) listener({ type: "settings_changed" }); };
    const indexTopics = () => Array.from(
      document.querySelectorAll<HTMLAnchorElement>('nav[aria-label="Settings pages"] a[href^="/settings/topic/"]'),
      (link) => link.textContent?.trim(),
    );
    const filterTopics = () => Array.from(
      document.querySelector<HTMLSelectElement>('select[aria-label="Show sessions from"]')?.options ?? [],
      (option) => option.textContent?.trim(),
    );
    try {
      const garden = makeTopic({ name: "Garden" });
      const atlas = makeTopic({ id: "proj-atlas", name: "Atlas", slug: "atlas" });
      vi.mocked(topicsApi.listTopics).mockResolvedValue([garden]);
      setPath("/settings/topic/default/workspaces");
      component = mount(App, { target: document.body });
      await vi.waitFor(() => expect(indexTopics()).toEqual(["Garden"]));
      expect(document.body.textContent).not.toContain("/srv/atlas-files");

      // An agent makes a topic and attaches a folder to the one in view.
      vi.mocked(topicsApi.listTopics).mockResolvedValue([garden, atlas]);
      vi.mocked(topicsApi.listTopicWorkspaces).mockResolvedValue([
        makeWorkspaceAttachment({ label: "AtlasFiles", path: "/srv/atlas-files", canonical_path: "/srv/atlas-files" }),
      ]);
      settingsChanged();
      await vi.waitFor(() => expect(indexTopics()).toEqual(["Garden", "Atlas"]));
      await waitForText("/srv/atlas-files");

      // The Sessions list, opened afterwards with no reload, offers the topic.
      const sessions = Array.from(document.querySelectorAll<HTMLButtonElement>('nav[aria-label="Places"] button'))
        .find((place) => place.textContent?.trim() === "Sessions");
      if (!sessions) throw new Error("The places have no Sessions entry");
      flushSync(() => sessions.click());
      await vi.waitFor(() => expect(filterTopics()).toEqual(["All topics", "Garden", "Atlas"]));

      // The agent deletes the topic while the list is open.
      vi.mocked(topicsApi.listTopics).mockResolvedValue([garden]);
      settingsChanged();
      await vi.waitFor(() => expect(filterTopics()).toEqual(["All topics", "Garden"]));
    } finally {
      signals.mockRestore();
    }
  });

  it("reaches the voice settings from the settings navigation", async () => {
    vi.mocked(topicsApi.listTopics).mockResolvedValueOnce([makeTopic()]);
    vi.mocked(conversationsApi.listConversations).mockResolvedValueOnce([]);
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(makeSettings({}));
    setPath("/settings/providers");
    component = mount(App, { target: document.body });
    await vi.waitFor(() =>
      expect(document.querySelector('nav[aria-label="Settings pages"]')).not.toBeNull(),
    );

    const voice = Array.from(
      document.querySelectorAll<HTMLAnchorElement>(
        'nav[aria-label="Settings pages"] a',
      ),
    ).find((link) => link.textContent?.trim() === "Voice");
    if (!voice) throw new Error("Settings navigation has no Voice entry");
    flushSync(() => voice.click());
    await settleUi();

    expect(window.location.pathname).toBe("/settings/voice");
    expect(labelledControl("Transcription model")).not.toBeNull();
    expect(document.body.textContent).toContain("OpenAI-compatible provider");
  });

  // ---- Deletion -------------------------------------------------------------

  const DELETED_ELSEWHERE = "The session you had open was deleted.";
  const goneFromGateway = () => new ApiError(404, "not_found", `conversation ${reconnectId} not found`);
  const nothingBesides = { stopped_work: false, folders_removed: [], folders_kept: [], changes_kept: [], schedules_deleted: [] };
  const earlierQuestion = {
    id: "earlier-1", thread_id: rootThread, role: "user" as const, origin: "user" as const,
    content: "An earlier question", timestamp: "2026-04-07T11:00:00Z", turn_id: "turn-0", turn_state: "completed" as const,
  };

  /** Runs a journey with the gateway's page-wide signals in the journey's hands. */
  async function withSignals(journey: (signal: (event: ServerEvent) => void) => Promise<void>): Promise<void> {
    const listeners: Array<(event: ServerEvent) => void> = [];
    const signals = vi.spyOn(workSurface, "openSharedWorkSurfaceChannel").mockReturnValue({
      onSignal: (listener) => { listeners.push(listener); },
      onReconnect: () => {},
      close: () => {},
    });
    try {
      await journey((event) => { for (const listener of listeners) listener(event); });
    } finally {
      signals.mockRestore();
    }
  }

  /** Opens a session with an earlier exchange in it and a reply being written. */
  async function openWithReplyRunning(): Promise<void> {
    await openForReconnect(reconnectDetail({ messages: [earlierQuestion] }));
    vi.mocked(topicsApi.listTopics).mockResolvedValue([makeTopic()]);
    submitReconnectMessage("Write the report");
    websocketHarness.acknowledgeTurn("turn-1");
    websocketHarness.fireEvent({ type: "token", content: "A reply still being written" });
    await settleUi();
    expect(document.querySelector(".action.stop")).not.toBeNull();
  }

  /** The gateway no longer has the session: every read of it answers "not found". */
  function deleteAtGateway(): void {
    vi.mocked(conversationsApi.getConversation).mockRejectedValue(goneFromGateway());
    vi.mocked(conversationsApi.listBranches).mockRejectedValue(goneFromGateway());
    vi.mocked(conversationsApi.listConversations).mockResolvedValue([]);
  }

  function expectNothingOfTheDeletedSession(): void {
    expect(window.location.pathname).toBe("/");
    const page = document.body.textContent;
    expect(page).not.toContain("A reply still being written");
    expect(page).not.toContain("Write the report");
    expect(page).not.toContain("An earlier question");
    expect(page).not.toContain("Could not open the conversation");
    // No running work, and nothing to stop.
    expect(document.querySelector(".action.stop")).toBeNull();
    expect(page).not.toContain("Preparing");
    // The composer in view starts a new session; it sends nothing into the deleted one.
    expect(sessionSection()?.querySelector("h1")?.textContent).toBe("New session");
    expect(draftTopicSelect()).not.toBeNull();
    expect(websocketHarness.clientFor(reconnectId)!.disconnect).toHaveBeenCalled();
  }

  it("shows that a session deleted elsewhere was deleted, and nothing else of it, on the gateway's signal", async () => {
    await withSignals(async (signal) => {
      await openWithReplyRunning();

      deleteAtGateway();
      signal({ type: "session_updated", session_id: reconnectId });

      await waitForText(DELETED_ELSEWHERE);
      expectNothingOfTheDeletedSession();
      expect(document.body.textContent).not.toContain("no longer exists");
      // The next message starts a session of its own.
      const sent = websocketHarness.clientFor(reconnectId)!.send.mock.calls.length;
      vi.mocked(conversationsApi.createConversation).mockResolvedValue({
        id: "conv-after", agent_id: "gateway", topic_id: "proj-default",
        created_at: "2026-04-07T13:00:00Z", last_activity: "2026-04-07T13:00:00Z",
      } as ConversationResponse);
      vi.mocked(conversationsApi.getConversation).mockImplementation(async (id) => makeConversationDetail({ id }));
      vi.mocked(conversationsApi.listBranches).mockResolvedValue([]);
      const textarea = document.querySelector<HTMLTextAreaElement>("textarea")!;
      flushSync(() => {
        textarea.value = "Start again";
        textarea.dispatchEvent(new Event("input", { bubbles: true }));
      });
      flushSync(() => document.querySelector<HTMLButtonElement>(".action.send")!.click());
      await vi.waitFor(() => expect(websocketHarness.clientFor("conv-after")).toBeDefined());
      expect(websocketHarness.clientFor(reconnectId)!.send.mock.calls).toHaveLength(sent);
    });
  });

  it("shows that a session was deleted when its topic was deleted elsewhere, and starts the next one in no topic", async () => {
    await withSignals(async (signal) => {
      await openWithReplyRunning();

      // The topic went with every session in it: the gateway says so of
      // each session, and of the topics.
      deleteAtGateway();
      vi.mocked(topicsApi.listTopics).mockResolvedValue([]);
      signal({ type: "session_updated", session_id: reconnectId });
      signal({ type: "settings_changed" });

      await waitForText(DELETED_ELSEWHERE);
      expectNothingOfTheDeletedSession();
      await vi.waitFor(() => expect(draftTopicSelect()?.value).toBe(""));
      expect(Array.from(draftTopicSelect()!.options, (option) => option.value)).not.toContain("proj-default");
    });
  });

  it("moves a session not yet started out of a topic deleted elsewhere", async () => {
    await withSignals(async (signal) => {
      vi.mocked(topicsApi.listTopics).mockResolvedValue([makeTopic()]);
      component = mount(App, { target: document.body });
      await vi.waitFor(() => expect(draftTopicSelect()).not.toBeNull());
      await chooseDraftTopic("proj-default");
      expect(draftTopicSelect()?.value).toBe("proj-default");

      // The gateway has nothing to say of a topic that is gone.
      const readAgents = vi.mocked(agentDefinitionsApi.listEffectiveAgentDefinitions);
      const agentsOf = readAgents.getMockImplementation();
      readAgents.mockImplementation(async (topicId) => {
        if (topicId === "proj-default") throw goneFromGateway();
        return agentsOf ? agentsOf(topicId) : [];
      });
      vi.mocked(topicsApi.listTopics).mockResolvedValue([]);
      signal({ type: "settings_changed" });

      await vi.waitFor(() => expect(draftTopicSelect()?.value).toBe(""));
      expect(Array.from(draftTopicSelect()!.options, (option) => option.value)).not.toContain("proj-default");
      // The session to start is in the general scope, with that scope's
      // models, and not left asking for a deleted topic's.
      await vi.waitFor(() => expect(readAgents.mock.lastCall).toEqual([null]));
      await settleUi();
      expect(document.body.textContent).not.toContain("Could not load the conversation's models");
      // Nothing was open, so nothing is said to have been deleted.
      expect(document.body.textContent).not.toContain(DELETED_ELSEWHERE);
      expect(document.body.textContent).not.toContain("no longer exists");

      // The first message starts its session in no topic, not in one that
      // has gone.
      vi.mocked(conversationsApi.createConversation).mockResolvedValue({
        id: "conv-after", agent_id: "gateway", topic_id: null,
        created_at: "2026-04-07T13:00:00Z", last_activity: "2026-04-07T13:00:00Z",
      } as ConversationResponse);
      const textarea = document.querySelector<HTMLTextAreaElement>("textarea")!;
      flushSync(() => {
        textarea.value = "Start here";
        textarea.dispatchEvent(new Event("input", { bubbles: true }));
      });
      flushSync(() => document.querySelector<HTMLButtonElement>(".action.send")!.click());
      await vi.waitFor(() => expect(conversationsApi.createConversation).toHaveBeenCalled());
      expect(conversationsApi.createConversation).toHaveBeenCalledExactlyOnceWith(null, null, null, null, null);
    });
  });

  it("keeps what the person was writing in a session deleted elsewhere, for the session about to start", async () => {
    await withSignals(async (signal) => {
      await openForReconnect(reconnectDetail({ messages: [earlierQuestion] }));
      const written = "Half a thought, not sent";
      flushSync(() => {
        const textarea = document.querySelector<HTMLTextAreaElement>("textarea")!;
        textarea.value = written;
        textarea.dispatchEvent(new Event("input", { bubbles: true }));
      });

      deleteAtGateway();
      signal({ type: "session_updated", session_id: reconnectId });

      await waitForText(DELETED_ELSEWHERE);
      expect(sessionSection()?.querySelector("h1")?.textContent).toBe("New session");
      await vi.waitFor(() => expect(document.querySelector<HTMLTextAreaElement>("textarea")?.value).toBe(written));
    });
  });

  it("shows the same after a gap in the gateway's signals", async () => {
    await withSignals(async (signal) => {
      await openWithReplyRunning();

      deleteAtGateway();
      signal({ type: "lagged", dropped: 3 });

      await waitForText(DELETED_ELSEWHERE);
      expectNothingOfTheDeletedSession();
    });
  });

  it("shows the same where the session's socket closes and can no longer be opened", async () => {
    await openWithReplyRunning();

    deleteAtGateway();
    // The socket client's own account: it lost the connection, asked the
    // gateway, and was told the conversation is not there.
    websocketHarness.fireStatus("reconnecting");
    websocketHarness.fireStatus("error");
    websocketHarness.clientFor(reconnectId)!.fireMissing();

    await waitForText(DELETED_ELSEWHERE);
    expectNothingOfTheDeletedSession();
  });

  it("keeps a session whose read fails for another reason", async () => {
    await withSignals(async (signal) => {
      await openWithReplyRunning();

      vi.mocked(conversationsApi.listBranches).mockRejectedValue(new ApiError(503, null, "HTTP 503 from GET /api/conversations"));
      signal({ type: "session_updated", session_id: reconnectId });
      await settleUi();

      expect(document.body.textContent).not.toContain(DELETED_ELSEWHERE);
      expect(window.location.pathname).toBe(`/conversations/${reconnectId}`);
      expect(document.querySelector(".action.stop")).not.toBeNull();
    });
  });

  async function deleteOpenSession(): Promise<void> {
    vi.mocked(operatorApi.listSchedules).mockResolvedValue({ schedules: [] });
    const button = (label: string) => Array.from(sessionSection()!.querySelectorAll("button"))
      .find((candidate) => candidate.textContent?.trim() === label)!;
    flushSync(() => sessionSection()!.querySelector<HTMLButtonElement>('button[aria-label="Session actions"]')!.click());
    flushSync(() => button("Delete session…").click());
    await vi.waitFor(() => expect(button("Delete session").disabled).toBe(false));
    flushSync(() => button("Delete session").click());
  }

  const deletionNotices = () => Array.from(document.querySelectorAll('.toasts [role="status"]'));

  it("tells of a folder kept and schedules deleted once the session a person deleted has gone from view", async () => {
    await withSignals(async (signal) => {
      await openForReconnect(reconnectDetail({ messages: [earlierQuestion] }));
      const answer = Promise.withResolvers<Awaited<ReturnType<typeof conversationsApi.deleteConversation>>>();
      vi.mocked(conversationsApi.deleteConversation).mockReturnValue(answer.promise);
      await deleteOpenSession();

      // The gateway announces the deletion before it answers the one who asked.
      deleteAtGateway();
      signal({ type: "session_updated", session_id: reconnectId });
      await settleUi();
      answer.resolve({
        stopped_work: false,
        folders_removed: [],
        folders_kept: [{ path: "/data/workspaces/report", because: "another session (conv-other) was given /data/workspaces/report to work in" }],
        changes_kept: [], schedules_deleted: [{ id: "schedule-1", message: "Read the inbox" }, { id: "schedule-2", message: "Water the plants" }],
      });

      await waitForText("The session was deleted.");
      expect(conversationsApi.deleteConversation).toHaveBeenCalledExactlyOnceWith(reconnectId);
      expect(window.location.pathname).toBe("/");
      expect(document.body.textContent).not.toContain("An earlier question");
      const [notice] = deletionNotices();
      expect(Array.from(notice.querySelectorAll("p")).map((line) => line.textContent)).toEqual([
        "The session was deleted.",
        "The folder /data/workspaces/report was kept, because another session (conv-other) was given /data/workspaces/report to work in.",
        "The schedules “Read the inbox” and “Water the plants” were deleted with the session.",
      ]);
      // Their own deletion is not news from somewhere else.
      expect(document.body.textContent).not.toContain(DELETED_ELSEWHERE);
      expect(document.body.textContent).not.toContain("no longer exists");

      flushSync(() => notice.querySelector<HTMLButtonElement>('button[aria-label="Dismiss notice"]')!.click());
      expect(deletionNotices()).toEqual([]);
    });
  });

  it("confirms a deletion even when it kept no folder and deleted no schedule", async () => {
    await openForReconnect();
    vi.mocked(conversationsApi.deleteConversation).mockResolvedValue({ ...nothingBesides, stopped_work: true, folders_removed: ["/data/workspaces/report"] });
    await deleteOpenSession();

    await vi.waitFor(() => expect(window.location.pathname).toBe("/"));
    await settleUi();
    expect(deletionNotices().map((notice) => notice.querySelector("p")?.textContent)).toEqual(["The session was deleted."]);
    expect(document.querySelector('.toasts [role="alert"]')).toBeNull();
  });

  it("treats a session that was already gone when the person deleted it as deleted", async () => {
    await openForReconnect();
    vi.mocked(conversationsApi.deleteConversation).mockRejectedValue(goneFromGateway());
    deleteAtGateway();
    await deleteOpenSession();

    await waitForText(DELETED_ELSEWHERE);
    expect(window.location.pathname).toBe("/");
    expect(document.body.textContent).not.toContain("Could not delete conversation");
  });

  it("tells of what deleting a topic kept and deleted, in the place the page goes to, and clears its open session", async () => {
    await withSignals(async (signal) => {
      await openWithReplyRunning();
      vi.mocked(settingsApi.fetchSettings).mockResolvedValue(makeSettings({}));
      flushSync(() => sessionSection()!.querySelector<HTMLButtonElement>('button[title="Open this topic\'s settings"]')!.click());
      await vi.waitFor(() => expect(window.location.pathname).toBe("/settings/topic/default/overview"));
      const button = (label: string) => Array.from(document.querySelectorAll("button"))
        .find((candidate) => candidate.textContent?.trim() === label)!;
      await vi.waitFor(() => expect(button("Delete topic…")).toBeDefined());

      const answer = Promise.withResolvers<Awaited<ReturnType<typeof topicsApi.deleteTopic>>>();
      vi.mocked(topicsApi.deleteTopic).mockReturnValue(answer.promise);
      flushSync(() => button("Delete topic…").click());
      expect(document.body.textContent).toContain("settings, agents and memory stay in topics/default");
      flushSync(() => button("Delete default").click());
      // The topic's sessions go first, and the gateway says so as they do.
      deleteAtGateway();
      vi.mocked(topicsApi.listTopics).mockResolvedValue([]);
      signal({ type: "session_updated", session_id: reconnectId });
      signal({ type: "settings_changed" });
      await settleUi();
      expect(document.body.textContent).not.toContain("Topic not found");
      answer.resolve({
        conversations_deleted: 1,
        conversations_stopped: [reconnectId],
        workflow_runs_stopped: [],
        folders_removed: [],
        folders_kept: [{ path: "/data/workspaces/report", because: "you allowed other sessions to use /data/workspaces/report" }],
        changes_kept: [], schedules_deleted: [{ id: "schedule-1", message: "Read the inbox" }],
      });

      await vi.waitFor(() => expect(window.location.pathname).toBe("/settings/providers"));
      await waitForText("The topic was deleted.");
      expect(topicsApi.deleteTopic).toHaveBeenCalledExactlyOnceWith("proj-default");
      expect(Array.from(deletionNotices()[0].querySelectorAll("p")).map((line) => line.textContent)).toEqual([
        "The topic was deleted.",
        "The folder /data/workspaces/report was kept, because you allowed other sessions to use /data/workspaces/report.",
        "The schedule “Read the inbox” was deleted with the topic.",
      ]);
      // The session went with the person's own deletion of its topic.
      expect(document.body.textContent).not.toContain(DELETED_ELSEWHERE);

      // Back at the sessions, the deleted topic's session is not there, and
      // the one ready to start is in no topic.
      flushSync(() => placeButton("Sessions")!.click());
      await vi.waitFor(() => expect(sessionSection()?.querySelector("h1")?.textContent).toBe("New session"));
      expect(window.location.pathname).toBe("/");
      expect(document.body.textContent).not.toContain("A reply still being written");
      expect(document.querySelector(".action.stop")).toBeNull();
      await vi.waitFor(() => expect(draftTopicSelect()?.value).toBe(""));
    });
  });
});
