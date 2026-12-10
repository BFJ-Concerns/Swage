<script lang="ts">
  import { settingsLabels } from "../../protocol/settings-labels";
  interface Props {
    models: Record<string, import("../../types").ModelSettings>;
    providerName: (id: string) => string;
    modelIds: string[];
    defaultModel: string;
    // Whether Swage chose the default from what is offered, the owner
    // having chosen none.
    automatic: boolean;
    onselect: (id: string) => void;
  }

  let { models, providerName, modelIds, defaultModel, automatic, onselect }: Props = $props();
  // A choice names its model and provider; where two providers share a
  // name, the provider's id tells their choices apart.
  const labels = $derived.by(() => {
    const named = new Map<string, Set<string>>();
    for (const id of modelIds) {
      const providerId = models[id].provider_id;
      const name = providerName(providerId);
      named.set(name, (named.get(name) ?? new Set()).add(providerId));
    }
    return Object.fromEntries(modelIds.map((id) => {
      const providerId = models[id].provider_id;
      const name = providerName(providerId);
      const provider = (named.get(name)?.size ?? 0) > 1 ? `${name} (${providerId})` : name;
      return [id, `${models[id].model_id} · ${provider}`];
    }));
  });
</script>

<div class="field">
  <div class="key">
    {settingsLabels["default_model"]}
    <small>The model selects the provider. There is no separate provider default.</small>
    {#if automatic && defaultModel}<small class="automatic-default">Chosen by Swage from the models offered, and chosen again if that model stops being offered. Pick a model to make it your choice.</small>{/if}
  </div>
  <div class="val">
    {#each modelIds as id (id)}
      <button type="button" class="opt opt-with-x" class:active={defaultModel === id} onclick={() => onselect(id)}>
        {labels[id]}
      </button>
    {:else}
      <p class="empty">No models configured. Add a provider, then add a model under it.</p>
    {/each}
  </div>
</div>

<style>
  .opt { font-family: var(--font-mono); text-transform: none; }
</style>
