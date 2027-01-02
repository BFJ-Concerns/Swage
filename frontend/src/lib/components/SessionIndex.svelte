<!--
  The session index: every scope's sessions beside whatever is in view.

  Sessions are listed newest first, with automated sessions (schedule runs,
  workflow workers, delegated children) nested beneath the conversation or
  schedule that caused them. Each group collapses behind a disclosure showing
  its count and its latest run's state; schedule groups start collapsed, and
  the choice is remembered per group. The topic filter narrows the list and
  nothing else: it never opens a topic or touches a session's working context.
  The archived view lists what the inactivity sweep has hidden, so an old
  session is found and resumed from here, never by an identifier.

  The list is live: it listens on the gateway's signal channel and reads the
  list again when the gateway says a session changed.
-->
<script lang="ts">
  import { onMount, untrack } from "svelte";
  import Icon from "./Icon.svelte";
  import { listRecentSessions } from "../api/sessions";
  import { sessionInTrouble, sessionOutcomeLabel } from "../session-outcome";
  import { watchSessionList } from "../gateway-signal-updates";
  import type { WorkSurfaceChannel } from "../api/work-surface";
  import { messagePreview } from "../message-preview";
  import { openedWords, originLabel, workedRun } from "../session-origin-label";
  import { relativeTime } from "../utils/relative-time";
  import type { RecentSession } from "../protocol/RecentSession";
  import type { RecentSessionsEntry } from "../protocol/RecentSessionsEntry";
  import type { Topic } from "../types";

  const GROUP_EXPANDED_KEY = "swage:recent-session-groups";
  const LABEL_LIMIT = 60;

  interface Props {
    topics?: Topic[];
    // The session in view, marked in the list.
    activeSessionId?: string | null;
    // Start a session ready for its first message.
    onNewSession?: () => void;
    // Resume a session: the parent brings its topic into scope and connects.
    onSelectSession?: (id: string) => void;
    // Open the record of a workflow run that was started outside any session.
    onOpenWorkflowRun?: (id: string) => void;
    // The signal channel to listen on; tests supply a fake.
    channelFactory?: () => WorkSurfaceChannel;
  }

  let {
    topics = [], activeSessionId = null, onNewSession, onSelectSession, onOpenWorkflowRun, channelFactory,
  }: Props = $props();

  let topicFilter = $state<string | null>(null);
  let hasArchived = $state(false);
  let showArchived = $state(false);
  let entries = $state<RecentSessionsEntry[]>([]);
  let loadState = $state<"loading" | "loaded" | "error">("loading");
  let errorMessage = $state("");
  // Per-group disclosure choices, keyed by entryKey; absent means the default.
  let groupExpanded = $state<Record<string, boolean>>(readGroupExpanded());
  // A slow response for an earlier filter must not overwrite a later one.
  let loadGeneration = 0;
  let foregroundLoad: Promise<void>;

  async function load(background = false): Promise<void> {
    const generation = ++loadGeneration;
    if (!background) loadState = "loading";
    try {
      const loaded = await listRecentSessions(topicFilter, showArchived);
      if (generation !== loadGeneration) return;
      // Only an empty current list needs a second read to distinguish
      // a first visit from a return after every session was archived.
      const archived = !showArchived && loaded.length === 0
        ? await listRecentSessions(topicFilter, true)
        : [];
      if (generation !== loadGeneration) return;
      hasArchived = archived.length > 0;
      entries = loaded;
      errorMessage = "";
      loadState = "loaded";
    } catch (error) {
      if (generation !== loadGeneration) return;
      if (background && loadState === "loaded") return;
      errorMessage = error instanceof Error ? error.message : String(error);
      loadState = "error";
    }
  }

  onMount(() => {
    let mounted = true;
    foregroundLoad = load();
    const stop = watchSessionList(async () => {
      let initial: Promise<void>;
      do {
        initial = foregroundLoad;
        await initial;
      } while (initial !== foregroundLoad);
      if (mounted) await load(true);
    }, channelFactory);
    return () => {
      mounted = false;
      stop();
      loadGeneration += 1;
    };
  });

  function setFilter(topicId: string | null): void {
    topicFilter = topicId;
    filterTopicDeleted = false;
    foregroundLoad = load();
  }

  // The topic the list is filtered by can be deleted from anywhere. The
  // filter then offers it no longer, and the list goes back to every
  // topic's sessions rather than staying empty under a name that has gone.
  let filterTopicDeleted = $state(false);
  $effect(() => {
    if (topicFilter === null || topics.some((topic) => topic.id === topicFilter)) return;
    untrack(() => {
      setFilter(null);
      filterTopicDeleted = true;
    });
  });

  function toggleArchived(): void {
    showArchived = !showArchived;
    filterTopicDeleted = false;
    foregroundLoad = load();
  }

  function sourceSession(entry: RecentSessionsEntry): RecentSession | null {
    return entry.source.kind === "conversation" ? entry.source.session : null;
  }

  function entryKey(entry: RecentSessionsEntry): string {
    return entry.source.kind === "conversation"
      ? `conversation:${entry.source.session.id}`
      : `${entry.source.kind}:${entry.source.id}`;
  }

  function readGroupExpanded(): Record<string, boolean> {
    try {
      const stored: unknown = JSON.parse(localStorage.getItem(GROUP_EXPANDED_KEY) ?? "{}");
      if (stored && typeof stored === "object" && !Array.isArray(stored)) {
        return Object.fromEntries(
          Object.entries(stored).filter((pair): pair is [string, boolean] => typeof pair[1] === "boolean"),
        );
      }
    } catch {
      // Unreadable storage falls back to the defaults.
    }
    return {};
  }

  function isExpanded(entry: RecentSessionsEntry): boolean {
    if (entry.automated.length === 0) return false;
    // Folded until opened, except while one of them is at work or waiting.
    return groupExpanded[entryKey(entry)]
      ?? entry.automated.some((session) => session.has_running_turn || session.awaiting_approval || session.awaiting_answer);
  }

  function toggleGroup(entry: RecentSessionsEntry): void {
    groupExpanded = { ...groupExpanded, [entryKey(entry)]: !isExpanded(entry) };
    try {
      localStorage.setItem(GROUP_EXPANDED_KEY, JSON.stringify(groupExpanded));
    } catch {
      // The choice still holds for this visit when storage is unavailable.
    }
  }

  function groupCount(entry: RecentSessionsEntry): string {
    const count = entry.automated.length;
    const noun = entry.source.kind === "schedule" ? "run" : "automated session";
    return `${count} ${noun}${count === 1 ? "" : "s"}`;
  }

  /** Whether a worker's row has to say which run it is part of: its group is not that run's own. */
  function runApart(entry: RecentSessionsEntry, { workflow_worker: worker }: RecentSession): boolean {
    return !(entry.source.kind === "workflow_run" && entry.source.id === worker?.run_id);
  }

  function latestOutcome(entry: RecentSessionsEntry): string {
    const latest = entry.automated[0];
    if (latest.awaiting_approval || latest.awaiting_answer) return "Waiting for your answer";
    if (latest.has_running_turn) return "Running";
    const outcome = sessionOutcomeLabel(latest.latest_turn_state);
    if (outcome) return outcome;
    if (latest.latest_turn_state === "completed") return "Completed";
    return `Last run ended ${relativeTime(latest.last_activity)}`;
  }

  function hasInterruptionHistory(entry: RecentSessionsEntry): boolean {
    return entry.automated.some((session, index) => session.has_interrupted_turn && (index > 0 || session.latest_turn_state !== "interrupted"));
  }

  // A schedule's brief can run to paragraphs and paths; the heading takes its
  // first line, cut at a word boundary.
  function conciseLabel(text: string): string {
    const firstLine = text.trim().split("\n", 1)[0].trim();
    if (firstLine.length <= LABEL_LIMIT) return firstLine;
    const cut = firstLine.slice(0, LABEL_LIMIT);
    const boundary = cut.lastIndexOf(" ");
    return `${(boundary > 0 ? cut.slice(0, boundary) : cut).trimEnd()}…`;
  }

  function sourceLabel(entry: RecentSessionsEntry): string {
    switch (entry.source.kind) {
      case "conversation":
        // A worker stands alone once the conversation that started it is gone.
        return entry.source.session.workflow_worker?.label ?? messagePreview(
          entry.source.session.opening_message ?? entry.source.session.message_preview ?? "New session",
        );
      case "schedule":
        return conciseLabel(entry.source.message);
      case "workflow_run":
        return entry.source.label ?? "Workflow run";
    }
  }

  type Mark = "waiting" | "running" | "trouble" | "quiet";

  /** The one mark a row carries: what most needs the person's eye. */
  function markFor(session: RecentSession | null): Mark {
    if (!session) return "quiet";
    if (session.awaiting_approval || session.awaiting_answer) return "waiting";
    if (session.has_running_turn) return "running";
    return sessionInTrouble(session.latest_turn_state) ? "trouble" : "quiet";
  }

  function stateWords(session: RecentSession): string | null {
    if (session.awaiting_approval || session.awaiting_answer) return "Waiting for your answer";
    if (session.has_running_turn) return "Running";
    return sessionOutcomeLabel(session.latest_turn_state);
  }

  function openSource(entry: RecentSessionsEntry): void {
    if (entry.source.kind === "conversation") {
      onSelectSession?.(entry.source.session.id);
    } else if (entry.source.kind === "workflow_run") {
      onOpenWorkflowRun?.(entry.source.id);
    }
  }
