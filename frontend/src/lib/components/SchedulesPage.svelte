<!--
  Schedules: work an agent starts on a timetable. One place to make a
  schedule, change it, pause it, run it now, delete it and read what its
  runs did.
-->
<script lang="ts">
  import RenderedMarkdown from "./RenderedMarkdown.svelte";
  import { onMount, tick } from "svelte";
  import "./settings/controls.css";
  import AllowAfterAll from "./AllowAfterAll.svelte";
  import Icon from "./Icon.svelte";
  import StatusBadge from "./StatusBadge.svelte";
  import { ApiError } from "../api/error";
  import { createSchedule } from "../api/workflows";
  import {
    deleteSchedule,
    fetchScheduleRuns,
    listSchedules,
    pauseSchedule,
    resumeSchedule,
    sendScheduleRunAgain,
    stopScheduleScript,
    triggerSchedule,
    updateSchedule,
  } from "../api/operator";
  import { listEffectiveAgentDefinitions } from "../api/agent-definitions";
  import { listChannelLinks } from "../api/channels";
  import { listRecentSessions } from "../api/sessions";
  import { openSharedWorkSurfaceChannel, type WorkSurfaceChannel } from "../api/work-surface";
  import { LINKED_BY_CODE } from "../channel-names";
  import { watchGatewaySignals, WORK_SIGNALS } from "../gateway-signal-updates";
  import { messagePreview } from "../message-preview";
  import { allowedWords } from "../question-words";
  import { originLabel, workedRun } from "../session-origin-label";
  import { browserTimeZone, timeZoneChoices, timeZoneWords } from "../person-time-zone";
  import { passedOneShot, runUnsettled, UNSETTLED_RUN_REFRESH_MS } from "../one-shot-runs";
  import { conversationPath } from "../router";
  import {
    agentMissingWords,
    atItsScript,
    canSendAgain,
    checkWords,
    deliveryWords,
    destinationWords,
    INTERVAL_UNITS,
    intervalParts,
    intervalText,
    LOCAL_LOG,
    momentWords,
    runDueWords,
    runOutcomeWords,
    runRegister,
    runNowWords,
    runStateWords,
    runTriggerWords,
    scheduleDestinations,
    scheduleName,
    scheduleRegister,
    scheduleStatusWords,
    SCRIPT_WOKE_AGENT,
    scriptRunning,
    scriptRunWords,
    scriptTrouble,
    scriptWords,
    scriptWrote,
    sendAgainWords,
    targetKey,
    undeliveredWords,
    webAddresses,
    whenWords,
    type IntervalUnit,
  } from "../schedule-words";
  import { listPendingQuestions } from "../protocol/client";
  import type { ApprovalSummary } from "../protocol/ApprovalSummary";
  import type { DeliveryRoutingRequest } from "../protocol/DeliveryRoutingRequest";
  import type { DeliveryTarget } from "../protocol/DeliveryTarget";
  import type { EffectiveAgentDefinitionResponse } from "../protocol/EffectiveAgentDefinitionResponse";
  import type { GateConfig } from "../protocol/GateConfig";
  import type { RecentSession } from "../protocol/RecentSession";
  import type { RunDelivery } from "../protocol/RunDelivery";
  import type { Schedule } from "../protocol/Schedule";
  import type { ScheduleRun } from "../protocol/ScheduleRun";
  import type { ScheduleScript } from "../protocol/ScheduleScript";
  import type { ScheduleSpec } from "../protocol/ScheduleSpec";
  import type { ScriptFollowUp } from "../protocol/ScriptFollowUp";
  import type { UpdateScheduleRequest } from "../protocol/UpdateScheduleRequest";
  import type { SessionPolicy } from "../protocol/SessionPolicy";
  import type { Topic } from "../types";

  interface Props {
    generalName?: string;
    /** The topic a new schedule's sessions start in unless another is chosen; null for none. */
    topicId: string | null;
    topics?: Topic[];
    onNavigate?: (path: string) => void;
    channelFactory?: () => WorkSurfaceChannel;
  }

  let { topicId, topics = [], generalName = "General", onNavigate, channelFactory }: Props = $props();

  // ---- The schedules and their runs -----------------------------------------

  let schedules = $state<Schedule[]>([]);
  let listError = $state<string | null>(null);
  let loaded = $state(false);
  // Newest run first, for each schedule whose runs have been read.
  let runsById = $state<Record<string, ScheduleRun[]>>({});
  let openRunsId = $state<string | null>(null);
  let confirmingDeleteId = $state<string | null>(null);
  let busyId = $state<string | null>(null);
  let error = $state<string | null>(null);
  let notice = $state<string | null>(null);

  function reasonFrom(err: unknown, fallback: string): string {
    // The gateway puts the kind of refusal before its reason, which is what
    // the person needs.
    return err instanceof Error ? err.message.replace(/^validation error: /, "") : fallback;
  }

  // What each schedule asked for and was not allowed.
  let refusedById = $state<Record<string, ApprovalSummary[]>>({});

  async function readRefused(generation: number): Promise<void> {
    try {
      const { approvals } = await listPendingQuestions(null, null, true);
      const byId: Record<string, ApprovalSummary[]> = {};
      for (const question of approvals) {
        if (question.schedule_id) (byId[question.schedule_id] ??= []).push(question);
      }
      if (generation === listGeneration) refusedById = byId;
    } catch (err) {
      console.warn("Could not read what was refused to the schedules:", err);
    }
  }

  let listGeneration = 0;
  const runGenerations = new Map<string, number>();
  let runErrors = $state<Record<string, string | undefined>>({});
  let readingRuns = $state<Record<string, boolean>>({});

  async function readRuns(id: string): Promise<void> {
    const generation = (runGenerations.get(id) ?? 0) + 1;
    runGenerations.set(id, generation);
    readingRuns[id] = true;
    runErrors[id] = undefined;
    try {
      const { runs } = await fetchScheduleRuns(id);
      if (runGenerations.get(id) === generation) runsById[id] = runs.toReversed();
    } catch (err) {
      if (runGenerations.get(id) === generation) runErrors[id] = reasonFrom(err, "Could not load runs.");
    } finally {
      if (runGenerations.get(id) === generation) readingRuns[id] = false;
    }
  }

  // A one-off schedule whose moment has passed reports its run in place of
  // its status, so those runs are read with the list; the rest are read when
  // their history is opened.
  async function loadSchedules(): Promise<void> {
    const generation = ++listGeneration;
    try {
      const [result] = await Promise.all([listSchedules(), readRefused(generation)]);
      if (generation !== listGeneration) return;
      schedules = result.schedules;
      listError = null;
    } catch (err) {
      if (generation !== listGeneration) return;
      listError = reasonFrom(err, "Could not load schedules.");
    }
    // Run history has its own endpoint. Run now opens it even when the
    // schedule list cannot be refreshed.
    const shown = schedules
      .filter((schedule) => passedOneShot(schedule) || schedule.id === openRunsId)
      .map((schedule) => schedule.id);
    await Promise.all(shown.map(readRuns));
    if (generation === listGeneration) loaded = true;
  }

  onMount(() => {
    void loadSchedules();
    const channel = (channelFactory ?? openSharedWorkSurfaceChannel)();
    channel.onSignal(({ type }) => {
      if (type === "agent_definitions_changed" || type === "settings_changed" || type === "lagged") agentReads.clear();
    });
    channel.onReconnect(() => agentReads.clear());
    return watchGatewaySignals(WORK_SIGNALS, async () => {
      await Promise.all([
        loadSchedules(),
        formOpen && policy === "continuation" && !editing ? loadSessions() : undefined,
      ]);
    }, () => channel);
  });

  function latestRun(schedule: Schedule): ScheduleRun | undefined {
    return passedOneShot(schedule) ? runsById[schedule.id]?.[0] : undefined;
  }

  // A newer overlap skip can sit above the run that is still working.
  $effect(() => {
    const watched = schedules
      .filter(({ id }) => !readingRuns[id] && (runsById[id]?.some(runUnsettled) || busyId === id))
      .map(({ id }) => id);
    if (!watched.length) return;
    const timer = setTimeout(() => {
      for (const id of watched) void readRuns(id);
    }, UNSETTLED_RUN_REFRESH_MS);
    return () => clearTimeout(timer);
  });

  async function act(schedule: Schedule, task: () => Promise<string | null>): Promise<void> {
    error = null;
    notice = null;
    busyId = schedule.id;
    try {
      notice = await task();
      await loadSchedules();
    } catch (err) {
      error = reasonFrom(err, "Action failed.");
    } finally {
      busyId = null;
    }
  }

  function runNow(schedule: Schedule): Promise<void> {
    return act(schedule, async () => {
      const { run } = await triggerSchedule(schedule.id);
      openRunsId = schedule.id;
      return runNowWords(run);
    });
  }

  function stopScript(schedule: Schedule): Promise<void> {
    return act(schedule, async () => {
      await stopScheduleScript(schedule.id);
      return "Script stopped. The schedule is unchanged.";
    });
  }

  /** To the run's outstanding destinations, or to `only` one of them. */
  function sendAgain(schedule: Schedule, run: ScheduleRun, only?: RunDelivery): Promise<void> {
    return act(schedule, async () => {
      try {
        const chosen = only ? [only] : (run.deliveries ?? []).filter((one) => one.next_to_send);
        await sendScheduleRunAgain(schedule.id, run.id, {
          destination: only?.position,
          expected: chosen.map(({ position, at }) => ({ position, at })),
        });
      } catch (err) {
        // A failed retry may still have reached some destinations.
        await loadSchedules();
        throw err;
      }
      return "Sent again, and this time it arrived.";
    });
  }

  function setPaused(schedule: Schedule, paused: boolean): Promise<void> {
    return act(schedule, async () => {
      try {
        await (paused ? pauseSchedule(schedule.id) : resumeSchedule(schedule.id));
      } catch (err) {
        if (!(err instanceof ApiError && err.is("conflict"))) throw err;
        await loadSchedules();
        throw new Error("This schedule changed. Check its current status and try again.");
      }
      return null;
    });
  }

  function remove(schedule: Schedule): Promise<void> {
    return act(schedule, async () => {
      await deleteSchedule(schedule.id);
      confirmingDeleteId = null;
      if (editing?.id === schedule.id) closeForm();
      return "Schedule deleted.";
    });
  }

  async function reviewDestinations(schedule: Schedule): Promise<void> {
    const runId = schedule.undelivered?.run_id;
    openRunsId = schedule.id;
    await readRuns(schedule.id);
    await tick();
    document.getElementById(`schedule-run-${runId}`)?.scrollIntoView({ block: "start" });
  }

  async function toggleRuns(schedule: Schedule): Promise<void> {
    if (openRunsId === schedule.id) {
      openRunsId = null;
      return;
    }
    openRunsId = schedule.id;
    await readRuns(schedule.id);
  }

  // ---- Words for a schedule ---------------------------------------------------

  // A catalogue includes every agent's model choices. Reuse the read across
  // run updates until a definition changes or signal delivery has a gap.
  const agentReads = new Map<string, Promise<EffectiveAgentDefinitionResponse[]>>();
  let agentErrors = $state<Record<string, string>>({});
  let agentsByScope = $state<Record<string, EffectiveAgentDefinitionResponse[]>>({});

  function topicName(id: string | null | undefined): string {
    if (!id) return generalName;
    return topics.find((topic) => topic.id === id)?.name ?? "a topic that no longer exists";
  }

  function agentName(id: string, scope?: string | null): string {
    return agentsByScope[scope ?? ""]?.find((agent) => agent.id === id)?.display_name ?? id;
  }

  function whereWords(session: SessionPolicy): string {
    return session.policy === "fresh"
      ? `A new session each time, in ${topicName(session.topic_id)}, as ${agentName(session.agent_id, session.topic_id)}`
      : "Continues a session";
  }

  function destinationsWords(schedule: Schedule): string {
    const targets = scheduleDestinations(schedule);
    const addresses = webAddresses(targets);
    return targets.map((target) => destinationWords(target, addresses)).join(", ") || "Nowhere; it is kept with its runs";
  }

  function follow(event: MouseEvent): void {
    if (!onNavigate || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey || event.button !== 0) return;
    const path = (event.currentTarget as HTMLAnchorElement).getAttribute("href");
    if (path) {
      event.preventDefault();
      onNavigate(path);
    }
  }

  // ---- The form: a new schedule, or changes to one ---------------------------

  let formGeneration = 0;
  let formOpen = $state(false);
  // The schedule being changed; null while the form makes a new one.
  let editing = $state<Schedule | null>(null);
  const currentSchedule = $derived(schedules.find(({ id }) => id === editing?.id));
  const pauseLost = $derived(editing?.status === "paused" && currentSchedule && currentSchedule.status !== "paused");
  let saving = $state(false);
  let formError = $state<string | null>(null);
  let formElement: HTMLFormElement | undefined = $state();

  let message = $state("");
  let kind = $state<ScheduleSpec["kind"]>("interval");
  let everyCount = $state(1);
  let everyUnit = $state<IntervalUnit>("hour");
  let cron = $state("0 0 9 * * *");
  let timeZone = $state(browserTimeZone());
  // Empty for a schedule that goes on until it is paused or deleted.
  let times = $state<number | null>(null);
  let at = $state("");
  let policy = $state<SessionPolicy["policy"]>("fresh");
  let formTopicId = $state("");
  let agentId = $state("");
  let continuedSessionId = $state("");
  let scriptEnabled = $state(false);
  let scriptCommand = $state("");
  let scriptThen = $state<ScriptFollowUp>("wake_agent");
  // Empty for the time the agent's own commands have.
  let scriptLimit = $state<number | null>(null);
  // One name to a line, as the script's needs are listed.
  let scriptNeeds = $state("");
  // With a script that is the whole job there is no agent to wake, so
  // nothing to check first either.
  const wakesAgent = $derived(!scriptEnabled || scriptThen === "wake_agent");
  let gateEnabled = $state(false);
  let gateModel = $state("");
  let gateCriteria = $state("");
  // One workspace-relative path to a line: what the check reads before deciding.
  let gateFiles = $state("");

  // The chats linked to Swage that a message can be sent to.
  let linkedChats = $state<DeliveryTarget[]>([]);
  let linksError = $state<string | null>(null);
  // Where the schedule being changed already sends, so that a destination
  // which is no linked chat stays unless the person takes it off.
  let keptTargets = $state<DeliveryTarget[]>([]);
  // The chosen destinations, by `targetKey`.
  let chosenTargets = $state<string[]>([]);
  let addresses = $state<string[]>([""]);
  const offeredTargets = $derived(
    [...new Map([...keptTargets, ...linkedChats, LOCAL_LOG].map((target) => [targetKey(target), target])).entries()],
  );

  let sessions = $state<RecentSession[]>([]);
  let sessionsError = $state<string | null>(null);

  const agents = $derived(agentsByScope[formTopicId] ?? []);
  const builtinAgent = $derived(agents.find((agent) => agent.is_default) ?? agents.find((agent) => agent.is_builtin && agent.selectable));
  const offeredAgents = $derived(agents.filter((agent) => agent.selectable));

  // An agent id can mean different definitions in different topics.
  $effect(() => {
    const scopes = new Set(schedules.map(({ session }) => session.policy === "fresh" ? session.topic_id ?? "" : ""));
    if (formOpen && !editing) scopes.add(formTopicId);
    let current = true;
    for (const scope of scopes) {
      const read = agentReads.get(scope) ?? listEffectiveAgentDefinitions(scope || null);
      agentReads.set(scope, read);
      read.then((definitions) => {
        if (!current || agentReads.get(scope) !== read) return;
        agentsByScope[scope] = definitions;
        delete agentErrors[scope];
      }).catch((err: unknown) => {
        if (agentReads.get(scope) !== read) return;
        agentReads.delete(scope);
        delete agentsByScope[scope];
        agentErrors[scope] = reasonFrom(err, "Could not load agents.");
      });
    }
    return () => { current = false; };
  });

  async function loadLinkedChats(generation: number): Promise<void> {
    try {
      const links = await listChannelLinks();
      if (generation !== formGeneration) return;
      linkedChats = links.flatMap(({ integration, account, conversation }) => {
        const known = LINKED_BY_CODE.find((candidate) => candidate === integration);
        return known ? [{ kind: "channel" as const, integration: known, account, conversation }] : [];
      });
      linksError = null;
    } catch (err) {
      if (generation !== formGeneration) return;
      linksError = reasonFrom(err, "The linked chats could not be read.");
    }
  }

  let sessionGeneration = 0;
  async function loadSessions(): Promise<void> {
    const generation = ++sessionGeneration;
    try {
      const entries = await listRecentSessions(null);
      if (generation !== sessionGeneration) return;
      sessions = entries.flatMap((entry) => [
        ...(entry.source.kind === "conversation" ? [entry.source.session] : []),
        ...entry.automated,
      ]).filter((session) => session.origin.kind !== "memory_curation");
      if (!sessions.some(({ id }) => id === continuedSessionId)) continuedSessionId = "";
      sessionsError = null;
    } catch (err) {
      if (generation === sessionGeneration) sessionsError = reasonFrom(err, "Could not load sessions.");
    }
  }

  $effect(() => {
    if (!formOpen || editing || policy !== "continuation") return;
    sessions = [];
    sessionsError = null;
    continuedSessionId = "";
    void loadSessions();
    return () => { sessionGeneration++; };
  });

  function sessionName(session: RecentSession): string {
    const direct = session.origin.kind === "direct";
    const worker = session.workflow_worker;
    const words = worker?.label ?? session.opening_message ?? session.message_preview;
    const said = words ? messagePreview(words) : direct ? "New session" : null;
    return [direct ? null : originLabel(session), said, worker ? workedRun(worker) : null, session.topic_name, direct ? null : momentWords(session.created_at)].filter(Boolean).join(" · ");
  }

  const sessionChoices = $derived.by(() => {
    const labels = sessions.map(sessionName);
    const counts = new Map<string, number>();
    for (const label of labels) counts.set(label, (counts.get(label) ?? 0) + 1);
    return sessions.map(({ id }, index) => {
      const label = labels[index];
      return { id, label: counts.get(label) === 1 ? label : `${label} · ${id}` };
    });
  });

  // A datetime-local input reads and gives local time with no zone.
  function localInputValue(iso: string): string {
    const date = new Date(iso);
    const two = (part: number) => String(part).padStart(2, "0");
    return `${date.getFullYear()}-${two(date.getMonth() + 1)}-${two(date.getDate())}T${two(date.getHours())}:${two(date.getMinutes())}:${two(date.getSeconds())}`;
  }

  function fillGate(gate: GateConfig | null | undefined): void {
    gateEnabled = Boolean(gate);
    gateModel = gate?.model ?? "";
    gateCriteria = gate?.criteria ?? "";
    gateFiles = (gate?.observations ?? []).map((observation) => observation.path).join("\n");
  }

  function fillScript(script: ScheduleScript | null | undefined): void {
    scriptEnabled = Boolean(script);
    scriptCommand = script?.command ?? "";
    scriptThen = script?.then ?? "wake_agent";
    scriptLimit = script?.timeout_secs ?? null;
    scriptNeeds = (script?.needs ?? []).join("\n");
  }

  function fillDestinations(schedule: Schedule | null): void {
    const targets = schedule ? scheduleDestinations(schedule) : [LOCAL_LOG];
    addresses = webAddresses(targets);
    if (!addresses.length) addresses = [""];
    keptTargets = targets.filter((target) => target.kind !== "webhook");
    chosenTargets = keptTargets.map(targetKey);
  }

  /** Offer a field for one more web address, or the empty one there already is. */
  async function addAddress(): Promise<void> {
    let index = addresses.findIndex((url) => !url.trim());
    if (index < 0) index = addresses.push("") - 1;
    await tick();
    document.getElementById(`schedule-address-${index}`)?.focus();
  }

  function destinationFields(): string {
    return JSON.stringify([chosenTargets.toSorted(), addresses.map((url) => url.trim()).filter(Boolean)]);
  }

  function timingFields(): string {
    if (kind === "interval") return JSON.stringify([intervalText(everyCount, everyUnit), times ?? null]);
    if (kind === "cron") return JSON.stringify([cron.trim(), timeZone, times ?? null]);
    return at;
  }

  function gateFields(): string {
    return gateEnabled && wakesAgent ? JSON.stringify([gateModel, gateCriteria, gateFiles]) : "";
  }

  function namedNeeds(): string[] {
    return scriptNeeds.split("\n").map((name) => name.trim()).filter(Boolean);
  }

  function scriptFields(): string {
    return scriptEnabled ? JSON.stringify([scriptCommand, scriptThen, scriptLimit ?? null, namedNeeds()]) : "";
  }

  let initialTiming = "";
  let initialGate = "";
  let initialScript = "";
  let initialDestinations = "";

  function openForm(schedule: Schedule | null): void {
    formGeneration++;
    saving = false;
    editing = schedule;
    formError = null;
    message = schedule?.message ?? "";
    fillGate(schedule?.gate);
    fillScript(schedule?.script);
    fillDestinations(schedule);
    linkedChats = [];
    linksError = null;
    void loadLinkedChats(formGeneration);
    timeZone = browserTimeZone();
    times = null;
    if (schedule) {
      const spec = schedule.spec;
      kind = spec.kind;
      if (spec.kind !== "one_shot") times = spec.times ?? null;
      if (spec.kind === "interval") {
        const parts = intervalParts(spec.every);
        everyCount = parts?.count ?? 1;
        everyUnit = parts?.unit ?? "hour";
      } else if (spec.kind === "cron") {
        cron = spec.cron;
        timeZone = spec.time_zone ?? "UTC";
      } else {
        at = localInputValue(spec.at);
      }
    } else {
      policy = "fresh";
      formTopicId = topicId ?? "";
      agentId = "";
    }
    initialTiming = timingFields();
    initialGate = gateFields();
    initialScript = scriptFields();
    initialDestinations = destinationFields();
    formOpen = true;
    // The form opens above the list, which may be scrolled out of sight.
    queueMicrotask(() => {
      formElement?.scrollIntoView({ block: "nearest" });
      formElement?.querySelector<HTMLTextAreaElement>("#schedule-message")?.focus();
    });
  }

  function closeForm(): void {
    formGeneration++;
    formOpen = false;
    editing = null;
    formError = null;
  }

  function timesFromForm(): { times?: number } {
    if (times === null || times === undefined) return {};
    if (!Number.isInteger(times) || times < 1) {
      throw new Error("Enter how many runs to stop after as a whole number of 1 or more, or leave it empty.");
    }
    return { times };
  }

  function specFromForm(): ScheduleSpec {
    if (kind === "interval") {
      if (!Number.isInteger(everyCount) || everyCount < 1) {
        throw new Error("Enter a whole number of 1 or more.");
      }
      return { kind: "interval", every: intervalText(everyCount, everyUnit), ...timesFromForm() };
    }
    if (kind === "cron") {
      if (!cron.trim()) throw new Error("Enter a cron expression.");
      return { kind: "cron", cron: cron.trim(), time_zone: timeZone, ...timesFromForm() };
    }
    if (!at) throw new Error("Choose a date and time.");
    return { kind: "one_shot", at: new Date(at).toISOString(), time_zone: browserTimeZone() };
  }

  function sessionFromForm(): SessionPolicy {
    if (policy === "continuation") {
      if (sessionsError || !continuedSessionId) throw new Error("Choose the session to continue.");
      return { policy: "continuation", session_id: continuedSessionId };
    }
    const agent = agentId || builtinAgent?.id;
    if (!agent || !offeredAgents.some(({ id }) => id === agent)) throw new Error("Choose the agent to run as.");
    return formTopicId
      ? { policy: "fresh", topic_id: formTopicId, agent_id: agent }
      : { policy: "fresh", agent_id: agent };
  }

  function gateFromForm(): GateConfig | null {
    if (!gateEnabled || !wakesAgent) return null;
    if (!gateModel.trim()) throw new Error("Enter a model for the check, or turn the check off.");
    return {
      model: gateModel.trim(),
      criteria: gateCriteria.trim() || null,
      observations: gateFiles
        .split("\n")
        .map((line) => line.trim())
        .filter(Boolean)
        .map((path) => ({ kind: "file" as const, path })),
    };
  }

  function scriptFromForm(): ScheduleScript | null {
    if (!scriptEnabled) return null;
    if (!scriptCommand.trim()) throw new Error("Enter a script, or turn it off.");
    const limit = scriptLimit ?? null;
    if (limit !== null && (!Number.isInteger(limit) || limit < 1)) {
      throw new Error("Enter a whole number of seconds, or leave it blank.");
    }
    return { command: scriptCommand, then: scriptThen, timeout_secs: limit, needs: namedNeeds() };
  }

  function routingFromForm(latest?: Schedule): DeliveryRoutingRequest | null {
    let targets = offeredTargets.filter(([key]) => chosenTargets.includes(key)).map(([, target]) => target);
    for (const address of addresses.map((url) => url.trim()).filter(Boolean)) {
      if (!URL.canParse(address) || !/^https?:$/.test(new URL(address).protocol)) {
        throw new Error("Give the web address in full, starting with https:// or http://, or leave it empty.");
      }
      targets.push({ kind: "webhook", url: address });
    }
    if (editing && latest) {
      // Only apply the person's changes. A refresh while Edit was open
      // may have added or removed other destinations.
      const original = new Set(scheduleDestinations(editing).map(targetKey));
      const current = new Map(scheduleDestinations(latest).map((target) => [targetKey(target), target]));
      const selected = new Set(targets.map(targetKey));
      for (const key of original) {
        if (!selected.has(key) && !current.has(key)) {
          throw new Error("That destination changed while you were editing. Reopen the schedule to review it before saving.");
        }
      }
      targets = targets.filter((target) => !original.has(targetKey(target)) || current.has(targetKey(target)));
      for (const [key, target] of current) {
        if (!original.has(key) && !selected.has(key)) targets.push(target);
      }
    }
    if (!targets.length) throw new Error("Choose a destination, such as the gateway’s own log.");
    const explicit = targets.filter((target) => target.kind !== "local_storage");
    if (!editing && !explicit.length) return null;
    return {
      deliver_to_origin: false,
      explicit_targets: explicit,
      store_local_output: targets.some((target) => target.kind === "local_storage"),
    };
  }

  const editConflict = "This schedule changed while you were editing. Reopen it to review the changes before saving.";

  async function save(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    formError = null;
    notice = null;
    if (pauseLost) return;
    const instruction = message.trim();
    if (!instruction) {
      formError = wakesAgent ? "Enter instructions for the agent." : "Enter a description for the schedule.";
      return;
    }

    const generation = formGeneration;
    saving = true;
    try {
      if (editing) {
        // Supplying a spec re-arms the schedule, even for the same interval.
        const patch: UpdateScheduleRequest = {};
        if (instruction !== editing.message.trim()) patch.message = instruction;
        if (kind !== editing.spec.kind || timingFields() !== initialTiming) patch.spec = specFromForm();
        if (gateFields() !== initialGate) {
          const gate = gateFromForm();
          patch.gate = gate ? { action: "set", ...gate } : { action: "clear" };
        }
        if (scriptFields() !== initialScript) {
          const script = scriptFromForm();
          patch.script = script ? { action: "set", ...script } : { action: "clear" };
        }
        const latest = currentSchedule;
        if (!latest) throw new Error("This schedule is no longer listed. Reload schedules before saving.");
        if (destinationFields() !== initialDestinations) {
          patch.routing = routingFromForm(latest);
          patch.expected_routing = latest.routing;
        }
        if (Object.keys(patch).length === 0) {
          closeForm();
          return;
        }
        // Destinations were merged above. Keep unrelated changes, but never
        // replace a field edited elsewhere since this draft was opened.
        for (const key of ["message", "spec", "gate", "script"] as const) {
          if (patch[key] !== undefined && JSON.stringify(latest[key]) !== JSON.stringify(editing[key])) {
            throw new Error(editConflict);
          }
        }
        patch.expected_updated_at = latest.updated_at;
        await updateSchedule(editing.id, patch);
        if (generation === formGeneration) notice = "Schedule updated.";
      } else {
        const created = await createSchedule({
          message: instruction, spec: specFromForm(), session: sessionFromForm(), routing: routingFromForm(), gate: gateFromForm(),
          script: scriptFromForm(),
        });
        if (generation === formGeneration) notice = created.next_run_at
          ? `Schedule created. First run: ${momentWords(created.next_run_at)}.`
          : "Schedule created.";
      }
      if (generation === formGeneration) closeForm();
      await loadSchedules();
    } catch (err) {
      const conflict = err instanceof ApiError && err.is("conflict");
      const problem = conflict ? editConflict : reasonFrom(err, "Could not save schedule.");
      if (generation === formGeneration) formError = problem;
      else error = `Could not save “${messagePreview(instruction)}”. ${problem}`;
      if (conflict) await loadSchedules();
    } finally {
      if (generation === formGeneration) saving = false;
    }
  }
