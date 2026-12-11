<!--
  Settings body pane.

  Renders the inner pane of the settings window. The window chrome (topbar
  with Settings label + × CLOSE, and the parked nav with the page list) lives
  in AppLayout; this component only owns the .settings-pane content.

  Sub-pages are driven by the route. AppLayout renders the working page list;
  this component just reads the tab and shows the matching field set.
-->
<script lang="ts">
  import "./settings/controls.css";
  import { onDestroy, onMount, untrack } from "svelte";
  import { fetchSettings, restartGateway, saveSettings } from "../api/settings";
  import SecuritySettingsPanel from "./settings/SecuritySettingsPanel.svelte";
  import ScheduleAutomationPanel from "./ScheduleAutomationPanel.svelte";
  import AutomationSettingsPanel, { type RefusedField } from "./settings/AutomationSettingsPanel.svelte";
  import { runtimeFieldRefusals, runtimeSettingsForSave } from "../runtime-settings";
  import AgentDefinitionsPanel from "./AgentDefinitionsPanel.svelte";
  import ChannelsPanel from "./ChannelsPanel.svelte";
  import CommandsPanel from "./CommandsPanel.svelte";
  import DisplayPreferencesSettingsPanel from "./settings/DisplayPreferencesSettingsPanel.svelte";
  import GenerationSettingsPanel from "./settings/GenerationSettingsPanel.svelte";
  import InformationalSettingsPanel from "./settings/InformationalSettingsPanel.svelte";
  import ProviderSettingsPanel from "./settings/ProviderSettingsPanel.svelte";
  import RecoverySettingsPanel from "./settings/RecoverySettingsPanel.svelte";
  import MemoryPanel from "./MemoryPanel.svelte";
  import PluginsPanel from "./PluginsPanel.svelte";
  import TurnGraphPanel from "./TurnGraphPanel.svelte";
  import type { MemoryPageAddress } from "../router";
  import SkillsPanel from "./SkillsPanel.svelte";
  import VoiceSettingsPanel from "./settings/VoiceSettingsPanel.svelte";
  import type { GenerationPresetConfig, SettingsPayload, SettingsResponse, Topic } from "../types";

  // Every page works except devices and account, each an informational page
  // marked where it is rendered below.
  type SettingsTabId =
    | "providers"
    | "agents"
    | "commands"
    | "skills"
    | "generation"
    | "security"
    | "automation"
    | "plugins"
    | "turn-graph"
    | "channels"
    | "devices"
    | "voice"
    | "memory"
    | "recovery"
    | "display"
    | "account";

  interface Props {
    active?: boolean;
    // Keep the save and its draft mounted when the Settings route leaves.
    retainDraft?: boolean;
    tab?: SettingsTabId;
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
    memoryPage = null,
    provider = null,
    settingsRevision = 0,
    onSettingsSaved,
    onNavigate,
  }: Props = $props();

  // settings is the working copy the panels edit. A save sends the fields a
  // save takes, built from it; the answer marks what was sent as saved and
  // leaves whatever was typed meanwhile as typed. saved is the gateway's last
  // answer: a field the page refuses is sent as it stands there.
  let settings = $state<SettingsResponse | null>(null);
  let saved = $state<SettingsResponse | null>(null);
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
  // Tool bundles text that does not parse, held here so it outlives the
  // Automation page and counts toward what is not saved.
  let bundlesDraft = $state<string | null>(null);
  // Preset metadata text that does not parse as JSON, by preset: held, like
  // the bundles draft, so the save state counts it.
  let metadataDrafts = $state<Record<string, string>>({});
  // Provider base URL text the page refuses, by provider, held the same way.
  let baseUrlDrafts = $state<Record<string, string>>({});
  let providerCredentialRevisions = $state<Record<string, number>>({});
  // A refused field is sent as last saved, so the request alone can match
  // what was saved while the field shows an edit that has not been.
  const refusedEditsShown = $derived(Object.keys(refusals).length > 0 || bundlesDraft !== null || Object.keys(metadataDrafts).length > 0 || Object.keys(baseUrlDrafts).length > 0);

  function warnBeforeUnload(event: BeforeUnloadEvent): void {
    if (!editsPending && !isPersisting) return;
    event.preventDefault();
    event.returnValue = "";
  }

  let destroyed = false;
  onDestroy(() => {
    destroyed = true;
    window.clearTimeout(refreshRetry);
    if (editsPending && !isPersisting && !saveFailed) void persist();
  });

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

  onMount(async () => {
    try {
      const loaded = await fetchSettings();
      saved = structuredClone(loaded);
      settings = loaded;
      savedRequest = requestKey(saveRequest(loaded, loaded));
    } catch (err) {
      error = err instanceof Error ? err.message : "Failed to load settings.";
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
      .filter(([, binding]) => binding && current.generation_presets[binding] && presetRefused(binding, presetWithSavedMetadata(binding, current.generation_presets[binding], last), last) && !held(binding));
    for (const [id, binding] of waiting) presetRefusals.push(`Model ${id} takes preset ${binding} once that preset saves.`);
    if (presetRefusals.length > 0) found.generation_presets = presetRefusals.join(" ");
    const search = current.tools.search;
    if (search != null && !search.base_url.trim()) found["tools.search"] = "Search changes wait until the base URL is filled.";
    return found;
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

  // A model bound to a preset the save withholds is sent with the binding it
  // was last saved with, until the replacement saves. Deleting that saved
  // preset clears its binding in the same request.
  function modelsForSave(current: SettingsResponse, last: SettingsResponse, presets: SettingsPayload["generation_presets"]): SettingsPayload["models"] {
    const models: SettingsPayload["models"] = {};
    for (const [id, model] of Object.entries(current.models)) {
      const binding = model.generation_preset;
      if (!binding || presets[binding]) {
        models[id] = model;
        continue;
      }
      const previous = last.models[id]?.generation_preset;
      const removed = previous && last.generation_presets[previous] && !presets[previous];
      models[id] = { ...model, generation_preset: removed ? null : previous ?? null };
    }
    return models;
  }

  function providersForSave(current: SettingsResponse, last: SettingsResponse): SettingsPayload["providers"] {
    const providers: SettingsPayload["providers"] = {};
    for (const [id, provider] of Object.entries(current.providers)) {
      providers[id] = {
        display_name: provider.display_name,
        protocol: provider.protocol,
        worker_staleness_threshold_ms: provider.worker_staleness_threshold_ms,
        base_url: id in baseUrlDrafts && last.providers[id] ? last.providers[id].base_url : provider.base_url,
        api_key_secret_ref: provider.api_key_secret_ref,
        api_key_env: provider.api_key_env,
        api_key: provider.api_key,
        command: provider.command,
        adapter: provider.adapter,
        state_dir: provider.state_dir,
        plaintext_credentials: provider.plaintext_credentials,
      };
    }
    return providers;
  }

  // Refused fields are sent as they stood at the last save.
  function saveRequest(current: SettingsResponse, last: SettingsResponse): SettingsPayload {
    const refused = fieldRefusals(current, last);
    const presets = presetsForSave(current, last);
    return JSON.parse(JSON.stringify({
      default_provider: current.default_provider,
      providers: providersForSave(current, last),
      default_model: current.default_model,
      default_model_automatic: current.default_model_automatic,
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

  type ModelCatalogue = Pick<SettingsResponse, "models" | "generation_presets" | "default_model" | "default_provider"> & { default_model_automatic?: boolean | null };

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
      const fields = Object.entries(edited).filter(([key, value]) =>
        requestKey(value) !== requestKey(original[key as keyof Row]));
      const removed = Object.keys(original).filter(key => !(key in edited));
      if (fields.length === 0 && removed.length === 0) continue;
      rows[id] = { ...(rows[id] ?? original), ...Object.fromEntries(fields) };
      for (const key of removed) Reflect.deleteProperty(rows[id], key);
    }
    return rows;
  }

  let readSettingsRevision = 0;
  let refreshRetry: ReturnType<typeof window.setTimeout> | undefined;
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
      adoptCatalogue(settings, baseline, live);
      settings.providers = adoptRows(settings.providers, baseline.providers, live.providers);
      settings.listed_model_counts = live.listed_model_counts;
      saved = {
        ...baseline,
        providers: live.providers,
        models: live.models,
        model_effort_choices: live.model_effort_choices,
        generation_presets: live.generation_presets,
        default_model: live.default_model,
        default_model_automatic: live.default_model_automatic,
        default_provider: live.default_provider,
        listed_model_counts: live.listed_model_counts,
      };
      const previous = JSON.parse(savedRequest) as SettingsPayload;
      adoptCatalogue(previous, baseline, live);
      previous.providers = providersForSave(live, live);
      savedRequest = requestKey(previous);
    }).catch(err => {
      console.error("Failed to refresh provider and model settings:", err);
      if (destroyed || revision !== settingsRevision) return;
      refreshRetry = window.setTimeout(() => {
        readSettingsRevision = revision - 1;
        refreshAttempts += 1;
      }, 2_000);
    });
  });

  async function persist(): Promise<boolean> {
    if (!settings || !saved || isPersisting) return false;
    normaliseDefaultModel();
    const request = saveRequest(settings, saved);
    const sentProviders = $state.snapshot(settings.providers);
    const sentDraft = requestKey(request);
    const archiveDelay = request.sessions?.archive_after_days;
    const archiveDelayChanged = archiveDelay !== saved.sessions.archive_after_days;
    isPersisting = true;
    failedSave = null;
    error = null;
    status = "";
    saveSucceeded = false;
    try {
      const answer = await saveSettings({
        ...request,
        model_baseline: {
          default_provider: saved.default_provider,
          providers: providersForSave(saved, saved),
          default_model: saved.default_model,
          default_model_automatic: saved.default_model_automatic,
          models: JSON.parse(JSON.stringify(saved.models)),
          generation_presets: JSON.parse(JSON.stringify(saved.generation_presets)),
        },
      });
      const stored: SettingsPayload = structuredClone(request);
      for (const [id, sent] of Object.entries(request.providers)) {
        if (sent.api_key?.trim() && answer.providers[id]) {
          providerCredentialRevisions[id] = (providerCredentialRevisions[id] ?? 0) + 1;
        }
      }
      settings.providers = adoptRows(settings.providers, sentProviders, answer.providers);
      stored.providers = providersForSave(answer, answer);
      adoptCatalogue(settings, request, answer);
      adoptCatalogue(stored, request, answer);
      settings.restart_required = answer.restart_required;
      settings.listed_model_counts = answer.listed_model_counts;
      settings.can_restart = answer.can_restart;
      saved = answer;
      savedRequest = requestKey(stored);
      await onSettingsSaved?.();
      status = archiveDelayChanged
        ? `Archive delay saved as ${archiveDelay} ${archiveDelay === 1 ? "day" : "days"}. Changes apply to new turns.`
        : "Saved automatically. Changes apply to new turns.";
      saveSucceeded = true;
      return true;
    } catch (err) {
      failedSave = {
        draft: sentDraft,
        message: err instanceof Error ? err.message : "Failed to save settings.",
      };
      return false;
    } finally {
      isPersisting = false;
      // Build the next request after applying the answer, including any
      // credential references the gateway just assigned.
      if (!destroyed && !saveFailed && editsPending) void persist();
    }
  }

  // A Security save changes the sandbox and the approval list and nothing
  // else: take those from the server and leave every other edit as it is,
  // still unsaved where it was unsaved.
  async function securitySaved(): Promise<void> {
    const fresh = await fetchSettings();
    if (settings && saved) {
      settings.sandbox = fresh.sandbox;
      settings.tools.require_approval = fresh.tools.require_approval;
      saved.sandbox = fresh.sandbox;
      saved.tools.require_approval = fresh.tools.require_approval;
    }
    await onSettingsSaved?.();
  }

  async function restart(): Promise<void> {
    try {
      const response = await restartGateway();
      saveSucceeded = false;
      status = response.guidance;
    } catch (err) {
      error = err instanceof Error ? err.message : "Failed to restart gateway.";
    }
  }

  const TAB_TITLES: Record<SettingsTabId, { title: string; sub: string }> = {
    providers: {
      title: "Providers",
      sub: "Configure providers, credentials and models. Stored credentials stay on the server; environment credentials come from the gateway’s environment.",
    },
    agents: {
      title: "Agent definitions",
      sub: "The effective agent definitions available when starting a conversation in the selected topic.",
    },
    commands: {
      title: "Commands",
      sub: "The slash commands available in the selected topic.",
    },
    skills: {
      title: "Skills",
      sub: "The resolved skills available in the selected topic.",
    },
    generation: {
      title: "Generation",
      sub: "Reusable parameter sets for sampling — temperature, max tokens, stop sequences. Each model can pick a preset or fall back to the provider default.",
    },
    security: { title: "Security", sub: "Security checks for the install. Saved changes apply to the next turn." },
    automation: {
      title: "Automation",
      sub: "Schedules become active when created, without a gateway restart. Manage scheduled work and runtime settings here.",
    },
    plugins: {
      title: "Plugins",
      sub: "Installed plugins: what each provides, the grants and secrets it holds, its revisions, and where it is enabled — for the install, or for the selected topic.",
    },
    "turn-graph": {
      title: "Turn graph",
      sub: "The versioned declaration of the turn's steps: which revision serves, what each revision changed, what fills each step, the hooks attached and the branches that shadow it.",
    },
    channels: {
      title: "Channels",
      sub: "External delivery integrations the gateway can route conversations through.",
    },
    devices: {
      title: "Devices",
      sub: "Attached devices that the gateway can dispatch sandboxed work to.",
    },
    voice: {
      title: "Voice",
      sub: "The models the default provider uses for speech transcription and synthesis.",
    },
    memory: {
      title: "Memory",
      sub: "What the curator remembers from your conversations, in general and for each topic. To change a page, tell the curator.",
    },
    recovery: {
      title: "Recovery",
      sub: "Operator-managed export bundles capturing topics, conversations, and configuration for restore.",
    },
    display: {
      title: "Display",
      sub: "How Swage looks. Settings here are platform-level — they apply across all topics.",
    },
    account: {
      title: "Account",
      sub: "Identity and billing. Sign-in is local-first today; remote identity arrives with the multi-host era.",
    },
  };

  // Pages rendered in the compact settings-shell layout. Some are fully wired
  // frontend surfaces; the non-functional subset gets an explicit banner.
  const SHELL_LAYOUT_TABS: ReadonlySet<SettingsTabId> = new Set([
    "security",
    "agents",
    "commands",
    "skills",
    "plugins",
    "turn-graph",
    "channels",
    "devices",
    "voice",
    "memory",
    "recovery",
    "display",
    "account",
  ]);
  const NON_FUNCTIONAL_TABS: ReadonlySet<SettingsTabId> = new Set([
    "devices",
    "account",
  ]);

  const isShellTab = $derived(SHELL_LAYOUT_TABS.has(tab));
  const isNonFunctionalTab = $derived(NON_FUNCTIONAL_TABS.has(tab));
  // The pages whose fields this page saves.
  const SAVE_STATE_TABS: ReadonlySet<SettingsTabId> = new Set(["providers", "generation", "automation", "voice"]);
  const showsSaveState = $derived(SAVE_STATE_TABS.has(tab));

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
      else if (!saveFailed) retainDraft = false;
      return;
    }
    if (!canAutosave) return;
    const timer = window.setTimeout(() => void persist(), 650);
    return () => window.clearTimeout(timer);
  });
