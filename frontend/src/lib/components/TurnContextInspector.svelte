<!--
  Turn context inspector — renders the assembled-context report recorded for
  one turn: which elements built the model's context, at what token cost,
  with what compaction, warnings, declared omissions, and fallbacks.

  Read-only by design: the report is the audit record of what already
  happened, fetched rather than streamed, so what renders is always what was
  durably recorded. While the turn is still running its record keeps
  growing, so the inspector fetches it again until the turn ends.

  It opens as a panel over the right of the page, on solid ground, whichever
  page asked for it. Escape closes it.
-->
<script lang="ts">
  import type { StepFiller } from "../protocol/StepFiller";
  import type { EffortControl } from "../protocol/EffortControl";
  import type { RequireApprovalEntry } from "../protocol/RequireApprovalEntry";
  import type { OpeningAccount } from "../protocol/OpeningAccount";
  import type { ProviderAttemptOutcome } from "../protocol/ProviderAttemptOutcome";
  import type { HookAttachment } from "../protocol/HookAttachment";
  import type { TurnChange } from "../protocol/TurnChange";
  import type { TurnChangeMaker } from "../protocol/TurnChangeMaker";
  import type { TurnChangePart } from "../protocol/TurnChangePart";
  import type { TurnIsolationView } from "../protocol/TurnIsolationView";
  import {
    fetchTurnContext,
    type TurnContextReport,
  } from "../api/turns";
  import Icon from "./Icon.svelte";
  import ToolsWithoutEffect from "./ToolsWithoutEffect.svelte";
  import { formatElapsed } from "../run-times";
  import { cachedInputWords, tokensWords, turnCostWords, type TurnCostFigures } from "../model-call-words";

  interface Props {
    turnId: string;
    inherited?: boolean;
    // Called when the user dismisses the inspector.
    onClose: () => void;
  }

  let { turnId, inherited = false, onClose }: Props = $props();

  let panel: HTMLElement | undefined = $state();

  // Keyboard focus follows the panel as it opens, so Escape and the reading
  // keys act on it at once.
  $effect(() => {
    panel?.focus();
  });

  function onKeydown(event: KeyboardEvent): void {
    if (event.key !== "Escape") return;
    event.stopPropagation();
    onClose();
  }

  // How long a running turn's record is left before it is fetched again.
  const RUNNING_REFRESH_MS = 2000;

  let report = $state<TurnContextReport | null>(null);
  let running = $state(false);
  let isolation = $state<TurnIsolationView | null>(null);
  let cost = $state<TurnCostFigures>({});
  let changes = $state<TurnChange[]>([]);
  let loadState = $state<"loading" | "loaded" | "absent" | "error">("loading");
  let errorMessage = $state("");

  $effect(() => {
    // Pin the requests to the turn that started them: when the user selects
    // another turn, or closes the inspector, before a response lands, the
    // stale result is dropped rather than rendered against the wrong turn,
    // and no further refresh is scheduled for it.
    const requestedTurnId = turnId;
    let current = true;
    let refresh: ReturnType<typeof setTimeout> | undefined;
    loadState = "loading";
    running = false;
    // A turn's ending and the last of its record are written separately,
    // so once a turn seen running has ended its record is fetched once more.
    // What its hooks do then can still be charged to it, so its cost can come
    // later than that.
    let sawRunning = false;
    const load = () => {
      fetchTurnContext(requestedTurnId)
        .then((loaded) => {
          if (!current) return;
          report = loaded?.report ?? null;
          running = loaded?.running ?? false;
          isolation = loaded?.isolation ?? null;
          cost = loaded ?? {};
          changes = loaded?.changes ?? [];
          loadState = loaded === null ? "absent" : "loaded";
          if (running || sawRunning || cost.costPending) refresh = setTimeout(load, RUNNING_REFRESH_MS);
          sawRunning = running;
        })
        .catch((error: unknown) => {
          if (!current) return;
          errorMessage = error instanceof Error ? error.message : String(error);
          loadState = "error";
        });
    };
    load();
    return () => {
      current = false;
      clearTimeout(refresh);
    };
  });

  // Whether the turn's commands ran sandboxed, said plainly.
  function sandboxStatement(isolation: TurnIsolationView | null): string {
    if (isolation === null) return "Sandbox: not yet recorded for this turn";
    switch (isolation.kind) {
      case "isolated":
        return "Sandbox: commands ran sandboxed";
      case "sandbox_disabled":
        return "Sandbox: off — commands ran without the sandbox, as configured";
      case "degraded":
        return `Sandbox: commands ran without the sandbox — ${isolation.reason}`;
    }
  }

  function object(value: unknown): Record<string, unknown> {
    return value !== null && typeof value === "object" && !Array.isArray(value)
      ? value as Record<string, unknown> : {};
  }

  function list(value: unknown): unknown[] {
    return Array.isArray(value) ? value : [];
  }

  // A divergence names its kind and says what differs, as a pair or as a
  // record. Anything else is shown as it was recorded.
  function divergence(value: unknown): { kind: string; text: string } | null {
    if (Array.isArray(value) && value.length === 2 && value.every((part) => typeof part === "string")) {
      return { kind: value[0], text: value[1] };
    }
    const record = object(value);
    return typeof record.kind === "string" && typeof record.text === "string"
      ? { kind: record.kind, text: record.text } : null;
  }

  // Exclude assignment metadata from the snapshot, while preserving the
  // provider body verbatim: schema property names are part of the request.
  function blind(value: unknown): unknown {
    if (Array.isArray(value)) return value.map(blind);
    if (value !== null && typeof value === "object") {
      return Object.fromEntries(Object.entries(value).filter(([key]) =>
        !/^(variant(_id|_name)?|experiment_assignment|selected_variant)$/i.test(key),
      ));
    }
    return value;
  }

  function sentEffort(control: EffortControl, sent: boolean): string {
    switch (control.kind) {
      case "level": return control.level;
      case "budget": return `${control.tokens} thinking tokens`;
      case "disabled": return "Disabled";
      case "enabled": return "Switched on";
      case "omitted": return sent ? "No effort control sent" : "No effort control prepared";
    }
  }

  // A request with no attempt is the one prepared before the round began;
  // one whose attempt sent nothing never reached the provider.
  function requestLabel(attempted: boolean, outcome: ProviderAttemptOutcome | undefined): string {
    if (!attempted) return "Prepared request, not yet sent";
    return outcome === "not_sent" ? "Request not sent" : "Sent request";
  }

  function outcomeLabel(outcome: ProviderAttemptOutcome): string {
    return outcome === "not_sent" ? "not sent" : outcome;
  }

  // A tool-permission approval entry is a tool name, or the tool with its
  // timeout settings.
  function approvalTool(entry: RequireApprovalEntry): string {
    return typeof entry === "string" ? entry : entry.tool;
  }

  function names(entries: Array<RequireApprovalEntry>): string {
    const tools = entries.map(approvalTool).filter((name) => name !== "");
    return tools.length > 0 ? tools.join(", ") : "None";
  }

  const visible = $derived(report?.provider_visible ?? null);
  const toolPermissions = $derived(report?.effective_tool_permissions ?? null);
  const toolRoot = $derived(report?.tool_scope?.effective_root);
  const attempts = $derived(report?.provider_attempts ?? []);
  // The turn's latest round, and the attempt that answered it: the model
  // that served it, which after failover is not the model selected. A
  // round no attempt answered is served by none, whatever answered before.
  const lastRound = $derived(attempts.at(-1)?.round ?? null);
  const servingAttempt = $derived(
    attempts.findLast((attempt) => attempt.round === lastRound && attempt.outcome === "succeeded") ?? null,
  );
  const attemptsById = $derived(new Map(attempts.map(attempt => [attempt.id, attempt])));
  const model = $derived(visible?.effective_model ?? null);
  const effort = $derived(visible?.effort ?? null);
  const requests = $derived(visible?.requests ?? []);
  // The final concrete attempt in each round is the request that served it
  // (or the last request tried when the whole round failed).
  const fullRequests = $derived(Array.from(new Map(requests.map(request => [request.round, request])).values()));
  const totalTokens = $derived(report?.total_tokens ?? 0);
  const turnGraph = $derived(report?.turn_graph);
  // The definitions of the tools go with every request beside the context,
  // the dearest first here, since a reader comes to see what costs most.
  const toolDefinitions = $derived(
    [...(report?.tool_definitions ?? [])].sort((a, b) => b.token_count - a.token_count),
  );
  const toolTokens = $derived(toolDefinitions.reduce((sum, tool) => sum + tool.token_count, 0));
  const opening = $derived(report?.opening ?? null);
  const openingSent = $derived(attempts.some((attempt) => attempt.outcome !== "not_sent"));

  function openingStatement(opening: OpeningAccount, sent: boolean): string {
    if (opening.first_sent_by !== turnId) {
      return sent
        ? "System instructions and tool definitions were reused from an earlier turn so the provider can use its prompt cache."
        : "System instructions and tool definitions were prepared from an earlier turn so the provider can use its prompt cache.";
    }
    const lead = sent ? "were resent" : "were prepared fresh";
    switch (opening.opened_for) {
      case "first":
        return `System instructions and tool definitions ${sent ? "were sent fresh" : "were prepared fresh"} because there was no earlier opening to reuse.`;
      case "model":
        return `System instructions and tool definitions ${lead} because a different model was selected for this turn.`;
      case "tools":
        return `System instructions and tool definitions ${lead} because a tool was added or changed.`;
      case "compaction":
        return `System instructions and tool definitions ${lead} because earlier messages were summarised or omitted.`;
      case "assembly":
        return `System instructions and tool definitions ${lead} because context assembly changed which elements were included.`;
      case "taken_away":
        return `System instructions and tool definitions ${lead} because a folder or reference file they drew on is no longer available to the agent.`;
      case "secret":
        return `System instructions and tool definitions ${lead} because an earlier version or change contained a stored secret.`;
      case "unrecoverable":
        return `System instructions and tool definitions ${lead} because the previous opening could not be verified or updated in place.`;
    }
  }

  function fillerLabel(filler: StepFiller): string {
    switch (filler.kind) {
      case "builtin":
        return "built-in";
      case "plugin":
        return `plugin ${filler.name}`;
      case "workflow":
        return `workflow ${filler.name}`;
    }
  }

  // A hook variants can stand at is named by that location, as its changes
  // are, whichever plugin the record names.
  function hookLabel(hook: HookAttachment, attached: boolean): string {
    const maker = hook.function ? `the plugin serving hooks.${hook.point}.${hook.function}` : hook.plugin;
    const placement = hook.placed_by ? `, placed by plugin ${hook.placed_by.plugin}` : "";
    return `${maker} at ${hook.point}${attached ? ` (${hook.mode})` : ""}${placement}`;
  }

  // The plugin that composed the context, where the assembly did not.
  const composer = $derived.by(() => {
    const served = turnGraph?.context_program.served;
    return served && served !== "builtin" ? served : null;
  });

  const changedParts: Record<TurnChangePart, string> = {
    message: "an incoming message",
    context: "the context",
    summary_request: "what the summary was written from",
    summary: "the summary",
    request: "the request to the model",
    reply: "the model’s reply",
    tool_call: "a tool call",
    tool_refusal: "a tool call",
    tool_result: "a tool’s result",
  };

  function makerLabel(by: TurnChangeMaker): string {
    switch (by.kind) {
      case "plugin":
        return `Plugin ${by.name}`;
      case "workflow":
        return `Workflow ${by.name}`;
      case "location":
        return `The plugin serving ${by.location}`;
    }
  }

  function changeLabel(change: TurnChange): string {
    const refused = change.changed === "tool_refusal";
    const part = change.tool && (change.changed === "tool_call" || refused) ? `the call to ${change.tool}`
      : change.tool && change.changed === "tool_result" ? `the result of ${change.tool}`
      : changedParts[change.changed];
    return `${refused ? "refused" : "changed"} ${part}${change.round != null ? ` in round ${change.round}` : ""}${change.step ? ` · step ${change.step}` : ""}`;
  }

  function changedText(value: unknown): string {
    return typeof value === "string" ? value : JSON.stringify(blind(value), null, 2);
  }

  const durationMs = $derived(
    report
      ? Math.round(
          report.duration.secs * 1000 + report.duration.nanos / 1_000_000,
        )
      : 0,
  );
