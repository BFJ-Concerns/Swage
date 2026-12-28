<script lang="ts">
  import { onDestroy, onMount, tick, untrack } from "svelte";
  import { discoverModels, fetchProviderSecrets, fetchProviderSignIn, signOutProvider, startProviderSignIn, trustServiceAddress } from "../../api/settings";
  import { readPluginListing } from "../../api/plugins";
  import type { ProviderCallPlacement } from "../../protocol/ProviderCallPlacement";
  import type { ModelSettings, ProviderSettings, SettingsResponse } from "../../types";
  import type { ProviderProblem } from "../../protocol/ProviderProblem";
  import type { ProviderSignInState } from "../../protocol/ProviderSignInState";
  import type { SignInMethod } from "../../protocol/SignInMethod";
  import { ApiError } from "../../api/error";
  import { installedProgram } from "../../installed-programs";
  import { nameRefusal, refusedNames } from "../../model-names";
  import { offeredModelKeys } from "./offered-models";
  import { providerAddresses } from "../../protocol/provider-addresses";
  import { providerBaseUrlError, type KeyReviewReason } from "./provider-endpoint";
  import type { DeviceCode } from "./CodexProviderAuthentication.svelte";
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
    heldProviders: ReadonlySet<string>;
    /** How often each name has passed to another provider while the page held a draft of the last. */
    replacements?: Readonly<Record<string, number>>;
    discardHeld: (group: "providers" | "models", id: string) => boolean;
    keysAwaitingReview: Record<string, KeyReviewReason>;
    onreviewkey: (id: string, use: boolean) => void;
    // Unfinished or invalid Base URL text, held by the page.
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
    heldProviders, replacements = {}, discardHeld, keysAwaitingReview, onreviewkey,
    baseUrlDrafts = $bindable({}),
    gatewayRun,
    readings = 0,
    restarting = false,
    onrestart = () => {},
  }: Props = $props();
  let openProviders = $state<string[]>([]);
  interface Listing {
    source: string;
    /** Which reading of the settings stood when the listing's answer came. */
    reading?: number;
    count?: number;
    note?: string;
    problem?: ProviderProblem;
    keyUnavailable?: string;
    error?: string;
  }
  let listings = $state<Record<string, Listing>>({});
  const pending = new Map<string, symbol>();
  let signInByProvider = $state<Record<string, ProviderSignInState>>({});
  // The sign-in waiting on the person, at most one for each provider. What
  // the page shows of a sign-in in hand is read from here alone, so it goes
  // when the attempt does.
  let signInAttempts = $state<Record<string, { deviceCode: DeviceCode | null }>>({});
  let signInErrors = $state<Record<string, string>>({});
  const signInStarts = new Map<string, symbol>();
  const signInPolls = new Map<string, ReturnType<typeof setTimeout>>();

  let secrets = $state<import("../../protocol/SecretResponse").SecretResponse[]>([]);
  let secretsError = $state("");
  // Whether the saved keys have been read: until they have, a key not among
  // them may yet be there.
  let secretsReading = $state<"reading" | "failed" | "read">("reading");
  let secretsReadAt = -1;
  let secretsRequest = 0;

  // New keys need not be in use yet. Read on each external refresh and
  // when a local save returns a reference we have not seen.
  $effect(() => {
    const savedIds = Object.keys(savedProviders);
    const reading = readings;
    untrack(() => {
      const hasMissingCredential = savedIds.some((id) => {
        const reference = settings.providers[id]?.api_key_secret_ref;
        return reference && !secrets.some((secret) => secret.reference === reference);
      });
      if (reading !== secretsReadAt || hasMissingCredential) void loadSecrets();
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
    secretsReadAt = readings;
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
        secretsError = "Could not load saved keys, so keys in use cannot be replaced until they load.";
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
  // reading of the installed plugins; where it fails, the adapters are
  // unknown and what stands around the calls is as it was last read, or
  // unknown where it never was, and the panel says so with a way to read
  // again.
  let pluginRequest = 0;
  async function loadPluginListing(): Promise<void> {
    const request = ++pluginRequest;
    adapterListing = "loading";
    try {
      const listing = await readPluginListing();
      if (request !== pluginRequest) return;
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
      if (request !== pluginRequest) return;
      adapters = [];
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
    void readings;
    untrack(() => void loadPluginListing());
  });
  // Every provider's section starts closed, and a closed section's listing
  // is not asked for: the gateway reads each saved provider's listing as it
  // starts and every hour, and the page asks when a section is opened. The
  // one a link names is the exception, since the link is to something in
  // its section, and so is one added on this visit, which opens as it is
  // added, and one holding an address the page refused, which is there to
  // be corrected.
  let linkedProvider = $state(untrack(() => focusProvider && settings.providers[focusProvider] ? focusProvider : null));
  let addedOnThisVisit = $state<string[]>([]);
  onMount(() => {
    const linked = linkedProvider;
    if (!linked) return;
    selectProvider(linked, true);
    void tick().then(() => Array.from(document.querySelectorAll<HTMLElement>("[data-provider-id]"))
      .find((section) => section.dataset.providerId === linked)?.scrollIntoView?.({ block: "start" }));
  });

  // What the page holds about a provider goes with it, however it went. A
  // later provider of the same name starts closed, and is asked for nothing.
  // This comes before the effects that ask, so that none of them still
  // follows the provider that went.
  $effect(() => {
    const present = new Set(providerIds);
    const known = [...openProviders, ...addedOnThisVisit, ...Object.keys(listings),
      ...Object.keys(signInByProvider), ...Object.keys(signInAttempts), ...Object.keys(signInErrors),
      ...pending.keys(), ...signInChecks.keys(), ...signInStarts.keys(), ...(linkedProvider ? [linkedProvider] : [])];
    untrack(() => { for (const id of known) if (!present.has(id)) forgetProvider(id); });
  });
  const replacementsSeen = new Map(untrack(() => Object.entries(replacements)));
  $effect(() => {
    for (const [id, count] of Object.entries(replacements)) {
      if (replacementsSeen.get(id) === count) continue;
      replacementsSeen.set(id, count);
      untrack(() => forgetProvider(id));
    }
  });
  // A draft waiting for a decision may no longer be the provider saved under
  // its name, so nothing is known of its sign-in until that is settled.
  $effect(() => {
    for (const id of heldProviders) untrack(() => forgetSignIn(id));
  });

  function forgetProvider(id: string): void {
    openProviders = openProviders.filter(other => other !== id);
    addedOnThisVisit = addedOnThisVisit.filter(other => other !== id);
    if (linkedProvider === id) linkedProvider = null;
    pending.delete(id);
    delete listings[id];
    forgetSignIn(id);
  }

  function forgetSignIn(id: string): void {
    endAttempt(id);
    signInChecks.delete(id);
    delete signInByProvider[id];
    delete signInErrors[id];
  }

  // Someone may have signed in to a provider's program already, so each one
  // is asked once its provider is saved, and again once a change to what it
  // is run as has been: its closed heading says whether anyone is.
  $effect(() => {
    for (const [id, saved] of Object.entries(savedProviders)) {
      if (!installedProgram(saved.protocol) || heldProviders.has(id)) continue;
      const run = programRun(saved);
      untrack(() => { if (signInChecks.get(id)?.run !== run) void loadSignInState(id); });
    }
  });

  // A sign-in can answer after the page is left, when nothing is watching.
  let left = false;
  onDestroy(() => {
    left = true;
    pending.clear();
    signInChecks.clear();
    for (const poll of signInPolls.values()) clearTimeout(poll);
    signInPolls.clear();
  });


  // The endpoint a discovery asked: its models belong to that endpoint alone,
  // so they are offered only while the provider still names it.
  function discoveryFields(provider: ProviderSettings): string {
    return JSON.stringify([
      provider.protocol, provider.adapter ?? null, provider.base_url ?? null,
      provider.api_key_secret_ref ?? null, provider.api_key_env ?? null, provider.plaintext_credentials ?? "warn",
      provider.command ?? null, provider.state_dir ?? null, provider.program_setup ?? false,
    ]);
  }

  function discoveryWaitingForSave(id: string): boolean {
    const provider = settings.providers[id];
    const saved = savedProviders[id];
    if (!provider) return false;
    if (heldProviders.has(id) || keysAwaitingReview[id] || provider.api_key?.trim()) return true;
    if (saved) return discoveryFields(provider) !== discoveryFields(saved);
    return Boolean(provider.api_key_secret_ref || provider.api_key_env || endpointHasCredentials(provider.base_url));
  }

  /** Checks go to the saved provider. A draft address or API has no findings yet. */
  function checkEndpoint(id: string): string | null {
    const saved = savedProviders[id];
    if (!saved || id in baseUrlDrafts || discoveryWaitingForSave(id)
      || (saved.api ?? null) !== (settings.providers[id].api ?? null)) return null;
    return JSON.stringify([id, discoveryFields(saved), saved.api, providerCredentialRevisions[id] ?? 0]);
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
  function currentListing(id: string): Listing | undefined {
    return listings[id]?.source === discoverySource(id) ? listings[id] : undefined;
  }

  /** What stops a provider being used: as its listing has just told an open section, until the settings are read again, and otherwise as the gateway last found of the saved one. */
  function providerProblem(id: string): ProviderProblem | undefined {
    const read = currentListing(id);
    const listing = !(id in savedProviders) || (openProviders.includes(id) && read?.reading === readings) ? read : undefined;
    if (listing?.problem) return listing.problem;
    if (id in baseUrlDrafts || discoveryWaitingForSave(id)) return undefined;
    const noted = settings.provider_problems?.[id];
    // A listing given to anyone says nothing of the key.
    return listing?.count !== undefined && noted !== "key_refused" ? undefined : noted;
  }

  /** The other providers, by name, that use the saved key this one uses. */
  function keySharedWith(id: string, providers: SettingsResponse["providers"]): string[] {
    const reference = providers[id]?.api_key_secret_ref;
    if (!reference) return [];
    return Object.keys(providers).filter(other => other !== id && providers[other].api_key_secret_ref === reference).map(other => providers[other].display_name?.trim() || other);
  }
  function listedCount(id: string): number | null {
    if (!discoverySource(id)) return null;
    return id in savedProviders ? settings.listed_model_counts?.[id] ?? null : currentListing(id)?.count ?? null;
  }

  // Only an open section follows changes to its own saved endpoint.
  $effect(() => {
    for (const id of openProviders) {
      const source = discoverySource(id);
      const saved = id in savedProviders;
      untrack(() => {
        if (source && (saved || listings[id]) && source !== listings[id]?.source) void loadModels(id);
      });
    }
  });

  async function loadModels(id: string): Promise<void> {
    const request = Symbol();
    pending.set(id, request);
    const source = discoverySource(id);
    listings[id] = { source };
    if (!source) return;
    const provider = settings.providers[id];
    // Reading a saved provider's listing from its program uses the sign-in
    // the program holds.
    const discoveryDraft = installedProgram(provider.protocol) && savedProviders[id]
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
            program_setup: provider.program_setup,
          } : {}),
        };
    try {
      // Reading a saved provider's listing offers every model it names; the
      // gateway's change notice then brings them into this page.
      const response = await discoverModels(id, undefined, discoveryDraft);
      if (pending.get(id) !== request || source !== discoverySource(id)) return;
      listings[id].count = response.models.length;
      listings[id].reading = readings;
    } catch (err) {
      if (pending.get(id) !== request || source !== discoverySource(id)) return;
      const reason = err instanceof Error ? err.message : "Could not load models from this provider.";
      listings[id].reading = readings;
      if (err instanceof ApiError && err.is("provider_key_unavailable")) {
        listings[id].problem = "key_unavailable";
        listings[id].keyUnavailable = reason;
      } else if (!installedProgram(provider.protocol) && err instanceof ApiError && err.is("provider_refused_key")) {
        // An installed program has no address or key here to give.
        if (hasKey(provider)) listings[id].problem = "key_refused";
        else listings[id].note = "This address asks for a key. Enter the API key and this provider's models are listed here.";
      } else {
        if (err instanceof ApiError && err.is("provider_unreachable")) listings[id].problem = "not_reached";
        if (hasKey(provider)) listings[id].error = reason;
        else listings[id].note = `Could not load models from this provider: ${reason}`;
      }
    }
  }

  function selectProvider(id: string, open: boolean): void {
    openProviders = openProviders.filter(other => other !== id);
    if (!open) return;
    openProviders.push(id);
    void loadModels(id);
    void loadSignInState(id);
  }

  /** What a provider's program is run as, which decides whose sign-in it finds. */
  function programRun(provider: ProviderSettings): string {
    return JSON.stringify([
      provider.protocol, provider.command ?? null, provider.state_dir ?? null, provider.program_setup ?? false,
    ]);
  }

  // The latest check of each provider's sign-in, whose answer alone counts,
  // and what the provider's program was run as for it.
  const signInChecks = new Map<string, { run: string }>();

  async function loadSignInState(id: string): Promise<void> {
    const provider = settings.providers[id];
    const saved = savedProviders[id];
    if (!provider || !installedProgram(provider.protocol) || !saved || heldProviders.has(id)) return;
    const check = { run: programRun(saved) };
    signInChecks.set(id, check);
    try {
      const state = await fetchProviderSignIn(id);
      if (signInChecks.get(id) !== check) return;
      delete signInErrors[id];
      signInByProvider[id] = state;
      if (state.status !== "signed_in") return;
      const arrived = id in signInAttempts;
      endAttempt(id);
      if (arrived) for (const other of sharingSignIn(id)) void loadSignInState(other);
      if (openProviders.includes(id)) void loadModels(id);
      // The person closed this provider while it was being signed in to.
      else if (arrived) void discoverModels(id).catch((err) => { signInErrors[id] = wordsOf(err, "Could not load models from this provider."); });
    } catch (err) {
      if (signInChecks.get(id) !== check) return;
      // What the program said before may no longer hold.
      delete signInByProvider[id];
      signInErrors[id] = wordsOf(err, "Could not load sign-in status.");
    }
  }

  function wordsOf(err: unknown, otherwise: string): string {
    return err instanceof Error ? err.message : otherwise;
  }

  // A sign-in is waited for as long as a device code can be used.
  const SIGN_IN_LASTS_MS = 15 * 60 * 1_000;
  const SIGN_IN_POLL_MS = 2_000;

  /**
   * The other saved providers that stand on the sign-in `id` does: the page
   * signs in to a program Swage keeps one of, whichever provider asks.
   */
  function sharingSignIn(id: string): string[] {
    const protocol = settings.providers[id]?.protocol;
    return Object.keys(savedProviders).filter((other) => other !== id && savedProviders[other]?.protocol === protocol);
  }

  /** Have done with the sign-in in hand for a provider, and with any still being started. */
  function endAttempt(id: string): void {
    signInStarts.delete(id);
    clearTimeout(signInPolls.get(id));
    signInPolls.delete(id);
    delete signInAttempts[id];
  }

  function pollSignInState(id: string, until: number): void {
    const poll = setTimeout(async () => {
      await loadSignInState(id);
      if (signInPolls.get(id) !== poll) return;
      if (Date.now() < until) return pollSignInState(id, until);
      endAttempt(id);
      signInErrors[id] = "That sign-in was not finished in time. Start another to sign in.";
    }, Math.max(0, Math.min(SIGN_IN_POLL_MS, until - Date.now())));
    signInPolls.set(id, poll);
  }

  function signedIn(id: string): boolean {
    return signInByProvider[id]?.status === "signed_in";
  }

  async function beginSignIn(id: string, method: SignInMethod): Promise<void> {
    // The program drops the sign-in it was waiting on for a newer one.
    for (const each of [id, ...sharingSignIn(id)]) {
      endAttempt(each);
      delete signInErrors[each];
    }
    const start = Symbol(id);
    signInStarts.set(id, start);
    try {
      const response = await startProviderSignIn(id, method);
      if (signInStarts.get(id) !== start) return;
      const [page, deviceCode] = response.method === "browser"
        ? [response.auth_url, null]
        : [response.verification_url, { code: response.user_code, verificationUrl: response.verification_url }];
      window.open(page, "_blank", "noopener,noreferrer");
      // The person asked to open the page even if they have since left Settings.
      if (left) return;
      signInAttempts[id] = { deviceCode };
      pollSignInState(id, Date.now() + SIGN_IN_LASTS_MS);
    } catch (err) {
      if (!left && signInStarts.get(id) === start) signInErrors[id] = wordsOf(err, "Could not start sign-in.");
    }
  }

  async function copyDeviceCode(id: string): Promise<void> {
    const code = signInAttempts[id]?.deviceCode?.code;
    if (code) await navigator.clipboard.writeText(code);
  }

  async function endSignIn(id: string): Promise<void> {
    const sharing = sharingSignIn(id);
    for (const each of [id, ...sharing]) endAttempt(each);
    // A check already on its way would answer from before the sign-out.
    const check = { run: signInChecks.get(id)?.run ?? "" };
    signInChecks.set(id, check);
    try {
      const state = await signOutProvider(id);
      if (left) return;
      for (const other of sharing) void loadSignInState(other);
      if (signInChecks.get(id) !== check) return;
      signInByProvider[id] = state;
      delete signInErrors[id];
    } catch (err) {
      if (signInChecks.get(id) === check) signInErrors[id] = wordsOf(err, "Could not sign out.");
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
      base_url: kind.id === "OpenRouter" ? providerAddresses.openrouter : null,
      api_key_secret_ref: null,
      api_key_env: null,
      has_credential: false,
      api_key: "",
      command: installedProgram(kind.protocol)?.command ?? null,
      state_dir: null,
    };
    openProviders.push(id);
    addedOnThisVisit.push(id);
    error = null;
  }

  function commitEndpointProvider(kind: ProviderKindDefinition, draft: EndpointDraft): string | null {
    if (kind.id === "Plugin" && !adapters.some(({ value }) => value === draft.adapter)) {
      return "Choose an adapter for this endpoint.";
    }
    const baseUrl = draft.baseUrl.trim();
    if (!baseUrl) {
      return "Enter a base URL.";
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
    openProviders.push(id);
    addedOnThisVisit.push(id);
    error = null;
    return null;
  }

  function removeProvider(id: string): void {
    if (discardHeld("providers", id)) return;
    const { [id]: _dropped, ...drafts } = baseUrlDrafts;
    baseUrlDrafts = drafts;
    for (const modelId of Object.keys(settings.models).sort()) {
      if (settings.models[modelId].provider_id !== id) continue;
      // Settling a held model can put its saved row back, still under this
      // provider, and that one goes with the provider too.
      discardHeld("models", modelId);
      if (settings.models[modelId]?.provider_id === id) removeModel(modelId);
    }
    forgetProvider(id);
    delete settings.providers[id];
    if (settings.default_provider === id) settings.default_provider = defaultModel?.provider_id ?? "";
  }

  function addManualModel(providerId: string, value: string): string | null {
    const modelId = value.trim();
    if (!modelId) {
      error = "Enter a model ID.";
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

  function removeModel(id: string): void {
    if (discardHeld("models", id)) return;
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
    {#each providerIds as id (`${replacements[id] ?? 0} ${id}`)}
      {@const provider = settings.providers[id]}
      <ProviderConfiguration
        {secrets} {secretsError} {secretsReading} onretrysecrets={() => void loadSecrets()} {adapters} {adapterListing} {id} bind:provider={settings.providers[id]} kindLabel={providerKindLabel(provider)} displayName={providerDisplayName(id)} models={providerModels(id)} {modelEffortChoices}
        context={settings.context} lightModel={settings.light_model} {savedModels}
        defaultModel={settings.default_model} automaticDefault={!!settings.default_model_automatic} checkEndpoint={checkEndpoint(id)} bind:baseUrlDraft={() => baseUrlDrafts[id], (text) => { const { [id]: _dropped, ...rest } = baseUrlDrafts; baseUrlDrafts = text === undefined ? rest : { ...rest, [id]: text }; }} signInState={signInByProvider[id]}
        savedProvider={savedProviders[id]} draftHeld={heldProviders.has(id)} reviewReason={keysAwaitingReview[id]} reviewKey={!heldProviders.has(id) && keysAwaitingReview[id] ? (use) => onreviewkey(id, use) : undefined}
        signInAttempt={signInAttempts[id]} signInError={signInErrors[id]} startsOpen={!!keysAwaitingReview[id] || addedOnThisVisit.includes(id) || linkedProvider === id || id in baseUrlDrafts} problem={providerProblem(id)} keySharedWith={keySharedWith(id, settings.providers)} savedKeySharedWith={keySharedWith(id, savedProviders)} nameRefusal={refusedName} discoveryWaiting={discoveryWaitingForSave(id)} listedCount={listedCount(id)}
        keyUnavailable={currentListing(id)?.keyUnavailable}
        listingError={currentListing(id)?.error}
        listingNote={awaitsKey(settings.providers[id]) ? "Enter the API key and this provider's models are listed here." : currentListing(id)?.note} {isPersisting}
        onremoveprovider={removeProvider} onmanualadd={addManualModel} onremovemodel={removeModel} ondefault={setDefaultModel}
        onselect={selectProvider} onrefresh={loadModels}
        onbegin={beginSignIn} oncheck={loadSignInState} oncopy={copyDeviceCode} onend={endSignIn}
        agentSetAddress={agentSetProviderAddress(id)} ontrustaddress={() => trustProviderAddress(id)}
      />
    {/each}
    <ProviderCreation kinds={offeredKinds} {adapters} hasProviders={providerIds.length > 0} onpick={pickProviderKind} onconnect={commitEndpointProvider} onclearerror={() => error = null} />
    {#if adapterListing === "failed"}
      <!-- The listing says what the page can show, never what is running:
           a plugin that wraps provider calls goes on wrapping them. -->
      <p class="setting-note" role="status">Could not load installed plugins, so this page cannot offer plugin adapters. {providerCalls ? "The plugins shown below as wrapping provider calls are as this page last read them, and may have changed since." : "Nor can it tell which plugins provider calls pass through: any that were wrapping them still are."} <button type="button" class="text-btn" onclick={() => void loadPluginListing()}>Reload</button></p>
    {/if}
  </section>

  {#if providerCalls}
    <ProviderCallWrappers placement={providerCalls} canRestart={settings.can_restart} {restarting} {readings} {onrestart} />
  {/if}
</div>
