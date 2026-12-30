<!--
  Reasoning and tool calls, folded into one line that says what was run, what is
  running, what was stopped and what went wrong. Opening it shows each entry.
  The line is the whole account while folded, so a failure is named on it.
-->
<script module lang="ts">
  /** Which runs the person has opened, by turn and position, so a run stays open when its record replaces the running reply. */
  export const TOOL_GROUP_OPEN_CONTEXT = Symbol("tool-group-open-state");
</script>

<script lang="ts">
  import { getContext, setContext, untrack } from "svelte";
  import Icon from "./Icon.svelte";
  import ToolCallDisplay, { OPENED_INSIDE_CONTEXT } from "./ToolCallDisplay.svelte";
  import { displayedTool } from "../tool-call-outcome";
  import {
    activeRunningCalls, countCallSeconds, didNotRunWords, durationWords, groupedRunningTools, summariseToolRun, stoppedTools, stoppedWords, timesWords, toolRunWords,
  } from "../tool-call-summary";
  import { callsOf, type RunEntry } from "../message-parts";
  import ReasoningPassage from "./ReasoningPassage.svelte";

  interface Props {
    entries: RunEntry[];
    /** The turn that made the calls. */
    turnId?: string;
    foldKey?: string;
    /** The last entry is still receiving reasoning. */
    thinking?: boolean;
    /** The calls belong to the running reply: one without a status is still running. */
    live?: boolean;
    /** The calls are drawn from the turn's own frames, ahead of the record. */
    awaitsRecord?: boolean;
  }

  let { entries, turnId, foldKey, thinking = false, live = false, awaitsRecord = false }: Props = $props();

  const calls = $derived(callsOf(entries));
  const hasReasoning = $derived(entries.some((entry) => entry.type === "reasoning"));
  const skills = $derived(entries.flatMap((entry) => entry.type === "skills_loaded" ? entry.names : []));
  const skillLabel = $derived(skills.length ? `Loaded ${skills.join(", ")}` : "");
  const reasoningLabel = $derived(thinking ? "Thinking…" : "Reasoning");

  const openGroups = getContext<Map<string, boolean> | undefined>(TOOL_GROUP_OPEN_CONTEXT);
  const key = $derived(foldKey ?? calls[0]?.call_id);
  // Active reasoning opens automatically until the reader chooses otherwise.
  let choice = $state(untrack(() => key ? openGroups?.get(key) : undefined));
  const open = $derived(choice ?? thinking);

  function toggle(): void {
    choice = !open;
    if (key) openGroups?.set(key, choice);
  }

  // What the reader opens inside a run that opened by itself is theirs to
  // go on reading: the run stays open around it once the thinking that
  // opened it is over.
  function keepOpenAroundReadersChoice(): void {
    if (choice !== undefined || !open) return;
    choice = true;
    if (key) openGroups?.set(key, true);
  }
  setContext(OPENED_INSIDE_CONTEXT, keepOpenAroundReadersChoice);

  const summary = $derived(summariseToolRun(calls, live));
  const runState = $derived(summary.running ? "running" : (summary.problems.length || summary.didNotRun.length) ? "failed" : "done");
  // More tools than read well on one line are counted, and named when opened.
  const NAMED_TOOLS = 3;
  const named = $derived(summary.ran.slice(0, NAMED_TOOLS));
  const unnamed = $derived(summary.ran.length - named.length);
  const problemTools = $derived([...new Set(summary.problems)]);
  const stopped = $derived(stoppedTools(summary));
  const panelId = $props.id();
  const label = $derived([skillLabel, calls.length === 0
    ? (hasReasoning ? reasoningLabel : "")
    : `Tool calls. ${toolRunWords(summary)}. ${open ? "Hide" : "Show"} the calls${hasReasoning ? " and reasoning" : ""}`].filter(Boolean).join(". "));

  // The running calls' time so far, counted from when the earliest active call began.
  const activeRunning = $derived(activeRunningCalls(summary));
  const runningGrouped = $derived(groupedRunningTools(activeRunning));
  const runningId = $derived(activeRunning[0]?.call_id);
  const runningSince = $derived(
    activeRunning.reduce<number | undefined>((earliest, call) => {
      if (call.started_at_ms === undefined) return earliest;
      return earliest === undefined ? call.started_at_ms : Math.min(earliest, call.started_at_ms);
    }, undefined),
  );
  let elapsedSeconds = $state(0);
  $effect(() => {
    if (runningId === undefined) return;
    return countCallSeconds(runningSince, (seconds) => { elapsedSeconds = seconds; });
  });
</script>

