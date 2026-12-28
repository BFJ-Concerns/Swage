<script lang="ts">
  import { showNumber } from "../../runtime-settings";
  import { settingsLabels } from "../../protocol/settings-labels";
  import type { SettingsResponse } from "../../types";

  // refusal says which presets the page will not send as they stand.
  // metadataDrafts holds each preset's metadata text that does not yet parse.
  interface Props {
    settings: SettingsResponse;
    heldPresets: ReadonlySet<string>;
    discardHeld: (group: "generation_presets", id: string) => boolean;
    /** The numbers on screen that do not read as one, by preset. */
    unreadable?: Record<string, Partial<Record<NumberSetting, true>>>;
    refusal?: string;
    metadataDrafts?: Record<string, string>;
  }
  let { heldPresets, discardHeld, unreadable = $bindable({}), settings = $bindable(), refusal, metadataDrafts = $bindable({}) }: Props = $props();
  const id = $props.id();
  let selectedPreset = $state(Object.keys(settings.generation_presets)[0] ?? "");
  const presetIds = $derived(Object.keys(settings.generation_presets));
  const modelIds = $derived(Object.keys(settings.models));
  const currentPreset = $derived(selectedPreset ? settings.generation_presets[selectedPreset] : null);

  function changed(): void { settings = { ...settings }; }
  // A number field is read once its number has been typed, on the field's
  // change event, which the person leaving it or pressing Enter raises: the
  // page saves by itself, and the digits typed so far are not a value
  // anyone chose. An emptied field holds no number. Text the browser cannot
  // read as a number, such as 2e, reads as empty too, and is neither: taking
  // it would clear a limit nobody cleared, so the preset keeps what it held
  // and the field says why.
  type NumberSetting = "max_tokens" | "temperature";
  const hasPreset = $derived(Boolean(currentPreset));
  // Only the mounted input holds the invalid text. Drop its warning when
  // switching presets or leaving this panel along with the input.
  $effect(() => {
    if (selectedPreset && hasPreset) return () => { unreadable = {}; };
  });
  function takeNumber(setting: NumberSetting, input: HTMLInputElement): void {
    if (!currentPreset) return;
    const { [setting]: _was, ...rest } = unreadable[selectedPreset] ?? {};
    const problems = input.validity.badInput ? { ...rest, [setting]: true as const } : rest;
    unreadable = Object.keys(problems).length > 0 ? { [selectedPreset]: problems } : {};
    if (input.validity.badInput) return;
    currentPreset[setting] = input.value === "" ? null : input.valueAsNumber;
    changed();
  }
  function addPreset(): void {
    let index = presetIds.length + 1;
    let id = `preset-${index}`;
    while (settings.generation_presets[id]) id = `preset-${++index}`;
    settings.generation_presets[id] = { max_tokens: 4096, stop_sequences: [] };
    selectedPreset = id; changed();
  }
  function duplicatePreset(): void {
    if (!currentPreset) return;
    let id = `${selectedPreset}-copy`;
    for (let index = 2; settings.generation_presets[id]; index += 1) id = `${selectedPreset}-copy-${index}`;
    settings.generation_presets[id] = $state.snapshot(currentPreset);
    selectedPreset = id; changed();
  }
  function metadataText(presetId: string): string {
    if (presetId in metadataDrafts) return metadataDrafts[presetId];
    const metadata = settings.generation_presets[presetId]?.metadata;
    return metadata === undefined ? "" : JSON.stringify(metadata, null, 2);
  }
  // Metadata is any JSON value, passed through to the provider as written;
  // empty text clears it. Text that does not parse stays a draft.
  function metadataProblem(text: string): string | null {
    try {
      JSON.parse(text);
      return null;
    } catch {
      return "Metadata must be valid JSON. The previous saved value is kept until this parses.";
    }
  }
  function updateMetadata(presetId: string, text: string): void {
    if (text.trim() && metadataProblem(text)) {
      metadataDrafts = { ...metadataDrafts, [presetId]: text };
      return;
    }
    if (text.trim()) settings.generation_presets[presetId].metadata = JSON.parse(text);
    else delete settings.generation_presets[presetId].metadata;
    const { [presetId]: _dropped, ...rest } = metadataDrafts;
    metadataDrafts = rest;
    changed();
  }
  function deletePreset(): void {
    if (discardHeld("generation_presets", selectedPreset)) {
      if (!currentPreset) selectedPreset = presetIds[0] ?? "";
      return;
    }
    const { [selectedPreset]: _dropped, ...rest } = metadataDrafts;
    metadataDrafts = rest;
    for (const model of Object.values(settings.models)) if (model.generation_preset === selectedPreset) model.generation_preset = null;
    delete settings.generation_presets[selectedPreset];
    selectedPreset = Object.keys(settings.generation_presets)[0] ?? ""; changed();
  }
