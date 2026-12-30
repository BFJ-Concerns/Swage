<!--
  Activity: what is happening across every session. What is waiting for the
  person comes first, then what is running, then the sessions that were last
  active, and a line each for the schedules, channels and devices with a way
  to where each is set up. The record of what was done is the page's other
  view.
-->
<script lang="ts">
  import { onMount } from "svelte";
  import { cancelWorkflowRun } from "../api/workflow-runs";
  import { stopConversationTurn } from "../api/conversations";
  import { openSharedWorkSurfaceChannel, type WorkSurfaceChannel } from "../api/work-surface";
  import { approvePendingAction, fetchOperatorOverview, rejectPendingAction, stopScheduleScript, type ApprovalChoice } from "../api/operator";
  import { watchGatewaySignals, WORK_SIGNALS } from "../gateway-signal-updates";
  import { channelName } from "../channel-names";
  import { messagePreview } from "../message-preview";
  import { takeSessionPage } from "../browser-page";
  import { conversationPath, type ModelCallsAddress } from "../router";
  import { momentWords, runTriggerWords, scheduleName, scriptRunning, scriptTrouble, undeliveredWords } from "../schedule-words";
  import { workedRun } from "../session-origin-label";
  import { runningWork, type RunningWork } from "../running-work";
  import { relativeTime } from "../utils/relative-time";
  import AgentQuestionCard from "./AgentQuestionCard.svelte";
  import type { ApprovalSummary } from "../protocol/ApprovalSummary";
  import type { SessionWorkflowWorker } from "../protocol/SessionWorkflowWorker";
  import type { OperatorSessionSummary } from "../protocol/OperatorSessionSummary";
  import type { Schedule } from "../protocol/Schedule";
  import type { OperatorWorkflowRunSummary } from "../protocol/OperatorWorkflowRunSummary";
  import type { OperatorOverview } from "../types";
  import ActivityRecord from "./ActivityRecord.svelte";
  import Icon from "./Icon.svelte";
  import QuestionAnswers from "./QuestionAnswers.svelte";
  import QuestionArguments from "./QuestionArguments.svelte";
  import StatusBadge, { type Register } from "./StatusBadge.svelte";

  let { onNavigate, modelCalls = null, channelFactory = openSharedWorkSurfaceChannel }: {
    onNavigate?: (path: string) => void;
    // Set when the address asks for model calls, and whose.
    modelCalls?: ModelCallsAddress | null;
    // The page's gateway signal channel; tests supply a fake.
    channelFactory?: () => WorkSurfaceChannel;
  } = $props();

  let view = $state<"now" | "record">("now");

  // An address that asks for model calls opens the record, where they are.
  $effect(() => {
    if (modelCalls) view = "record";
  });
  let overview = $state<OperatorOverview | null>(null);
  let isLoading = $state(true);
  // Why the overview could not be read; the next read replaces it.
  let loadError = $state<string | null>(null);
  // Why the person's last action failed. It stays through the reloads the
  // gateway's signals cause, until the person acts again.
  let actionError = $state<string | null>(null);
  let activeActionKey = $state<string | null>(null);
  // Every run cancelled from here keeps a link to its account, newest first:
  // a cancelled run leaves the running work once it settles.
  let cancellationRequests = $state<{ id: string; name: string }[]>([]);
  // Why a Stop did not reach a session, by session. The session keeps
  // running, so the reason stays on its row until a later Stop is accepted.
  let stopErrors = $state<Record<string, string>>({});

  const running = $derived((overview?.sessions ?? []).filter((session) => session.has_running_turn));
  const settled = $derived((overview?.sessions ?? []).filter((session) => !session.has_running_turn));
  // Each run before those started after it.
  const runs = $derived([...(overview?.workflow_runs ?? [])]
    .sort((a, b) => Date.parse(a.started_at) - Date.parse(b.started_at)));
  const activeRuns = $derived(runs.filter((run) => run.state === "running"));
  const openRunIds = $derived(new Set([
    ...runs.map((run) => run.id),
    ...running.flatMap((session) => session.workflow_worker ? [session.workflow_worker.run_id] : []),
  ]));
  const work = $derived(runningWork(running, activeRuns));
  // A run stopped on a question goes nowhere until somebody answers it, so it
  // waits on the person and not among those a time, an event or Swage taking
  // them up again will wake.
  const askingRuns = $derived(runs.filter((run) => run.questions.length > 0));
  const waitingRuns = $derived(runs.filter((run) =>
    (run.state === "parked" || run.state === "interrupted") && run.questions.length === 0));
  const questions = $derived(overview?.agent_questions ?? []);
  const waitingCount = $derived(questions.filter(q => q.waiting).length + (overview?.approvals.length ?? 0) + askingRuns.length);
  const scripts = $derived((overview?.schedules.schedules ?? []).filter(scriptRunning));
  const runningCount = $derived(running.length + activeRuns.length + scripts.length);
  const sessionsById = $derived(new Map(overview?.sessions.map((session) => [session.id, session])));

  // A slow read must not overwrite a later one.
  let loadGeneration = 0;

  async function loadOverview(): Promise<void> {
    const generation = ++loadGeneration;
    isLoading = true;

    try {
      const next = await fetchOperatorOverview();
      if (generation !== loadGeneration) return;
      overview = next;
      loadError = null;
    } catch (error) {
      if (generation === loadGeneration) {
        loadError = error instanceof Error ? error.message : "Could not load activity.";
      }
    } finally {
      if (generation === loadGeneration) isLoading = false;
    }
  }

  async function runAction(actionKey: string, task: () => Promise<void>): Promise<void> {
    activeActionKey = actionKey;
    actionError = null;

    try {
      await task();
      await loadOverview();
    } catch (error) {
      actionError = error instanceof Error ? error.message : "Action failed.";
    } finally {
      activeActionKey = null;
    }
  }

  /** Allow what is asked, or go and do it where only the person can. */
  async function allow(approval: ApprovalSummary, ...choice: ApprovalChoice): Promise<void> {
    const { subject } = approval;
    if (subject.kind === "sign_in") onNavigate?.(await takeSessionPage(subject.session_id, subject.site));
    else await approvePendingAction(approval.id, "allowed from the activity page", ...choice);
  }

  function actionBusy(actionKey: string): boolean {
    return activeActionKey === actionKey;
  }

  async function cancelRun(runId: string): Promise<void> {
    const run = runs.find((run) => run.id === runId);
    const worker = running.find((session) => session.workflow_worker?.run_id === runId)?.workflow_worker;
    const name = run?.name ?? (worker ? workedRun(worker) : "Workflow run");
    await cancelWorkflowRun(runId);
    cancellationRequests = [{ id: runId, name }, ...cancellationRequests.filter((item) => item.id !== runId)];
  }

  async function stopSession(sessionId: string): Promise<void> {
    const next = { ...stopErrors };
    delete next[sessionId];
    try {
      await stopConversationTurn(sessionId);
    } catch (error) {
      next[sessionId] = error instanceof Error ? error.message : "The gateway did not answer.";
    }
    stopErrors = next;
  }

  function follow(event: MouseEvent): void {
    if (!onNavigate || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey || event.button !== 0) return;
    const path = (event.currentTarget as HTMLAnchorElement).getAttribute("href");
    if (path) {
      event.preventDefault();
      onNavigate(path);
    }
  }

  function runPath(runId: string): string {
    return `/workflow-runs/${encodeURIComponent(runId)}`;
  }

  function count(amount: number, one: string, many = `${one}s`): string {
    return `${amount} ${amount === 1 ? one : many}`;
  }

  // ---- Words ------------------------------------------------------------------

  const HEALTH: Record<string, { register: Register; words: string }> = {
    healthy: { register: "calm", words: "Running normally" },
    busy: { register: "in-motion", words: "Working" },
    degraded: { register: "wants-a-human", words: "Needs attention" },
  };

  const ENDINGS: Record<NonNullable<OperatorSessionSummary["ending"]>, { register: Register; words: string }> = {
    cancelled: { register: "not-yet", words: "Stopped" },
    failed: { register: "trouble", words: "Failed" },
    interrupted: { register: "wants-a-human", words: "Cut off" },
  };

  // A worker is called what its workflow calls it: workers given the same
  // instructions have the same latest message.
  function sessionTitle(session: OperatorSessionSummary): string {
    if (session.workflow_worker?.label) return session.workflow_worker.label;
    return session.message_preview ? messagePreview(session.message_preview) : "No messages yet";
  }

  // What started something is told apart by how it opened, as the session
  // list names it: its latest message is often about the very work it started.
  function parentTitle(session: OperatorSessionSummary | undefined, id: string): string {
    if (session?.workflow_worker?.label) return session.workflow_worker.label;
    const words = session?.opening_message ?? session?.message_preview;
    return words ? messagePreview(words) : `Session ${id}`;
  }

  // The session that asked a question, where it is still stored.
  function askingSession(approval: ApprovalSummary): OperatorSessionSummary | undefined {
    return sessionsById.get(approvalSessionId(approval) ?? "");
  }

  /** When a run started, to the second, so that of two the first is plain. */
  function startWords(iso: string): string {
    const at = new Date(iso);
    return at.toDateString() === new Date().toDateString()
      ? at.toLocaleTimeString(undefined, { timeStyle: "medium" })
      : at.toLocaleString(undefined, { dateStyle: "medium", timeStyle: "medium" });
  }

  // What started a session that neither a person nor a workflow started.
  function startedBy(session: OperatorSessionSummary): string | null {
    if (session.schedule_trigger) return runTriggerWords({ trigger: session.schedule_trigger });
    if (session.origin?.kind === "schedule_run") return "Schedule run";
    if (session.origin?.kind === "memory_curation") return "Memory curation";
    return session.source ?? null;
  }

  // The conversation whose work asks, whether the question waits on the
  // conversation itself or on one turn of it.
  function approvalSessionId(approval: ApprovalSummary): string | null {
    return approval.conversation_id ?? ("session_id" in approval ? approval.session_id : null);
  }

  // What is not working, each with where to mend it.
  const troubles = $derived.by(() => {
    if (!overview) return [];
    const found: { words: string; href: string; link: string }[] = [];
    const away = overview.devices.filter((device) => device.state !== "connected");
    if (away.length > 0) {
      found.push({
        words: `${away.map((device) => device.label ?? device.device_id).join(", ")} ${away.length === 1 ? "is" : "are"} not connected.`,
        href: "/settings/devices",
        link: "Devices",
      });
    }
    const failing = overview.channels.channels.filter((channel) => channel.status === "degraded");
    if (failing.length > 0) {
      found.push({
        words: `${failing.map((channel) => channelName(channel.integration)).join(", ")} ${failing.length === 1 ? "is" : "are"} not delivering.`,
        href: "/settings/channels",
        link: "Channels",
      });
    }
    const tellOfSchedules = (stuck: Schedule[], one: (name: string) => string, many: string): void => {
      if (stuck.length === 0) return;
      found.push({
        words: stuck.length === 1 ? one(scheduleName(stuck[0], 80)) : `${stuck.length} ${many}`,
        href: "/schedules",
        link: "Schedules",
      });
    };
    const { schedules } = overview.schedules;
    tellOfSchedules(
      schedules.filter((schedule) => schedule.agent_missing),
      (name) => `The schedule “${name}” does not run, because its agent has been deleted.`,
      "schedules do not run, because their agents have been deleted.",
    );
    tellOfSchedules(
      schedules.filter((schedule) => scriptTrouble(schedule) !== null),
      (name) => `The script for the schedule “${name}” is failing.`,
      "schedules have a script that is failing.",
    );
    for (const schedule of schedules) {
      const words = undeliveredWords(schedule, `the schedule “${scheduleName(schedule, 80)}”`);
      if (words) found.push({ words, href: "/schedules", link: "Schedules" });
    }
    return found;
  });

  // What the gateway is working on now, in one line.
  const workingLine = $derived.by(() => {
    const turns = overview?.gateway.active_turn_count ?? 0;
    return [
      turns > 0 ? count(turns, "turn") : null,
      scripts.length > 0 ? count(scripts.length, "script") : null,
    ].filter(Boolean).join(" and ") || "Nothing";
  });

  const scheduleLine = $derived.by(() => {
    const schedules = overview?.schedules.schedules ?? [];
    if (schedules.length === 0) return "Nothing is scheduled.";
    const active = schedules.filter((schedule) => schedule.status === "active");
    const paused = schedules.filter((schedule) => schedule.status === "paused").length;
    const next = active
      .flatMap((schedule) => (schedule.next_run_at ? [schedule.next_run_at] : []))
      .sort()[0];
    return [
      `${active.length} active`,
      paused > 0 ? `${paused} paused` : null,
      next ? `next run ${momentWords(next)}` : null,
    ].filter(Boolean).join(" · ");
  });

  const channelLine = $derived.by(() => {
    const channels = overview?.channels.channels ?? [];
    if (channels.length === 0) return "No channel is set up.";
    return channels
      .map((channel) => `${channelName(channel.integration)} ${channel.status}, ${count(channel.route_count, "linked chat")}`)
      .join(" · ");
  });

  const deviceLine = $derived.by(() => {
    const devices = overview?.devices ?? [];
    if (devices.length === 0) return "No devices connected.";
    const connected = devices.filter((device) => device.state === "connected").length;
    return [`${connected} connected`, devices.length > connected ? `${devices.length - connected} away` : null]
      .filter(Boolean)
      .join(" · ");
  });

  onMount(() => {
    void loadOverview();
    return watchGatewaySignals(WORK_SIGNALS, loadOverview, channelFactory);
  });