<div class="tool-run" data-state={runState}>
  <button
    type="button"
    class="run-line reactive"
    aria-expanded={open}
    aria-controls={panelId}
    aria-label={label}
    onclick={toggle}
  >
    <span class="station" aria-hidden="true"></span>
    <span class="run-words">
      {#if skillLabel}<span class="ran">{skillLabel}</span>{/if}
      {#if activeRunning.length === 1 && summary.running}
        <span class="running">
          Running <span class="tool">{displayedTool(summary.running)}</span>
          {#if summary.running.summary && !summary.running.admitted_as}<span class="headline">{summary.running.summary}</span>{/if}
        </span>
        {#if summary.running.progress}<span class="progress">{summary.running.progress}</span>{/if}
      {:else if activeRunning.length > 1}
        <span class="running">
          Running
          {#each runningGrouped as entry, index (entry.tool)}
            {#if entry.count > 1}{entry.count}{" "}{/if}<span class="tool">{entry.tool}</span>{index < runningGrouped.length - 1 ? ", " : ""}
          {/each}
        </span>
      {/if}
      {#if hasReasoning}
        <span class:thinking>{reasoningLabel}</span>
      {/if}
      {#if summary.ran.length > 0}
        <span class="ran">
          Ran
          {#each named as entry, index (entry.tool)}
            <span class="tool">{entry.tool}</span>{#if summary.settled > 1}{" "}{timesWords(entry.count)}{/if}{index < named.length - 1 ? ", " : ""}
          {/each}
          {#if unnamed > 0}and {unnamed} more {unnamed === 1 ? "tool" : "tools"}{/if}
          {#if summary.settled === 1 && !summary.running && calls[0].summary && !calls[0].admitted_as}<span class="headline">{calls[0].summary}</span>{/if}
        </span>
      {/if}
      {#if stopped.length > 0}
        <span class="ran">
          Stopped
          {#each stopped as tool, index (tool)}
            <span class="tool">{tool}</span>{index < stopped.length - 1 ? ", " : ""}
          {/each}
        </span>
      {/if}
      {#each summary.stopDetails ?? [] as detail}
        <span class="ran">{detail}</span>
      {/each}
      {#if summary.stopped > 0}<span class="ran">{stoppedWords(summary)}</span>{/if}
      {#if summary.didNotRun.length}
        <span class="problems">
          <Icon name="alert" size={0.8} />
          {didNotRunWords(summary)}
        </span>
      {/if}
      {#if problemTools.length > 0}
        <span class="problems">
          <Icon name="alert" size={0.8} />
          {summary.soleCallFailed ? "Problem" : `${summary.problems.length} ${summary.problems.length === 1 ? "problem" : "problems"}`}: {problemTools.join(", ")}
        </span>
      {/if}
    </span>
    <span class="leader" aria-hidden="true"></span>
    {#if summary.running}
      <span class="run-time">{elapsedSeconds}s</span>
    {:else if summary.durationMs !== null}
      <span class="run-time">{durationWords(summary.durationMs)}</span>
    {/if}
    <span class="chevron" aria-hidden="true"><Icon name="chevron" size={0.8} /></span>
  </button>
  {#if open}
    <div class="run-calls" id={panelId}>
      {#each entries as entry, index (index)}
        {#if entry.type === "skills_loaded"}
          {#each entry.names as name}
            <div class="skill">Loaded skill <strong>{name}</strong> into this turn’s context</div>
          {/each}
        {:else if entry.type === "reasoning"}
          {@const passageKey = key && `${key}/reasoning/${index}`}
          <ReasoningPassage text={entry.text} active={thinking && index === entries.length - 1}
            nested={calls.length > 0}
            initial={passageKey ? openGroups?.get(passageKey) : undefined}
            remember={(expanded) => {
              if (expanded) keepOpenAroundReadersChoice();
              if (passageKey) openGroups?.set(passageKey, expanded);
            }} />
        {:else}
          {@const toolCall = entry.call}
          {#key toolCall.call_id}
            <ToolCallDisplay {toolCall} {turnId} isLive={live && toolCall.status == null} {awaitsRecord} stateKey={`${key}/${index}:${toolCall.call_id}`} />
          {/key}
        {/if}
      {/each}
    </div>
  {/if}
</div>

<style>
  .skill {
    padding: var(--space-2) 0;
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    overflow-wrap: anywhere;
  }

  .tool-run {
    position: relative;
  }

  .run-line {
    display: flex;
    align-items: baseline;
    gap: 0.6rem;
    width: 100%;
    padding: 0.3rem 0.4rem 0.3rem 0;
    border-radius: var(--radius);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    line-height: 1.5;
    text-align: left;
  }

  .run-line:hover {
    color: var(--ink);
  }

  /* The run's mark sits on the reply's rail: a square once done, a disc while running, a diamond where something went wrong. */
  .station {
    position: absolute;
    left: calc(var(--rail-offset, 1.25rem) * -1 - 0.3125rem);
    top: 0.72rem;
    width: 0.625rem;
    height: 0.625rem;
    border: 1.5px solid var(--ink-mute);
    background: var(--ink-mute);
    box-shadow: 0 0 0 3px var(--ground);
  }

  [data-state="running"] .station {
    border-color: var(--accent);
    border-radius: 50%;
    background: var(--accent);
    animation: breathe 1.4s ease-in-out infinite;
  }

  [data-state="failed"] .station {
    border-color: var(--error);
    background: var(--error);
    rotate: 45deg;
  }

  @keyframes breathe {
    50% { opacity: 0.35; }
  }

  .run-words {
    min-width: 0;
    display: flex;
    flex-wrap: wrap;
    gap: 0 0.5rem;
  }

  .ran,
  .running,
  .progress {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .tool {
    color: var(--ink);
    font-family: var(--font-mono);
    font-size: 0.92em;
    font-weight: 500;
  }

  .headline {
    margin-left: 0.4rem;
    color: var(--ink-mute);
    font-family: var(--font-mono);
    font-size: 0.92em;
  }

  .thinking {
    color: var(--accent-text);
  }

  .problems {
    display: inline-flex;
    align-items: center;
    gap: 0.3rem;
    color: var(--error);
  }

  .leader {
    flex: 1;
    min-width: 1rem;
    border-bottom: 1px dotted var(--rule-strong);
    translate: 0 -0.25rem;
  }

  .run-time {
    flex: none;
    color: var(--ink-mute);
    font-family: var(--font-mono);
    font-size: var(--font-label-md);
    font-variant-numeric: tabular-nums;
  }

  [data-state="running"] .run-time {
    color: var(--warning);
  }

  .chevron {
    flex: none;
    align-self: center;
    display: inline-flex;
    color: var(--ink-mute);
    transition: rotate 0.2s var(--ease-out);
  }

  .run-line[aria-expanded="true"] .chevron {
    rotate: 90deg;
  }

  .run-calls {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    padding: 0.15rem 0 0.4rem;
  }
</style>
