<!--
  One settings section a plugin declares: each field drawn by the type of
  its declared default, or as a choice from what the installation offers
  where it names a catalogue, read from the gateway
  for the revision serving and saved as field edits against that
  revision. A save the gateway refuses — a value outside the declaration, or
  a revision that no longer serves — says why and keeps the edits. A save
  that gets no answer may or may not have been stored, so what it carried
  stays on screen and goes again with the next save. An edit made while a
  save is in flight is kept rather than replaced by the values that save
  stored. A form for one catalogue key shows the values the gateway
  resolves for it, read again whenever `refresh` changes, since a saved
  default reaches each field the key does not override.

  What the person has chosen, and the reading each choice started from, is
  kept by `plugin-settings-edit`.
-->
<script lang="ts">
  import { untrack } from "svelte";
  import { ApiError } from "../api/error";
  import { getPluginSettingsSection, savePluginSettingsSection } from "../api/plugins";
  import type { PluginSettingsSection } from "../protocol/PluginSettingsSection";
  import type { PluginSettingValue } from "../protocol/PluginSettingValue";
  import {
    acceptedSave, chooseValue, editSection, hasEdits, prepareReset, prepareSave, refreshed, refusedSave, shownValues,
    type SectionEdit,
  } from "../stores/plugin-settings-edit";
  import ChoiceField from "./choices/ChoiceField.svelte";
  import { choicesOf, type SettingsCatalogue, type SettingsChoicesResponse } from "../settings-choices";

  interface Props {
    plugin: string;
    section: PluginSettingsSection;
    /** What the installation offers for a field chosen from one of its catalogues; null until it has been read. */
    choices?: SettingsChoicesResponse | null;
    catalogueKey?: string;
    heading?: string;
    refresh?: number;
    onsave?: () => void;
  }

  let { plugin, section, choices = null, catalogueKey, heading = section.label, refresh = 0, onsave }: Props = $props();
  const id = $props.id();
  // Null until the section has been read.
  let edit = $state.raw<SectionEdit | null>(null);
  const revision = $derived(edit?.reading.revision ?? null);
  const overridden = $derived(edit?.reading.overridden ?? undefined);
  const values = $derived(edit ? shownValues(edit) : {});
  let loading = $state(true);
  let saving = $state(false);
  let loadError = $state<string | null>(null);
  let error = $state<string | null>(null);
  let saved = $state(false);
  let loadGeneration = 0;
  // The read still in flight, if any.
  let readGeneration: number | null = null;
  // Counts the fresh reads, so a save's answer knows whether the edits it
  // was sent from are still the ones on screen.
  let opened = 0;
  // Counts the person's edits, so a save's answer knows whether the form
  // still shows what it sent.
  let edits = 0;

  const fields = $derived(Object.entries(section.fields));
  // The panel hands a fresh summary after any change to the plugin, such as
  // its enablement. Naming another plugin, section or catalogue key reloads
  // the values and drops edits in progress; a change of `refresh` reads them
  // again and keeps the edits.
  const pluginName = $derived(plugin);
  const sectionName = $derived(section.name);

  /** Read the values; a fresh load also drops any edits in progress. */
  function load(name: string, requested: string, key: string | undefined, fresh: boolean) {
    const generation = ++loadGeneration;
    readGeneration = generation;
    if (fresh) {
      opened += 1;
      loading = true;
      error = null;
      loadError = null;
      saved = false;
      edit = null;
    }
    void getPluginSettingsSection(name, requested, key)
      .then((loaded) => {
        if (generation !== loadGeneration) return;
        loadError = null;
        edit = edit ? refreshed(edit, loaded) : editSection(loaded);
      })
      .catch((err: unknown) => {
        if (generation !== loadGeneration) return;
        loadError = err instanceof Error ? err.message : "Could not load plugin settings.";
      })
      .finally(() => {
        if (generation === loadGeneration) loading = false;
        if (generation === readGeneration) readGeneration = null;
      });
  }

  $effect(() => {
    const [name, requested, key] = [pluginName, sectionName, catalogueKey];
    untrack(() => load(name, requested, key, true));
  });

  $effect(() => {
    if (refresh === 0) return;
    untrack(() => load(pluginName, sectionName, catalogueKey, false));
  });

  function setValue(field: string, value: PluginSettingValue) {
    if (!edit) return;
    edit = chooseValue(edit, field, value);
    edits += 1;
    saved = false;
  }

  /** What a field chosen from `catalogue` holds nothing as: the plugin's own fallback. */
  function nothingChosen(catalogue: SettingsCatalogue): string {
    return catalogue === "completion_model" ? "Conversation model" : "None";
  }

  /** A whole-number field's text, or null while it does not read as one. */
  function integerOf(text: string): number | null {
    return /^-?\d+$/.test(text.trim()) ? Number(text.trim()) : null;
  }

  const invalidIntegers = $derived(
    fields.filter(([name, field]) => typeof field.default === "number" && !Number.isInteger(values[name])),
  );

  async function save(inherit = false) {
    if (!edit || saving || (!inherit && invalidIntegers.length > 0)) return;
    saving = true;
    error = null;
    saved = false;
    const submitted = edits;
    const before = edit;
    const { request, draft } = inherit ? prepareReset(before) : prepareSave(before);
    edit = draft;
    const sentFrom = opened;
    // A read still in flight predates this save and must not replace its
    // answer; one started while it runs may be answered on either side of it.
    // Either is read again once the save settles, so the form ends on the
    // values the gateway now resolves.
    const overtaken = readGeneration !== null;
    const generation = ++loadGeneration;
    let reread = overtaken;
    try {
      const stored = await savePluginSettingsSection(plugin, section.name, request, catalogueKey);
      // The answer belongs to the edits the save was sent from.
      if (sentFrom !== opened || !edit) return;
      reread = loadGeneration !== generation;
      loadError = null;
      edit = acceptedSave(edit, stored);
      onsave?.();
      saved = edits === submitted;
    } catch (err: unknown) {
      if (sentFrom !== opened || !edit) return;
      if (err instanceof ApiError) {
        // The gateway refused, so nothing was written. Anything else it
        // answers leaves that unknown, as no answer does.
        if (err.status >= 400 && err.status < 500) edit = refusedSave(before, edit);
        error = err.message;
      } else {
        error = "No answer came back, so these settings may or may not have been saved. "
          + "Your edits are still here. Save again to be sure of them.";
      }
      reread &&= loadGeneration === generation;
    } finally {
      saving = false;
    }
    if (reread) load(pluginName, sectionName, catalogueKey, false);
  }
