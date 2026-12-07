<script lang="ts">
  import { settingsLabels } from "../../protocol/settings-labels";
  import type { ReasoningReplay } from "../../protocol/ReasoningReplay";
  import type { Effort } from "../../protocol/Effort";
  import type { DiscoveredModel, ModelSettings, SettingsResponse } from "../../types";

  interface Props {
    providerId: string;
    providerName: string;
    models: [string, ModelSettings][];
    modelEffortLevels: SettingsResponse["model_effort_levels"];
    defaultModel: string;
    codexUsable: boolean;
    supportsReasoningReplay: boolean;
    selected: boolean;
    query: string;
    discoveredModels: DiscoveredModel[];
    addedModelIds: Set<string>;
    isPersisting: boolean;
    manualModelId: string;
    onmanualadd: (providerId: string, modelId: string) => string | null;
    onremove: (id: string) => void;
    ondefault: (id: string) => void;
    onselect: (id: string) => void;
    onquery: (id: string, query: string) => void;
    onrefresh: (id: string) => void;
    ondiscoveradd: (model: DiscoveredModel) => void;
  }

  let { providerId, providerName, models, modelEffortLevels, defaultModel, codexUsable, supportsReasoningReplay, selected, query, discoveredModels, addedModelIds, isPersisting, manualModelId = $bindable(), onmanualadd, onremove, ondefault, onselect, onquery, onrefresh, ondiscoveradd }: Props = $props();

  const effortLabel = settingsLabels["models.*.default_effort"];
  const effortLabels: Record<Effort, string> = {
    off: "Off", minimal: "Minimal", low: "Low", medium: "Medium",
    high: "High", xhigh: "Extra high", max: "Maximum",
  };
  const reasoningReplayLabel = settingsLabels["models.*.capabilities.reasoning_replay"];

  /** Set how far a model's earlier reasoning is sent back; "" leaves its provider's default. */
  function setReasoningReplay(model: ModelSettings, value: string): void {
    const replay = value === "" ? undefined : (value as ReasoningReplay);
    model.capabilities = { ...model.capabilities, reasoning_replay: replay };
  }

  function addManual(): void {
    const error = onmanualadd(providerId, manualModelId);
    if (!error) manualModelId = "";
  }
</script>