</script>

{#snippet sendAgainControl(schedule: Schedule, run: ScheduleRun)}
  <button type="button" class="btn small" onclick={() => sendAgain(schedule, run)} disabled={busyId === schedule.id}>
    <Icon name="retry" /><span>Send again</span>
  </button>
{/snippet}

{#snippet sendHereControl(schedule: Schedule, run: ScheduleRun, delivery: RunDelivery, to: string)}
  <button
    type="button"
    class="btn small"
    aria-label={`Send again to ${to} only`}
    onclick={() => sendAgain(schedule, run, delivery)}
    disabled={busyId === schedule.id}
  >
    <Icon name="retry" /><span>Send here only</span>
  </button>
{/snippet}

{#snippet stopControl(schedule: Schedule)}
  <button type="button" class="btn small" onclick={() => stopScript(schedule)} disabled={busyId === schedule.id}>
    <Icon name="stop" /><span>Stop script</span>
  </button>
{/snippet}

<div class="page-column schedules-page">
  <header class="page-head">
    <div>
      <h1>Schedules</h1>
      <p>Run times are shown in your local time.</p>
    </div>
    {#if !formOpen}
      <button type="button" class="btn primary reactive" onclick={() => openForm(null)}>
        <Icon name="plus" /><span>New schedule</span>
      </button>
    {/if}
  </header>

  {#if error || listError}
    <p class="notice error" role="alert">
      <span>{error ?? listError}</span>
      {#if listError}<button class="text-btn" type="button" onclick={loadSchedules}>Reload schedules</button>{/if}
    </p>
  {/if}
  {#if notice}
    <p class="notice success" role="status"><span>{notice}</span></p>
  {/if}

  {#if formOpen}
    <form class="settings-group schedule-form" bind:this={formElement} onsubmit={save} aria-labelledby="schedule-form-title">
      <div class="settings-group-head">
        <h2 id="schedule-form-title">{editing ? "Edit schedule" : "New schedule"}</h2>
      </div>

      <div class="setting">
        <label class="setting-text" for="schedule-message">
          Instruction
          <small>
            {wakesAgent
              ? "What the agent is asked to do each time it runs."
              : "What the schedule is for. No agent reads it: it names the schedule here and in any message that its script failed."}
          </small>
        </label>
        <div class="setting-control">
          <textarea id="schedule-message" class="input" rows="3" bind:value={message} placeholder="Read the inbox folder and summarise anything new."></textarea>
        </div>
      </div>

      <div class="setting">
        <span class="setting-text" id="schedule-when">
          When
          <small>{currentSchedule?.status === "paused" ? "This schedule stays paused until you resume it." : "Choose how often the schedule runs."}</small>
        </span>
        <div class="setting-control stack">
          <div class="segmented" role="group" aria-labelledby="schedule-when">
            <button type="button" aria-pressed={kind === "interval"} onclick={() => (kind = "interval")}>Every so often</button>
            <button type="button" aria-pressed={kind === "cron"} onclick={() => (kind = "cron")}>At set times</button>
            <button type="button" aria-pressed={kind === "one_shot"} onclick={() => (kind = "one_shot")}>Once</button>
          </div>
          {#if kind === "interval"}
            <div class="every">
              <label for="schedule-every-count">Every</label>
              <input id="schedule-every-count" class="input count" type="number" min="1" step="1" bind:value={everyCount} />
              <select class="input" aria-label="Unit of time" bind:value={everyUnit}>
                {#each INTERVAL_UNITS as unit (unit)}
                  <option value={unit}>{everyCount === 1 ? unit : `${unit}s`}</option>
                {/each}
              </select>
            </div>
          {:else if kind === "cron"}
            <input class="input mono" aria-label="Cron expression" bind:value={cron} spellcheck="false" />
            <p class="setting-note">
              Enter a cron expression, starting with seconds, then minutes, hours, day of the month, month and day of the week.
              <code>0 0 9 * * *</code> runs daily at 09:00.
              <code>0 30 17 * * Mon-Fri</code> runs at 17:30 on weekdays.
            </p>
            <div class="every">
              <label for="schedule-time-zone">Time zone</label>
              <select id="schedule-time-zone" class="input" bind:value={timeZone}>
                {#each timeZoneChoices(browserTimeZone(), timeZone) as zone (zone)}
                  <option value={zone}>{timeZoneWords(zone)}</option>
                {/each}
              </select>
            </div>
            <p class="setting-note">
              {timeZone === "UTC"
                ? "UTC stays the same all year, so your local time for these runs can change when the clocks change."
                : "The schedule keeps to this zone's clock when the clocks change."}
            </p>
          {:else}
            <input class="input moment" type="datetime-local" step="1" aria-label="Date and time" bind:value={at} />
            <p class="setting-note">Choose a date and time in your local time.</p>
          {/if}
          {#if kind !== "one_shot"}
            <div class="every">
              <label for="schedule-times">Stop after</label>
              <input id="schedule-times" class="input count" type="number" min="1" step="1" bind:value={times} aria-describedby="schedule-times-note" />
              <span>{times === 1 ? "run" : "runs"}</span>
            </div>
            <p class="setting-note" id="schedule-times-note">
              Leave this empty to keep the schedule going. Runs you start with Run now don't count.
              {#if editing && times}Changing when the schedule runs starts the count again.{/if}
            </p>
          {/if}
        </div>
      </div>

      {#if editing}
        <div class="setting">
          <span class="setting-text">
            Where it runs
            <small>Fixed when a schedule is made. To run somewhere else, make a new schedule.</small>
          </span>
          <div class="setting-control"><p class="fixed">{whereWords(editing.session)}</p></div>
        </div>
      {:else}
        <div class="setting">
          <span class="setting-text" id="schedule-where">
            Where it runs
            <small>A new session keeps each run apart. Continuing a session lets every run see the ones before it.</small>
          </span>
          <div class="setting-control stack">
            <div class="segmented" role="group" aria-labelledby="schedule-where">
              <button type="button" aria-pressed={policy === "fresh"} onclick={() => (policy = "fresh")}>A new session each time</button>
              <button type="button" aria-pressed={policy === "continuation"} onclick={() => (policy = "continuation")}>Continue a session</button>
            </div>
            {#if policy === "fresh"}
              <div class="pair">
                <label>
                  <span>Topic</span>
                  <select class="input" bind:value={formTopicId} onchange={() => (agentId = "")}>
                    <option value="">{generalName} (default)</option>
                    {#each topics as topic (topic.id)}
                      <option value={topic.id}>{topic.name}</option>
                    {/each}
                  </select>
                </label>
                <label>
                  <span>Agent</span>
                  <select class="input" bind:value={agentId}>
                    <option value="">{builtinAgent?.display_name ?? "The default agent"}</option>
                    {#each offeredAgents.filter((agent) => agent.id !== builtinAgent?.id) as agent (agent.id)}
                      <option value={agent.id}>{agent.display_name}</option>
                    {/each}
                  </select>
                </label>
              </div>
              {#if agentErrors[formTopicId]}
                <p class="setting-error" role="alert">{agentErrors[formTopicId]}</p>
              {/if}
            {:else if sessionsError}
              <p class="setting-error" role="alert">{sessionsError}</p>
              <button type="button" class="text-btn" onclick={loadSessions}>Reload sessions</button>
            {:else}
              <select class="input" aria-label="Session to continue" bind:value={continuedSessionId}>
                <option value="">Choose a session</option>
                {#each sessionChoices as choice (choice.id)}
                  <option value={choice.id}>{choice.label}</option>
                {/each}
              </select>
            {/if}
          </div>
        </div>
      {/if}

      <div class="setting">
        <span class="setting-text" id="schedule-script">
          Run a script first
          <small>A shell script that starts each run before any model is called, so a check that finds nothing costs nothing.</small>
        </span>
        <div class="setting-control stack">
          <button
            type="button"
            role="switch"
            aria-checked={scriptEnabled}
            aria-labelledby="schedule-script"
            onclick={() => (scriptEnabled = !scriptEnabled)}
          ></button>
          {#if scriptEnabled}
            <label class="under">
              <span>Script</span>
              <textarea class="input script" rows="6" bind:value={scriptCommand} placeholder="./check-inbox.sh" spellcheck="false"></textarea>
              <small>It runs as a command of the agent, and can do only what the agent may do without asking.</small>
            </label>
            <label class="under">
              <span>What it needs</span>
              <textarea class="input script" rows="2" bind:value={scriptNeeds} placeholder="folder:~/notes" spellcheck="false"></textarea>
              <small>
                What the script uses that its agent was not given, one to a line: a folder to write in as
                <code>folder:~/notes</code>, a site as <code>site:example.org</code>. If the agent may not have one of
                them, the script does not run and the failure says which.
              </small>
            </label>
            <div class="segmented" role="group" aria-label="After the script">
              <button type="button" aria-pressed={scriptThen === "wake_agent"} onclick={() => (scriptThen = "wake_agent")}>Wake the agent</button>
              <button type="button" aria-pressed={scriptThen === "deliver_output"} onclick={() => (scriptThen = "deliver_output")}>Send what it wrote</button>
            </div>
            {#if scriptThen === "wake_agent"}
              <p class="setting-note">
                A check can still skip the run. If the agent starts, it gets what the script wrote. When there is nothing to do, have the script end with the line
                <code>{'{"wakeAgent": false}'}</code> and the agent is not woken.
              </p>
            {:else}
              <p class="setting-note">What the script writes is sent as it stands and no model is called. If it writes nothing, or ends with the line <code>{'{"wakeAgent": false}'}</code>, nothing is sent.</p>
            {/if}
            <p class="setting-note">A script that ends with an error or runs out of time is reported as failed, never taken for nothing to do.</p>
            <label class="under">
              <span>Time limit in seconds</span>
              <input class="input count" type="number" min="1" step="1" bind:value={scriptLimit} />
              <small>Leave it empty for the limit the agent’s own commands have.</small>
            </label>
          {/if}
        </div>
      </div>

      {#if wakesAgent}
        <div class="setting">
          <span class="setting-text" id="schedule-check">
            Check first
            <small>Before each run a small model decides whether there is anything to do. A run it turns down is recorded as skipped and costs almost nothing.</small>
          </span>
          <div class="setting-control stack">
            <button
              type="button"
              role="switch"
              aria-checked={gateEnabled}
              aria-labelledby="schedule-check"
              onclick={() => (gateEnabled = !gateEnabled)}
            ></button>
            {#if gateEnabled}
              <label class="under">
                <span>Model</span>
                <input class="input" bind:value={gateModel} placeholder="A model id or alias" spellcheck="false" />
              </label>
              <label class="under">
                <span>Run when</span>
                <textarea class="input" rows="2" bind:value={gateCriteria} placeholder="There is something new to act on."></textarea>
              </label>
              <label class="under">
                <span>Files it reads before deciding</span>
                <textarea class="input mono" rows="2" bind:value={gateFiles} placeholder="inbox/todo.txt" spellcheck="false"></textarea>
                <small>One path to a line, from the top of the workspace.</small>
              </label>
            {/if}
          </div>
        </div>
      {/if}

      <div class="setting">
        <span class="setting-text" id="schedule-destinations">
          Where its output goes
          <small>Every run’s output is kept on this page. Choose where else to send it.</small>
        </span>
        <div class="setting-control stack" role="group" aria-labelledby="schedule-destinations">
          {#each offeredTargets as [key, target] (key)}
            <label class="choice"><input type="checkbox" value={key} bind:group={chosenTargets} /> {destinationWords(target)}</label>
          {/each}
          {#if linksError}
            <p class="setting-error" role="alert">{linksError}</p>
          {:else if linkedChats.length === 0}
            <p class="setting-note">
              No chat is linked to Swage. <a href="/settings/channels" onclick={follow}>Link one</a> to have the output sent to it.
            </p>
          {/if}
          {#each addresses as _, index}
            <label class="under">
              <span>Web address {index + 1}</span>
              <input id={`schedule-address-${index}`} class="input" type="text" inputmode="url" bind:value={addresses[index]} placeholder="https://example.com/hook" spellcheck="false" />
            </label>
          {/each}
          <button type="button" class="btn small" onclick={addAddress}><Icon name="plus" /><span>Add web address</span></button>
          <small>Swage posts the output to each address. Clear an address to stop sending there.</small>
        </div>
      </div>

      {#if pauseLost}
        <p class="notice error" role="alert"><span>This schedule is no longer paused. Copy any changes you want to keep, then reopen it to review when it runs.</span></p>
      {:else if formError}
        <p class="notice error" role="alert"><span>{formError}</span></p>
      {/if}
      <div class="form-actions">
        <button type="submit" class="btn primary reactive" disabled={saving || pauseLost}>
          {saving ? "Saving…" : editing ? "Save changes" : "Create schedule"}
        </button>
        <button type="button" class="btn quiet" onclick={closeForm} disabled={saving}>Cancel</button>
      </div>
    </form>
  {/if}

  {#if !loaded}
    <p class="state" aria-live="polite">Loading schedules…</p>
  {:else if schedules.length === 0 && !error && !listError}
    <div class="state">
      <p class="state-title">Nothing is scheduled</p>
      <p>A schedule gives an agent an instruction to carry out on a timetable. An agent can also make one for you when you ask it to do something later.</p>
    </div>
  {:else}
    <ul class="ruled-list schedules" aria-label="Schedules">
      {#each schedules as schedule (schedule.id)}
        {@const reported = latestRun(schedule)}
        {@const oneOff = passedOneShot(schedule)}
        {@const busy = busyId === schedule.id}
        {@const runs = runsById[schedule.id] ?? []}
        {@const currentTargets = scheduleDestinations(schedule)}
        {@const currentAddresses = webAddresses(currentTargets)}
        {@const lastScript = schedule.last_script_run}
        {@const trouble = scriptTrouble(schedule)}
        {@const name = scheduleName(schedule)}
        {@const agentMissing = agentMissingWords(schedule)}
        {@const undelivered = undeliveredWords(schedule)}
        <li class="schedule">
          <div class="schedule-top">
            <p class="instruction">{name}</p>
            <StatusBadge
              register={reported ? runRegister(reported) : scheduleRegister(schedule)}
              label={reported ? runStateWords(reported) : scheduleStatusWords(schedule)}
            />
          </div>

          {#if name !== schedule.message.trim()}
            <details>
              <summary>Read the whole instruction</summary>
              <p class="whole-instruction">{schedule.message}</p>
            </details>
          {/if}

          <dl class="schedule-facts">
            <div><dt>When</dt><dd>{whenWords(schedule.spec)}</dd></div>
            {#if schedule.times_left}
              <div><dt>Runs left</dt><dd>{schedule.times_left}</dd></div>
            {/if}
            <div>
              <dt>Where</dt>
              <dd>
                {#if schedule.session.policy === "continuation"}
                  <a href={conversationPath(schedule.session.session_id)} onclick={follow}>Continues a session</a>
                {:else}
                  {whereWords(schedule.session)}
                {/if}
              </dd>
            </div>
            {#if schedule.script}
              <div><dt>Script</dt><dd>{scriptWords(schedule.script)}</dd></div>
            {/if}
            {#if schedule.script || scriptRunning(schedule)}
              <div>
                <dt>Script last ran</dt>
                <dd class="with-control">
                  {lastScript ? scriptRunWords(lastScript) : "Not yet"}
                  {#if scriptRunning(schedule)}
                    {@render stopControl(schedule)}
                  {/if}
                </dd>
              </div>
            {/if}
            {#if schedule.gate}
              <div class="on-its-own-row">
                <dt>Check</dt>
                <dd class="check">
                  <p>Checked first by {schedule.gate.model}</p>
                  {#if schedule.gate.criteria?.trim()}
                    <p>It wakes the agent when this is so:</p>
                    <p class="criteria">{schedule.gate.criteria}</p>
                  {:else}
                    <p>It decides from the instructions and how the last run went.</p>
                  {/if}
                  {#if schedule.gate.observations?.length}
                    <p>It looks at:</p>
                    <ul>
                      {#each schedule.gate.observations as observation, at (at)}<li><code>{observation.path}</code></li>{/each}
                    </ul>
                  {/if}
                </dd>
              </div>
            {/if}
            <div><dt>Output goes to</dt><dd>{destinationsWords(schedule)}</dd></div>
            {#if schedule.status === "active" && schedule.next_run_at}
              <div><dt>Next run</dt><dd>{momentWords(schedule.next_run_at)}</dd></div>
            {/if}
            {#if schedule.last_run_at}
              <div><dt>Last run</dt><dd>{momentWords(schedule.last_run_at)}</dd></div>
            {/if}
            <div>
              <dt>Created by</dt>
              <dd>{schedule.creator.kind === "agent" ? `the agent ${schedule.creator_display_name ?? schedule.creator.agent_id}` : "you"}</dd>
            </div>
          </dl>

          {#if agentMissing}
            <p class="notice error" role="note"><span>{agentMissing}</span></p>
          {/if}
          {#if undelivered && schedule.undelivered}
            <p class="notice error" role="note">
              <span>{undelivered}</span>
              <button type="button" class="btn small" onclick={() => reviewDestinations(schedule)}>Review destinations</button>
            </p>
          {/if}
          {#if schedule.allowed?.length}
            <div class="allowed">
              <p>You have allowed every run of it to:</p>
              <ul>
                {#each schedule.allowed as subject, index (index)}<li><span>{allowedWords(subject)}</span></li>{/each}
              </ul>
            </div>
          {/if}
          {#if refusedById[schedule.id]?.length}
            <div class="allowed">
              <p>It asked to do this, and you have not allowed it:</p>
              <ul class="refused">
                {#each refusedById[schedule.id] as question (question.id)}
                  <li>
                    <span>{allowedWords(question.subject)}</span>
                    <AllowAfterAll {question} onAllowed={() => void loadSchedules()} />
                  </li>
                {/each}
              </ul>
            </div>
          {/if}
          {#if trouble}
            <p class="notice error" role="note"><span>The script failed. {trouble}</span></p>
          {/if}
          {#if schedule.script}
            <div class="script-reading">
              <details>
                <summary>View script</summary>
                <pre>{schedule.script.command}</pre>
                {#if schedule.script.needs?.length}
                  <p>It needs {#each schedule.script.needs as need, at}{at ? ", " : ""}<code>{need}</code>{/each}.</p>
                {/if}
              </details>
              {#if lastScript && scriptWrote(lastScript)}
                <details open={trouble !== null}>
                  <summary>Last output</summary>
                  <pre>{scriptWrote(lastScript)}</pre>
                </details>
              {/if}
            </div>
          {/if}

          {#each schedule.gate_warnings ?? [] as warning (warning.kind)}
            <p class="notice warning" role="note"><span>{warning.message}</span></p>
          {/each}

          <div class="schedule-actions">
            <button type="button" class="btn small" onclick={() => runNow(schedule)} disabled={busy}>
              <Icon name="play" /><span>{oneOff ? "Run again" : "Run now"}</span>
            </button>
            {#if !oneOff && (schedule.status !== "completed" || schedule.times_left === 0)}
              {#if schedule.status === "active"}
                <button type="button" class="btn small" onclick={() => setPaused(schedule, true)} disabled={busy}>
                  <Icon name="pause" /><span>Pause</span>
                </button>
              {:else}
                <button type="button" class="btn small" onclick={() => setPaused(schedule, false)} disabled={busy}>
                  <Icon name="play" /><span>{schedule.status === "completed" ? "Start again" : "Resume"}</span>
                </button>
              {/if}
            {/if}
            <button type="button" class="btn small" onclick={() => openForm(schedule)} disabled={busy}>
              <Icon name="edit" /><span>Edit</span>
            </button>
            <button type="button" class="text-btn" aria-expanded={openRunsId === schedule.id} onclick={() => toggleRuns(schedule)}>
              {openRunsId === schedule.id ? "Hide runs" : "Show runs"}
            </button>
            <span class="push"></span>
            {#if confirmingDeleteId === schedule.id}
              <span class="confirm" role="group" aria-label="Delete this schedule">
                <span>Delete this schedule and its run history?</span>
                <button type="button" class="btn small danger" onclick={() => remove(schedule)} disabled={busy}>Delete</button>
                <button type="button" class="btn small quiet" onclick={() => (confirmingDeleteId = null)}>Cancel</button>
              </span>
            {:else}
              <button type="button" class="text-btn" onclick={() => (confirmingDeleteId = schedule.id)} disabled={busy}>Delete</button>
            {/if}
          </div>

          {#if runErrors[schedule.id]}
            <p class="notice error" role="alert">
              <span>{runErrors[schedule.id]}</span>
              <button class="text-btn" type="button" onclick={() => readRuns(schedule.id)}>Reload runs</button>
            </p>
          {/if}
          {#if openRunsId === schedule.id}
            <ol class="runs" aria-label={`Runs of “${name}”, newest first`}>
              {#each runs as run (run.id)}
                {@const runAddresses = webAddresses((run.deliveries ?? []).map(({ target }) => target))}
                {@const choice = sendAgainWords(run.deliveries ?? [], runAddresses)}
                {@const reply = run.state === "completed" || run.state === "failed" ? (run.output_text ?? "").trim() : ""}
                {@const outcome = run.state === "completed" ? "" : runOutcomeWords(run)}
                <li class="run" id={`schedule-run-${run.id}`}>
                  <div class="run-head">
                    <StatusBadge register={runRegister(run)} label={runStateWords(run)} />
                    <time datetime={run.created_at}>{momentWords(run.created_at)}</time>
                    <span>{runTriggerWords(run)}</span>
                    {#if runDueWords(run)}
                      <span>{runDueWords(run)}</span>
                    {/if}
                    {#if run.session_deleted}
                      <!-- A link would open nothing: the session is gone. -->
                      <span>Session deleted</span>
                    {:else if run.session_id}
                      <a href={conversationPath(run.session_id)} onclick={follow}>Open session</a>
                    {/if}
                    {#if atItsScript(run)}
                      {@render stopControl(schedule)}
                    {/if}
                  </div>
                  {#if outcome}
                    <p class="run-outcome" class:failed={runRegister(run) === "trouble"}>{outcome}</p>
                  {/if}
                  {#each run.deliveries ?? [] as delivery (targetKey(delivery.target))}
                    {@const target = delivery.target}
                    <p class="run-check" class:failed={canSendAgain(delivery)}>
                      {deliveryWords(delivery, runAddresses)}
                      {#if !currentTargets.some((item) => targetKey(item) === targetKey(target))}
                        Removed from this schedule.
                        {#if delivery.next_to_send}Send again will still send here.{/if}
                      {:else if target.kind === "webhook" && currentAddresses.indexOf(target.url) !== runAddresses.indexOf(target.url)}
                        Now web address {currentAddresses.indexOf(target.url) + 1} on the schedule.
                      {/if}
                    </p>
                    {#if choice && canSendAgain(delivery)}
                      <div>{@render sendHereControl(schedule, run, delivery, destinationWords(target, runAddresses))}</div>
                    {/if}
                  {/each}
                  {#if run.deliveries?.some(({ next_to_send }) => next_to_send)}
                    {#if choice}<p class="run-check">{choice}</p>{/if}
                    <div>{@render sendAgainControl(schedule, run)}</div>
                  {/if}
                  {#if reply && run.script?.script.then === "deliver_output"}
                    <p class="run-outcome">{reply}</p>
                  {:else if reply}
                    <div class="run-outcome reply"><RenderedMarkdown text={reply} {onNavigate} /></div>
                  {/if}
                  {#if run.script?.result === "wake_agent" && run.session_id}
                    <p class="run-check">{SCRIPT_WOKE_AGENT}</p>
                  {/if}
                  {#if run.script && scriptWrote(run.script) && scriptWrote(run.script) !== reply}
                    <details>
                      <summary>Script output</summary>
                      <pre>{scriptWrote(run.script)}</pre>
                    </details>
                  {/if}
                  {#if run.gate && run.state !== "skipped"}
                    <p class="run-check">{checkWords(run.gate)}</p>
                  {/if}
                </li>
              {:else}
                {#if readingRuns[schedule.id]}
                  <li class="run none">Loading runs…</li>
                {:else if !runErrors[schedule.id]}
                  <li class="run none">{schedule.last_run_at ? "No runs remain in the history." : "It has not run yet."}</li>
                {/if}
              {/each}
            </ol>
          {/if}
        </li>
      {/each}
    </ul>
  {/if}
</div>

<style>
  .allowed {
    margin-top: var(--space-3);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  .allowed ul {
    margin: var(--space-1) 0 0;
    padding-left: 1.2rem;
    overflow-wrap: anywhere;
  }

  .allowed li > span {
    white-space: pre-wrap;
  }

  .refused li + li {
    margin-top: var(--space-2);
  }

  .schedule-form {
    padding-bottom: var(--space-6);
    border-bottom: var(--border);
  }

  textarea.input {
    width: 100%;
    max-width: 38rem;
    resize: vertical;
  }

  .every {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  .count {
    width: 5.5rem;
  }

  .moment {
    width: fit-content;
  }

  .input.mono {
    max-width: 24rem;
  }

  /* A script's lines mean something, so a long one scrolls and does not wrap. */
  textarea.script {
    max-width: none;
    font-family: var(--font-mono);
    white-space: pre;
    overflow-x: auto;
  }

  .setting-note code {
    font-family: var(--font-mono);
    color: var(--ink-soft);
  }

  .pair {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-4);
  }

  .pair label,
  .under {
    display: grid;
    gap: var(--space-1);
    min-width: 12rem;
    color: var(--ink-soft);
    font-size: var(--font-label-md);
  }

  .under .input:not(textarea) {
    max-width: 24rem;
  }

  .choice {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  .under small {
    color: var(--ink-mute);
  }

  .fixed {
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  .form-actions {
    display: flex;
    gap: var(--space-2);
    padding-top: var(--space-4);
  }

  .state {
    padding: var(--space-6) 0;
    max-width: var(--measure);
    color: var(--ink-mute);
    font-size: var(--font-body-sm);
  }

  .state-title {
    padding-bottom: var(--space-1);
    color: var(--ink);
    font-size: var(--font-title-3);
    font-weight: 600;
  }

  .schedules {
    margin-top: var(--space-5);
  }

  .schedule {
    display: grid;
    gap: var(--space-3);
    padding: var(--space-4) 0;
  }

  .schedule-top {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: var(--space-4);
  }

  .instruction {
    max-width: var(--measure);
    color: var(--ink);
    font-size: var(--font-body-md);
    font-weight: 500;
    line-height: 1.45;
    overflow-wrap: anywhere;
    white-space: pre-wrap;
  }

  .whole-instruction {
    max-width: var(--measure);
    margin-top: var(--space-2);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    line-height: 1.5;
    overflow-wrap: anywhere;
    white-space: pre-wrap;
  }

  .schedule-facts {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: var(--space-1) var(--space-5);
    font-size: var(--font-body-sm);
  }

  .schedule-facts div {
    display: flex;
    align-items: baseline;
    gap: var(--space-2);
  }

  .schedule-facts dt {
    color: var(--ink-mute);
  }

  .schedule-facts dd {
    color: var(--ink-soft);
  }

  .schedule-facts .on-its-own-row {
    flex-basis: 100%;
  }

  .check {
    display: grid;
    gap: var(--space-1);
    overflow-wrap: anywhere;
  }

  .check .criteria {
    white-space: pre-wrap;
  }

  .check ul {
    padding-left: 1.2rem;
  }

  .schedule-facts .with-control {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-2);
  }

  .script-reading {
    display: grid;
    gap: var(--space-2);
  }

  summary {
    width: fit-content;
    color: var(--ink-soft);
    font-size: var(--font-label-md);
    cursor: pointer;
  }

  summary:hover {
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

  a {
    color: var(--accent-text);
    text-decoration: underline;
    text-underline-offset: 0.15em;
  }

  .schedule-actions {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-2);
  }

  .push {
    flex: 1;
  }

  .confirm {
    display: inline-flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-2);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  .runs {
    list-style: none;
    margin-left: var(--space-2);
    padding-left: var(--space-4);
    border-left: var(--border);
  }

  .run {
    display: grid;
    gap: var(--space-1);
    padding: var(--space-2) 0;
    font-size: var(--font-body-sm);
  }

  .run + .run {
    border-top: var(--rule);
  }

  .run.none {
    color: var(--ink-mute);
  }

  .run-head {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-1) var(--space-3);
    color: var(--ink-mute);
  }

  .run-outcome {
    max-width: var(--measure);
    color: var(--ink-soft);
    line-height: 1.5;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  .run-outcome.reply { white-space: normal; }

  .run-outcome.failed {
    color: var(--error);
  }

  .run-check {
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .run-check.failed {
    color: var(--error);
  }
</style>
