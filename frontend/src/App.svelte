<!--
  Root application component.

  Startup sequence:
    1. Create stores (synchronous, no IO).
    2. Wire cross-store events: connection → streaming, reconnect → refresh.
    3. onMount: load the topic list, then initialise the router (reads the
       URL, selects any conversation referenced by the path — which brings
       that conversation's topic into scope).
    4. Render: loading splash → layout, or error screen if the gateway is unreachable.

  The front door is the recent-sessions list; a topic is the context a
  session carries, never a place the user must open first. Starting a session
  from the front door opens the composer in the chosen scope (a topic or
  none) and the first message creates the conversation there.
-->
<script lang="ts">
  import { pairingRequired } from "./lib/stores/access";
  import { onDestroy, onMount } from "svelte";
  import AppLayout from "./lib/components/AppLayout.svelte";
  import PairingDialog from "./lib/components/PairingDialog.svelte";
  import { getConversation, stopConversationTurn } from "./lib/api/conversations";
  import { fetchSettings } from "./lib/api/settings";
  import { openSharedWorkSurfaceChannel } from "./lib/api/work-surface";
  import { listEffectiveAgentDefinitions } from "./lib/api/agent-definitions";
  import type { EffectiveAgentDefinitionResponse } from "./lib/protocol/EffectiveAgentDefinitionResponse";
  import type { ConversationStore } from "./lib/stores/conversations";
  import type { ConversationDetail, MessageView } from "./lib/types";
  import { ApiError } from "./lib/api/error";
  import { createConversationStore } from "./lib/stores/conversations";
  import { createConnectionStore } from "./lib/stores/connection";
  import { createSurfacesStore } from "./lib/stores/surfaces";
  import {
    createStreamingStore,
    withConversationAutoCreate,
    type ConversationCreation,
    type WaitingSend,
  } from "./lib/stores/streaming";
  import { createTopicStore } from "./lib/stores/topics";
  import { watchOpenConversation } from "./lib/open-conversation-updates";
  import { watchSessionList } from "./lib/session-list-updates";
  import { conversationPath, createRouter } from "./lib/router";
  import type { Route } from "./lib/router";
  import { getDesktopRuntime } from "./lib/runtime";
  import {
    DISPLAY_PREFERENCES_CHANGED,
    readDisplayPreferences,
    writeDisplayPreferences,
    type DisplayPreferences,
  } from "./lib/display-preferences";
  type Surface = "conversation" | "operator" | "surfaces";

  // ---------------------------------------------------------------------------
  // Store creation
  // ---------------------------------------------------------------------------

  const topicStore = createTopicStore();
  let streamingStore: ReturnType<typeof createStreamingStore>;
  const waitingSendsBeforeReconnect = new WeakSet<WaitingSend>();
  const conversationStore = createConversationStore(
    (record, threadId, checkMissing) => {
      streamingStore.reconcileWaitingSends(record.id, threadId, record.messages, record.queued, checkMissing);
    },
    (conversationId, threadId) => new Set(streamingStore.streamFor(conversationId).waitingSends
      .filter((send) => send.thread_id === threadId && waitingSendsBeforeReconnect.has(send))
      .map((send) => send.client_id)),
    (conversationId, threadId) => router.replaceConversationThread(conversationId, threadId),
  );

  // A turn can outlive its socket and the view that sent it. Keep its
  // thread and generation until the gateway record accounts for the ending.
  type TurnRecovery = {
    generation: number;
    threadId: string | null;
    reportMissingRequest: boolean;
    stopping?: boolean;
    ending?: {
      accepts(record: ConversationDetail): boolean;
      visibleMessages: MessageView[];
    };
  };
  const recoveringTurns = new Map<string, TurnRecovery>();

  function recoveringTurn(conversationId: string): TurnRecovery | undefined {
    const recovery = recoveringTurns.get(conversationId);
    if (recovery) {
      const stream = streamingStore.streamFor(conversationId);
      const waiting = recovery.stopping ? stream.isStreaming : connectionStore.hasLocalStream(conversationId);
      if (recovery.ending || (waiting && stream.activeTurnGeneration === recovery.generation)) return recovery;
    }
    recoveringTurns.delete(conversationId);
    return undefined;
  }

  async function refreshRecoveringTurn(conversationId: string, recovery: TurnRecovery): Promise<void> {
    const ending = recovery.ending;
    const isCurrent = () => recoveringTurn(conversationId) === recovery && recovery.ending === ending;
    const record = await conversationStore.refreshConversationRecord(conversationId, recovery.threadId, {
      isCurrent,
      accepts: ending?.accepts,
      before: ending?.visibleMessages,
      reportFailure: true,
    });
    if (!record || !isCurrent()) return;
    if (ending) {
      recoveringTurns.delete(conversationId);
    } else {
      streamingStore.reconcileAfterReconnect(
        recovery.generation, conversationId, record.messages, record.queued, recovery.reportMissingRequest,
      );
      recoveringTurn(conversationId);
    }
  }

  async function refreshObservedConversation(): Promise<void> {
    const conversationId = conversationStore.activeConversation?.id;
    if (!conversationId) return;
    const recovery = recoveringTurn(conversationId);
    if (recovery && conversationStore.branchIdFor(conversationId, recovery.threadId) === (conversationStore.activeThreadId ?? null)) {
      await refreshRecoveringTurn(conversationId, recovery);
      return;
    }

    if (conversationStore.historyRecoveryIncomplete) {
      await conversationStore.refreshConversationRecord(conversationId, conversationStore.activeThreadId ?? null, { reportFailure: true });
      return;
    }

    // A session signal can arrive before a locally sent request reaches the
    // gateway. Its transcript may still be empty while the socket opens.
    const stream = streamingStore.streamFor(conversationId);
    const generation = stream.activeTurnGeneration;
    const isObserving = () => connectionStore.status !== "connected" &&
      !connectionStore.hasLocalStream(conversationId) &&
      stream.activeTurnGeneration === generation;
    if (isObserving()) await conversationStore.refreshActiveConversation(isObserving);
  }

  const connectionStore = createConnectionStore({
    // The gateway offers every waiting question when a connection opens.
    onConnected: (conversationId) => streamingStore.awaitQuestionReplay(conversationId),
    onReconnect: (conversationId, sentPendingMessages) => {
      streamingStore.clearConnectionError(conversationId);
      const stream = streamingStore.streamFor(conversationId);
      // Frames flushed on reconnect may still be on their way. Keep earlier
      // sends eligible for later reads if the first read fails or finds a turn running.
      if (!sentPendingMessages) {
        for (const send of stream.waitingSends) {
          if (!send.unconfirmed) waitingSendsBeforeReconnect.add(send);
        }
      }
      if (connectionStore.hasLocalStream(conversationId)) {
        recoveringTurns.set(conversationId, {
          generation: stream.activeTurnGeneration,
          threadId: stream.threadId,
          // A frame sent on this socket may still be on its way when the
          // HTTP read completes. Wait for the gateway to account for it.
          reportMissingRequest: !sentPendingMessages,
        });
      }
      const recovery = recoveringTurn(conversationId);
      if (recovery) void refreshRecoveringTurn(conversationId, recovery);

      const threads = new Set(stream.waitingSends.map((send) => send.thread_id));
      if (conversationStore.activeConversation?.id === conversationId) {
        threads.add(conversationStore.activeThreadId ?? null);
      }
      if (recovery) threads.delete(conversationStore.branchIdFor(conversationId, recovery.threadId));
      for (const threadId of threads) {
        void conversationStore.refreshConversationRecord(conversationId, threadId, { reportFailure: true });
      }
    },
  });

  streamingStore = createStreamingStore({
    conversationStore,
    connectionStore,
    stopTurn: async (id) => {
      const stream = streamingStore.streamFor(id);
      const generation = stream.activeTurnGeneration;
      const threadId = connectionStore.hasLocalStream(id) ? stream.threadId : conversationStore.activeThreadId ?? null;
      await stopConversationTurn(id);
      if (!stream.isStreaming || stream.activeTurnGeneration !== generation) return;
      const recovery = { generation, threadId, stopping: true, reportMissingRequest: false };
      recoveringTurns.set(id, recovery);
      void refreshRecoveringTurn(id, recovery);
    },
  });

  connectionStore.onServerEvent((event, conversationId) => {
    const recovery = recoveringTurn(conversationId);
    const recordedEnding = recovery && !recovery.ending && streamingStore.recordedTurnEnding(conversationId);
    streamingStore.handleServerEvent(event, conversationId, Boolean(recordedEnding));
    if ((event.type === "message_refused" || event.type === "turn_failed") &&
        conversationStore.activeConversation?.id === conversationId) {
      void refreshScopeModels();
    }
    if (recordedEnding && (
      !connectionStore.hasLocalStream(conversationId) ||
      streamingStore.streamFor(conversationId).activeTurnGeneration !== recovery.generation
    )) {
      // Settle the live controls immediately. A second read includes the
      // recorded ending and retires any read that began while it was running.
      const turnId = event.type === "turn_complete" || event.type === "output_schema_failed" ||
        event.type === "cancelled" || event.type === "turn_failed" || event.type === "turn_interrupted"
        ? event.turn_id : undefined;
      const active = conversationStore.activeConversation;
      recovery.ending = {
        accepts: (record) => recordedEnding(record.messages, turnId),
        visibleMessages: active?.id === conversationId &&
          (conversationStore.branchIdFor(conversationId, recovery.threadId) === conversationStore.activeThreadId ||
            active.root_thread_id === undefined)
          ? active.messages : [],
      };
      void refreshRecoveringTurn(conversationId, recovery);
    }
  });

  // Surfaces and session lists share the gateway’s page-wide signal channel.
  const surfacesStore = createSurfacesStore();
  onDestroy(() => surfacesStore.stopListening());

  // ---------------------------------------------------------------------------
  // Router-aware conversation actions
  // ---------------------------------------------------------------------------
  // These wrappers add URL and WebSocket side effects to the raw store methods.
  // Child components receive a proxy shaped like ConversationStore that calls
  // these instead of the originals, keeping the URL and connection in sync.

  // Selecting or starting a session is not navigation: the channel rides the
  // surface the user is standing on, so reaching a conversation must not move
  // them off their work. Only the operator surface, which carries no channel,
  // hands them back to the conversation surface.
  function keepSurfaceForConversation(): void {
    if (activeSurface === "operator") activeSurface = "conversation";
  }

  async function openConversation(
    id: string, isCurrent: () => boolean, sourceThread?: string | null,
  ): Promise<void> {
    actionError = null;
    scopeGeneration += 1;
    await conversationStore.selectConversation(id, isCurrent, (record) => {
      connectionStore.connectTo(id);
      if (!connectionStore.hasLocalStream(id)) return;
      const stream = streamingStore.streamFor(id);
      const generation = stream.activeTurnGeneration;
      // A terminal row for this turn retires its live output, even if the
      // socket missed the ending: in the same update as the selected
      // transcript when the turn ran there, else once its own thread is read.
      const settleFrom = (messages: MessageView[], queued: ConversationDetail["queued"]) => {
        if (!streamingStore.recordedTurnEnding(id)(messages)) return;
        streamingStore.reconcileAfterReconnect(generation, id, messages, queued, false);
        recoveringTurn(id);
      };
      if (conversationStore.branchIdFor(id, stream.threadId) === null) {
        settleFrom(record.messages, record.queued);
        return;
      }
      void conversationStore.refreshConversationRecord(id, stream.threadId, {
        isCurrent: () => stream.activeTurnGeneration === generation,
        reportFailure: true,
      }).then((thread) => {
        if (thread) settleFrom(thread.messages, thread.queued);
      });
    });
    if (!isCurrent()) return;
    if (sourceThread && !conversationStore.branches?.some(branch => branch.child_thread_id === sourceThread)) {
      actionError = "Could not open conversation branch";
    } else if (sourceThread) {
      await conversationStore.selectThread!(sourceThread);
      if (!isCurrent()) return;
    }
    if (currentRoute.surfaceId) activeSurface = "surfaces";
    else if (sourceThread !== undefined) activeSurface = "conversation";
    else keepSurfaceForConversation();
    pendingStart = null;

    const conversation = conversationStore.activeConversation;
    if (conversation) {
      await bringScopeIntoView(conversation.topic_id ?? null, undefined, true).catch((error) => {
        if (isCurrent()) actionError = describeActionError("Could not load session scope", error);
      });
    }
  }

  // The sidebar and agent list follow the session's scope: its topic, or
  // the general scope for a session without one. Opening a conversation
  // reads the catalogue again so it reflects current scope files.
  async function bringScopeIntoView(
    topicId: string | null,
    knownDefinitions?: EffectiveAgentDefinitionResponse[],
    reopening = false,
  ): Promise<void> {
    const inView = topicStore.currentTopic?.id ?? null;
    if (inView === topicId && scopeLoadedFor === topicId) {
      if (reopening) await loadScopeAgentDefinitions(topicId);
      return;
    }
    scopeLoadedFor = topicId;
    agentDefinitions = knownDefinitions ?? [];
    scopedCatalogueError = null;
    // Clear the old rows before publishing the new scope. Awaiting even a
    // local topic selection can yield a rendered frame beneath its header.
    const loading = conversationStore.loadConversations(topicId);
    if (topicId && inView !== topicId) {
      await Promise.all([loading, topicStore.selectTopic(topicId)]);
    } else {
      if (!topicId && inView) topicStore.closeTopic();
      await loading;
    }
    if (scopeLoadedFor === topicId) await loadScopeAgentDefinitions(topicId);
  }

  let scopeDefinitionsGeneration = 0;
  let scopedCatalogueError = $state<string | null>(null);

  async function refreshScopeModels(): Promise<void> {
    if (scopeLoadedFor !== undefined) await loadScopeAgentDefinitions(scopeLoadedFor);
  }

  async function loadScopeAgentDefinitions(topicId: string | null): Promise<void> {
    const generation = ++scopeDefinitionsGeneration;
    try {
      const definitions = await listEffectiveAgentDefinitions(topicId);
      if (generation === scopeDefinitionsGeneration && scopeLoadedFor === topicId) {
        agentDefinitions = definitions;
        scopedCatalogueError = null;
      }
    } catch (error) {
      if (generation === scopeDefinitionsGeneration && scopeLoadedFor === topicId) {
        agentDefinitions = [];
        scopedCatalogueError = "Could not load the conversation's models. Refresh models to try again.";
      }
      console.error("Failed to load agent definitions:", error);
    }
  }

  // The scope whose sidebar and agent list are loaded; null for the general
  // scope, undefined before any load.
  let scopeLoadedFor: string | null | undefined = undefined;

  // Connect and navigate only if this creation still owns the view.
  async function createAndNavigate(
    selectedModelId?: string | null,
    agentId?: string | null,
    effort?: import("./lib/protocol/Effort").Effort | null,
  ): Promise<ConversationCreation> {
    const generation = ++scopeGeneration;
    try {
      actionError = null;
      keepSurfaceForConversation();
      // The scope in view, or none: a conversation started without a topic
      // runs in the general scope.
      const topicId = topicStore.currentTopic?.id ?? null;
      await conversationStore.createConversation(
        topicId,
        selectedModelId,
        agentId,
        effort,
        () => generation === scopeGeneration,
      );
      if (generation !== scopeGeneration) return { status: "superseded" };
      const id = conversationStore.activeConversation?.id;
      if (!id) return { status: "failed" };
      pendingStart = null;
      connectionStore.connectTo(id);
      router.navigate(conversationPath(id));
      return { status: "created", id };
    } catch (err) {
      if (generation !== scopeGeneration) return { status: "superseded" };
      actionError = describeActionError("Could not create conversation", err);
      return { status: "failed" };
    }
  }

  // Bumped whenever the scope in view changes, so an in-flight creation can
  // tell it has been overtaken.
  let scopeGeneration = 0;

  function startNewConversation(): void {
    void startSession({ topicId: topicStore.currentTopic?.id ?? null, agentId: null }, activeSurface);
  }

  async function deleteAndNavigate(id: string): Promise<void> {
    actionError = null;
    try {
      await conversationStore.deleteConversation(id);
    } catch (error) {
      actionError = describeActionError("Could not delete conversation", error);
      return;
    }
    if (currentRoute.conversationId !== id) return;

    connectionStore.deselect?.();
    const next = conversationStore.conversations[0];
    await router.navigate(next ? conversationPath(next.id) : "/", { replace: true });
  }

  // Child components use the same navigation path as conversation links.
  const routerAwareStore: ConversationStore = {
    get conversations() {
      return conversationStore.conversations;
    },
    get activeConversation() {
      return conversationStore.activeConversation;
    },
    get isLoading() {
      return conversationStore.isLoading;
    },
    get historyRecoveryIncomplete() {
      return conversationStore.historyRecoveryIncomplete;
    },
    get activeThreadId() {
      return conversationStore.activeThreadId;
    },
    get branches() {
      return conversationStore.branches;
    },
    loadConversations: (topicId) =>
      conversationStore.loadConversations(topicId),
    refreshConversations: () => conversationStore.refreshConversations!(),
    selectConversation: (id) => router.navigate(conversationPath(id), { keepPreviousOnMissing: true }),
    // The proxy captures topicId from topicStore at call time so child
    // components don't need to know about topics.
    createConversation: async (_topicId, selectedModelId, agentId, effort) => {
      await createAndNavigate(selectedModelId, agentId, effort);
    },
    deleteConversation: deleteAndNavigate,
    clearActiveConversation: () => conversationStore.clearActiveConversation(),
    appendOptimisticUserMessage: (msg) =>
      conversationStore.appendOptimisticUserMessage(msg),
    appendAssistantMessage: (msg, conversationId) =>
      conversationStore.appendAssistantMessage(msg, conversationId),
    appendRecordedMessage: (msg, conversationId) =>
      conversationStore.appendRecordedMessage(msg, conversationId),
    appendQueuedMessage: (queued, conversationId) =>
      conversationStore.appendQueuedMessage(queued, conversationId),
    clearQueuedMessages: (conversationId, queuedIds) =>
      conversationStore.clearQueuedMessages(conversationId, queuedIds),
    refreshActiveConversation: (shouldInstall) =>
      conversationStore.refreshActiveConversation(shouldInstall),
    async selectThread(threadId) {
      const id = conversationStore.activeConversation?.id;
      const previous = conversationStore.activeThreadId ?? null;
      if (id && threadId === previous) {
        const recovery = recoveringTurn(id);
        if (recovery && conversationStore.branchIdFor(id, recovery.threadId) === threadId) {
          await refreshRecoveringTurn(id, recovery);
          return;
        }
      }
      await conversationStore.selectThread!(threadId);
    },
    branchFrom: (messageId, before, signal) => conversationStore.branchFrom!(messageId, before, signal),
    openBranch: (conversationId, branch) => conversationStore.openBranch!(conversationId, branch),
    abandonActiveBranch: () => conversationStore.abandonActiveBranch!(),
  };

  // The streaming store handed to the layout: identical to the base store,
  // except that sending with no conversation in scope creates one in the
  // current topic first (connect, then dispatch — the WebSocket client queues
  // the frame during the handshake). The composer that renders in an empty
  // topic therefore just works instead of dropping the message.
  const composerStreamingStore = withConversationAutoCreate(streamingStore, {
    activeConversationId: () => conversationStore.activeConversation?.id ?? null,
    createConversation: createAndNavigate,
  });

  // ---------------------------------------------------------------------------
  // Router
  // ---------------------------------------------------------------------------
  // Links, session selectors and browser history share the same loading path.

  function handleRouteChange(route: Route, threadReplaced: boolean): void {
    const leavingSurface = currentRoute.surfaceId !== null &&
      currentRoute.conversationId === route.conversationId;
    currentRoute = route;
    notFound = route.notFound;
    // A URL that names a surface means the work surface: the pane opens the
    // surface once the session is in view. A switch of thread keeps the pane
    // the person was in, whatever the address names.
    if (!threadReplaced && route.conversationId && route.conversationId === conversationStore.activeConversation?.id) {
      if (route.surfaceId) activeSurface = "surfaces";
      else if (leavingSurface) activeSurface = "conversation";
      else keepSurfaceForConversation();
    }
    // A conversation the URL named is gone. Someone who was working in a
    // scope stays there with the composer ready, so the next message starts
    // afresh where they were; with no scope in view, the front door serves.
    if (route.notFound && scopeLoadedFor !== undefined && !pendingStart) {
      pendingStart = { topicId: scopeLoadedFor, agentId: null };
    }
  }

  const router = createRouter({
    conversationStore: {
      get activeConversationId() {
        return conversationStore.activeConversation?.id ?? null;
      },
      get activeThreadId() {
        return conversationStore.activeThreadId ?? null;
      },
      checkConversationExists: async (id) => {
        await getConversation(id);
      },
      clearActiveConversation: () => {
        scopeGeneration += 1;
        connectionStore.deselect?.();
        conversationStore.clearActiveConversation();
        pendingStart = null;
      },
      selectConversation: openConversation,
    },
    onRouteChange: handleRouteChange,
    onNavigationError: (error) => {
      actionError = describeActionError("Could not open conversation", error);
    },
  });

  // ---------------------------------------------------------------------------
  // UI state
  // ---------------------------------------------------------------------------

  let isInitialising = $state(true);
  let loadError = $state<string | null>(null);
  let actionError = $state<string | null>(null);

  function describeActionError(action: string, error: unknown): string {
    const detail = error instanceof ApiError && error.code
      ? `${error.code}: ${error.message}`
      : error instanceof Error ? error.message : String(error);
    return `${action}: ${detail}`;
  }
  // Set to true when the router detects that the URL contained a stale ID.
  let notFound = $state(false);
  let activeSurface = $state<Surface>("conversation");
  let currentRoute = $state<Route>(router.currentRoute);
  let globalModelOptions = $state<string[]>([]);
  // The name each offered model's listing gives it, by catalogue key.
  let modelNames = $state<Record<string, string>>({});
  let switchedOffModels = $state<string[]>([]);
  let modelCatalogueReady = $state(false);
  let globalDefaultModelId = $state<string | null>(null);
  const topicConfigurationError = $derived(topicStore.currentTopic?.configuration_error ?? null);
  const defaultModelId = $derived(topicStore.currentTopic
    ? topicStore.currentTopic.effective_default_model ?? null : globalDefaultModelId);
  const modelOptions = $derived(topicStore.currentTopic && !defaultModelId ? []
    : defaultModelId && !globalModelOptions.includes(defaultModelId)
      ? [...globalModelOptions, defaultModelId] : globalModelOptions);
  // The definitions offered by the scope in view: the composer's agent list.
  let agentDefinitions = $state<EffectiveAgentDefinitionResponse[]>([]);
  // The definitions offered by the scope chosen on the front door's start
  // control, which may differ from the scope in view.
  let startAgentDefinitions = $state<EffectiveAgentDefinitionResponse[]>([]);
  // A session about to start: the scope and agent chosen on the front door.
  // The composer is open; the first message creates the conversation.
  let pendingStart = $state<{ topicId: string | null; agentId: string | null } | null>(null);
  const desktopRuntime = getDesktopRuntime();

  let catalogueRequest = 0;
  async function refreshModelCatalogue(): Promise<void> {
    const request = ++catalogueRequest;
    const settings = await fetchSettings();
    if (request !== catalogueRequest) return;
    // The settings catalogue marks the keys switched off globally.
    globalModelOptions = Object.keys(settings.models).filter((id) => settings.models[id].offered !== false);
    switchedOffModels = Object.keys(settings.models).filter((id) => settings.models[id].offered === false);
    modelNames = Object.fromEntries(globalModelOptions.flatMap((id) => {
      const name = settings.models[id].listed?.name;
      return name ? [[id, name]] : [];
    }));
    globalDefaultModelId = settings.default_model;
    modelCatalogueReady = true;
  }

  let settingsRevision = $state(0);

  async function refreshModelCatalogueAfterSave(): Promise<void> {
    await Promise.all([
      refreshModelCatalogue().catch((error) => {
        console.error("Failed to refresh model settings after saving:", error);
      }),
      topicStore.loadTopics().catch((error) => {
        console.error("Failed to refresh topics after saving:", error);
      }),
      refreshScopeModels(),
    ]);
  }

  // ---------------------------------------------------------------------------
  // Theme — light (riso) / dark (cyanotype) / system
  // ---------------------------------------------------------------------------
  // The chosen mode is what the user picked in the toggle; the resolved theme
  // is what's actually painted (system mode resolves through the OS preference).

  // Type lives in a shared module so child components type their props the
  // same way without round-tripping through a Svelte instance script.
  type ThemeMode = import("./lib/theme").ThemeMode;
  const initialDisplayPreferences = readDisplayPreferences();
  let displayPreferences = $state<DisplayPreferences>(initialDisplayPreferences);
  let themeMode = $state<ThemeMode>(initialDisplayPreferences.theme);

  function resolveTheme(mode: ThemeMode): "theme-riso" | "theme-cyanotype" {
    if (mode === "light") return "theme-riso";
    if (mode === "dark") return "theme-cyanotype";
    // System: follow the OS preference. matchMedia is unavailable in some
    // headless test environments, so fall back to light.
    if (typeof window === "undefined" || !window.matchMedia) return "theme-riso";
    return window.matchMedia("(prefers-color-scheme: dark)").matches
      ? "theme-cyanotype"
      : "theme-riso";
  }

  function applyTheme(mode: ThemeMode): void {
    const next = resolveTheme(mode);
    document.body.classList.remove("theme-riso", "theme-cyanotype");
    document.body.classList.add(next);
  }

  function applyDisplayPreferences(preferences: DisplayPreferences): void {
    document.body.classList.remove(
      "display-density-compact",
      "display-density-comfortable",
      "print-marks-full",
      "print-marks-minimal",
      "print-marks-off",
    );
    document.body.classList.add(`display-density-${preferences.density}`);
    document.body.classList.add(`print-marks-${preferences.print_marks}`);
    applyTheme(preferences.theme);
  }

  function setThemeMode(mode: ThemeMode): void {
    displayPreferences = { ...displayPreferences, theme: mode };
    themeMode = mode;
    writeDisplayPreferences(displayPreferences);
    applyDisplayPreferences(displayPreferences);
  }

  onMount(() => {
    applyDisplayPreferences(displayPreferences);

    const onChange = () => {
      if (displayPreferences.theme === "system") applyTheme("system");
    };
    const onPreferencesChange = (event: Event) => {
      const next = (event as CustomEvent<DisplayPreferences>).detail;
      displayPreferences = next;
      themeMode = next.theme;
      applyDisplayPreferences(next);
    };

    // Re-resolve when the OS theme changes, but only while in "system" mode —
    // an explicit light/dark choice should stick regardless of OS toggle.
    const media =
      typeof window !== "undefined" && window.matchMedia
        ? window.matchMedia("(prefers-color-scheme: dark)")
        : null;
    media?.addEventListener("change", onChange);
    window.addEventListener(DISPLAY_PREFERENCES_CHANGED, onPreferencesChange);
    return () => {
      media?.removeEventListener("change", onChange);
      window.removeEventListener(DISPLAY_PREFERENCES_CHANGED, onPreferencesChange);
    };
  });

  // The scoped list feeds the sidebar and the switcher on both surfaces.
  onMount(() => watchSessionList(() => conversationStore.refreshConversations!()));

  // A conversation open in this tab while another tab holds its socket follows
  // the gateway's session signal, so a turn stopped or settled elsewhere — or
  // by this tab's own Stop — shows here too.
  onMount(() =>
    watchOpenConversation({
      openConversationId: () => conversationStore.activeConversation?.id ?? null,
      holdsSocket: () => {
        const id = conversationStore.activeConversation?.id;
        return connectionStore.status === "connected" && !conversationStore.historyRecoveryIncomplete &&
          (id === undefined || recoveringTurn(id) === undefined);
      },
      refresh: refreshObservedConversation,
    }),
  );

  // Passed to ConnectionIndicator so the user can trigger a manual reconnect.
  function handleRetry(): void {
    const id = conversationStore.activeConversation?.id;
    if (id) connectionStore.connectTo(id);
  }

  function handleSelectSurface(next: Surface): void {
    const previous = activeSurface;
    activeSurface = next;

    // The surfaces surface keeps the conversation socket: the conversation is
    // the control channel beside the work surface rather than a place to
    // navigate away to. Surface liveness does not depend on it — the surfaces
    // store listens on its own channel.
    if (next === "operator") return;

    // Conversations and Surfaces share the same ambient channel. Moving between
    // them must retain its socket and in-memory history; only returning from
    // Operator needs to establish the connection again.
    if (previous === "operator") {
      const id = conversationStore.activeConversation?.id;
      if (id) connectionStore.connectTo(id);
    }
  }

  function navigate(path: string): void {
    router.navigate(path);
  }

  // ---------------------------------------------------------------------------
  // Startup
  // ---------------------------------------------------------------------------

  // Starts a session from the front door: the chosen scope comes into view
  // with the composer open, and the first message creates the conversation
  // there. Nothing is created until then, so an abandoned start leaves no
  // empty session behind.
  async function startSession(
    choice: { topicId: string | null; agentId: string | null },
    surface: Surface = "conversation",
  ): Promise<void> {
    try {
      scopeGeneration += 1;
      connectionStore.deselect?.();
      conversationStore.clearActiveConversation();
      activeSurface = surface;
      router.navigate("/");
      const knownDefinitions = startScope === choice.topicId ? startAgentDefinitions : undefined;
      const loading = bringScopeIntoView(choice.topicId, knownDefinitions);
      pendingStart = choice;
      await loading;
    } catch (err) {
      console.error("Failed to start a session:", err);
    }
  }

  // The front door's start control changed its scope: offer that scope's
  // agents. The request is checked when it settles so a slow answer for an
  // earlier choice never replaces a later one.
  let startScopeGeneration = 0;
  let startScope: string | null | undefined;
  async function loadStartAgentDefinitions(topicId: string | null): Promise<void> {
    if (startScope !== topicId) startAgentDefinitions = [];
    startScope = topicId;
    const generation = ++startScopeGeneration;
    try {
      const definitions = await listEffectiveAgentDefinitions(topicId);
      if (generation === startScopeGeneration) startAgentDefinitions = definitions;
    } catch (error) {
      if (generation === startScopeGeneration) startAgentDefinitions = [];
      console.error("Failed to load agent definitions:", error);
    }
  }

  onMount(() => {
    const channel = openSharedWorkSurfaceChannel();
    function refreshStartPicker(): void {
      if (startScope !== undefined) void loadStartAgentDefinitions(startScope);
    }
    function refreshUnseenRecovery(id: string): void {
      const active = conversationStore.activeConversation;
      const recovery = recoveringTurn(id);
      if (!recovery) return;
      // Stop can be acknowledged over HTTP even if its socket ending never
      // reaches this view. The session signal follows the recorded ending.
      if (!recovery.stopping && active?.id === id &&
          conversationStore.branchIdFor(id, recovery.threadId) === (conversationStore.activeThreadId ?? null)) return;
      void refreshRecoveringTurn(id, recovery);
    }
    function refreshUnseenRecoveries(): void {
      for (const id of recoveringTurns.keys()) refreshUnseenRecovery(id);
    }
    channel.onSignal((event) => {
      if (event.type === "agent_definitions_changed") void refreshScopeModels();
      if (event.type === "agent_definitions_changed" || event.type === "lagged") refreshStartPicker();
      if (event.type === "settings_changed" || event.type === "lagged") {
        settingsRevision++;
        void refreshModelCatalogueAfterSave();
      }
      if (event.type === "session_updated") refreshUnseenRecovery(event.session_id);
      if (event.type === "lagged") refreshUnseenRecoveries();
    });
    channel.onReconnect(() => {
      settingsRevision++;
      void refreshModelCatalogueAfterSave();
      refreshStartPicker();
      refreshUnseenRecoveries();
    });
    return () => channel.close();
  });

  async function createTopic(name: string): Promise<void> {
    await topicStore.createTopic(name);
    // Creating a topic is not opening it: the front door stays as it was,
    // with the new topic offered in its selector.
    topicStore.closeTopic();
  }

  // Back to the front door: no session in view, so the recent-sessions list
  // owns the body again. The scope in view is left as it is — it is context
  // for the next start, not a place the user was standing.
  function showRecentSessions(): void {
    scopeGeneration += 1;
    connectionStore.disconnect();
    conversationStore.clearActiveConversation();
    pendingStart = null;
    router.navigate("/");
  }

  onMount(async () => {
    try {
      // 1. Load the topic list. No topic is restored as "open": the front
      //    door is the recent-sessions list, and a session brings its own
      //    scope into view when it is selected.
      await topicStore.loadTopics();
      topicStore.closeTopic();

      // 2. Fetch global model settings. Scoped data (conversations, agent
      //    definitions) loads when a session comes into view.
      try {
        await refreshModelCatalogue();
      } catch (error) {
        console.error("Failed to load model settings:", error);
      }

      // 3. Open the session and its scope when the URL names one.
      await router.init();
    } catch (error) {
      if (!(error instanceof ApiError && error.status === 401)) {
        loadError = "Could not reach the gateway. Is the server running?";
      }
    } finally {
      isInitialising = false;
    }
  });
</script>

<PairingDialog />

{#if $pairingRequired}
  <!-- Pairing reloads the page after the gateway admits the device. -->
{:else if isInitialising}
  <!--
    Loading splash — a low-fidelity skeleton of the window grid rather than a
    bare "Loading…" fragment. The shell is strongly branded, so a content-free
    text splash read as a broken render; this paints the layout first and lets
    content fill it. UI audit f-13.
  -->
  <div class="splash" role="status" aria-label="Loading Swage">
    <div class="splash-frame">
      <div class="splash-nav">
        <div class="sk sk-line sk-line-lg"></div>
        <div class="sk sk-line"></div>
        <div class="sk sk-line"></div>
        <div class="sk sk-line sk-line-sm"></div>
      </div>
      <div class="splash-body">
        <div class="sk sk-line sk-line-lg"></div>
        <div class="sk sk-line"></div>
        <div class="sk sk-line"></div>
        <div class="sk sk-line sk-line-sm"></div>
        <p class="splash-mark">Swage</p>
      </div>
    </div>
  </div>
{:else if loadError}
  <!-- Gateway unreachable at startup — give the user something to act on. -->
  <div class="error-screen" role="alert">
    <p class="error-heading">Could not connect to the gateway</p>
    <p class="error-detail">{loadError}</p>
    <button onclick={() => window.location.reload()}>Retry</button>
  </div>
{:else}
  <AppLayout
    conversationStore={routerAwareStore}
    {connectionStore}
    streamingStore={composerStreamingStore}
    {topicStore}
    {pendingStart}
    onStartSession={(choice) => void startSession(choice)}
    onCreateTopic={createTopic}
    {startAgentDefinitions}
    onStartScopeChange={(topicId) => void loadStartAgentDefinitions(topicId)}
    onOpenSessions={showRecentSessions}
    onRetry={handleRetry}
    {activeSurface}
    {surfacesStore}
    onSelectSurface={handleSelectSurface}
    {desktopRuntime}
    {themeMode}
    {displayPreferences}
    onSelectTheme={setThemeMode}
    {modelOptions}
    {modelNames}
    {switchedOffModels}
    {modelCatalogueReady}
    {topicConfigurationError}
    {scopedCatalogueError}
    onRefreshModels={refreshScopeModels}
    {defaultModelId}
    {agentDefinitions}
    onNewConversation={startNewConversation}
    route={currentRoute}
    onNavigate={navigate}
    {settingsRevision}
    onSettingsSaved={refreshModelCatalogueAfterSave}
    />

  {#if actionError}
    <div class="not-found-notice" role="alert">
      {actionError}
      <button class="dismiss" aria-label="Dismiss error" onclick={() => (actionError = null)}>✕</button>
    </div>
  {/if}

  {#if notFound}
    <!--
      The URL referenced a conversation that no longer exists.
      The router has already redirected to "/" — this notice explains why.
      Rendered on top of the layout so the conversation list remains accessible.
    -->
    <div class="not-found-notice" role="alert">
      Conversation not found — it may have been deleted.
      <button class="dismiss" onclick={() => (notFound = false)}>✕</button>
    </div>
  {/if}
{/if}

<style>
  /* ---- Loading splash ------------------------------------------------------- */

  .splash {
    width: 100%;
    height: 100%;
    display: flex;
    align-items: center;
    justify-content: center;
    background: var(--paper);
    color: var(--ink);
    padding: 24px;
  }

  /* Skeleton of the window grid: a nav column and a body column, each carrying
     placeholder blocks where content will sit. */
  .splash-frame {
    width: 100%;
    max-width: 1100px;
    height: 100%;
    max-height: 640px;
    border: var(--border-strong);
    background: var(--paper);
    display: grid;
    grid-template-columns: clamp(220px, 18vw, 280px) 1fr;
    overflow: hidden;
  }

  .splash-nav,
  .splash-body {
    display: flex;
    flex-direction: column;
    gap: 12px;
    padding: 16px;
  }

  .splash-nav {
    background: var(--paper-deep);
    border-right: var(--border-strong);
  }

  .splash-body {
    position: relative;
    justify-content: center;
  }

  .splash-mark {
    position: absolute;
    top: 50%;
    left: 50%;
    transform: translate(-50%, -50%);
    font-family: var(--font-display);
    font-size: var(--font-display-1);
    letter-spacing: 0.06em;
    text-transform: uppercase;
    color: var(--ink-soft);
    opacity: 0.35;
    margin: 0;
  }

  .sk {
    height: 12px;
    background: var(--rule-faint);
    border-left: 3px solid var(--rule-soft);
    opacity: 0.7;
    animation: sk-pulse 1.4s ease-in-out infinite;
  }

  .sk-line { width: 100%; }
  .sk-line-lg { width: 60%; height: 18px; }
  .sk-line-sm { width: 35%; }

  @keyframes sk-pulse {
    0%, 100% { opacity: 0.55; }
    50% { opacity: 0.85; }
  }

  @media (prefers-reduced-motion: reduce) {
    .sk { animation: none; }
  }

  /* ---- Error screen --------------------------------------------------------- */
  /*
    Riso treatment: paper background, navy display heading, mono detail line,
    flat ink-bordered Retry button.
  */

  .error-screen {
    width: 100%;
    height: 100%;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 12px;
    padding: 32px;
    background: var(--paper);
    color: var(--ink);
  }

  .error-heading {
    font-family: var(--font-display);
    font-weight: 400;
    font-size: 32px;
    line-height: 1;
    letter-spacing: 0.04em;
    text-transform: uppercase;
    color: var(--ink);
    margin: 0;
  }

  .error-detail {
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: 11px;
    letter-spacing: 0.12em;
    text-transform: uppercase;
    color: var(--ink-soft);
    margin: 0;
  }

  .error-screen button {
    margin-top: 8px;
    padding: 8px 18px;
    border: 1px solid var(--ink);
    background: var(--paper);
    color: var(--ink);
    font-family: var(--font-display);
    font-size: 16px;
    line-height: 1;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    cursor: pointer;
  }

  .error-screen button:hover {
    background: var(--ink);
    color: var(--paper);
  }

  /* ---- Not-found notice ----------------------------------------------------- */
  /* Fluoro-orange bar pinned to the bottom — keys with the alert banner. */

  .not-found-notice {
    position: fixed;
    bottom: 16px;
    left: 50%;
    transform: translateX(-50%);
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 10px 16px;
    background: var(--accent);
    color: var(--paper);
    border: 2px solid var(--ink);
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: 11px;
    line-height: 1;
    letter-spacing: 0.16em;
    text-transform: uppercase;
    z-index: 100;
  }

  .dismiss {
    background: none;
    border: none;
    cursor: pointer;
    color: var(--paper);
    font-family: var(--font-mono);
    font-size: 14px;
    line-height: 1;
    padding: 0;
  }

  .dismiss:hover {
    opacity: 0.7;
  }
</style>
