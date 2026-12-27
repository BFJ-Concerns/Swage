<script lang="ts">
  import { getContext } from "svelte";
  import { ROW_EDITS, type RowEdits } from "./row-edits";
  import type { Effort } from "../../protocol/Effort";
  import type { EffortCapability } from "../../protocol/EffortCapability";
  import type { ProviderProtocol } from "../../protocol/ProviderProtocol";
  import type { ModelSettings } from "../../types";

  let { model, modelKey, protocol, labels }: {
    model: ModelSettings;
    modelKey: string;
    protocol: ProviderProtocol;
    labels: Record<Effort, string>;
  } = $props();

  const installed = $derived(["codex", "antigravity", "claude-subscription"].includes(protocol));
  const canSwitch = $derived(protocol === "plugin" || protocol === "openrouter" ||
    (protocol === "openai" && model.answers?.api?.answer !== "responses" &&
      !!(model.capabilities?.effort_parameters ?? model.listed?.effort_parameters)?.switch));
  const automatic = $derived(model.found?.effort?.answer ?? model.listed?.effort);
  const own = $derived(model.capabilities?.effort);
  const named = $derived((Object.keys(labels) as Effort[]).filter(level => level !== "off"));
  // A range needs both ends and named levels need at least one choice.
  const { efforts } = getContext<RowEdits>(ROW_EDITS);
  const editing = $derived(efforts[modelKey]);

  function edit() {
    const control = own ?? automatic;
    efforts[modelKey] = {
      kind: control?.control ?? "none",
      levels: control?.control === "levels" ? [...control.levels] : [],
      canDisable: control?.control === "off_only" || control?.control === "switch" || !!(control && "can_disable" in control && control.can_disable),
      minimum: control?.control === "budget" ? control.min_tokens : undefined,
      maximum: control?.control === "budget" ? control.max_tokens : undefined,
    };
  }

  function tokens(value: number | undefined): value is number {
    return value !== undefined && Number.isInteger(value) && value >= 0 && value <= 4294967295;
  }

  const draft = $derived.by((): EffortCapability | undefined => {
    if (!editing) return undefined;
    const { kind, levels, canDisable, minimum, maximum } = editing;
    if (kind === "levels") return levels.length ? { control: kind, levels: [...levels], can_disable: !installed && canDisable } : undefined;
    if (kind === "budget") return tokens(minimum) && tokens(maximum) && minimum <= maximum
      ? { control: kind, min_tokens: minimum, max_tokens: maximum, can_disable: canDisable } : undefined;
    return { control: kind };
  });

  function clearsDefault(control?: EffortCapability["control"]) {
    return model.default_effort && (control === "none" || (control === "off_only" && model.default_effort !== "off"));
  }

  function apply(effort: EffortCapability | undefined) {
    model.capabilities = { ...model.capabilities, effort };
    if (clearsDefault(effort?.control)) model.default_effort = undefined;
    delete efforts[modelKey];
  }
</script>

<div class="effort-control">
  {#if editing}
    <label>Reasoning control
      <select class="input" bind:value={editing.kind} aria-label={`Reasoning control for ${modelKey}`}>
        <option value="none">No effort setting</option>
        {#if protocol !== "google"}<option value="levels">Named levels</option>{/if}
        {#if protocol === "google" || protocol === "plugin"}<option value="budget">Token budget</option>{/if}
        {#if !installed}<option value="off_only">Off only</option>{/if}
        {#if canSwitch}<option value="switch">On or off</option>{/if}
      </select>
    </label>
    {#if editing.kind === "levels"}
      <fieldset>
        <legend>Supported levels (choose at least one)</legend>
        {#each named as level (level)}
          <label><input type="checkbox" bind:group={editing.levels} value={level} /> {labels[level]}</label>
        {/each}
      </fieldset>
    {:else if editing.kind === "budget"}
      <label>Minimum tokens <input class="input" type="number" min="0" bind:value={editing.minimum} /></label>
      <label>Maximum tokens <input class="input" type="number" min="0" bind:value={editing.maximum} /></label>
      {#if !draft}
        <small>Enter a whole number for each limit. The maximum must be at least the minimum.</small>
      {:else if protocol === "google" && editing.minimum === 0}
        <small>Google uses zero tokens to switch reasoning off. Swage uses only positive budgets for reasoning levels.</small>
      {/if}
    {:else if clearsDefault(editing.kind)}
      <small>Applying this clears the saved default effort.</small>
    {/if}
    {#if !installed && (editing.kind === "levels" || editing.kind === "budget")}
      <label><input type="checkbox" bind:checked={editing.canDisable} /> Reasoning can be switched off</label>
    {/if}
    <button type="button" class="btn small" disabled={!draft} onclick={() => apply(draft)}>Apply effort control</button>
    <button type="button" class="btn small quiet" onclick={() => delete efforts[modelKey]}>Cancel</button>
  {:else}
    <button type="button" class="btn small" onclick={edit}>Change supported effort</button>
    {#if own}<button type="button" class="btn small quiet" onclick={() => apply(undefined)}>Use detected effort control</button>{/if}
  {/if}
</div>

<style>
  .effort-control, fieldset {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-2) var(--space-3);
    font-size: var(--font-body-sm);
  }
  fieldset {
    flex-basis: 100%;
    border: var(--border);
  }
</style>
