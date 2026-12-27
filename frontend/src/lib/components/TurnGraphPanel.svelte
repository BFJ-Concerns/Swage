<!--
  The turn graph: the revision that serves, every revision recorded with
  how it ended, what each changed from the one before, and the step list
  of the selected one; an earlier good revision can be made to serve again.
  Above those, who does each step a plugin can take over, which can be
  changed here and is recorded as a new revision; and the steps and hooks installed plugins place themselves, and
  what became of each against the serving revision.
-->
<script lang="ts">
  import "./settings/catalogue.css";
  import { activateTurnGraphRevision, diffTurnGraph, getTurnGraph, proposeTurnGraph } from "../api/turnGraph";
  import { listPlugins } from "../api/plugins";
  import type { DeclaredPlacement } from "../protocol/DeclaredPlacement";
  import type { HookAttachment } from "../protocol/HookAttachment";
  import type { StepFiller } from "../protocol/StepFiller";
  import type { PluginSummary } from "../protocol/PluginSummary";
  import type { TurnGraph } from "../protocol/TurnGraph";
  import type { TurnGraphDiff } from "../protocol/TurnGraphDiff";
  import type { TurnGraphRevision } from "../protocol/TurnGraphRevision";
  import type { TurnSlot } from "../protocol/TurnSlot";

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
  let plugins = $state<PluginSummary[]>([]);
  let filling = $state<TurnSlot | null>(null);
  let filled = $state<string | null>(null);

  // The steps a plugin can do in place of Swage's own.
  const fillable: { slot: TurnSlot; label: string }[] = [
    { slot: "context_program", label: "Assemble the context" },
    { slot: "succession", label: "Summarise earlier messages" },
    { slot: "curator", label: "Tidy memories" },
  ];
  const activeGraph = $derived(revisions.find((revision) => revision.revision === active)?.graph ?? null);
  const fills = $derived(fillable.flatMap(({ slot, label }) => {
    const step = bodyStep(activeGraph, slot);
    if (!step) return [];
    const able = plugins.filter((plugin) => plugin.provides.slots?.includes(slot));
    return able.length > 0 || step.filler.kind !== "builtin" ? [{ slot, label, filler: step.filler, able }] : [];
  }));

  // Where a plugin does not serve everywhere, what the person has to know
  // before handing it a step.
  function standing(plugin: PluginSummary): { note: string; off: boolean } {
    const topics = (count: number) => `${count} ${count === 1 ? "topic" : "topics"}`;
    if (plugin.service.state === "inactive" || plugin.service.state === "failed") return { note: " (not running)", off: true };
    if (!plugin.enabled_for_install) {
      return plugin.enabled_topics.length === 0
        ? { note: " (switched off)", off: true }
        : { note: ` (on in ${topics(plugin.enabled_topics.length)} only)`, off: false };
    }
    return { note: plugin.disabled_topics.length > 0 ? ` (off in ${topics(plugin.disabled_topics.length)})` : "", off: false };
  }

  function bodyStep(graph: TurnGraph | null, slot: TurnSlot) {
    return graph?.steps.find((step) => step.slot === slot && (step.position ?? "body") === "body");
  }

  function fillerValue(filler: StepFiller): string {
    return filler.kind === "builtin" ? "builtin" : `${filler.kind}:${filler.name}`;
  }

  async function fill(slot: TurnSlot, select: HTMLSelectElement) {
    const value = select.value;
    const filler: StepFiller = value === "builtin"
      ? { kind: "builtin" } : { kind: "plugin", name: value.slice("plugin:".length) };
    filling = slot;
    error = null;
    filled = null;
    try {
      // Changed against what serves now, which may be newer than this page.
      const now = await getTurnGraph();
      const graph = now.revisions.find((revision) => revision.revision === now.active)?.graph;
      const step = bodyStep(graph ?? null, slot);
      if (!graph || !step) throw new Error("The turn graph has changed and no longer has this step.");
      const proposed = await proposeTurnGraph({
        graph: { ...graph, steps: graph.steps.map((other) => other.id === step.id ? { ...other, filler } : other) },
      });
      await load();
      selected = proposed.revision;
      if (proposed.activation === "failed") {
        error = `Nothing was changed: ${proposed.failure ?? "the new revision did not validate"}`;
      } else {
        filled = `Saved as revision ${proposed.revision}. It serves from the next turn.`;
      }
    } catch (err: unknown) {
      await load();
      error = err instanceof Error ? err.message : "Could not change this step.";
    } finally {
      filling = null;
      // A choice that was refused gives way to what still serves.
      const serving = bodyStep(activeGraph, slot);
      if (serving) select.value = fillerValue(serving.filler);
    }
  }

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
      error = err instanceof Error ? err.message : "Could not load the turn graph.";
    } finally {
      if (generation === loadGeneration) loading = false;
    }
  }

  $effect(() => {
    void load();
    listPlugins().then((installed) => { plugins = installed; }).catch((err: unknown) => {
      error = err instanceof Error ? err.message : "Could not load the installed plugins.";
    });
  });

  async function activate(revision: number) {
    activating = revision;
    error = null;
    try {
      await activateTurnGraphRevision(revision);
      await load();
    } catch (err: unknown) {
      error = err instanceof Error ? err.message : "Could not activate this revision.";
    } finally {
      activating = null;
    }
  }

  function fillerLabel(filler: StepFiller): string {
    switch (filler.kind) {
      case "builtin":
        return "built in";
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
        return "Already placed by this revision";
      case "declined":
        return "Declined by this revision";
      case "refused":
        return `Refused: ${placement.outcome.reason}`;
    }
  }

  function activationLabel(revision: TurnGraphRevision): string {
    switch (revision.activation) {
      case "active":
        return "Active";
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
    <section class="settings-group" aria-label="Who does each step">
      <div class="settings-group-head"><h2>Who does each step</h2></div>
      {#if fills.length === 0}
        <p class="settings-group-lead">Swage does every step itself. A plugin that can take one over is offered here once it is installed.</p>
      {:else}
        <p class="settings-group-lead">A plugin can do these in place of Swage. A change is saved as a new revision, and an earlier revision can be used again below.</p>
        <ul class="plain">
          {#each fills as { slot, label, filler, able } (slot)}
            <li>
              <label class="fill">
                <span>{label}</span>
                <select
                  class="input"
                  disabled={filling !== null}
                  value={fillerValue(filler)}
                  onchange={(event) => void fill(slot, event.currentTarget)}
                >
                  <option value="builtin">Swage</option>
                  {#if filler.kind !== "builtin" && !(filler.kind === "plugin" && able.some((plugin) => plugin.name === filler.name))}
                    <option value={fillerValue(filler)}>{fillerLabel(filler)}</option>
                  {/if}
                  {#each able as plugin (plugin.name)}
                    {@const { note, off } = standing(plugin)}
                    <option value={`plugin:${plugin.name}`} disabled={off}>plugin {plugin.name}{note}</option>
                  {/each}
                </select>
              </label>
            </li>
          {/each}
        </ul>
        {#if fills.some(({ able }) => able.some((plugin) => standing(plugin).off))}
          <p class="settings-group-lead">A plugin that is switched off can be chosen once it is enabled under <strong>Plugins</strong>.</p>
        {/if}
      {/if}
      {#if filled}<p class="settings-group-lead" role="status">{filled}</p>{/if}
    </section>
    <section class="settings-group" aria-label="Placed by plugins">
      <div class="settings-group-head"><h2>Placed by plugins</h2></div>
      {#if placements.length === 0}
        <p class="settings-group-lead">No plugin adds a step or hook.</p>
      {:else}
        <p class="settings-group-lead">Placed steps and hooks run alongside revision {active} whenever their plugin is enabled.</p>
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
              <span class="catalogue-about">Default turn graph.</span>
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
                {activating === selectedRevision.revision ? "Activating…" : "Use this revision"}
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
                      <li><code>{branch.id}</code> from {branch.from}: {branch.steps.map((step) => `${step.slot} by ${fillerLabel(step.filler)}`).join(", ")} — recorded only, not returned</li>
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

  .fill {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 0.35rem 1rem;
  }

  .fill .input {
    width: auto;
    max-width: 100%;
  }

  code {
    font-family: var(--font-mono);
    font-size: 0.92em;
  }
</style>
