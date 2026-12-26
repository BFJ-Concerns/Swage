<!--
  The record of what was done, read from the local audit trail: every event,
  the model calls a session caused, each change to a setting, which variant
  was chosen where, and the context each turn was given. Nothing here can be
  changed.
-->
<script lang="ts">
  import { untrack } from "svelte";
  import { conversationPath, type ModelCallsAddress } from "../router";
  import { momentWords } from "../schedule-words";
  import { fetchAuditEvents, fetchOperatorHistory } from "../api/operator";
  import type { OperatorHistoryResponse } from "../protocol/OperatorHistoryResponse";
  import type { AuditEventView } from "../protocol/AuditEventView";
  import type { AuditEventCursor } from "../protocol/AuditEventCursor";
  import ModelCalls from "./ModelCalls.svelte";
  import TurnContextInspectorTrigger from "./TurnContextInspectorTrigger.svelte";

  let { onNavigate, modelCalls = null }: {
    onNavigate?: (path: string) => void;
    // Set when the address asks for model calls, and whose.
    modelCalls?: ModelCallsAddress | null;
  } = $props();

  type RecordView = "events" | "calls" | "settings" | "variants" | "context";
  const VIEWS: readonly { id: RecordView; label: string }[] = [
    { id: "events", label: "Events" },
    { id: "calls", label: "Model calls" },
    { id: "settings", label: "Setting changes" },
    { id: "variants", label: "Variants chosen" },
    { id: "context", label: "Turn context" },
  ];
  let view = $state<RecordView>(untrack(() => (modelCalls ? "calls" : "events")));

  // An address that asks for model calls opens their view.
  $effect(() => {
    if (modelCalls) view = "calls";
  });

  let history = $state<OperatorHistoryResponse | null>(null);
  let historyRequested = false;
  let errorMessage = $state<string | null>(null);
  let inspectorTarget: HTMLDivElement | undefined = $state();

  // The audit record itself: every event kind the record holds, read by
  // the filters the person sets and paged older through the cursor.
  const AUDIT_PAGE = 50;
  let auditSessionId = $state("");
  let auditEntityKind = $state("");
  let auditEntityId = $state("");
  let auditEventKind = $state("");
  let auditEvents = $state<AuditEventView[]>([]);
  let auditNextCursor = $state<AuditEventCursor | null>(null);
  let auditError = $state<string | null>(null);
  let auditLoaded = $state(false);
  let auditRequested = false;

  function formatState(state: unknown): string {
    return JSON.stringify(state, null, 2);
  }

  function isRecord(value: unknown): value is Record<string, unknown> {
    return typeof value === "object" && value !== null && !Array.isArray(value);
  }

  // A recorded value as it stood; a setting held unset, or absent on that
  // side of the change, is recorded as null.
  function formatValue(value: unknown, path: string[]): string {
    if (value == null) return "unset";
    if (path.length === 1 && path[0] === "default_model_automatic" && typeof value === "boolean") {
      return value ? "Chosen by Swage" : "Chosen by you";
    }
    return JSON.stringify(value);
  }

  // What a tool call or completion gave back, as the text it was, rather
  // than escaped inside the event's JSON detail.
  function returnedText({ event_kind, metadata }: AuditEventView): string | null {
    if (!isRecord(metadata)) return null;
    if (event_kind === "tool_call") {
      return typeof metadata.result === "string" ? metadata.result : null;
    }
    if (event_kind !== "completion") return null;
    const parts: string[] = [];
    if (typeof metadata.content === "string" && metadata.content) parts.push(metadata.content);
    if (Array.isArray(metadata.tool_calls) && metadata.tool_calls.length > 0) {
      parts.push(formatState(metadata.tool_calls));
    }
    return parts.length > 0 ? parts.join("\n\n") : null;
  }

  function auditFilter(before?: AuditEventCursor) {
    return {
      sessionId: auditSessionId.trim() || undefined,
      entityKind: auditEntityKind.trim() || undefined,
      entityId: auditEntityId.trim() || undefined,
      eventKind: auditEventKind.trim() || undefined,
      before,
      limit: AUDIT_PAGE,
    };
  }

  async function loadAudit(): Promise<void> {
    auditError = null;
    try {
      const page = await fetchAuditEvents(auditFilter());
      auditEvents = page.events;
      auditNextCursor = page.next_cursor ?? null;
    } catch (error) {
      auditError = error instanceof Error ? error.message : "The events could not be read.";
    } finally {
      auditLoaded = true;
    }
  }

  async function loadOlderAudit(): Promise<void> {
    if (!auditNextCursor) return;
    auditError = null;
    try {
      const page = await fetchAuditEvents(auditFilter(auditNextCursor));
      auditEvents = [...auditEvents, ...page.events];
      auditNextCursor = page.next_cursor ?? null;
    } catch (error) {
      auditError = error instanceof Error ? error.message : "The events could not be read.";
    }
  }

  function follow(event: MouseEvent): void {
    if (!onNavigate || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey || event.button !== 0) return;
    const path = (event.currentTarget as HTMLAnchorElement).getAttribute("href");
    if (path) {
      event.preventDefault();
      onNavigate(path);
    }
  }

  async function loadHistory(): Promise<void> {
    errorMessage = null;
    try {
      history = await fetchOperatorHistory();
    } catch (error) {
      errorMessage = error instanceof Error ? error.message : "The record could not be read.";
    }
  }

  // Read each view's data only when that view is opened, so opening Model
  // calls never waits on the audit stream or operator history.
  $effect(() => {
    const active = view;
    untrack(() => {
      if (active === "events" && !auditRequested) {
        auditRequested = true;
        void loadAudit();
      } else if ((active === "settings" || active === "variants" || active === "context") && !historyRequested) {
        historyRequested = true;
        void loadHistory();
      }
    });
  });
