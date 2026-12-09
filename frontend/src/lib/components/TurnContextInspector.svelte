<!--
  Turn context inspector — renders the assembled-context report recorded for
  one turn: which elements built the model's context, at what token cost,
  with what compaction, warnings, declared omissions, and fallbacks.

  Read-only by design: the report is the audit record of what already
  happened, fetched rather than streamed, so what renders is always what was
  durably recorded. While the turn is still running its record keeps
  growing, so the inspector fetches it again until the turn ends.
-->
<script lang="ts">
  import type { StepFiller } from "../protocol/StepFiller";
  import type { EffortControl } from "../protocol/EffortControl";
  import type { RequireApprovalEntry } from "../protocol/RequireApprovalEntry";
  import type { ProviderAttemptOutcome } from "../protocol/ProviderAttemptOutcome";
  import type { TurnIsolationView } from "../protocol/TurnIsolationView";
  import {
    fetchTurnContext,
    type TurnContextReport,
  } from "../api/turns";

  interface Props {
    turnId: string;
    // Called when the user dismisses the inspector.
    onClose: () => void;
  }

  let { turnId, onClose }: Props = $props();

  // How long a running turn's record is left before it is fetched again.
  const RUNNING_REFRESH_MS = 2000;

  let report = $state<TurnContextReport | null>(null);
  let running = $state(false);
  let isolation = $state<TurnIsolationView | null>(null);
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
    let sawRunning = false;
    const load = () => {
      fetchTurnContext(requestedTurnId)
        .then((loaded) => {
          if (!current) return;
          report = loaded?.report ?? null;
          running = loaded?.running ?? false;
          isolation = loaded?.isolation ?? null;
          loadState = loaded === null ? "absent" : "loaded";
          if (running || sawRunning) refresh = setTimeout(load, RUNNING_REFRESH_MS);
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

  function sentEffort(control: EffortControl): string {
    switch (control.kind) {
      case "level": return control.level;
      case "budget": return `${control.tokens} thinking tokens`;
      case "disabled": return "Disabled";
      case "enabled": return "Switched on";
      case "omitted": return "No effort control sent";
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

  function fillerLabel(filler: StepFiller): string {
    switch (filler.kind) {
      case "builtin":
        return "the kernel's own";
      case "plugin":
        return `plugin ${filler.name}`;
      case "workflow":
        return `workflow ${filler.name}`;
    }
  }
  const durationMs = $derived(
    report
      ? Math.round(
          report.duration.secs * 1000 + report.duration.nanos / 1_000_000,
        )
      : 0,
  );
</script>

<aside class="context-inspector" aria-label="Turn context">
  <header>
    <h2>Context for this turn</h2>
    <button type="button" class="close" onclick={onClose} aria-label="Close">
      ×
    </button>
  </header>

  {#if loadState === "loading"}
    <p class="status">Loading the recorded context report…</p>
  {:else if loadState === "absent"}
    <p class="status">
      No context report was recorded for this turn. Reports exist for turns
      that reached context assembly.
    </p>
  {:else if loadState === "error"}
    <p class="status error">{errorMessage}</p>
  {:else if report}
    <p class="summary">
      Assembled by <strong>{report.assembly_name}</strong> — request total:
      {totalTokens} tokens in {durationMs}&nbsp;ms. The
      {report.elements.length} per-element estimates below are non-additive and
      do not sum to the request total.
    </p>

    {#if model || effort || attempts.length > 0 || report.budget != null || report.budget_remaining != null}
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
          <p>Sent effort: {sentEffort(effort.control)}</p>
          {#if effort.note}<p>{effort.note}</p>{/if}
        {/if}
        {#if report.budget != null}<p>Configured budget: {report.budget} tokens</p>{/if}
        {#if report.budget_remaining != null}<p>Remaining: {report.budget_remaining} tokens</p>{/if}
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
            <section aria-label="Request divergences">
              <h4>Request divergences · round {request.round}</h4>
              <pre>{JSON.stringify(blind(object(request.request).divergences), null, 2)}</pre>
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
              <div>Ended: {attempt.ended_at_ms == null ? "Outstanding" : new Date(attempt.ended_at_ms).toISOString()}</div>
              {#if attempt.usage}<div>Usage: {attempt.usage.input_tokens} in, {attempt.usage.output_tokens} out</div>{/if}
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
        <p>Allowed: {names(toolPermissions.allow)}</p>
        <p>Denied: {names(toolPermissions.deny)}</p>
        <p>Need approval: {names(toolPermissions.require_approval)}</p>
      {/if}
      {#if toolRoot}<p>Workspace root: {toolRoot}</p>{/if}
    </section>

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
      </tbody>
    </table>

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
          {#if turnGraph.hooks.attached.length > 0}
            <li>
              hooks: {turnGraph.hooks.attached
                .map((hook) => `${hook.plugin} at ${hook.point} (${hook.mode})`)
                .join(", ")}
            </li>
          {/if}
          {#if turnGraph.hooks.skipped.length > 0}
            <li>
              hooks skipped (plugin not serving): {turnGraph.hooks.skipped
                .map((hook) => `${hook.plugin} at ${hook.point}`)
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
              ({record.messages_removed} messages removed)
              <!-- Why the pass failed, unless a call below already says it. -->
              {#if record.failure_reason && !record.calls.some((call) => call.failure_reason === record.failure_reason)}
                <div class="error">{record.failure_reason}</div>
              {/if}
              {#if record.calls.length > 0}
                <ol class="calls">
                  {#each record.calls as call}
                    <li>
                      {call.stage} · {call.model} · {call.input_tokens != null && call.output_tokens != null
                        ? `${call.input_tokens} in, ${call.output_tokens} out`
                        : "usage not reported"}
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
        <h3>Declared omissions</h3>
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
</aside>

<style>
  pre {
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    font-size: 0.8rem;
  }

  summary { cursor: pointer; }

  .context-inspector {
    padding: 1rem;
    border-left: var(--border);
    overflow-y: auto;
    font-size: 0.875rem;
  }

  header {
    display: flex;
    justify-content: space-between;
    align-items: center;
  }

  h2 {
    font-size: 1rem;
    margin: 0;
  }

  .close {
    border: none;
    background: none;
    font-size: 1.25rem;
    cursor: pointer;
    line-height: 1;
  }

  .status {
    color: var(--ink-soft);
  }

  .error {
    color: var(--error);
  }

  table.elements {
    width: 100%;
    border-collapse: collapse;
    margin-block: 0.5rem;
  }

  th,
  td {
    text-align: left;
    padding: 0.25rem 0.5rem;
    border-bottom: var(--rule);
  }

  .numeric {
    text-align: right;
    font-variant-numeric: tabular-nums;
  }

  .reason {
    display: block;
    color: var(--ink-soft);
    font-size: 0.8em;
  }

  .preview {
    display: block;
    color: var(--ink-soft);
    font-size: 0.8em;
  }

  h3 {
    font-size: 0.875rem;
    margin-block: 0.75rem 0.25rem;
  }
</style>
