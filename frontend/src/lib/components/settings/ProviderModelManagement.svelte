<script lang="ts">
  import { settingsLabels } from "../../protocol/settings-labels";
  import type { ReasoningReplay } from "../../protocol/ReasoningReplay";
  import type { Effort } from "../../protocol/Effort";
  import type { ProtocolDefault } from "../../protocol/ProtocolDefault";
  import type { ModelSettings, SettingsResponse } from "../../types";

  interface Props {
    providerId: string;
    providerName: string;
    models: [string, ModelSettings][];
    modelEffortChoices: SettingsResponse["model_effort_choices"];
    defaultModel: string;
    automaticDefault: boolean;
    codexUsable: boolean;
    /** Whether the gateway also reads the listing as it starts and every hour, as it does for every provider but Codex. */
    listingReadOnItsOwn: boolean;
    supportsReasoningReplay: boolean;
    /** The protocol's answers for a row that sets neither; null until the gateway has answered. */
    acceptsSuppliedReasoning: ProtocolDefault | null;
    dropsEarlierReasoning: ProtocolDefault | null;
    /** Whether the provider's adapter can carry images at all; a row is offered the choice only where it can. */
    carriesImages: boolean;
    readsImages: ProtocolDefault | null;
    supportsTools: ProtocolDefault | null;
    selected: boolean;
    query: string;
    /** How many models the provider's listing named when last read; null until it has been read here. */
    listedCount: number | null;
    isPersisting: boolean;
    manualModelId: string;
    onmanualadd: (providerId: string, modelId: string) => string | null;
    onremove: (id: string) => void;
    ondefault: (id: string) => void;
    onselect: (id: string) => void;
    onquery: (id: string, query: string) => void;
    onrefresh: (id: string) => void;
  }

  let { providerId, providerName, models, modelEffortChoices, defaultModel, automaticDefault, codexUsable, listingReadOnItsOwn, supportsReasoningReplay, acceptsSuppliedReasoning, dropsEarlierReasoning, carriesImages, readsImages, supportsTools, selected, query, listedCount, isPersisting, manualModelId = $bindable(), onmanualadd, onremove, ondefault, onselect, onquery, onrefresh }: Props = $props();

  /** The provider's rows a search names by model id, listed name or catalogue key. */
  const shownModels = $derived.by(() => {
    const needle = (selected ? query : "").trim().toLowerCase();
    if (!needle) return models;
    return models.filter(([key, model]) => [key, model.model_id, model.listed?.name ?? ""]
      .some((text) => text.toLowerCase().includes(needle)));
  });

  const effortLabel = settingsLabels["models.*.default_effort"];
  const effortLabels: Record<Effort, string> = {
    off: "Off", minimal: "Minimal", low: "Low", medium: "Medium",
    high: "High", xhigh: "Extra high", max: "Maximum",
  };
  const reasoningReplayLabel = settingsLabels["models.*.capabilities.reasoning_replay"];

  const replayWords: Record<ReasoningReplay, string> = {
    every_request: "Sent back", tool_rounds: "Within a turn only", off: "Not sent back",
  };

  /** Set how far a model's earlier reasoning is sent back; "" leaves what its listing or provider gives. */
  function setReasoningReplay(model: ModelSettings, value: string): void {
    const replay = value === "" ? undefined : (value as ReasoningReplay);
    model.capabilities = { ...model.capabilities, reasoning_replay: replay };
  }

  const suppliedReasoningLabel = settingsLabels["models.*.capabilities.accepts_supplied_reasoning"];
  const earlierReasoningLabel = settingsLabels["models.*.capabilities.drops_earlier_reasoning"];
  const readsImagesLabel = settingsLabels["models.*.capabilities.reads_images"];
  const supportsToolsLabel = settingsLabels["models.*.capabilities.supports_tools"];
  type ModelAnswer = "accepts_supplied_reasoning" | "drops_earlier_reasoning" | "reads_images" | "supports_tools";
  const answerWords: Record<ModelAnswer, { yes: string; no: string }> = {
    accepts_supplied_reasoning: { yes: "Accepted", no: "Not accepted" },
    drops_earlier_reasoning: { yes: "Dropped", no: "Kept" },
    reads_images: { yes: "Reads images", no: "Text only" },
    supports_tools: { yes: "Takes tools", no: "No tools" },
  };

  /** The option that leaves a row to what its provider's listing declares, else its protocol, naming the answer it then takes. */
  function inheritedLabel(field: ModelAnswer, listed: boolean | null | undefined, answer: ProtocolDefault | null): string {
    if (listed != null) return `From listing (${listed ? answerWords[field].yes : answerWords[field].no})`;
    if (!answer) return "Protocol default";
    return `Protocol default (${answer.answer ? answerWords[field].yes : answerWords[field].no})`;
  }

  /** Set one of a model's answers; "" leaves what its listing or protocol gives. */
  function setModelAnswer(model: ModelSettings, field: ModelAnswer, value: string): void {
    model.capabilities = { ...model.capabilities, [field]: value === "" ? undefined : value === "true" };
  }

  function answerValue(setting: boolean | null | undefined): string {
    return setting === true ? "true" : setting === false ? "false" : "";
  }

  function addManual(): void {
    const error = onmanualadd(providerId, manualModelId);
    if (!error) manualModelId = "";
  }