</script>

<form
  class="settings-section"
  aria-label={heading}
  onsubmit={(event) => {
    event.preventDefault();
    void save();
  }}
>
  <h3 class:catalogue-key={catalogueKey !== undefined}>{heading}</h3>
  {#if loading}
    <p class="meta" aria-live="polite">Loading settings…</p>
  {:else if revision !== null}
    {#if catalogueKey !== undefined}
      <p class="meta">{overridden ? "Overridden for this model" : "Uses default"}</p>
    {/if}
    {#each fields as [name, field] (name)}
      {#if field.selector}
        <div class="field">
          <label class="key" for={`${id}-${name}`}>{field.label}</label>
          <ChoiceField
            id={`${id}-${name}`}
            label={field.label}
            value={String(values[name])}
            choices={choicesOf(choices, field.selector)}
            known={choices !== null}
            emptyWords={nothingChosen(field.selector)}
            disabled={saving}
            onchange={(chosen) => setValue(name, chosen)}
          />
        </div>
      {:else if typeof field.default === "boolean"}
        <label class="check">
          <input
            type="checkbox"
            checked={values[name] === true}
            onchange={(event) => setValue(name, (event.currentTarget as HTMLInputElement).checked)}
          />
          <span>{field.label}</span>
        </label>
      {:else if typeof field.default === "number"}
        <label class="field">
          <span class="key">{field.label}</span>
          <input
            class="input"
            type="number"
            step="1"
            value={typeof values[name] === "number" ? String(values[name]) : ""}
            aria-invalid={!Number.isInteger(values[name])}
            oninput={(event) => {
              const parsed = integerOf((event.currentTarget as HTMLInputElement).value);
              setValue(name, parsed ?? Number.NaN);
            }}
          />
        </label>
      {:else}
        <label class="field">
          <span class="key">{field.label}</span>
          <input
            class="input"
            type="text"
            value={typeof values[name] === "string" ? values[name] : ""}
            autocomplete="off"
            spellcheck="false"
            oninput={(event) => setValue(name, (event.currentTarget as HTMLInputElement).value)}
          />
        </label>
      {/if}
    {/each}
    {#if invalidIntegers.length > 0}
      <p class="meta warn">{invalidIntegers.map(([, field]) => field.label).join(", ")} must be a whole number.</p>
    {/if}
    <div class="actions">
      <button type="submit" class="btn small primary" disabled={saving || invalidIntegers.length > 0}>
        {saving ? "Saving…" : catalogueKey === undefined ? "Save" : "Save override"}
      </button>
      {#if overridden}
        <button type="button" class="btn small" disabled={saving} onclick={() => void save(true)}>
          Use default
        </button>
      {/if}
      {#if saved}<span class="meta" role="status">Saved for revision {revision}</span>{/if}
    </div>
  {/if}
  {#if loadError}
    <p class="notice error" role="alert"><span>{loadError}</span></p>
  {/if}
  {#if error}
    <p class="notice error" role="alert">
      <span>{error}</span>
      <button type="button" class="btn small" onclick={() => load(plugin, section.name, catalogueKey, true)}>
        {edit && hasEdits(edit) ? "Discard edits and reload" : "Reload"}
      </button>
    </p>
  {/if}
</form>

<style>
  .settings-section {
    display: flex;
    flex-direction: column;
    gap: var(--space-3);
    padding: var(--space-3) 0;
    border-bottom: var(--rule);
  }

  h3 {
    font-size: var(--font-body-sm);
    font-weight: 600;
  }

  .catalogue-key {
    font-family: var(--font-mono);
    font-weight: 500;
  }

  .field {
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
  }

  .field .input {
    max-width: 30rem;
  }

  .key,
  .meta {
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .meta.warn {
    color: var(--error);
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-3);
    align-items: center;
  }
</style>
