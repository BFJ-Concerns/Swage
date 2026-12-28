<!--
  One provider: a heading that says what it is and whether it has a key, and,
  opened, its connection, its models, and its removal. The address comes
  first, since it says where the key is sent. The key is one control: it says
  which key the provider uses now, takes a pasted one, and offers the other
  keys Swage holds and having none. Which of OpenAI's APIs to use and what to
  do about plain HTTP, which few people set, sit behind "More connection
  options".
-->
<script lang="ts">
  import { ROW_EDITS, type RowEdits } from "./row-edits";
  import { getContext, untrack } from "svelte";
  import Icon from "../Icon.svelte";
  import { describeProviderCapabilities } from "../../api/settings";
  import type { ProviderCapabilitiesRequest } from "../../protocol/ProviderCapabilitiesRequest";
  import type { ProviderCapabilitiesResponse } from "../../protocol/ProviderCapabilitiesResponse";
  import { installedProgram } from "../../installed-programs";
  import { providerAddresses } from "../../protocol/provider-addresses";
  import { settingsLabels } from "../../protocol/settings-labels";
  import { providerBaseUrlError, providerKeyChoice, type KeyReviewReason } from "./provider-endpoint";
  import type { ModelSettings, ProviderSettings, SettingsResponse } from "../../types";
  import type { OpenAiApi } from "../../protocol/OpenAiApi";
  import type { PlaintextCredentialPolicy } from "../../protocol/PlaintextCredentialPolicy";
  import type { ProviderProblem } from "../../protocol/ProviderProblem";
  import type { ProviderSignInState } from "../../protocol/ProviderSignInState";
  import type { SecretResponse } from "../../protocol/SecretResponse";
  import AgentSetAddressNote from "./AgentSetAddressNote.svelte";
  import CodexProviderAuthentication, { type DeviceCode } from "./CodexProviderAuthentication.svelte";
  import ProgramAuthentication from "./ProgramAuthentication.svelte";
  import ProviderModelManagement from "./ProviderModelManagement.svelte";
  import type { ProviderAdapterChoice } from "./ProviderCreation.svelte";

  interface Props {
    secrets: SecretResponse[]; secretsError: string; onretrysecrets: () => void;
    /** Whether the saved keys have been read: once they have, a key in use that is not among them is known to be missing. */
    secretsReading: "reading" | "failed" | "read";
    adapters: readonly ProviderAdapterChoice[]; adapterListing: "loading" | "failed" | "loaded";
    id: string; provider: ProviderSettings; displayName: string; kindLabel: string;
    context: SettingsResponse["context"];
    lightModel?: string;
    savedModels: SettingsResponse["models"];
    models: [string, ModelSettings][]; modelEffortChoices: SettingsResponse["model_effort_choices"]; defaultModel: string; automaticDefault: boolean; checkEndpoint: string | null; baseUrlDraft?: string;
    signInState: ProviderSignInState | undefined;
    /** The sign-in in hand for this provider, waiting on the person; none, there is nothing to finish. */
    signInAttempt: { deviceCode: DeviceCode | null } | undefined;
    /** Why this provider's last check, sign-in or sign-out did not go through. */
    signInError: string | undefined;
    listingError?: string; discoveryWaiting: boolean; listedCount: number | null; listingNote?: string | null; isPersisting: boolean;
    /** Whether the section starts open: the provider was added on this visit, or a link opened the page on it. Every other starts closed. */
    startsOpen?: boolean;
    /** What stops the provider being used, as last found. */
    problem?: ProviderProblem;
    keyUnavailable?: string;
    /** The other providers, by name, that use the saved key this one uses. */
    savedKeySharedWith?: readonly string[];
    keySharedWith?: readonly string[];
    /** Why a name cannot be given to a model: another model has it. */
    nameRefusal: (modelKey: string, name: string) => string | null;
    /** Whether an agent set the saved address, and the way to trust it. */
    agentSetAddress?: boolean; ontrustaddress?: () => Promise<void>;
    onremoveprovider: (id: string) => void; onmanualadd: (id: string, model: string) => string | null;
    onremovemodel: (id: string) => void; ondefault: (id: string) => void; onselect: (id: string, open: boolean) => void;
    onrefresh: (id: string) => void;
    savedProvider?: ProviderSettings;
    draftHeld: boolean;
    reviewReason?: KeyReviewReason;
    reviewKey?: (use: boolean) => void;
    onbegin: (id: string, method: "browser" | "device_code") => void; oncheck: (id: string) => void; oncopy: (id: string) => void; onend: (id: string) => void;
  }

  let { savedProvider, draftHeld, reviewReason, reviewKey, secrets, secretsError, onretrysecrets, secretsReading, adapters, adapterListing, id, provider = $bindable(), displayName, kindLabel, context, lightModel, savedModels, models, modelEffortChoices, defaultModel, automaticDefault, checkEndpoint, baseUrlDraft = $bindable(), signInState, signInAttempt, signInError, listingError, discoveryWaiting, listedCount, listingNote = null, isPersisting, startsOpen = false, problem, keyUnavailable, savedKeySharedWith = [], keySharedWith = [], nameRefusal, agentSetAddress = false, ontrustaddress, onremoveprovider, onmanualadd, onremovemodel, ondefault, onselect, onrefresh, onbegin, oncheck, oncopy, onend }: Props = $props();
  // A provider's section is closed until the person opens it, and then stays
  // as they left it whatever they do with the others. One just added, or one
  // a link named, starts open.
  let openChoice = $state<boolean | null>(null);
  const collapsed = $derived(!(openChoice ?? startsOpen));
  function toggle(): void {
    const opening = collapsed;
    openChoice = opening;
    onselect(id, opening);
  }
  let confirmingRemoval = $state(false);
  // An answer about discarding the draft cannot authorise removing
  // the provider now saved under that name, or the other way round.
  $effect.pre(() => {
    void draftHeld;
    confirmingRemoval = false;
  });
  const saved = $derived(!!savedProvider);
  const savedAddress = $derived(savedProvider && (savedProvider.base_url || providerAddresses[savedProvider.protocol]));
  const defaultAddress = $derived(providerAddresses[provider.protocol]);
  const edits = getContext<RowEdits>(ROW_EDITS);

  // The gateway answers what a turn does with this provider's rows as the
  // page holds them, so a row just added or a protocol just changed shows
  // its own effort levels and earlier-reasoning control before any save.
  function modelApi(model: ModelSettings): OpenAiApi | null {
    if (provider.protocol !== "openai") return null;
    return provider.api ?? (checkEndpoint ? model.answers?.api?.answer : null) ?? null;
  }
  const capabilityRequest = $derived(JSON.stringify({
    protocol: provider.protocol,
    models: Object.fromEntries(models.map(([key, model]) => [key, {
      model_id: model.model_id,
      api: modelApi(model),
      effort: model.capabilities?.effort ?? null,
      effort_parameters: model.capabilities?.effort_parameters ?? null,
      listed_effort: model.listed?.effort ?? null,
      listed_effort_parameters: model.listed?.effort_parameters ?? null,
      listed_default_effort: model.listed?.default_effort ?? null,
    }])),
  } satisfies ProviderCapabilitiesRequest));
  let capabilities = $state<{ request: string; answer: ProviderCapabilitiesResponse } | null>(null);
  let capabilityAsk = 0;
  $effect(() => {
    const request = capabilityRequest;
    const ask = ++capabilityAsk;
    void describeProviderCapabilities(JSON.parse(request) as ProviderCapabilitiesRequest)
      .then((answer) => { if (ask === capabilityAsk) capabilities = { request, answer }; })
      .catch((err) => console.error("Failed to read the provider's model capabilities:", err));
  });
  // The draft endpoint resolves the available choices. Only the saved
  // catalogue also knows how a saved, unavailable default was adjusted.
  const effortChoices = $derived.by(() => {
    const choices = { ...modelEffortChoices };
    for (const [key, model] of models) {
      const draft = capabilities?.answer.effort_choices[key];
      const saved = modelEffortChoices[key];
      const current = draft ?? saved;
      if (!current) continue;
      // The draft reply only knows the listing's default. It cannot say
      // what happens to a different effort chosen here.
      const sameDefault = savedModels[key]?.default_effort === model.default_effort;
      const sameLevels = saved?.switch_on === current.switch_on && saved?.levels.join() === current.levels.join();
      choices[key] = { ...current, served_default: sameDefault && sameLevels ? saved.served_default : null };
    }
    return choices;
  });
  const sendsEarlierReasoning = $derived(capabilities?.answer.sends_earlier_reasoning ?? false);
  // A provider that cannot be sent earlier reasoning has no setting for it:
  // one its rows carried from another protocol is dropped, not saved.
  $effect(() => {
    if (!capabilities || capabilities.request !== capabilityRequest || capabilities.answer.sends_earlier_reasoning) return;
    untrack(() => {
      for (const [, model] of models) {
        if (model.capabilities?.reasoning_replay) model.capabilities = { ...model.capabilities, reasoning_replay: null };
      }
    });
  });
  // Empty text selects a real destination, and a partially typed host can
  // already be a valid URL. Neither is settled while the field is being edited.
  const baseUrlText = $derived(baseUrlDraft ?? provider.base_url ?? "");
  function endpointError(value: string): string | null {
    if (value) return providerBaseUrlError(value);
    return provider.protocol === "plugin" ? "Enter the base URL this plugin provider connects to." : null;
  }

  const baseUrlError = $derived(endpointError(baseUrlText.trim()));
  const destination = $derived(baseUrlError ? "" : baseUrlText.trim() || defaultAddress);

  function finishBaseUrl(): void {
    if (baseUrlDraft === undefined || baseUrlError) return;
    provider.base_url = baseUrlDraft.trim() || null;
    baseUrlDraft = undefined;
  }

  const selectedSecret = $derived(secrets.find((secret) => secret.reference === provider.api_key_secret_ref));
  function keyLabel(secret: SecretResponse): string {
    if (!secrets.some(other => other.id !== secret.id && other.name === secret.name)) return secret.name;
    const owner = (secret.metadata as { provider_id?: string } | null)?.provider_id;
    return `${secret.name} (${owner ? owner + " · " : ""}${secret.id})`;
  }
  /** Whether a saved key is one this provider's own pasted key became, which a newly pasted key replaces. */
  function storedFor(secret: SecretResponse | undefined): boolean {
    return secret?.backend_kind === "managed" && (secret.metadata as { provider_id?: unknown } | null)?.provider_id === id;
  }
  /** Where a saved key's value is kept, as a clause. */
  function whereKept(secret: SecretResponse): string {
    if (secret.backend_kind === "env") return secret.external_reference ? `read from the environment variable ${secret.external_reference}` : "read from an environment variable";
    if (secret.backend_kind === "file") return secret.external_reference ? `read from the file ${secret.external_reference}` : "read from a file";
    return "stored on this machine";
  }
  const currentSecret = $derived(secrets.find(secret => secret.reference === savedProvider?.api_key_secret_ref));
  const pendingKey = $derived.by(() => {
    if (provider.api_key) return "The key you entered is stored on this machine once it is saved, and is never shown again.";
    if ((provider.api_key_secret_ref ?? null) === (savedProvider?.api_key_secret_ref ?? null)
      && (provider.api_key_env ?? null) === (savedProvider?.api_key_env ?? null)) return "";
    if (provider.api_key_secret_ref) return selectedSecret
      ? `After saving, this provider will use the saved key “${keyLabel(selectedSecret)}”, ${whereKept(selectedSecret)}.`
      : "A different saved key is selected.";
    if (provider.api_key_env) return `After saving, this provider will read the key from ${provider.api_key_env}.`;
    return "After saving, this provider will use no key.";
  });
  // The key the provider uses now, in a word or two for its heading and
  // beside its field.
  const removed = $derived(!saved && (draftHeld || !!reviewKey));
  const hasKeyChoice = $derived(Boolean(provider.api_key_secret_ref || provider.api_key_env));
  const keyRefused = $derived(problem === "key_refused" && (hasKeyChoice || !!savedProvider?.has_credential));
  const keyProblem = $derived(keyRefused || problem === "key_unavailable");
  const credentialSource = $derived(removed ? "Provider removed"
    : problem === "key_unavailable" ? "Key unavailable" : keyRefused ? "Key refused" : problem === "key_refused" ? "Key needed"
    : savedProvider?.api_key_secret_ref
      ? currentSecret?.backend_kind === "managed" ? "Key stored"
        : currentSecret?.backend_kind === "env" ? "Key from the environment"
        : currentSecret?.backend_kind === "file" ? "Key from a file" : "Key saved"
      : savedProvider?.api_key_env ? "Key from the environment" : "No key");
  const keyStatus = $derived.by(() => {
    if (reviewReason && reviewReason !== "address") return "Check address and key";
    if (!pendingKey && !reviewKey) return credentialSource;
    return isPersisting && baseUrlDraft === undefined && !reviewKey && !draftHeld ? "Saving the key…" : "Key not saved yet";
  });
  // The heading is all a closed section shows, so what stops the provider
  // being used stands there in place of where its key comes from.
  const headingStatus = $derived(problem === "not_reached" && !removed ? "Cannot connect" : credentialSource);
  // The same, in a sentence: which key it is and where it is kept.
  const credentialInUse = $derived.by(() => {
    if (removed) return "This provider was removed and uses no key.";
    if (savedProvider?.api_key_secret_ref) {
      if (!currentSecret) return secretsReading === "read" ? "The saved key this provider used cannot be found." : "This provider uses a saved key.";
      const shared = savedKeySharedWith.length > 0 ? ` ${new Intl.ListFormat("en", { type: "conjunction" }).format(savedKeySharedWith)} ${savedKeySharedWith.length === 1 ? "uses" : "use"} it too.` : "";
      if (storedFor(currentSecret)) return `This provider's key is stored on this machine as “${keyLabel(currentSecret)}” and is never shown again.${shared}`;
      return `This provider uses the saved key “${keyLabel(currentSecret)}”, ${whereKept(currentSecret)}.${shared}`;
    }
    if (savedProvider?.api_key_env) return `This provider's key is read from the environment variable ${savedProvider.api_key_env}.`;
    return "This provider has no key yet.";
  });
  // Whether a pasted key replaces the key in use: only this provider's own,
  // and only while no other provider uses it, so that a key pasted for one
  // provider never changes the key another sends.
  const replaceable = $derived(storedFor(selectedSecret) && keySharedWith.length === 0);

  // What pasting a key does, which depends on the key in use: one stored
  // for this provider alone is replaced, and any other is left where it is.
  // A key in use that the page cannot yet say anything of is not pasted
  // over: it may be this provider's own, which a pasted key replaces, or
  // one kept elsewhere, which it leaves alone.
  const canPaste = $derived(!provider.api_key_secret_ref || !!selectedSecret || secretsReading === "read");
  const pasteGuidance = $derived(!canPaste
    ? "A new key can be pasted once saved keys finish loading."
    : !provider.api_key_secret_ref && !provider.api_key_env
      ? "Paste the key from your provider's account."
      : replaceable
        ? "Paste a new key to replace it."
        : selectedSecret || provider.api_key_env
          ? "Paste a key to store one for this provider in its place; the key in use now stays where it is kept."
          : "Paste a key to store one for this provider.");
  // The other keys Swage holds that this provider could use in place of its own.
  const otherSecrets = $derived(secrets.filter((secret) => secret.reference !== provider.api_key_secret_ref
    && (secret.scope_kind === "global" || (secret.scope_kind === "provider" && secret.scope_id === id))));
  // Which of OpenAI's APIs a person set the provider to; "" leaves Swage to
  // find it for each model. A provider stored with the Responses protocol was
  // set to that API before this was a setting of its own.
  const speaksOpenAi = $derived(provider.protocol === "openai" || provider.protocol === "openai-responses");
  const apiByHand = $derived<OpenAiApi | "">(provider.protocol === "openai-responses" ? "responses" : provider.api ?? "");
  function setApi(value: OpenAiApi | ""): void {
    provider.protocol = "openai";
    provider.api = value || undefined;
    // An explicit switch changes every row. Discovery alone leaves the
    // preference intact in case the model later uses Chat Completions.
    if (value === "responses") {
      for (const [, model] of models) {
        if (model.capabilities?.instruction_layout) model.capabilities.instruction_layout = undefined;
      }
    }
  }
  const advancedSet = $derived((speaksOpenAi && apiByHand !== "") || (provider.plaintext_credentials ?? "warn") !== "warn");
  /** Take what is typed in the key's field as the provider's new key. */
  function enterKey(event: Event): void {
    const text = (event.currentTarget as HTMLInputElement).value;
    // Only a continuous saved row can supply a newer choice. A held
    // draft and a local selection keep their own choice across saves.
    if (!text && provider.api_key) {
      const choice = provider.keyBeforePaste ?? savedProvider;
      Object.assign(provider, providerKeyChoice(choice));
      delete provider.api_key;
      delete provider.keyBeforePaste;
      return;
    }
    if (text && !provider.api_key) {
      if (draftHeld || !savedProvider
        || (provider.api_key_secret_ref ?? null) !== (savedProvider.api_key_secret_ref ?? null)
        || (provider.api_key_env ?? null) !== (savedProvider.api_key_env ?? null)) {
        provider.keyBeforePaste = providerKeyChoice(provider);
      }
      if (!replaceable) {
        provider.api_key_secret_ref = null;
        provider.api_key_env = null;
      }
    }
    provider.api_key = text;
  }

  function useSavedKey(event: Event): void {
    const reference = (event.currentTarget as HTMLSelectElement).value;
    if (!reference) return;
    provider.api_key_secret_ref = reference;
    provider.api_key_env = null;
    delete provider.keyBeforePaste;
    provider.api_key = "";
    (event.currentTarget as HTMLSelectElement).value = "";
  }

  function removeKey(): void {
    provider.api_key_secret_ref = null;
    provider.api_key_env = null;
    delete provider.keyBeforePaste;
    provider.api_key = "";
  }
  const program = $derived(installedProgram(provider.protocol));
  const signInWords = $derived.by(() => {
    if (signInAttempt || signInState?.status === "signing_in") return "Sign-in pending";
    if (!signInState) return "Sign-in not checked";
    if (signInState.status === "signed_in") return "Signed in";
    if (signInState.status === "expired") return "Sign-in expired";
    return signInState.status === "not_on_plan" ? "Not on a subscription" : "Signed out";
  });
  const offeredModels = $derived(models.filter(([, model]) => model.offered !== false).length);
  const missingSignIn = $derived(program && signInState?.status !== "signed_in" ? program.account : null);