<div class="field">
  <div class="key">Models<small>Configured model IDs for this provider. The active default is marked.</small></div>
  <div class="val val-stack">
    {#if !codexUsable}<p class="sign-in-guidance warning">These models cannot be used until the ChatGPT account is signed in.</p>{/if}
    {#each models as [modelKey, model] (modelKey)}
      {@const efforts = modelEffortLevels[modelKey] ?? []}
      <div class="model-row provider-model-row">
        <div class="model-main"><span class="model-id">{model.model_id}</span><span class="model-sub">{modelKey}</span></div>
        <div class="model-facts">
          <span>{model.context_window ? `${model.context_window.toLocaleString()} ctx` : "context unknown"}</span>
          <span>{model.generation_preset ?? "provider generation defaults"}</span>
          {#if efforts.length || model.default_effort}
            <label class="model-effort">
              <span aria-hidden="true">{effortLabel}</span>
              <select aria-label={`${effortLabel} for ${modelKey}`} bind:value={model.default_effort}>
                <option value={undefined}>No effort</option>
                {#if model.default_effort && !efforts.includes(model.default_effort)}
                  <option value={model.default_effort} disabled>{effortLabels[model.default_effort]} (unavailable)</option>
                {/if}
                {#each efforts as effort (effort)}
                  <option value={effort}>{effortLabels[effort]}</option>
                {/each}
              </select>
            </label>
          {/if}
          {#if supportsReasoningReplay}
            <label class="model-effort" title="Whether the model's earlier reasoning is sent back to it on later requests. The provider default sends it back on every request wherever Swage knows the form the provider takes it in, which excludes Codex and a plugin's adapter."><span aria-hidden="true">{reasoningReplayLabel}</span><select aria-label={`${reasoningReplayLabel} for ${modelKey}`} value={model.capabilities?.reasoning_replay ?? ""} onchange={(event) => setReasoningReplay(model, event.currentTarget.value)}><option value="">Provider default</option><option value="every_request">Sent back</option><option value="tool_rounds">Within a turn only</option><option value="off">Not sent back</option></select></label>
          {/if}
          {#if defaultModel === modelKey}<span class="fact-strong">Default</span>{/if}
        </div>
        <div class="opt-row row-actions">
          <button type="button" class="opt" class:active={defaultModel === modelKey} disabled={!codexUsable || defaultModel === modelKey} onclick={() => ondefault(modelKey)}>{defaultModel === modelKey ? "Default" : "Use"}</button>
          <button type="button" class="opt opt-warn" onclick={() => onremove(modelKey)}>Remove</button>
        </div>
      </div>
    {:else}<p class="empty">No models configured for this provider.</p>{/each}
    <div class="search-row">
      <input type="text" class="text search" bind:value={manualModelId} placeholder="model-id" aria-label={`Add model by id for ${providerName}`} autocomplete="off" disabled={!codexUsable} />
      <button type="button" class="opt opt-pick" disabled={!codexUsable} onclick={addManual}><span class="pick-mark" aria-hidden="true">+</span><span>Add model</span></button>
    </div>
  </div>
</div>

<div class="field">
  <div class="key">Discover<small>Fetch known models for this provider, then add the ones Swage should use.</small></div>
  <div class="val val-stack">
    <div class="search-row">
      <input type="text" class="text search" value={selected ? query : ""} onfocus={() => onselect(providerId)} oninput={(event) => onquery(providerId, event.currentTarget.value)} placeholder="Search models" autocomplete="off" disabled={!codexUsable} />
      <button type="button" class="opt" disabled={isPersisting || !codexUsable} onclick={() => onrefresh(providerId)}>Refresh</button>
    </div>
    {#if selected}
      <div class="opt-grid">
        {#each discoveredModels as model (model.id)}
          {@const added = addedModelIds.has(model.id)}
          <button type="button" class="opt" class:active={added} disabled={added || !codexUsable} onclick={() => ondiscoveradd(model)} title={added ? "Already added" : `Add ${model.name}`}><span class="opt-label">{model.name}</span><span class="opt-tag">{added ? "Added" : "Add"}</span></button>
        {:else}<p class="empty">No discovered models to show.</p>{/each}
      </div>
    {/if}
  </div>
</div>

<style>
  .opt { font-family: var(--font-mono); text-transform: none; }
  .opt:disabled { cursor: default; opacity: 0.85; }
  .opt-warn { border-color: var(--accent); color: var(--accent); }
  .opt-warn:hover:not(:disabled) { background: var(--accent); color: var(--paper); }
  .opt-pick:hover:not(:disabled):not(.active) .pick-mark { color: inherit; }
  .opt-tag { font-family: var(--font-mono); font-weight: 500; font-size: 9px; letter-spacing: 0.12em; padding: 2px 6px; border: 1px solid currentColor; }
  .opt.active .opt-tag { border-color: var(--paper); }
  .opt-grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(220px, 1fr)); gap: 8px; max-height: 280px; overflow: auto; padding-right: 4px; }
  .opt-grid .opt { justify-content: space-between; }
  .model-row:last-child { border-bottom: none; }
  .provider-model-row { grid-template-columns: minmax(180px, 1fr) minmax(180px, 1fr) auto; align-items: start; }
  .model-main { display: flex; flex-direction: column; gap: 3px; min-width: 0; }
  .model-sub, .model-facts { font-family: var(--font-mono); font-size: 10px; line-height: 1.4; color: var(--ink-soft); }
  .model-facts { display: flex; gap: 8px; flex-wrap: wrap; }
  .model-facts span { padding: 2px 6px; border: 1px solid var(--rule-soft); }
  .model-effort { display: inline-flex; align-items: center; gap: 6px; color: var(--ink); }
  .model-facts .model-effort span { padding: 0; border: 0; }
  .model-facts .fact-strong { border-color: var(--accent); color: var(--accent); }
  .row-actions { justify-content: flex-end; }
</style>
