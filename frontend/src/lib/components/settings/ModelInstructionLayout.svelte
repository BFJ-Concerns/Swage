<!--
  How a model is sent its instructions, for a server that passes on only
  some of them. Few models need it, so it is found under the trouble it
  mends, and stands open only where a layout has been chosen.
-->
<script lang="ts">
  import { untrack } from "svelte";
  import Icon from "../Icon.svelte";
  import type { InstructionLayout } from "../../protocol/InstructionLayout";
  import { settingsLabels } from "../../protocol/settings-labels";
  import type { ModelSettings } from "../../types";

  let { model, modelKey }: { model: ModelSettings; modelKey: string } = $props();

  const label = settingsLabels["models.*.capabilities.instruction_layout"];
  const layout = $derived(model.capabilities?.instruction_layout ?? "auto");
  // Read once: going back to Automatic must not close the choice around the
  // person making it.
  let open = $state(untrack(() => layout !== "auto"));

  function setLayout(value: InstructionLayout): void {
    model.capabilities = { ...model.capabilities, instruction_layout: value === "auto" ? undefined : value };
  }
</script>

<details bind:open>
  <summary><Icon name="chevron" size={0.75} /><span>If this model misses some of its instructions</span></summary>
  <div class="choice">
    <label for={`${modelKey}-layout`}>{label}</label>
    <select id={`${modelKey}-layout`} class="input" aria-label={`${label} for ${modelKey}`} aria-describedby={`${modelKey}-layout-help`} value={layout} onchange={(event) => setLayout(event.currentTarget.value as InstructionLayout)}>
      <option value="auto">Automatic</option>
      <option value="single_system">One system message</option>
      <option value="in_user_message">In a user message</option>
    </select>
    <small id={`${modelKey}-layout-help`}>Swage sends a model several system messages, and some servers pass on only the first of them, or none, without saying so. Choose One system message to send them joined into one. If the model still misses them, choose In a user message. Automatic keeps them apart, and joins them only for a server that refuses them.</small>
  </div>
</details>

<style>
  summary {
    display: inline-flex;
    align-items: center;
    gap: var(--space-2);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    cursor: pointer;
    list-style: none;
  }

  summary::-webkit-details-marker {
    display: none;
  }

  summary:hover {
    color: var(--ink);
  }

  summary :global(svg) {
    transition: rotate 0.2s var(--ease-out);
  }

  details[open] summary :global(svg) {
    rotate: 90deg;
  }

  .choice {
    display: grid;
    grid-template-columns: minmax(9rem, 14rem) minmax(0, 16rem);
    gap: var(--space-1) var(--space-4);
    align-items: center;
    margin-top: var(--space-2);
    font-size: var(--font-body-sm);
  }

  small {
    grid-column: 1 / -1;
    max-width: var(--measure);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  @media (max-width: 760px) {
    .choice {
      grid-template-columns: minmax(0, 1fr);
    }
  }
</style>
