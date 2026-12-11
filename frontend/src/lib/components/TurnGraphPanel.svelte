<!--
  The turn graph: the revision that serves, every revision recorded with
  how it ended, what each changed from the one before, and the step list
  of the selected one; an earlier good revision can be made to serve again.
  Above them, the steps and hooks installed plugins place themselves, and
  what became of each against the serving revision.
-->
<script lang="ts">
  import "./settings/catalogue.css";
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
    <p class="notice error" role="alert"><span>{error}</span></p>
  {/if}
  {#if loading && revisions.length === 0}
    <p class="catalogue-state" role="status">Loading the turn graph…</p>
  {:else}
    <section class="settings-group" aria-label="Placed by plugins">
      <div class="settings-group-head"><h2>Placed by plugins</h2></div>
      {#if placements.length === 0}
        <p class="settings-group-lead">No installed plugin places a step or hook of its own.</p>
      {:else}
        <p class="settings-group-lead">A step or hook that is placed serves beside revision {active}, in a turn wherever its plugin is enabled. Each other one says why it does not.</p>
        <ul class="plain">
          {#each placements as placement, index (index)}
            <li>
              <code>{placement.source.plugin}</code> revision {placement.source.revision}: {placementLabel(placement)}
              <span class="catalogue-meta" class:warn={placement.outcome.status === "refused"}>{outcomeLabel(placement)} · since {placement.since}</span>
            </li>
          {/each}
        </ul>
      {/if}
    </section>
    <section class="settings-group" aria-label="Revisions">
    <div class="settings-group-head"><h2>Revisions</h2></div>
    <div class="catalogue">
      <div class="catalogue-list" role="list" aria-label="Turn graph revisions">
        {#each revisions as revision (revision.revision)}
          <button
            type="button"
            aria-pressed={revision.revision === selected}
            onclick={() => (selected = revision.revision)}
          >
            <span class="catalogue-name">Revision {revision.revision}</span>
            <span class="catalogue-meta" class:warn={revision.activation === "failed"}>{activationLabel(revision)}</span>
            {#if revision.revision > 0 && diffs[revision.revision]}
              <span class="catalogue-about">{changeSummary(diffs[revision.revision])}</span>
            {:else if revision.revision === 0}
              <span class="catalogue-about">The graph the gateway ships with.</span>
            {/if}
          </button>
        {/each}
      </div>
      {#if selectedRevision}
        <article class="catalogue-detail" aria-label={`Revision ${selectedRevision.revision} details`}>
          <header>
            <div>
              <h3>Revision {selectedRevision.revision}</h3>
              <p>{activationLabel(selectedRevision)} · {selectedRevision.created_at}</p>
            </div>
            {#if selectedRevision.activation !== "active" && selectedRevision.revision !== active}
              <button
                type="button"
                class="btn small"
                disabled={activating !== null}
                onclick={() => void activate(selectedRevision.revision)}
              >
                {activating === selectedRevision.revision ? "Activating…" : "Make it serve"}
              </button>
            {/if}
          </header>
          <dl class="facts">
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
    </section>
  {/if}
</section>

<style>
  .warn {
    color: var(--warning);
  }

  .plain {
    display: grid;
    gap: 0.35rem;
    list-style: none;
  }

  .plain li > .catalogue-meta {
    display: block;
  }

  code {
    font-family: var(--font-mono);
    font-size: 0.92em;
  }
</style>
