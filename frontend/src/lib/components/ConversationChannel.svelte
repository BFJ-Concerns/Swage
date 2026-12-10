<!--
  The conversation control channel — the session controls, connection state,
  the message history, and the composer (or the approval it is waiting on).
  It is ambient: it rides whatever work surface the user is standing on
  rather than being a place they navigate to, so the same instance renders
  beside the surfaces surface and beside the conversation list. Sessions cycle
  within it — picking up an earlier conversation or starting a fresh one is
  done from here, without leaving the work in view.
-->
<script lang="ts">
  import ApprovalCard from "./ApprovalCard.svelte";
  import ConnectionIndicator from "./ConnectionIndicator.svelte";
  import MessageDisplay from "./MessageDisplay.svelte";
  import MessageInput from "./MessageInput.svelte";
  import PermissionPresetControl from "./PermissionPresetControl.svelte";
  import type { DisplayPreferences } from "../display-preferences";
  import type { ConnectionStore } from "../stores/connection";
  import type { ConversationStore } from "../stores/conversations";
  import type { StreamingStore } from "../stores/streaming";
  import type { EffectiveAgentDefinitionResponse } from "../protocol/EffectiveAgentDefinitionResponse";
  import type { ConversationBranch } from "../types";
  import { relativeTime } from "../utils/relative-time";
  import { messagePreview } from "../message-preview";
  import { isPersonsMessage } from "../message-authorship";

  interface Props {
    conversationStore: ConversationStore;
    connectionStore: ConnectionStore;
    streamingStore: StreamingStore;
    onRetry: () => void;
    displayPreferences?: DisplayPreferences;
    modelOptions?: string[];
    /** The name each model's listing gives it, by catalogue key. */
    modelNames?: Record<string, string>;
    switchedOffModels?: string[];
    modelCatalogueReady?: boolean;
    topicConfigurationError?: string | null;
    scopedCatalogueError?: string | null;
    onRefreshModels?: () => Promise<void>;
    defaultModelId?: string | null;
    agentDefinitions?: EffectiveAgentDefinitionResponse[];
    selectedAgentId: string;
    onNavigate?: (path: string) => void;
    onNewConversation?: () => void;
  }

  let {
    conversationStore,
    connectionStore,
    streamingStore,
    onRetry,
    displayPreferences,
    modelOptions = [],
    modelNames = {},
    switchedOffModels = [],
    modelCatalogueReady = false,
    topicConfigurationError = null,
    scopedCatalogueError = null,
    onRefreshModels,
    defaultModelId = null,
    agentDefinitions = [],
    selectedAgentId = $bindable(),
    onNavigate,
    onNewConversation,
  }: Props = $props();

  const activeConversation = $derived(conversationStore.activeConversation);
  const sessionAgentLabel = $derived(activeConversation?.agent_display_name);
  const activeStream = $derived(
    streamingStore.streamFor?.(activeConversation?.id ?? null),
  );

  // The sessions the switcher offers. A conversation that is active but not
  // yet in the loaded list (just created, list not refreshed) still needs an
  // option, or the switcher would read as having nothing selected.
  const sessions = $derived.by(() => {
    const active = activeConversation;
    const openingInput = activeThreadId === null
      ? active?.messages.find((message) => isPersonsMessage(message) && message.content.trim())?.content
      : undefined;
    const listed = conversationStore.conversations.map((conversation) => ({
      id: conversation.id,
      label: messagePreview(conversation.opening_message ??
        (conversation.id === active?.id ? openingInput : undefined) ?? "New conversation"),
    }));
    if (active && !listed.some((session) => session.id === active.id)) {
      listed.unshift({ id: active.id, label: messagePreview(openingInput ?? "New conversation") });
    }
    return listed;
  });

  let selectedSessionId = $state("");
  $effect(() => {
    selectedSessionId = activeConversation?.id ?? "";
  });

  function cycleSession(id: string): void {
    if (id && id !== activeConversation?.id) conversationStore.selectConversation(id);
  }

  // ---- Threads ---------------------------------------------------------------
  // The switcher appears once the conversation has a branch: until then the
  // root thread is the only thread and a control would be noise.
  const branches = $derived(conversationStore.branches ?? []);
  const activeThreadId = $derived(conversationStore.activeThreadId ?? null);
  const activeBranch = $derived(
    branches.find((branch) => branch.child_thread_id === activeThreadId) ?? null,
  );
  const activeBranchAbandoned = $derived(activeBranch?.state === "abandoned");
  const waitingQuestion = $derived(activeStream?.pendingApproval ?? streamingStore.pendingApproval);

  let selectedThreadId = $state("");
  $effect(() => {
    selectedThreadId = activeThreadId ?? "";
  });

  function branchLabel(branch: ConversationBranch): string {
    const from = branch.branched_from_preview
      ? `Branch from “${branch.branched_from_preview}”`
      : "Branch";
    const when = relativeTime(branch.created_at);
    return branch.state === "abandoned" ? `${from} · ${when} · abandoned` : `${from} · ${when}`;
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

  const composerAgent = $derived(agentDefinitions.find(
    (definition) => definition.id === (activeConversation?.agent_id ?? (selectedAgentId || "gateway")),
  ));
  const catalogue = $derived(composerAgent?.model_catalogue);
  const offeredModels = $derived(scopedCatalogueError ? [] : catalogue ? Object.keys(catalogue.offered) : modelOptions);
  const composerModelNames = $derived(catalogue?.offered ?? modelNames);
  const configuredModel = $derived(
    catalogue ? catalogue.default_model ?? null : composerAgent?.model_id ?? defaultModelId,
  );
  const unmatchedModel = $derived(activeConversation?.unmatched_model_choice ?? null);
  const composerModel = $derived(unmatchedModel !== null ? null : activeConversation?.selected_model_id || configuredModel);
  const catalogueReady = $derived(Boolean(catalogue) || modelCatalogueReady);
  const configurationError = $derived(
    scopedCatalogueError ?? (catalogue ? catalogue.configuration_error ?? null : topicConfigurationError),
  );
  const unavailableModel = $derived(
    unmatchedModel ?? (catalogueReady && composerModel && !offeredModels.includes(composerModel) ? composerModel : null),
  );
  const composerSwitchedOff = $derived(catalogue?.switched_off ?? switchedOffModels);

  let composer: MessageInput | undefined = $state();

  function abandonBranch(): void {
    conversationStore.abandonActiveBranch?.().catch((error: unknown) => {
      console.error("Failed to abandon branch:", error);
    });
  }
</script>

<section aria-label="Conversation">
  <!-- Session controls travel with the channel, so cycling to another
       conversation or starting one costs no surface. -->
  <header class="session-bar">
    <select
      class="session-select"
      aria-label="Active conversation"
      bind:value={selectedSessionId}
      onchange={() => cycleSession(selectedSessionId)}
    >
      {#if !activeConversation}
        <option value="">No conversation</option>
      {/if}
      {#each sessions as session (session.id)}
        <option value={session.id}>{session.label}</option>
      {/each}
    </select>
    {#if activeConversation}
      <span class="agent-label">Agent: <span aria-label="Session agent">{sessionAgentLabel}</span></span>
      <PermissionPresetControl sessionId={activeConversation.id} initial={activeConversation.permission_preset} />
    {/if}
    <div class="creation-controls" role="group" aria-label="New conversation">
      <button class="new-session" aria-label="New conversation" onclick={() => onNewConversation?.()}>+ New</button>
    </div>
  </header>
  {#if activeConversation && branches.length > 0}
    <!-- Which thread the history and composer show. The root is always
         first; a branch is named by the message it was taken from, so two
         branches from different points read apart. -->
    <div class="thread-bar">
      <select
        class="thread-select"
        aria-label="Active thread"
        bind:value={selectedThreadId}
        onchange={(event) => switchThread(event.currentTarget.value)}
      >
        <option value="">Main thread</option>
        {#each branches as branch (branch.child_thread_id)}
          <option value={branch.child_thread_id}>{branchLabel(branch)}</option>
        {/each}
      </select>
      {#if activeBranch && !activeBranchAbandoned && !(activeStream?.isStreaming ?? false)}
        <!-- A branch mid-turn cannot be abandoned (the route refuses it);
             the control waits for the turn to settle or be cancelled. -->
        <button
          class="abandon-branch"
          aria-label="Abandon branch"
          onclick={abandonBranch}
        >Abandon</button>
      {/if}
    </div>
  {/if}
  {#if activeConversation}<ConnectionIndicator store={connectionStore} {onRetry} />{/if}
  <MessageDisplay
    store={conversationStore}
    {streamingStore}
    {displayPreferences}
    {onNavigate}
    threadAbandoned={activeBranchAbandoned}
    sendBlockedReason={() => composer?.sendBlockedReason()}
    refreshSendModels={onRefreshModels}
    prepareSendRequest={() => composer?.prepareSendRequest()}
    sendRequest={(content, attachments) => composer?.sendRequest(content, attachments)}
  />
  <!-- Keep the composer, and any waiting question above it, visible while the transcript scrolls. -->
  <div class="composer-slot">
    <!-- A waiting question is answerable on every branch, an abandoned one
         included: a reply control there can still ask one. Keyed, so the
         next question waiting starts with a fresh card. -->
    {#if waitingQuestion}
      {#key waitingQuestion.approval_id}
        <ApprovalCard approval={waitingQuestion} />
      {/key}
    {/if}
    {#if activeBranchAbandoned}
      <p class="thread-notice" role="status">This branch is abandoned — it takes no further messages. Switch to the main thread or another branch to continue.</p>
    {:else}
      <MessageInput bind:this={composer} store={streamingStore} modelOptions={offeredModels} modelNames={composerModelNames} modelCatalogueReady={catalogueReady} topicConfigurationError={configurationError} selectedModelId={composerModel} {unavailableModel} {unmatchedModel} switchedOffModels={composerSwitchedOff} sessionId={activeConversation?.id ?? null} threadId={activeThreadId} followDefault={Boolean(activeConversation && !activeConversation.selected_model_id)} {onRefreshModels} {agentDefinitions} canSelectAgent={!activeConversation} bind:selectedAgentId {onNavigate} />
    {/if}
  </div>
</section>

<style>
  section {
    min-width: 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  .composer-slot {
    flex: none;
    max-height: 70%;
    overflow: auto;
    background: var(--paper);
  }

  .session-bar {
    position: relative;
    flex: none;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 8px 22px;
    background: var(--paper);
    border-bottom: 1px dotted var(--rule-soft);
  }

  .session-select {
    flex: 1;
    min-width: 0;
    background: var(--paper);
    border: 1px solid var(--rule-soft);
    color: var(--ink);
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: 11px;
    line-height: 1.4;
    letter-spacing: 0.08em;
    padding: 3px 6px;
  }

  .creation-controls {
    display: flex;
    align-items: center;
    gap: 8px;
    border-left: 1px solid var(--rule-soft);
    padding-left: 8px;
  }

  .agent-label {
    color: var(--ink-soft);
    font-family: var(--font-mono);
    font-size: .72rem;
  }

  .new-session {
    background: transparent;
    border: none;
    padding: 0;
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: 11px;
    line-height: 1;
    letter-spacing: 0.18em;
    text-transform: uppercase;
    color: var(--ink);
    cursor: pointer;
    flex-shrink: 0;
  }

  .new-session:hover { color: var(--ink-orange); }

  /* The thread bar sits under the session bar in the same mono register:
     the switcher fills the line, the abandon control keeps to its end. */
  .thread-bar {
    flex: none;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 6px 22px;
    border-bottom: 1px dotted var(--rule-soft);
  }

  .thread-select {
    flex: 1;
    min-width: 0;
    background: var(--paper);
    border: 1px solid var(--rule-soft);
    color: var(--ink);
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: 11px;
    line-height: 1.4;
    letter-spacing: 0.08em;
    padding: 3px 6px;
  }

  .abandon-branch {
    background: transparent;
    border: none;
    padding: 0;
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: 11px;
    line-height: 1;
    letter-spacing: 0.18em;
    text-transform: uppercase;
    color: var(--ink-soft);
    cursor: pointer;
    flex-shrink: 0;
  }

  .abandon-branch:hover { color: var(--ink-orange); }

  .thread-notice {
    margin: 0;
    padding: 12px 22px;
    font-family: var(--font-mono);
    font-size: 11px;
    letter-spacing: 0.08em;
    color: var(--ink-soft);
    border-top: 1px dotted var(--rule-soft);
  }
</style>
