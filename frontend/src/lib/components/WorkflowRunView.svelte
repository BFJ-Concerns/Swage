<!--
  A workflow run's own surface: what the run was, how it ended, where every
  worker it dispatched stood at that moment, and — for a run that never
  returned — the completed work still recoverable from it.

  A failed run also shows its handover: the call it failed in, with a link to
  the worker's own conversation, and the events that were waiting.

  A run still going says so; the account appears only once the run has ended,
  because it is the record of an ending rather than a progress reading.
-->
<script lang="ts">
  import { cancelWorkflowRun } from "../api/workflow-runs";
  import { describeRedispatchCause } from "../run-attempts";
  import { formatRunTime } from "../run-times";
  import { conversationPath } from "../router";
  import type { WorkflowRunDetailResponse } from "../protocol/WorkflowRunDetailResponse";
  import type { WorkflowRunEnding } from "../protocol/WorkflowRunEnding";
  import type { WorkflowRunHandover } from "../protocol/WorkflowRunHandover";
  import type { WorkflowWorkerAccount } from "../protocol/WorkflowWorkerAccount";

  interface Props {
    onNavigate?: (path: string) => void;
    detail: WorkflowRunDetailResponse | null;
    loadState: "loading" | "loaded" | "absent" | "error";
    errorMessage: string;
  }

  let { detail, loadState, errorMessage, onNavigate }: Props = $props();

  let cancellingRunId = $state<string | null>(null);
  let cancelError = $state("");
  async function cancel() {
    if (!run || cancelling) return;
    const runId = run.id;
    cancellingRunId = runId;
    cancelError = "";
    try {
      await cancelWorkflowRun(runId);
    } catch (error) {
      cancelError = error instanceof Error ? error.message : String(error);
      cancellingRunId = null;
    }
  }

  const run = $derived(detail?.run ?? null);
  const cancelling = $derived(cancellingRunId === run?.id && (run?.state === "running" || run?.state === "parked"));
  const account = $derived(run?.terminal_account ?? null);
  const parked = $derived(run?.state === "parked");
  const openHolds = $derived((detail?.holds ?? []).filter((hold) => hold.state === "open"));

  // The four standings, in the order a reader wants them: what came back,
  // what broke, what the ending stopped, and what nothing ever settled.
  const partitions = $derived(
    account
      ? ([
          ["Done", account.workers.done],
          ["Failed", account.workers.failed],
          ["Cut short", account.workers.cut_short],
          ["Unsettled", account.workers.unsettled],
        ] as [string, WorkflowWorkerAccount[]][])
      : [],
  );

  function describeEnding(ending: WorkflowRunEnding): string {
    switch (ending.ending) {
      case "returned":
        return "Returned";
      case "threw":
        return `Threw — ${ending.error.split("\n")[0]}`;
      case "author_error":
        return `Author error — ${ending.error}`;
      case "cancelled":
        return "Cancelled";
      case "wound_down":
        return `Wound down — ${ending.error}`;
      case "interrupted_without_resume":
        return `Interrupted without resume — ${ending.reason}`;
    }
  }

  function describeTermination(worker: WorkflowWorkerAccount): string {
    if (!worker.termination) return "finished";
    switch (worker.termination.termination) {
      case "outstanding":
        return "still working";
      case "settled":
        return "finished";
      case "failed":
        return worker.termination.message;
      case "cut_short":
        return worker.termination.detail ?? "stopped when the run ended";
      case "unsettled":
        return "never settled";
    }
  }

  function describeCancellationSource(cancellation: { source: string; actor?: string | null }): string {
    const actor = cancellation.actor ?? null;
    switch (cancellation.source) {
      case "agent request":
        return actor ? `Cancelled by agent ${actor}` : "Cancelled by an agent";
      case "API request":
        return actor ? `Cancelled by ${actor}` : "Cancelled";
      case "topic deletion":
        return actor ? `Cancelled when its topic was deleted by agent ${actor}` : "Cancelled when its topic was deleted";
      case "parent run cancelled":
        return "Cancelled because its parent run was cancelled";
      case "turn graph step ended":
        return "Cancelled when its turn graph step ended";
      default:
        return `Cancelled (${cancellation.source}${actor ? `, ${actor}` : ""})`;
    }
  }

  function describeWorker(worker: WorkflowWorkerAccount): string {
    return worker.label ?? `worker ${worker.seq}`;
  }

  const placements = $derived(
    [...new Set(partitions.flatMap(([, workers]) => workers.map((worker) => worker.placement ?? null)))],
  );
  const waits = $derived((detail?.journal ?? []).filter((entry) =>
    entry.status === "started" && entry.kind === "await_event",
  ));

  function awaitedKinds(request: unknown): string {
    if (request && typeof request === "object" && "kinds" in request && Array.isArray(request.kinds)) {
      return request.kinds.filter((kind): kind is string => typeof kind === "string").join(", ");
    }
    return "an event";
  }

  function journalEntry(id: string) {
    return detail?.journal.find((entry) => entry.id === id);
  }

  function workerSession(journalEntryId: string): string | undefined {
    const call = journalEntry(journalEntryId)?.agent_call;
    return call?.session_id ?? call?.dispatch?.attempts.at(-1)?.session_id ?? undefined;
  }

  function navigate(event: MouseEvent, path: string) {
    if (onNavigate && !event.ctrlKey && !event.metaKey && !event.shiftKey && !event.altKey && event.button === 0) {
      event.preventDefault();
      onNavigate(path);
    }
  }

  const redispatchedAny = $derived(
    account
      ? Object.values(account.workers).some((workers) =>
          workers.some((worker) => worker.redispatch_causes.length > 0),
        )
      : false,
  );

  function describeInterruption(interruption: { detected_at: string; run_state: string }): string {
    return interruption.run_state === "parked"
      ? `the gateway stopped while this run was parked; its wait outlived the gateway`
      : `the gateway stopped while this run was executing; the calls it had in flight were cut off`;
  }

  function renderOutput(output: unknown): string {
    return typeof output === "string" ? output : JSON.stringify(output);
  }

