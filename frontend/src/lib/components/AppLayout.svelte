<!--
  The application shell.

  A rail of places runs down the left edge: Sessions, Activity, Schedules and
  Settings. Sessions is where work happens: every session is listed in an
  index beside the one in view, and a session's surfaces open in a pane
  beside its conversation, so neither is a place to navigate to. Activity and
  Schedules span every session. Settings has its own index of pages.

  A session's topic (or the general scope) is context it carries, shown with
  the session and linked to that topic's settings; it is never a gate the
  person passes through to reach their work.
-->
<script lang="ts">
  import { fieldClearing } from "../motion/hatching-field";
  import { untrack } from "svelte";
  import ConversationChannel from "./ConversationChannel.svelte";
  import HostSandboxNotice from "./HostSandboxNotice.svelte";
  import Icon, { type IconName } from "./Icon.svelte";
  import ActivityPage from "./ActivityPage.svelte";
  import BrowserPages from "./BrowserPages.svelte";
  import PersonBrowserPage from "./PersonBrowserPage.svelte";
  import SessionIndex from "./SessionIndex.svelte";
  import SettingsIndex from "./SettingsIndex.svelte";
  import SurfacesPane from "./SurfacesPane.svelte";
  import SurfaceLibrary from "./SurfaceLibrary.svelte";
  import SettingsPage from "./SettingsPage.svelte";
  import SchedulesPage from "./SchedulesPage.svelte";
  import WorkflowRunView from "./WorkflowRunView.svelte";
  import TopicSettingsPage from "./TopicSettingsPage.svelte";
  import WorkflowRunDetail from "./WorkflowRunDetail.svelte";
  import { openSharedWorkSurfaceChannel } from "../api/work-surface";
  import { ApiError } from "../api/error";
  import { fetchWorkflowRun } from "../api/workflow-runs";
  import { conversationPath, libraryPath, shownThreadPath } from "../router";
  import type { DisplayPreferences } from "../display-preferences";
  import type { EffortChoices } from "../protocol/EffortChoices";
  import type { BusySend } from "../protocol/BusySend";
  import type { Route } from "../router";
  import type { DesktopRuntimeInfo } from "../runtime";
  import type { ConnectionStore } from "../stores/connection";
  import type { ConversationStore } from "../stores/conversations";
  import type { TopicStore } from "../stores/topics";
  import type { StreamingStore } from "../stores/streaming";
  import type { SurfacesStore } from "../stores/surfaces";
  import type { EffectiveAgentDefinitionResponse } from "../protocol/EffectiveAgentDefinitionResponse";
  import type { WorkflowRunDetailResponse } from "../protocol/WorkflowRunDetailResponse";
  import type { ChosenPermissions } from "../types";

  type PlaceId = "sessions" | "activity" | "schedules" | "settings";

  interface Props {
    conversationStore: ConversationStore;
    connectionStore: ConnectionStore;
    streamingStore: StreamingStore;
    topicStore?: TopicStore;
    // A session is about to start in this scope: the composer is open and
    // the first message creates it. Null when no start is pending.
    pendingStart?: { topicId: string | null; agentId: string | null } | null;
    /** How the person chose the pending session will run, where they have. */
    draftPermissions?: ChosenPermissions | null;
    onChooseDraftPermissions?: (chosen: ChosenPermissions) => void;
    onStartSession?: (choice: { topicId: string | null; agentId: string | null; permissions?: ChosenPermissions }) => void;
    // Creates a topic and returns its id.
    onCreateTopic?: (name: string) => Promise<string>;
    // Deletes a topic, and tells the person what went with it or was kept.
    onDeleteTopic?: (topicId: string) => Promise<void>;
    onRetry: () => void;
    // Whether the session's surfaces are open beside its conversation.
    surfacesOpen?: boolean;
    onSetSurfacesOpen?: (open: boolean) => void;
    // The gateway has no such session: the library was asked to add a
    // surface to one this page had not yet heard was deleted.
    onSessionGone?: (sessionId: string) => void;
    surfacesStore?: SurfacesStore;
    desktopRuntime?: DesktopRuntimeInfo | null;
    displayPreferences?: DisplayPreferences;
    modelOptions?: string[];
    /** The name each model's listing gives it, by catalogue key. */
    modelNames?: Record<string, string>;
    /** What each model offers someone choosing its effort, by catalogue key, from the settings catalogue the model list falls back to. */
    modelEffortChoices?: Record<string, EffortChoices>;
    busySend?: BusySend;
    /** Catalogue keys switched off in Settings. */
    switchedOffModels?: string[];
    modelCatalogueReady?: boolean;
    topicConfigurationError?: string | null;
    scopedCatalogueError?: string | null;
    onRefreshModels?: () => Promise<void>;
    defaultModelId?: string | null;
    route?: Route;
    onNavigate?: (path: string, options?: { replace?: boolean }) => void;
    settingsRevision?: number;
    onSettingsSaved?: () => void | Promise<void>;
    agentDefinitions?: EffectiveAgentDefinitionResponse[];
    onNewConversation?: () => void;
  }

  let {
    conversationStore,
    connectionStore,
    streamingStore,
    topicStore,
    pendingStart = null,
    draftPermissions = null,
    onChooseDraftPermissions,
    onStartSession,
    onCreateTopic,
    onDeleteTopic,
    onRetry,
    surfacesOpen = false,
    onSetSurfacesOpen,
    onSessionGone,
    surfacesStore,
    desktopRuntime,
    displayPreferences,
    modelOptions = [],
    modelNames = {},
    modelEffortChoices = {},
    busySend,
    switchedOffModels = [],
    modelCatalogueReady = false,
    topicConfigurationError = null,
    scopedCatalogueError = null,
    onRefreshModels,
    defaultModelId = null,
    route,
    onNavigate,
    settingsRevision,
    onSettingsSaved,
    agentDefinitions = [],
    onNewConversation,
  }: Props = $props();

  const PLACES: readonly { id: Exclude<PlaceId, "settings">; label: string; icon: IconName }[] = [
    { id: "sessions", label: "Sessions", icon: "sessions" },
    { id: "activity", label: "Activity", icon: "activity" },
    { id: "schedules", label: "Schedules", icon: "schedules" },
  ];

  const currentTopic = $derived(topicStore?.currentTopic ?? null);
  const topics = $derived(topicStore?.topics ?? []);
  const general = $derived(topicStore?.general ?? null);
  const generalName = $derived(general?.name ?? "General");
  const allTopics = $derived(general ? [general, ...topics] : topics);
  const activeConversation = $derived(conversationStore.activeConversation);

  // The agent the composer starts the next session under. Seeded from the
  // pending start, and reset when the scope changes so an agent from another
  // scope never lingers.
  let selectedAgentId = $state(untrack(() => pendingStart?.agentId ?? ""));
  let selectedAgentTopicId = $state<string | null | undefined>(undefined);
  $effect(() => {
    const currentTopicId = currentTopic?.id ?? null;
    if (selectedAgentTopicId === undefined) {
      selectedAgentTopicId = currentTopicId;
    } else if (currentTopicId !== selectedAgentTopicId) {
      selectedAgentId = "";
      selectedAgentTopicId = currentTopicId;
    } else if (
      selectedAgentId &&
      !agentDefinitions.some((definition) => definition.id === selectedAgentId)
    ) {
      selectedAgentId = "";
    }
  });
  // A new pending start (not the one seeded above) brings its own agent
  // choice; the person's later change in the composer is left alone.
  let seededStart = untrack(() => pendingStart);
  $effect(() => {
    if (pendingStart === seededStart) return;
    seededStart = pendingStart;
    if (pendingStart) selectedAgentId = pendingStart.agentId ?? "";
  });

  const workflowRunId = $derived(route?.workflowRunId ?? null);
  let workflowRunDetail = $state<WorkflowRunDetailResponse | null>(null);
  let workflowRunLoadState = $state<"loading" | "loaded" | "absent" | "error">(
    "loading",
  );
  let workflowRunError = $state("");
  // Reads the run in view again, for a page that cannot wait to be told of a change.
  let rereadWorkflowRun: (() => void) | undefined;
  $effect(() => {
    const requestedRunId = workflowRunId;
    workflowRunDetail = null;
    workflowRunError = "";
    if (!requestedRunId) return;
    workflowRunLoadState = "loading";
    let disposed = false;
    let reading = false;
    let changedDuringRead = false;
    let retryTimer: ReturnType<typeof setTimeout> | undefined;
    let retryDelay = 1000;
    async function refresh(runId: string) {
      if (disposed || runId !== workflowRunId) return;
      if (reading) {
        changedDuringRead = true;
        return;
      }
      clearTimeout(retryTimer);
      reading = true;
      try {
        const loaded = await fetchWorkflowRun(runId);
        if (disposed || runId !== workflowRunId) return;
        retryDelay = 1000;
        workflowRunDetail = loaded;
        workflowRunLoadState = loaded === null ? "absent" : "loaded";
        workflowRunError = "";
      } catch (error: unknown) {
        if (disposed || runId !== workflowRunId) return;
        workflowRunError = error instanceof Error ? error.message : String(error);
        workflowRunLoadState = "error";
        if (!(error instanceof ApiError) || error.status >= 500 || error.status === 429) {
          retryTimer = setTimeout(() => { void refresh(runId); }, retryDelay);
          retryDelay = Math.min(retryDelay * 2, 30_000);
        }
      } finally {
        reading = false;
        if (changedDuringRead) {
          changedDuringRead = false;
          void refresh(runId);
        }
      }
    }
    const channel = openSharedWorkSurfaceChannel();
    const refreshRun = () => { void refresh(requestedRunId); };
    rereadWorkflowRun = refreshRun;
    channel.onSignal((event) => {
      if (event.type === "lagged" || (event.type === "workflow_run_updated" && event.run_id === requestedRunId)) {
        refreshRun();
      }
    });
    channel.onReconnect(refreshRun);
    refreshRun();
    return () => {
      disposed = true;
      rereadWorkflowRun = undefined;
      clearTimeout(retryTimer);
      channel.close();
    };
  });

  const browser = $derived(route?.browser ?? null);
  const picturesWithheldFor = $state<Partial<Record<string, string>>>({});
  function clearPictureNotice(id: string): void {
    delete picturesWithheldFor[id];
  }

  function openedPage(sessionId: string | null, pageId: string): void {
    // A page closed elsewhere may already be missing from the open list.
    const session = sessionId ?? Object.keys(picturesWithheldFor).find((id) => picturesWithheldFor[id] === pageId);
    if (session) clearPictureNotice(session);
  }

  // The browser can lead to a different session's page. Wait until the
  // page identifies its session before retiring that hand-back notice.
  let previousSession: string | null = null;
  $effect(() => {
    const session = route?.conversationId ?? null;
    if (!browser && previousSession && previousSession !== session) clearPictureNotice(previousSession);
    previousSession = session;
  });
  const settingsTab = $derived(route?.settingsTab ?? null);
  const settingsTopicSlug = $derived(route?.settingsTopicSlug ?? null);
  const settingsTopicTab = $derived(route?.settingsTopicTab ?? null);
  const settingsMode = $derived(settingsTab !== null || settingsTopicSlug !== null);
  let retainSettingsDraft = $state(false);
  const libraryMode = $derived(route?.library ?? false);
  const settingsTopic = $derived(
    settingsTopicSlug
      ? allTopics.find((topic) => topic.slug === settingsTopicSlug) ?? null
      : null,
  );
  const place = $derived<PlaceId>(settingsMode ? "settings" : route?.place ?? "sessions");

  // The surface the URL names, if any: the pane opens it and keeps the
  // address in step when the person opens another.
  const routedSurfaceId = $derived(route?.surfaceId ?? null);
  const openingConversation = $derived(
    Boolean(route?.conversationId && route.conversationId !== activeConversation?.id),
  );
  // Cards name surfaces even before the pane and its library are opened.
  const sessionInView = $derived(place === "sessions" && !workflowRunId && !browser && !libraryMode && !openingConversation
    ? activeConversation?.id : undefined);
  const showSurfaces = $derived(Boolean(sessionInView) && surfacesOpen);
  $effect(() => {
    if (sessionInView && surfacesStore && !showSurfaces) {
      // Cards keep their tool headline until the list is read. The store
      // reads it again after a failed read and when its signals come back.
      void surfacesStore.loadSurfaces(sessionInView, { titlesOnly: true });
    }
  });

  // On a narrow window the index is a drawer over the page.
  let indexOpen = $state(false);
  $effect(() => {
    // Arriving anywhere closes the drawer: the person chose where to go.
    void route?.path;
    indexOpen = false;
  });

  /** The address of the session in view, or of a new one. */
  function sessionPath(surfaceId: string | null = null): string {
    return activeConversation
      ? shownThreadPath(route, activeConversation.id, conversationStore.activeThreadId ?? null, surfaceId)
      : "/";
  }

  function goToPlace(next: PlaceId): void {
    if (next === "settings") onNavigate?.("/settings/providers");
    // From the library the way to the sessions is the way back from it: to
    // the session it was opened from, which on a page reloaded there is
    // open nowhere and named by the address alone.
    else if (next === "sessions") onNavigate?.(libraryMode ? libraryReturnPath() : sessionPath());
    else onNavigate?.(`/${next}`);
  }

  function openSurfaceRoute(surfaceId: string | null): void {
    if (activeConversation) onNavigate?.(sessionPath(surfaceId));
  }

  // The session the library was opened from: the one open on this page, or,
  // on a page reloaded at the library with none open, the one its address
  // names.
  const librarySessionId = $derived(activeConversation?.id ?? route?.librarySessionId ?? null);

  // The library acts on the session that is open, and its address says
  // which, so that a reload acts on the same one. An address that names
  // another session, as after the browser's Back from a second one, or
  // names none, is put right where it stands. The id is read apart from the
  // conversation, which is replaced at every message.
  const openSessionId = $derived(activeConversation?.id ?? null);
  $effect(() => {
    if (route?.library && openSessionId && route.librarySessionId !== openSessionId) {
      onNavigate?.(libraryPath(openSessionId), { replace: true });
    }
  });

  /** The way back from the library, optionally to one of the session's surfaces. */
  function libraryReturnPath(surfaceId: string | null = null): string {
    if (activeConversation) return sessionPath(surfaceId);
    return librarySessionId ? conversationPath(librarySessionId, surfaceId) : "/";
  }

  function openTopicSettings(): void {
    const scope = currentTopic ?? general;
    if (scope) onNavigate?.(`/settings/topic/${encodeURIComponent(scope.slug)}/overview`);
  }

  /** Starts a new session in the topic the person chose for it, keeping
   *  how they chose it will run. */
  function chooseDraftTopic(topicId: string | null): void {
    onStartSession?.({ topicId, agentId: null, permissions: draftPermissions ?? undefined });
  }

  async function createTopicForDraft(name: string): Promise<void> {
    if (!onCreateTopic) return;
    chooseDraftTopic(await onCreateTopic(name));
  }

  async function createTopicInSettings(name: string): Promise<void> {
    if (!onCreateTopic) return;
    const id = await onCreateTopic(name);
    const created = (topicStore?.topics ?? []).find((topic) => topic.id === id);
    if (created) onNavigate?.(`/settings/topic/${encodeURIComponent(created.slug)}/overview`);
  }
