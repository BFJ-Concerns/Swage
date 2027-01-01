<!--
  A session: its header, its conversation and its composer.

  The header says what the session is and where it runs: its opening words,
  its topic (linked to that topic's settings), its agent, what it may do
  without asking, and which thread is in view. A session that has not started
  shows what is chosen before its first message: the topic it belongs to and
  how its agent will run.
-->
<script lang="ts">
  import ApprovalCard from "./ApprovalCard.svelte";
  import Icon from "./Icon.svelte";
  import StatusBadge from "./StatusBadge.svelte";
  import ConnectionIndicator from "./ConnectionIndicator.svelte";
  import MessageDisplay from "./MessageDisplay.svelte";
  import { webActionStatus } from "../web-actions";
  import { webActionsFor } from "../web-actions/scope.svelte";
  import TranscriptDownload from "./TranscriptDownload.svelte";
  import MessageInput from "./MessageInput.svelte";
  import DraftPermissionControl from "./DraftPermissionControl.svelte";
  import PermissionPresetControl from "./PermissionPresetControl.svelte";
  import SessionLogins from "./SessionLogins.svelte";
  import type { DisplayPreferences } from "../display-preferences";
  import type { EffortChoices } from "../protocol/EffortChoices";
  import type { BusySend } from "../protocol/BusySend";
  import type { ConnectionStore } from "../stores/connection";
  import type { ConversationStore } from "../stores/conversations";
  import type { StreamingStore } from "../stores/streaming";
  import type { EffectiveAgentDefinitionResponse } from "../protocol/EffectiveAgentDefinitionResponse";
  import type { ActiveHelperView, ChosenPermissions, ConversationBranch, Topic } from "../types";
  import type { SurfaceSummary } from "../protocol/SurfaceSummary";
  import { takeSessionPage } from "../browser-page";
  import { momentWords } from "../schedule-words";
  import { conversationPath, modelCallsPath, type Route } from "../router";
  import { stopConversationTurn } from "../api/conversations";
  import { ApiError } from "../api/error";
  import { messagePreview } from "../message-preview";
  import { isPersonsMessage } from "../message-authorship";
  import { listSchedules } from "../api/operator";
  import { scheduleName } from "../deletion-words";
  import { listed } from "../utils/listed";
  import { fromStore } from "svelte/store";
  import { draftOf, drafts } from "../stores/drafts";

  interface Props {
    conversationStore: ConversationStore;
    connectionStore: ConnectionStore;
    streamingStore: StreamingStore;
    onRetry: () => void;
    displayPreferences?: DisplayPreferences;
    modelOptions?: string[];
    /** The name each model's listing gives it, by catalogue key. */
    modelNames?: Record<string, string>;
    /** What each model offers someone choosing its effort, by catalogue key, from the settings catalogue the model list falls back to. */
    modelEffortChoices?: Record<string, EffortChoices>;
    busySend?: BusySend;
    switchedOffModels?: string[];
    modelCatalogueReady?: boolean;
    topicConfigurationError?: string | null;
    scopedCatalogueError?: string | null;
    onRefreshModels?: () => Promise<void>;
    defaultModelId?: string | null;
    agentDefinitions?: EffectiveAgentDefinitionResponse[];
    selectedAgentId: string;
    onNavigate?: (path: string) => void;
    /** The address the page has now, for the links a reply carries. */
    route?: Route;
    topics?: Topic[];
    /** The topic the session in view belongs to; null in the general scope. */
    currentTopic?: Topic | null;
    general?: Topic | null;
    /** Moves a session that has not started into another topic. */
    onChooseDraftTopic?: (topicId: string | null) => void;
    /** Creates a topic and moves the unstarted session into it. */
    onCreateTopic?: (name: string) => Promise<void>;
    /** How the person chose an unstarted session will run; null while it follows its topic. */
    draftPermissions?: ChosenPermissions | null;
    onChooseDraftPermissions?: (chosen: ChosenPermissions) => void;
    onOpenTopicSettings?: () => void;
    /** The session's surfaces, named on the cards that open them. */
    surfaces?: SurfaceSummary[];
    surfacesOpen?: boolean;
    /** Absent where the session has no surfaces to show. */
    onSetSurfacesOpen?: (open: boolean) => void;
  }

  let {
    conversationStore,
    connectionStore,
    streamingStore,
    onRetry,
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
    agentDefinitions = [],
    selectedAgentId = $bindable(),
    onNavigate,
    route,
    topics = [],
    currentTopic = null,
    general = null,
    onChooseDraftTopic,
    onCreateTopic,
    draftPermissions = null,
    onChooseDraftPermissions,
    onOpenTopicSettings,
    surfaces = [],
    surfacesOpen = false,
    onSetSurfacesOpen,
  }: Props = $props();

  const scope = $derived(currentTopic ?? general);
  const activeConversation = $derived(conversationStore.activeConversation);
  const selectedActions = webActionsFor(() => activeConversation);
  const actions = $derived(selectedActions());
  const downloadStatus = $derived(webActionStatus(actions, "download_transcript"));
  const sessionAgentLabel = $derived(activeConversation?.agent_display_name);
  const activeStream = $derived(
    streamingStore.streamFor?.(activeConversation?.id ?? null),
  );

  // The session is named by the words that opened it. A session just created
  // may not be in the loaded list yet, so its own first message serves.
  const sessionTitle = $derived.by(() => {
    const active = activeConversation;
    if (!active) return "New session";
    const listed = conversationStore.conversations.find((conversation) => conversation.id === active.id);
    const opening = listed?.opening_message ??
      active.messages.find((message) => isPersonsMessage(message) && message.content.trim())?.content;
    return opening ? messagePreview(opening) : "New session";
  });

  // ---- The topic of a session that has not started ---------------------------
  const NEW_TOPIC = "\u0000new";
  let namingTopic = $state(false);
  let newTopicName = $state("");
  let creatingTopic = $state(false);
  let topicError = $state<string | null>(null);

  function chooseTopic(control: HTMLSelectElement): void {
    if (control.value === NEW_TOPIC) {
      control.value = currentTopic?.id ?? "";
      namingTopic = true;
      return;
    }
    onChooseDraftTopic?.(control.value || null);
  }

  async function createTopic(event: Event): Promise<void> {
    event.preventDefault();
    const name = newTopicName.trim();
    if (!name || !onCreateTopic) return;
    creatingTopic = true;
    topicError = null;
    try {
      await onCreateTopic(name);
      namingTopic = false;
      newTopicName = "";
    } catch (error) {
      topicError = error instanceof Error ? error.message : "The topic could not be created.";
    } finally {
      creatingTopic = false;
    }
  }

  // ---- The session's menu ----------------------------------------------------
  let downloading = $state(false);
  let menuOpen = $state(false);
  let confirmingDelete = $state(false);
  let deleteError = $state<string | null>(null);
  let browserError = $state<string | null>(null);
  let menuRoot: HTMLElement | undefined = $state();

  function closeMenu(): void {
    menuOpen = false;
    confirmingDelete = false;
    browserError = null;
  }

  // The delete question says what a yes will do as things stand when it is
  // asked: the work it stops, and the schedules it deletes. Those are the
  // schedules that run in this session, each named by the message it sends,
  // read as the question is put and undefined until that read has ended.
  let schedulesHere = $state<string[] | undefined>(undefined);
  let schedulesAsked = 0;

  function askToDelete(): void {
    const id = activeConversation?.id;
    if (!id) return;
    confirmingDelete = true;
    schedulesHere = undefined;
    const asked = ++schedulesAsked;
    listSchedules().then(
      ({ schedules }) => schedules
        .filter(({ session }) => session.policy === "continuation" && session.session_id === id)
        .map((schedule) => scheduleName(schedule.message)),
      // Unread, the question cannot name them; whichever are deleted are
      // named once the session is gone.
      () => [],
    ).then((names) => {
      if (asked === schedulesAsked) schedulesHere = names;
    });
  }

  // The record of every model call the session in view caused.
  function openModelCalls(): void {
    const id = activeConversation?.id;
    closeMenu();
    if (id) onNavigate?.(modelCallsPath(id));
  }

  // Which session, topic and thread are in view. The session itself is a new
  // value each time a reply adds to it, and that is no change of view.
  const sessionInView = $derived(activeConversation?.id);
  const topicInView = $derived(activeConversation?.topic_id);
  const activeHelpers = $derived(activeConversation?.active_helpers ?? []);
  let stoppingHelpers = $state<Record<string, boolean>>({});
  let helperStopError = $state<string | null>(null);

  function openHelper(event: MouseEvent, childSessionId: string): void {
    if (!onNavigate || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey || event.button !== 0) {
      return;
    }
    event.preventDefault();
    onNavigate(conversationPath(childSessionId));
  }

  // While the agent replies, each helper is stopped as its own conversation
  // would be, so the reply goes on. With no reply running, the helpers are all
  // there is to stop, and the conversation's own Stop also holds back an
  // answer that is just coming in.
  function stopEveryHelper(): Promise<void> {
    const conversation = activeConversation && !activeStream?.isStreaming ? activeConversation.id : null;
    return stopHelpers(activeHelpers, conversation);
  }

  // Stop each of `helpers` at its own task, or all of them through the
  // `conversation` they work beside. A helper's conversation may be on to its
  // next task by now, which goes on.
  async function stopHelpers(helpers: ActiveHelperView[], conversation: string | null = null): Promise<void> {
    helperStopError = null;
    const tasks = helpers.map((helper) => helper.child_turn_id);
    stoppingHelpers = { ...stoppingHelpers, ...Object.fromEntries(tasks.map((task) => [task, true])) };
    const stops = conversation
      ? [{ tasks, stop: () => stopConversationTurn(conversation) }]
      : helpers.map((helper) => ({
          tasks: [helper.child_turn_id],
          stop: () => stopConversationTurn(helper.child_session_id, helper.child_turn_id),
        }));
    const outcomes = await Promise.allSettled(stops.map(async ({ tasks, stop }) => {
      try {
        await stop();
      } catch (error) {
        // One that has just finished has nothing left to stop.
        if (!(error instanceof ApiError && error.status === 409)) throw error;
      } finally {
        const next = { ...stoppingHelpers };
        for (const stopped of tasks) delete next[stopped];
        stoppingHelpers = next;
      }
    }));
    const failed = outcomes.find((outcome) => outcome.status === "rejected");
    if (failed) {
      helperStopError = failed.reason instanceof Error ? failed.reason.message : "Stop did not reach every helper.";
    }
  }

  $effect(() => {
    // Another session in view never inherits an open menu.
    void sessionInView;
    void topicInView;
    void activeThreadId;
    downloading = false;
    closeMenu();
    deleteError = null;
  });

  $effect(() => {
    if (!menuOpen) return;
    function onPointerDown(event: PointerEvent): void {
      if (menuRoot && !menuRoot.contains(event.target as Node)) closeMenu();
    }
    document.addEventListener("pointerdown", onPointerDown);
    return () => document.removeEventListener("pointerdown", onPointerDown);
  });

  /** Take the page the session's agent has open, or open one for it. */
  async function useBrowser(): Promise<void> {
    const id = activeConversation?.id;
    if (!id) return;
    browserError = null;
    try {
      const path = await takeSessionPage(id);
      closeMenu();
      onNavigate?.(path);
    } catch (error) {
      browserError = error instanceof Error ? error.message : "The browser did not answer. Try again.";
    }
  }

  async function deleteSession(): Promise<void> {
    const id = activeConversation?.id;
    if (!id) return;
    deleteError = null;
    try {
      // The store decides what comes into view once the session is gone, and
      // says so itself where the deletion did not happen.
      await conversationStore.deleteConversation(id);
      closeMenu();
    } catch (error) {
      deleteError = error instanceof Error ? error.message : "The session could not be deleted.";
    }
  }

  // ---- Threads ---------------------------------------------------------------
  // The switcher appears once the conversation has a branch: until then the
  // root thread is the only thread and a control would be noise.
  const branches = $derived(conversationStore.branches ?? []);
  const activeThreadId = $derived(conversationStore.activeThreadId ?? null);
  const activeBranchIndex = $derived(branches.findIndex((branch) => branch.child_thread_id === activeThreadId));
  const activeBranch = $derived(branches[activeBranchIndex]);
  const activeBranchAbandoned = $derived(activeBranch?.state === "abandoned");
  const waitingQuestion = $derived(activeStream?.pendingApproval ?? streamingStore.pendingApproval);
  // What the person had written when the branch in view was set aside, and
  // any message of theirs it would not take, are still theirs: the composer
  // stays to hold them, though nothing can be sent from it there.
  const ABANDONED = "This branch is closed to new messages.";
  const heldDrafts = fromStore(drafts);
  const writtenHere = $derived.by(() => {
    if (!activeConversation) return false;
    const draft = draftOf(heldDrafts.current, activeConversation.id);
    return draft.text !== "" || draft.pictures.length > 0 ||
      (activeStream?.refusedSends ?? []).some((send) => send.thread_id === activeThreadId);
  });
  // The composer held open on an abandoned branch stays while that branch
  // is in view: clearing the field does not take it from under the person.
  let heldOpenOn = $state<string | null>(null);
  $effect(() => {
    if (!activeBranchAbandoned) heldOpenOn = null;
    else if (writtenHere) heldOpenOn = activeThreadId;
    else if (heldOpenOn !== activeThreadId) heldOpenOn = null;
  });
  const composerShown = $derived(!activeBranchAbandoned || writtenHere || heldOpenOn === activeThreadId);

  let selectedThreadId = $state("");
  $effect(() => {
    selectedThreadId = activeThreadId ?? "";
  });

  // Branches are listed oldest first, including abandoned ones. Two
  // alternatives can start at the same message in the same minute.
  function branchLabel(branch: ConversationBranch, ordinal: number): string {
    const from = branch.branched_from_preview ? ` from “${branch.branched_from_preview}”` : "";
    const state = branch.state === "abandoned" ? " (abandoned)" : "";
    return `Branch ${ordinal}${state}${from} · created ${momentWords(branch.created_at)}`;
  }

  // A thread action that fails (the conversation gone, the branch mid-turn,
  // the gateway away) is reported, and the switcher returns to the thread
  // the store still shows rather than naming one it could not open.
  function switchThread(id: string): void {
    const next = id === "" ? null : id;
    if (next === activeThreadId && !conversationStore.historyRecoveryIncomplete) return;
    conversationStore.selectThread?.(next).catch((error: unknown) => {
      console.error("Failed to switch thread:", error);
      selectedThreadId = activeThreadId ?? "";
    });
  }

  const agentId = $derived(activeConversation?.agent_id ?? selectedAgentId);
  const composerAgent = $derived(agentId
    ? agentDefinitions.find((definition) => definition.id === agentId)
    : agentDefinitions.find((definition) => definition.is_default)
      ?? agentDefinitions.find((definition) => definition.is_builtin && definition.selectable));
  // How a session with this agent starts here; absent until its settings are read.
  const sessionStart = $derived(composerAgent?.session_start ?? null);
  const catalogue = $derived(composerAgent?.model_catalogue);
  const offeredModels = $derived(scopedCatalogueError ? [] : catalogue ? Object.keys(catalogue.offered) : modelOptions);
  const composerModelNames = $derived(catalogue?.offered ?? modelNames);
  const composerEffortChoices = $derived(catalogue ? catalogue.effort_choices ?? {} : modelEffortChoices);
  const configuredModel = $derived(
    catalogue ? catalogue.default_model ?? null : composerAgent?.model_id ?? defaultModelId,
  );
  const unmatchedModel = $derived(activeConversation?.unmatched_model_choice ?? null);
  // A session update can bring a new explicit choice through the sidebar
  // before the next full read of the conversation.
  const inheritedModel = $derived(activeConversation?.selected_model_id || unmatchedModel !== null
    ? null : activeConversation?.inherited_model ?? null);
  const composerModel = $derived(unmatchedModel !== null || inheritedModel ? null : activeConversation?.selected_model_id || configuredModel);
  const catalogueReady = $derived(Boolean(catalogue) || modelCatalogueReady);
  const configurationError = $derived(
    scopedCatalogueError ?? (catalogue ? catalogue.configuration_error ?? null : topicConfigurationError),
  );
  const unavailableModel = $derived(
    unmatchedModel ?? (catalogueReady && composerModel && !offeredModels.includes(composerModel) ? composerModel : null),
  );
  const composerSwitchedOff = $derived(catalogue?.switched_off ?? switchedOffModels);

  let composer: MessageInput | undefined = $state();
  // The box a login is entered in, which stands where a question does. It
  // steps aside for a question and keeps what was typed in it.
  let logins: SessionLogins | undefined = $state();
  let loginShowing = $state(false);
  let loginDeferred = $state(false);
  const overFoot = $derived(Boolean(waitingQuestion) || (loginShowing && Boolean(activeConversation)));
  // How tall that stands, so the conversation can be scrolled clear of it.
  let questionHeight = $state(0);
  let foot: HTMLElement | undefined = $state();
  $effect(() => {
    const node = foot;
    if (!overFoot || !node) return;
    const observer = new ResizeObserver(() => { questionHeight = node.clientHeight; });
    observer.observe(node);
    return () => observer.disconnect();
  });

  function abandonBranch(): void {
    conversationStore.abandonActiveBranch?.().catch((error: unknown) => {
      console.error("Failed to abandon branch:", error);
    });
  }
</script>

<section aria-label="Session">
  <header class="session-header">
    <div class="identity">
      <h1 title={sessionTitle}>{sessionTitle}</h1>
      {#if activeConversation}
        <p class="facts">
          {#if scope}
            <button type="button" class="text-btn" title="Open this topic's settings" onclick={() => onOpenTopicSettings?.()}>{scope.name}</button>
          {:else}
            <span>General</span>
          {/if}
          <span class="sep" aria-hidden="true">/</span>
          <span><span class="sr-only">Agent: </span><span aria-label="Session agent">{sessionAgentLabel}</span></span>
        </p>
      {:else}
        <div class="draft-topic">
          <label for="draft-topic">Topic</label>
          <select
            id="draft-topic"
            class="input"
            value={currentTopic?.id ?? ""}
            onchange={(event) => chooseTopic(event.currentTarget)}
          >
            <option value="">{general?.name ?? "General"} (default)</option>
            {#each topics as topic (topic.id)}
              <option value={topic.id}>{topic.name}</option>
            {/each}
            {#if onCreateTopic}<option value={NEW_TOPIC}>New topic…</option>{/if}
          </select>
          <span class="draft-hint">A topic keeps its own memory, folders and settings.</span>
        </div>
      {/if}
    </div>

    {#if activeConversation}
      <div class="controls in-session">
        <PermissionPresetControl
          sessionId={activeConversation.id}
          initial={activeConversation.permission_preset === undefined ? undefined : {
            preset: activeConversation.permission_preset,
            ask_before_changes: activeConversation.ask_before_changes ?? false,
          }}
          sandboxEnabled={sessionStart?.sandbox_enabled}
        />
        {#if onSetSurfacesOpen}
          <button
            type="button"
            class="btn small quiet"
            aria-pressed={surfacesOpen}
            title={surfacesOpen ? "Hide this session's surfaces" : "Show this session's surfaces"}
            onclick={() => onSetSurfacesOpen?.(!surfacesOpen)}
          ><Icon name="surfaces" /><span>Surfaces</span></button>
        {/if}
        <div class="menu-root" bind:this={menuRoot}>
          <button
            type="button"
            class="icon-btn"
            aria-label="Session actions"
            aria-haspopup="true"
            aria-expanded={menuOpen}
            onclick={() => (menuOpen ? closeMenu() : (menuOpen = true))}
            onkeydown={(event) => { if (event.key === "Escape") closeMenu(); }}
          ><Icon name="more" /></button>
          {#if menuOpen}
            <!-- svelte-ignore a11y_no_static_element_interactions -->
            <div class="menu float" onkeydown={(event) => { if (event.key === "Escape") closeMenu(); }}>
              {#if confirmingDelete}
                <div class="menu-question">
                  <p>Delete this session and its messages? Its workspace folder is deleted too unless something else uses it. Attached folders are not touched. This cannot be undone.</p>
                  {#if activeStream?.isStreaming}
                    <p>The work running in it now will be stopped.</p>
                  {/if}
                  {#if schedulesHere?.length === 1}
                    <p>The schedule {schedulesHere[0]} runs in this session and will be deleted with it.</p>
                  {:else if schedulesHere?.length}
                    <p>The schedules {listed(schedulesHere)} run in this session and will be deleted with it.</p>
                  {/if}
                </div>
                <div class="menu-actions">
                  <!-- Waits for the schedules to be read, so that a yes is to the whole question. -->
                  <button type="button" class="btn small danger" disabled={schedulesHere === undefined} onclick={() => void deleteSession()}>Delete session</button>
                  <button type="button" class="btn small quiet" onclick={closeMenu}>Cancel</button>
                </div>
                {#if deleteError}<p class="menu-error" role="alert">{deleteError}</p>{/if}
              {:else}
                {#if scope}
                  <button type="button" class="menu-item" onclick={() => { closeMenu(); onOpenTopicSettings?.(); }}><Icon name="settings" /><span>Topic settings</span></button>
                {/if}
                <button type="button" class="menu-item" onclick={() => { closeMenu(); logins?.open(); }}><Icon name="plus" /><span>Add a login…</span></button>
                {#if loginDeferred}
                  <button type="button" class="menu-item" onclick={() => { closeMenu(); logins?.reopenRequests(); }}><Icon name="plus" /><span>Answer a login request…</span></button>
                {/if}
                <button type="button" class="menu-item" onclick={() => void useBrowser()}><Icon name="external" /><span>Open its browser</span></button>
                {#if browserError}<p class="menu-error" role="alert">{browserError}</p>{/if}
                {#if onNavigate}
                  <button
                    type="button"
                    class="menu-item"
                    title="Every call to a model this session caused, and what each was for"
                    onclick={openModelCalls}
                  ><Icon name="activity" /><span>Model calls</span></button>
                {/if}
                <button type="button" class="menu-item" disabled={downloadStatus !== "ready"}
                  title={downloadStatus === "pending" ? "Loading transcript options…" : undefined}
                  onclick={() => { closeMenu(); downloading = true; }}><Icon name="download" /><span>Download transcript…</span></button>
                {#if downloadStatus === "unavailable"}
                  <p class="menu-error">Transcript downloads are unavailable for this session.</p>
                {/if}
                <button type="button" class="menu-item danger" onclick={askToDelete}><Icon name="trash" /><span>Delete session…</span></button>
              {/if}
            </div>
          {/if}
        </div>
      </div>
    {:else if onChooseDraftPermissions}
      <div class="controls">
        <DraftPermissionControl
          given={sessionStart && { preset: sessionStart.permission_preset, ask_before_changes: sessionStart.ask_before_changes }}
          sandboxEnabled={sessionStart?.sandbox_enabled ?? true}
          chosen={draftPermissions}
          onChoose={onChooseDraftPermissions}
        />
      </div>
    {/if}
  </header>

  {#if actions.status === "failed"}
    <p class="thread-notice" role="alert">Copy and download are unavailable. Reopen this session to try again.</p>
  {/if}

  {#if downloading && activeConversation && downloadStatus === "ready"}
    <TranscriptDownload
      {actions}
      sessionId={activeConversation.id}
      threadId={activeThreadId}
      branch={activeBranch ? "Branch " + (activeBranchIndex + 1) : "Main thread"}
      onClose={() => {
        downloading = false;
        menuRoot?.querySelector("button")?.focus();
      }}
    />
  {/if}

  {#if namingTopic && !activeConversation}
    <form class="new-topic" onsubmit={createTopic}>
      <label for="new-topic-name">Name the new topic</label>
      <!-- svelte-ignore a11y_autofocus -->
      <input
        id="new-topic-name"
        class="input"
        type="text"
        bind:value={newTopicName}
        autocomplete="off"
        autofocus
        required
        onkeydown={(event) => { if (event.key === "Escape") namingTopic = false; }}
      />
      <button type="submit" class="btn small primary" disabled={creatingTopic || !newTopicName.trim()}>{creatingTopic ? "Creating…" : "Create topic"}</button>
      <button type="button" class="btn small quiet" onclick={() => (namingTopic = false)}>Cancel</button>
      {#if topicError}<p class="new-topic-error" role="alert">{topicError}</p>{/if}
    </form>
  {/if}

  {#if activeConversation && branches.length > 0}
    <!-- Which thread the history and composer show. The main thread is always
         first; a branch is named by the message it was taken from, so two
         branches from different points read apart. -->
    <div class="thread-bar">
      <Icon name="branch" />
      <label class="sr-only" for="active-thread">Thread in view</label>
      <select
        id="active-thread"
        class="input"
        aria-label="Active thread"
        title={activeBranch ? branchLabel(activeBranch, activeBranchIndex + 1) : "Main thread"}
        bind:value={selectedThreadId}
        onchange={(event) => switchThread(event.currentTarget.value)}
      >
        <option value="">Main thread</option>
        {#each branches as branch, index (branch.child_thread_id)}
          <option value={branch.child_thread_id}>{branchLabel(branch, index + 1)}</option>
        {/each}
      </select>
      {#if activeBranch && !activeBranchAbandoned && !(activeStream?.isStreaming ?? false)}
        <!-- A branch mid-turn cannot be abandoned (the route refuses it);
             the control waits for the turn to settle or be cancelled. -->
        <button type="button" class="btn small quiet" aria-label="Abandon branch" title="Close this branch to further messages" onclick={abandonBranch}>Abandon branch</button>
      {/if}
    </div>
  {/if}
  {#if activeConversation}<ConnectionIndicator store={connectionStore} {onRetry} />{/if}
  <div class="transcript" style:--question-height={overFoot ? `${questionHeight}px` : undefined}>
  <MessageDisplay
    {actions}
    store={conversationStore}
    {streamingStore}
    {displayPreferences}
    {onNavigate}
    {route}
    {surfaces}
    threadAbandoned={activeBranchAbandoned}
    sendBlockedReason={() => composer?.sendBlockedReason()}
    refreshSendModels={onRefreshModels}
    prepareSendRequest={() => composer?.prepareSendRequest()}
    sendRequest={(content, attachments, source) => composer?.sendRequest(content, attachments, source)}
  />
  </div>
  <!-- The composer stays in view while the conversation scrolls. A waiting
       question lies over the conversation's foot above it, so its arrival
       and its answer move nothing that is being read. -->
  <div class="composer-slot">
    <!-- A waiting question is answerable on every branch, an abandoned one
         included: a reply control there can still ask one. Keyed, so the
         next question waiting starts with a fresh card. -->
    <div class="question" class:empty={!overFoot} bind:this={foot}>
      {#if waitingQuestion}
        {#key waitingQuestion.approval_id}
          <ApprovalCard approval={waitingQuestion} {onNavigate} />
        {/key}
      {/if}
      {#if activeConversation}
        <div hidden={Boolean(waitingQuestion)}>
          <SessionLogins bind:this={logins} bind:showing={loginShowing} bind:deferred={loginDeferred} sessionId={activeConversation.id} agentId={activeConversation.agent_id} agents={agentDefinitions} />
        </div>
      {/if}
    </div>
    {#if activeHelpers.length > 0}
      <aside class="active-helpers" aria-label="Running helpers">
        <div class="active-helpers-head">
          <StatusBadge
            register="in-motion"
            label={activeHelpers.length === 1 ? "1 helper running" : `${activeHelpers.length} helpers running`}
          />
          {#if activeHelpers.length > 1}
            {@const stoppingAll = activeHelpers.every((helper) => stoppingHelpers[helper.child_turn_id])}
            <button
              type="button"
              class="btn small quiet"
              disabled={stoppingAll}
              onclick={stopEveryHelper}
            >
              <Icon name="stop" /><span>{stoppingAll ? "Stopping…" : "Stop all"}</span>
            </button>
          {/if}
        </div>
        <ul class="active-helpers-list">
          {#each activeHelpers as helper (helper.delegate_message_id)}
            {@const helperLabel = helper.child_name
              ? `${helper.child_name} (${helper.target_agent_display_name})`
              : helper.target_agent_display_name}
            <li class="active-helper-row">
              <a
                class="active-helper-link"
                href={conversationPath(helper.child_session_id)}
                onclick={(event) => openHelper(event, helper.child_session_id)}
              >
                <span class="active-helper-name">{helperLabel}</span>
                {#if helper.task_preview}
                  <span class="active-helper-task">{helper.task_preview}</span>
                {/if}
              </a>
              <button
                type="button"
                class="btn small quiet"
                disabled={Boolean(stoppingHelpers[helper.child_turn_id])}
                onclick={() => stopHelpers([helper])}
                aria-label={`Stop ${helperLabel}`}
              >
                <Icon name="stop" /><span>{stoppingHelpers[helper.child_turn_id] ? "Stopping…" : "Stop"}</span>
              </button>
            </li>
          {/each}
        </ul>
        {#if helperStopError}
          <p class="active-helpers-error" role="alert">{helperStopError}</p>
        {/if}
      </aside>
    {/if}
    {#if activeBranchAbandoned}
      <p class="thread-notice" role="status">
        {ABANDONED} Switch to the main thread or another branch to continue.
        {#if composerShown}Your draft is kept and moves with you.{/if}
      </p>
    {/if}
    {#if composerShown}
      <MessageInput {actions} {busySend} connected={connectionStore.status === "connected"} bind:this={composer} closed={activeBranchAbandoned ? ABANDONED : null} topicId={activeConversation ? activeConversation.topic_id ?? null : currentTopic?.id ?? null} skillAgentId={composerAgent?.id ?? agentId} store={streamingStore} modelOptions={offeredModels} modelNames={composerModelNames} modelCatalogueReady={catalogueReady} topicConfigurationError={configurationError} selectedModelId={composerModel} {inheritedModel} {unavailableModel} {unmatchedModel} switchedOffModels={composerSwitchedOff} sessionId={activeConversation?.id ?? null} threadId={activeThreadId} helpersAtWork={activeHelpers.length > 0} followDefault={Boolean(activeConversation && !activeConversation.selected_model_id)} {onRefreshModels} {agentDefinitions} canSelectAgent={!activeConversation} effortChoices={composerEffortChoices} sessionEffort={activeConversation?.effort ?? null} bind:selectedAgentId {onNavigate} />
    {/if}
  </div>
</section>

<style>
  section {
    position: relative;
    flex: 1;
    min-width: 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  .session-header {
    position: relative;
    flex: none;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-2) var(--space-4);
    min-height: 3.5rem;
    padding: var(--space-2) var(--space-5);
    border-bottom: var(--border);
    background: var(--ground);
    container: session-header / inline-size;
  }

  .identity {
    flex: 1;
    min-width: 0;
  }

  h1 {
    font-size: var(--font-body-lg);
    font-weight: 600;
    line-height: 1.3;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .facts {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
    line-height: 1.4;
    white-space: nowrap;
    overflow: hidden;
  }

  .facts > :last-child {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .facts .text-btn {
    color: var(--ink-soft);
    font-size: inherit;
  }

  .sep {
    color: var(--ink-faint);
  }

  .draft-topic {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2);
    margin-top: var(--space-1);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .draft-topic select {
    width: auto;
    min-width: 12rem;
    max-width: 100%;
  }

  .controls {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    min-width: 0;
  }

  /* Where the header is short of room its controls take a line of their own,
     and a session's give up their words and keep their marks. */
  @container session-header (max-width: 36rem) {
    .identity,
    .controls {
      flex: 1 1 100%;
    }

    .in-session :global(.preset-label),
    .in-session .btn span {
      display: none;
    }
  }

  .controls .btn[aria-pressed="true"] {
    background: var(--surface-3);
    border-color: var(--rule-strong);
    color: var(--ink);
  }

  .menu-root {
    position: relative;
  }

  .menu {
    position: absolute;
    z-index: 20;
    top: calc(100% + var(--space-1));
    right: 0;
    min-width: 14rem;
    padding: var(--space-1);
  }

  .menu-item {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    width: 100%;
    padding: 0.45rem var(--space-2);
    border-radius: var(--radius);
    color: var(--ink);
    font-size: var(--font-body-sm);
    text-align: left;
  }

  .menu-item:hover {
    background: var(--surface-3);
  }

  .menu-item.danger {
    color: var(--error);
  }

  .menu-question {
    display: grid;
    gap: var(--space-2);
    padding: var(--space-2);
    width: 19rem;
    max-width: calc(100vw - 2rem);
    font-size: var(--font-body-sm);
    overflow-wrap: anywhere;
  }

  .menu-actions {
    display: flex;
    gap: var(--space-2);
    padding: 0 var(--space-2) var(--space-2);
  }

  .menu-error {
    padding: 0 var(--space-2) var(--space-2);
    color: var(--error);
    font-size: var(--font-label-md);
  }

  .new-topic,
  .thread-bar,
  .thread-notice {
    background: var(--ground);
  }

  .new-topic,
  .thread-bar {
    flex: none;
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2);
    padding: var(--space-2) var(--space-5);
    border-bottom: var(--border);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .new-topic input {
    width: auto;
    flex: 1;
    min-width: 10rem;
    max-width: 22rem;
  }

  .new-topic-error {
    flex-basis: 100%;
    color: var(--error);
  }

  .thread-bar select {
    width: auto;
    flex: 1;
    min-width: 0;
    max-width: 42rem;
    text-overflow: ellipsis;
  }

  .transcript {
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
  }

  .composer-slot {
    position: relative;
    flex: none;
  }

  .question {
    position: absolute;
    z-index: 10;
    left: 0;
    right: 0;
    bottom: 100%;
    max-height: 60vh;
    overflow-y: auto;
    padding: 0 var(--space-5) var(--space-3);
  }

  .question.empty {
    display: none;
  }

  .thread-notice {
    margin: var(--space-3) var(--space-5) var(--space-4);
    padding: var(--space-3);
    border: var(--border);
    border-radius: var(--radius);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  .active-helpers {
    margin: var(--space-2) var(--space-5) 0;
    padding: var(--space-2) var(--space-3);
    border: var(--border);
    border-radius: var(--radius);
    background: var(--surface);
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
  }

  .active-helpers-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-2);
  }

  .active-helpers-list {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
  }

  .active-helper-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-2);
    min-width: 0;
  }

  .active-helper-link {
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: baseline;
    gap: var(--space-2);
    color: var(--ink);
    text-decoration: none;
    font-size: var(--font-body-sm);
  }

  .active-helper-link:hover .active-helper-name {
    text-decoration: underline;
  }

  .active-helper-name {
    flex: none;
    font-weight: 500;
  }

  .active-helper-task {
    color: var(--ink-soft);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .active-helpers-error {
    margin: 0;
    color: var(--error);
    font-size: var(--font-body-sm);
  }

  @media (max-width: 640px) {
    .session-header {
      padding-inline: var(--space-3);
    }

    .draft-hint {
      display: none;
    }
  }
</style>
