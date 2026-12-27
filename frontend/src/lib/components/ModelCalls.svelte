<!--
  The model calls a session caused, read from the local audit trail: the
  session's own and those of the agents, workflow runs and memory passes it
  set going, each with what it was for. With no session named, the calls
  that belong to none. Where a turn among them ran in an installed program,
  which sends its own requests, the page says its calls are missing and what
  the program reported of them. Nothing here can be changed.
-->
<script lang="ts">
  import { untrack } from "svelte";
  import { conversationPath, modelCallsPath } from "../router";
  import { momentWords } from "../schedule-words";
  import { originLabel } from "../session-origin-label";
  import { cachedInputWords, cacheVerdictWords, costWords, programTurnsWords, purposeWords, tokenCount } from "../model-call-words";
  import { fetchAuditEvents, fetchModelCalls } from "../api/operator";
  import { ApiError } from "../api/error";
  import type { ModelCallCursor } from "../protocol/ModelCallCursor";
  import type { ModelCallSession } from "../protocol/ModelCallSession";
  import type { ModelCallTotals } from "../protocol/ModelCallTotals";
  import type { ModelCallView } from "../protocol/ModelCallView";
  import type { ProgramTurnCalls } from "../protocol/ProgramTurnCalls";

  let { sessionId = null, onNavigate }: {
    // The session whose calls the address asks for; null asks for the calls
    // of no session.
    sessionId?: string | null;
    onNavigate?: (path: string) => void;
  } = $props();

  const PAGE = 100;
  const UNREADABLE = "Could not load model calls.";

  let sessionField = $state("");
  // Whose calls are shown: a session's, or with null those of no session.
  let scope = $state<string | null>(null);
  let calls = $state<ModelCallView[]>([]);
  let sessions = $state<ModelCallSession[]>([]);
  let totals = $state<ModelCallTotals | null>(null);
  // Turns among those sessions whose calls no list holds: they ran in an
  // installed program, which sends its own requests.
  let programTurns = $state<ProgramTurnCalls[]>([]);
  let nextCursor = $state<ModelCallCursor | null>(null);
  let errorMessage = $state<string | null>(null);
  let loaded = $state(false);
  // Everything recorded for the calls a person opened, by call.
  let recorded = $state<Record<string, { state: "reading" } | { state: "failed" } | { state: "read"; text: string }>>({});
  // Counts the reads asked for, so an answer to an earlier one is dropped.
  let asked = 0;
  // Whether the page of older calls after `nextCursor` is being read: a
  // second read of it would add the same calls twice.
  let readingOlder = $state(false);

  const sessionsById = $derived(new Map(sessions.map((session) => [session.id, session])));

  function failureWords(error: unknown): string {
    if (error instanceof ApiError && error.status === 404) return "No session has that id.";
    if (error instanceof ApiError && error.status === 422) return "That is not a session id.";
    return error instanceof Error ? error.message : UNREADABLE;
  }

  async function show(next: string | null): Promise<void> {
    const request = ++asked;
    scope = next;
    sessionField = next ?? "";
    errorMessage = null;
    loaded = false;
    readingOlder = false;
    recorded = {};
    try {
      const page = await fetchModelCalls({ sessionId: next ?? undefined, limit: PAGE });
      if (request !== asked) return;
      calls = page.calls;
      sessions = page.sessions;
      totals = page.totals;
      programTurns = page.program_turns;
      nextCursor = page.next_cursor ?? null;
    } catch (error) {
      if (request !== asked) return;
      calls = [];
      sessions = [];
      totals = null;
      programTurns = [];
      nextCursor = null;
      errorMessage = failureWords(error);
    } finally {
      if (request === asked) loaded = true;
    }
  }

  async function showOlder(): Promise<void> {
    if (!nextCursor || readingOlder) return;
    const request = asked;
    errorMessage = null;
    readingOlder = true;
    try {
      const page = await fetchModelCalls({ sessionId: scope ?? undefined, before: nextCursor, limit: PAGE });
      if (request !== asked) return;
      calls = [...calls, ...page.calls];
      // An older call can be recorded under a session no newer one was.
      sessions = [...sessions, ...page.sessions.filter((session) => !sessionsById.has(session.id))];
      totals = page.totals;
      programTurns = page.program_turns;
      nextCursor = page.next_cursor ?? null;
    } catch (error) {
      if (request !== asked) return;
      errorMessage = failureWords(error);
    } finally {
      if (request === asked) readingOlder = false;
    }
  }

  // A call's `completion` event holds everything the model was sent and
  // everything it returned; the event and the call share their id.
  async function toggleRecorded(call: ModelCallView): Promise<void> {
    if (recorded[call.id]) {
      recorded = Object.fromEntries(Object.entries(recorded).filter(([id]) => id !== call.id));
      return;
    }
    recorded = { ...recorded, [call.id]: { state: "reading" } };
    try {
      const page = await fetchAuditEvents({ entityKind: "completion", entityId: call.id, eventKind: "completion", limit: 1 });
      if (!recorded[call.id]) return;
      const event = page.events[0];
      recorded = {
        ...recorded,
        [call.id]: event ? { state: "read", text: JSON.stringify(event.metadata, null, 2) } : { state: "failed" },
      };
    } catch {
      if (recorded[call.id]) recorded = { ...recorded, [call.id]: { state: "failed" } };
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

  function askFor(event: SubmitEvent): void {
    event.preventDefault();
    const next = sessionField.trim() || null;
    void show(next);
    onNavigate?.(modelCallsPath(next));
  }

  // The address names whose calls to show: read them when the page opens
  // and whenever the address comes to name another session.
  $effect(() => {
    const addressed = sessionId;
    untrack(() => {
      if (asked === 0 || addressed !== scope) void show(addressed);
    });
  });
</script>

<section class="model-calls" aria-label="Model calls">
  <p class="lead">
    Every model call caused by a session — including its delegated agents, workflow runs and memory
    passes. Leave the session ID blank to view calls outside any session.
  </p>
  <form class="filters" aria-label="Filter model calls by session" onsubmit={askFor}>
    <label>
      <span>Session ID</span>
      <input class="input mono" bind:value={sessionField} placeholder="Leave blank for calls outside a session" spellcheck="false" />
    </label>
    <button type="submit" class="btn small">Show calls</button>
  </form>

  {#if errorMessage}
    <p class="notice error" role="alert"><span>{errorMessage}</span></p>
  {/if}
  {#if !loaded}
    <p class="quiet" aria-live="polite">Loading model calls…</p>
  {:else if totals}
    <p class="whose">
      {#if scope}
        <span>Caused by session <span class="mono">{scope}</span></span>
        <a href={conversationPath(scope)} onclick={follow}>Open session</a>
      {:else}
        <span>Calls outside any session</span>
      {/if}
    </p>
    {#if programTurns.length > 0}
      <div class="not-listed" role="note" aria-label="Model calls this list cannot show">
        {#each programTurns as turns (`${turns.program ?? ""}/${turns.provider_id ?? ""}`)}
          {@const words = programTurnsWords(turns)}
          <p>{words.missing} {words.reported}</p>
        {/each}
      </div>
    {/if}
    {#if calls.length === 0}
      <p class="quiet">
        {#if !scope}
          No model calls outside a session.
        {:else if programTurns.length > 0}
          Swage made no direct model calls for this session.
        {:else}
          No model calls for this session.
        {/if}
      </p>
    {:else}
      {@const totalCached = cachedInputWords(totals.cache_read_tokens, totals.cache_write_tokens)}
      <p class="totals" aria-label="Call totals">
        <span>{tokenCount(totals.calls)} {totals.calls === 1 ? "call" : "calls"}</span>
        {#if totals.input_tokens != null || totals.output_tokens != null || totalCached}
          <span>Reported usage only</span>
        {/if}
        {#if totals.input_tokens != null || totals.output_tokens != null}
          <span>{totals.input_tokens != null ? `${tokenCount(totals.input_tokens)} tokens in` : "Tokens in not reported"}</span>
          <span>{totals.output_tokens != null ? `${tokenCount(totals.output_tokens)} out` : "out not reported"}</span>
        {:else}
          <span>Tokens not reported</span>
        {/if}
        <span>{totalCached ?? "Cache not reported"}</span>
      </p>
      <div class="prose-tables calls-table">
        <table>
          <thead>
            <tr>
              <th scope="col">When</th>
              <th scope="col">Session</th>
              <th scope="col">Purpose</th>
              <th scope="col">Model</th>
              <th scope="col">Tokens</th>
              <th scope="col">Prompt cache</th>
              <th scope="col">Cost</th>
              <th scope="col">Outcome</th>
              <th scope="col">Record</th>
            </tr>
          </thead>
          <tbody>
            {#each calls as call (call.id)}
              {@const session = call.session_id ? sessionsById.get(call.session_id) : undefined}
              {@const cached = cachedInputWords(call.cache_read_tokens, call.cache_write_tokens)}
              {@const opened = recorded[call.id]}
              <tr class="call">
                <td><time datetime={call.ended_at}>{momentWords(call.ended_at)}</time></td>
                <td>
                  {#if !call.session_id}
                    No session
                  {:else if call.session_id === scope}
                    This session
                  {:else}
                    <a href={conversationPath(call.session_id)} onclick={follow}>
                      {session ? `${originLabel(session)} · ${session.agent_id}` : call.session_id}
                    </a>
                  {/if}
                </td>
                <td class:unsaid={!call.purpose}>{purposeWords(call.purpose)}</td>
                <td class="mono">{call.model}</td>
                <td>
                  {#if call.input_tokens != null && call.output_tokens != null}
                    {tokenCount(call.input_tokens)} in, {tokenCount(call.output_tokens)} out
                  {:else if call.input_tokens != null}
                    {tokenCount(call.input_tokens)} in, out not reported
                  {:else if call.output_tokens != null}
                    in not reported, {tokenCount(call.output_tokens)} out
                  {:else}
                    <span class="unsaid">Not reported</span>
                  {/if}
                </td>
                <td>
                  {#if call.cache_verdict}<div>{cacheVerdictWords(call.cache_verdict)}</div>{/if}
                  {#if cached}<div>{cached}</div>{/if}
                  {#if !call.cache_verdict && !cached}<span class="unsaid">Not reported</span>{/if}
                </td>
                <td>
                  {#if call.cost_microcents != null}
                    {costWords(call.cost_microcents)}
                  {:else}
                    <span class="unsaid">No price</span>
                  {/if}
                </td>
                <td>{call.outcome}</td>
                <td>
                  <button type="button" class="text-btn" aria-expanded={Boolean(opened)} onclick={() => void toggleRecorded(call)}>
                    {opened ? "Close" : "View record"}
                  </button>
                </td>
              </tr>
              {#if opened}
                <tr class="recorded">
                  <td colspan="9">
                    {#if opened.state === "reading"}
                      <p class="quiet" aria-live="polite">Loading call record…</p>
                    {:else if opened.state === "failed"}
                      <p class="notice error" role="alert"><span>Could not load call record.</span></p>
                    {:else}
                      <pre>{opened.text}</pre>
                    {/if}
                  </td>
                </tr>
              {/if}
            {/each}
          </tbody>
        </table>
      </div>
      {#if nextCursor}
        <button type="button" class="btn small older" disabled={readingOlder} onclick={() => void showOlder()}>Show older calls</button>
      {/if}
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
    width: 22rem;
    max-width: 100%;
  }

  .whose,
  .totals {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: var(--space-1) var(--space-3);
    font-size: var(--font-body-sm);
  }

  .whose {
    color: var(--ink);
    font-weight: 500;
  }

  .totals {
    padding-top: var(--space-1);
    color: var(--ink-mute);
    font-variant-numeric: tabular-nums;
  }

  .not-listed {
    max-width: var(--measure);
    margin-top: var(--space-3);
    padding: var(--space-2) var(--space-3);
    border-left: 2px solid var(--ink-faint);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  .not-listed p + p {
    margin-top: var(--space-2);
  }

  .calls-table {
    overflow-x: auto;
    font-size: var(--font-body-sm);
  }

  .mono {
    font-family: var(--font-mono);
    overflow-wrap: anywhere;
  }

  time {
    color: var(--ink-soft);
    white-space: nowrap;
  }

  .unsaid {
    color: var(--ink-mute);
  }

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

  pre {
    max-height: 24rem;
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

  .older {
    margin-top: var(--space-4);
  }
</style>
