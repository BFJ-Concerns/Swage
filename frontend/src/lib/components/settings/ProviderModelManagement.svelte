<!--
  A provider's models. Every model its listing names is offered without being
  added; each row switches one off or on, makes it the default, and opens the
  few things that can be set on it. Those settings stay closed until asked
  for: most models never need them. The line above the rows switches them
  together: all the provider has, or all a search found.
-->
<script lang="ts">
  import ModelEffortOverride from "./ModelEffortOverride.svelte";
  import type { ProviderProtocol } from "../../protocol/ProviderProtocol";
  import type { EffortChoices } from "../../protocol/EffortChoices";
  import Icon from "../Icon.svelte";
  import { checkProviderModel } from "../../api/settings";
  import { settingsLabels } from "../../protocol/settings-labels";
  import type { OpenAiApi } from "../../protocol/OpenAiApi";
  import type { InstructionLayout } from "../../protocol/InstructionLayout";
  import type { ReasoningReplay } from "../../protocol/ReasoningReplay";
  import type { Effort } from "../../protocol/Effort";
  import type { ProtocolDefault } from "../../protocol/ProtocolDefault";
  import type { ModelAnswer as SettledAnswer } from "../../protocol/ModelAnswer";
  import { statedAnswer, answerSourceWords } from "../../model-answer-words";
  import type { ModelSettings, SettingsResponse } from "../../types";
  import { ownName } from "../../model-names";

  interface Props {
    context: SettingsResponse["context"];
    lightModel?: string;
    protocol: ProviderProtocol;
    modelApi: (model: ModelSettings) => OpenAiApi | null;
    providerId: string;
    providerName: string;
    models: [string, ModelSettings][];
    modelEffortChoices: SettingsResponse["model_effort_choices"];
    defaultModel: string;
    automaticDefault: boolean;
    /** The account to sign in to before these models can be used, while nobody is. */
    missingSignIn: string | null;
    /** Whether the gateway also reads the listing as it starts and every hour, as it does for every provider but one whose turns run in an installed program. */
    listingReadOnItsOwn: boolean;
    /** Whether a saved model here can be asked what it does: not one a program or a plugin sends its requests for. */
    canBeChecked: boolean;
    checkEndpoint: string | null;
    supportsReasoningReplay: boolean;
    /** The protocol's answers for a row that sets neither; null until the gateway has answered. */
    acceptsSuppliedReasoning: ProtocolDefault | null;
    dropsEarlierReasoning: ProtocolDefault | null;
    /** Whether a change of effort costs the cache for each row that sets nothing, by row key. */
    effortChangeCostsCache: Record<string, ProtocolDefault> | null;
    /** Whether the provider's adapter can carry images at all; a row is offered the choice only where it can. */
    carriesImages: boolean;
    readsImages: ProtocolDefault | null;
    supportsTools: ProtocolDefault | null;

    /** How many models the provider's listing named when last read; null until it has been read here. */
    listedCount: number | null;
    /** Why the listing could not be read, where that is not yet an error: no key has been entered. */
    listingNote?: string | null;
    isPersisting: boolean;
    manualModelId: string;
    onmanualadd: (providerId: string, modelId: string) => string | null;
    onremove: (id: string) => void;
    ondefault: (id: string) => void;

    onrefresh: (id: string) => void;
    /** Why a name cannot be given to a model: another model has it. Null where it can. */
    nameRefusal: (modelKey: string, name: string) => string | null;
  }

  let { context, lightModel, protocol, modelApi, providerId, providerName, models, modelEffortChoices, defaultModel, automaticDefault, missingSignIn, listingReadOnItsOwn, canBeChecked, checkEndpoint, supportsReasoningReplay, acceptsSuppliedReasoning, dropsEarlierReasoning, effortChangeCostsCache, carriesImages, readsImages, supportsTools, listedCount, listingNote = null, isPersisting, manualModelId = $bindable(), onmanualadd, onremove, ondefault, onrefresh, nameRefusal }: Props = $props();

  /** The provider's rows a search names by model id, listed name, catalogue key or a name the person gave. */
  let query = $state("");
  const needle = $derived(query.trim().toLowerCase());
  const matchingModels = $derived(needle
    ? models.filter(([key, model]) => nameTyped?.key === key || [key, model.model_id, model.listed?.name ?? "", ...model.aliases]
        .some((text) => text.toLowerCase().includes(needle)))
    : models);
  // A provider can list hundreds of models. The page draws the first of
  // them and the rest on request; a search always reads the whole list.
  const FIRST_ROWS = 30;
  let showAll = $state(false);
  const shownModels = $derived(showAll ? matchingModels : matchingModels.slice(0, FIRST_ROWS));
  const offeredCount = $derived(models.filter(([, model]) => model.offered !== false).length);

  // Light work names a catalogue key. Diagnosis can also name an alias.
  // The gateway refuses the whole save if that model is switched off.
  const allRequired = $derived.by(() => {
    const required = new Map<string, string[]>();
    for (const [key, model] of models) {
      if (model.offered === false) continue;
      const names = (name?: string | null) => name && (key === name || model.aliases.includes(name));
      const roles = [];
      if (key === lightModel) roles.push("Light work");
      if (names(context.diagnosis_reader_model)) roles.push("diagnosis reader");
      if (names(context.diagnosis_synthesis_model)) roles.push("diagnosis synthesiser");
      if (roles.length) required.set(key, roles);
    }
    return required;
  });
  const requiredModels = $derived(new Map(matchingModels.flatMap(([key]) =>
    allRequired.has(key) ? [[key, allRequired.get(key)!] as const] : [])));

  function offerOnly(key: string): void {
    for (const [other, model] of models) {
      const offer = other === key || allRequired.has(other);
      if (offer !== (model.offered !== false)) model.offered = offer;
    }
  }

  const switchable = $derived(matchingModels.filter(([key]) => !requiredModels.has(key)));
  const matchingOfferedCount = $derived(switchable.filter(([, model]) => model.offered !== false).length);
  const switchedTogether = $derived(needle
    ? `${matchingModels.length} ${matchingModels.length === 1 ? "model" : "models"} found`
    : `All ${matchingModels.length} models`);

  function switchTogetherLabel(verb: "Switch on" | "Switch off"): string {
    const count = switchable.length;
    if (requiredModels.size) return `${verb} ${count} available ${count === 1 ? "model" : "models"} for ${providerName}`;
    return needle
      ? `${verb} the ${count === 1 ? "one" : count} of ${providerName}'s models the search found`
      : `${verb} all ${count} of ${providerName}'s models`;
  }

  /** Switch each of those models that is not already so; a model already there is left as it was. */
  function switchTogether(on: boolean): void {
    for (const [, model] of switchable) {
      if ((model.offered !== false) !== on) model.offered = on;
    }
  }

  // The one model whose settings are open.
  let openModel = $state<string | null>(null);

  function contextWords(model: ModelSettings): string {
    if (model.context_window) return `${model.context_window.toLocaleString()} tokens of context`;
    if (model.listed?.context_window) return `${model.listed.context_window.toLocaleString()} tokens of context`;
    return "context size unknown";
  }

  /** Whether anything is set on the model here, over what its listing and provider give. */
  function customised(model: ModelSettings): boolean {
    const set = model.capabilities ?? {};
    return Boolean(model.default_effort) || Object.values(set).some((value) => value != null);
  }

  // The name being typed for a model, from the first keystroke until the
  // field is left: the text as typed, and the other names the model had when
  // the typing began. The field keeps the text a person is part-way through,
  // an empty one included, and the other names stay as they were under it:
  // none is moved into the field or dropped while a name is being replaced.
  let nameTyped = $state<{ key: string; text: string; others: string[] } | null>(null);

  /** The names a model has with `text` in its name's field and `others` beside it. */
  function namesWith(text: string, others: readonly string[]): string[] {
    const name = text.trim();
    const rest = others.filter((other) => other !== name);
    return name ? [name, ...rest] : rest;
  }

  /** The typing under way in this model's name field; none once its names have been changed from anywhere else. */
  function typing(modelKey: string, model: ModelSettings): { text: string; others: string[] } | null {
    if (nameTyped?.key !== modelKey) return null;
    const names = namesWith(nameTyped.text, nameTyped.others);
    return names.length === model.aliases.length && names.every((name, index) => name === model.aliases[index]) ? nameTyped : null;
  }

  function nameText(modelKey: string, model: ModelSettings): string {
    return typing(modelKey, model)?.text ?? ownName(model) ?? "";
  }

  /** The names the model answers to beside the one it is shown by. */
  function otherNames(modelKey: string, model: ModelSettings): string[] {
    const typed = typing(modelKey, model);
    return typed ? typed.others.filter((other) => other !== typed.text.trim()) : model.aliases.slice(1);
  }

  /**
   * Give the model its name, the first of the names it answers to. With the
   * field emptied the model keeps its other names, and is shown by the first
   * of them, since a model is shown by the first name it has.
   */
  function setName(modelKey: string, model: ModelSettings, text: string): void {
    const others = typing(modelKey, model)?.others ?? model.aliases.slice(1);
    nameTyped = { key: modelKey, text, others };
    model.aliases = namesWith(text, others);
  }

  /** The name's field was left: it shows the model's name as it now stands. */
  function nameLeft(modelKey: string): void {
    if (nameTyped?.key === modelKey) nameTyped = null;
  }

  /** Change another of the names the model answers to, or with an empty one remove it. */
  function setOtherName(modelKey: string, model: ModelSettings, other: string, text: string): void {
    nameLeft(modelKey);
    const name = text.trim();
    const names = [...model.aliases];
    const index = names.indexOf(other);
    if (index < 0) return;
    if (name && !names.includes(name)) names[index] = name;
    else if (!name) names.splice(index, 1);
    model.aliases = names;
  }

  const nameLabel = settingsLabels["models.*.aliases"];

  const effortLabel = settingsLabels["models.*.default_effort"];
  const effortLabels: Record<Effort, string> = {
    off: "Off", minimal: "Minimal", low: "Low", medium: "Medium",
    high: "High", xhigh: "Extra high", max: "Maximum",
  };
  const layoutLabel = settingsLabels["models.*.capabilities.instruction_layout"];
  function setLayout(model: ModelSettings, value: string): void {
    const layout = value === "auto" ? undefined : value as InstructionLayout;
    model.capabilities = { ...model.capabilities, instruction_layout: layout };
  }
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
  const effortCacheLabel = settingsLabels["models.*.capabilities.effort_change_costs_cache"];
  type ModelAnswer = "accepts_supplied_reasoning" | "drops_earlier_reasoning" | "reads_images" | "supports_tools" | "several_tool_calls" | "effort_change_costs_cache";
  const answerWords: Record<ModelAnswer, { yes: string; no: string }> = {
    accepts_supplied_reasoning: { yes: "Accepted", no: "Not accepted" },
    drops_earlier_reasoning: { yes: "Dropped", no: "Kept" },
    reads_images: { yes: "Reads images", no: "Text only" },
    several_tool_calls: { yes: "Yes", no: "No" },
    supports_tools: { yes: "Takes tools", no: "No tools" },
    effort_change_costs_cache: { yes: "Lost", no: "Kept" },
  };

  const factLabels: Record<ModelAnswer, string> = {
    reads_images: "Images", supports_tools: "Tools", several_tool_calls: "Multiple calls per reply",
    accepts_supplied_reasoning: "Supplied reasoning", drops_earlier_reasoning: "Earlier reasoning",
    effort_change_costs_cache: "Prompt cache after changing effort",
  };
  const factFields = Object.keys(factLabels) as ModelAnswer[];

  function fact(model: ModelSettings, field: ModelAnswer): string {
    const own = model.capabilities?.[field];
    const found = (model.found ?? model.answers)?.[field];
    if (own == null && (!found || found.source === "not_known")) return "Unknown";
    const answer = own ?? found?.answer;
    const words = answerWords[field];
    const source = own != null ? "Your setting" : answerSourceWords[found!.source];
    const value = field === "reads_images" || field === "supports_tools"
      ? (answer ? "Yes" : "No") : (answer ? words.yes : words.no);
    return `${value} (${source})`;
  }

  function effortFact(model: ModelSettings, choices: EffortChoices): string {
    const found = (model.found ?? model.answers)?.effort;
    const source = model.capabilities?.effort ? "Your setting" : found ? answerSourceWords[found.source] : null;
    if (!source) return "Unknown";
    const levels = choices.levels.filter(level => level !== "off").map(level => effortLabels[level]);
    const control = choices.switch_on ? "On or off" : levels.length
      ? `${levels.join(", ")} · ${choices.levels.includes("off") ? "Can switch off" : "Cannot switch off"}`
      : choices.levels.includes("off") ? "Can switch off only" : "No effort setting · Cannot switch off";
    return `${control} (${source})`;
  }

  function defaultLabel(choices: EffortChoices): string {
    const level = choices.listed_default;
    if (!level || (!choices.switch_on && !choices.levels.includes(level))) return "Model default";
    const label = choices.switch_on && level !== "off" ? "On" : effortLabels[level];
    return `Model default (${label} from listing)`;
  }

  /**
   * The option that clears a row's own answer, naming the answer it then
   * takes. `found` is that answer as the gateway settled it, with its source,
   * and is all a row needs; a row the gateway has not yet settled, one not
   * saved, falls back to its listing's answer, else its protocol's.
   */
  function inheritedLabel(field: ModelAnswer, listed: boolean | null | undefined, answer: ProtocolDefault | null, found?: SettledAnswer | null): string {
    if (found) return statedAnswer(found, answerWords[field]);
    if (listed != null) return `From listing (${listed ? answerWords[field].yes : answerWords[field].no})`;
    if (!answer) return field === "several_tool_calls" ? "Automatic (unknown)" : "Protocol default";
    return `Protocol default (${answer.answer ? answerWords[field].yes : answerWords[field].no})`;
  }

  const apiWords: Record<OpenAiApi, string> = { chat_completions: "Chat Completions", responses: "Responses" };

  // How the last check asked for here went, by row. What it found comes with
  // the settings and is stated beside each answer.
  type Check = { checking: true } | { checking: false; said: string; failed: boolean };
  // An answer arriving after a change belongs only to the endpoint asked.
  let checks = $state<Record<string, Check>>({});
  function checkKey(modelKey: string, modelId: string): string {
    return JSON.stringify([checkEndpoint, modelKey, modelId]);
  }
  async function checkAgain(modelKey: string, modelId: string): Promise<void> {
    if (!checkEndpoint || isPersisting) return;
    const key = checkKey(modelKey, modelId);
    checks[key] = { checking: true };
    try {
      const { failed, through, requests } = await checkProviderModel(providerId, modelId);
      const sent = `${requests} ${requests === 1 ? "request" : "requests"} sent.`;
      checks[key] = failed
        ? { checking: false, failed: true, said: `The model could not be checked: ${failed}. ${sent}` }
        : { checking: false, failed: false, said: `Checked${through ? ` through ${through}` : ""}. ${sent}` };
    } catch (err) {
      checks[key] = { checking: false, failed: true, said: `The model could not be checked: ${err instanceof Error ? err.message : "Swage did not answer"}` };
    }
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

{#snippet answerSetting(modelKey: string, model: ModelSettings, field: ModelAnswer, label: string, help: string, listed: boolean | null | undefined, answer: ProtocolDefault | null, found?: SettledAnswer | null)}
  <div class="detail">
    <label for={`${modelKey}-${field}`}>{label}</label>
    <select
      id={`${modelKey}-${field}`}
      class="input"
      aria-label={`${label} for ${modelKey}`}
      aria-describedby={`${modelKey}-${field}-help`}
      value={answerValue(model.capabilities?.[field])}
      onchange={(event) => setModelAnswer(model, field, event.currentTarget.value)}
    >
      <option value="">{inheritedLabel(field, listed, answer, found)}</option>
      <option value="true">{answerWords[field].yes}</option>
      <option value="false">{answerWords[field].no}</option>
    </select>
    <small id={`${modelKey}-${field}-help`}>{help}{found ? ` ${found.why}` : answer ? ` Protocol default: ${answer.grounds}.` : ""}</small>
  </div>
{/snippet}

<div class="models">
  <div class="models-head">
    <h3>Models</h3>
    <span class="models-count">{offeredCount} of {models.length} offered</span>
    <input
      type="search"
      class="input search"
      bind:value={query}
      placeholder="Search models"
      aria-label={`Search ${providerName}'s models`}
      autocomplete="off"
    />
    <button
      type="button"
      class="btn small"
      disabled={isPersisting || !!missingSignIn}
      onclick={() => onrefresh(providerId)}
      title={listingReadOnItsOwn ? "Ask the provider for its list of models now. Swage also asks when the gateway starts and every hour." : "Ask the provider for its list of models now. For this provider Swage asks only when you do."}
    ><Icon name="retry" /><span>Refresh models</span></button>
  </div>
  <p class="models-lead">Models listed for chat are offered wherever a model is chosen. Switch one off to stop offering it; anything set on it is kept.</p>
  {#if !checkEndpoint && models.some(([, row]) => row.answers || row.found)}
    <p class="listing-note" role="status">Results from the saved connection are hidden while you edit this provider.</p>
  {/if}
  {#if missingSignIn}<p class="sign-in-guidance warning">These models cannot be used until the {missingSignIn} is signed in.</p>{/if}
  {#if listingNote}<p class="listing-note" role="status">{listingNote}</p>
  {:else if listedCount !== null}<p class="listing-note" role="status">The provider's listing names {listedCount} {listedCount === 1 ? "model" : "models"}.</p>{/if}

  {#if models.length > 1 && matchingModels.length > 0}
    <div class="switch-together">
      <span>{switchedTogether}</span>
      <button type="button" class="btn small" aria-label={switchTogetherLabel("Switch on")} disabled={matchingOfferedCount === switchable.length} onclick={() => switchTogether(true)}>Switch on</button>
      <button type="button" class="btn small" aria-label={switchTogetherLabel("Switch off")} disabled={matchingOfferedCount === 0} onclick={() => switchTogether(false)}>Switch off</button>
    </div>
  {/if}

  {#if requiredModels.size}
    <p class="models-lead" id={`${providerId}-required-models`}>
      Kept on: {Array.from(requiredModels, ([key, role]) => `${key} (${role.join(" and ")})`).join(", ")}.
      {#if lightModel && requiredModels.has(lightModel)}
        To switch off the Light work model, change or clear Light work above.
      {/if}
      {#if [...requiredModels.values()].some(roles => roles.some(role => role !== "Light work"))}
        To switch off a diagnosis model, change or clear its assignment in the configuration file’s <code>[context]</code> section.
      {/if}
    </p>
  {/if}

  <ul class="model-list">
    {#each shownModels as [modelKey, model] (modelKey)}
      {@const found = checkEndpoint ? model.found : null}
      {@const usesChat = protocol === "openrouter" || (protocol === "openai" && modelApi(model) !== "responses")}
      {@const choices = modelEffortChoices[modelKey] ?? { levels: [] }}
      {@const efforts = choices.levels}
      {@const switchOn = choices.switch_on ? (model.default_effort && model.default_effort !== "off" ? model.default_effort : choices.switch_on) : null}
      {@const offered = model.offered !== false}
      {@const isDefault = defaultModel === modelKey}
      {@const open = openModel === modelKey}
      <li class="model-row provider-model-row" class:withheld={!offered} class:open>
        <div class="model-line">
          <button
            type="button"
            role="switch"
            aria-checked={offered}
            disabled={requiredModels.has(modelKey)}
            aria-describedby={requiredModels.has(modelKey) ? `${providerId}-required-models` : undefined}
            aria-label={`Offer ${modelKey}`}
            title={requiredModels.get(modelKey)?.join(" and ") ?? (isDefault ? "Offered wherever a model is chosen. Switching the default off makes another offered model the default." : "Offered wherever a model is chosen.")}
            onclick={() => { model.offered = !offered; }}
          ></button>
          <div class="model-main">
            {#if ownName(model)}
              <span class="model-name">{ownName(model)}</span>
              <span class="model-sub"><span class="model-id">{model.model_id}</span> · {model.listed?.name && model.listed.name !== model.model_id ? `${model.listed.name} · ` : ""}{contextWords(model)}{model.generation_preset ? ` · ${model.generation_preset}` : ""}</span>
            {:else}
              <span class="model-id">{model.model_id}</span>
              <span class="model-sub">{model.listed?.name && model.listed.name !== model.model_id ? `${model.listed.name} · ` : ""}{contextWords(model)}{model.generation_preset ? ` · ${model.generation_preset}` : ""}</span>
            {/if}
          </div>
          <div class="model-tags">
            {#if isDefault}<span class="tag fact-strong">Default</span>{/if}
            {#if !offered}<span class="tag">Switched off</span>{/if}
            {#if model.missing_from_listing}<span class="tag warn fact-strong" title="When last read, the provider's listing did not name this model. It keeps what the listing said of it before, until it is removed.">Not in the provider's listing</span>{/if}
            {#if customised(model)}<span class="tag" title="Something is set on this model here, over what its listing and provider give.">Customised</span>{/if}
          </div>
          {#if models.length > 1 && (offeredCount > 1 || !offered)}
            <button type="button" class="btn small quiet"
              aria-label={`Offer only ${modelKey} from ${providerName}${allRequired.size ? " and keep required models" : ""}`}
              title="Switch off all other models from this provider, including those outside the search. Required models stay on."
              onclick={() => offerOnly(modelKey)}>{allRequired.size ? "Keep this and required models" : "Offer only this"}</button>
          {/if}
          {#if !isDefault || automaticDefault}
            <button
              type="button"
              class="btn small quiet make-default"
              disabled={!!missingSignIn || !offered}
              onclick={() => ondefault(modelKey)}
              title={isDefault ? "Swage chose this default. Make it your choice, so it stays the default." : "Use this model for new sessions"}
            >{isDefault ? "Keep as default" : "Make default"}</button>
          {/if}
          <button
            type="button"
            class="icon-btn disclose"
            aria-expanded={open}
            aria-controls={`${modelKey}-settings`}
            aria-label={`Settings for ${modelKey}`}
            title="Settings for this model"
            onclick={() => (openModel = open ? null : modelKey)}
          ><Icon name="chevron-down" /></button>
        </div>
        {#if checkEndpoint && (model.answers || model.found)}
          <dl class="model-facts">
            {#each factFields as field (field)}
              <div><dt>{factLabels[field]}</dt> <dd>{fact(model, field)}</dd></div>
            {/each}
            <div><dt>Effort</dt> <dd>{effortFact(model, choices)}</dd></div>
          </dl>
        {/if}
        {#if open}
          {@const refusedName = model.aliases.map((name) => nameRefusal(modelKey, name)).find((reason) => reason) ?? null}
          {@const others = otherNames(modelKey, model)}
          <div class="model-settings" id={`${modelKey}-settings`}>
            <p class="model-key">Catalogue key <code>{modelKey}</code>{model.from_listing ? ". Offered because the provider's listing names it." : ""}</p>
            <div class="detail">
              <label for={`${modelKey}-name`}>{nameLabel}</label>
              <input
                id={`${modelKey}-name`}
                type="text"
                class="input"
                aria-label={`${nameLabel} for ${modelKey}`}
                aria-describedby={`${modelKey}-name-help${refusedName ? ` ${modelKey}-name-error` : ""}`}
                aria-invalid={!!refusedName}
                value={nameText(modelKey, model)}
                oninput={(event) => setName(modelKey, model, event.currentTarget.value)}
                onblur={() => nameLeft(modelKey)}
                placeholder={model.listed?.name || model.model_id}
                autocomplete="off"
              />
              <small id={`${modelKey}-name-help`}>Your own name for this model. It is shown in place of the key wherever a model is chosen, and the model answers to it wherever one is named, an agent's definition included. {others.length > 0 ? "Leave it empty and the model is shown by the first of its other names." : "Leave it empty to go by the name above."}</small>
              {#if refusedName}<p id={`${modelKey}-name-error`} class="setting-error field-error" role="alert">{refusedName}</p>{/if}
            </div>
            {#if others.length > 0}
              <div class="detail">
                <span id={`${modelKey}-other-names`}>Other names</span>
                <ul class="other-names" aria-labelledby={`${modelKey}-other-names`}>
                  {#each others as other (other)}
                    <li>
                      <input type="text" class="input" data-taken-on-leave data-model={modelKey} aria-label={`Another name for ${modelKey}`} value={other} onchange={(event) => setOtherName(modelKey, model, other, event.currentTarget.value)} autocomplete="off" />
                      <button type="button" class="btn small quiet" aria-label={`Remove the name ${other} from ${modelKey}`} onclick={() => setOtherName(modelKey, model, other, "")}>Remove</button>
                    </li>
                  {/each}
                </ul>
                <small>The model answers to these too wherever a model is named. Only the name above is shown.</small>
              </div>
            {/if}
            {#if canBeChecked && model.answers}
              {@const check = checks[checkKey(modelKey, model.model_id)]}
              {@const { api } = model.answers}
              <div class="found">
                {#if checkEndpoint && api}<p>Uses OpenAI's {apiWords[api.answer]} API. {api.why}</p>{/if}
                {#if checkEndpoint && model.checked?.through?.length}<p>Checked through {model.checked.through.join(", ")}.</p>{/if}
                <div class="check-line">
                  <button type="button" class="btn small" disabled={!checkEndpoint || isPersisting || check?.checking} aria-label={`Check ${modelKey} again`} onclick={() => void checkAgain(modelKey, model.model_id)}><Icon name="retry" /><span>{check?.checking ? "Checking…" : "Check again"}</span></button>
                  <small>Sends the model a few small requests to find out what it does here. They are listed with your other model calls. What you set below still wins.</small>
                </div>
                {#if !checkEndpoint}<p role="status">Save the provider changes before checking this model.</p>{/if}
                {#if check && !check.checking}<p class:check-failed={check.failed} role="status">{check.said}</p>{/if}
              </div>
            {/if}
            {#if efforts.length || model.default_effort}
              <div class="detail">
                <label for={`${modelKey}-effort`}>{effortLabel}</label>
                <select id={`${modelKey}-effort`} class="input" aria-label={`${effortLabel} for ${modelKey}`} bind:value={model.default_effort}>
                  <option value={undefined}>{defaultLabel(choices)}</option>
                  {#if model.default_effort && !switchOn && !efforts.includes(model.default_effort)}
                    <option value={model.default_effort} disabled>{effortLabels[model.default_effort]} (unavailable)</option>
                  {/if}
                  {#each efforts as effort (effort)}
                    <option value={effort}>{effortLabels[effort]}</option>
                  {/each}
                  <!-- A switch takes no level: any level but off switches it on, so a saved level is kept as on. -->
                  {#if switchOn}<option value={switchOn}>On</option>{/if}
                </select>
                <small>
                  {#if model.default_effort && !switchOn && !efforts.includes(model.default_effort)}
                    {@const served = modelEffortChoices[modelKey]?.served_default}
                    {served ? `Swage sends ${effortLabels[served]} instead.` : efforts.some(level => level !== "off") ? "Swage uses the nearest supported effort." : "Swage sends no effort setting."}
                  {:else if !model.default_effort && !choices.listed_default}
                    Swage sends no effort setting. The model chooses how much to reason.
                  {:else}
                    Used unless the conversation sets its own effort.
                  {/if}
                </small>
              </div>
            {/if}
            <ModelEffortOverride {model} {modelKey} {protocol} {usesChat} automatic={found?.effort?.answer ?? model.listed?.effort} labels={effortLabels} />
            {#if usesChat}
              <div class="detail">
                <label for={`${modelKey}-layout`}>{layoutLabel}</label>
                <select id={`${modelKey}-layout`} class="input" aria-label={`${layoutLabel} for ${modelKey}`} aria-describedby={`${modelKey}-layout-help`} value={model.capabilities?.instruction_layout ?? "auto"} onchange={(event) => setLayout(model, event.currentTarget.value)}>
                  <option value="auto">Automatic</option>
                  <option value="single_system">One system message</option>
                  <option value="in_user_message">In a user message</option>
                </select>
                <small id={`${modelKey}-layout-help`}>Automatic sends separate system messages and combines them if the server refuses several. Choose one system message if the server silently drops instructions, or a user message if it accepts no system role.</small>
              </div>
            {/if}
            {#if efforts.length || switchOn || model.capabilities?.effort_change_costs_cache != null}
              {@render answerSetting(modelKey, model, "effort_change_costs_cache", effortCacheLabel, "Whether a request at another effort than the one before loses the provider's prompt cache, so the next request pays for the whole conversation again. Where it is lost, changing a session's effort asks first.", model.listed?.effort_change_costs_cache, effortChangeCostsCache?.[modelKey] ?? null, found?.effort_change_costs_cache)}
            {/if}
            {#if supportsReasoningReplay}
              <div class="detail">
                <label for={`${modelKey}-replay`}>{reasoningReplayLabel}</label>
                <select id={`${modelKey}-replay`} class="input" aria-label={`${reasoningReplayLabel} for ${modelKey}`} value={model.capabilities?.reasoning_replay ?? ""} onchange={(event) => setReasoningReplay(model, event.currentTarget.value)}>
                  <option value="">{model.listed?.reasoning_replay ? `From listing (${replayWords[model.listed.reasoning_replay]})` : "Provider default"}</option>
                  <option value="every_request">Sent back</option>
                  <option value="tool_rounds">Within a turn only</option>
                  <option value="off">Not sent back</option>
                </select>
                <small>Whether the model's earlier reasoning is sent back to it on later requests. The provider default sends it back wherever Swage knows the form the provider takes it in.</small>
              </div>
            {/if}
            {@render answerSetting(modelKey, model, "accepts_supplied_reasoning", suppliedReasoningLabel, "Whether the model takes reasoning that a plugin's step supplies with a reply.", model.listed?.reasons === false ? false : null, acceptsSuppliedReasoning, found?.accepts_supplied_reasoning)}
            {@render answerSetting(modelKey, model, "drops_earlier_reasoning", earlierReasoningLabel, "Whether the provider drops reasoning from replies before your latest message, so the model no longer sees it.", null, dropsEarlierReasoning, found?.drops_earlier_reasoning)}
            {#if carriesImages}
              {@render answerSetting(modelKey, model, "reads_images", readsImagesLabel, "A model that reads no images refuses an attached image before the turn starts, and is told where a tool's images were saved in place of seeing them.", model.listed?.reads_images, readsImages, found?.reads_images)}
            {/if}
            {@render answerSetting(modelKey, model, "supports_tools", supportsToolsLabel, "A model that takes no tools is offered none, and its turns run without them.", model.listed?.supports_tools, supportsTools, found?.supports_tools)}
            {@render answerSetting(modelKey, model, "several_tool_calls", "Multiple tool calls per reply", "Records what the model supports. This does not change how many calls Swage allows.", model.listed?.several_tool_calls, null, found?.several_tool_calls)}
            {#if !model.from_listing}
              <div class="detail remove">
                <button type="button" class="btn small danger opt-warn" onclick={() => onremove(modelKey)}>Remove</button>
                <small>{model.missing_from_listing ? "Removes the model and what is set on it." : "Removes what is set on the model. If the provider's listing names it, it is then offered as the listing describes it."}</small>
              </div>
            {/if}
          </div>
        {/if}
      </li>
    {:else}
      <li class="settings-empty empty">{models.length ? "No model matches the search." : "No models for this provider yet."}</li>
    {/each}
  </ul>
  {#if matchingModels.length > shownModels.length}
    <button type="button" class="btn small quiet show-all" onclick={() => (showAll = true)}>Show all {matchingModels.length} models</button>
  {/if}

  <form class="manual" onsubmit={(event) => { event.preventDefault(); addManual(); }}>
    <label for={`${providerId}-manual-model`}>Add a model the listing does not name</label>
    <input id={`${providerId}-manual-model`} type="text" class="input mono" bind:value={manualModelId} placeholder="model-id" aria-label={`Add model by id for ${providerName}`} autocomplete="off" disabled={!!missingSignIn} />
    <button type="submit" class="btn small" disabled={!!missingSignIn || !manualModelId.trim()}>Add model</button>
  </form>
</div>

<style>
  .models {
    padding-top: var(--space-5);
  }

  .models-head {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2) var(--space-3);
  }

  h3 {
    font-size: var(--font-body-lg);
    font-weight: 600;
  }

  .models-count {
    flex: 1;
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .search {
    width: 14rem;
  }

  .models-lead,
  .listing-note {
    margin-top: var(--space-2);
    max-width: var(--measure);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .switch-together {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-1) var(--space-2);
    margin-top: var(--space-3);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .switch-together span {
    margin-right: var(--space-1);
  }

  .model-list {
    margin-top: var(--space-3);
    list-style: none;
    border-bottom: var(--border);
  }

  .model-row {
    display: block;
    padding: 0;
    border-top: var(--border);
    border-bottom: 0;
  }

  .model-line {
    display: flex;
    align-items: center;
    gap: var(--space-3);
    min-height: 3rem;
    padding: var(--space-2) 0;
  }

  .model-main {
    flex: 1;
    min-width: 0;
    display: grid;
  }

  .model-id,
  .model-name {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    word-break: normal;
    font-size: var(--font-body-sm);
  }

  /* Under a name the person gave, the model's id is a detail of the line below. */
  .model-sub .model-id {
    font-size: inherit;
  }

  .model-sub {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .withheld .model-id,
  .withheld .model-name {
    color: var(--ink-mute);
  }

  .model-tags {
    display: flex;
    flex-wrap: wrap;
    justify-content: flex-end;
    gap: var(--space-1);
  }

  .tag.warn {
    border-color: color-mix(in srgb, var(--warning) 55%, transparent);
    color: var(--warning);
  }

  /* The row's second action waits for the pointer or the focus, where there is a pointer to wait for. */
  @media (hover: hover) {
    .make-default {
      opacity: 0;
      transition: opacity 0.15s;
    }

    .model-row:hover .make-default,
    .model-row:focus-within .make-default {
      opacity: 1;
    }
  }

  .disclose :global(svg) {
    transition: rotate 0.2s var(--ease-out);
  }

  .disclose[aria-expanded="true"] :global(svg) {
    rotate: 180deg;
  }

  .model-facts {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-1) var(--space-4);
    margin: 0 0 var(--space-3) calc(2.25rem + var(--space-3));
    font-size: var(--font-label-md);
  }

  .model-facts dt, .model-facts dd {
    display: inline;
    margin: 0;
  }

  .model-facts dd {
    color: var(--ink-soft);
  }

  .model-settings {
    display: grid;
    gap: var(--space-3);
    margin: 0 0 var(--space-3) calc(2.25rem + var(--space-3));
    padding: var(--space-3) var(--space-4);
    border-left: 2px solid var(--rule-strong);
    background: var(--surface);
  }

  .model-key {
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .model-key code {
    font-family: var(--font-mono);
    color: var(--ink-soft);
  }

  .found {
    display: grid;
    gap: var(--space-2);
    font-size: var(--font-body-sm);
  }

  .found p,
  .found small {
    max-width: var(--measure);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .found .check-failed {
    color: var(--warning);
  }

  .check-line {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2) var(--space-3);
  }

  .check-line small {
    flex: 1 1 16rem;
  }

  .detail {
    display: grid;
    grid-template-columns: minmax(9rem, 14rem) minmax(0, 16rem);
    gap: var(--space-1) var(--space-4);
    align-items: center;
    font-size: var(--font-body-sm);
  }

  .detail small {
    grid-column: 1 / -1;
    max-width: var(--measure);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .detail .setting-error {
    grid-column: 1 / -1;
    max-width: var(--measure);
  }

  .other-names {
    display: grid;
    gap: var(--space-1);
    list-style: none;
  }

  .other-names li {
    display: flex;
    gap: var(--space-2);
  }

  .other-names .input {
    flex: 1;
    min-width: 0;
  }

  .detail.remove {
    grid-template-columns: auto minmax(0, 1fr);
  }

  .detail.remove small {
    grid-column: auto;
  }

  .show-all {
    margin-top: var(--space-3);
  }

  .manual {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2);
    margin-top: var(--space-4);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .manual input {
    width: 16rem;
  }

  @media (max-width: 760px) {
    .model-line {
      flex-wrap: wrap;
    }

    .model-main {
      flex-basis: calc(100% - 4rem);
    }

    .model-settings {
      margin-left: 0;
    }

    .detail {
      grid-template-columns: minmax(0, 1fr);
    }
  }
</style>
