<!--
  One page of Settings: its heading, whether its changes are saved, and its
  fields. The route names the page; the shell draws the index of pages beside
  it. Pages that edit the gateway's settings share one working copy here,
  saved a moment after each change, so a field never needs a Save button.
-->
<script lang="ts">
  import "./settings/controls.css";
  import { onDestroy, onMount, setContext, tick, untrack } from "svelte";
  import { providerKeyChoice, type KeyReviewReason } from "./settings/provider-endpoint";
  import { ROW_EDITS, type RowEdits } from "./settings/row-edits";
  import { ApiError } from "../api/error";
  import { fetchSettings, fetchSettingsChoices, saveSettings } from "../api/settings";
  import type { SettingsChoicesResponse } from "../settings-choices";
  import { restartAndWait } from "../gateway-restart";
  import SecuritySettingsPanel from "./settings/SecuritySettingsPanel.svelte";
  import AutomationSettingsPanel, { type RefusedField } from "./settings/AutomationSettingsPanel.svelte";
  import { thresholdRefusal } from "./settings/CompactionSettings.svelte";
  import { BundleRules, bundleToolNames } from "../bundle-rules";
  import { runtimeFieldRefusals, runtimeSections, runtimeSettingsForSave } from "../runtime-settings";
  import { modelsWithRefusedNames } from "../model-names";
  import { listed } from "../utils/listed";
  import AgentDefinitionsPanel from "./AgentDefinitionsPanel.svelte";
  import ChannelsPanel from "./ChannelsPanel.svelte";
  import CommandsPanel from "./CommandsPanel.svelte";
  import AccessibilitySettingsPanel from "./settings/AccessibilitySettingsPanel.svelte";
  import AppearanceSettingsPanel from "./settings/AppearanceSettingsPanel.svelte";
  import DevicesPanel from "./DevicesPanel.svelte";
  import GenerationSettingsPanel from "./settings/GenerationSettingsPanel.svelte";
  import ProviderSettingsPanel from "./settings/ProviderSettingsPanel.svelte";
  import LoginsPanel from "./settings/LoginsPanel.svelte";
  import RecoverySettingsPanel from "./settings/RecoverySettingsPanel.svelte";
  import MemoryPanel from "./MemoryPanel.svelte";
  import PluginsPanel from "./PluginsPanel.svelte";
  import TurnGraphPanel from "./TurnGraphPanel.svelte";
  import type { MemoryPageAddress, SettingsTab } from "../router";
  import { settingsPage } from "../settings-pages";
  import SkillsPanel from "./SkillsPanel.svelte";
  import VoiceSettingsPanel from "./settings/VoiceSettingsPanel.svelte";
  import type { GenerationPresetConfig, SettingsPayload, SettingsResponse, Topic } from "../types";

  interface Props {
    general?: Topic | null;
    active?: boolean;
    // Keep the save and its draft mounted when the Settings route leaves.
    retainDraft?: boolean;
    tab?: SettingsTab;
    topicId?: string | null;
    topics?: Topic[];
    // The memory page a notice link names, opened on the memory tab.
    memoryPage?: MemoryPageAddress | null;
    // The provider a failed turn's link names, brought into view on Providers.
    provider?: string | null;
    settingsRevision?: number;
    onSettingsSaved?: () => void | Promise<void>;
    onNavigate?: (path: string) => void;
  }

  let {
    active = true,
    retainDraft = $bindable(false),
    tab = "providers",
    topicId = null,
    topics = [],
    general = null,
    memoryPage = null,
    provider = null,
    settingsRevision = 0,
    onSettingsSaved,
    onNavigate,
  }: Props = $props();

  // settings is the working copy the panels edit. A save sends the fields a
  // save takes, built from it; the answer marks what was sent as saved and
  // leaves whatever was typed meanwhile as typed. saved is the gateway's last
  // answer: a field the page refuses is sent as it stands there, and a save
  // goes with it as the reading its edits are measured against.
  let settings = $state<SettingsResponse | null>(null);
  let saved = $state<SettingsResponse | null>(null);
  // Which bundle each tool rule was written for. It outlives the Tools tab.
  const bundleRules = new BundleRules(() => untrack(() => bundleToolNames(choices)));
  let savedRequest = $state("");
  let isPersisting = $state(false);
  let failedSave = $state<{ draft: string; message: string } | null>(null);
  const saveFailed = $derived(failedSave !== null);

  const refusals = $derived(settings && saved ? fieldRefusals(settings, saved) : {});
  // A save request as a comparable string: the same values give the same
  // string whatever order their fields arrived in, so an answer whose rows
  // the gateway serialises in its own field order is not an unsaved edit.
  function requestKey(value: unknown): string {
    return JSON.stringify(value, (_key, field: unknown) => field && typeof field === "object" && !Array.isArray(field)
      ? Object.fromEntries(Object.entries(field).sort(([a], [b]) => a < b ? -1 : a > b ? 1 : 0))
      : field);
  }

  const pendingRequest = $derived(settings && saved ? requestKey(saveRequest(settings, saved)) : "");
  const editsPending = $derived(pendingRequest !== "" && pendingRequest !== savedRequest);
  // Preset metadata text that does not parse as JSON, by preset: held here
  // so it outlives the Generation page and counts toward what is not saved.
  let metadataDrafts = $state<Record<string, string>>({});
  // Unfinished or invalid provider base URL text, by provider, held the same way.
  let baseUrlDrafts = $state<Record<string, string>>({});
  const rowLabels = { providers: "Provider", models: "Model", generation_presets: "Preset", bundles: "Bundle" };
  type Group = keyof typeof rowLabels;
  type Conflict = { group: Group; id: string };
  let conflicts = $state<Conflict[]>([]);
  // Models nothing here changed, kept for a provider removed elsewhere.
  let modelsToRestore = $state<string[]>([]);
  // The preset each model held here was given, where that preset has gone.
  let presetsLost = $state<Record<string, string>>({});
  // How often a provider saved elsewhere has taken the place of a draft.
  let providerReplacements = $state<Record<string, number>>({});
  const edits = $state<RowEdits>({
    efforts: {}, manualModels: {}, bundleNames: {},
    bundleHeld: name => conflicts.some(row => row.group === "bundles" && row.id === name),
    discardBundle: name => discardHeld("bundles", name),
  });
  setContext(ROW_EDITS, edits);
  const unfinishedRows = $derived(Object.keys(edits.efforts).length > 0 || Object.values(edits.manualModels).some(Boolean));
  const heldPresets = $derived(new Set(conflicts.filter(row => row.group === "generation_presets").map(row => row.id)));
  const heldProviders = $derived(new Set(conflicts.filter(row => row.group === "providers").map(row => row.id)));

  // Why this connection needs confirmation before it can save.
  let keysAwaitingReview = $state<Record<string, KeyReviewReason>>({});
  function reviewKey(id: string, use: boolean): void {
    if (!settings || !saved) return;
    if (!use && !saved.providers[id]) {
      settleDraft({ group: "providers", id }, false);
      return;
    }
    if (!use) {
      // Restoring only the key would send it to any address edited here.
      Object.assign(settings.providers[id], connection(saved.providers[id]));
      delete baseUrlDrafts[id];
      delete settings.providers[id].keyBeforePaste;
    }
    delete keysAwaitingReview[id];
  }

  let providerCredentialRevisions = $state<Record<string, number>>({});
  // A refused field is sent as last saved, so the request alone can match
  // what was saved while the field shows an edit that has not been.
  let unreadableNumbers = $state<Record<string, object>>({});
  const refusedEditsShown = $derived(unfinishedRows || conflicts.length > 0 || Object.keys(keysAwaitingReview).length > 0 || Object.keys(unreadableNumbers).length > 0 || Object.keys(refusals).length > 0 || Object.keys(metadataDrafts).length > 0 || Object.keys(baseUrlDrafts).length > 0 || (settings !== null && saved !== null && modelsWithRefusedNames(settings.models, saved.models).length > 0));

  // A number field gives its figure, and a field that finds a choice the
  // text typed in it, when the person leaves it or presses Enter. Until then
  // what was typed is an edit the page has not been given: it counts as
  // unsaved, and is taken when the page or this browser tab is left with
  // the field still in focus, since closing, reloading and Back leave no
  // field.
  let untakenField = $state<HTMLInputElement | null>(null);
  let unsavedLogins = $state(false);
  const loginsShown = $derived(active && tab === "logins" && settings !== null);
  // The field whose typed text the page put back after the gateway's
  // values redrew it (keepTypedText).
  let restoredField: HTMLInputElement | null = null;
  function noteFieldTyped(event: Event): void {
    const field = event.target;
    if (field instanceof HTMLInputElement && (field.type === "number" || "takenOnLeave" in field.dataset)) untakenField = field;
  }
  function noteFieldTaken(event: Event): void {
    const field = untakenField;
    if (event.target !== field || !field) return;
    untakenField = null;
    const restored = field === restoredField;
    restoredField = null;
    // A browser can hold back the change event of a field whose text a
    // script set while it was in focus. Leaving such a field still gives
    // what was typed in it.
    if ((restored || field.validity.badInput) && event.type === "focusout") field.dispatchEvent(new Event("change", { bubbles: true }));
  }
  // Taking the gateway's values into the working copy redraws each field
  // whose value they change, and a field the person is still typing in
  // would lose what was typed, which the page has not been given yet.
  // That text is put back once the page has redrawn. It is taken when the
  // person leaves the field, as their change, made after the other.
  function keepTypedText(adopt: () => void): void {
    const field = untakenField;
    const typed = field?.value ?? "";
    const unreadable = field?.validity.badInput;
    adopt();
    if (!field || unreadable) return;
    void tick().then(() => {
      if (field !== untakenField || !field.isConnected || field.value === typed) return;
      field.value = typed;
      restoredField = field;
    });
  }
  function takeTypedField(): void {
    const field = untakenField;
    if (!field) return;
    untakenField = null;
    restoredField = null;
    // What leaving the field would have raised.
    field.dispatchEvent(new Event("change", { bubbles: true }));
  }
  // Another Settings page, or another place, takes the field off the
  // screen: what was typed is taken first, while the field is still there.
  $effect.pre(() => {
    void tab;
    void active;
    untrack(takeTypedField);
  });

  function warnBeforeUnload(event: BeforeUnloadEvent): void {
    takeTypedField();
    if (!editsPending && !isPersisting && !refusedEditsShown && !unsavedLogins) return;
    event.preventDefault();
    event.returnValue = "";
  }

  let destroyed = false;
  onDestroy(() => {
    destroyed = true;
    window.clearTimeout(refreshRetry);
    if (editsPending && !isPersisting && !saveFailed) void persist();
  });

  let ruleChanges = $state<string[]>([]);
  let status = $state("");
  let saveSucceeded = $state(false);
  $effect(() => {
    if (!saveSucceeded || !status) return;
    const timer = window.setTimeout(() => {
      status = "";
      saveSucceeded = false;
    }, 4000);
    return () => window.clearTimeout(timer);
  });
  let error = $state<string | null>(null);

  // What the installation offers for the settings that name one of its own
  // things. It is read again whenever the gateway's answer changes, since a
  // save can change what is offered: a switched-on model, or the voice
  // provider whose models are listed. Until a reading arrives the pickers
  // offer what the last one held.
  let choices = $state<SettingsChoicesResponse | null>(null);
  let choicesProblem = $state<string | null>(null);
  let choicesCurrent = $state(false);
  let choicesReading = 0;
  function readChoices(): void {
    if (destroyed) return;
    choicesCurrent = false;
    const reading = ++choicesReading;
    void fetchSettingsChoices().then((offered) => {
      if (destroyed || reading !== choicesReading) return;
      choices = offered;
      choicesCurrent = true;
      choicesProblem = null;
    }).catch((err: unknown) => {
      if (destroyed || reading !== choicesReading) return;
      choicesProblem = err instanceof Error ? err.message : "The gateway did not answer.";
    });
  }
  $effect(() => {
    if (!saved) return;
    untrack(readChoices);
  });

  onMount(async () => {
    try {
      const loaded = await fetchSettings();
      saved = structuredClone(loaded);
      settings = loaded;
      bundleRules.adopt(loaded.tools, Object.keys(loaded.tools.bundles));
      savedRequest = requestKey(saveRequest(loaded, loaded));
    } catch (err) {
      error = err instanceof Error ? err.message : "Could not load settings.";
    }
  });

  // A preset holds a parameter wherever the gateway finds one set: a token
  // limit of 0 and metadata of false are values, not absences.
  function presetIsEmpty(preset: GenerationPresetConfig): boolean {
    return nullableNumber(preset.max_tokens) == null
      && nullableNumber(preset.temperature) == null
      && (preset.stop_sequences ?? []).length === 0
      && preset.metadata === undefined;
  }

  // The gateway takes a token limit as an unsigned 32-bit whole number.
  const MAX_PRESET_TOKENS = 4_294_967_295;
  function presetTokensRefused(preset: GenerationPresetConfig): boolean {
    const tokens = nullableNumber(preset.max_tokens);
    return tokens != null && !(Number.isInteger(tokens) && tokens >= 0 && tokens <= MAX_PRESET_TOKENS);
  }

  // A preset left holding nothing is refused, so clearing one does not save
  // as an empty preset; one the gateway already holds empty is what it
  // holds, and is sent back as it is.
  function presetEmptied(id: string, preset: GenerationPresetConfig, last: SettingsResponse): boolean {
    const held = last.generation_presets[id];
    return presetIsEmpty(preset) && !(held && presetIsEmpty(held));
  }

  // A preset the page will not send as it stands: unnamed, emptied, or with
  // a token limit the gateway refuses.
  function presetRefused(id: string, preset: GenerationPresetConfig, last: SettingsResponse): boolean {
    return !id.trim() || presetEmptied(id, preset, last) || presetTokensRefused(preset);
  }

  // <input type="number"> coerces to "" when emptied — Svelte's bind:value
  // gives us NaN. Coerce back to null so the JSON payload matches the schema.
  function nullableNumber(value: number | null | undefined): number | null {
    if (value === null || value === undefined) return null;
    return Number.isFinite(value) ? value : null;
  }

  function presetWithSavedMetadata(id: string, preset: GenerationPresetConfig, last: SettingsResponse): GenerationPresetConfig {
    if (!(id in metadataDrafts)) return preset;
    return { ...preset, metadata: last.generation_presets[id]?.metadata };
  }

  // The values the page refuses to send, each with what it says beside its
  // field. A refused field is sent as it was last saved, so it never blocks
  // a save of anything else.
  function fieldRefusals(current: SettingsResponse, last: SettingsResponse): Partial<Record<RefusedField, string>> {
    const found: Partial<Record<RefusedField, string>> = runtimeFieldRefusals(current);
    const thresholdProblem = thresholdRefusal(current.context.compaction_threshold);
    if (thresholdProblem) found["context.compaction_threshold"] = thresholdProblem;
    // A refused preset the gateway holds is sent as it holds it; one it does
    // not hold yet is left out of the save altogether.
    const held = (id: string) => Boolean(last.generation_presets[id]);
    const fate = (ids: string[], kept: boolean) => kept ? (ids.length === 1 ? "it stays as last saved" : "they stay as last saved") : (ids.length === 1 ? "it is not saved" : "they are not saved");
    const named = (ids: string[]) => `${ids.length === 1 ? "Preset" : "Presets"} ${ids.join(", ")}`;
    const presetRefusals: string[] = [];
    const emptied = Object.entries(current.generation_presets)
      .filter(([id, preset]) => id.trim() && presetEmptied(id, presetWithSavedMetadata(id, preset, last), last))
      .map(([id]) => id);
    for (const kept of [true, false]) {
      const ids = emptied.filter((id) => held(id) === kept);
      if (ids.length > 0) presetRefusals.push(`${named(ids)} ${ids.length === 1 ? "holds" : "hold"} no parameter, so ${fate(ids, kept)}: give ${ids.length === 1 ? "it" : "each"} one, or delete ${ids.length === 1 ? "it" : "them"}.`);
    }
    const badTokens = Object.entries(current.generation_presets).filter(([id, preset]) => id.trim() && presetTokensRefused(preset)).map(([id]) => id);
    for (const kept of [true, false]) {
      const ids = badTokens.filter((id) => held(id) === kept);
      if (ids.length > 0) presetRefusals.push(`Max tokens must be a whole number from 0 to ${MAX_PRESET_TOKENS}, so ${named(ids).toLowerCase()} ${kept ? (ids.length === 1 ? "stays" : "stay") + " as last saved" : (ids.length === 1 ? "is" : "are") + " not saved"}.`);
    }
    const waiting = Object.entries(current.models)
      .map(([id, model]) => [id, model.generation_preset] as const)
      .filter(([id, binding]) => binding && last.models[id]?.generation_preset !== binding && presetWaits(binding, current, last));
    for (const [id, binding] of waiting) presetRefusals.push(`Model ${id} takes preset ${binding} once that preset saves.`);
    if (presetRefusals.length > 0) found.generation_presets = presetRefusals.join(" ");
    const search = current.tools.search;
    if (search != null && !search.base_url.trim()) found["tools.search"] = "Search changes wait until the base URL is filled.";
    return found;
  }

  // Whether what the page shows of a preset is not yet what a save sends,
  // a number half typed or unreadable in its field included.
  function presetWaits(id: string, current: SettingsResponse, last: SettingsResponse): boolean {
    const preset = current.generation_presets[id];
    return Boolean(preset) && (id in metadataDrafts || id in unreadableNumbers || untakenField?.dataset.preset === id || presetRefused(id, preset, last));
  }

  function presetsForSave(current: SettingsResponse, last: SettingsResponse): SettingsPayload["generation_presets"] {
    const presets: SettingsPayload["generation_presets"] = {};
    for (const [id, draft] of Object.entries(current.generation_presets)) {
      const preset = presetWithSavedMetadata(id, draft, last);
      if (!presetRefused(id, preset, last)) {
        presets[id] = { ...preset, max_tokens: nullableNumber(preset.max_tokens), temperature: nullableNumber(preset.temperature) };
      } else if (last.generation_presets[id]) {
        presets[id] = last.generation_presets[id];
      }
    }
    return presets;
  }

  // A model newly bound to a preset the save withholds is sent with the
  // binding it was last saved with, until that preset saves as it is shown:
  // a saved preset of the same name holds other parameters. Deleting the
  // preset it was saved with clears its binding in the same request.
  function modelsForSave(current: SettingsResponse, last: SettingsResponse, presets: SettingsPayload["generation_presets"]): SettingsPayload["models"] {
    const models: SettingsPayload["models"] = {};
    // A name another model has is refused where it is typed: the model is
    // sent with the names it had at the last save.
    const refusedNames = new Set(modelsWithRefusedNames(current.models, last.models));
    for (const [id, edited] of Object.entries(current.models)) {
      const model = refusedNames.has(id) ? { ...edited, aliases: last.models[id]?.aliases ?? [] } : edited;
      const binding = model.generation_preset;
      const ready = !binding || (presets[binding]
        && (last.models[id]?.generation_preset === binding || !presetWaits(binding, current, last)));
      if (ready) {
        models[id] = model;
        continue;
      }
      const previous = last.models[id]?.generation_preset;
      const removed = previous && last.generation_presets[previous] && !presets[previous];
      models[id] = { ...model, generation_preset: removed ? null : previous ?? null };
    }
    return models;
  }

  type Providers = SettingsResponse["providers"];
  function credential(provider?: Providers[string]) {
    return { ...providerKeyChoice(provider), api_key: provider?.api_key };
  }

  function destinationChanged(before: Providers[string], row: Providers[string]): boolean {
    return (before.base_url ?? null) !== (row.base_url ?? null) || before.protocol !== row.protocol
      || (before.adapter ?? null) !== (row.adapter ?? null);
  }

  function connection(provider: Providers[string]) {
    return {
      protocol: provider.protocol,
      base_url: provider.base_url,
      adapter: provider.adapter,
      api: provider.api,
      ...credential(provider),
    };
  }

  function connectionForSave(id: string, provider: Providers[string], last?: Providers[string]) {
    if (keysAwaitingReview[id] && last) return connection(last);
    const fields = connection(provider);
    if (id in baseUrlDrafts) {
      if (last) fields.base_url = last.base_url;
      Object.assign(fields, credential(last));
    } else if (fields.api_key && fields.api_key_secret_ref !== last?.api_key_secret_ref) {
      // A new provider can keep a selection behind a paste for cancellation.
      // Never ask the gateway to replace that selected key with the paste.
      fields.api_key_secret_ref = null;
    }
    return fields;
  }

  function providersForSave(current: SettingsResponse, last: SettingsResponse): SettingsPayload["providers"] {
    const providers: SettingsPayload["providers"] = {};
    for (const [id, provider] of Object.entries(current.providers)) {
      if (keysAwaitingReview[id] && !last.providers[id]) continue;
      providers[id] = {
        display_name: provider.display_name,
        worker_staleness_threshold_ms: provider.worker_staleness_threshold_ms,
        ...connectionForSave(id, provider, last.providers[id]),
        command: provider.command,
        state_dir: provider.state_dir,
        program_setup: provider.program_setup,
        plaintext_credentials: provider.plaintext_credentials,
      };
    }
    return providers;
  }

  // Refused fields are sent as they stood at the last save.
  function saveRequest(current: SettingsResponse, last: SettingsResponse): SettingsPayload {
    current = sendable(current, last);
    const refused = fieldRefusals(current, last);
    const presets = presetsForSave(current, last);
    return JSON.parse(JSON.stringify({
      default_provider: current.default_provider,
      providers: providersForSave(current, last),
      default_model: current.default_model,
      default_model_automatic: current.default_model_automatic,
      light_model: current.light_model ?? "",
      models: modelsForSave(current, last, presets),
      generation_presets: presets,
      ...runtimeSettingsForSave(current, last, refused),
    } satisfies SettingsPayload)) as SettingsPayload;
  }

  // A default the draft no longer offers is left for the gateway to settle
  // from what is offered. The default provider is the owner's setting, set
  // only where the owner picks a default; it is cleared only once its
  // provider is gone.
  function normaliseDefaultModel(): void {
    if (!settings) return;
    const current = settings.models[settings.default_model];
    if (settings.default_model && (!current || current.offered === false)) settings.default_model_automatic = true;
    if (!settings.providers[settings.default_provider]) settings.default_provider = "";
  }

  type ModelCatalogue = Pick<SettingsResponse, "models" | "generation_presets" | "default_model" | "default_provider"> & { default_model_automatic?: boolean | null; light_model?: string | null };

  function adoptCatalogue(draft: ModelCatalogue, baseline: ModelCatalogue, live: ModelCatalogue): void {
    draft.models = adoptRows(draft.models, baseline.models, live.models);
    draft.generation_presets = adoptRows(draft.generation_presets, baseline.generation_presets, live.generation_presets);
    if (draft.default_model === baseline.default_model
      && !!draft.default_model_automatic === !!baseline.default_model_automatic
      && draft.default_provider === baseline.default_provider) {
      draft.default_model = live.default_model;
      draft.default_model_automatic = live.default_model_automatic;
      draft.default_provider = live.default_provider;
    }
    if ((draft.light_model ?? "") === (baseline.light_model ?? "")) draft.light_model = live.light_model ?? "";
  }

  // A section can contain several independent edits inside the same
  // table, for example changes to two different tool bundles.
  function adoptFields(edited: object, original: object, current: object, path?: string): object {
    const next = { ...current } as Record<string, unknown>;
    const fields = original as Record<string, unknown>;
    for (const key of Object.keys(original)) {
      // A withheld connection can have an explicit undefined for a
      // field the draft omitted. Neither is a deletion of a returned null.
      if (!Object.hasOwn(edited, key) && fields[key] !== undefined) delete next[key];
    }
    const table = (value: unknown): value is object =>
      value !== null && typeof value === "object" && !Array.isArray(value);
    for (const [key, value] of Object.entries(edited)) {
      const before = fields[key];
      if (requestKey(value) === requestKey(before)) continue;
      const live = next[key];
      // Runtime pickers edit membership. Keep additions and removals
      // made elsewhere when adopting a refresh or a save response.
      const field = path === undefined ? undefined : path ? `${path}.${key}` : key;
      const members = path === "tools.bundles" || field === "tools.allow" || field === "tools.deny"
        || field === "tools.browser.allow_hosts" || field === "connections.old_servers"
        || field === "attachments.accepted_schemes";
      if (members && Array.isArray(value) && Array.isArray(live)
        && (before === undefined || Array.isArray(before)) && requestKey(live) !== requestKey(before)) {
        const original = new Set(before ?? []);
        const local = new Set(value);
        const combined = new Set(live.filter(item => !original.has(item) || local.has(item)));
        for (const item of value) if (!original.has(item)) combined.add(item);
        next[key] = [...combined];
        continue;
      }
      // A model's effort control and its levels or budget are one choice.
      next[key] = key !== "metadata" && key !== "effort" && table(value) && table(before) && table(live)
        ? adoptFields(value, before, live, field) : value;
    }
    return next;
  }

  function adoptRows<Row extends object>(
    draft: Record<string, Row>,
    baseline: Record<string, Row>,
    live: Record<string, Row>,
  ): Record<string, Row> {
    const rows = { ...live };
    for (const id of Object.keys(baseline)) {
      if (!(id in draft)) delete rows[id];
    }
    for (const [id, edited] of Object.entries(draft)) {
      const original = baseline[id];
      if (!original) {
        rows[id] = edited;
        continue;
      }
      if (requestKey(edited) === requestKey(original)) continue;
      rows[id] = adoptFields(edited, original, rows[id] ?? original) as Row;
    }
    return rows;
  }

  // A refresh or an unrelated save can bring either half of a connection
  // from another window. Keep the pair out of autosave in either order.
  function adoptProviders(draft: Providers, baseline: Providers, live: Providers): Providers {
    const rows = adoptRows(draft, baseline, live);
    for (const [id, edited] of Object.entries(draft)) {
      const before = baseline[id];
      const current = live[id];
      if (heldProviders.has(id)) {
        // Freeze the last choice before this provider disappeared. A
        // later row under the same name belongs to another connection.
        if (edited.api_key) edited.keyBeforePaste ??= providerKeyChoice(before);
        continue;
      }
      if (!before || !current || !rows[id]) continue;
      const localKey = requestKey(credential(edited)) !== requestKey(credential(before));
      const incomingKey = (current.api_key_secret_ref || current.api_key_env) && (
        current.api_key_secret_ref !== before.api_key_secret_ref || current.api_key_env !== before.api_key_env
        || current.key_updated_at !== before.key_updated_at
      );
      // A focused field has not put its address on the row yet.
      const moving = destinationChanged(before, edited) || id in baseUrlDrafts;
      if (localKey) Object.assign(rows[id], credential(edited));
      if (localKey && destinationChanged(before, current)) keysAwaitingReview[id] = "address";
      else if (moving && incomingKey) keysAwaitingReview[id] = "key";
    }
    return rows;
  }

  let deferredBundles = $state<SettingsResponse["tools"]["bundles"] | null>(null);

  // A removal (including the old name in a rename) takes the whole
  // bundle. Keep the original reading for the gateway's conflict check
  // if someone changed its members or took its new name meanwhile.
  function keepBundleReading(draft: SettingsResponse, read: SettingsResponse, live: SettingsResponse, sentRules?: BundleRules): SettingsResponse {
    const original = read.tools.bundles;
    const edited = draft.tools.bundles;
    const current = live.tools.bundles;
    const removed = Object.keys(original).filter(name => !Object.hasOwn(edited, name));
    const conflicts = removed.filter(name => requestKey(current[name]) !== requestKey(original[name]));
    // A bundle started here under a name taken since is no part of a
    // removal: the person is asked which of the two to keep.
    conflicts.push(...Object.keys(edited).filter(name => !Object.hasOwn(original, name) && Object.hasOwn(current, name)
      && removed.includes(bundleRules.savedName(name, sentRules) ?? "")));
    deferredBundles = conflicts.length ? current : null;
    if (!conflicts.length) return live;
    const bundles = { ...current };
    for (const name of conflicts) {
      if (Object.hasOwn(original, name)) bundles[name] = original[name];
      else delete bundles[name];
    }
    return { ...live, tools: { ...live.tools, bundles } };
  }

  // Once the rename or removal is undone, show the latest membership
  // and count it as already saved, even if no more refreshes arrive.
  $effect.pre(() => {
    if (!deferredBundles || !settings || !saved) return;
    const read = saved;
    const draft = settings;
    if (Object.keys(read.tools.bundles).some(name => !Object.hasOwn(draft.tools.bundles, name))) return;
    const live = { ...read, tools: { ...read.tools, bundles: deferredBundles } };
    untrack(() => keepRowDrafts(draft, read, live, () => adoptRuntime(draft, read, live)));
    saved = live;
    deferredBundles = null;
    const previous = JSON.parse(savedRequest) as SettingsPayload;
    Object.assign(previous, runtimeSettingsForSave(live, live, {}));
    savedRequest = requestKey(previous);
  });

  // Take the live value of each runtime setting the draft leaves as the
  // baseline had it, and keep each one edited since.
  function adoptRuntime(draft: SettingsResponse, read: SettingsResponse, live: SettingsResponse, baseline = runtimeSections(read)): void {
    Object.assign(draft, adoptFields(runtimeSections(draft), baseline, runtimeSections(live), ""));
  }

  // Leave out each runtime section nothing here changed, and send each of
  // the others with the section as this page last read it. The gateway
  // keeps a section a save does not name, and of a section sent with its
  // reading it changes only the settings that differ from the reading. So
  // a setting an agent, another page or another browser changed since this
  // page read it is not sent back as it was, whether or not its section
  // holds an edit made here.
  function withoutUnchangedSettings(request: SettingsPayload, last: SettingsResponse): SettingsPayload {
    const read: Record<string, unknown> = runtimeSettingsForSave(last, last, {});
    const unchanged = Object.keys(read)
      .filter((section) => requestKey(read[section]) === requestKey(request[section as keyof SettingsPayload]));
    const sent = Object.fromEntries(Object.entries(request).filter(([name]) => !unchanged.includes(name))) as SettingsPayload;
    const baseline = Object.fromEntries(Object.entries(read).filter(([section]) => !unchanged.includes(section)));
    if (Object.keys(baseline).length === 0) return sent;
    return { ...sent, runtime_baseline: JSON.parse(JSON.stringify(baseline)) as SettingsPayload["runtime_baseline"] };
  }

  function rowsOf(page: SettingsResponse, group: Group): Record<string, object> {
    return group === "bundles" ? page.tools.bundles : page[group];
  }

  // Keep the draft in its own editor. Never turn an edit into a creation
  // or a creation into an overwrite just because the reading changed.
  function keepRowDrafts(draft: SettingsResponse, read: SettingsResponse, live: SettingsResponse, adopt: () => void, sentRules?: BundleRules): void {
    // A model's editor lives inside its provider. Keep that editor
    // available when both rows disappeared together.
    const editingModel = (id: string) => !!edits.efforts[id] || untakenField?.dataset.model === id;
    const editingBundle = untakenField?.closest<HTMLElement>("[data-bundle]")?.dataset.bundle;
    const parents = new Set(Object.entries(draft.models)
      .filter(([id, model]) => !live.models[id] && (editingModel(id) || requestKey(model) !== requestKey(read.models[id])))
      .map(([, model]) => model.provider_id));
    const held: Conflict[] = [];
    const restore: (() => void)[] = [];
    const lost: string[] = [];
    for (const group of Object.keys(rowLabels) as Group[]) {
      const before = rowsOf(read, group);
      const current = rowsOf(live, group);
      const outstanding = new Set(conflicts.filter(row => row.group === group).map(row => row.id));
      for (const [id, value] of Object.entries(rowsOf(draft, group))) {
        if (!outstanding.has(id)) {
          if (Object.hasOwn(before, id) === Object.hasOwn(current, id)) continue;
          const typing = (group === "providers" && (id in baseUrlDrafts || keysAwaitingReview[id] || edits.manualModels[id] || parents.has(id)))
            || (group === "models" && editingModel(id))
            || (group === "bundles" && editingBundle === id)
            || (group === "generation_presets" && (id in metadataDrafts || untakenField?.dataset.preset === id));
          if (!typing && [before[id], current[id]].some(row => requestKey(row) === requestKey(value))) continue;
        }
        held.push({ group, id });
        restore.push(() => { rowsOf(draft, group)[id] = value; });
      }
    }
    // A provider held after its removal keeps the models that went with
    // it, so restoring it brings them back. Its listing brings back its own.
    for (const [id, model] of Object.entries(draft.models)) {
      const parent = model.provider_id;
      if (Object.hasOwn(live.models, id) || model.from_listing || live.providers[parent]
        || !held.some(row => row.group === "providers" && row.id === parent)
        || held.some(row => row.group === "models" && row.id === id)) continue;
      if (Object.hasOwn(read.models, id)) lost.push(id);
      restore.push(() => { draft.models[id] = model; });
    }
    modelsToRestore = [...new Set([...modelsToRestore, ...lost])].filter(id => draft.models[id]);
    conflicts = held;
    adopt();
    for (const putBack of restore) putBack();
    releaseMissingPresets(draft, live);
    const heldBundles = new Set(held.filter(row => row.group === "bundles").map(row => row.id));
    bundleRules.adopt(live.tools, Object.keys(draft.tools.bundles), heldBundles, sentRules);
    Object.assign(draft.tools, bundleRules.lists());
  }

  // A model here can name a preset that has gone. Nobody chose what a later
  // preset of that name holds for it, so it goes back to its saved preset.
  function releaseMissingPresets(draft: SettingsResponse, live: SettingsResponse): void {
    for (const [id, model] of Object.entries(draft.models)) {
      const binding = model.generation_preset;
      const saved = live.models[id]?.generation_preset;
      if (!binding || binding === saved || Object.hasOwn(draft.generation_presets, binding)) continue;
      draft.models[id] = { ...model, generation_preset: saved };
      if (!live.models[id]) presetsLost[id] = binding;
    }
    for (const id of Object.keys(presetsLost)) if (!draft.models[id] || live.models[id]) delete presetsLost[id];
  }

  function takeSavedRow(page: SettingsResponse, last: SettingsResponse, { group, id }: Conflict): void {
    const target = rowsOf(page, group);
    const current = rowsOf(last, group);
    if (Object.hasOwn(current, id)) target[id] = $state.snapshot(current[id]);
    else delete target[id];

    // A reference picked from the draft must not start using different
    // parameters just because another row took the same name.
    if (group === "generation_presets") {
      for (const [key, model] of Object.entries(page.models)) {
        if (model.generation_preset === id) {
          page.models[key] = { ...model, generation_preset: last.models[key]?.generation_preset };
        }
      }
    }
  }

  // Put the saved rows back with everything that hangs on them. A provider
  // brings its models, so none is left to a provider that took its name. A
  // choice of model goes back too where it names a model put back, or was
  // cleared only because the page removed one. Returns the models put back.
  function putBack(page: SettingsResponse, last: SettingsResponse, rows: Conflict[]): Set<string> {
    const providers = new Set(rows.filter(row => row.group === "providers").map(row => row.id));
    const models = new Set(rows.filter(row => row.group === "models").map(row => row.id));
    const ofProvider = (model?: { provider_id: string }) => !!model && providers.has(model.provider_id);
    for (const id of [...Object.keys(page.models), ...Object.keys(last.models)]) {
      if (ofProvider(page.models[id]) || ofProvider(last.models[id])) models.add(id);
    }
    const undone = (chosen?: string | null, was?: string | null) => chosen ? models.has(chosen)
      : !!was && models.has(was) && !page.models[was];
    if (providers.has(page.default_provider) || undone(page.default_model, last.default_model)) {
      page.default_provider = last.default_provider;
      page.default_model = last.default_model;
      page.default_model_automatic = last.default_model_automatic;
    }
    if (undone(page.light_model, last.light_model)) page.light_model = last.light_model;
    for (const row of rows) if (row.group !== "models") takeSavedRow(page, last, row);
    for (const id of models) takeSavedRow(page, last, { group: "models", id });
    return models;
  }

  // The rules as they stand without the bundles waiting for a choice.
  function rulesToSend(): BundleRules {
    const rules = bundleRules.clone();
    for (const row of conflicts) if (row.group === "bundles") rules.discard(row.id);
    return rules;
  }

  // Use the gateway's actual rows for both the request and the copy we
  // compare its reply with. A different edit can save while these wait.
  function sendable(current: SettingsResponse, last: SettingsResponse): SettingsResponse {
    if (!conflicts.length && !Object.keys(keysAwaitingReview).length) return current;
    const page = {
      ...current, models: { ...current.models }, providers: { ...current.providers },
      generation_presets: { ...current.generation_presets },
      tools: { ...current.tools, bundles: { ...current.tools.bundles } },
    };
    // A new provider whose key waits for the person is held as a row
    // taken elsewhere is: nothing of it saves before they answer.
    const unanswered = Object.keys(keysAwaitingReview).filter(id => !last.providers[id]);
    putBack(page, last, [...conflicts, ...unanswered.map(id => ({ group: "providers" as const, id }))]);
    if (conflicts.some(row => row.group === "bundles")) Object.assign(page.tools, rulesToSend().lists());
    return page;
  }

  // Stop an ordinary removal before it changes related rows or defaults.
  function discardHeld(group: Group, id: string): boolean {
    const row = conflicts.find(row => row.group === group && row.id === id);
    if (!row) return false;
    settleDraft(row, false);
    return true;
  }

  function settleDraft(row: Conflict, keep: boolean): void {
    if (!settings || !saved) return;
    const { group, id } = row;
    if (keep && group === "bundles") bundleRules.keep(id);
    if (keep && group === "providers") {
      const draft = settings.providers[id];
      const current = saved.providers[id];
      // The replacement can name the same stored key after its value
      // changed. Reusing the draft address then needs a fresh decision,
      // even if that key is still hidden behind a paste.
      const reference = draft.keyBeforePaste?.api_key_secret_ref ?? draft.api_key_secret_ref;
      if (reference && current?.api_key_secret_ref === reference
        && (destinationChanged(current, draft) || id in baseUrlDrafts)) {
        if (!current.key_updated_at || !draft.key_updated_at) keysAwaitingReview[id] = "unknown-version";
        else if (current.key_updated_at !== draft.key_updated_at) keysAwaitingReview[id] = "key";
      }
    }
    if (!keep) {
      const models = putBack(settings, saved, [row]);
      if (group === "providers" && saved.providers[id]) providerReplacements[id] = (providerReplacements[id] ?? 0) + 1;
      for (const key of models) delete presetsLost[key];
      if (group === "generation_presets") delete metadataDrafts[id];
      for (const key of models) delete edits.efforts[key];
      if (group === "providers") {
        delete baseUrlDrafts[id];
        delete keysAwaitingReview[id];
        delete edits.manualModels[id];
        conflicts = conflicts.filter(other => other.group !== "models" || !models.has(other.id));
      }
      if (group === "bundles") {
        bundleRules.discard(id);
        Object.assign(settings.tools, bundleRules.lists());
        delete edits.bundleNames[id];
      }
    }
    if (group === "providers") {
      const { models } = settings;
      modelsToRestore = modelsToRestore.filter(key => models[key] && models[key].provider_id !== id);
    }
    conflicts = conflicts.filter(other => other.group !== group || other.id !== id);
  }

  // A few names in full, and the rest as a number.
  function someOf(names: string[]): string {
    return names.length > 6 ? `${names.slice(0, 5).join(", ")} and ${names.length - 5} more` : listed(names);
  }

  function addressWords(provider: Providers[string], typed?: string): string {
    return typed?.trim() || provider.base_url || "its service’s usual address";
  }

  function presetWords(preset: GenerationPresetConfig): string {
    const parts: string[] = [];
    if (nullableNumber(preset.max_tokens) != null) parts.push(`max tokens ${preset.max_tokens}`);
    if (nullableNumber(preset.temperature) != null) parts.push(`temperature ${preset.temperature}`);
    if (preset.stop_sequences?.length) parts.push(`stop sequences ${preset.stop_sequences.map(text => JSON.stringify(text)).join(", ")}`);
    if (preset.metadata !== undefined) parts.push(`metadata ${JSON.stringify(preset.metadata)}`);
    return listed(parts) || "no parameter";
  }

  // What a restored model comes back without.
  function presetsMissing(models: string[]): string {
    return models.filter(id => presetsLost[id] && !settings?.models[id]?.generation_preset)
      .map(id => ` Model ${id} comes back without its preset “${presetsLost[id]}”, which was removed too.`).join("");
  }

  // What saving the draft would overwrite, or what restoring it brings back.
  function consequence({ group, id }: Conflict): string {
    if (!settings || !saved) return "";
    if (group === "providers") {
      const draft = settings.providers[id];
      const current = saved.providers[id];
      if (!draft) return "";
      if (current) {
        const models = Object.keys(saved.models).filter(key => saved?.models[key].provider_id === id).sort();
        const theirs = addressWords(current);
        const mine = addressWords(draft, baseUrlDrafts[id]);
        return `The saved provider uses ${theirs}. Replacing it ${mine === theirs ? "keeps that address and overwrites its other settings" : `puts ${mine} in its place`}`
          + (models.length ? `, for its ${models.length === 1 ? "model" : "models"} ${someOf(models)} too.` : ".");
      }
      const models = modelsToRestore.filter(key => settings?.models[key]?.provider_id === id).sort();
      return `Restoring it saves ${addressWords(draft, baseUrlDrafts[id])} again${models.length ? `, with ${models.length === 1 ? "its model" : "its models"} ${someOf(models)}` : ""}. Models from its listing come back once Swage reads the listing.${presetsMissing(models)}`;
    }
    if (group === "generation_presets") {
      const current = saved.generation_presets[id];
      return current ? `The saved preset has ${presetWords(current)}, which yours would replace for every model that uses it.` : "";
    }
    if (group === "models") {
      const current = saved.models[id];
      return current ? `The saved one is ${current.model_id} on provider “${current.provider_id}”, which yours would replace.` : presetsMissing([id]).trim();
    }
    const current = saved.tools.bundles[id];
    return current ? `The saved bundle holds ${current.length ? someOf(current) : "no tools"}, which yours would replace.` : "";
  }

  // Clean up edits when a local removal also takes its children.
  $effect.pre(() => {
    if (!settings || !saved) return;
    for (const id of Object.keys(edits.efforts)) if (!settings.models[id]) delete edits.efforts[id];
    for (const id of Object.keys(keysAwaitingReview)) if (!settings.providers[id]) delete keysAwaitingReview[id];
    for (const id of Object.keys(edits.manualModels)) if (!settings.providers[id]) delete edits.manualModels[id];
    for (const row of conflicts) {
      if (!rowsOf(settings, row.group)[row.id]) settleDraft(row, false);
    }
  });

  let readSettingsRevision = 0;
  let readings = $state(0);
  let refreshRetry: number | undefined;
  let refreshAttempts = $state(0);
  $effect(() => {
    void refreshAttempts;
    const revision = settingsRevision;
    if (!settings || !saved || isPersisting || revision === readSettingsRevision) return;
    window.clearTimeout(refreshRetry);
    readSettingsRevision = revision;
    const baseline = saved;
    void fetchSettings().then(live => {
      if (destroyed || revision !== settingsRevision || isPersisting || saved !== baseline || !settings) return;
      const lost = unanswered;
      unanswered = null;
      if (lost && readsAsSent(lost.request, baseline, live)) {
        takeAnswer(lost, live);
        readings += 1;
        failedSave = null;
        void onSettingsSaved?.();
        return;
      }
      const draft = settings;
      live = keepBundleReading(draft, baseline, live);
      keepTypedText(() => keepRowDrafts(draft, baseline, live, () => {
        adoptCatalogue(draft, baseline, live);
        draft.providers = adoptProviders(draft.providers, baseline.providers, live.providers);
        adoptRuntime(draft, baseline, live);
        draft.sandbox = live.sandbox;
        draft.restart_required = live.restart_required;
        draft.listed_model_counts = live.listed_model_counts;
        draft.agent_set_addresses = live.agent_set_addresses;
        draft.provider_problems = live.provider_problems;
      }));
      saved = live;
      readings += 1;
      const previous = JSON.parse(savedRequest) as SettingsPayload;
      adoptCatalogue(previous, baseline, live);
      previous.providers = providersForSave(live, live);
      Object.assign(previous, runtimeSettingsForSave(live, live, {}));
      savedRequest = requestKey(previous);
    }).catch(err => {
      console.error("Failed to refresh settings:", err);
      if (destroyed || revision !== settingsRevision) return;
      refreshRetry = window.setTimeout(() => {
        readSettingsRevision = revision - 1;
        refreshAttempts += 1;
      }, 2_000);
    });
  });

  // A save as it went out, against which its answer is read.
  interface SentSave {
    request: SettingsPayload;
    copy: SettingsResponse;
    runtime: Record<string, unknown>;
    rules: BundleRules;
  }
  // The save whose answer never came, which the gateway may have taken. The
  // next reading tells.
  let unanswered: SentSave | null = null;

  // Whether everything the save changed now stands as it was sent.
  function readsAsSent(request: SettingsPayload, last: SettingsResponse, live: SettingsResponse): boolean {
    const before: Partial<SettingsPayload> = saveRequest(last, last);
    const after: Partial<SettingsPayload> = saveRequest(live, live);
    return (Object.keys(request) as (keyof SettingsPayload)[]).every(section => {
      if (requestKey(request[section]) === requestKey(before[section])) return true;
      // Replay only the Tools edits we sent. Another window may have
      // changed an unrelated bundle since this save reached the gateway.
      if (section === "tools" && request.tools && before.tools && after.tools) {
        // Creating a bundle claims its whole membership. Replaying just
        // the additions would accept extra tools under the same name.
        for (const [name, tools] of Object.entries(request.tools.bundles)) {
          if (Object.hasOwn(before.tools.bundles, name)) continue;
          const sent = new Set(tools);
          if (!Object.hasOwn(after.tools.bundles, name)
            || after.tools.bundles[name].some(tool => !sent.has(tool))) return false;
        }
        return requestKey(adoptFields(request.tools, before.tools, after.tools, "tools")) === requestKey(after.tools);
      }
      if (section !== "providers") return requestKey(request[section]) === requestKey(after[section]);
      // A pasted key comes back only as the reference it was stored under.
      const unkeyed = (rows: SettingsPayload["providers"]) => Object.fromEntries(Object.entries(rows).map(([id, row]) =>
        [id, request.providers[id]?.api_key ? { ...row, api_key: undefined, api_key_secret_ref: undefined, api_key_env: undefined } : row]));
      return requestKey(unkeyed(request.providers)) === requestKey(unkeyed(after.providers ?? {}))
        && Object.entries(request.providers).every(([id, row]) => !row.api_key || (!!live.providers[id]?.key_updated_at
          && live.providers[id].key_updated_at !== last.providers[id]?.key_updated_at));
    });
  }

  // Count what a save sent as saved, and keep what was typed since.
  function takeAnswer({ request, copy, runtime, rules }: SentSave, response: SettingsResponse): void {
    if (!settings) return;
    const draft = settings;
    const answer = keepBundleReading(draft, copy, response, rules);
    const stored: SettingsPayload = structuredClone(request);
    for (const [id, sent] of Object.entries(request.providers)) {
      if (sent.api_key?.trim() && answer.providers[id]) {
        providerCredentialRevisions[id] = (providerCredentialRevisions[id] ?? 0) + 1;
      }
    }
    const read = { ...copy, models: request.models, generation_presets: request.generation_presets };
    keepTypedText(() => keepRowDrafts(draft, read, answer, () => {
      draft.providers = adoptProviders(draft.providers, copy.providers, answer.providers);
      adoptCatalogue(draft, request, answer);
      adoptRuntime(draft, copy, answer, runtime);
      draft.restart_required = answer.restart_required;
      draft.listed_model_counts = answer.listed_model_counts;
      draft.agent_set_addresses = answer.agent_set_addresses;
      draft.provider_problems = answer.provider_problems;
      draft.can_restart = answer.can_restart;
    }, rules));
    stored.providers = providersForSave(answer, answer);
    adoptCatalogue(stored, request, answer);
    Object.assign(stored, runtimeSettingsForSave(answer, answer, {}));
    saved = answer;
    savedRequest = requestKey(stored);
    unanswered = null;
  }

  async function persist(): Promise<boolean> {
    if (!settings || !saved || isPersisting) return false;
    normaliseDefaultModel();
    const request = saveRequest(settings, saved);
    // What was sent is kept as a copy. A field bound in place, such as the
    // web search address, changes the working copy's own object as the
    // person types, and a record sharing that object would change with it:
    // what was typed while the save was out would then look like what was
    // sent, and the answer would be put over it.
    const sentRules = rulesToSend();
    const sentCopy = $state.snapshot(sendable(settings, saved)) as SettingsResponse;
    const sentProviders = sentCopy.providers;
    // A withheld edit is still pending when this save comes back.
    for (const [id, provider] of Object.entries(sentProviders)) {
      if (keysAwaitingReview[id] && !saved.providers[id]) {
        delete sentProviders[id];
      } else if (keysAwaitingReview[id] || id in baseUrlDrafts) {
        Object.assign(provider, connectionForSave(id, provider, saved.providers[id]));
        delete provider.keyBeforePaste;
      }
    }
    const sentRuntime = runtimeSections(sentCopy);
    for (const [section, fields] of Object.entries(runtimeSettingsForSave(sentCopy, $state.snapshot(saved) as SettingsResponse, refusals))) {
      if (fields && typeof fields === "object") {
        sentRuntime[section] = Object.assign({}, sentRuntime[section], fields);
      }
    }
    const sent: SentSave = { request, copy: sentCopy, runtime: sentRuntime, rules: sentRules };
    const sentDraft = requestKey(request);
    const archiveDelay = request.sessions?.archive_after_days;
    const archiveDelayChanged = archiveDelay !== saved.sessions.archive_after_days;
    isPersisting = true;
    failedSave = null;
    error = null;
    status = "";
    saveSucceeded = false;
    try {
      const changed = withoutUnchangedSettings(request, saved);
      const response = await saveSettings({
        ...changed,
        ...(changed.tools ? { renamed_bundles: sentRules.renames() } : {}),
        model_baseline: {
          key_updates: Object.fromEntries(Object.entries(saved.providers).flatMap(([id, row]) =>
            row.key_updated_at ? [[id, row.key_updated_at]] : [])),
          default_provider: saved.default_provider,
          providers: providersForSave(saved, saved),
          default_model: saved.default_model,
          default_model_automatic: saved.default_model_automatic,
          light_model: saved.light_model ?? "",
          models: JSON.parse(JSON.stringify(saved.models)),
          generation_presets: JSON.parse(JSON.stringify(saved.generation_presets)),
        },
      });
      takeAnswer(sent, response);
      if (response.rules_renamed?.length) {
        const moves = Object.entries(sentRules.renames()).map(([from, to]) => `“${from}” to “${to}”`);
        const renamed = moves.length ? `Renamed ${moves.join(", ")}. ` : "";
        ruleChanges.push(`${renamed}Updated the tool rules of ${response.rules_renamed.join(", ")}.`);
      }
      if (response.rules_taking_hold?.length) {
        ruleChanges.push(`A deny rule already named this bundle and now withholds its tools: ${response.rules_taking_hold.join(", ")}.`);
      }
      await onSettingsSaved?.();
      status = archiveDelayChanged
        ? `Saved. Archive delay set to ${archiveDelay} ${archiveDelay === 1 ? "day" : "days"}.`
        : changed.busy_send ? "Saved. Your choice applies when you send a message while the agent is working."
        : tab === "logins" ? "Settings saved." : "Saved. Changes apply to new turns.";
      saveSucceeded = true;
      return true;
    } catch (err) {
      if (!(err instanceof ApiError && err.status < 500)) unanswered = sent;
      if (err instanceof ApiError && err.is("conflict")) {
        readSettingsRevision = settingsRevision - 1;
        refreshAttempts += 1;
      }
      failedSave = {
        draft: sentDraft,
        message: err instanceof Error ? err.message : "Could not save settings.",
      };
      return false;
    } finally {
      isPersisting = false;
      // Build the next request after applying the answer, including any
      // credential references the gateway just assigned.
      if (!destroyed && !saveFailed && editsPending) void persist();
    }
  }

  // A Security save changes the sandbox, the approval list and the sites the
  // browser opens, and nothing else: take those from the server and leave every other edit as it is,
  // still unsaved where it was unsaved.
  async function securitySaved(): Promise<void> {
    const fresh = await fetchSettings();
    if (settings && saved) {
      settings.sandbox = fresh.sandbox;
      settings.tools.require_approval = fresh.tools.require_approval;
      settings.tools.browser.allow_hosts = fresh.tools.browser.allow_hosts;
      saved.sandbox = fresh.sandbox;
      saved.tools.require_approval = fresh.tools.require_approval;
      saved.tools.browser.allow_hosts = fresh.tools.browser.allow_hosts;
    }
    await onSettingsSaved?.();
  }

  let restarting = $state(false);
  // Counts the restarts made here, so what a page read from the run before
  // is read again.
  let restarts = $state(0);
  async function restart(): Promise<void> {
    if (restarting) return;
    // An edit still waiting for its save would be lost with the run.
    if (editsPending && !(await persist())) return;
    restarting = true;
    error = null;
    saveSucceeded = false;
    status = "Restarting Swage…";
    try {
      const live = await restartAndWait();
      if (settings) settings.restart_required = live.restart_required;
      restarts += 1;
      readSettingsRevision = settingsRevision - 1;
      refreshAttempts += 1;
      saveSucceeded = true;
      status = "Swage restarted. Saved settings are now active.";
    } catch (err) {
      status = "";
      error = err instanceof Error ? err.message : "Could not restart Swage.";
    } finally {
      restarting = false;
    }
  }

  const heading = $derived(settingsPage(tab));
  // The pages whose fields are the gateway's settings, saved from here.
  const GATEWAY_SETTINGS_TABS: ReadonlySet<SettingsTab> = new Set(["providers", "generation", "tools", "voice", "logins", "messages"]);
  const editsGatewaySettings = $derived(GATEWAY_SETTINGS_TABS.has(tab));

  // Agents, skills, commands, plugins and channels are resolved for a topic,
  // or for sessions that have none. The page opens on the topic of the
  // session in view and says so, and any other can be chosen.
  const TOPIC_SCOPED_TABS: ReadonlySet<SettingsTab> = new Set(["agents", "skills", "commands", "plugins", "channels"]);
  const variesByTopic = $derived(TOPIC_SCOPED_TABS.has(tab));
  let chosenScope = $state<string | undefined>(undefined);
  const scopeChoice = {
    get value() {
      const selected = chosenScope ?? topicId;
      return scopeTopics.find((topic) => topic.id === selected)?.id ?? "";
    },
    set value(next: string) { chosenScope = next; },
  };
  const generalName = $derived(general?.name ?? "General");
  // Agents and plugins have installation-wide choices as well as topic
  // overrides. Other pages address General by omitting the topic id.
  const hasInstallChoice = $derived(tab === "agents" || tab === "plugins");
  const scopeTopics = $derived(hasInstallChoice && general ? [general, ...topics] : topics);
  const scopeTopicId = $derived(scopeChoice.value || null);

  $effect(() => {
    if (active) retainDraft = true;
    if (isPersisting) return;
    // Restoring the saved request makes a failed edit obsolete. An explicit
    // save of the current settings can still fail, for example before a
    // speech model check.
    if (failedSave && failedSave.draft !== savedRequest && !editsPending) failedSave = null;
    // A different draft can autosave. Retry can resend the failed draft.
    const canAutosave = editsPending && pendingRequest !== failedSave?.draft;
    if (!active) {
      // Navigation hides the form. Keep its draft through the last write
      // or until the person can recover a failed save.
      if (canAutosave) void untrack(persist);
      else retainDraft = saveFailed || refusedEditsShown || unsavedLogins;
      return;
    }
    if (!canAutosave) return;
    const timer = window.setTimeout(() => void persist(), 650);
    return () => window.clearTimeout(timer);
  });
