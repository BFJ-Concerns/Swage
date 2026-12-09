<!--
  One settings section a plugin declares: each field drawn by the type of its
  declared default (text, a checkbox, a whole number), read from the gateway
  for the revision serving and saved back as the whole section against that
  revision. A save the gateway refuses — a value outside the declaration, or
  a revision that no longer serves — says why and keeps the edits. An edit
  made while a save is in flight is kept rather than replaced by the values
  that save stored. A form for one catalogue key shows the values the
  gateway resolves for it, read again whenever `refresh` changes, since a
  saved default reaches each field the key does not override.
-->
<script lang="ts">
  import { untrack } from "svelte";
  import { getPluginSettingsSection, savePluginSettingsSection } from "../api/plugins";
  import type { PluginSettingsSection } from "../protocol/PluginSettingsSection";
  import type { PluginSettingValue } from "../protocol/PluginSettingValue";

  interface Props {
    plugin: string;
    section: PluginSettingsSection;
    catalogueKey?: string;
    heading?: string;
    refresh?: number;
    onsave?: () => void;
  }

  let { plugin, section, catalogueKey, heading = section.label, refresh = 0, onsave }: Props = $props();
  let revision = $state<number | null>(null);
  let storedValues = $state<Record<string, PluginSettingValue>>({});
  let overridden = $state<boolean | undefined>();
  // Only the fields the person edited, shown over the values last read.
  let draft = $state<Record<string, PluginSettingValue> | null>(null);
  const values = $derived(draft ? { ...storedValues, ...draft } : storedValues);
  let loading = $state(true);
  let saving = $state(false);
  let loadError = $state<string | null>(null);
  let error = $state<string | null>(null);
  let saved = $state(false);
  let loadGeneration = 0;
  // The read still in flight, if any.
  let readGeneration: number | null = null;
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
      loading = true;
      error = null;
      loadError = null;
      saved = false;
      revision = null;
      draft = null;
    }
    void getPluginSettingsSection(name, requested, key)
      .then((loaded) => {
        if (generation !== loadGeneration) return;
        loadError = null;
        revision = loaded.revision;
        storedValues = { ...loaded.values };
        overridden = loaded.overridden ?? undefined;
      })
      .catch((err: unknown) => {
        if (generation !== loadGeneration) return;
        loadError = err instanceof Error ? err.message : "Failed to load the plugin's settings.";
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
    draft = { ...draft, [field]: value };
    edits += 1;
    saved = false;
  }

  /** A whole-number field's text, or null while it does not read as one. */
  function integerOf(text: string): number | null {
    return /^-?\d+$/.test(text.trim()) ? Number(text.trim()) : null;
  }

  const invalidIntegers = $derived(
    fields.filter(([name, field]) => typeof field.default === "number" && !Number.isInteger(values[name])),
  );

  async function save(inherit = false) {
    if (revision === null || saving || (!inherit && invalidIntegers.length > 0)) return;
    saving = true;
    error = null;
    saved = false;
    const submitted = edits;
    // A read still in flight predates this save and must not replace its
    // answer; one started while it runs may be answered on either side of it.
    // Either is read again once the save settles, so the form ends on the
    // values the gateway now resolves.
    const overtaken = readGeneration !== null;
    const generation = ++loadGeneration;
    let reread = overtaken;
    try {
      const stored = await savePluginSettingsSection(
        plugin, section.name, { revision, values: inherit ? null : values }, catalogueKey,
      );
      reread = loadGeneration !== generation;
      loadError = null;
      revision = stored.revision;
      storedValues = { ...stored.values };
      overridden = stored.overridden ?? undefined;
      onsave?.();
      if (edits === submitted) {
        draft = null;
        saved = true;
      }
    } catch (err: unknown) {
      error = err instanceof Error ? err.message : "Failed to save the plugin's settings.";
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
    <p class="meta">Loading…</p>
  {:else if revision !== null}
    {#if catalogueKey !== undefined}
      <p class="meta">{overridden ? "Overrides default" : "Uses default"}</p>
    {/if}
    {#each fields as [name, field] (name)}
      {#if typeof field.default === "boolean"}
        <label class="opt">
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
      <button type="submit" class="btn" disabled={saving || invalidIntegers.length > 0}>
        {saving ? "Saving…" : catalogueKey === undefined ? "Save" : "Save override"}
      </button>
      {#if overridden}
        <button type="button" class="btn secondary" disabled={saving} onclick={() => void save(true)}>
          Use default
        </button>
      {/if}
      {#if saved}<span class="meta" role="status">Saved for revision {revision}</span>{/if}
    </div>
  {/if}
  {#if loadError}
    <p class="error" role="alert">{loadError}</p>
  {/if}
  {#if error}
    <p class="error" role="alert">{error}</p>
  {/if}
</form>

<style>
  .settings-section { display: flex; flex-direction: column; gap: 10px; padding: 12px 0; border-bottom: 1px solid var(--ink); }
  h3 { margin: 0; font-family: var(--font-mono); font-size: 11px; font-weight: 400; letter-spacing: .12em; text-transform: uppercase; }
  .catalogue-key { text-transform: none; }
  .field { display: flex; flex-direction: column; gap: 6px; }
  .field input { font: inherit; padding: 8px 10px; border: 1px solid var(--ink); background: var(--paper); color: var(--ink); }
  .key, .meta { font-family: var(--font-mono); font-size: 10px; letter-spacing: .12em; text-transform: uppercase; }
  .meta { margin: 0; }
  .meta.warn { color: var(--accent); }
  .opt { display: flex; gap: 8px; align-items: center; font-size: 13px; }
  .actions { display: flex; flex-wrap: wrap; gap: 12px; align-items: center; }
  .btn { font-family: var(--font-mono); font-size: 11px; letter-spacing: .12em; text-transform: uppercase; padding: 9px 14px; border: 2px solid var(--ink); background: var(--ink); color: var(--paper); cursor: pointer; align-self: flex-start; }
  .btn.secondary { background: var(--paper); color: var(--ink); }
  .btn:disabled { opacity: .5; cursor: default; }
  .error { margin: 0; padding: 12px; border: 2px solid var(--accent); background: var(--ink); color: var(--paper); }
</style>
