<!--
  One tool call: a line naming the tool, what it was called with and how long
  it took, which opens to the call's result and arguments. A call that went
  wrong says so on its line and starts open, so the reason is never a click
  away from someone who opened the run to find it. A call its turn's stop
  ended says that it was stopped, and is not drawn as one that went wrong.
-->
<script module lang="ts">
  export interface ToolCallOpenState {
    /** The call's result and arguments are showing; absent until the person chooses. */
    detail?: boolean;
    result: boolean;
    raw: boolean;
    args: boolean;
    original: boolean;
  }

  export const RESULT_HREF_CONTEXT = Symbol("result-href");
  export const TOOL_CALL_OPEN_CONTEXT = Symbol("tool-call-open-state");
  /** Called when the reader opens something inside a call, by whatever is drawn around the call. */
  export const OPENED_INSIDE_CONTEXT = Symbol("opened-inside");
</script>

<script lang="ts">
  import type { ToolCallView } from "../types";
  import { getContext, untrack } from "svelte";
  import AllowAfterAll from "./AllowAfterAll.svelte";
  import Icon from "./Icon.svelte";
  import { childLeftIncomplete, childWasStopped, displayedTool as toolRunAs, toolCallOutcome } from "../tool-call-outcome";
  import { countCallSeconds, durationWords } from "../tool-call-summary";
  import { REFUSED_QUESTIONS_CONTEXT, type RefusedQuestions } from "../refused-questions.svelte";
  import { resultAddress } from "../tool-result-links";
  // Self-import for recursive sub-call rendering.
  import ToolCallDisplay from "./ToolCallDisplay.svelte";

  // ---- Props ----------------------------------------------------------------

  interface Props {
    toolCall: ToolCallView;
    // The turn that made the call.
    turnId?: string;
    // true for live calls in the current turn; false for persisted history.
    isLive: boolean;
    // The call is drawn from the turn's own frames, ahead of the record,
    // which alone says what later turns receive of its result.
    awaitsRecord?: boolean;
    // What the card's open state is remembered under. A provider may reuse
    // a call id within one reply, so the place a call is drawn at is part
    // of the key wherever several are drawn together.
    stateKey?: string;
  }

  let { toolCall, turnId, isLive, awaitsRecord = false, stateKey }: Props = $props();

  // ---- State ----------------------------------------------------------------

  const openStates = getContext<Map<string, ToolCallOpenState> | undefined>(TOOL_CALL_OPEN_CONTEXT);
  const openKey = untrack(() => stateKey ?? toolCall.call_id);
  const readInitialOpen = () => openStates?.get(openKey);

  // Whether the result block is currently expanded. Default depends on length.
  let isExpanded = $state(readInitialOpen()?.result ?? false);
  let rawOpen = $state(readInitialOpen()?.raw ?? false);
  let argsOpen = $state(readInitialOpen()?.args ?? false);
  let originalOpen = $state(readInitialOpen()?.original ?? false);
  // Whether the call's result and arguments are showing. Until the person
  // chooses, a call that went wrong shows them and any other does not.
  let detailChoice = $state<boolean | undefined>(readInitialOpen()?.detail);

  const openedInside = getContext<(() => void) | undefined>(OPENED_INSIDE_CONTEXT);

  function rememberOpen(field: keyof ToolCallOpenState, value: boolean): void {
    if (value) openedInside?.();
    if (!openStates) return;
    const prev: ToolCallOpenState = openStates.get(openKey) ?? {
      result: false,
      raw: false,
      args: false,
      original: false,
    };
    openStates.set(openKey, { ...prev, [field]: value });
  }

  // Elapsed seconds displayed while the call is in-progress.
  let elapsedSeconds = $state(0);

  // ---- Derived values -------------------------------------------------------

  // A call is in-progress when it is live and has no result yet.
  const isInProgress = $derived(isLive && toolCall.status === null);
  const outcome = $derived(toolCallOutcome(toolCall));
  const didNotRun = $derived(outcome.didNotRun);
  const outcomeText = $derived(outcome.problem);
  const isFailed = $derived(outcomeText !== null);
  const stopText = $derived(outcome.stopped);
  // A call cut short has no result of its own to hand later turns: its
  // result is the account of how it ended.
  const isCutShort = $derived(outcome.cutShort);
  const displayedTool = $derived(toolRunAs(toolCall));
  const displayedArguments = $derived(toolCall.admitted_as ? toolCall.admitted_as.arguments : toolCall.arguments);
  const argumentSummary = $derived(argsSummary(displayedArguments, toolCall.admitted_as ? null : toolCall.summary));
  const childIncomplete = $derived(childLeftIncomplete(toolCall));
  const detailOpen = $derived(detailChoice ?? (isFailed || childIncomplete));
  const hasDetail = $derived(toolCall.result != null || toolCall.arguments !== null || !!toolCall.admitted_as);
  const isSuccessful = $derived(toolCall.status === "success" && !childIncomplete && !isFailed);

  // Accept only complete objects/arrays, even when quoted through several layers.
  function embeddedStructure(text: string): object | undefined {
    const escapeControls = (value: string) => value.replace(
      /[\u0000-\u001f]/g,
      (character) => JSON.stringify(character).slice(1, -1),
    );
    for (let depth = 0; depth < 20; depth++) {
      const candidate = text.trim();
      let decoded: unknown;
      try {
        // Quoted text can carry literal line breaks from a text snapshot.
        decoded = JSON.parse(candidate.startsWith('"') ? escapeControls(candidate) : candidate);
      } catch {
        try {
          // Some text producers escape the JSON's quotes without its whitespace.
          if (!candidate.startsWith("{") && !candidate.startsWith("[")) return undefined;
          decoded = JSON.parse(`"${escapeControls(candidate)}"`);
        } catch {
          return undefined;
        }
      }
      if (decoded !== null && typeof decoded === "object") return decoded;
      if (typeof decoded !== "string" || decoded === text) return undefined;
      text = decoded;
    }
    return undefined;
  }

  function readableStructure(value: unknown, depth = 0): unknown {
    if (depth >= 20) return value;
    if (typeof value === "string") {
      const decoded = embeddedStructure(value);
      return decoded === undefined ? value : readableStructure(decoded, depth + 1);
    }
    if (Array.isArray(value)) return value.map((item) => readableStructure(item, depth + 1));
    if (value !== null && typeof value === "object") {
      return Object.fromEntries(Object.entries(value).map(
        ([key, item]) => [key, readableStructure(item, depth + 1)],
      ));
    }
    return value;
  }

  function readableText(text: string): string {
    // Leave ordinary quoted text intact; replace only spans that decode as JSON.
    return text.replace(/"(?:\\[\s\S]|[^"\\])*"/g, (quoted) => {
      const decoded = embeddedStructure(quoted);
      return decoded === undefined ? quoted : JSON.stringify(readableStructure(decoded), null, 2);
    });
  }

  // Decode the recorded envelope once; its text content is never an envelope.
  function readableResult(value: unknown): string {
    // Records can themselves be serialised text.
    for (let depth = 0; depth < 20 && typeof value === "string"; depth++) {
      try {
        const decoded: unknown = JSON.parse(value);
        if (typeof decoded !== "string" && (decoded === null || typeof decoded !== "object")) break;
        value = decoded;
      } catch {
        break;
      }
    }
    const details: string[] = [];
    if (
      value !== null && typeof value === "object" &&
      "output" in value && typeof value.output === "string"
    ) {
      if ("diagnostic" in value && typeof value.diagnostic === "string") {
        details.push(value.diagnostic);
      }
      if ("output_incomplete" in value && typeof value.output_incomplete === "string") {
        details.push(value.output_incomplete);
      }
      for (const [stream, label] of [["stdout", "Standard output"], ["stderr", "Standard error"]]) {
        const path = Reflect.get(value, `${stream}_artifact_path`);
        const error = Reflect.get(value, `${stream}_artifact_error`);
        if (typeof path === "string") details.push(`${label} saved in ${path}`);
        else if (typeof error === "string") details.push(`${label} could not be saved. ${error}`);
      }
      value = value.output;
    }
    if (typeof value === "string") {
      const structure = embeddedStructure(value);
      const output = structure === undefined ? readableText(value) : JSON.stringify(readableStructure(structure), null, 2);
      return [...details, output].filter(Boolean).join("\n");
    }
    return value == null ? "" : JSON.stringify(value, null, 2);
  }

  const detail = $derived(readableResult(toolCall.result));
  const resultText = $derived(
    didNotRun ? detail.replace(/^The operation may have run; completion is unconfirmed\.\s*/i, "") : detail,
  );
  const rawResult = $derived(JSON.stringify(toolCall.result, null, 2));
  const hasEnvelope = $derived(
    detail !== (typeof toolCall.result === "string" ? toolCall.result : rawResult),
  );
  const replyHref = getContext<((href: string) => string) | undefined>(RESULT_HREF_CONTEXT);
  const resultLink = $derived.by(() => {
    const href = resultAddress(toolCall);
    return href && replyHref ? replyHref(href) : href;
  });
  // A call that did not get what it asked for may have met a question the
  // person can still allow.
  const refused = getContext<RefusedQuestions | undefined>(REFUSED_QUESTIONS_CONTEXT);
  $effect(() => {
    if (isFailed && !isCutShort) untrack(() => refused?.read());
  });
  const refusedQuestion = $derived(isFailed ? refused?.of(toolCall, turnId) : undefined);
  const isLongResult = $derived(resultText.length >= 500);

  // Initialise expansion based on result length.
  $effect(() => {
    isExpanded = !isLongResult;
  });

  // ---- Elapsed timer --------------------------------------------------------

  $effect(() => {
    if (!isInProgress) return;
    return countCallSeconds(toolCall.started_at_ms, (seconds) => { elapsedSeconds = seconds; });
  });

  // ---- Helpers --------------------------------------------------------------

  /**
   * Summarise the displayed arguments. The hint describes the raised call.
   * Rewritten calls use the same fallback as calls without a hint.
   */
  function argsSummary(args: unknown, hint?: string | null): string {
    if (hint) return hint;
    if (Array.isArray(args)) {
      return args.length > 0 ? `[${args.length} items]` : "";
    }
    if (args === null || typeof args !== "object") {
      return args == null ? "" : JSON.stringify(args);
    }
    const [first] = Object.entries(args);
    if (first !== undefined) {
      const [firstKey, value] = first;
      let summary: string;
      if (Array.isArray(value)) {
        summary = `[${value.length} items]`;
      } else if (value !== null && typeof value === "object") {
        const keys = Object.keys(value);
        summary = `{${keys.slice(0, 3).join(", ")}${keys.length > 3 ? ", …" : ""}}`;
      } else {
        summary = String(value);
      }
      return `${firstKey}=${summary}`;
    }
    return "";
  }

