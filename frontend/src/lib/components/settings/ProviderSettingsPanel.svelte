<script lang="ts">
  import { onDestroy, onMount, tick, untrack } from "svelte";
  import { discoverModels, fetchProviderSecrets, fetchProviderSignIn, signOutProvider, startProviderSignIn, trustServiceAddress } from "../../api/settings";
  import { readPluginListing } from "../../api/plugins";
  import type { ProviderCallPlacement } from "../../protocol/ProviderCallPlacement";
  import type { ModelSettings, ProviderSettings, SettingsResponse } from "../../types";
  import type { ProviderSignInState } from "../../protocol/ProviderSignInState";
  import { ApiError } from "../../api/error";
  import { installedProgram } from "../../installed-programs";
  import { nameRefusal, refusedNames } from "../../model-names";
  import { offeredModelKeys } from "./offered-models";
  import { providerBaseUrlError } from "./provider-endpoint";
  import ProviderConfiguration from "./ProviderConfiguration.svelte";
  import ProviderCreation, { type EndpointDraft, type ProviderAdapterChoice, type ProviderKindDefinition } from "./ProviderCreation.svelte";
  import ProviderDefaultModel from "./ProviderDefaultModel.svelte";
  import ProviderCallWrappers from "./ProviderCallWrappers.svelte";

  interface Props {
    settings: SettingsResponse;
    savedProviders: SettingsResponse["providers"];
    /** The models as last saved, so a name can be told from one already saved. */
    savedModels: SettingsResponse["models"];
    modelEffortChoices: SettingsResponse["model_effort_choices"];
    providerCredentialRevisions: Readonly<Record<string, number>>;
    // A provider a link opened the page on: brought into view, open.
    focusProvider?: string | null;
    isPersisting: boolean;
    error: string | null;
    // Base URL text each provider's field refuses, held by the page.
    baseUrlDrafts?: Record<string, string>;
    /** The run of the gateway the page last read its settings from. */
    gatewayRun?: string;
    /** Counts the page's readings of the settings. */
    readings?: number;
    /** Whether the gateway is on its way through a restart. */
    restarting?: boolean;
    onrestart?: () => void;
  }

  let {
    settings = $bindable(),
    savedProviders,
    savedModels,
    modelEffortChoices,
    providerCredentialRevisions,
    focusProvider = null,
    isPersisting,
    error = $bindable(),
    baseUrlDrafts = $bindable({}),
    gatewayRun,
    readings = 0,
    restarting = false,
    onrestart = () => {},
  }: Props = $props();
  let selectedProvider = $state("");
  let modelQuery = $state("");
  // Whether the listing of the endpoint last asked has answered.
  let discovered = $state(false);
  let signInByProvider = $state<Record<string, ProviderSignInState>>({});
  let deviceCode = $state<{ code: string; verificationUrl: string } | null>(null);
  const signInPolls = new Map<string, ReturnType<typeof setTimeout>>();

  let secrets = $state<import("../../protocol/SecretResponse").SecretResponse[]>([]);
  let secretsError = $state("");
  // Whether the saved keys have been read: until they have, a key not among
  // them may yet be there.
  let secretsReading = $state<"reading" | "failed" | "read">("reading");
  let secretsRequested = false;
  let secretsRequest = 0;

  // SettingsPage replaces savedProviders after each successful save. Read
  // missing records then, rather than reacting to unsaved credential edits.
  $effect(() => {
    const savedIds = Object.keys(savedProviders);
    untrack(() => {
      const hasMissingCredential = savedIds.some((id) => {
        const reference = settings.providers[id]?.api_key_secret_ref;
        return reference && !secrets.some((secret) => secret.reference === reference);
      });
      if (!secretsRequested || hasMissingCredential) void loadSecrets();
    });
  });

  // An address an agent set, still saved as the agent left it.
  function agentSetProviderAddress(id: string): boolean {
    const saved = savedProviders[id]?.base_url;
    return !!saved && saved === settings.providers[id]?.base_url
      && (settings.agent_set_addresses ?? []).includes(`providers.${id}.base_url`);
  }

  async function trustProviderAddress(id: string): Promise<void> {
    const address = savedProviders[id]?.base_url;
    if (!address) return;
    const answer = await trustServiceAddress({ providers: { [id]: { base_url: address } } });
    settings.agent_set_addresses = answer.agent_set_addresses ?? [];
  }

  async function loadSecrets(): Promise<void> {
    secretsRequested = true;
    secretsReading = "reading";
    const request = ++secretsRequest;
    try {
      const response = await fetchProviderSecrets();
      if (request !== secretsRequest) return;
      secrets = response.secrets.filter((secret) => secret.material_kind === "provider_key" && secret.status === "active").sort((a, b) => a.name.localeCompare(b.name));
      secretsReading = "read";
      secretsError = "";
    } catch {
      if (request === secretsRequest) {
        secretsReading = "failed";
        secretsError = "The saved keys could not be read, so a key in use cannot be replaced until they can.";
      }
    }
  }

  const PROVIDER_KINDS = [
    { description: "Use OpenAI's own models, with a key from your OpenAI account.", id: "OpenAi", label: "OpenAI", protocol: "openai" },
    { description: "Use the Anthropic Messages API.", id: "Anthropic", label: "Anthropic", protocol: "anthropic" },
    { description: "Use the Google Gemini API.", id: "Google", label: "Google", protocol: "google" },
    { description: "Use OpenRouter to access its model catalogue.", id: "OpenRouter", label: "OpenRouter", protocol: "openrouter" },
    { description: "Use a proxy, a local server or another service that offers an OpenAI-style API.", id: "OpenAiCompatible", label: "OpenAI compatible", protocol: "openai" },
    { description: "Use the Codex program installed on the computer Swage runs on, signed in to a ChatGPT account.", id: "Codex", label: "Codex", protocol: "codex" },
    { description: "Use Google's Antigravity CLI installed on the computer Swage runs on, signed in to a Google account.", id: "Antigravity", label: "Antigravity", protocol: "antigravity" },
    { description: "Use a Claude subscription. This runs the Claude Code program installed on the computer Swage runs on.", id: "ClaudeSubscription", label: "Claude subscription", protocol: "claude-subscription" },
    { description: "Use an installed plugin's adapter for an endpoint no other kind speaks.", id: "Plugin", label: "Plugin adapter", protocol: "plugin" },
  ] as const satisfies readonly ProviderKindDefinition[];
  // Which of OpenAI's APIs a provider is spoken to in is a setting of its
  // own, so one stored as always using Responses is the same kind.
  function providerKindLabel(provider: ProviderSettings): string {
    const protocol = provider.protocol === "openai-responses" ? "openai" : provider.protocol;
    if (protocol === "openai" && provider.base_url) return "OpenAI compatible";
    return PROVIDER_KINDS.find((kind) => kind.protocol === protocol)?.label ?? protocol;
  }
  // The model provider adapters installed plugins declare. A plugin kind is
  // offered only while there is one to choose.
  let adapters = $state<ProviderAdapterChoice[]>([]);
  const offeredKinds = $derived(PROVIDER_KINDS.filter((kind) => kind.id !== "Plugin" || adapters.length > 0));

  // Whether the installed plugins have been listed: until they have, a
  // configured adapter missing from the list may yet be installed.
  let adapterListing = $state<"loading" | "failed" | "loaded">("loading");

  // What stands around every provider call now, unknown until the listing is
  // read.
  let providerCalls = $state<ProviderCallPlacement | null>(null);
  // The adapters and what stands around every provider call come from one
  // reading of the installed plugins; where it fails, both are unknown and
  // the panel says so with a way to read again.
  async function loadPluginListing(): Promise<void> {
    adapterListing = "loading";
    try {
      const listing = await readPluginListing();
      const choices = new Map<string, ProviderAdapterChoice>();
      for (const plugin of listing.plugins) {
        for (const provider of plugin.provides.providers ?? []) {
          const location = `providers.${provider}`;
          const shared = plugin.variant_of.includes(location);
          const value = shared ? location : `${plugin.name}/${provider}`;
          choices.set(value, {
            value,
            label: shared ? provider : `${provider} — ${plugin.name}`,
          });
        }
      }
      adapters = [...choices.values()];
      providerCalls = listing.provider_calls;
      adapterListing = "loaded";
    } catch {
      adapters = [];
      providerCalls = null;
      adapterListing = "failed";
    }
  }
  const providerIds = $derived(Object.keys(settings.providers).sort());
  const modelIds = $derived(offeredModelKeys(settings.models));
  const defaultModel = $derived(settings.models[settings.default_model] ?? null);
  // What stands around provider calls is a run's own, so another run of the
  // gateway, whoever restarted it, is asked again.
  $effect(() => {
    void gatewayRun;
    untrack(() => void loadPluginListing());
  });
  // Every provider's section starts closed, and a closed section's listing
  // is not asked for: the gateway reads each saved provider's listing as it
  // starts and every hour, and the page asks when a section is opened. The
  // one a link names is the exception, since the link is to something in
  // its section, and so is one added on this visit, which opens as it is
  // added, and one holding an address the page refused, which is there to
  // be corrected.
  const linkedProvider = untrack(() => focusProvider && settings.providers[focusProvider] ? focusProvider : null);
  let addedOnThisVisit = $state<string[]>([]);
  onMount(() => {
    if (!linkedProvider) return;
    selectedProvider = linkedProvider;
    void loadModels();
    void loadSignInState(linkedProvider);
    void tick().then(() => Array.from(document.querySelectorAll<HTMLElement>("[data-provider-id]"))
      .find((section) => section.dataset.providerId === linkedProvider)?.scrollIntoView?.({ block: "start" }));
  });

  // Someone may have signed in to a provider's program already, so each one
  // is asked once its provider is saved: its closed heading says whether
  // anyone is.
  $effect(() => {
    for (const [id, provider] of Object.entries(settings.providers)) {
      if (!installedProgram(provider.protocol) || !savedProviders[id]) continue;
      untrack(() => { if (!signInByProvider[id]) void loadSignInState(id); });
    }
  });

  onDestroy(() => {
    discoveryRequest += 1;
    for (const poll of signInPolls.values()) clearTimeout(poll);
    signInPolls.clear();
  });

  let discoveryRequest = 0;
  // The endpoint a discovery asked: its models belong to that endpoint alone,
  // so they are offered only while the provider still names it.
  function discoveryFields(provider: ProviderSettings): string {
    return JSON.stringify([
      provider.protocol, provider.adapter ?? null, provider.base_url ?? null,
      provider.api_key_secret_ref ?? null, provider.api_key_env ?? null, provider.plaintext_credentials ?? "warn",
      provider.command ?? null, provider.state_dir ?? null,
    ]);
  }

  function discoveryWaitingForSave(id: string): boolean {
    const provider = settings.providers[id];
    const saved = savedProviders[id];
    if (!provider) return false;
    if (provider.api_key?.trim()) return true;
    if (saved) return discoveryFields(provider) !== discoveryFields(saved);
    return Boolean(provider.api_key_secret_ref || provider.api_key_env || endpointHasCredentials(provider.base_url));
  }

  function endpointHasCredentials(baseUrl: string | null | undefined): boolean {
    const url = baseUrl && URL.parse(baseUrl);
    return Boolean(url && (url.username || url.password));
  }

  // A provider with no key and no address of its own is a hosted one that
  // will refuse the request: its listing is not asked for until a key is in.
  function awaitsKey(provider: ProviderSettings): boolean {
    return !installedProgram(provider.protocol) && !hasKey(provider) && !provider.base_url;
  }

  function hasKey(provider: ProviderSettings): boolean {
    return Boolean(provider.has_credential || provider.api_key_secret_ref || provider.api_key_env || provider.api_key?.trim());
  }

  function discoverySource(id: string): string {
    const provider = settings.providers[id];
    if (!provider || id in baseUrlDrafts || discoveryWaitingForSave(id) || awaitsKey(provider)) return "";
    const program = installedProgram(provider.protocol);
    // A program signed in to at a terminal is asked only about a provider
    // that is saved.
    if (program && (savedProviders[id] || program.signInArguments) && !signedIn(id)) return "";
    // Whether the provider is saved: only a saved provider's listing becomes
    // the models it offers, so saving it reads the listing again.
    return JSON.stringify([id, discoveryFields(provider), providerCredentialRevisions[id] ?? 0, id in savedProviders]);
  }
  let discoveredFrom = $state<string | null>(null);
  // Why the selected provider's listing could not be read, while it has no
  // key: said beside its models, since a listing refused for want of a key
  // is a step not yet taken and not a fault.
  let listingRefusal = $state<string | null>(null);
  // The listing each provider's endpoint refused for the key the provider
  // uses, by provider. It is said at the key's own field and holds for that
  // key alone: a key replaced or chosen afresh is asked again.
  let keyRefusedAt = $state<Record<string, string>>({});
  function keyRefused(id: string): boolean {
    return id in keyRefusedAt && keyRefusedAt[id] === discoverySource(id);
  }
  /** The other providers, by name, that use the saved key this one uses. */
  function keySharedWith(id: string): string[] {
    const reference = settings.providers[id]?.api_key_secret_ref;
    if (!reference) return [];
    return providerIds.filter((other) => other !== id && settings.providers[other]?.api_key_secret_ref === reference).map(providerDisplayName);
  }
  const listingNote = $derived.by(() => {
    const provider = settings.providers[selectedProvider];
    if (!provider) return null;
    if (awaitsKey(provider)) return "Enter the API key and this provider's models are listed here.";
    return listingRefusal;
  });
  // How many models the listing of a provider not yet saved names; nothing
  // it names becomes a row until the provider is saved.
  let unsavedListedCount = $state(0);
  // What a saved provider's listing names, as the gateway last saved it,
  // models that answer no chat included; the page takes the gateway's
  // count again whenever a listing read changes it.
  const listedCount = $derived(discoverySource(selectedProvider)
    ? selectedProvider in savedProviders
      ? settings.listed_model_counts?.[selectedProvider] ?? null
      : discoveredFrom === discoverySource(selectedProvider) && discovered ? unsavedListedCount : null
    : null);
  // Discover again after Settings accepts a changed endpoint or credential,
  // and as soon as a first provider is saved, so its models are offered
  // without anyone asking for its listing.
  $effect(() => {
    const source = discoverySource(selectedProvider);
    untrack(() => {
      const asked = discoveredFrom !== null || selectedProvider in savedProviders;
      if (asked && source && source !== discoveredFrom) void loadModels();
    });
  });

  async function loadModels(): Promise<void> {
    const request = ++discoveryRequest;
    const source = discoverySource(selectedProvider);
    discovered = false;
    discoveredFrom = source;
    listingRefusal = null;
    if (!source) return;
    const provider = settings.providers[selectedProvider];
    // Reading a saved provider's listing from its program uses the sign-in
    // the program holds.
    const discoveryDraft = installedProgram(provider.protocol) && savedProviders[selectedProvider]
      ? undefined
      : {
          protocol: provider.protocol,
          base_url: provider.base_url,
          api_key_secret_ref: provider.api_key_secret_ref,
          api_key_env: provider.api_key_env,
          api: provider.api,
          plaintext_credentials: provider.plaintext_credentials,
          ...(provider.protocol === "plugin" ? { adapter: provider.adapter } : {}),
          ...(installedProgram(provider.protocol) ? {
            command: provider.command,
            state_dir: provider.state_dir,
          } : {}),
        };
    try {
      // Reading a saved provider's listing offers every model it names; the
      // gateway's change notice then brings them into this page.
      const response = await discoverModels(selectedProvider, undefined, discoveryDraft);
      if (request !== discoveryRequest || source !== discoverySource(selectedProvider)) return;
      unsavedListedCount = response.models.length;
      discovered = true;
      delete keyRefusedAt[selectedProvider];
      error = null;
    } catch (err) {
      if (request === discoveryRequest && source === discoverySource(selectedProvider)) {
        const reason = err instanceof Error ? err.message : "The provider's list of models could not be read.";
        const wantsKey = err instanceof ApiError && err.is("provider_refused_key");
        // A refused key is said at the key's field, where a new one goes.
        if (wantsKey && hasKey(provider)) keyRefusedAt[selectedProvider] = source;
        // An address that wants a key and has none yet is a step not taken.
        else if (wantsKey) listingRefusal = "This address asks for a key. Enter the API key and this provider's models are listed here.";
        else if (hasKey(provider)) error = reason;
        else listingRefusal = `The provider's list of models could not be read: ${reason}`;
      }
    }
  }

  function selectProvider(id: string): void {
    selectedProvider = id;
    modelQuery = "";
    loadModels();
    void loadSignInState(id);
  }

  // The latest check of each provider's sign-in, whose answer alone counts.
  const signInChecks = new Map<string, symbol>();

  async function loadSignInState(id: string): Promise<void> {
    const provider = settings.providers[id];
    if (!provider || !installedProgram(provider.protocol) || !savedProviders[id]) return;
    const check = Symbol(id);
    signInChecks.set(id, check);
    try {
      const state = await fetchProviderSignIn(id);
      if (signInChecks.get(id) !== check) return;
      // The gateway reports the account alone: until there is one, a sign-in
      // begun here is still waiting on the person.
      signInByProvider[id] = state.status !== "signed_in" && signInPolls.has(id)
        ? { status: "signing_in", account: null }
        : state;
      if (state.status === "signed_in" && selectedProvider === id) void loadModels();
    } catch (err) {
      if (signInChecks.get(id) !== check) return;
      // What an installed program said before may no longer hold.
      if (installedProgram(provider.protocol)?.signInArguments) delete signInByProvider[id];
      error = err instanceof Error ? err.message : "The provider's sign-in state could not be read.";
    }
  }

  // A device code can be used for a quarter of an hour, so that is how long a
  // sign-in is waited for.
  function pollSignInState(id: string, remaining = 450): void {
    clearTimeout(signInPolls.get(id));
    const poll = setTimeout(async () => {
      if (remaining <= 1) signInPolls.delete(id);
      await loadSignInState(id);
      if (signInPolls.get(id) !== poll) return;
      if (signInByProvider[id]?.status === "signing_in") pollSignInState(id, remaining - 1);
      else signInPolls.delete(id);
    }, 2_000);
    signInPolls.set(id, poll);
  }

  function signedIn(id: string): boolean {
    return signInByProvider[id]?.status === "signed_in";
  }

  async function beginSignIn(id: string, method: "browser" | "device_code"): Promise<void> {
    try {
      const response = await startProviderSignIn(id, method);
      if (response.method === "browser") {
        window.open(response.auth_url, "_blank", "noopener,noreferrer");
      } else {
        deviceCode = { code: response.user_code, verificationUrl: response.verification_url };
        window.open(response.verification_url, "_blank", "noopener,noreferrer");
      }
      signInByProvider[id] = { status: "signing_in", account: null };
      pollSignInState(id);
    } catch (err) {
      error = err instanceof Error ? err.message : "The sign-in could not be started.";
    }
  }

  async function copyDeviceCode(): Promise<void> {
    if (deviceCode) await navigator.clipboard.writeText(deviceCode.code);
  }

  async function endSignIn(id: string): Promise<void> {
    try {
      signInByProvider[id] = await signOutProvider(id);
      deviceCode = null;
    } catch (err) {
      error = err instanceof Error ? err.message : "The sign-out did not go through.";
    }
  }

  /** Why a model cannot have a name, said at the name's field; null where it can. */
  function refusedName(modelKey: string, name: string): string | null {
    // A name the model already had when last saved is its own to keep, and
    // sharing it is for one of the two to mend.
    if (savedModels[modelKey]?.aliases.includes(name)) {
      const reason = nameRefusal(settings.models, modelKey, name);
      return reason ? `${reason} Give one of them another name.` : null;
    }
    const refusal = namesNotSaved[modelKey];
    return refusal?.name === name ? `${refusal.reason} This name is not saved: give the model another.` : null;
  }
  // The names given on this page that a save leaves out, by model.
  const namesNotSaved = $derived(refusedNames(settings.models, savedModels));

  function providerModels(providerId: string): [string, ModelSettings][] {
    if (!settings) return [];
    return Object.entries(settings.models).filter(([, model]) => model.provider_id === providerId).sort(([a], [b]) => a < b ? -1 : a > b ? 1 : 0);
  }

  function slugifyProviderName(value: string): string {
    return value
      .trim()
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, "-")
      .replace(/^-+|-+$/g, "");
  }

  function nextProviderId(baseId: string): string {
    if (!settings || !settings.providers[baseId]) return baseId;
    let suffix = 2;
    let candidate = `${baseId}-${suffix}`;
    while (settings.providers[candidate]) {
      suffix += 1;
      candidate = `${baseId}-${suffix}`;
    }
    return candidate;
  }

  function providerDisplayName(id: string): string {
    if (!settings) return id;
    const provider = settings.providers[id];
    if (!provider) return id;
    return provider.display_name?.trim() || id;
  }

  function pickProviderKind(kind: ProviderKindDefinition): void {
    const id = nextProviderId(slugifyProviderName(kind.label));
    settings.providers[id] = {
      display_name: kind.label,
      protocol: kind.protocol,
      base_url: kind.id === "OpenRouter" ? "https://openrouter.ai/api/v1" : null,
      api_key_secret_ref: null,
      api_key_env: null,
      has_credential: false,
      api_key: "",
      command: installedProgram(kind.protocol)?.command ?? null,
      state_dir: null,
    };
    selectedProvider = id;
    addedOnThisVisit.push(id);
    error = null;
  }

  function commitEndpointProvider(kind: ProviderKindDefinition, draft: EndpointDraft): string | null {
    if (kind.id === "Plugin" && !draft.adapter) {
      return "Choose the adapter that translates this endpoint's requests.";
    }
    const baseUrl = draft.baseUrl.trim();
    if (!baseUrl) {
      return "Enter the base URL, so Swage knows where to send requests.";
    }
    const urlError = providerBaseUrlError(baseUrl);
    if (urlError) return urlError;
    const baseId = slugifyProviderName(draft.name) || slugifyProviderName(kind.label);
    const id = nextProviderId(baseId);
    settings.providers[id] = {
      display_name: draft.name.trim() || kind.label,
      protocol: kind.protocol,
      base_url: baseUrl,
      api_key_secret_ref: null,
      api_key_env: null,
      has_credential: false,
      api_key: "",
      ...(kind.id === "Plugin" ? { adapter: draft.adapter } : {}),
    };
    selectedProvider = id;
    addedOnThisVisit.push(id);
    error = null;
    return null;
  }

  function removeProvider(id: string): void {
    const { [id]: _dropped, ...drafts } = baseUrlDrafts;
    baseUrlDrafts = drafts;
    for (const modelId of Object.keys(settings.models).sort()) {
      if (settings.models[modelId].provider_id === id) removeModel(modelId);
    }
    delete settings.providers[id];
    if (settings.default_provider === id) settings.default_provider = defaultModel?.provider_id ?? "";
    if (selectedProvider === id) selectedProvider = providerIds.find((providerId) => providerId !== id) ?? "";
  }

  function addManualModel(providerId: string, value: string): string | null {
    const modelId = value.trim();
    if (!modelId) {
      error = "Enter the model's id.";
      return error;
    }
    const id = `${providerId}:${modelId}`;
    if (settings.models[id]) {
      error = `The model '${id}' is already here.`;
      return error;
    }
    const conflict = nameRefusal(settings.models, id, id);
    if (conflict) {
      error = conflict;
      return conflict;
    }
    // The model may already be here under its listing's key, or switched
    // off: a second row would offer it again beside that one.
    const existing = Object.keys(settings.models).sort().find((key) =>
      settings.models[key].provider_id === providerId && settings.models[key].model_id === modelId);
    if (existing) {
      error = settings.models[existing].offered === false
        ? `The model '${modelId}' is already here as '${existing}', switched off. Switch it on to offer it.`
        : `The model '${modelId}' is already here as '${existing}'.`;
      return error;
    }
    settings.models[id] = {
      provider_id: providerId,
      model_id: modelId,
      aliases: [],
      context_window: null,
      generation_preset: null,
      default_effort: undefined,
    };
    settings.default_model ||= id;
    settings.default_provider ||= providerId;
    error = null;
    return null;
  }

  // Picking a default makes it the owner's, the model already in force
  // included.
  function setDefaultModel(id: string): void {
    settings.default_model = id;
    settings.default_model_automatic = false;
    settings.default_provider = settings.models[id].provider_id;
  }

  function updateModelQuery(id: string, query: string): void {
    if (selectedProvider !== id) selectProvider(id);
    modelQuery = query;
  }

  function refreshModels(id: string): void {
    selectedProvider = id;
    void loadModels();
  }

  function removeModel(id: string): void {

    delete settings.models[id];
    // Removing the default leaves the choice to Swage, which settles it
    // from what is still offered.
    if (settings.default_model === id) {
      settings.default_model = "";
      settings.default_model_automatic = true;
    }
    // Removing the Light work model leaves light work on each
    // conversation's own model, as choosing none does.
    if (settings.light_model === id) settings.light_model = "";
  }
