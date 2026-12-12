<script lang="ts">
  import type { EffectiveAgentDefinitionResponse } from "../protocol/EffectiveAgentDefinitionResponse";

  interface Props {
    definitions: EffectiveAgentDefinitionResponse[];
    selectedAgentId?: string;
    disabled?: boolean;
  }

  let {
    definitions,
    selectedAgentId = $bindable(""),
    disabled = false,
  }: Props = $props();

  const startingAgent = $derived(definitions.find((definition) => definition.is_default)
    ?? definitions.find((definition) => definition.selectable && definition.is_builtin));
</script>

<label class="agent-picker">
  <span>Agent</span>
  <select bind:value={selectedAgentId} aria-label="Agent" {disabled}>
    <option value="">{startingAgent?.display_name ?? "Assistant"}</option>
    {#each definitions.filter((definition) => definition.id !== startingAgent?.id && definition.selectable) as definition (definition.id)}
      <option value={definition.id}>{definition.display_name}</option>
    {/each}
  </select>
</label>

<style>
  .agent-picker {
    display: inline-flex;
    align-items: center;
    gap: var(--space-1);
    min-width: 0;
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }
</style>