</script>

<svelte:window onbeforeunload={warnBeforeUnload} />

{#snippet saveStatus()}
  {@const unsaved = editsPending || refusedEditsShown || untakenField !== null}
  {#if unsavedLogins}
    <span class="save-state unsaved" role="status">{tab === "logins" ? "Login changes not saved" : "Login changes on the Logins page not saved"}</span>
  {/if}
  <span class="save-state" class:saving={isPersisting} class:failed={saveFailed} class:unsaved={!isPersisting && !saveFailed && unsaved} role="status">
    {#if tab === "logins"}
      {isPersisting ? "Saving settings…" : saveFailed ? "Settings not saved" : unsaved ? "Settings not saved yet" : "Settings saved"}
    {:else}
      {isPersisting ? "Saving…" : saveFailed ? "Not saved" : unsaved ? "Changes not saved yet" : "All changes saved"}
    {/if}
  </span>
{/snippet}

{#snippet choicesNotice()}
  {#if choicesProblem}
    <div class="notice warning" role="status">
      <span>Could not load available options, so option lists show {choices ? "their last loaded values" : "nothing"}. You can still type a name. {choicesProblem}</span>
      <button type="button" class="btn small" onclick={readChoices}>Reload</button>
    </div>
  {/if}
{/snippet}

{#snippet errorNotice()}
  {#if failedSave || (active && error)}
    <div class="notice error" role="alert">
      {#if failedSave}
        <span>{active ? "" : "Your settings changes were not saved. "}{failedSave.message}</span>
        <button type="button" class="btn small" onclick={() => persist()}>Try again</button>
      {:else}
        <span>{error}</span>
        <button type="button" class="icon-btn" onclick={() => (error = null)} aria-label="Dismiss">×</button>
      {/if}
    </div>
  {/if}
{/snippet}

{#if !active && failedSave}<div class="detached">{@render errorNotice()}</div>{/if}
{#if active || unsavedLogins}
  <!-- A login being entered stays here, out of sight, until its page is open again. -->
  <div class="settings-page" hidden={!active}>
    {#if editsGatewaySettings && settings}
      <div class="save-dock">
        {@render saveStatus()}
        {#each conflicts as row}
          {@const label = rowLabels[row.group]}
          {@const taken = saved && Object.hasOwn(rowsOf(saved, row.group), row.id)}
          {@const parent = row.group === "models" && settings.models[row.id]?.provider_id}
          {@const renaming = row.group === "bundles" && edits.bundleNames[row.id] !== undefined && edits.bundleNames[row.id].trim() !== row.id}
          {@const editingEffort = row.group === "models" && edits.efforts[row.id]}
          {@const needsProvider = parent && (heldProviders.has(parent) || !saved?.providers[parent])}
          {@const withModels = row.group === "providers" && !taken && Object.entries(settings.models).some(([id, model]) => model.provider_id === row.id && !modelsToRestore.includes(id))}
          {@const effect = consequence(row)}
          <div class="notice warning draft-conflict" role="alert">
            <span>{label} “{row.id}” was {taken ? "added" : "removed"} elsewhere.
              Your draft is still here and won’t save until you choose.
              {#if effect}{effect}{/if}
              {#if needsProvider}Save provider “{parent}” first.{/if}
              {#if editingEffort}Apply or cancel the effort control in Providers first.{/if}
              {#if renaming}Check the new name in Tools before saving.{/if}</span>
            {#if !renaming}
              <button type="button" class="btn small" disabled={isPersisting || !!needsProvider || !!editingEffort} onclick={() => settleDraft(row, true)}>
                {taken ? "Replace saved" : "Restore"} {label.toLowerCase()}
              </button>
            {/if}
            <button type="button" class="btn small" disabled={isPersisting} onclick={() => settleDraft(row, false)}>{withModels ? "Discard provider and model drafts" : "Discard my draft"}</button>
          </div>
        {/each}
        {#if failedSave}{@render errorNotice()}{/if}
      </div>
    {/if}
    <div class="settings-scroll" oninput={noteFieldTyped} onchange={noteFieldTaken} onfocusout={noteFieldTaken}>
      {@render settingsForm()}
    </div>
  </div>
{/if}

{#snippet settingsForm()}
<div class="settings-pane" aria-label="Settings">
  <header class="settings-head">
    <div class="head-text">
      <h1>{heading.title}</h1>
      <p class="summary">{heading.summary}</p>
    </div>
  </header>

  {#if !failedSave || !editsGatewaySettings}{@render errorNotice()}{/if}

  {#if variesByTopic}
    <!-- These pages read differently for each topic, so the page says whose it is showing. -->
    <label class="scope">
      <span>Showing</span>
      <select class="input" bind:value={scopeChoice.value} aria-label="Whose settings are shown">
        <option value="">{hasInstallChoice ? "Installation defaults" : generalName}</option>
        {#each scopeTopics as topic (topic.id)}
          <option value={topic.id}>The topic {topic.name}</option>
        {/each}
      </select>
    </label>
  {/if}

  {#if editsGatewaySettings && settings}
    {#if status && !(saveSucceeded && refusedEditsShown)}
      <div class="notice" class:success={saveSucceeded} role={saveSucceeded ? "status" : undefined}>
        <span>{status}</span>
      </div>
    {:else if settings.restart_required && tab !== "providers"}
      <!-- The Providers page says this beside the list it is about. -->
      <div class="notice warning">
        <span>Saved changes to provider call wrappers take effect after Swage restarts (which stops running turns).</span>
        {#if settings.can_restart}
          <button type="button" class="btn small" disabled={restarting} onclick={restart}>Restart Swage</button>
        {/if}
      </div>
    {/if}
  {:else if status}
    <div class="notice" class:success={saveSucceeded} role={saveSucceeded ? "status" : undefined}><span>{status}</span></div>
  {/if}

  {#if ruleChanges.length}
    <div class="notice" role="status">
      <ul>{#each ruleChanges as change}<li>{change}</li>{/each}</ul>
      <button type="button" class="btn small" onclick={() => ruleChanges = []}>Dismiss rule changes</button>
    </div>
  {/if}

  <div class="settings-content">
    {#if settings && (loginsShown || unsavedLogins)}
      <div hidden={!loginsShown}>
        <LoginsPanel bind:settings bind:unsavedLogins savedStore={(saved ?? settings).logins} {refusals} />
      </div>
    {/if}
    {#if !active || loginsShown}
      <!-- Only the logins above. -->
    {:else if editsGatewaySettings && !settings}
      <p class="settings-empty">{error ? "" : "Loading settings…"}</p>
    {:else if tab === "providers" && settings}
      {#key restarts}
      <ProviderSettingsPanel
        bind:settings
        savedProviders={saved?.providers ?? {}}
        savedModels={saved?.models ?? {}}
        modelEffortChoices={saved?.model_effort_choices ?? {}}
        {providerCredentialRevisions}
        focusProvider={provider}
        gatewayRun={saved?.revision.gateway_run}
        {readings}
        {isPersisting}
        bind:error
        bind:baseUrlDrafts
        {heldProviders} replacements={providerReplacements} {discardHeld} {keysAwaitingReview} onreviewkey={reviewKey}
        {restarting}
        onrestart={() => void restart()}
      />
      {/key}
    {:else if tab === "generation" && settings}
      <GenerationSettingsPanel {heldPresets} {discardHeld} bind:unreadable={unreadableNumbers} bind:settings bind:metadataDrafts refusal={refusals.generation_presets} />
    {:else if tab === "voice" && settings}
      {@render choicesNotice()}
      <VoiceSettingsPanel bind:settings onsave={() => persist()} saving={isPersisting} {refusals} {choices} />
    {:else if tab === "tools" && settings}
      {@render choicesNotice()}
      <AutomationSettingsPanel bind:settings savedTools={saved?.tools} {saveFailed} {bundleRules} savedSearch={saved?.tools.search} {choices} {choicesCurrent} {onNavigate} {refusals} />
    {:else if tab === "security"}
      <SecuritySettingsPanel {settingsRevision} {choices} bundles={saved?.tools.bundles} onSaved={securitySaved} {onNavigate} />
    {:else if tab === "agents"}
      <AgentDefinitionsPanel topicId={scopeTopicId} />
    {:else if tab === "messages" && settings}
      {@const draft = settings}
      <section class="settings-group" aria-label="Sending messages">
        <div class="setting">
          <div class="setting-text">
            <span id="busy-send">Send and Enter while the agent is working</span>
            <small>When both actions are available, Alt+Enter uses the other one for a single message.</small>
          </div>
          <div class="setting-control stack">
            <div class="segmented" role="group" aria-labelledby="busy-send" aria-describedby="busy-send-help">
              <button type="button" aria-pressed={(draft.busy_send ?? "steer") === "steer"}
                onclick={() => draft.busy_send = "steer"}>Steer</button>
              <button type="button" aria-pressed={draft.busy_send === "queue"}
                onclick={() => draft.busy_send = "queue"}>Queue</button>
            </div>
            <div class="setting-note" id="busy-send-help">
              <p><strong>Steer</strong> gives the agent your message at its next step without stopping its work. If it can’t take the message in time, Swage queues it.</p>
              <p><strong>Queue</strong> waits until the agent finishes its current turn.</p>
            </div>
          </div>
        </div>
      </section>
    {:else if tab === "commands"}
      <CommandsPanel topicId={scopeTopicId} {generalName} />
    {:else if tab === "skills"}
      <SkillsPanel topicId={scopeTopicId} {generalName} />
    {:else if tab === "memory"}
      <MemoryPanel {topics} {generalName} page={memoryPage} />
    {:else if tab === "plugins"}
      <PluginsPanel topicId={scopeTopicId} models={saved?.models} {choices} {choicesProblem} {readChoices} />
    {:else if tab === "turn-graph"}
      <TurnGraphPanel />
    {:else if tab === "channels"}
      <ChannelsPanel topicId={scopeTopicId} {topics} {generalName} />
    {:else if tab === "devices"}
      <DevicesPanel />
    {:else if tab === "recovery"}
      <RecoverySettingsPanel />
    {:else if tab === "appearance"}
      <AppearanceSettingsPanel />
    {:else if tab === "accessibility"}
      <AccessibilitySettingsPanel />
    {/if}
  </div>
</div>
{/snippet}

<style>
  .settings-page {
    height: 100%;
    display: flex;
    flex-direction: column;
  }

  .settings-page[hidden] {
    display: none;
  }

  .settings-scroll {
    overflow-y: auto;
    flex: 1;
  }

  .settings-pane {
    max-width: 60rem;
    margin: 0 auto;
    padding: var(--space-6) var(--space-6) var(--space-7);
  }

  .detached {
    padding: var(--space-3) var(--space-5) 0;
  }

  .scope {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    margin-bottom: var(--space-4);
    color: var(--ink-mute);
    font-size: var(--font-body-sm);
  }

  .scope select {
    width: auto;
    min-width: 14rem;
    max-width: 100%;
  }

  .settings-head {
    display: flex;
    align-items: flex-start;
    gap: var(--space-4);
    padding-bottom: var(--space-4);
  }

  .head-text {
    flex: 1;
    min-width: 0;
  }

  h1 {
    font-size: var(--font-title-1);
  }

  .summary {
    margin-top: var(--space-2);
    max-width: var(--measure);
    color: var(--ink-soft);
  }

  /* Whether the page's changes have reached the gateway: said in words, with a mark that changes shape as well as colour. */
  .save-dock {
    width: 100%;
    max-width: 60rem;
    margin: 0 auto;
    padding: var(--space-2) var(--space-6) 0;
    display: flex;
    justify-content: flex-end;
    flex-wrap: wrap;
    gap: var(--space-2);
    max-height: 40%;
    overflow-y: auto;
    overflow-wrap: anywhere;
  }

  .save-dock .notice {
    flex: 1 1 24rem;
  }

  .draft-conflict {
    flex-wrap: wrap;
  }

  .draft-conflict > span:first-child {
    flex: 1 1 18rem;
  }

  .save-state {
    flex: none;
    display: inline-flex;
    align-items: center;
    gap: var(--space-2);
    align-self: flex-start;
    margin-top: 0.3rem;
    padding: 0.3rem 0.65rem;
    border: var(--border);
    background: var(--ground);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
    white-space: nowrap;
  }

  .save-state::before {
    content: "";
    width: 0.45rem;
    height: 0.45rem;
    border-radius: 50%;
    background: var(--success);
  }

  .save-state.unsaved::before,
  .save-state.saving::before {
    background: transparent;
    box-shadow: inset 0 0 0 1.5px var(--warning);
  }

  .save-state.failed {
    color: var(--error);
  }

  .save-state.failed::before {
    border-radius: 0;
    background: var(--error);
    rotate: 45deg;
  }

  .settings-pane > :global(.notice) {
    margin-bottom: var(--space-4);
  }

  @media (max-width: 640px) {
    .settings-pane {
      padding: var(--space-4) var(--space-3) var(--space-6);
    }

    .save-dock {
      justify-content: flex-start;
      padding-inline: var(--space-3);
    }

    .save-state {
      margin-top: 0;
    }
  }
</style>