</script>

<svelte:window onbeforeunload={warnBeforeUnload} />

{#snippet saveStatus()}
<span class="autosave-state" class:saving={isPersisting}>
            {isPersisting ? "Saving…" : saveFailed ? "Save failed" : editsPending || refusedEditsShown ? "Changes not saved" : "Saved"}
          </span>
{/snippet}

{#snippet errorNotice()}
  {#if failedSave || (active && error)}
    <div class="notice error" role="alert">
      {#if failedSave}
        <span>{active ? "" : "Settings changes could not be saved. "}{failedSave.message}</span>
        <button type="button" class="notice-action" onclick={() => persist()}>Retry</button>
      {:else}
        <span>{error}</span>
        <button type="button" class="notice-dismiss" onclick={() => (error = null)} aria-label="Dismiss">×</button>
      {/if}
    </div>
  {/if}
{/snippet}

{#if !active}
  {@render errorNotice()}
{:else}
<div class="settings-pane" aria-label="Settings">
  {#if isShellTab}
    {@const heading = TAB_TITLES[tab]}
    <!--
      Shell pages that do not yet have a working backend. Each page renders the
      heading and any partial functionality the gateway already exposes
      (read-only operator data where it exists), with an explicit
      non-functional banner so the operator knows nothing is going to be
      persisted.
    -->
    <div class="head">
      <div class="head-text">
        <p class="eyebrow">Settings</p>
        <h1 class="title">{heading.title}</h1>
        <p class="sub">{heading.sub}</p>
      </div>
      {#if showsSaveState}
        <div class="head-actions">{@render saveStatus()}</div>
      {/if}
    </div>

    {#if isNonFunctionalTab}
      <div class="shell-banner" role="note">
        <span class="shell-flag">Non-functional</span>
        <span class="shell-body">
          This page is a placeholder: nothing here can be set from the web UI
          yet.
        </span>
      </div>
    {/if}

    {@render errorNotice()}

    {#if status}
      <div class="notice" class:success={saveSucceeded} role={saveSucceeded ? "status" : undefined}>
        <span>{status}</span>
      </div>
    {/if}

    <div class="settings-content">
      {#if tab === "security"}
        <SecuritySettingsPanel onSaved={securitySaved} />
      {:else if tab === "agents"}
        <AgentDefinitionsPanel {topicId} />
      {:else if tab === "commands"}
        <CommandsPanel {topicId} />
      {:else if tab === "skills"}
        <SkillsPanel {topicId} />
      {:else if tab === "memory"}
        <MemoryPanel {topics} page={memoryPage} />
      {:else if tab === "plugins"}
        <PluginsPanel {topicId} models={saved?.models} />
      {:else if tab === "turn-graph"}
        <TurnGraphPanel />
      {:else if tab === "channels"}
        <ChannelsPanel {topicId} {topics} />
      {:else if tab === "devices"}
        <!--
          Devices register and pair through the API; this page has no view of them
          yet.
        -->
        <InformationalSettingsPanel {tab} />
      {:else if tab === "voice"}
        {#if settings}
          <VoiceSettingsPanel bind:settings onsave={() => persist()} saving={isPersisting} {refusals} />
        {/if}
      {:else if tab === "recovery"}
        <RecoverySettingsPanel />
      {:else if tab === "display"}
        <DisplayPreferencesSettingsPanel />
      {:else if tab === "account"}
        <!--
          Swage is single-operator and has no identity model, so there is no
          account to manage; the page keeps the settings route resolving.
        -->
        <InformationalSettingsPanel {tab} />
      {/if}
    </div>
  {:else if !settings}
    <p class="loading">Loading settings…</p>
  {:else}
    {@const heading = TAB_TITLES[tab]}
    <div class="head">
      <div class="head-text">
        <p class="eyebrow">Settings</p>
        <h1 class="title">{heading.title}</h1>
        <p class="sub">{heading.sub}</p>
      </div>
      <div class="head-actions">
        {#if tab !== "automation"}
          {@render saveStatus()}
        {/if}
      </div>
    </div>

    {@render errorNotice()}

    {#if status}
      <div class="notice" class:success={saveSucceeded} role={saveSucceeded ? "status" : undefined}>
        <span>{status}</span>
        {#if settings.can_restart && !saveSucceeded}
          <button type="button" class="notice-action" onclick={restart}>Restart</button>
        {/if}
      </div>
    {:else if settings.restart_required}
      <div class="notice">
        <span>Saved provider/model settings require a gateway restart before new turns can use them.</span>
        {#if settings.can_restart}
          <button type="button" class="notice-action" onclick={restart}>Restart</button>
        {/if}
      </div>
    {/if}

    <div class="settings-content">
      {#if tab === "providers"}
        <ProviderSettingsPanel
          bind:settings
          savedProviders={saved?.providers ?? {}}
          modelEffortChoices={saved?.model_effort_choices ?? {}}
          {providerCredentialRevisions}
          focusProvider={provider}
          {isPersisting}
          bind:error
          bind:baseUrlDrafts
        />
      {:else if tab === "generation"}
        <GenerationSettingsPanel bind:settings bind:metadataDrafts refusal={refusals.generation_presets} />
      {:else if tab === "automation"}
        <ScheduleAutomationPanel {topicId} {topics} sessionId={null} />
        <section aria-label="Automation settings">
          <div class="head">
            <h3>Automation settings</h3>
            {@render saveStatus()}
          </div>
          <AutomationSettingsPanel bind:settings bind:bundlesDraft {onNavigate} {refusals} />
        </section>
      {/if}
    </div>
  {/if}
</div>
{/if}

<style>
  /* ---------------------------------------------------------------------------
     Settings pane — body content for the riso settings shell.
     --------------------------------------------------------------------------- */

  .settings-pane {
    flex: 1;
    min-height: 0;
    padding: 28px 36px;
    display: flex;
    flex-direction: column;
    gap: 18px;
    background: var(--paper);
    color: var(--ink);
    font-family: var(--font-body);
    overflow: hidden;
    isolation: isolate;
  }

  .settings-content {
    min-height: 0;
    overflow: auto;
  }

  .settings-pane > .head,
  .settings-pane > .notice,
  .settings-pane > .shell-banner {
    flex-shrink: 0;
  }

  /* ---------------------------------------------------------------------------
     Non-functional page shell — used by settings pages without a backend.
     --------------------------------------------------------------------------- */

  .shell-banner {
    display: flex;
    align-items: stretch;
    gap: 0;
    border: 2px solid var(--ink);
    background: var(--paper);
  }

  .shell-flag {
    display: flex;
    align-items: center;
    padding: 10px 14px;
    background: var(--accent);
    color: var(--paper);
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: 11px;
    line-height: 1;
    letter-spacing: 0.16em;
    text-transform: uppercase;
    flex-shrink: 0;
  }

  .shell-body {
    padding: 10px 14px;
    color: var(--ink);
    font-size: 13px;
    line-height: 1.5;
  }

  .loading {
    margin: auto;
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: 11px;
    letter-spacing: 0.18em;
    text-transform: uppercase;
    color: var(--ink-soft);
  }

  /* Page heading + Save action — display title sits next to the primary CTA. */
  .head {
    display: flex;
    justify-content: space-between;
    align-items: flex-end;
    gap: 24px;
    flex-wrap: wrap;
  }

  .head-text {
    display: flex;
    flex-direction: column;
    gap: 6px;
    max-width: 60ch;
  }

  .eyebrow {
    margin: 0;
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: 11px;
    line-height: 1;
    letter-spacing: 0.18em;
    text-transform: uppercase;
    color: var(--ink-soft);
  }

  .title {
    margin: 0;
    font-family: var(--font-display);
    font-weight: 400;
    font-size: 36px;
    line-height: 1;
    letter-spacing: 0.04em;
    text-transform: uppercase;
    color: var(--ink);
  }

  .sub {
    margin: 0;
    font-size: 13px;
    color: var(--ink-soft);
  }

  .head-actions {
    display: flex;
    gap: 8px;
  }

  .autosave-state {
    display: inline-flex;
    align-items: center;
    min-height: 32px;
    padding: 0 12px;
    border: 1px solid var(--ink);
    color: var(--ink-soft);
    background: var(--paper);
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: 10px;
    line-height: 1;
    letter-spacing: 0.16em;
    text-transform: uppercase;
  }

  .autosave-state.saving {
    color: var(--accent);
    border-color: var(--accent);
  }

  /* Notices — flat orange band with cream text, matches the not-found banner
     in App.svelte so platform-level messages share one visual register. */
  .notice {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 12px;
    padding: 10px 14px;
    background: var(--accent);
    color: var(--paper);
    border: 2px solid var(--ink);
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: 11px;
    line-height: 1.4;
    letter-spacing: 0.12em;
    text-transform: uppercase;
  }

  .notice.success {
    background: var(--paper);
    color: var(--ink-soft);
    border: 1px solid var(--rule-soft);
    font-family: var(--font-body);
    font-weight: 400;
    font-size: 13px;
    letter-spacing: normal;
    text-transform: none;
  }

  .notice.error {
    /* Same band, but tagged as an alert by the role attribute. The riso
       palette only carries one accent — staying on it keeps the print
       conceit honest rather than introducing a third ink for errors. */
    background: var(--ink);
    color: var(--paper);
    border-color: var(--accent);
  }

  .notice-action,
  .notice-dismiss {
    background: var(--paper);
    color: var(--ink);
    border: 1px solid var(--paper);
    padding: 4px 10px;
    font-family: var(--font-display);
    font-size: 12px;
    line-height: 1;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    cursor: pointer;
  }

  .notice-dismiss {
    padding: 0 8px;
    font-family: var(--font-mono);
    font-size: 14px;
  }


  @media (max-width: 760px) {
    .settings-pane {
      padding: 20px 18px;
    }

  }
</style>