</script>

<article class="run">
  {#if loadState === "loading"}
    <p class="run-note" aria-live="polite">Loading workflow run…</p>
  {:else if loadState === "absent"}
    <p class="run-note">Workflow run not found.</p>
  {:else if loadState === "error"}
    <p class="notice error" role="alert"><span>{errorMessage}</span></p>
  {:else if run}
    <header>
      <h2>{run.script_name ?? "Inline workflow"}</h2>
      <p class="state">{cancelling ? "Cancelling…" : run.state}</p>
      <p class="identity">Run {run.id}</p>
      {#if run.state === "running" || run.state === "parked"}
        <button type="button" class="btn small" onclick={cancel} disabled={cancelling}>{cancelling ? "Cancelling…" : "Cancel run"}</button>
      {/if}
      {#if cancelError}<p class="notice error" role="alert"><span>{cancelError}</span></p>{/if}
      <p>Started {@render recordedTime(run.created_at)}{#if run.completed_at} · Ended {@render recordedTime(run.completed_at)}{/if}</p>
      {#if run.dispatching_session_id}
        <a href={conversationPath(run.dispatching_session_id)} onclick={(event) => navigate(event, conversationPath(run.dispatching_session_id!))}>Parent session</a>
      {/if}
    </header>

    {#if run.interruptions.length > 0}
      <section class="interruptions">
        <h3>Interruptions</h3>
        <ul>
          {#each run.interruptions as interruption, index (index)}
            <li class="detail">{@render recordedTime(interruption.detected_at)} — {describeInterruption(interruption)}</li>
          {/each}
        </ul>
      </section>
    {/if}

    {#if account}
      <section class="ending">
        <h3>Ending</h3>
        <p class="ending-line">{describeEnding(account.ending)}</p>
        {#if account.cancellation}
          <p>
            {describeCancellationSource(account.cancellation)} at {@render recordedTime(account.cancellation.requested_at)}{#if account.cancellation.session_id}
              {" "}from <a href={conversationPath(account.cancellation.session_id)} onclick={(event) => navigate(event, conversationPath(account.cancellation!.session_id!))}>its session</a>
            {/if}.
          </p>
        {/if}
        {#if account.ending.ending === "threw" && account.ending.error.includes("\n")}
          <details><summary>Error details</summary><pre>{account.ending.error}</pre></details>
        {/if}
        {#if redispatchedAny}
          <p class="detail disclosure">
            Workers dispatched again during replay may have repeated their effects.
          </p>
        {/if}
      </section>

      {#if run.handover}{@render handoverRecord(run.handover)}{/if}

      <section class="workers">
        <h3>Workers</h3>
        {#each placements as placement (placement)}
          <div class="placement-group">
            <h4 class="placement">{placement ?? "No placement recorded"}</h4>
            {#each partitions as [standing, workers] (standing)}
              {@const placedWorkers = workers.filter((worker) => (worker.placement ?? null) === placement)}
              {#if placedWorkers.length > 0}
                <div class="standing">
                  <h4>{standing} ({placedWorkers.length})</h4>
                  <ul>
                    {#each placedWorkers as worker (worker.journal_entry_id)}
                      {@const result = journalEntry(worker.journal_entry_id)?.result}
                      {@const sessionId = workerSession(worker.journal_entry_id)}
                      <li>
                        <span class="worker">
                          {#if sessionId}
                            <a href={conversationPath(sessionId)} onclick={(event) => navigate(event, conversationPath(sessionId))}>{describeWorker(worker)}</a>
                          {:else}
                            {describeWorker(worker)}
                          {/if}
                        </span>
                        <span class="detail">{describeTermination(worker)}</span>
                        {#if result?.kind === "agent_call"}<span class="output">{renderOutput(result.output)}</span>{/if}
                        {#each worker.redispatch_causes as cause}
                          {@const reason = describeRedispatchCause(cause)}
                          {#if reason}
                            <span class="detail redispatch">Dispatched again {reason}. Earlier tool calls may have been applied twice.</span>
                          {/if}
                        {/each}
                      </li>
                    {/each}
                  </ul>
                </div>
              {/if}
            {/each}
          </div>
        {/each}
        {#each partitions.filter(([, workers]) => workers.length === 0) as [standing] (standing)}
          <div class="standing"><h4>{standing} (0)</h4></div>
        {/each}
      </section>

      {#if account.partial_results && account.partial_results.results.length > 0}
        <section class="partial">
          <h3>Partial results</h3>
          <p class="reason">{account.partial_results.reason}</p>
          <ul>
            {#each account.partial_results.results as result (result.journal_entry_id)}
              <li>
                <span class="worker">{result.label ?? `worker ${result.seq}`}</span>
                <span class="output">{renderOutput(result.output)}</span>
                {#if result.placement && !placements.includes(result.placement)}
                  <span class="placement">{result.placement}</span>
                {/if}
              </li>
            {/each}
          </ul>
        </section>
      {/if}
    {:else}
      {#if run.handover}{@render handoverRecord(run.handover)}{/if}
      {#if parked || openHolds.length > 0}
        <section class="awaited" aria-label="Awaited work">
          <h3>Waiting for</h3>
          {#if parked && detail?.timer_wake_at}<p>Timer wakes at {@render recordedTime(detail.timer_wake_at)}</p>{/if}
          {#each openHolds as hold (hold.id)}
            <p>Decision hold: {hold.content}</p>
            <p>Permitted verdicts: {hold.verdicts.join(", ")}</p>
            <p>An agent answers this decision through its granted tool.</p>
          {/each}
          {#if parked}
            {#each waits as wait (wait.id)}
              <p>Awaiting {awaitedKinds(wait.request)}</p>
            {/each}
          {/if}
        </section>
      {/if}
      <p class="run-note">This run is still in progress.</p>
    {/if}
    {#if run.final_output != null}
      <section class="result" aria-label="Run result">
        <h3>Result</h3>
        {@render outputValue(run.final_output)}
      </section>
    {/if}
  {/if}
</article>

{#snippet handoverRecord(handover: WorkflowRunHandover)}
  <section class="handover" aria-label="Handover">
    <h3>Handover</h3>
    <p class="output">{handover.failure}</p>
    {#if "terminal_error" in handover && handover.terminal_error && handover.terminal_error !== handover.failure}
      <p class="output">{handover.terminal_error}</p>
    {/if}
    {#if "failed_call" in handover}
      {@const call = handover.failed_call}
      {@const sessionId = workerSession(call.journal_entry_id)}
      {@const name = "label" in call && call.label ? call.label : `call ${call.seq}`}
      <p>
        Failed in
        {#if sessionId}
          <a href={conversationPath(sessionId)} onclick={(event) => navigate(event, conversationPath(sessionId))}>{name}</a>
        {:else}
          <span class="worker">{name}</span>
        {/if}
        <span class="detail">{"kind" in call ? `${call.kind.replaceAll("_", " ")}, ` : ""}journal entry {call.seq}</span>
      </p>
      {#if "error" in call && !handover.failure.includes(call.error)}<p class="output">{call.error}</p>{/if}
    {/if}
    {#if handover.classification === "interrupted"}
      <p class="detail">A replay would repeat the journal up to entry {handover.last_journal_seq}.</p>
      {#if handover.events.length > 0}
        <h4>Events ({handover.events_delivered_to_failed_call} delivered to the failed call, {handover.events_pending} pending)</h4>
        <ul>
          {#each handover.events as event (event.id)}
            <li>
              <span class="worker">{event.kind}</span>
              <span class="detail">{event.delivery === "pending" ? "pending" : "delivered to the failed call"}</span>
            </li>
          {/each}
        </ul>
      {/if}
    {/if}
  </section>
{/snippet}

{#snippet recordedTime(stamp: string)}
  <time datetime={stamp} title={stamp}>{formatRunTime(stamp)}</time>
{/snippet}

{#snippet outputValue(value: unknown)}
  {#if Array.isArray(value)}
    <ul>
      {#each value as item, index (index)}
        <li>{@render outputValue(item)}</li>
      {/each}
    </ul>
  {:else if value !== null && typeof value === "object"}
    <dl>
      {#each Object.entries(value) as [key, item] (key)}
        <dt>{key === "gathered" ? "Recorded sources" : key === "failed_sources" ? "Failed sources" : key.replaceAll("_", " ")}</dt>
        <dd>{@render outputValue(item)}</dd>
      {/each}
    </dl>
  {:else}
    <span>{value === null ? "None" : String(value)}</span>
  {/if}
{/snippet}

<style>
  .run {
    max-width: 64rem;
    margin: 0 auto;
    padding: var(--space-6) var(--space-6) var(--space-4);
    color: var(--ink);
  }

  header {
    display: grid;
    gap: var(--space-1);
    justify-items: start;
    padding-bottom: var(--space-4);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  h2 {
    color: var(--ink);
    font-size: var(--font-title-1);
  }

  h3 {
    padding: var(--space-5) 0 var(--space-2);
    font-size: var(--font-title-3);
    font-weight: 600;
  }

  h4 {
    padding: var(--space-3) 0 var(--space-1);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
    font-weight: 500;
  }

  .state {
    color: var(--ink);
    font-weight: 500;
    text-transform: capitalize;
  }

  .identity,
  .placement {
    color: var(--ink-mute);
    font-family: var(--font-mono);
    font-size: var(--font-label-md);
    word-break: break-all;
  }

  .run-note,
  .detail,
  .reason {
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  a {
    color: var(--accent-text);
    text-decoration: underline;
    text-underline-offset: 0.15em;
  }

  ul {
    list-style: none;
  }

  li {
    display: flex;
    flex-direction: column;
    gap: 0.15rem;
    padding: var(--space-2) 0;
    border-top: var(--rule);
  }

  .worker {
    font-weight: 500;
  }

  .output,
  pre {
    font-size: var(--font-body-sm);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  dl {
    display: grid;
    gap: var(--space-1);
    font-size: var(--font-body-sm);
  }

  dt {
    color: var(--ink-mute);
    text-transform: capitalize;
  }

  dd {
    padding-bottom: var(--space-2);
  }
</style>