</script>

<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<aside class="context-inspector" aria-label="Turn context" tabindex="-1" bind:this={panel} onkeydown={onKeydown}>
  <header>
    <h2>{inherited ? "Context for the original turn" : "Context for this turn"}</h2>
    <button type="button" class="icon-btn" onclick={onClose} aria-label="Close"><Icon name="close" /></button>
  </header>

  <div class="body">
  {#if loadState === "loading"}
    <p class="status">Loading turn context…</p>
  {:else if loadState === "absent"}
    <p class="status">
      No context report was recorded for this turn. Reports exist for turns
      that reached context assembly.
    </p>
  {:else if loadState === "error"}
    <p class="status error">{errorMessage}</p>
  {:else if report}
    <p class="summary">
      {#if composer}Composed by <strong>{composer}</strong>{:else}Assembled by <strong>{report.assembly_name}</strong>{/if} — request total:
      {totalTokens} tokens in {durationMs}&nbsp;ms{toolDefinitions.length > 0
        ? `, and about ${toolTokens} more for the definitions of ${toolDefinitions.length} ${toolDefinitions.length === 1 ? "tool" : "tools"}`
        : ""}. The
      {report.elements.length} per-element estimates below are non-additive and
      do not sum to the request total.
    </p>

    <table class="elements">
      <thead>
        <tr>
          <th scope="col">Element</th>
          <th scope="col">From</th>
          <th scope="col" class="numeric">Estimated tokens</th>
        </tr>
      </thead>
      <tbody>
        {#each report.elements as element (element.name)}
          <tr>
            <td>{element.name}</td>
            <td>
              {element.source}
              {#if element.preview}
                <span class="preview">{element.preview}</span>
              {/if}
              {#if element.full_text !== null && element.full_text !== undefined}
                <details>
                  <summary>Full text · {element.name}</summary>
                  <pre>{element.full_text}</pre>
                </details>
              {/if}
            </td>
            <td class="numeric">{element.token_count}</td>
          </tr>
        {/each}
        {#if toolDefinitions.length > 0}
          <tr>
            <td>tool definitions</td>
            <td>
              <details>
                <summary>{toolDefinitions.length} {toolDefinitions.length === 1 ? "tool" : "tools"} {openingSent ? "sent with each request" : "prepared for each request"}</summary>
                <table class="tool-definitions">
                  <thead>
                    <tr>
                      <th scope="col">Tool</th>
                      <th scope="col" class="numeric">Estimated tokens</th>
                    </tr>
                  </thead>
                  <tbody>
                    {#each toolDefinitions as tool (tool.name)}
                      <tr>
                        <td>{tool.name}</td>
                        <td class="numeric">{tool.token_count}</td>
                      </tr>
                    {/each}
                  </tbody>
                </table>
              </details>
            </td>
            <td class="numeric">{toolTokens}</td>
          </tr>
        {/if}
      </tbody>
    </table>

    {#if changes.length > 0}
      <section class="changes" aria-label="Changed by plugins">
        <h3>Changed by plugins</h3>
        <ol>
          {#each changes as change, index (index)}
            <li>
              <strong>{makerLabel(change.by)}</strong> {changeLabel(change)}
              <details>
                <summary>Before and after</summary>
                <h4>Before</h4>
                <pre>{changedText(change.before)}</pre>
                <h4>After</h4>
                <pre>{changedText(change.after)}</pre>
              </details>
            </li>
          {/each}
        </ol>
      </section>
    {/if}

    {#if opening}
      <section aria-label="Opening">
        <h3>Opening</h3>
        <p>{openingStatement(opening, openingSent)}</p>
        {#if opening.told?.length}
          <p>{openingSent ? "Changes this turn told the model of" : "Changes prepared for the model"}: {opening.told.join(", ")}</p>
        {/if}
      </section>
    {/if}

    {#if model || effort || attempts.length > 0 || report.budget != null || report.budget_remaining != null || !running}
      <section aria-label="Effective request">
        <h3>Effective request</h3>
        {#if model?.model_id}<p>Selected model: {model.model_id}</p>{/if}
        {#if model?.provider_id}<p>Selected provider: {model.provider_id}</p>{/if}
        {#if servingAttempt}
          <p>Served by: {servingAttempt.provider} · {servingAttempt.model_id} · route {servingAttempt.route_id}</p>
          {#if servingAttempt.destination?.url}<p>Endpoint: {servingAttempt.destination.url}</p>{/if}
        {:else if attempts.length > 0}
          <p>Served by: {running ? "no attempt has answered yet" : `no attempt answered round ${lastRound}`}</p>
        {/if}
        {#if effort}
          <p>Effort: {effort.requested} → {effort.clamped_to ?? effort.requested}{effort.clamped_to ? " (clamped)" : ""}</p>
          <p>{openingSent ? "Sent effort" : "Prepared effort"}: {sentEffort(effort.control, openingSent)}</p>
          {#if effort.note}<p>{effort.note}</p>{/if}
        {/if}
        {#if report.budget != null}<p>Configured budget: {report.budget} tokens</p>{/if}
        {#if report.budget_remaining != null}<p>Remaining: {report.budget_remaining} tokens</p>{/if}
        {#if !running}
          <p>Turn cost: {turnCostWords(cost)}</p>
        {/if}
      </section>
    {/if}

    {#if fullRequests.length > 0}
      <section aria-label="Provider requests">
        <h3>Provider requests</h3>
        {#each fullRequests as request}
          {@const attempt = request.attempt_id != null ? attemptsById.get(request.attempt_id) : undefined}
          {@const label = requestLabel(request.attempt_id != null, attempt?.outcome)}
          {@const destination = attempt?.destination?.url}
          {#if request.request != null}
            <details>
              <summary>{label} · round {request.round}</summary>
              {#if destination}<p>Endpoint: {destination}</p>{/if}
              <pre>{JSON.stringify(blind(request.request), null, 2)}</pre>
            </details>
          {:else}
            <p>{label} unavailable · round {request.round}</p>
          {/if}
          {#if list(object(request.request).divergences).length > 0}
            <section class="divergences" aria-label="Request divergences">
              <h4>Request divergences · round {request.round}</h4>
              <ul>
                {#each list(blind(object(request.request).divergences)) as recorded}
                  {@const named = divergence(recorded)}
                  {#if named}
                    <li><code>{named.kind}</code> {named.text}</li>
                  {:else}
                    <li><pre>{JSON.stringify(recorded, null, 2)}</pre></li>
                  {/if}
                {/each}
              </ul>
            </section>
          {/if}
        {/each}
      </section>
    {/if}

    {#if (report.provider_attempts ?? []).length > 0}
      <section aria-label="Provider attempts">
        <h3>Provider attempts</h3>
        <ol>
          {#each report.provider_attempts as attempt}
            <li>Round {attempt.round}, attempt {attempt.attempt}: {outcomeLabel(attempt.outcome)}
              <div>{attempt.provider} · {attempt.model_id} · route {attempt.route_id}</div>
              <div>Started: {new Date(attempt.started_at_ms).toISOString()}</div>
              <div>Ended: {attempt.ended_at_ms == null ? "In progress" : new Date(attempt.ended_at_ms).toISOString()}</div>
              {#if attempt.usage}
                {@const cached = cachedInputWords(attempt.usage.cache_read_input_tokens, attempt.usage.cache_write_input_tokens)}
                <div>Usage: {attempt.usage.input_tokens ?? "not reported"} in, {attempt.usage.output_tokens ?? "not reported"} out</div>
                {#if cached}<div>Prompt cache: {cached}</div>{/if}
              {/if}
              {#if attempt.error}<pre>{attempt.error}</pre>{/if}
              {#if attempt.destination?.url}<div>Endpoint: {attempt.destination.url}</div>{/if}
              {#if attempt.request}
                <details>
                  <summary>Attempt request</summary>
                  <pre>{JSON.stringify(blind(attempt.request), null, 2)}</pre>
                </details>
              {/if}
            </li>
          {/each}
        </ol>
      </section>
    {/if}

    <section aria-label="Tool settings">
      <h3>Tool settings</h3>
      <p>{sandboxStatement(isolation)}</p>
      {#if toolPermissions}
        {#if toolPermissions.sent}
          <p>{openingSent ? "Sent to the model" : "Prepared for the model"}: {toolPermissions.sent.length ? toolPermissions.sent.join(", ") : "No tools"}</p>
        {/if}
        {#if toolPermissions.without_effect?.length}
          <p>Tools missing at the start despite the agent’s definition</p>
          <ToolsWithoutEffect tools={toolPermissions.without_effect} />
        {/if}
        <p>Allowed at the start: {names(toolPermissions.allow)}</p>
        <p>Denied: {names(toolPermissions.deny)}</p>
        {#if toolPermissions.unmatched_denials?.length}
          <p class="notice warning">{toolPermissions.unmatched_denials.join(", ")} — these deny rules withheld no tools on this turn. Check the tool and bundle names.</p>
        {/if}
        <p>May require approval: {names(toolPermissions.require_approval)}</p>
      {/if}
      {#if toolRoot}<p>Workspace root: {toolRoot}</p>{/if}
    </section>

    {#if turnGraph}
      <section class="turn-graph">
        <h3>Turn graph</h3>
        <p>Revision {turnGraph.revision}</p>
        <ul>
          <li>
            context program: {fillerLabel(turnGraph.context_program.filler)}; served by
            {turnGraph.context_program.served}{turnGraph.context_program.fallback
              ? ` — fell back: ${turnGraph.context_program.fallback}`
              : ""}
          </li>
          <li>
            {#if "removed" in turnGraph.succession}
              succession: removed in this revision; not run
            {:else}
              succession: {fillerLabel(turnGraph.succession.filler)}; {turnGraph.succession.served
                ? `served by ${turnGraph.succession.served}`
                : turnGraph.succession.summary_failed ? "summary failed" : "not run this turn"}{turnGraph.succession.fallback
                ? ` — fell back: ${turnGraph.succession.fallback}`
                : ""}
            {/if}
          </li>
          {#each turnGraph.steps ?? [] as step (step.id)}
            <li>
              step {step.id}, {step.position} {step.slot}: {fillerLabel(step.filler)}{step.placed_by
                ? `, placed by plugin ${step.placed_by.plugin}`
                : ""}
            </li>
          {/each}
          {#if turnGraph.hooks.attached.length > 0}
            <li>
              hooks: {turnGraph.hooks.attached
                .map((hook) => hookLabel(hook, true))
                .join(", ")}
            </li>
          {/if}
          {#if turnGraph.hooks.skipped.length > 0}
            <li>
              hooks skipped (plugin not serving): {turnGraph.hooks.skipped
                .map((hook) => hookLabel(hook, false))
                .join(", ")}
            </li>
          {/if}
          {#if turnGraph.branches.length > 0}
            <li>branches: {turnGraph.branches.join(", ")}</li>
          {/if}
        </ul>
      </section>
    {/if}

    {#if report.compaction_applied.length > 0}
      <section>
        <h3>Compaction</h3>
        <ul>
          {#each report.compaction_applied as record}
            <li>
              {record.element} via {record.actual_strategy}{record.actual_strategy !==
              record.requested_strategy
                ? ` (requested ${record.requested_strategy})`
                : ""}: {record.tokens_before} → {record.tokens_after} tokens
              ({record.messages_removed} messages removed){record.duration_ms != null
                ? `, in ${formatElapsed(record.duration_ms)}`
                : ""}
              <!-- Why the pass failed, unless a call below already says it. -->
              {#if record.failure_reason && !record.calls.some((call) => call.failure_reason === record.failure_reason)}
                <div class="error">{record.failure_reason}</div>
              {/if}
              {#if record.calls.length > 0}
                <ol class="calls">
                  {#each record.calls as call}
                    <li>
                      {call.stage} · {call.model} · {tokensWords(call.input_tokens, call.output_tokens) ?? "usage not reported"}{call.duration_ms != null ? ` · ${formatElapsed(call.duration_ms)}` : ""}
                      {#if call.failure_reason}<div class="error">{call.failure_reason}</div>{/if}
                      {#if call.provider_stop_reason}<div>Provider said: {call.provider_stop_reason}</div>{/if}
                      {#if call.request != null}
                        <details>
                          <summary>{call.stage} request</summary>
                          <pre>{JSON.stringify(blind(call.request), null, 2)}</pre>
                        </details>
                      {/if}
                      {#if call.response != null}
                        <details>
                          <summary>{call.stage} reply</summary>
                          <pre>{call.response}</pre>
                        </details>
                      {/if}
                    </li>
                  {/each}
                </ol>
              {/if}
            </li>
          {/each}
        </ul>
      </section>
    {/if}

    {#if (report.declared_omissions ?? []).length > 0}
      <section>
        <h3>Omitted from context</h3>
        <ul>
          {#each report.declared_omissions ?? [] as omission}
            <li>
              <strong>{omission.element}</strong>
              <span class="reason">{omission.reason}</span>
            </li>
          {/each}
        </ul>
      </section>
    {/if}

    {#if report.errors.length > 0}
      <section>
        <h3>Fallbacks</h3>
        <ul>
          {#each report.errors as assemblyError}
            <li class="error">
              {assemblyError.message} — served by
              {assemblyError.fallback_used} instead.
            </li>
          {/each}
        </ul>
      </section>
    {/if}

    {#if report.warnings.length > 0}
      <section>
        <h3>Warnings</h3>
        <ul>
          {#each report.warnings as warning}
            <li>{warning}</li>
          {/each}
        </ul>
      </section>
    {/if}
  {/if}
  </div>
</aside>

<style>
  /* A panel over the right of the page. It is fixed to the viewport, so it
     reads the same from a conversation and from the record. */
  .context-inspector {
    position: fixed;
    inset: 0 0 0 auto;
    z-index: 40;
    display: flex;
    flex-direction: column;
    width: min(46rem, 100vw);
    background: var(--surface);
    border-left: var(--border);
    box-shadow: var(--shadow-float);
    font-size: var(--font-body-sm);
    line-height: 1.55;
  }

  .context-inspector:focus-visible {
    outline: none;
  }

  header {
    display: flex;
    flex: none;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-3);
    padding: var(--space-3) var(--space-4) var(--space-3) var(--space-5);
    border-bottom: var(--rule);
  }

  h2 {
    font-size: var(--font-body-lg);
    font-weight: 600;
  }

  .body {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: var(--space-4) var(--space-5) var(--space-7);
    scrollbar-gutter: stable;
  }

  .summary {
    max-width: var(--measure);
    color: var(--ink-soft);
  }

  .summary strong {
    color: var(--ink);
  }

  .status {
    color: var(--ink-soft);
  }

  .error {
    color: var(--error);
  }

  section {
    margin-top: var(--space-5);
    padding-top: var(--space-4);
    border-top: var(--rule);
  }

  /* A section inside a section is part of it, not a new one. */
  section section {
    margin-top: var(--space-2);
    padding-top: 0;
    border-top: 0;
  }

  h3 {
    margin-bottom: var(--space-2);
    font-size: var(--font-body-md);
    font-weight: 600;
  }

  h4 {
    margin: var(--space-3) 0 var(--space-1);
    color: var(--ink-soft);
    font-size: var(--font-label-md);
    font-weight: 600;
  }

  section p,
  li > div {
    overflow-wrap: anywhere;
  }

  ul,
  ol {
    display: grid;
    gap: var(--space-2);
    padding-left: 1.2em;
  }

  .divergences ul {
    padding-left: 0;
    list-style: none;
  }

  .divergences li {
    color: var(--ink-soft);
  }

  code {
    margin-right: 0.35em;
    color: var(--ink);
    font-family: var(--font-mono);
    font-size: 0.92em;
  }

  details {
    margin: var(--space-2) 0;
  }

  summary {
    width: fit-content;
    color: var(--ink-soft);
    cursor: pointer;
  }

  summary:hover,
  details[open] > summary {
    color: var(--ink);
  }

  pre {
    max-height: 26rem;
    margin-top: var(--space-2);
    padding: var(--space-3);
    overflow: auto;
    background: var(--ground);
    border: var(--rule);
    font-family: var(--font-mono);
    font-size: var(--font-label-md);
    line-height: 1.6;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  table.elements {
    width: 100%;
    margin-top: var(--space-4);
    border-collapse: collapse;
    border-top: var(--rule);
  }

  th {
    color: var(--ink-mute);
    font-size: var(--font-label-md);
    font-weight: 500;
  }

  th,
  td {
    padding: var(--space-2) var(--space-3) var(--space-2) 0;
    border-bottom: var(--rule);
    text-align: left;
    vertical-align: top;
  }

  th:last-child,
  td:last-child {
    padding-right: 0;
  }

  .numeric {
    text-align: right;
    font-variant-numeric: tabular-nums;
    white-space: nowrap;
  }

  .reason,
  .preview {
    display: block;
    color: var(--ink-soft);
    font-size: var(--font-label-md);
    overflow-wrap: anywhere;
  }
</style>