</script>

{#snippet baseUrlRow()}
  <div class="setting">
    <div class="setting-text">
      <label for={`provider-${id}-base-url`}>{settingsLabels["providers.*.base_url"]}</label>
      <small id={`provider-${id}-base-url-help`}>
        {#if defaultAddress}Leave empty to use the provider's own address. Requests then go to {defaultAddress}.
        {:else}Where requests are sent.{/if}
        {#if provider.protocol === "anthropic"}Leave off /v1: Swage adds /v1/messages.{/if}
      </small>
    </div>
    <div class="setting-control">
      <input
        id={`provider-${id}-base-url`}
        type="text"
        class="input mono"
        aria-label={`${settingsLabels["providers.*.base_url"]} for ${displayName}`}
        aria-invalid={!!baseUrlError}
        aria-describedby={`provider-${id}-base-url-help${baseUrlError ? ` provider-${id}-base-url-error` : ""}`}
        value={baseUrlText}
        oninput={(event) => {
          const field = event.currentTarget;
          baseUrlDraft = field.value;
          // An edit delivered outside the focused field has no blur to follow.
          if (field !== document.activeElement) finishBaseUrl();
        }}
        onblur={finishBaseUrl}
        onkeydown={(event) => {
          if (event.key === "Enter" && !event.isComposing) finishBaseUrl();
        }}
        placeholder={defaultAddress || "https://"}
        autocomplete="off"
      />
      {#if baseUrlError}<p id={`provider-${id}-base-url-error`} class="setting-error field-error" role="alert">{baseUrlError}</p>{/if}
      {#if baseUrlDraft !== undefined && !baseUrlError}
        <p class="setting-note" role="status">Press Enter or leave this field to use {destination}. Until then the key stays unchanged.</p>
      {/if}
      {#if agentSetAddress && baseUrlDraft === undefined && ontrustaddress}<AgentSetAddressNote ontrust={ontrustaddress} />{/if}
    </div>
  </div>
{/snippet}

<section class="provider-section" class:open={!collapsed} aria-label={`Provider ${id}`} data-provider-id={id}>
  <div class="provider-head">
    <button type="button" class="provider-collapse reactive" aria-expanded={!collapsed} aria-label={`Provider ${displayName} — ${collapsed ? "expand" : "collapse"}`} onclick={toggle}>
      <span class="chevron" aria-hidden="true"><Icon name="chevron" /></span>
      <span class="provider-head-text">
        <h2>{displayName}</h2>
        <span class="provider-meta-line"><span class="meta-protocol">{kindLabel}</span>{#if provider.base_url}<span class="meta-endpoint">{provider.base_url}</span>{/if}<span>{offeredModels} {offeredModels === 1 ? "model" : "models"} offered</span></span>
      </span>
      <span class="credential-status" class:set={program ? signInState?.status === "signed_in" : savedProvider?.has_credential && !problem} class:problem={!program && !!problem && !removed}>{program ? signInWords : headingStatus}</span>
    </button>
  </div>
  {#if !collapsed}
    <!-- Whichever provider a person is at work in is the one whose listing the page follows. -->
    <div class="provider-body">
      {#if provider.protocol === "plugin"}
        <div class="setting">
          <div class="setting-text"><label for={`provider-${id}-adapter`}>{settingsLabels["providers.*.adapter"]}</label><small>The installed plugin that translates this endpoint's requests and replies.</small></div>
          <div class="setting-control">
            <select id={`provider-${id}-adapter`} class="input" value={provider.adapter ?? ""} onchange={(event) => provider.adapter = event.currentTarget.value}>
              {#if provider.adapter && !adapters.some((adapter) => adapter.value === provider.adapter)}<option value={provider.adapter}>{provider.adapter}{adapterListing === "loaded" ? " — not installed" : ""}</option>{/if}
              {#each adapters as adapter (adapter.value)}<option value={adapter.value}>{adapter.label}</option>{/each}
            </select>
          </div>
        </div>
      {/if}
      {#if !program}
        {@render baseUrlRow()}
        <div class="setting">
          <div class="setting-text">
            <label for={`provider-${id}-key`}>{settingsLabels["providers.*.api_key"]}</label>
            <small id={`provider-${id}-key-help`}>{pasteGuidance}</small>
          </div>
          <div class="setting-control stack">
            <p class="credential-in-use" id={`provider-${id}-key-in-use`}>{credentialInUse} {pendingKey}</p>
            <div class="key-val">
              <input
                id={`provider-${id}-key`}
                aria-label={`${settingsLabels["providers.*.api_key"]} for ${displayName}`}
                aria-describedby={`provider-${id}-key-in-use provider-${id}-key-help${keyProblem ? ` provider-${id}-key-problem` : ""}`}
                aria-invalid={keyProblem}
                type="password"
                class="input mono"
                disabled={!canPaste}
                value={provider.api_key ?? ""}
                oninput={enterKey}
                placeholder={hasKeyChoice ? "Paste a new key" : "Paste the key"}
                autocomplete="off"
              />
              <span class="credential-status" class:set={hasKeyChoice && !keyProblem && !pendingKey && !reviewKey}>{keyStatus}</span>
            </div>
            {#if baseUrlError}
              <p class="setting-note" role="status">The key in use stays the same until you correct the Base URL.</p>
            {/if}
            {#if draftHeld && savedAddress && savedAddress !== destination}
              <p class="setting-note">The saved provider uses {savedAddress}. Your draft uses {destination || "the Base URL you finish entering"}.</p>
            {/if}
            {#if reviewKey}
              <p class="setting-error" role="alert">
                {#if reviewReason === "unknown-version"}The saved key may have changed while the provider was removed.
                {:else if reviewReason === "key"}The provider’s key changed elsewhere.
                {:else}The provider’s address changed elsewhere.{/if}
                {#if savedAddress && savedAddress !== destination}The saved address is {savedAddress}.{/if}
                {#if destination}If you apply this change, requests will go to {destination}.{/if}
                Check the key and Base URL before saving. {#if saved}Keeping the current key also keeps the saved address.{/if}</p>
              <div class="key-choices">
                <button type="button" class="btn small" disabled={!destination} onclick={() => reviewKey?.(true)}>{reviewReason === "address" ? "Apply key change to this address" : "Use this key at this address"}</button>
                <button type="button" class="btn small quiet" onclick={() => reviewKey?.(false)}>{saved ? "Keep current key" : "Leave provider removed"}</button>
              </div>
            {/if}
            {#if problem === "key_unavailable"}
              <p id={`provider-${id}-key-problem`} class="setting-error field-error" role="alert">{keyUnavailable ?? "This key could not be read on the machine Swage runs on."}</p>
            {:else if keyRefused}
              <p id={`provider-${id}-key-problem`} class="setting-error field-error" role="alert">{displayName} refused this key, so its models cannot be used. {replaceable ? "Paste a new key here to replace it." : selectedSecret && selectedSecret.backend_kind !== "managed" ? `It is ${whereKept(selectedSecret)}: change it there, or paste a key here.` : "Paste a key here to use another."}</p>
            {/if}
            {#if otherSecrets.length > 0 || hasKeyChoice}
              <div class="key-choices">
                {#if otherSecrets.length > 0}
                  <select class="input" aria-label={`Use another saved key for ${displayName}`} onchange={useSavedKey}>
                    <option value="">Use another saved key…</option>
                    {#each otherSecrets as secret (secret.id)}<option value={secret.reference}>{keyLabel(secret)} — {whereKept(secret)}</option>{/each}
                  </select>
                {/if}
                {#if hasKeyChoice}<button type="button" class="btn small quiet" aria-label={`Use no key for ${displayName}`} onclick={removeKey}>Use no key</button>{/if}
              </div>
            {/if}
            {#if secretsError}<p class="setting-note" role="status">{secretsError} <button type="button" class="text-btn" onclick={onretrysecrets}>Reload</button></p>{/if}
          </div>
        </div>
        <details class="advanced" open={advancedSet || undefined}>
          <summary><Icon name="chevron" size={0.75} /><span>More connection options</span></summary>
          {#if speaksOpenAi}
            <div class="setting">
              <div class="setting-text">
                <label for={`provider-${id}-api`}>{settingsLabels["providers.*.api"]}</label>
                <small id={`provider-${id}-api-help`}>Swage asks each model which of OpenAI's two APIs it answers before it is first used. Choose one here to use it for every model on this provider without asking.
                  {#if models.some(([, model]) => model.capabilities?.instruction_layout)}
                    Choosing Responses clears the Chat Completions instruction layouts on this provider.
                  {/if}
                </small>
              </div>
              <div class="setting-control">
                <select
                  id={`provider-${id}-api`}
                  class="input"
                  aria-label={`${settingsLabels["providers.*.api"]} for ${displayName}`}
                  aria-describedby={`provider-${id}-api-help`}
                  value={apiByHand}
                  onchange={(event) => setApi(event.currentTarget.value as OpenAiApi | "")}
                >
                  <option value="">Find out for each model (default)</option>
                  <option value="chat_completions">Chat Completions</option>
                  <option value="responses">Responses</option>
                </select>
              </div>
            </div>
          {/if}
          <div class="setting">
            <div class="setting-text">
              <label for={`provider-${id}-plaintext`}>{settingsLabels["providers.*.plaintext_credentials"]}</label>
              <small id={`provider-${id}-plaintext-help`}>What happens when a request would carry the key over plain HTTP to another machine, where anyone on the network path can read it.</small>
            </div>
            <div class="setting-control">
              <select
                id={`provider-${id}-plaintext`}
                class="input"
                aria-describedby={`provider-${id}-plaintext-help`}
                bind:value={() => provider.plaintext_credentials ?? "warn", (policy: PlaintextCredentialPolicy) => provider.plaintext_credentials = policy}
              >
                <option value="warn">Warn, then send (default)</option>
                <option value="refuse">Refuse to send</option>
                <option value="allow">Send without warning</option>
              </select>
            </div>
          </div>
        </details>
      {:else if program.signInArguments}
        <ProgramAuthentication providerId={id} {program} bind:command={provider.command} bind:ownSetup={() => provider.program_setup ?? false, (chosen) => provider.program_setup = chosen} saved={saved && !draftHeld} state={signInState} error={signInError} {oncheck} />
      {:else}
        <CodexProviderAuthentication providerId={id} {program} saved={saved && !draftHeld} state={signInState} attempt={signInAttempt} error={signInError} {onbegin} {oncheck} {oncopy} {onend} />
      {/if}
      {#if discoveryWaiting}<p class="setting-note waiting" role="status">Models will load once these changes are saved.</p>{/if}
      {#if listingError}<p role="alert" class="setting-error">{listingError}</p>{/if}
      <ProviderModelManagement {modelApi} protocol={provider.protocol} {context} {lightModel} providerId={id} providerName={displayName} {models} modelEffortChoices={effortChoices} {defaultModel} {automaticDefault} {missingSignIn} {checkEndpoint} canBeChecked={saved && !program && provider.protocol !== "plugin"} listingReadOnItsOwn={!program} supportsReasoningReplay={sendsEarlierReasoning} acceptsSuppliedReasoning={capabilities?.answer.accepts_supplied_reasoning ?? null} dropsEarlierReasoning={capabilities?.answer.drops_earlier_reasoning ?? null} effortChangeCostsCache={capabilities?.answer.effort_change_costs_cache ?? null} carriesImages={capabilities?.answer.carries_images ?? false} readsImages={capabilities?.answer.reads_images ?? null} supportsTools={capabilities?.answer.supports_tools ?? null} {listedCount} {listingNote} {isPersisting} bind:manualModelId={() => edits.manualModels[id] ?? "", value => edits.manualModels[id] = value} {onmanualadd} onremove={onremovemodel} {ondefault} {onrefresh} {nameRefusal} />

      <div class="removal">
        {#if confirmingRemoval}
          {#if draftHeld || removed}
            <p role="alert">Discard your draft of {displayName} and its model edits? Saved settings stay as they are.</p>
          {:else}
            <p role="alert">Remove {displayName}? Its key reference and everything set on its {models.length} {models.length === 1 ? "model" : "models"} go with it.</p>
          {/if}
          <button type="button" class="btn small danger" aria-label={`Remove provider ${displayName}`} onclick={() => onremoveprovider(id)}>Remove provider</button>
          <button type="button" class="btn small quiet" onclick={() => (confirmingRemoval = false)}>Cancel</button>
        {:else}
          <button type="button" class="btn small danger provider-remove" onclick={() => (confirmingRemoval = true)}><Icon name="trash" /><span>Remove this provider…</span></button>
        {/if}
      </div>
    </div>
  {/if}
</section>

<style>
  .provider-section {
    border-top: var(--border);
  }

  .provider-section:last-of-type {
    border-bottom: var(--border);
  }

  .provider-collapse {
    display: flex;
    align-items: center;
    gap: var(--space-3);
    width: 100%;
    padding: var(--space-4) var(--space-2);
    text-align: left;
  }

  .chevron {
    display: inline-flex;
    color: var(--ink-mute);
    transition: rotate 0.2s var(--ease-out);
  }

  .open .chevron {
    rotate: 90deg;
  }

  .provider-head-text {
    flex: 1;
    min-width: 0;
    display: grid;
    gap: 0.1rem;
  }

  h2 {
    font-size: var(--font-title-3);
    font-weight: 600;
  }

  .provider-meta-line {
    display: flex;
    flex-wrap: wrap;
    gap: 0 var(--space-3);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .meta-endpoint {
    font-family: var(--font-mono);
    overflow-wrap: anywhere;
  }

  .provider-body {
    padding: 0 var(--space-2) var(--space-5) calc(var(--space-2) + 1rem + var(--space-3));
  }

  .credential-in-use {
    max-width: var(--measure);
    font-size: var(--font-body-sm);
  }

  .key-val,
  .key-choices {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-2);
  }

  .key-val .input {
    flex: 1;
    min-width: 12rem;
    max-width: 24rem;
  }

  .key-choices .input {
    max-width: 24rem;
  }

  .setting-control > .input {
    max-width: 28rem;
  }

  .advanced {
    border-top: var(--border);
  }

  .advanced summary {
    display: inline-flex;
    align-items: center;
    gap: var(--space-2);
    padding: var(--space-3) 0;
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    cursor: pointer;
    list-style: none;
  }

  .advanced summary::-webkit-details-marker {
    display: none;
  }

  .advanced summary:hover {
    color: var(--ink);
  }

  .advanced summary :global(svg) {
    transition: rotate 0.2s var(--ease-out);
  }

  .advanced[open] summary :global(svg) {
    rotate: 90deg;
  }

  .waiting {
    padding-top: var(--space-3);
  }

  .removal {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2);
    margin-top: var(--space-5);
    padding-top: var(--space-4);
    border-top: var(--border);
    font-size: var(--font-body-sm);
  }

  .removal p {
    flex-basis: 100%;
    max-width: var(--measure);
  }

  @media (max-width: 760px) {
    .provider-body {
      padding-left: var(--space-2);
    }
  }
</style>
