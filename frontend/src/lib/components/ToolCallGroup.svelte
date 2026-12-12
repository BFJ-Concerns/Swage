<!--
  A run of tool calls, folded into one line that says what was run, what is
  running, and what went wrong. Opening it shows each call. The line is the
  whole account while folded, so a failure is named on it.
-->
<script module lang="ts">
  /** Which runs the person has opened, by the id of a run's first call, so a run stays open when its record replaces the running reply. */
  export const TOOL_GROUP_OPEN_CONTEXT = Symbol("tool-group-open-state");
</script>

<script lang="ts">
  import { getContext, untrack } from "svelte";
  import Icon from "./Icon.svelte";
  import ToolCallDisplay from "./ToolCallDisplay.svelte";
  import { displayedTool } from "../tool-call-outcome";
  import { durationWords, summariseToolRun, timesWords, toolRunWords } from "../tool-call-summary";
  import type { ToolCallView } from "../types";

  interface Props {
    calls: ToolCallView[];
    /** The calls belong to the running reply: one without a status is still running. */
    live?: boolean;
    /** The calls are drawn from the turn's own frames, ahead of the record. */
    awaitsRecord?: boolean;
  }

  let { calls, live = false, awaitsRecord = false }: Props = $props();

  const openGroups = getContext<Map<string, boolean> | undefined>(TOOL_GROUP_OPEN_CONTEXT);
  const key = $derived(calls[0]?.call_id ?? "");
  let open = $state(openGroups?.get(untrack(() => calls[0]?.call_id) ?? "") ?? false);

  function toggle(): void {
    open = !open;
    openGroups?.set(key, open);
  }

  const summary = $derived(summariseToolRun(calls, live));
  const runState = $derived(summary.running ? "running" : summary.problems.length > 0 ? "failed" : "done");
  // More tools than read well on one line are counted, and named when opened.
  const NAMED_TOOLS = 3;
  const named = $derived(summary.ran.slice(0, NAMED_TOOLS));
  const unnamed = $derived(summary.ran.length - named.length);
  const problemTools = $derived([...new Set(summary.problems)]);
  const panelId = $derived(`tool-run-${key}`);

  // The running call's time so far, counted here while it runs.
  let elapsedSeconds = $state(0);
  $effect(() => {
    if (!summary.running) return;
    elapsedSeconds = 0;
    const timer = setInterval(() => { elapsedSeconds += 1; }, 1_000);
    return () => clearInterval(timer);
  });
</script>

<div class="tool-run" data-state={runState}>
  <button
    type="button"
    class="run-line reactive"
    aria-expanded={open}
    aria-controls={panelId}
    aria-label={`Tool calls. ${toolRunWords(summary)}. ${open ? "Hide" : "Show"} the calls`}
    onclick={toggle}
  >
    <span class="station" aria-hidden="true"></span>
    <span class="run-words">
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
      {#if summary.running}
        <span class="running">
          {summary.ran.length > 0 ? "· running" : "Running"} <span class="tool">{displayedTool(summary.running)}</span>
          {#if summary.running.summary && !summary.running.admitted_as}<span class="headline">{summary.running.summary}</span>{/if}
        </span>
      {/if}
      {#if problemTools.length > 0}
        <span class="problems">
          <Icon name="alert" size={0.8} />
          {summary.problems.length === 1 && summary.settled === 1 ? "It went wrong" : `${summary.problems.length} went wrong`}: {problemTools.join(", ")}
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
      {#each calls as toolCall, index (`${index}:${toolCall.call_id}`)}
        <ToolCallDisplay {toolCall} isLive={live && toolCall.status == null} {awaitsRecord} stateKey={`${index}:${toolCall.call_id}`} />
      {/each}
    </div>
  {/if}
</div>

<style>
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
  .running {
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