</script>

<div class="shell" class:has-index={place === "sessions" || place === "settings"} class:has-surfaces={showSurfaces} class:index-open={indexOpen}>
  <a class="skip-link" href="#main">Skip to main content</a>

  <nav class="spine" aria-label="Places">
    <svg class="brand" viewBox="0 0 26 26" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
      <path d="M2 2h7a4 4 0 008 0h7v9l-3.5 2.5L24 16v8H2z" />
      <path class="brand-mark" d="M7 18.5h7" stroke-width="2" />
    </svg>
    <ul class="places">
      {#each PLACES as entry (entry.id)}
        <li>
          <button
            type="button"
            class="place pressable"
            aria-current={place === entry.id ? "page" : undefined}
            onclick={() => goToPlace(entry.id)}
          >
            <Icon name={entry.icon} size={1.0625} />
            <span>{entry.label}</span>
          </button>
        </li>
      {/each}
    </ul>
    <ul class="places foot">
      <li>
        <button
          type="button"
          class="place pressable"
          aria-current={place === "settings" ? "page" : undefined}
          onclick={() => goToPlace("settings")}
        >
          <Icon name="settings" size={1.0625} />
          <span>Settings</span>
        </button>
      </li>
    </ul>
    {#if desktopRuntime}
      <p class="runtime" title={desktopRuntime.managedGateway ? "This app started the gateway and stops it on exit." : "This app is connected to a gateway started elsewhere."}>
        {desktopRuntime.managedGateway ? "Own gateway" : "Remote gateway"}
      </p>
    {/if}
  </nav>

  {#if place === "sessions"}
    <aside class="index">
      <SessionIndex
        topics={allTopics}
        activeSessionId={activeConversation?.id ?? null}
        onNewSession={() => onNewConversation?.()}
        onSelectSession={(id) => void conversationStore.selectConversation(id)}
        onOpenWorkflowRun={(id) => onNavigate?.(`/workflow-runs/${encodeURIComponent(id)}`)}
      />
    </aside>
  {:else if place === "settings"}
    <aside class="index">
      <SettingsIndex
        tab={settingsTab}
        topics={allTopics}
        topicSlug={settingsTopicSlug}
        {onNavigate}
        onCreateTopic={onCreateTopic ? createTopicInSettings : undefined}
      />
    </aside>
  {/if}
  {#if indexOpen}
    <button type="button" class="index-scrim" aria-label="Close list" onclick={() => (indexOpen = false)}></button>
  {/if}

  <div class="page" id="main" tabindex="-1">
    {#if place === "sessions" || place === "settings"}
      <div class="narrow-bar">
        <button type="button" class="btn quiet small" aria-expanded={indexOpen} onclick={() => (indexOpen = !indexOpen)}>
          <Icon name="menu" /><span>{place === "sessions" ? "Session list" : "Settings pages"}</span>
        </button>
      </div>
    {/if}
    <HostSandboxNotice />

    {#if settingsMode || retainSettingsDraft}
      <!-- A settings draft that failed to save outlives the page that held it, so its notice can still be shown. -->
      <div class:settings-body={settingsMode} class:reading-band={settingsMode} use:fieldClearing>
        {#if settingsTab || retainSettingsDraft}
          <SettingsPage
            active={settingsTab !== null}
            bind:retainDraft={retainSettingsDraft}
            tab={settingsTab ?? undefined}
            topicId={currentTopic?.id ?? null}
            {topics}
            {general}
            memoryPage={route?.settingsMemoryPage ?? null}
            provider={route?.settingsProvider ?? null}
            {settingsRevision}
            {onSettingsSaved}
            {onNavigate}
          />
        {/if}
        {#if settingsTopicSlug}
          <!-- The address stays put while deletion removes the topic from the list. -->
          {#key settingsTopicSlug}
            <TopicSettingsPage {settingsRevision} topic={settingsTopic} tab={settingsTopicTab ?? undefined} {modelNames} {generalName} {onNavigate} deleteTopic={onDeleteTopic} onTopicsChanged={() => topicStore?.loadTopics()} />
          {/key}
        {/if}
      </div>
    {/if}

    {#if place === "activity"}
      <main class="scroll-page reading-band" use:fieldClearing><ActivityPage {onNavigate} modelCalls={route?.modelCalls ?? null} /></main>
    {:else if place === "schedules"}
      <main class="scroll-page reading-band" use:fieldClearing><SchedulesPage topicId={currentTopic?.id ?? null} {topics} {generalName} {onNavigate} /></main>
    {:else if place === "sessions"}
      {#if workflowRunId}
        <!-- A run addressed directly by URL owns the page: its account and
             its journal are the complete record of the visit. -->
        <main class="scroll-page reading-band workflow-run" use:fieldClearing>
          <WorkflowRunView
            {onNavigate}
            detail={workflowRunDetail}
            loadState={workflowRunLoadState}
            errorMessage={workflowRunError}
            onUnconfirmedAnswer={() => rereadWorkflowRun?.()}
          />
          <WorkflowRunDetail
            {onNavigate}
            detail={workflowRunDetail}
            loadState={workflowRunLoadState}
            errorMessage={workflowRunError}
          />
        </main>
      {:else if browser}
        <main class="scroll-page reading-band" use:fieldClearing>
          {#if browser.pageId}
            {#key browser.pageId}<PersonBrowserPage pageId={browser.pageId} {onNavigate}
              onPageOpened={openedPage}
              onPicturesWithheld={(id, pageId) => { picturesWithheldFor[id] = pageId; }} />{/key}
          {:else}
            {#key route}
              <BrowserPages sessionId={browser.sessionId} website={browser.website} {onNavigate} />
            {/key}
          {/if}
        </main>
      {:else if libraryMode}
        <!-- The shared library's catalogue: what is saved, described and
             tagged, reached from a session's surfaces. -->
        <main class="scroll-page reading-band" use:fieldClearing>
          {#if surfacesStore}
            <SurfaceLibrary
              store={surfacesStore}
              sessionId={librarySessionId}
              {topics}
              {generalName}
              onClose={() => onNavigate?.(libraryReturnPath())}
              {onSessionGone}
              onSurfaceAdded={(surfaceId) => {
                onSetSurfacesOpen?.(true);
                onNavigate?.(libraryReturnPath(surfaceId));
              }}
            />
          {/if}
        </main>
      {:else if openingConversation}
        <main class="opening"><p role="status">Opening session…</p></main>
      {:else}
        <main class="conversation reading-band" use:fieldClearing>
          {#if sessionInView && picturesWithheldFor[sessionInView]}
            <div class="notice" role="status">
              <span>You handed the page back. To protect what you typed, the agent can read the text but gets no pictures until that page closes. A page opened afresh can be pictured.</span>
              <button type="button" class="btn" onclick={() => sessionInView && clearPictureNotice(sessionInView)}>Dismiss</button>
            </div>
          {/if}
          <ConversationChannel
            {conversationStore}
            {connectionStore}
            {streamingStore}
            {onRetry}
            {displayPreferences}
            {modelOptions}
            {modelNames}
            {modelEffortChoices}
            {busySend}
            {switchedOffModels}
            {modelCatalogueReady}
            {topicConfigurationError}
            {scopedCatalogueError}
            {onRefreshModels}
            {defaultModelId}
            {agentDefinitions}
            bind:selectedAgentId
            {onNavigate}
            {route}
            {topics}
            {currentTopic}
            {general}
            onChooseDraftTopic={chooseDraftTopic}
            {draftPermissions}
            {onChooseDraftPermissions}
            onCreateTopic={onCreateTopic ? createTopicForDraft : undefined}
            onOpenTopicSettings={openTopicSettings}
            {surfacesOpen}
            onSetSurfacesOpen={surfacesStore ? onSetSurfacesOpen : undefined}
            surfaces={surfacesStore?.surfaces ?? []}
          />
        </main>
      {/if}
    {/if}
  </div>

  {#if showSurfaces && surfacesStore && activeConversation}
    <!-- The session's surfaces sit beside its conversation, so working on
         one never leaves the other behind. -->
    <aside class="surfaces" aria-label="Surfaces">
      <SurfacesPane
        store={surfacesStore}
        sessionId={activeConversation.id}
        {routedSurfaceId}
        onOpenSurface={openSurfaceRoute}
        onOpenLibrary={() => onNavigate?.(libraryPath(activeConversation?.id))}
        onClose={() => onSetSurfacesOpen?.(false)}
      />
    </aside>
  {/if}
</div>

<style>
  .shell {
    /* Above the background field, which is drawn behind every pane. */
    position: relative;
    z-index: 1;
    display: grid;
    grid-template-columns: 4rem minmax(0, 1fr);
    grid-template-rows: minmax(0, 1fr);
    height: 100%;
  }

  .shell.has-index {
    grid-template-columns: 4rem 17rem minmax(0, 1fr);
  }

  .shell.has-index.has-surfaces {
    grid-template-columns: 4rem 17rem minmax(22rem, 1fr) minmax(24rem, 42%);
  }

  .skip-link {
    position: absolute;
    left: var(--space-3);
    top: -4rem;
    z-index: 200;
    padding: var(--space-2) var(--space-3);
    border: var(--border-strong);
    border-radius: var(--radius);
    background: var(--surface);
    color: var(--ink);
  }

  .skip-link:focus {
    top: var(--space-3);
  }

  /* ---- The spine: places in the product ------------------------------------- */

  .spine {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: var(--space-4);
    padding: var(--space-3) 0;
    border-right: var(--border);
    /* The spine is labels from top to bottom, so it is solid. */
    background: var(--ground);
    min-height: 0;
  }

  .brand {
    width: 1.625rem;
    height: 1.625rem;
    flex: none;
    color: var(--ink);
  }

  .brand-mark {
    stroke: var(--accent);
  }

  .places {
    display: grid;
    width: 100%;
    list-style: none;
  }

  .places.foot {
    margin-top: auto;
  }

  .place {
    display: grid;
    justify-items: center;
    gap: 0.3rem;
    width: 100%;
    padding: 0.6rem 0;
    color: var(--ink-mute);
    transition: color 0.2s, background 0.2s;
  }

  .place span {
    font-size: var(--font-label-sm);
    line-height: 1;
  }

  .place:hover {
    color: var(--ink);
  }

  .place[aria-current="page"] {
    color: var(--ink);
    background: var(--surface-3);
    box-shadow: inset 2px 0 0 var(--accent);
  }

  .runtime {
    padding: 0 0.25rem;
    font-size: var(--font-label-sm);
    line-height: 1.2;
    text-align: center;
    color: var(--ink-mute);
  }

  /* ---- The index: sessions, or the pages of Settings ------------------------ */

  .index {
    min-height: 0;
    border-right: var(--border);
  }

  .index-scrim {
    display: none;
  }

  /* ---- The page -------------------------------------------------------------- */

  .page {
    display: flex;
    flex-direction: column;
    min-width: 0;
    min-height: 0;
    /* Outside a page's band of solid ground the background field shows. */
  }

  .page:focus {
    outline: none;
  }

  .narrow-bar {
    display: none;
  }

  .settings-body {
    --band: 60rem;
  }

  .scroll-page {
    --band: 72rem;
  }

  .settings-body,
  .scroll-page {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
  }

  .conversation {
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
  }

  .opening {
    background: var(--ground);
    padding: var(--space-6);
    color: var(--ink-mute);
  }

  .surfaces {
    min-width: 0;
    min-height: 0;
    border-left: var(--border);
    background: var(--ground);
    overflow: hidden;
  }

  /* A window too narrow for three columns stacks the surfaces under the conversation. */
  @media (max-width: 1180px) {
    .shell.has-index.has-surfaces {
      grid-template-columns: 4rem 17rem minmax(0, 1fr);
      grid-template-rows: minmax(0, 1fr) minmax(0, 1fr);
    }

    .shell.has-surfaces .spine,
    .shell.has-surfaces .index {
      grid-row: 1 / span 2;
    }

    .surfaces {
      grid-column: 3;
      border-left: none;
      border-top: var(--border);
    }
  }

  /* Narrower still: the index becomes a drawer, and the spine a bar along the bottom. */
  @media (max-width: 860px) {
    .shell,
    .shell.has-index,
    .shell.has-index.has-surfaces {
      grid-template-columns: minmax(0, 1fr);
      grid-template-rows: minmax(0, 1fr) auto;
    }

    .shell.has-index.has-surfaces {
      grid-template-rows: minmax(0, 1fr) minmax(0, 1fr) auto;
    }

    .spine,
    .shell.has-surfaces .spine {
      grid-row: -2;
      grid-column: 1;
      flex-direction: row;
      justify-content: center;
      gap: 0;
      padding: 0;
      border-right: none;
      border-top: var(--border);
    }

    .brand,
    .runtime {
      display: none;
    }

    .places,
    .places.foot {
      display: flex;
      width: auto;
      margin: 0;
    }

    .place {
      width: 4.75rem;
    }

    .place[aria-current="page"] {
      box-shadow: inset 0 2px 0 var(--accent);
    }

    .index {
      position: fixed;
      inset: 0 auto 3.25rem 0;
      z-index: 60;
      width: min(20rem, 86vw);
      translate: -105% 0;
      background: var(--ground);
      transition: translate 0.25s var(--ease-out);
      visibility: hidden;
    }

    .index-open .index {
      translate: 0 0;
      visibility: visible;
    }

    .index-scrim {
      display: block;
      position: fixed;
      inset: 0;
      z-index: 50;
      background: var(--scrim);
    }

    .narrow-bar {
      display: flex;
      padding: var(--space-2) var(--space-3);
      border-bottom: var(--rule);
      background: var(--ground);
    }

    .page {
      grid-row: 1;
    }

    .surfaces {
      grid-column: 1;
      grid-row: 2;
    }
  }
</style>
