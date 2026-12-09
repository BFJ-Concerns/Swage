<!--
  The turn graph: the revision that serves, every revision recorded with
  how it ended, what each changed from the one before, and the step list
  of the selected one; an earlier good revision can be made to serve again.
  Above them, the steps and hooks installed plugins place themselves, and
  what became of each against the serving revision.
-->
<script lang="ts">
  import { activateTurnGraphRevision, diffTurnGraph, getTurnGraph } from "../api/turnGraph";
  import type { DeclaredPlacement } from "../protocol/DeclaredPlacement";
  import type { HookAttachment } from "../protocol/HookAttachment";
  import type { StepFiller } from "../protocol/StepFiller";
  import type { TurnGraph } from "../protocol/TurnGraph";
  import type { TurnGraphDiff } from "../protocol/TurnGraphDiff";
  import type { TurnGraphRevision } from "../protocol/TurnGraphRevision";

  let active = $state<number | null>(null);
  let revisions = $state<TurnGraphRevision[]>([]);
  let placements = $state<DeclaredPlacement[]>([]);
  let composed = $state<TurnGraph | null>(null);
  let selected = $state<number | null>(null);
  let diffs = $state<Record<number, TurnGraphDiff>>({});
  let loading = $state(false);
  let error = $state<string | null>(null);
  let activating = $state<number | null>(null);
  let loadGeneration = 0;

  const selectedRevision = $derived(revisions.find((revision) => revision.revision === selected) ?? null);
  // The serving revision runs with the plugins' placements composed in.
  const selectedGraph = $derived(
    selectedRevision && selectedRevision.revision === active && composed ? composed : selectedRevision?.graph ?? null,
  );

  async function load() {
    const generation = ++loadGeneration;
    loading = true;
    error = null;
    try {
      const response = await getTurnGraph();
      if (generation !== loadGeneration) return;
      active = response.active;
      revisions = response.revisions;
      placements = response.placements;
      composed = response.composed;
      if (selected === null || !revisions.some((revision) => revision.revision === selected)) {
        selected = response.active;
      }
      const changes: Record<number, TurnGraphDiff> = {};
      for (const revision of response.revisions) {
        if (revision.revision === 0) continue;
        changes[revision.revision] = await diffTurnGraph(revision.revision - 1, revision.revision);
      }
      if (generation !== loadGeneration) return;
      diffs = changes;
    } catch (err: unknown) {
      if (generation !== loadGeneration) return;
      error = err instanceof Error ? err.message : "Failed to load the turn graph.";
    } finally {
      if (generation === loadGeneration) loading = false;
    }
  }

  $effect(() => {
    void load();
  });

  async function activate(revision: number) {
    activating = revision;
    error = null;
    try {
      await activateTurnGraphRevision(revision);
      await load();
    } catch (err: unknown) {
      error = err instanceof Error ? err.message : "Failed to activate the revision.";
    } finally {
      activating = null;
    }
  }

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

  function hookLabel(hook: HookAttachment): string {
    return hook.function ? `${hook.function} (default ${hook.plugin})` : hook.plugin;
  }

  function changeSummary(diff: TurnGraphDiff): string {
    const parts: string[] = [];
    if (diff.steps_added.length) parts.push(`${diff.steps_added.length} step${diff.steps_added.length === 1 ? "" : "s"} added`);
    if (diff.steps_removed.length) parts.push(`${diff.steps_removed.length} removed`);
    for (const refilled of diff.steps_refilled) parts.push(`${refilled.id}: ${fillerLabel(refilled.before)} → ${fillerLabel(refilled.after)}`);
    if (diff.steps_reordered.length) parts.push("reordered");
    for (const hook of diff.hooks_attached) parts.push(`hook ${hookLabel(hook)} at ${hook.point} (${hook.mode})`);
    if (diff.hooks_detached.length) parts.push(`${diff.hooks_detached.length} hook${diff.hooks_detached.length === 1 ? "" : "s"} detached`);
    if (diff.hooks_reordered) parts.push("hooks reordered");
    for (const branch of diff.branches_added) parts.push(`branch ${branch.id} from ${branch.from}`);
    if (diff.branches_removed.length) parts.push(`${diff.branches_removed.length} branch${diff.branches_removed.length === 1 ? "" : "es"} removed`);
    for (const name of diff.placements_declined) parts.push(`declines ${name}'s placements`);
    for (const name of diff.placements_readmitted) parts.push(`takes ${name}'s placements again`);
    return parts.length ? parts.join("; ") : "no change";
  }

  function placementLabel(placement: DeclaredPlacement): string {
    const where = placement.placement;
    return where.kind === "step" ? `step ${where.id} ${where.position} ${where.slot}` : `hook at ${where.point} — ${where.mode}`;
  }

  function outcomeLabel(placement: DeclaredPlacement): string {
    switch (placement.outcome.status) {
      case "placed":
        return "Placed";
      case "taken_by_revision":
        return "The revision places it itself";
      case "declined":
        return "Declined by the revision";
      case "refused":
        return `Refused: ${placement.outcome.reason}`;
    }
  }

  function activationLabel(revision: TurnGraphRevision): string {
    switch (revision.activation) {
      case "active":
        return "Serving";
      case "failed":
        return `Failed: ${revision.failure ?? "did not validate"}`;
      case "superseded":
        return "Superseded";
    }
  }
