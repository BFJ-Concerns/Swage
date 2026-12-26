<!--
  The installation's two model picks: the Default, what a new conversation
  opens on, and Light work, what work marked light runs on. Each is one
  menu of every offered model, grouped by provider, so the choice stays one
  control however many models there are.
-->
<script lang="ts">
  import { settingsLabels } from "../../protocol/settings-labels";
  import { modelLabels, modelNames, nameOrKey } from "../../model-names";
  interface Props {
    models: Record<string, import("../../types").ModelSettings>;
    providerName: (id: string) => string;
    modelIds: string[];
    defaultModel: string;
    // Whether Swage chose the default from what is offered, the owner
    // having chosen none.
    automatic: boolean;
    onselect: (id: string) => void;
    // The Light work model, or "" for none.
    lightModel: string;
    onlightselect: (id: string) => void;
  }

  let { models, providerName, modelIds, defaultModel, automatic, onselect, lightModel, onlightselect }: Props = $props();

  // A choice shows its model's name: the person's own for it, else its
  // listing's with the provider's id for the model beside it, else that id.
  const shown = $derived(modelLabels(modelIds, modelNames(models)));
  function optionLabel(id: string): string {
    const model = models[id];
    if (model.aliases.length > 0) return shown[id];
    const listedName = model.listed?.name;
    return listedName && listedName !== model.model_id ? `${listedName} (${model.model_id})` : model.model_id;
  }
  // What a choice shows when pointed at: its model's key with the provider;
  // where two providers share a name, the provider's id tells their choices
  // apart.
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

  /** The offered models under the provider each belongs to, so a long list reads in parts. */
  const groups = $derived.by(() => {
    const byProvider = new Map<string, string[]>();
    for (const id of modelIds) {
      const providerId = models[id].provider_id;
      byProvider.set(providerId, [...(byProvider.get(providerId) ?? []), id]);
    }
    return [...byProvider.entries()].map(([providerId, ids]) => ({ providerId, name: providerName(providerId), ids }));
  });
</script>

<section class="settings-group" aria-label={settingsLabels["default_model"]}>
  <div class="setting">
    <div class="setting-text">
      <label for="default-model">{settingsLabels["default_model"]}</label>
      <small>What a new session uses unless its agent, or you in the composer, choose another.</small>
    </div>
    <div class="setting-control">
      {#if modelIds.length > 0}
        <select
          id="default-model"
          class="input default-model"
          value={defaultModel}
          onchange={(event) => { if (event.currentTarget.value) onselect(event.currentTarget.value); }}
        >
          {#if !defaultModel || !modelIds.includes(defaultModel)}<option value="" disabled>Choose a model</option>{/if}
          {#each groups as group (group.providerId)}
            <optgroup label={group.name}>
              {#each group.ids as id (id)}
                <option value={id} title={labels[id]}>{optionLabel(id)}</option>
              {/each}
            </optgroup>
          {/each}
        </select>
        {#if automatic && defaultModel}
          <p class="setting-note automatic-default">Swage picked this from the models on offer, and picks again if it stops being offered. Choose a model to make the choice yours.</p>
        {/if}
      {:else}
        <p class="settings-empty">No models yet. Add a provider below and its models appear here.</p>
      {/if}
    </div>
  </div>
  {#if modelIds.length > 0 || lightModel}
    <div class="setting">
      <div class="setting-text">
        <label for="light-model">{settingsLabels["light_model"]}</label>
        <small>What simpler work runs on, such as a workflow's wake check and agents marked for light work. With none chosen, light work runs on the conversation's own model.</small>
      </div>
      <div class="setting-control">
        <select
          id="light-model"
          class="input default-model"
          value={lightModel}
          onchange={(event) => onlightselect(event.currentTarget.value)}
        >
          <option value="">None: use the conversation's model</option>
          {#if lightModel && !modelIds.includes(lightModel)}<option value={lightModel} disabled title={lightModel}>{nameOrKey(lightModel, modelNames(models))} (not offered)</option>{/if}
          {#each groups as group (group.providerId)}
            <optgroup label={group.name}>
              {#each group.ids as id (id)}
                <option value={id} title={labels[id]}>{optionLabel(id)}</option>
              {/each}
            </optgroup>
          {/each}
        </select>
      </div>
    </div>
  {/if}
</section>

<style>
  .default-model {
    max-width: 28rem;
  }
</style>