</script>

<div class="field"><div class="key">Preset<small>Pick a preset to edit, or create a new one.</small></div><div class="val">
  {#each presetIds as id (id)}<button type="button" class="opt" class:active={selectedPreset === id} onclick={() => (selectedPreset = id)}>{id}</button>{/each}
  <button type="button" class="opt opt-add" onclick={addPreset}>+ New</button>
  {#if currentPreset}<button type="button" class="opt" onclick={duplicatePreset}>Duplicate</button><button type="button" class="opt opt-warn" onclick={deletePreset}>Delete</button>{/if}
  {#if refusal}<small class="refusal" role="alert">{refusal}</small>{/if}
</div></div>
{#if currentPreset}
  {#key selectedPreset}
  <div class="field"><div class="key">{settingsLabels["generation_presets.*.max_tokens"]}<small>Maximum number of tokens to generate.</small></div><div class="val"><input type="number" data-preset={selectedPreset} class="text small" use:showNumber={currentPreset.max_tokens} aria-invalid={unreadable[selectedPreset]?.max_tokens ? "true" : undefined} onchange={(event) => takeNumber("max_tokens", event.currentTarget)} min="0" step="1" placeholder="—" />{#if unreadable[selectedPreset]?.max_tokens}<small class="refusal" role="alert">That is not a number, so the limit stays as it was.</small>{/if}</div></div>
  <div class="field"><div class="key">{settingsLabels["generation_presets.*.temperature"]}<small>0 is most deterministic, 2 is most varied. Leave blank for the provider default.</small></div><div class="val"><input type="number" data-preset={selectedPreset} class="text small" use:showNumber={currentPreset.temperature} aria-invalid={unreadable[selectedPreset]?.temperature ? "true" : undefined} onchange={(event) => takeNumber("temperature", event.currentTarget)} min="0" max="2" step="0.1" placeholder="—" />{#if unreadable[selectedPreset]?.temperature}<small class="refusal" role="alert">That is not a number, so the temperature stays as it was.</small>{/if}</div></div>
  <div class="field"><div class="key">{settingsLabels["generation_presets.*.stop_sequences"]}<small>One per line. Generation stops when the model outputs any of these.</small></div><div class="val"><textarea class="text" rows="4" value={(currentPreset.stop_sequences ?? []).join("\n")} oninput={(event) => { currentPreset.stop_sequences = event.currentTarget.value.split("\n").filter(Boolean); changed(); }} placeholder="One stop sequence per line"></textarea></div></div>
  <div class="field"><div class="key"><label for={`${id}-metadata`}>{settingsLabels["generation_presets.*.metadata"]}</label><small>JSON value sent with each request to providers that read request metadata (such as plugin providers). Leave blank for none.</small></div><div class="val val-stack"><textarea class="text" rows="4" id={`${id}-metadata`} aria-invalid={selectedPreset in metadataDrafts ? "true" : undefined} aria-describedby={selectedPreset in metadataDrafts ? `${id}-metadata-error` : undefined} value={metadataText(selectedPreset)} oninput={(event) => updateMetadata(selectedPreset, event.currentTarget.value)} placeholder={'{ "tier": "fast" }'}></textarea>{#if selectedPreset in metadataDrafts}<small id={`${id}-metadata-error`} role="alert">{metadataProblem(metadataDrafts[selectedPreset])}</small>{/if}</div></div>
  {/key}
{:else}
  <div class="field"><div class="key">No preset selected<small>Pick a preset above, or create one.</small></div><div class="val"><p class="empty">Models without a preset use the provider's defaults.</p></div></div>
{/if}
{#if modelIds.length > 0}<div class="field"><div class="key">{settingsLabels["models.*.generation_preset"]}<small>Choose a preset for each model, or None for the provider default.</small></div><div class="val val-stack">
  {#each modelIds as id (id)}
    {@const binding = settings.models[id].generation_preset}
    <div class="model-row"><span class="model-id">{id}</span><div class="opt-row">
    <button type="button" class="opt" class:active={!settings.models[id].generation_preset} onclick={() => { settings.models[id].generation_preset = null; changed(); }}>None</button>
    {#each presetIds as presetId (presetId)}<button type="button" class="opt" class:active={settings.models[id].generation_preset === presetId} onclick={() => { settings.models[id].generation_preset = presetId; changed(); }}>{presetId}</button>{/each}
    {#if binding && heldPresets.has(binding)}<small>Changes to this choice wait for you to save or discard the preset draft.</small>{/if}
  </div></div>{/each}
</div></div>{/if}

<style>
  .opt { position: relative; }
  .opt-add,.opt-warn { color: var(--accent); }
  .refusal { flex-basis: 100%; }
  @media (max-width: 760px) {
    .field { gap: 24px; }
  }
</style>
