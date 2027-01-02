<!--
  A workflow run's own surface: what the run was, how it ended, where every
  worker it dispatched stood at that moment, and — for a run that never
  returned — the completed work still recoverable from it.

  A failed run also shows its handover: the call it failed in, with a link to
  the worker's own conversation, and the events that were waiting.

  A run still going says so, and lists its workers with what each has
  returned so far; the account appears only once the run has ended, because
  it is the record of an ending rather than a progress reading.

  A decision the run asks for is answered here: a control for each verdict
  it takes and a place for a note, with what was answered shown afterwards.
  Where somebody else's answer comes first, what the person had written or
  pressed is said not to have counted, and kept until they discard it. An
  answer that may have been taken, though nothing came back to say so, is
  settled by the run's record, and what the person went on to write is kept.
  A run the gateway stopped under, and could not carry on by itself, is
  resumed here too.
-->
<script lang="ts">
  import {
    answerWorkflowRunDecision,
    answerWorkflowRunHold,
    cancelWorkflowRun,
    resumeWorkflowRun,
  } from "../api/workflow-runs";
  import { ApiError } from "../api/error";
  import type { WorkflowFindingDisposition } from "../protocol/WorkflowFindingDisposition";
  import { describeAnswerer, runDecisions, runTakesAnswers, triageQuestion, type RunDecision } from "../workflow-decisions";
  import RenderedMarkdown from "./RenderedMarkdown.svelte";
  import WorkflowBoardView from "./WorkflowBoardView.svelte";
  import { describeRedispatchCause } from "../run-attempts";
  import { formatRunTime } from "../run-times";
  import { conversationPath } from "../router";
  import type { WorkflowPrivateExchange } from "../protocol/WorkflowPrivateExchange";
  import type { WorkflowRunDetailResponse } from "../protocol/WorkflowRunDetailResponse";
  import type { WorkflowRunEnding } from "../protocol/WorkflowRunEnding";
  import type { WorkflowRunHandover } from "../protocol/WorkflowRunHandover";
  import type { WorkflowWorkerAccount } from "../protocol/WorkflowWorkerAccount";

  interface Props {
    onNavigate?: (path: string) => void;
    detail: WorkflowRunDetailResponse | null;
    loadState: "loading" | "loaded" | "absent" | "error";
    errorMessage: string;
    // Read the run again: an answer was sent and nothing came back to say
    // whether it was taken.
    onUnconfirmedAnswer?: () => void;
  }

  let { detail, loadState, errorMessage, onNavigate, onUnconfirmedAnswer }: Props = $props();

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

  // Which interruption the person has asked Swage to go on from. A run
  // interrupted again is theirs to resume or cancel again.
  let resumingFrom = $state<string | null>(null);
  const interruption = $derived(detail ? `${detail.run.id}:${detail.run.interruptions.length}` : null);
  let resumeError = $state("");
  async function resume() {
    if (!run || resuming) return;
    const runId = run.id;
    resumingFrom = interruption;
    resumeError = "";
    try {
      await resumeWorkflowRun(runId);
    } catch (error) {
      resumeError = error instanceof Error ? error.message : String(error);
      resumingFrom = null;
    }
  }

  const run = $derived(detail?.run ?? null);
  const cancellable = $derived(run ? runTakesAnswers(run) : false);
  // A failed wake can put this run back in the interrupted state
  // without a second gateway interruption.
  $effect(() => {
    if (run?.state !== "interrupted") resumingFrom = null;
  });
  const cancelling = $derived(cancellingRunId === run?.id && cancellable);
  const resuming = $derived(resumingFrom === interruption && run?.state === "interrupted");
  const account = $derived(run?.terminal_account ?? null);
  const parked = $derived(run?.state === "parked" && cancellable);

  // ---- Decisions --------------------------------------------------------------

  const decisions = $derived(detail ? runDecisions(detail) : []);
  const takesAnswers = $derived(cancellable);
  // The questions still to answer come first; the rest are the record.
  const orderedDecisions = $derived([
    ...decisions.filter((decision) => decision.state === "open"),
    ...decisions.filter((decision) => decision.state !== "open"),
  ]);

  // A question's key is its own within a run; two runs of one script ask
  // under the same keys, so what is kept here is kept by run as well.
  function slot(decision: RunDecision): string {
    return `${run?.id ?? ""}:${decision.key}`;
  }

  /** What the person has written beside each open question, by its slot. */
  let notes = $state<Record<string, string>>({});
  let choices = $state<Record<string, WorkflowFindingDisposition[]>>({});

  const DISPOSITIONS: Record<WorkflowFindingDisposition["disposition"], string> = {
    fix: "Fix",
    "accept-with-note": "Accept with a note",
    "contract-question": "Contract question",
  };

  function choose(key: string, finding: number, action: string, note?: string) {
    const remaining = (choices[key] ?? []).filter((choice) => choice.finding !== finding);
    if (action === "fix" || action === "accept-with-note" || action === "contract-question") {
      remaining.push({ finding, disposition: action, note });
    }
    choices[key] = remaining.sort((a, b) => a.finding - b.finding);
  }

  /** What one press sent: the verdict, with the note and each finding's action as they then stood. */
  interface Submission {
    verdict: string;
    note: string;
    findings: WorkflowFindingDisposition[];
  }

  /** The answer on its way to the gateway, where one is. */
  let answering = $state<{ key: string; verdict: string } | null>(null);
  /** Why the last answer to a question did not go through, by its slot. */
  let answerErrors = $state<Record<string, string>>({});
  /**
   * An answer the gateway took that the run's record does not show yet: a
   * question asked as an event is answered when the script next reads its
   * events, which follows the answer by a moment. `event` names the event an
   * answer went as.
   */
  let sent = $state<Record<string, Submission & { event: string | null }>>({});
  /**
   * Answers the gateway may have taken, by the question's slot: the reply
   * never came, or told of a fault in the gateway and not of a refusal. The
   * run's record settles each.
   */
  let unconfirmed = $state<Record<string, Submission[]>>({});
  /** The verdict last pressed for a question, by its slot, however the press went. */
  let pressed = $state<Record<string, string>>({});

  /** What the person has written beside a question's findings, as it would be sent. */
  function drafted(key: string): WorkflowFindingDisposition[] {
    return (choices[key] ?? []).map(({ finding, disposition, note }) =>
      ({ finding, disposition, note: note?.trim() || undefined }));
  }

  function sameFinding(a: WorkflowFindingDisposition, b: WorkflowFindingDisposition): boolean {
    return a.finding === b.finding && a.disposition === b.disposition &&
      (a.note?.trim() ?? "") === (b.note?.trim() ?? "");
  }

  /**
   * The answer given on this page that the run took, where it took one of
   * them. One whose reply was lost is known only by what it said, so it is
   * held to all of that: the verdict, the note and every finding's action.
   */
  function counted(decision: RunDecision): Submission | null {
    if (decision.state !== "answered") return null;
    const key = slot(decision);
    const given = sent[key];
    if (given && (given.event === null || given.event === decision.answeringEvent)) return given;
    if (decision.answeredBy?.surface !== "operator") return null;
    return (unconfirmed[key] ?? []).find((lost) =>
      decision.verdict === lost.verdict && (decision.note ?? "") === lost.note &&
      decision.dispositions.length === lost.findings.length &&
      lost.findings.every((mine) => decision.dispositions.some((theirs) => sameFinding(mine, theirs)))) ?? null;
  }

  /**
   * What the person wrote or pressed that the run never had, or null where
   * there is nothing to tell them of: all of it where the question was
   * settled without them, and what they went on to write where their own
   * answer was taken before they knew.
   */
  function leftBehind(decision: RunDecision) {
    const key = slot(decision);
    if (decision.state === "open" || answering?.key === key) return null;
    const note = (notes[key] ?? "").trim();
    const findings = drafted(key);
    const mine = counted(decision);
    if (mine) {
      const later = {
        pressed: pressed[key] === mine.verdict ? null : pressed[key] ?? null,
        afterAnswering: true,
        note: note === mine.note ? "" : note,
        findings: findings.filter((written) => !mine.findings.some((went) => sameFinding(written, went))),
      };
      return later.pressed !== null || later.note !== "" || later.findings.length > 0 ? later : null;
    }
    const verdict = pressed[key] ?? null;
    return verdict !== null || note !== "" || findings.length > 0
      ? { pressed: verdict, afterAnswering: false, note, findings }
      : null;
  }

  function discard(decision: RunDecision) {
    const key = slot(decision);
    notes = { ...notes, [key]: "" };
    delete choices[key];
    delete sent[key];
    delete unconfirmed[key];
    delete pressed[key];
  }

  /**
   * Whether a failed answer may have been taken all the same. A refusal says
   * it was not. No reply at all, or a fault the gateway met in its own work,
   * says nothing either way: the gateway records an answer before it does
   * the rest.
   */
  function mayHaveCounted(error: unknown): boolean {
    return !(error instanceof ApiError) || error.status >= 500 || error.status === 408;
  }

  async function answer(decision: RunDecision, verdict: string) {
    if (!run || answering) return;
    const key = slot(decision);
    const submission: Submission = { verdict, note: (notes[key] ?? "").trim(), findings: drafted(key) };
    answering = { key, verdict };
    answerErrors = { ...answerErrors, [key]: "" };
    pressed[key] = verdict;
    let event: string | null = null;
    try {
      if (decision.holdId !== null) await answerWorkflowRunHold(run.id, decision.holdId, verdict, submission.note);
      else if (decision.nonce !== null) {
        event = await answerWorkflowRunDecision(run.id, decision.nonce, verdict, submission.note, submission.findings);
      }
      sent = { ...sent, [key]: { ...submission, event } };
    } catch (error) {
      const reason = error instanceof Error ? error.message : String(error);
      if (mayHaveCounted(error)) {
        unconfirmed[key] = [...(unconfirmed[key] ?? []), submission];
        onUnconfirmedAnswer?.();
      }
      answerErrors = {
        ...answerErrors,
        [key]: mayHaveCounted(error)
          ? `Swage could not tell whether the run took your answer: ${reason}. If it did, this page will show it. If the question is still here, answer again.`
          : reason,
      };
    } finally {
      answering = null;
    }
  }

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

  // What asked for the cancellation, from the gateway's own name for it.
  // Each says only what that name records. A request that names no agent
  // came through the API as the person, from this page or another client.
  // A child is stopped with its parent whether the parent was cancelled,
  // was stopped after its script returned or had already ended. A topic's
  // deletion stops its runs before it removes anything, and may then be
  // given up, as it was wherever this page can still be read.
  function describeCancellationSource(cancellation: { source: string; actor?: string | null }): string {
    const actor = cancellation.actor ?? null;
    switch (cancellation.source) {
      case "agent request":
        return actor ? `Cancelled by agent ${actor}` : "Cancelled by an agent";
      case "API request":
        return "Cancelled by a person, from the web UI or another client signed in as them";
      case "topic deletion":
        return actor ? `Cancelled when agent ${actor} asked to delete its topic` : "Cancelled when a person asked to delete its topic";
      case "parent run cancelled":
        return "Cancelled because its parent run had ended or been stopped";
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
  // The run's calls to its workers, in the order it made them. Once the run
  // has ended its account sorts them by how each stood.
  const workersSoFar = $derived((detail?.journal ?? []).filter((entry) => entry.kind === "agent_call" &&
    (entry.agent_call || entry.result?.kind === "agent_call")));
  const waits = $derived((detail?.journal ?? []).filter((entry) =>
    entry.status === "started" && entry.kind === "await_event",
  ));
  const timerWake = $derived(parked ? detail?.timer_wake_at ?? null : null);
  const shownWaits = $derived(parked ? waits : []);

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
      <p class="state">{cancelling ? "Cancelling…" : resuming ? "Resuming…" : account?.ending.ending === "interrupted_without_resume" ? "Cannot resume" : run.state}</p>
      <p class="identity">Run {run.id}</p>
      {#if cancellable}
        <button type="button" class="btn small" onclick={cancel} disabled={cancelling || resuming}>{cancelling ? "Cancelling…" : "Cancel run"}</button>
      {/if}
      {#if cancelError}<p class="notice error" role="alert"><span>{cancelError}</span></p>{/if}
      {#if run.state === "interrupted" && cancellable}
        <p class="detail">Swage stopped before this run finished.</p>
        <button type="button" class="btn small" onclick={resume} disabled={resuming || cancelling}>{resuming ? "Resuming…" : "Resume run"}</button>
        <p class="detail">Swage will repeat any work that was interrupted.</p>
      {/if}
      {#if resumeError && cancellable && run.state === "interrupted"}<p class="notice error" role="alert"><span>{resumeError}</span></p>{/if}
      <p>Started {@render recordedTime(run.created_at)}{#if run.completed_at} · Ended {@render recordedTime(run.completed_at)}{/if}</p>
      {#if run.dispatching_session_id}
        <a href={conversationPath(run.dispatching_session_id)} onclick={(event) => navigate(event, conversationPath(run.dispatching_session_id!))}>Parent session</a>
      {/if}
    </header>

    {#if detail?.has_board === true}
      {#key run.id}
        <WorkflowBoardView {detail} />
      {/key}
    {/if}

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

    {#if orderedDecisions.length > 0}
      <section class="decisions" aria-label="Decisions">
        <h3>Decisions</h3>
        {#each orderedDecisions as decision (decision.key)}
          {@render decisionRecord(decision)}
        {/each}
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
                      {@const entry = journalEntry(worker.journal_entry_id)}
                      {@const result = entry?.result}
                      {@const sessionId = workerSession(worker.journal_entry_id)}
                      <li>
                        <span class="worker">
                          {#if sessionId}
                            <a href={conversationPath(sessionId)} onclick={(event) => navigate(event, conversationPath(sessionId))}>{describeWorker(worker)}</a>
                          {:else}
                            {describeWorker(worker)}
                          {/if}
                        </span>
                        {#if result?.kind === "agent_call" && result.served_model}
                          <span class="detail">Model: {result.served_model}</span>
                        {/if}
                        <span class="detail">{describeTermination(worker)}</span>
                        {#if result?.kind === "agent_call"}{@render workerReply(result.output, entry?.private_exchange)}{/if}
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
                {@render workerReply(result.output, result.private_exchange)}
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
      {#if workersSoFar.length > 0}
        <!-- A question often names a worker's work and leaves out what it
             wrote, so what has come back is here to read before answering. -->
        <section class="workers" aria-label="Workers so far">
          <h3>Workers so far</h3>
          <ul>
            {#each workersSoFar as entry (entry.id)}
              {@const sessionId = workerSession(entry.id)}
              {@const name = entry.label ?? `worker ${entry.seq}`}
              <li>
                <span class="worker">
                  {#if sessionId}
                    <a href={conversationPath(sessionId)} onclick={(event) => navigate(event, conversationPath(sessionId))}>{name}</a>
                  {:else}
                    {name}
                  {/if}
                </span>
                {#if entry.result?.kind === "agent_call" && entry.result.served_model}
                  <span class="detail">Model: {entry.result.served_model}</span>
                {/if}
                {#if entry.result?.kind === "agent_call"}
                  <span class="detail">finished</span>
                  {@render workerReply(entry.result.output, entry.private_exchange)}
                {:else if entry.status === "failed"}
                  <span class="detail">{entry.error_message ?? "failed"}</span>
                {:else if run.state === "interrupted" && !entry.agent_call?.waiting_for_permission}
                  <span class="detail">interrupted</span>
                {:else}
                  <span class="detail">{entry.agent_call?.waiting_for_permission ? "waiting for your permission in Activity" : "still working"}</span>
                {/if}
              </li>
            {/each}
          </ul>
        </section>
      {/if}
      {#if timerWake || shownWaits.length > 0}
        <section class="awaited" aria-label="Awaited work">
          <h3>Waiting for</h3>
          {#if timerWake}<p>Timer wakes at {@render recordedTime(timerWake)}</p>{/if}
          {#each shownWaits as wait (wait.id)}
            <p>Awaiting {awaitedKinds(wait.request)}</p>
          {/each}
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
      <p class="detail">This run failed and cannot resume. Starting it again repeats all the work. See Workers for completed results.</p>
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

{#snippet decisionRecord(decision: RunDecision)}
  {@const key = slot(decision)}
  {@const awaited = sent[key]}
  {@const error = answerErrors[key]}
  {@const triage = triageQuestion(decision)}
  {@const editing = decision.state === "open" && !awaited && takesAnswers}
  {@const selected = decision.state === "open" ? choices[key] ?? [] : decision.dispositions}
  {@const repair = selected.some((item) => item.disposition === "fix")}
  {@const question = selected.some((item) => item.disposition === "contract-question")}
  {@const missingReason = selected.some((item) => item.disposition === "accept-with-note" && !item.note?.trim())}
  {@const missingSevere = triage?.findings.some((item, index) => item.severe && !selected.some((choice) => choice.finding === index))}
  <div class="decision">
    {#if decision.stage}<h4>{decision.stage}</h4>{/if}
    <div class="question">
      {#if triage}
        {@render outputValue(triage.context)}
        {#each triage.findings as finding, index (index)}
          {@const choice = selected.find((item) => item.finding === index)}
          <section class="finding">
            <h4>Finding {index + 1}</h4>
            {@render outputValue(finding.value)}
            {#if editing}
              <label>
                Action for finding {index + 1}
                <select
                  class="input"
                  value={choice?.disposition ?? ""}
                  disabled={answering !== null}
                  onchange={(event) => choose(key, index, event.currentTarget.value, choice?.note ?? undefined)}
                >
                  <option value="">No action selected</option>
                  <option value="fix" disabled={triage.exhausted}>Fix</option>
                  <option value="accept-with-note">Accept with a note</option>
                  <option value="contract-question">Contract question</option>
                </select>
              </label>
              {#if choice}
                <label>
                  Note for finding {index + 1} {choice.disposition === "accept-with-note" ? "(required)" : "(optional)"}
                  <textarea
                    class="input"
                    rows="2"
                    required={choice.disposition === "accept-with-note"}
                    value={choice.note ?? ""}
                    disabled={answering !== null}
                    oninput={(event) => choose(key, index, choice.disposition, event.currentTarget.value)}
                  ></textarea>
                </label>
              {/if}
            {:else if choice}
              <p class="answered">{DISPOSITIONS[choice.disposition]}</p>
              {#if choice.note}<div class="note"><RenderedMarkdown text={choice.note} {onNavigate} /></div>{/if}
            {/if}
          </section>
        {/each}
      {:else if typeof decision.content === "string"}
        <RenderedMarkdown text={decision.content} {onNavigate} />
      {:else}
        {@render outputValue(decision.content)}
      {/if}
    </div>
    {#if decision.state === "answered"}
      <p class="answered">
        Answered <strong>{decision.verdict}</strong>{#if decision.answeredBy}{" "}by {describeAnswerer(decision.answeredBy)}{/if}{#if decision.answeredAt}{" "}at {@render recordedTime(decision.answeredAt)}{/if}
      </p>
      {#if decision.note}<div class="note"><RenderedMarkdown text={decision.note} {onNavigate} /></div>{/if}
    {:else if decision.state === "open" && awaited}
      <p class="answered" role="status">
        Sent <strong>{awaited.verdict}</strong>. The run takes it when it next reads its events.
      </p>
      {#if awaited.note}<div class="note"><RenderedMarkdown text={awaited.note} {onNavigate} /></div>{/if}
    {:else if decision.state === "open" && takesAnswers}
      {@const noteId = `note-${decision.key}`}
      <div class="answer">
        <label for={noteId}>Note (optional)</label>
        <textarea
          class="input"
          id={noteId}
          rows="2"
          value={notes[key] ?? ""}
          oninput={(event) => { notes = { ...notes, [key]: event.currentTarget.value }; }}
          disabled={answering !== null}
        ></textarea>
        {#if triage}
          <div class="detail" aria-live="polite">
            {#if triage.exhausted}<p>All repair rounds have been used. Accept the remaining findings or park the run.</p>{/if}
            {#if missingReason}<p>Give a reason for each finding you accept.</p>{/if}
            {#if question}
              <p>Park the run to resolve a contract question.</p>
            {:else if repair}
              <p>Choose fix to repair the selected findings. The run will ask again after verification.</p>
            {:else if triage.findings.length}
              {#if !triage.exhausted}<p>To request repairs, select Fix for at least one finding.</p>{/if}
              {#if missingSevere}<p>To land, accept each severe finding with a note.</p>{/if}
            {/if}
          </div>
        {/if}
        <div class="verdicts" role="group" aria-label="Answer">
          {#each decision.verdicts as verdict (verdict)}
            {@const going = answering?.key === key && answering.verdict === verdict}
            {@const blocked = triage && (missingReason ||
              (verdict === "land" && (question || repair || missingSevere)) ||
              (verdict === "fix" && (question || !repair || triage.exhausted)))}
            <button type="button" class="btn small" onclick={() => answer(decision, verdict)} disabled={answering !== null || !!blocked}>
              {going ? "Sending…" : verdict}
            </button>
          {/each}
        </div>
      </div>
      {#if error}<p class="notice error" role="alert"><span>{error}</span></p>{/if}
    {:else}
      <p class="detail">The run ended before this was answered.</p>
    {/if}
    {@render notTaken(decision)}
    {#each decision.refused as refusal (refusal.id)}
      <p class="detail">
        An answer of {refusal.verdict} from {describeAnswerer(refusal.source)} at {@render recordedTime(refusal.at)} was refused: this decision does not take it.
      </p>
    {/each}
  </div>
{/snippet}

{#snippet notTaken(decision: RunDecision)}
  {@const left = leftBehind(decision)}
  {#if left}
    {@const why = decision.state === "answered" ? "the question was answered first" : "the run ended first"}
    <div class="notice left-behind" role="status">
      <p>
        {#if left.afterAnswering && left.pressed !== null}
          Your later answer, <strong>{left.pressed}</strong>, did not count. The run had already taken your first answer.
        {:else if left.afterAnswering}
          What you wrote after answering was not sent: the run had already taken your answer.
        {:else if left.pressed !== null}
          Your answer, <strong>{left.pressed}</strong>, did not count: {why}.
        {:else}
          What you were writing was not sent: {why}.
        {/if}
      </p>
      {#if left.note}<p class="note own">{left.note}</p>{/if}
      {#each left.findings as choice (choice.finding)}
        <p class="note own">Finding {choice.finding + 1}: {DISPOSITIONS[choice.disposition]}{choice.note?.trim() ? `. ${choice.note.trim()}` : ""}</p>
      {/each}
      <button type="button" class="btn small" onclick={() => discard(decision)}>
        {left.note || left.findings.length > 0 ? "Discard what you wrote" : "Dismiss"}
      </button>
    </div>
  {/if}
{/snippet}

{#snippet workerReply(output: unknown, privateExchange: WorkflowPrivateExchange | null | undefined)}
  {#if privateExchange}
    <p class="detail">{privateExchange === "reply_unchecked"
      ? "Swage couldn’t check whether this worker exchanged private messages you weren’t part of. If it did, its reply may repeat them."
      : "This worker sent or was sent private messages you weren’t part of, and its reply may repeat them."}</p>
    <details><summary>Show the reply</summary>{@render workerOutput(output)}</details>
  {:else}
    {@render workerOutput(output)}
  {/if}
{/snippet}

{#snippet workerOutput(output: unknown)}
  {#if typeof output === "string"}
    <div class="output rendered"><RenderedMarkdown text={output} {onNavigate} /></div>
  {:else}
    <span class="output">{renderOutput(output)}</span>
  {/if}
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
  {:else if typeof value === "string" && value.includes("\n")}
    <!-- Prose a worker wrote runs over lines; a value on one line is most
         often a name, a path or an address, which Markdown would mangle. -->
    <RenderedMarkdown text={value} {onNavigate} />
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

  .output.rendered {
    white-space: normal;
  }

  .decision {
    display: grid;
    gap: var(--space-2);
    padding: var(--space-3) 0;
    border-top: var(--rule);
  }

  .question {
    min-width: 0;
    overflow-wrap: anywhere;
  }

  .decision h4 {
    padding: 0;
  }

  .finding {
    display: grid;
    gap: var(--space-2);
    border-top: var(--rule);
    padding: var(--space-3) 0;
  }

  .finding label {
    display: grid;
    gap: var(--space-1);
    max-width: 40rem;
    font-size: var(--font-body-sm);
  }

  .answer {
    display: grid;
    gap: var(--space-2);
    justify-items: start;
  }

  .answer label {
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .answer textarea {
    width: 100%;
    max-width: 40rem;
  }

  .verdicts {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
  }

  .answered,
  .note {
    font-size: var(--font-body-sm);
  }

  .note {
    padding-left: var(--space-3);
    border-left: 2px solid var(--rule-strong);
    color: var(--ink-soft);
  }

  .left-behind {
    display: grid;
    gap: var(--space-2);
    justify-items: start;
  }

  .note.own {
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