</script>

{#snippet parentSession(sessionId: string, words: string)}
  <a href={conversationPath(sessionId)} onclick={follow}>{words} {parentTitle(sessionsById.get(sessionId), sessionId)}</a>
{/snippet}

{#snippet parentRun(runId: string)}
  <a href={runPath(runId)} onclick={follow}>Parent run</a>
{/snippet}

{#snippet partOf(worker: SessionWorkflowWorker)}
  <a href={runPath(worker.run_id)} onclick={follow}>Part of {workedRun(worker)}</a>
{/snippet}

{#snippet provenance(session: OperatorSessionSummary)}
  {@const worker = session.workflow_worker}
  {@const origin = worker ? null : startedBy(session)}
  {#if worker}{@render partOf(worker)}{/if}
  {#if origin}<span>{origin}</span>{/if}
  {#if session.parent_session_id && session.parent_session_id !== session.id}
    {@render parentSession(
      session.parent_session_id,
      session.origin?.kind === "memory_curation" ? "For" : worker || origin ? "From" : "Started by",
    )}
  {/if}
{/snippet}

{#snippet cancelButton(runId: string, describedBy = `activity-run-${runId}`)}
  <button
    type="button"
    class="btn small"
    aria-describedby={describedBy}
    disabled={actionBusy(`cancel-${runId}`)}
    onclick={() => runAction(`cancel-${runId}`, () => cancelRun(runId))}
  >
    <Icon name="stop" /><span>Cancel run</span>
  </button>
{/snippet}

{#snippet askingRow(run: OperatorWorkflowRunSummary)}
  {@const id = `activity-asking-${run.id}`}
  <li class="question">
    <div class="row-text" {id}>
      <a class="row-title" href={runPath(run.id)} onclick={follow}>{run.name}</a>
      {#if run.given}<p class="row-given" title={run.given}>{run.given}</p>{/if}
      <p class="row-meta">
        <span>Workflow run</span>
        <span>Started <time datetime={run.started_at}>{startWords(run.started_at)}</time></span>
        {#if run.agent_display_name}<span>{run.agent_display_name}</span>{/if}
        {#if run.parent_session_id}{@render parentSession(run.parent_session_id, "From")}{/if}
        {#if run.parent_run_id}{@render parentRun(run.parent_run_id)}{/if}
      </p>
    </div>
    {#each run.questions as question, index (index)}
      <p class="question-prompt">
        {question.stage ? `${question.stage}: ` : ""}{question.asks ? messagePreview(question.asks) : "It asks for a decision."}
      </p>
    {/each}
    <div class="actions">
      <a class="btn small primary" href={runPath(run.id)} aria-describedby={id} onclick={follow}>
        {run.questions.length > 1 ? "Answer the questions" : "Answer the question"}
      </a>
      {@render cancelButton(run.id, id)}
    </div>
  </li>
{/snippet}

{#snippet workflowRow(run: OperatorWorkflowRunSummary, within: RunningWork[], held: boolean)}
  <li>
    <div class="row">
      <div class="row-text" id="activity-run-{run.id}">
        <a class="row-title" href={runPath(run.id)} onclick={follow}>{run.name}</a>
        {#if run.given}<p class="row-given" title={run.given}>{run.given}</p>{/if}
        <p class="row-meta">
          <span>Workflow run</span>
          <span>Started <time datetime={run.started_at}>{startWords(run.started_at)}</time></span>
          {#if run.agent_display_name}<span>{run.agent_display_name}</span>{/if}
          {#if run.parent_session_id}{@render parentSession(run.parent_session_id, "From")}{/if}
          {#if run.parent_run_id && !held}{@render parentRun(run.parent_run_id)}{/if}
        </p>
      </div>
      <StatusBadge
        register={run.state === "running" ? "in-motion" : "not-yet"}
        label={run.state === "parked" ? "Waiting" : run.state === "interrupted" ? "Interrupted" : "Running"}
      />
      {@render cancelButton(run.id)}
    </div>
    {@render workWithin(within, `Running for ${run.name}`)}
  </li>
{/snippet}

{#snippet sessionRow(session: OperatorSessionSummary, within: RunningWork[], held: boolean)}
  {@const worker = session.workflow_worker}
  <li>
    <div class="row">
      <div class="row-text">
        <a class="row-title" href={conversationPath(session.id)} onclick={follow}>{sessionTitle(session)}</a>
        <p class="row-meta">
          <span>{session.topic_name}</span>
          <span>{session.agent_display_name}</span>
          {#if !held}{@render provenance(session)}{/if}
        </p>
        {#if stopErrors[session.id]}
          <p class="row-error" role="alert">Stop did not reach this session: {stopErrors[session.id]}</p>
        {/if}
      </div>
      {#if session.awaiting_approval || questions.some(q => q.session_id === session.id && q.waiting)}
        <StatusBadge register="wants-a-human" label="Waiting on you" />
      {:else}
        <StatusBadge register="in-motion" label="Running" />
      {/if}
      {#if !worker}
        <button
          type="button"
          class="btn small"
          disabled={actionBusy(`stop-${session.id}`)}
          onclick={() => runAction(`stop-${session.id}`, () => stopSession(session.id))}
        >
          <Icon name="stop" /><span>Stop</span>
        </button>
      {:else if !held}
        {@render cancelButton(worker.run_id)}
      {/if}
    </div>
    {@render workWithin(within, `Running for ${sessionTitle(session)}`)}
  </li>
{/snippet}

{#snippet workRow(item: RunningWork, held: boolean)}
  {#if item.kind === "run"}
    {@render workflowRow(item.run, item.within, held)}
  {:else}
    {@render sessionRow(item.session, item.within, held)}
  {/if}
{/snippet}

{#snippet workWithin(within: RunningWork[], label: string)}
  {#if within.length > 0}
    <ul class="ruled-list within" aria-label={label}>
      {#each within as item (item.kind === "run" ? item.run.id : item.session.id)}
        {@render workRow(item, true)}
      {/each}
    </ul>
  {/if}
{/snippet}

<div class="page-column activity">
  <header class="page-head">
    <div>
      <h1>Activity</h1>
      <p>What is waiting for you and what is running, across every session, and the record of what was done.</p>
    </div>
    <div class="segmented" role="group" aria-label="What to show">
      <button type="button" aria-pressed={view === "now"} onclick={() => (view = "now")}>Now</button>
      <button type="button" aria-pressed={view === "record"} onclick={() => (view = "record")}>Record</button>
    </div>
  </header>

  {#if view === "record"}
    <ActivityRecord {onNavigate} {modelCalls} />
  {:else}
    {#if actionError}
      <p class="notice error" role="alert"><span>{actionError}</span></p>
    {/if}
    {#if loadError}
      <p class="notice error" role="alert">
        <span>{loadError}</span>
        <button type="button" class="text-btn" onclick={loadOverview} disabled={isLoading}>Reload</button>
      </p>
    {/if}

    {#if !overview}
      {#if isLoading}<p class="quiet" aria-live="polite">Loading activity…</p>{/if}
    {:else}
      {@const health = HEALTH[overview.gateway.health] ?? { register: "not-yet" as Register, words: overview.gateway.health }}
      <p class="gateway">
        <StatusBadge register={health.register} label={health.words} />
        <span>
          {workingLine} running ·
          {count(overview.gateway.active_connection_count, "window")} open
        </span>
      </p>
      {#if overview.gateway.shutdown_requested}
        <p class="notice warning" role="status"><span>The gateway is shutting down.</span></p>
      {/if}
      {#each troubles as trouble}
        <p class="notice warning">
          <span>{trouble.words}</span>
          <a href={trouble.href} onclick={follow}>{trouble.link}</a>
        </p>
      {/each}

      {#snippet agentQuestion(question: import("../protocol/AgentQuestion").AgentQuestion)}
        <li class="question">
          <p class="question-head">
            <span class="by">Asked by {sessionsById.get(question.session_id)?.agent_display_name ?? question.agent_id}</span>
            <a href={conversationPath(question.session_id)} onclick={follow}>Open session</a>
          </p>
          <AgentQuestionCard {question} refresh={loadOverview} />
        </li>
      {/snippet}

      {#if questions.some(q => !q.waiting)}
        <section class="group" aria-label="Optional questions">
          <h2>Optional questions</h2>
          <ul class="ruled-list">
            {#each questions.filter(q => !q.waiting) as question (question.id)}
              {@render agentQuestion(question)}
            {/each}
          </ul>
        </section>
      {/if}

      <section class="group" aria-labelledby="activity-waiting">
        <h2 id="activity-waiting">Waiting on you{#if waitingCount > 0}<span class="tag">{waitingCount}</span>{/if}</h2>
        {#if waitingCount === 0}
          <p class="quiet">Nothing is waiting on you.</p>
        {:else}
          <ul class="ruled-list">
            {#each questions.filter(q => q.waiting) as question (question.id)}
              {@render agentQuestion(question)}
            {/each}
            {#each overview.approvals as approval (approval.id)}
              {@const sessionId = approvalSessionId(approval)}
              {@const asking = askingSession(approval)}
              <li class="question">
                <p class="question-head">
                  <span class="by">asked by {asking?.agent_display_name ?? approval.agent_id}</span>
                  {#if asking?.workflow_worker}{@render partOf(asking.workflow_worker)}{/if}
                  {#if sessionId}<a href={conversationPath(sessionId)} onclick={follow}>Open session</a>{/if}
                </p>
                <p class="question-prompt">{approval.prompt}</p>
                {#if approval.tool_arguments != null && approval.subject.kind !== "sign_in"}
                  <details class="call">
                    <summary>The call{approval.tool_name ? `: ${approval.tool_name}` : ""}</summary>
                    <QuestionArguments args={approval.tool_arguments} />
                  </details>
                {/if}
                <QuestionAnswers
                  small
                  subject={approval.subject}
                  alternatives={approval.alternatives}
                  offered={approval.offered}
                  onceDuration={approval.once_duration}
                  busy={actionBusy(`approve-${approval.id}`) ? "allow" : actionBusy(`reject-${approval.id}`) ? "deny" : null}
                  disabled={activeActionKey !== null}
                  onAllow={(...choice) => runAction(`approve-${approval.id}`, () => allow(approval, ...choice))}
                  onDeny={() => runAction(`reject-${approval.id}`, () => rejectPendingAction(approval.id, "denied from the activity page"))}
                />
              </li>
            {/each}
            {#each askingRuns as run (run.id)}
              {@render askingRow(run)}
            {/each}
          </ul>
        {/if}
      </section>

      <section class="group" aria-labelledby="activity-running">
        <h2 id="activity-running">Running{#if runningCount > 0}<span class="tag">{runningCount}</span>{/if}</h2>
        {#each cancellationRequests.filter((item) => openRunIds.has(item.id)) as { id: runId } (runId)}
          <p class="quiet">Cancellation requested. <a href={runPath(runId)} onclick={follow}>View run</a></p>
        {/each}
        {#if runningCount === 0}
          <p class="quiet">Nothing is running.</p>
        {:else}
          <ul class="ruled-list">
            {#each scripts as schedule (schedule.id)}
              <li class="row">
                <div class="row-text">
                  <a class="row-title" href="/schedules" onclick={follow}>{scheduleName(schedule)}</a>
                  <p class="row-meta"><span>Script of a schedule</span></p>
                </div>
                <StatusBadge register="in-motion" label="Running" />
                <button
                  type="button"
                  class="btn small"
                  disabled={actionBusy(`script-${schedule.id}`)}
                  onclick={() => runAction(`script-${schedule.id}`, () => stopScheduleScript(schedule.id))}
                >
                  <Icon name="stop" /><span>Stop script</span>
                </button>
              </li>
            {/each}
            {#each work as item (item.kind === "run" ? item.run.id : item.session.id)}
              {@render workRow(item, false)}
            {/each}
          </ul>
        {/if}
      </section>

      {#if waitingRuns.length}
        <section class="group" aria-labelledby="activity-parked">
          <h2 id="activity-parked">Waiting workflows<span class="tag">{waitingRuns.length}</span></h2>
          <ul class="ruled-list">
            {#each waitingRuns as run (run.id)}
              {@render workflowRow(run, [], false)}
            {/each}
          </ul>
        </section>
      {/if}

      <section class="group" aria-labelledby="activity-recent">
        <h2 id="activity-recent">Last active</h2>
        {#each cancellationRequests.filter((item) => !openRunIds.has(item.id)) as item (item.id)}
          <p class="quiet">Workflow ended. <a href={runPath(item.id)} onclick={follow}>{item.name}</a></p>
        {/each}
        {#if settled.length === 0}
          <p class="quiet">No other session has been active.</p>
        {:else}
          <ul class="ruled-list">
            {#each settled as session (session.id)}
              {@const ending = session.ending ? ENDINGS[session.ending] : null}
              <li class="row">
                <div class="row-text">
                  <a class="row-title" href={conversationPath(session.id)} onclick={follow}>{sessionTitle(session)}</a>
                  <p class="row-meta">
                    <span>{session.topic_name}</span>
                    <span>{session.agent_display_name}</span>
                    {@render provenance(session)}
                    {#if session.has_active_connection}<span>Open in a window</span>{/if}
                  </p>
                </div>
                {#if ending}<StatusBadge register={ending.register} label={ending.words} />{/if}
                <time datetime={session.last_activity} title={momentWords(session.last_activity)}>{relativeTime(session.last_activity)}</time>
              </li>
            {/each}
          </ul>
        {/if}
      </section>

      <section class="group" aria-labelledby="activity-elsewhere">
        <h2 id="activity-elsewhere">Set up elsewhere</h2>
        <ul class="ruled-list">
          <li>
            <a class="place-row reactive" href="/schedules" onclick={follow}>
              <Icon name="schedules" /><span class="place-name">Schedules</span><span class="place-words">{scheduleLine}</span><Icon name="chevron" />
            </a>
          </li>
          <li>
            <a class="place-row reactive" href="/settings/channels" onclick={follow}>
              <Icon name="link" /><span class="place-name">Channels</span><span class="place-words">{channelLine}</span><Icon name="chevron" />
            </a>
          </li>
          <li>
            <a class="place-row reactive" href="/settings/devices" onclick={follow}>
              <Icon name="device" /><span class="place-name">Devices</span><span class="place-words">{deviceLine}</span><Icon name="chevron" />
            </a>
          </li>
        </ul>
      </section>
    {/if}
  {/if}
</div>

<style>
  .gateway {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-3);
    padding-bottom: var(--space-3);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  .group {
    padding-top: var(--space-6);
  }

  h2 {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    padding-bottom: var(--space-3);
    font-size: var(--font-title-3);
    font-weight: 600;
  }

  .quiet {
    color: var(--ink-mute);
    font-size: var(--font-body-sm);
  }

  a:not(.place-row, .btn) {
    color: var(--accent-text);
    text-decoration: underline;
    text-underline-offset: 0.15em;
  }

  .notice a {
    margin-left: auto;
  }

  .question {
    display: grid;
    gap: var(--space-2);
    padding: var(--space-4) 0;
  }

  .question-head {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: var(--space-1) var(--space-3);
    font-size: var(--font-body-sm);
  }

  .by {
    color: var(--ink-mute);
  }

  .question-prompt {
    max-width: var(--measure);
    overflow-wrap: anywhere;
    color: var(--ink);
    line-height: 1.5;
    white-space: pre-wrap;
  }

  .call summary {
    color: var(--ink-mute);
    font-size: var(--font-body-sm);
    cursor: pointer;
  }

  .row {
    display: flex;
    align-items: center;
    gap: var(--space-4);
    padding: var(--space-3) 0;
  }

  .row-text {
    flex: 1;
    min-width: 0;
  }

  a.row-title {
    display: block;
    overflow: hidden;
    color: var(--ink);
    font-weight: 500;
    text-decoration: none;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  a.row-title:hover {
    text-decoration: underline;
    text-underline-offset: 0.15em;
  }

  .row-meta {
    display: flex;
    flex-wrap: wrap;
    gap: 0 var(--space-3);
    padding-top: 0.1rem;
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .row-given {
    display: -webkit-box;
    overflow: hidden;
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    -webkit-box-orient: vertical;
    -webkit-line-clamp: 2;
    line-clamp: 2;
  }

  .within {
    margin-left: var(--space-5);
    border-top: 1px solid var(--rule-soft);
  }

  .row-error {
    padding-top: var(--space-1);
    color: var(--error);
    font-size: var(--font-label-md);
  }

  time {
    font-variant-numeric: tabular-nums;
  }

  .row > time {
    flex: none;
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .place-row {
    display: flex;
    align-items: center;
    gap: var(--space-3);
    padding: var(--space-3) var(--space-2);
    color: var(--ink-mute);
    text-decoration: none;
    transition: background 0.15s;
  }

  .place-row:hover {
    background: var(--surface-2);
  }

  .place-name {
    flex: none;
    width: 7rem;
    color: var(--ink);
    font-weight: 500;
  }

  .place-words {
    flex: 1;
    min-width: 0;
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  @media (max-width: 640px) {
    .row {
      flex-wrap: wrap;
      gap: var(--space-2) var(--space-3);
    }

    .row-text {
      flex-basis: 100%;
    }

    .place-row {
      flex-wrap: wrap;
    }

    .place-words {
      flex-basis: 100%;
      order: 3;
    }
  }
</style>