</script>

<div class="provider-settings-surface">
  <ProviderDefaultModel models={settings.models} providerName={providerDisplayName} {modelIds} defaultModel={settings.default_model} automatic={!!settings.default_model_automatic} onselect={setDefaultModel} lightModel={settings.light_model ?? ""} onlightselect={(id) => settings.light_model = id} />

  <section class="settings-group" aria-label="Providers">
    <div class="settings-group-head">
      <h2>Providers</h2>
    </div>
    {#if providerIds.length === 0}
      <p class="settings-group-lead">Swage needs a provider before it can answer a message: a service that runs models, such as OpenAI or Anthropic, or a server of your own. Add one, give it its key, and its models are ready to use.</p>
    {/if}
    {#each providerIds as id (id)}
      {@const provider = settings.providers[id]}
      <ProviderConfiguration
        {secrets} {secretsError} {secretsReading} onretrysecrets={() => void loadSecrets()} {adapters} {adapterListing} {id} bind:provider={settings.providers[id]} kindLabel={providerKindLabel(provider)} displayName={providerDisplayName(id)} models={providerModels(id)} {modelEffortChoices}
        context={settings.context}
        defaultModel={settings.default_model} automaticDefault={!!settings.default_model_automatic} saved={!!savedProviders[id]} bind:baseUrlDraft={() => baseUrlDrafts[id], (text) => { const { [id]: _dropped, ...rest } = baseUrlDrafts; baseUrlDrafts = text === undefined ? rest : { ...rest, [id]: text }; }} signInState={signInByProvider[id]}
        {deviceCode} selected={selectedProvider === id} startsOpen={addedOnThisVisit.includes(id) || linkedProvider === id || id in baseUrlDrafts} keyRefused={keyRefused(id)} keySharedWith={keySharedWith(id)} nameRefusal={refusedName} discoveryWaiting={selectedProvider === id && discoveryWaitingForSave(id)} query={modelQuery} {listedCount} listingNote={selectedProvider === id ? listingNote : null} {isPersisting}
        onremoveprovider={removeProvider} onmanualadd={addManualModel} onremovemodel={removeModel} ondefault={setDefaultModel}
        onselect={selectProvider} onquery={updateModelQuery} onrefresh={refreshModels}
        onbegin={beginSignIn} oncheck={loadSignInState} oncopy={copyDeviceCode} onend={endSignIn}
        agentSetAddress={agentSetProviderAddress(id)} ontrustaddress={() => trustProviderAddress(id)}
      />
    {/each}
    <ProviderCreation kinds={offeredKinds} {adapters} hasProviders={providerIds.length > 0} onpick={pickProviderKind} onconnect={commitEndpointProvider} onclearerror={() => error = null} />
    {#if adapterListing === "failed"}
      <p class="setting-note" role="status">The installed plugins could not be listed, so plugin adapters are not offered. Whether a plugin stands around provider calls is not known either. <button type="button" class="text-btn" onclick={() => void loadPluginListing()}>Try again</button></p>
    {/if}
  </section>

  {#if providerCalls}
    <ProviderCallWrappers placement={providerCalls} canRestart={settings.can_restart} {restarting} {readings} {onrestart} />
  {/if}
</div>