</script>

{#snippet sessionLink(sessionId: string | null | undefined)}
  {#if sessionId}
    <a href={conversationPath(sessionId)} onclick={follow}>Open the session</a>
  {/if}
{/snippet}

<section class="record" aria-label="Record">
  <div class="segmented" role="group" aria-label="Which record">
    {#each VIEWS as entry (entry.id)}
      <button type="button" aria-pressed={view === entry.id} onclick={() => (view = entry.id)}>{entry.label}</button>
    {/each}
  </div>

  {#if view === "events"}
    <p class="lead">Every event in the local audit trail, newest first.</p>
    <form
      class="filters"
      aria-label="Narrow the events"
      onsubmit={(event) => {
        event.preventDefault();
        void loadAudit();
      }}
    >
      <label><span>Session id</span><input class="input mono" bind:value={auditSessionId} spellcheck="false" /></label>
      <label><span>Kind of thing</span><input class="input mono" bind:value={auditEntityKind} placeholder="turn, surface" spellcheck="false" /></label>
      <label><span>Its id</span><input class="input mono" bind:value={auditEntityId} spellcheck="false" /></label>
      <label><span>Kind of event</span><input class="input mono" bind:value={auditEventKind} placeholder="tool_call, completion" spellcheck="false" /></label>
      <button type="submit" class="btn small">Show matching</button>
    </form>
    {#if auditError}
      <p class="notice error" role="alert"><span>{auditError}</span></p>
    {:else if !auditLoaded}
      <p class="quiet" aria-live="polite">Reading the events…</p>
    {:else if auditEvents.length === 0}
      <p class="quiet">No event matches.</p>
    {:else}
      <ul class="ruled-list">
        {#each auditEvents as event (event.id)}
          {@const returned = returnedText(event)}
          {@const error = event.event_kind === "completion" && isRecord(event.metadata)
            && typeof event.metadata.error === "string" ? event.metadata.error : null}
          <li class="entry audit-entry">
            <div class="entry-head">
              <span class="kind">{event.event_kind}</span>
              <span class="what">{event.summary}</span>
              <time datetime={event.created_at}>{momentWords(event.created_at)}</time>
            </div>
            <p class="entry-meta">
              <span>{event.entity_kind} <span class="mono">{event.entity_id}</span></span>
              {@render sessionLink(event.session_id)}
            </p>
            {#if error}
              <p class="entry-error">{error}</p>
            {/if}
            {#if returned !== null}
              <details class="returned">
                <summary>What it returned</summary>
                <pre>{returned}</pre>
              </details>
            {/if}
            <details>
              <summary>Everything recorded</summary>
              <pre>{formatState(event.metadata)}</pre>
            </details>
          </li>
        {/each}
      </ul>
      {#if auditNextCursor}
        <button type="button" class="btn small older" onclick={() => void loadOlderAudit()}>Show older events</button>
      {/if}
    {/if}
  {:else if view === "calls"}
    <ModelCalls sessionId={modelCalls?.sessionId ?? null} {onNavigate} />
  {:else if errorMessage}
    <p class="notice error" role="alert"><span>{errorMessage}</span></p>
  {:else if !history}
    <p class="quiet" aria-live="polite">Reading the record…</p>
  {:else if view === "settings"}
    <p class="lead">Each change to a setting, with what it was before and after.</p>
    {#if history.configuration_changes.length === 0}
      <p class="quiet">No setting has been changed.</p>
    {:else}
      <ul class="ruled-list">
        {#each history.configuration_changes as event (event.id)}
          <li class="entry configuration-entry">
            <div class="entry-head">
              <span class="kind">{event.action}</span>
              <span class="what">{event.resource_kind} <span class="mono">{event.resource_id}</span></span>
              <time datetime={event.recorded_at}>{momentWords(event.recorded_at)}</time>
            </div>
            <p class="entry-meta">
              <span>Changed through {event.source}</span>
              {@render sessionLink(event.session_id)}
            </p>
            {#if event.changes.length === 0}
              <p class="quiet">Nothing differs between the two recorded states.</p>
            {:else}
              <table class="changed-fields prose-tables">
                <thead><tr><th scope="col">Setting</th><th scope="col">Before</th><th scope="col">After</th></tr></thead>
                <tbody>
                  {#each event.changes as change (JSON.stringify(change.path))}
                    <tr><th scope="row">{change.label}</th><td>{formatValue(change.prior, change.path)}</td><td>{formatValue(change.new, change.path)}</td></tr>
                  {/each}
                </tbody>
              </table>
            {/if}
            <details>
              <summary>The whole state before and after</summary>
              <div class="state-grid">
                <section><h4>Before</h4><pre>{formatState(event.prior_state)}</pre></section>
                <section><h4>After</h4><pre>{formatState(event.new_state)}</pre></section>
              </div>
            </details>
          </li>
        {/each}
      </ul>
    {/if}
  {:else if view === "variants"}
    <p class="lead">Where one of several ways of doing something was chosen for a session or a turn, and why.</p>
    {#if history.variant_selections.length === 0}
      <p class="quiet">No variant has been chosen.</p>
    {:else}
      <ul class="ruled-list">
        {#each history.variant_selections as event (event.id)}
          <li class="entry variant-entry">
            <div class="entry-head">
              <span class="kind">{event.variant}</span>
              <span class="what">{event.location_id}</span>
              <time datetime={event.recorded_at}>{momentWords(event.recorded_at)}</time>
            </div>
            <p class="entry-meta">
              <span>{event.reason}</span>
              {#if event.turn_id}<span>turn <span class="mono">{event.turn_id}</span></span>{/if}
              {@render sessionLink(event.session_id)}
            </p>
          </li>
        {/each}
      </ul>
    {/if}
  {:else}
    <p class="lead">What each turn was given to work from: the prompts, history and tools put in front of the model.</p>
    {#if history.assembly_reports.length === 0}
      <p class="quiet">No turn context has been recorded.</p>
    {:else}
      <ul class="ruled-list">
        {#each history.assembly_reports as entry (entry.turn_id)}
          <li class="entry assembly-entry">
            <div class="entry-head">
              <span class="kind">{entry.assembly_name}</span>
              <span class="what">turn <span class="mono">{entry.turn_id}</span></span>
              <time datetime={entry.recorded_at}>{momentWords(entry.recorded_at)}</time>
            </div>
            <p class="entry-meta">
              {@render sessionLink(entry.session_id)}
              <TurnContextInspectorTrigger
                turnId={entry.turn_id}
                label="Read the turn context"
                presentation="history"
                {inspectorTarget}
              />
            </p>
          </li>
        {/each}
      </ul>
      <div class="turn-context-inspector-outlet" bind:this={inspectorTarget}></div>
    {/if}
  {/if}
</section>

<style>
  .lead {
    max-width: var(--measure);
    padding: var(--space-4) 0 var(--space-3);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  .quiet {
    padding: var(--space-3) 0;
    color: var(--ink-mute);
    font-size: var(--font-body-sm);
  }

  .filters {
    display: flex;
    flex-wrap: wrap;
    align-items: flex-end;
    gap: var(--space-3);
    padding-bottom: var(--space-4);
  }

  .filters label {
    display: grid;
    gap: var(--space-1);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .filters .input {
    width: 11rem;
  }

  .entry {
    display: grid;
    gap: var(--space-1);
    min-width: 0;
    padding: var(--space-3) 0;
  }

  .entry-head {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: var(--space-1) var(--space-3);
  }

  .kind {
    color: var(--ink-mute);
    font-family: var(--font-mono);
    font-size: var(--font-label-md);
  }

  .what {
    flex: 1;
    min-width: 0;
    color: var(--ink);
    font-size: var(--font-body-sm);
    font-weight: 500;
    overflow-wrap: anywhere;
  }

  time {
    flex: none;
    color: var(--ink-mute);
    font-size: var(--font-label-md);
    font-variant-numeric: tabular-nums;
  }

  .entry-meta {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-1) var(--space-3);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .mono {
    font-family: var(--font-mono);
    overflow-wrap: anywhere;
  }

  .entry-error {
    color: var(--error);
    font-size: var(--font-body-sm);
  }

  /* A link on every row: quiet until it is pointed at. */
  a {
    color: var(--ink-soft);
    text-decoration: underline;
    text-decoration-color: var(--ink-faint);
    text-underline-offset: 0.15em;
  }

  a:hover {
    color: var(--accent-text);
    text-decoration-color: currentColor;
  }

  details summary {
    width: fit-content;
    color: var(--ink-soft);
    font-size: var(--font-label-md);
    cursor: pointer;
  }

  details summary:hover {
    color: var(--ink);
  }

  pre {
    max-height: 24rem;
    margin-top: var(--space-2);
    padding: var(--space-3);
    overflow: auto;
    border-left: 2px solid var(--ink-faint);
    background: var(--surface);
    color: var(--ink-soft);
    font-family: var(--font-mono);
    font-size: var(--font-label-md);
    line-height: 1.5;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  .changed-fields {
    max-width: 48rem;
    font-size: var(--font-body-sm);
  }

  .changed-fields td,
  .changed-fields tbody th {
    font-weight: 400;
    overflow-wrap: anywhere;
  }

  .state-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: var(--space-4);
  }

  h4 {
    padding-top: var(--space-2);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
    font-weight: 500;
  }

  .older {
    margin-top: var(--space-4);
  }

  @media (max-width: 760px) {
    .state-grid {
      grid-template-columns: minmax(0, 1fr);
    }
  }
</style>