</script>

<section class="turn-graph" aria-label="Turn graph">
  {#if error}
    <p class="error" role="alert">{error}</p>
  {/if}
  {#if loading && revisions.length === 0}
    <p class="loading">Loading the turn graph…</p>
  {:else}
    <section class="placements" aria-label="Placed by plugins">
      <h2>Placed by plugins</h2>
      {#if placements.length === 0}
        <p class="description">No installed plugin places a step or hook of its own.</p>
      {:else}
        <p class="description">A placed one serves beside revision {active}, in a turn wherever its plugin is enabled; each other says why it does not.</p>
        <ul class="plain">
          {#each placements as placement, index (index)}
            <li>
              <code>{placement.source.plugin}</code> revision {placement.source.revision}: {placementLabel(placement)}
              <span class="meta" class:warn={placement.outcome.status === "refused"}>{outcomeLabel(placement)} · since {placement.since}</span>
            </li>
          {/each}
        </ul>
      {/if}
    </section>
    <div class="catalogue">
      <div class="catalogue-list" role="list" aria-label="Turn graph revisions">
        {#each revisions as revision (revision.revision)}
          <button
            type="button"
            class:selected={revision.revision === selected}
            aria-pressed={revision.revision === selected}
            onclick={() => (selected = revision.revision)}
          >
            <span class="item-name">Revision {revision.revision}</span>
            <span class="meta" class:warn={revision.activation === "failed"}>{activationLabel(revision)}</span>
            {#if revision.revision > 0 && diffs[revision.revision]}
              <span class="description">{changeSummary(diffs[revision.revision])}</span>
            {:else if revision.revision === 0}
              <span class="description">The graph the gateway ships with.</span>
            {/if}
          </button>
        {/each}
      </div>
      {#if selectedRevision}
        <article class="catalogue-detail" aria-label={`Revision ${selectedRevision.revision} details`}>
          <header>
            <div>
              <p class="meta">{activationLabel(selectedRevision)} · {selectedRevision.created_at}</p>
              <h2>Revision {selectedRevision.revision}</h2>
            </div>
            {#if selectedRevision.activation !== "active" && selectedRevision.revision !== active}
              <button
                type="button"
                class="btn"
                disabled={activating !== null}
                onclick={() => void activate(selectedRevision.revision)}
              >
                {activating === selectedRevision.revision ? "Activating…" : "Make it serve"}
              </button>
            {/if}
          </header>
          <dl>
            <div>
              <dt>Steps</dt>
              <dd>
                <ol class="plain">
                  {#each selectedGraph?.steps ?? [] as step, index (index)}
                    <li><code>{step.id}</code> — {step.position && step.position !== "body" ? `${step.position} ` : ""}{step.slot}: {fillerLabel(step.filler)}{step.placed_by ? ` · placed by plugin ${step.placed_by.plugin}` : ""}</li>
                  {/each}
                </ol>
              </dd>
            </div>
            <div>
              <dt>Hooks</dt>
              <dd>
                {#if (selectedGraph?.hooks ?? []).length === 0}
                  None
                {:else}
                  <ul class="plain">
                    {#each selectedGraph?.hooks ?? [] as hook, index (index)}
                      <li><code>{hookLabel(hook)}</code> at {hook.point} — {hook.mode}{hook.placed_by ? ` · placed by plugin ${hook.placed_by.plugin}` : ""}</li>
                    {/each}
                  </ul>
                {/if}
              </dd>
            </div>
            {#if (selectedRevision.graph.declined_placements ?? []).length > 0}
              <div>
                <dt>Declines placements from</dt>
                <dd>{(selectedRevision.graph.declined_placements ?? []).join(", ")}</dd>
              </div>
            {/if}
            <div>
              <dt>Branches</dt>
              <dd>
                {#if (selectedRevision.graph.branches ?? []).length === 0}
                  None
                {:else}
                  <ul class="plain">
                    {#each selectedRevision.graph.branches ?? [] as branch, index (index)}
                      <li><code>{branch.id}</code> from {branch.from}: {branch.steps.map((step) => `${step.slot} by ${fillerLabel(step.filler)}`).join(", ")} — a shadow, recorded and never served</li>
                    {/each}
                  </ul>
                {/if}
              </dd>
            </div>
          </dl>
        </article>
      {/if}
    </div>
  {/if}
</section>

<style>
  .turn-graph { display: flex; flex-direction: column; gap: 18px; }
  .meta { font-family: var(--font-mono); font-size: 10px; letter-spacing: .12em; text-transform: uppercase; }
  .meta.warn { color: var(--accent); }
  .btn { font-family: var(--font-mono); font-size: 11px; letter-spacing: .12em; text-transform: uppercase; padding: 9px 14px; border: 2px solid var(--ink); background: var(--ink); color: var(--paper); cursor: pointer; }
  .btn:disabled { opacity: .5; cursor: default; }
  .catalogue { display: grid; grid-template-columns: minmax(14rem, 1fr) minmax(20rem, 2fr); gap: 18px; align-items: start; }
  .catalogue-list { display: flex; flex-direction: column; border: 2px solid var(--ink); }
  .catalogue-list button { display: flex; flex-direction: column; align-items: flex-start; gap: 4px; padding: 14px; border: 0; border-bottom: 1px solid var(--ink); background: var(--paper); color: var(--ink); text-align: left; cursor: pointer; }
  .catalogue-list button:last-child { border-bottom: 0; }
  .catalogue-list button.selected { background: var(--ink); color: var(--paper); }
  .item-name { font-family: var(--font-display); font-size: 18px; letter-spacing: .04em; text-transform: uppercase; }
  .description { font-size: 12px; opacity: .75; }
  .catalogue-detail { min-width: 0; border: 2px solid var(--ink); padding: 18px; }
  .catalogue-detail header { display: flex; justify-content: space-between; gap: 16px; align-items: start; border-bottom: 1px solid var(--ink); padding-bottom: 12px; }
  .catalogue-detail h2 { margin: 4px 0 0; font-family: var(--font-display); font-weight: 400; text-transform: uppercase; }
  dl { margin: 0; }
  dl div { display: grid; grid-template-columns: minmax(8rem, 1fr) minmax(0, 2fr); gap: 12px; padding: 12px 0; border-bottom: 1px solid color-mix(in srgb, var(--ink) 25%, transparent); }
  dl div:last-child { border-bottom: 0; padding-bottom: 0; }
  dt { font-family: var(--font-mono); font-size: 10px; letter-spacing: .12em; text-transform: uppercase; }
  dd, code { margin: 0; overflow-wrap: anywhere; }
  .plain { margin: 0; padding: 0; list-style: none; display: flex; flex-direction: column; gap: 6px; }
  .placements { border: 2px solid var(--ink); padding: 18px; display: flex; flex-direction: column; gap: 10px; }
  .placements h2 { margin: 0; font-family: var(--font-display); font-weight: 400; text-transform: uppercase; }
  .placements p { margin: 0; }
  .placements li { display: flex; flex-direction: column; gap: 2px; }
  .loading, .error { margin: 0; padding: 16px; border: 2px solid var(--ink); }
  .error { background: var(--ink); color: var(--paper); border-color: var(--accent); }
  @media (max-width: 760px) { .catalogue { grid-template-columns: 1fr; } }
</style>