</script>

{#snippet partOf(session: RecentSession)}
  {#if session.workflow_worker}
    {@const run = `Part of ${workedRun(session.workflow_worker)}`}
    <span class="part-of" title={run}>{run}</span>
  {/if}
{/snippet}

<section class="session-index" aria-label={showArchived ? "Archived sessions" : "Sessions"}>
  <header class="index-head">
    <h2>{showArchived ? "Archived" : "Sessions"}</h2>
    <button type="button" class="btn primary reactive new-session" onclick={() => onNewSession?.()}>
      <span>New session</span><Icon name="plus" />
    </button>
    <div class="filters">
      <select
        class="input topic-filter"
        aria-label="Show sessions from"
        value={topicFilter ?? ""}
        onchange={(event) => setFilter(event.currentTarget.value || null)}
      >
        <option value="">All topics</option>
        {#each topics as topic (topic.id)}
          <option value={topic.id}>{topic.name}</option>
        {/each}
      </select>
      <button type="button" class="text-btn" aria-pressed={showArchived} onclick={toggleArchived}>
        {showArchived ? "Show current" : "Show archived"}
      </button>
    </div>
  </header>

  <div class="index-body">
    {#if filterTopicDeleted}
      <p class="state" role="status">That topic was deleted. Showing sessions from all topics.</p>
    {/if}
    {#if loadState === "loading"}
      <p class="state" role="status">Loading sessions…</p>
    {:else if loadState === "error"}
      <p class="state error" role="alert">Could not load sessions: {errorMessage}</p>
    {:else if entries.length === 0}
      <p class="state">
        {#if showArchived}
          Nothing has been archived.
        {:else if hasArchived}
          {topicFilter ? "All sessions in this topic are archived." : "All sessions are archived."}
          Choose Show archived to see them.
        {:else if topicFilter}
          No sessions in this topic yet.
        {:else}
          No sessions yet. Your first message starts one.
        {/if}
      </p>
    {:else}
      <ul class="entries">
        {#each entries as entry (entryKey(entry))}
          {@const session = sourceSession(entry)}
          {@const mark = markFor(session)}
          {@const words = session ? stateWords(session) : null}
          <li class="entry" class:archived={session?.archived_at != null}>
            <button
              type="button"
              class="row reactive pressable"
              aria-current={session && session.id === activeSessionId ? "true" : undefined}
              title={entry.source.kind === "schedule" ? entry.source.message : undefined}
              aria-expanded={entry.source.kind === "schedule" ? isExpanded(entry) : undefined}
              disabled={entry.source.kind === "schedule" && entry.automated.length === 0}
              onclick={() => (entry.source.kind === "schedule" ? toggleGroup(entry) : openSource(entry))}
            >
              <span class="mark {mark}" aria-hidden="true"></span>
              <span class="row-text">
                <span class="preview">{sourceLabel(entry)}</span>
                {#if session}{@render partOf(session)}{/if}
                {#if entry.source.kind === "workflow_run" && entry.source.given}
                  <span class="part-of" title={entry.source.given}>{entry.source.given}</span>
                {/if}
                <span class="meta">
                  {#if session}
                    <span class="topic-label" title={session.topic_name}>{session.topic_name}</span>
                    {#if session.workflow_worker}<span>{openedWords(session)}</span>{/if}
                  {:else if entry.source.kind === "schedule"}
                    <span>Schedule</span>
                  {:else}
                    <span>Workflow run</span>
                  {/if}
                  {#if words}<span class="state-words {mark}">{words}</span>{/if}
                  <span class="timestamp">{relativeTime(entry.last_activity)}</span>
                </span>
              </span>
            </button>

            {#if entry.automated.length > 0}
              <button
                type="button"
                class="group-summary"
                aria-expanded={isExpanded(entry)}
                onclick={() => toggleGroup(entry)}
              >
                <span class="disclosure" class:open={isExpanded(entry)} aria-hidden="true"><Icon name="chevron" size={0.6875} /></span>
                <span>{groupCount(entry)} · {latestOutcome(entry)}{hasInterruptionHistory(entry) ? " · earlier run interrupted" : ""}</span>
              </button>
            {/if}

            {#if entry.automated.length > 0 && isExpanded(entry)}
              <ul class="automated" aria-label="Automated sessions">
                {#each entry.automated as automated (automated.id)}
                  {@const automatedMark = markFor(automated)}
                  {@const automatedWords = stateWords(automated)}
                  <li>
                    <button
                      type="button"
                      class="row nested reactive pressable"
                      aria-current={automated.id === activeSessionId ? "true" : undefined}
                      onclick={() => onSelectSession?.(automated.id)}
                    >
                      <span class="mark {automatedMark}" aria-hidden="true"></span>
                      <span class="row-text">
                        <span class="preview">{automated.workflow_worker?.label ?? messagePreview(automated.message_preview ?? originLabel(automated))}</span>
                        {#if runApart(entry, automated)}{@render partOf(automated)}{/if}
                        <span class="meta">
                          <span>{openedWords(automated)}</span>
                          {#if automatedWords}<span class="state-words {automatedMark}">{automatedWords}</span>{/if}
                          <span class="timestamp">{relativeTime(automated.last_activity)}</span>
                        </span>
                      </span>
                    </button>
                  </li>
                {/each}
              </ul>
            {/if}
          </li>
        {/each}
      </ul>
    {/if}
  </div>
</section>

<style>
  .session-index {
    display: flex;
    flex-direction: column;
    height: 100%;
    min-height: 0;
  }

  .index-head {
    display: grid;
    gap: var(--space-3);
    padding: var(--space-4) var(--space-4) var(--space-3);
    border-bottom: var(--rule);
    background: var(--ground);
  }

  h2 {
    font-size: var(--font-title-2);
  }

  .new-session {
    width: 100%;
    justify-content: space-between;
  }

  .filters {
    display: flex;
    align-items: center;
    gap: var(--space-3);
  }

  .topic-filter {
    flex: 1;
    min-width: 0;
  }

  .index-body {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
  }

  .state {
    padding: var(--space-4);
    color: var(--ink-mute);
    font-size: var(--font-body-sm);
    background: var(--ground);
  }

  .state.error {
    color: var(--error);
  }

  .entries,
  .automated {
    list-style: none;
  }

  /* Each row is solid; under the last one the background field shows. */
  .entry {
    border-bottom: var(--rule);
    background: var(--ground);
  }

  .entry.archived .preview {
    color: var(--ink-soft);
  }

  .row {
    display: grid;
    grid-template-columns: 0.5rem minmax(0, 1fr);
    align-items: start;
    gap: var(--space-3);
    width: 100%;
    padding: var(--space-3) var(--space-4);
    text-align: left;
    transition: background 0.15s;
  }

  .row:hover:not(:disabled) {
    background: var(--surface);
  }

  .row[aria-current="true"] {
    background: var(--surface-2);
    box-shadow: inset 2px 0 0 var(--accent);
  }

  .row:disabled {
    cursor: default;
  }

  .row.nested {
    padding-left: calc(var(--space-4) + var(--space-4));
  }

  .row-text {
    display: grid;
    gap: 0.2rem;
    min-width: 0;
  }

  .preview {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-size: var(--font-body-sm);
    font-weight: 500;
    color: var(--ink);
  }

  .nested .preview {
    font-weight: 400;
  }

  .meta {
    display: flex;
    flex-wrap: wrap;
    gap: 0 var(--space-2);
    font-size: var(--font-label-sm);
    color: var(--ink-mute);
  }

  .part-of {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-size: var(--font-label-sm);
    color: var(--ink-soft);
  }

  .topic-label {
    max-width: 9rem;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .state-words.waiting { color: var(--warning); }
  .state-words.running { color: var(--accent-text); }
  .state-words.trouble { color: var(--error); }

  .timestamp {
    margin-left: auto;
    font-variant-numeric: tabular-nums;
  }

  /* The one mark a row carries. Shape differs with state, so it never rests on colour alone. */
  .mark {
    width: 0.4375rem;
    height: 0.4375rem;
    margin-top: 0.4rem;
    background: var(--ink-faint);
  }

  .mark.waiting {
    background: none;
    border: 1.5px solid var(--warning);
    border-radius: 50%;
  }

  .mark.running {
    position: relative;
    background: var(--accent);
    border-radius: 50%;
  }

  .mark.running::after {
    content: "";
    position: absolute;
    inset: -1px;
    border: 1px solid var(--accent);
    border-radius: 50%;
    animation: ring 2.6s ease-out infinite;
  }

  .mark.trouble {
    background: var(--error);
    rotate: 45deg;
  }

  @keyframes ring {
    from { scale: 1; opacity: 0.9; }
    to { scale: 2.8; opacity: 0; }
  }

  .group-summary {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    width: 100%;
    padding: 0 var(--space-4) var(--space-2) calc(var(--space-4) + 0.5rem + var(--space-3));
    text-align: left;
    font-size: var(--font-label-sm);
    color: var(--ink-mute);
  }

  .group-summary:hover {
    color: var(--ink);
  }

  .disclosure {
    display: inline-grid;
    transition: rotate 0.2s var(--ease-out);
  }

  .disclosure.open {
    rotate: 90deg;
  }

  .automated {
    border-top: var(--rule);
  }

  .automated li + li {
    border-top: var(--rule);
  }
</style>
