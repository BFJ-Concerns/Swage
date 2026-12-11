<!--
  Tool call activity display — renders a single tool invocation inline
  in the conversation. Shows tool name, arguments summary, result (collapsible),
  duration, and success/error status.
-->
<script module lang="ts">
  export interface ToolCallOpenState {
    result: boolean;
    raw: boolean;
    args: boolean;
    original: boolean;
  }

  export const TOOL_CALL_OPEN_CONTEXT = Symbol("tool-call-open-state");
</script>

<script lang="ts">
  import type { ToolCallView } from "../types";
  import { getContext, onDestroy } from "svelte";
  // Self-import for recursive sub-call rendering.
  import ToolCallDisplay from "./ToolCallDisplay.svelte";

  // ---- Props ----------------------------------------------------------------

  interface Props {
    toolCall: ToolCallView;
    // true for live calls in the current turn; false for persisted history.
    isLive: boolean;
    // The call is drawn from the turn's own frames, ahead of the record,
    // which alone says what later turns receive of its result.
    awaitsRecord?: boolean;
  }

  let { toolCall, isLive, awaitsRecord = false }: Props = $props();

  // ---- State ----------------------------------------------------------------

  const openStates = getContext<Map<string, ToolCallOpenState> | undefined>(TOOL_CALL_OPEN_CONTEXT);
  const readInitialOpen = () => openStates?.get(toolCall.call_id);

  // Whether the result block is currently expanded. Default depends on length.
  let isExpanded = $state(readInitialOpen()?.result ?? false);
  let rawOpen = $state(readInitialOpen()?.raw ?? false);
  let argsOpen = $state(readInitialOpen()?.args ?? false);
  let originalOpen = $state(readInitialOpen()?.original ?? false);

  function rememberOpen(field: keyof ToolCallOpenState, value: boolean): void {
    if (!openStates) return;
    const prev = openStates.get(toolCall.call_id) ?? {
      result: false,
      raw: false,
      args: false,
      original: false,
    };
    openStates.set(toolCall.call_id, { ...prev, [field]: value });
  }

  // Elapsed seconds displayed while the call is in-progress.
  let elapsedSeconds = $state(0);

  // Timer handle — only active while isLive and no result yet.
  let timer: ReturnType<typeof setInterval> | null = null;

  // ---- Derived values -------------------------------------------------------

  // A call is in-progress when it is live and has no result yet.
  const isInProgress = $derived(isLive && toolCall.status === null);
  const didNotRun = $derived(
    toolCall.execution
      ? toolCall.execution.completion === "not_run"
      : ["blocked", "expired", "refused", "rejected"].includes(toolCall.status ?? ""),
  );
  const outcomeText = $derived.by(() => {
    const execution = toolCall.execution;
    if (toolCall.status === "expired" && didNotRun) return "Approval expired. The call did not run.";
    if (toolCall.status === "rejected" && didNotRun) return "Approval denied. The call did not run.";
    if (didNotRun) {
      if (toolCall.status === "interrupted") return "Interrupted before the call ran.";
      if (execution?.outcome === "cancelled") return "Cancelled before the call ran.";
      if (execution?.outcome === "refused" || toolCall.status === "blocked" || toolCall.status === "refused") {
        return "Call refused. It did not run.";
      }
      return "The call did not run.";
    }
    if (execution?.outcome === "rejected" && execution.completion === "confirmed") {
      return "The call ran and its result was rejected.";
    }
    if (toolCall.status === "interrupted") return "Call interrupted. Completion unconfirmed.";
    if (toolCall.status === "cancelled" || execution?.outcome === "cancelled") {
      return "Call cancelled. Completion unconfirmed.";
    }
    if (execution?.completion === "unknown") return "Call completion unconfirmed.";
    return toolCall.status === "error" ? "Call failed." : null;
  });
  const isFailed = $derived(outcomeText !== null);
  // A call cut short has no result of its own to hand later turns: its
  // result is the account of how it ended.
  const isCutShort = $derived(
    toolCall.status === "cancelled" || toolCall.status === "interrupted" ||
    toolCall.execution?.outcome === "cancelled",
  );
  const displayedTool = $derived(toolCall.admitted_as?.tool ?? toolCall.tool);
  const displayedArguments = $derived(toolCall.admitted_as ? toolCall.admitted_as.arguments : toolCall.arguments);
  const argumentSummary = $derived(argsSummary(displayedArguments, toolCall.admitted_as ? null : toolCall.summary));
  const childIncomplete = $derived(
    displayedTool === "delegate" && toolCall.status === "success" &&
    toolCall.result !== null && typeof toolCall.result === "object" &&
    "incomplete_reason" in toolCall.result && typeof toolCall.result.incomplete_reason === "string",
  );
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
    if (
      value !== null && typeof value === "object" &&
      "output" in value && typeof value.output === "string"
    ) {
      value = value.output;
    }
    if (typeof value === "string") {
      const structure = embeddedStructure(value);
      return structure === undefined ? readableText(value) : JSON.stringify(readableStructure(structure), null, 2);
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
  const resultLink = $derived.by(() => {
    let result = toolCall.result;
    if (typeof result === "string") {
      try { result = JSON.parse(result); } catch { return null; }
    }
    if (!result || typeof result !== "object" || !("view_url" in result)) return null;
    const path = result.view_url;
    return typeof path === "string" && /^\/(?![\/\\])[^\u0000-\u0020\u007f\\]*$/u.test(path) ? path : null;
  });
  const isLongResult = $derived(resultText.length >= 500);

  // Initialise expansion based on result length.
  $effect(() => {
    isExpanded = !isLongResult;
  });

  // ---- Elapsed timer --------------------------------------------------------

  $effect(() => {
    if (isInProgress) {
      // Reset and start counting when a new in-progress call arrives.
      elapsedSeconds = 0;
      timer = setInterval(() => {
        elapsedSeconds += 1;
      }, 1_000);
    } else {
      // Stop counting once the call completes or is no longer live.
      if (timer !== null) {
        clearInterval(timer);
        timer = null;
      }
    }
  });

  onDestroy(() => {
    if (timer !== null) clearInterval(timer);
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

  /** Format a duration in milliseconds to a compact human-readable string. */
  function formatDuration(ms: number): string {
    if (ms < 1_000) return `${ms}ms`;
    const s = (ms / 1_000).toFixed(1);
    return `${s}s`;
  }
</script>

<div
  class="tool-call"
  class:in-progress={isInProgress}
  class:completed={isSuccessful}
  class:error={isFailed}
>
  <!-- ---- Header: tool identity and inline status ---- -->
  <div class="tool-header">
    {#if isInProgress}
      <!-- Animated indicator for in-flight calls. -->
      <span class="pulse" aria-hidden="true"></span>
    {:else if isSuccessful}
      <span class="status-icon success" aria-hidden="true">✓</span>
    {:else if isFailed}
      <span class="status-icon error-icon" aria-hidden="true">✗</span>
    {/if}

    <span class="tool-name">{displayedTool}</span>

    {#if argumentSummary}
      <span class="args-summary">{argumentSummary}</span>
    {/if}

    {#if isInProgress}
      <!-- Live elapsed counter — updates every second. -->
      <span class="elapsed" aria-live="polite">{elapsedSeconds}s</span>
    {:else if toolCall.duration_ms !== null}
      <span class="duration">{formatDuration(toolCall.duration_ms)}</span>
    {/if}
  </div>

  {#if typeof toolCall.model_replay_truncated === "boolean" && !isCutShort}
    <p class="model-delivery">{toolCall.model_replay_truncated ? "Later turns receive a preview." : "Later turns receive the full result."}</p>
  {:else if awaitsRecord && (toolCall.status === "success" || toolCall.status === "error")}
    <!-- The line is held open for what the record will say, so the card
         keeps its height when the record takes the running reply's place. -->
    <p class="model-delivery" aria-hidden="true">&nbsp;</p>
  {/if}

  {#if childIncomplete}
    <p role="status">Child response incomplete</p>
  {:else if outcomeText}
    <p role="status">{outcomeText}</p>
  {/if}

  <!-- ---- Result block: only shown once the call has completed ---- -->
  {#if toolCall.result !== null}
    {#if resultLink}<a class="result-link" href={resultLink}>Open result</a>{/if}
    <div class="tool-result" class:collapsed={isLongResult && !isExpanded}>
      {#if isLongResult && !isExpanded}
        <!-- Collapsed view: preview of first ~3 lines. -->
        <pre class="result-content result-preview">{resultText.split("\n").slice(0, 3).join("\n")}</pre>
      {:else}
        <pre class="result-content">{resultText}</pre>
      {/if}

      {#if toolCall.truncated}
        <!-- Notify the user that the full output was larger. -->
        <span class="truncated-notice">
          Output truncated
          {#if toolCall.total_bytes !== null}
            ({(toolCall.total_bytes / 1_024).toFixed(1)} KB total)
          {/if}
        </span>
      {/if}
    </div>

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

    {#if isLongResult}
      <!-- Toggle sits below the result block so it doesn't shift the header. -->
      <button
        class="toggle-btn"
        onclick={() => {
          isExpanded = !isExpanded;
          rememberOpen("result", isExpanded);
        }}
        aria-expanded={isExpanded}
      >
        {isExpanded ? "Collapse" : "Expand"}
      </button>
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
      <summary>Original request for {toolCall.tool}</summary>
      <pre class="argument-content">{JSON.stringify(toolCall.arguments, null, 2)}</pre>
    </details>
  {/if}

  <!-- ---- Sub-calls: tools invoked within this call (e.g. from python_execute) ---- -->
  {#if toolCall.sub_calls && toolCall.sub_calls.length > 0}
    <div class="sub-calls">
      {#each toolCall.sub_calls as subCall, index (`${index}:${subCall.call_id}`)}
        <!-- Each sub-call has its own independent expand/collapse and elapsed timer. -->
        <ToolCallDisplay toolCall={subCall} {isLive} {awaitsRecord} />
      {/each}
    </div>
  {/if}
</div>

<style>
  /*
    Tool calls render in the riso "tool" voice: dashed orange ink, mono type,
    no bubble background. The dashed left rule signals "the system speaks".
  */

  .tool-call {
    display: flex;
    flex-direction: column;
    gap: 4px;
    padding: 6px 0 6px 12px;
    border-left: 3px dashed var(--accent);
    font-family: var(--font-mono);
    font-size: 12px;
    line-height: 1.4;
    color: var(--ink-orange);
    max-width: 100%;
  }

  .tool-call.completed {
    color: var(--ink);
    border-left-color: var(--ink);
    border-left-style: dashed;
  }

  .tool-call.error {
    /* Trouble uses the error token rather than the action orange. */
    border-left-style: solid;
    border-left-color: var(--error);
  }

  /* ---- Header row --------------------------------------------------------- */

  .tool-header {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    font-weight: 500;
    letter-spacing: 0.04em;
  }

  .tool-name {
    text-transform: uppercase;
    letter-spacing: 0.1em;
    font-weight: 500;
  }

  .args-summary {
    color: var(--ink-soft);
    font-weight: 400;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    max-width: 48ch;
    /* Args summary inherits the mono family from .tool-call. */
  }

  /* ---- Status icons and indicators --------------------------------------- */

  .status-icon {
    font-size: 11px;
    flex-shrink: 0;
  }

  .status-icon.success {
    color: var(--ink);
  }

  .status-icon.error-icon {
    color: var(--error);
  }

  /* Pulsing pip for in-progress calls — square not round, in keeping with
     the rest of the riso vocabulary. */
  .pulse {
    display: inline-block;
    width: 8px;
    height: 8px;
    background: var(--accent);
    flex-shrink: 0;
    animation: pulse 1.4s ease-in-out infinite;
  }

  @keyframes pulse {
    0%, 100% { opacity: 1; }
    50% { opacity: 0.35; }
  }

  /* ---- Duration and elapsed counter -------------------------------------- */

  .duration,
  .elapsed {
    margin-left: auto;
    color: var(--ink-soft);
    font-size: 10px;
    letter-spacing: 0.08em;
    flex-shrink: 0;
  }

  /* ---- Result block ------------------------------------------------------- */

  .tool-result {
    display: flex;
    flex-direction: column;
    gap: 4px;
  }

  .result-content,
  .argument-content {
    margin: 0;
    font-family: var(--font-mono);
    font-size: 11.5px;
    line-height: 1.5;
    white-space: pre-wrap;
    word-break: break-word;
    background: var(--paper-deep);
    color: var(--ink);
    padding: 8px 10px;
    border-left: 2px solid var(--ink);
    max-height: 300px;
    overflow-y: auto;
  }

  .model-delivery {
    margin: 0;
    font-family: var(--font-mono);
    font-size: 11.5px;
    color: var(--ink-soft);
  }

  .result-preview {
    max-height: none;
  }

  /* ---- Truncation notice -------------------------------------------------- */

  .truncated-notice {
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: 10px;
    letter-spacing: 0.16em;
    text-transform: uppercase;
    color: var(--ink-orange);
  }

  /* ---- Sub-calls ---------------------------------------------------------- */

  .sub-calls {
    display: flex;
    flex-direction: column;
    gap: 4px;
    padding-left: 14px;
    border-left: 2px dotted var(--rule-soft);
    margin-top: 4px;
  }

  /* ---- Expand / collapse toggle ------------------------------------------ */

  .toggle-btn {
    align-self: flex-start;
    padding: 3px 10px;
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: 10px;
    line-height: 1;
    letter-spacing: 0.16em;
    text-transform: uppercase;
    background: transparent;
    border: 1px solid var(--ink);
    color: var(--ink);
    cursor: pointer;
  }

  .toggle-btn:hover {
    background: var(--ink);
    color: var(--paper);
  }
</style>