</script>

<div
  class="tool-call"
  class:in-progress={isInProgress}
  class:completed={isSuccessful}
  class:error={isFailed || childIncomplete}
  class:stopped={stopText !== null}
  class:open={detailOpen}
>
  <!-- ---- The call's line: tool, what it was called with, how long ---- -->
  <button
    type="button"
    class="tool-header reactive"
    aria-expanded={hasDetail ? detailOpen : undefined}
    disabled={!hasDetail}
    onclick={() => {
      detailChoice = !detailOpen;
      rememberOpen("detail", detailChoice);
    }}
  >
    <span class="mark" aria-hidden="true">
      {#if isInProgress}<span class="pulse"></span>
      {:else if isFailed || childIncomplete}<span class="status-icon error-icon">✗</span>
      {:else if stopText}<span class="status-icon stop-icon">■</span>
      {:else if isSuccessful}<span class="status-icon success">✓</span>{/if}
    </span>
    <span class="tool-name">{displayedTool}</span>
    {#if argumentSummary}
      <span class="args-summary">{argumentSummary}</span>
    {/if}
    <span class="leader" aria-hidden="true"></span>
    {#if isInProgress}
      <!-- The time so far, counted each second. -->
      <span class="elapsed" aria-live="off">{elapsedSeconds}s</span>
    {:else if toolCall.duration_ms != null}
      <span class="duration">{durationWords(toolCall.duration_ms)}</span>
    {/if}
    {#if hasDetail}<span class="chevron" aria-hidden="true"><Icon name="chevron" size={0.7} /></span>{/if}
  </button>

  {#if isInProgress && toolCall.progress}
    <p class="progress">{toolCall.progress}</p>
  {/if}
  {#if childIncomplete}
    <p class="outcome" role="status">The delegated agent's answer is incomplete.</p>
  {:else if outcomeText}
    <p class="outcome" role="status">{toolCall.status === "waiting" && refusedQuestion ? "Not allowed. The call did not run." : outcomeText}</p>
  {:else if toolCall.status === "approved" && didNotRun}
    <p class="outcome" role="status">Allowed afterwards. The call did not run.</p>
  {:else if childWasStopped(toolCall)}
    <p class="outcome stopped" role="status">The agent was stopped.</p>
  {:else if stopText}
    <p class="outcome stopped" role="status">{stopText}</p>
  {/if}
  {#if refused && isFailed}
    <AllowAfterAll question={refusedQuestion} onAllowed={() => refused.read()} />
  {/if}

  {#if detailOpen}
    <div class="detail">
      {#if typeof toolCall.model_replay_truncated === "boolean" && !isCutShort}
        <p class="model-delivery">{toolCall.model_replay_truncated ? "Later turns are given a preview of this result." : "Later turns are given this result in full."}</p>
      {:else if awaitsRecord && (toolCall.status === "success" || toolCall.status === "error")}
        <!-- The line is held open for what the record will say, so the card
             keeps its height when the record takes the running reply's place. -->
        <p class="model-delivery" aria-hidden="true">&nbsp;</p>
      {/if}

      <!-- ---- The result, once the call has ended ---- -->
      {#if toolCall.result != null}
        {#if resultLink}<a class="result-link" href={resultLink}>Open result</a>{/if}
        <div class="tool-result" class:collapsed={isLongResult && !isExpanded}>
          {#if isLongResult && !isExpanded}
            <!-- Folded: the first three lines. -->
            <pre class="result-content result-preview">{resultText.split("\n").slice(0, 3).join("\n")}</pre>
          {:else}
            <pre class="result-content">{resultText}</pre>
          {/if}

          {#if toolCall.truncated}
            <span class="truncated-notice">
              Output truncated
              {#if toolCall.total_bytes != null}
                ({(toolCall.total_bytes / 1_024).toFixed(1)} KB total)
              {/if}
            </span>
          {/if}
        </div>

        {#if isLongResult}
          <button
            type="button"
            class="text-btn toggle-btn"
            onclick={() => {
              isExpanded = !isExpanded;
              rememberOpen("result", isExpanded);
            }}
            aria-expanded={isExpanded}
          >
            <!-- A result that was cut short has no full form to unfold. -->
            {isExpanded ? "Show less" : toolCall.truncated ? "Show more" : "Show full result"}
          </button>
        {/if}

        {#if hasEnvelope}
          <details
            open={rawOpen}
            ontoggle={(event) => {
              rawOpen = event.currentTarget.open;
              rememberOpen("raw", rawOpen);
            }}
          >
            <summary>Raw result</summary>
            <pre class="result-content">{rawResult}</pre>
          </details>
        {/if}
      {/if}

      {#if toolCall.admitted_as || toolCall.arguments !== null}
        <details
          class="tool-arguments"
          open={argsOpen}
          ontoggle={(event) => {
            argsOpen = event.currentTarget.open;
            rememberOpen("args", argsOpen);
          }}
        >
          <summary>{toolCall.admitted_as ? "Arguments sent for execution" : "Arguments"}</summary>
          <pre class="argument-content">{JSON.stringify(displayedArguments, null, 2)}</pre>
        </details>
      {/if}
      {#if toolCall.admitted_as && toolCall.arguments !== null}
        <details
          open={originalOpen}
          ontoggle={(event) => {
            originalOpen = event.currentTarget.open;
            rememberOpen("original", originalOpen);
          }}
        >
          <summary>Original arguments ({toolCall.tool})</summary>
          <pre class="argument-content">{JSON.stringify(toolCall.arguments, null, 2)}</pre>
        </details>
      {/if}
    </div>
  {/if}

  <!-- ---- The calls this call made (from python_execute, say) ---- -->
  {#if toolCall.sub_calls && toolCall.sub_calls.length > 0}
    <div class="sub-calls">
      {#each toolCall.sub_calls as subCall, index (`${index}:${subCall.call_id}`)}
        <ToolCallDisplay toolCall={subCall} {turnId} {isLive} {awaitsRecord} stateKey={`${openKey}/${index}:${subCall.call_id}`} />
      {/each}
    </div>
  {/if}
</div>

<style>
  .tool-call {
    min-width: 0;
  }

  .tool-header {
    display: flex;
    align-items: baseline;
    gap: 0.55rem;
    width: 100%;
    padding: 0.2rem 0.4rem 0.2rem 0;
    border-radius: var(--radius);
    font-family: var(--font-mono);
    font-size: var(--font-label-md);
    line-height: 1.6;
    text-align: left;
    cursor: pointer;
  }

  .tool-header:disabled {
    cursor: default;
  }

  /* The call's mark: a tick, a cross, a square for a stop, or a pulse. Shape says it as well as colour. */
  .mark {
    flex: none;
    width: 0.9rem;
    text-align: center;
  }

  .status-icon.success {
    color: var(--ink-mute);
  }

  .status-icon.error-icon {
    color: var(--error);
  }

  .status-icon.stop-icon {
    color: var(--ink-mute);
    font-size: 0.7em;
  }

  .pulse {
    display: inline-block;
    width: 0.45rem;
    height: 0.45rem;
    border-radius: 50%;
    background: var(--accent);
    animation: pulse 1.4s ease-in-out infinite;
  }

  @keyframes pulse {
    50% { opacity: 0.3; }
  }

  .tool-name {
    flex: none;
    color: var(--ink);
    font-weight: 500;
  }

  .error .tool-name {
    color: var(--error);
  }

  .args-summary {
    min-width: 0;
    overflow: hidden;
    color: var(--ink-mute);
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .leader {
    flex: 1;
    min-width: 1rem;
    border-bottom: 1px dotted var(--rule-soft);
    translate: 0 -0.25rem;
  }

  .elapsed,
  .duration {
    flex: none;
    color: var(--ink-mute);
    font-variant-numeric: tabular-nums;
  }

  .in-progress .elapsed {
    color: var(--warning);
  }

  .chevron {
    flex: none;
    align-self: center;
    display: inline-flex;
    color: var(--ink-faint);
    transition: rotate 0.2s var(--ease-out);
  }

  .open > .tool-header .chevron {
    rotate: 90deg;
  }

  .outcome {
    margin: 0 0 0.2rem 1.45rem;
    color: var(--error);
    font-size: var(--font-label-md);
  }

  .outcome.stopped {
    color: var(--ink-mute);
  }

  .progress {
    margin: 0 0 0.2rem 1.45rem;
    color: var(--ink-soft);
    font-size: var(--font-label-md);
    overflow-wrap: anywhere;
    white-space: pre-wrap;
  }

  .detail {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 0.35rem;
    margin: 0.1rem 0 0.5rem 1.45rem;
  }

  .model-delivery {
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .result-content,
  .argument-content {
    max-height: 26rem;
    padding: 0.55rem 0.75rem;
    overflow: auto;
    border-left: 2px solid var(--ink-faint);
    background: var(--surface);
    color: var(--ink-soft);
    font-family: var(--font-mono);
    font-size: var(--font-label-md);
    line-height: 1.6;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  .error .result-content {
    border-left-color: var(--error);
  }

  .result-preview {
    -webkit-mask-image: linear-gradient(black 40%, transparent);
    mask-image: linear-gradient(black 40%, transparent);
  }

  .truncated-notice {
    display: block;
    margin-top: 0.25rem;
    color: var(--warning);
    font-size: var(--font-label-md);
  }

  .toggle-btn,
  .result-link {
    justify-self: start;
    font-size: var(--font-label-md);
  }

  details summary {
    color: var(--ink-mute);
    font-size: var(--font-label-md);
    cursor: pointer;
  }

  details summary:hover {
    color: var(--ink);
  }

  details[open] summary {
    margin-bottom: 0.3rem;
  }

  .sub-calls {
    margin-left: 1.45rem;
    padding-left: 0.6rem;
    border-left: 1px solid var(--rule-soft);
  }
</style>