</script>

<div class="field">
  <div class="key">Models<small>Every model the provider's listing names is offered without being added. Switch one off to stop offering it; what is set on it is kept. The active default is marked.</small></div>
  <div class="val val-stack">
    {#if !codexUsable}<p class="sign-in-guidance warning">These models cannot be used until the ChatGPT account is signed in.</p>{/if}
    <div class="search-row">
      <input type="text" class="text search" value={selected ? query : ""} onfocus={() => onselect(providerId)} oninput={(event) => onquery(providerId, event.currentTarget.value)} placeholder="Search models" aria-label={`Search ${providerName}'s models`} autocomplete="off" />
      <button type="button" class="opt" disabled={isPersisting || !codexUsable} onclick={() => onrefresh(providerId)} title={listingReadOnItsOwn ? "Read the provider's model listing again now. It is also read as the gateway starts and every hour." : "Read the provider's model listing again now. This provider's listing is read only from here."}>Read listing</button>
    </div>
    {#if selected && listedCount !== null}<p class="listing-note" role="status">The provider's listing names {listedCount} {listedCount === 1 ? "model" : "models"}.</p>{/if}
    {#each shownModels as [modelKey, model] (modelKey)}
      {@const choices = modelEffortChoices[modelKey] ?? { levels: [] }}
      {@const efforts = choices.levels}
      {@const switchOn = choices.switch_on ? (model.default_effort && model.default_effort !== "off" ? model.default_effort : choices.switch_on) : null}
      {@const listedContext = model.context_window ? null : model.listed?.context_window}
      {@const offered = model.offered !== false}
      <div class="model-row provider-model-row" class:withheld={!offered}>
        <div class="model-main"><span class="model-id">{model.model_id}</span><span class="model-sub">{model.listed?.name && model.listed.name !== model.model_id ? `${model.listed.name} · ${modelKey}` : modelKey}</span></div>
        <div class="model-facts">
          <span>{model.context_window ? `${model.context_window.toLocaleString()} ctx` : listedContext ? `${listedContext.toLocaleString()} ctx (listed)` : "context unknown"}</span>
          {#if model.missing_from_listing}<span class="fact-strong" title="The provider's model listing, when last read, did not name this model. It keeps anything the listing declared of it before until it is removed.">Not in the provider's listing</span>{/if}
          {#if model.from_listing}<span title="Offered because the provider's listing names it. Setting anything on it, or choosing it as the default, keeps it here if the listing later drops it.">From the listing</span>{/if}
          <span>{model.generation_preset ?? "provider generation defaults"}</span>
          {#if efforts.length || model.default_effort}
            <label class="model-effort">
              <span aria-hidden="true">{effortLabel}</span>
              <select aria-label={`${effortLabel} for ${modelKey}`} bind:value={model.default_effort}>
                <option value={undefined}>{choices.listed_default ? `From listing (${choices.switch_on ? (choices.listed_default === "off" ? "Off" : "On") : effortLabels[choices.listed_default]})` : "No effort"}</option>
                {#if model.default_effort && !switchOn && !efforts.includes(model.default_effort)}
                  <option value={model.default_effort} disabled>{effortLabels[model.default_effort]} (unavailable)</option>
                {/if}
                {#each efforts as effort (effort)}
                  <option value={effort}>{effortLabels[effort]}</option>
                {/each}
                <!-- A switch takes no level: any level but off switches it on, so a saved level is kept as on. -->
                {#if switchOn}<option value={switchOn}>On</option>{/if}
              </select>
            </label>
          {/if}
          {#if supportsReasoningReplay}
            <label class="model-effort" title="Whether the model's earlier reasoning is sent back to it on later requests. The provider default sends it back on every request wherever Swage knows the form the provider takes it in, which excludes Codex and a plugin's adapter."><span aria-hidden="true">{reasoningReplayLabel}</span><select aria-label={`${reasoningReplayLabel} for ${modelKey}`} value={model.capabilities?.reasoning_replay ?? ""} onchange={(event) => setReasoningReplay(model, event.currentTarget.value)}><option value="">{model.listed?.reasoning_replay ? `From listing (${replayWords[model.listed.reasoning_replay]})` : "Provider default"}</option><option value="every_request">Sent back</option><option value="tool_rounds">Within a turn only</option><option value="off">Not sent back</option></select></label>
          {/if}
          <label class="model-effort" title={`Whether the model takes reasoning a plugin's step supplies on a reply, sent in its provider's own form.${acceptsSuppliedReasoning ? ` Protocol default: ${acceptsSuppliedReasoning.grounds}.` : ""}`}><span aria-hidden="true">{suppliedReasoningLabel}</span><select aria-label={`${suppliedReasoningLabel} for ${modelKey}`} value={answerValue(model.capabilities?.accepts_supplied_reasoning)} onchange={(event) => setModelAnswer(model, "accepts_supplied_reasoning", event.currentTarget.value)}><option value="">{inheritedLabel("accepts_supplied_reasoning", model.listed?.reasons === false ? false : null, acceptsSuppliedReasoning)}</option><option value="true">{answerWords.accepts_supplied_reasoning.yes}</option><option value="false">{answerWords.accepts_supplied_reasoning.no}</option></select></label>
          <label class="model-effort" title={`Whether the provider drops reasoning from replies before the latest user message, so the model no longer sees it.${dropsEarlierReasoning ? ` Protocol default: ${dropsEarlierReasoning.grounds}.` : ""}`}><span aria-hidden="true">{earlierReasoningLabel}</span><select aria-label={`${earlierReasoningLabel} for ${modelKey}`} value={answerValue(model.capabilities?.drops_earlier_reasoning)} onchange={(event) => setModelAnswer(model, "drops_earlier_reasoning", event.currentTarget.value)}><option value="">{inheritedLabel("drops_earlier_reasoning", null, dropsEarlierReasoning)}</option><option value="true">{answerWords.drops_earlier_reasoning.yes}</option><option value="false">{answerWords.drops_earlier_reasoning.no}</option></select></label>
          {#if carriesImages}
            <label class="model-effort" title={`Whether the model reads images: those a person attaches, and those a tool returns with its result. A model that reads none refuses an attached image before the turn starts, and is given a tool result's images as the text naming where each is saved.${readsImages ? ` Protocol default: ${readsImages.grounds}.` : ""}`}><span aria-hidden="true">{readsImagesLabel}</span><select aria-label={`${readsImagesLabel} for ${modelKey}`} value={answerValue(model.capabilities?.reads_images)} onchange={(event) => setModelAnswer(model, "reads_images", event.currentTarget.value)}><option value="">{inheritedLabel("reads_images", model.listed?.reads_images, readsImages)}</option><option value="true">{answerWords.reads_images.yes}</option><option value="false">{answerWords.reads_images.no}</option></select></label>
          {/if}
          <label class="model-effort" title={`Whether the model takes tools. A model that takes none is offered no tools, and its turns run without them.${supportsTools ? ` Protocol default: ${supportsTools.grounds}.` : ""}`}><span aria-hidden="true">{supportsToolsLabel}</span><select aria-label={`${supportsToolsLabel} for ${modelKey}`} value={answerValue(model.capabilities?.supports_tools)} onchange={(event) => setModelAnswer(model, "supports_tools", event.currentTarget.value)}><option value="">{inheritedLabel("supports_tools", model.listed?.supports_tools, supportsTools)}</option><option value="true">{answerWords.supports_tools.yes}</option><option value="false">{answerWords.supports_tools.no}</option></select></label>
          {#if defaultModel === modelKey}<span class="fact-strong">Default</span>{/if}
        </div>
        <div class="opt-row row-actions">
          <label class="model-offered" title={defaultModel === modelKey ? "Whether this model is offered wherever a model is chosen. Switching the default off makes another offered model the default, or leaves none where no other is offered." : "Whether this model is offered wherever a model is chosen."}><input type="checkbox" checked={offered} aria-label={`Offer ${modelKey}`} onchange={(event) => { model.offered = event.currentTarget.checked; }} /><span>Offered</span></label>
          <button type="button" class="opt" class:active={defaultModel === modelKey} disabled={!codexUsable || !offered || (defaultModel === modelKey && !automaticDefault)} onclick={() => ondefault(modelKey)}>{defaultModel === modelKey ? automaticDefault ? "Make default" : "Default" : "Use"}</button>
          {#if !model.from_listing}<button type="button" class="opt opt-warn" onclick={() => onremove(modelKey)} title={model.missing_from_listing ? "Remove the model and what is set on it." : "Remove what is set on the model. A model the provider's listing names is then offered from the listing as it stands."}>Remove</button>{/if}
        </div>
      </div>
    {:else}<p class="empty">{models.length ? "No model matches the search." : "No models for this provider yet."}</p>{/each}
    <div class="search-row">
      <input type="text" class="text search" bind:value={manualModelId} placeholder="model-id" aria-label={`Add model by id for ${providerName}`} autocomplete="off" disabled={!codexUsable} />
      <button type="button" class="opt opt-pick" disabled={!codexUsable} onclick={addManual}><span class="pick-mark" aria-hidden="true">+</span><span>Add model</span></button>
    </div>
  </div>
</div>

<style>
  .opt { font-family: var(--font-mono); text-transform: none; }
  .opt:disabled { cursor: default; opacity: 0.85; }
  .opt-warn { border-color: var(--accent); color: var(--accent); }
  .opt-warn:hover:not(:disabled) { background: var(--accent); color: var(--paper); }
  .opt-pick:hover:not(:disabled):not(.active) .pick-mark { color: inherit; }
  .model-offered { display: inline-flex; align-items: center; gap: 6px; font-family: var(--font-mono); font-size: 10px; color: var(--ink); }
  .withheld .model-main, .withheld .model-facts { opacity: 0.6; }
  .listing-note { margin: 0; font-family: var(--font-mono); font-size: 10px; color: var(--ink-soft); }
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
