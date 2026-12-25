<!--
  One provider: a heading that says what it is and whether it has a key, and,
  opened, its connection, its models, and its removal. The fields few people
  set (a proxy address for a hosted provider, a key held elsewhere, what to
  do about plain HTTP) sit behind "More connection options".
-->
<script lang="ts">
  import { untrack } from "svelte";
  import Icon from "../Icon.svelte";
  import { describeProviderCapabilities } from "../../api/settings";
  import type { ProviderCapabilitiesRequest } from "../../protocol/ProviderCapabilitiesRequest";
  import type { ProviderCapabilitiesResponse } from "../../protocol/ProviderCapabilitiesResponse";
  import { installedProgram } from "../../installed-programs";
  import { settingsLabels } from "../../protocol/settings-labels";
  import { providerBaseUrlError } from "./provider-endpoint";
  import type { ModelSettings, ProviderSettings, SettingsResponse } from "../../types";
  import type { OpenAiApi } from "../../protocol/OpenAiApi";
  import type { PlaintextCredentialPolicy } from "../../protocol/PlaintextCredentialPolicy";
  import type { ProviderSignInState } from "../../protocol/ProviderSignInState";
  import AgentSetAddressNote from "./AgentSetAddressNote.svelte";
  import CodexProviderAuthentication from "./CodexProviderAuthentication.svelte";
  import ProgramAuthentication from "./ProgramAuthentication.svelte";
  import ProviderModelManagement from "./ProviderModelManagement.svelte";
  import type { ProviderAdapterChoice } from "./ProviderCreation.svelte";

  interface Props {
    secrets: import("../../protocol/SecretResponse").SecretResponse[]; secretsError: string; onretrysecrets: () => void;
    adapters: readonly ProviderAdapterChoice[]; adapterListing: "loading" | "failed" | "loaded";
    id: string; provider: ProviderSettings; displayName: string; kindLabel: string;
    context: SettingsResponse["context"];
    models: [string, ModelSettings][]; modelEffortChoices: SettingsResponse["model_effort_choices"]; defaultModel: string; automaticDefault: boolean; saved: boolean; baseUrlDraft?: string;
    signInState: ProviderSignInState | undefined; deviceCode: { code: string; verificationUrl: string } | null;
    selected: boolean; discoveryWaiting: boolean; query: string; listedCount: number | null; listingNote?: string | null; isPersisting: boolean;
    /** Whether this is the only provider: it then starts open. */
    only?: boolean;
    /** Whether an agent set the saved address, and the way to trust it. */
    agentSetAddress?: boolean; ontrustaddress?: () => Promise<void>;
    onremoveprovider: (id: string) => void; onmanualadd: (id: string, model: string) => string | null;
    onremovemodel: (id: string) => void; ondefault: (id: string) => void; onselect: (id: string) => void;
    onquery: (id: string, query: string) => void; onrefresh: (id: string) => void;
    onbegin: (id: string, method: "browser" | "device_code") => void; oncheck: (id: string) => void; oncopy: () => void; onend: (id: string) => void;
  }

  let { secrets, secretsError, onretrysecrets, adapters, adapterListing, id, provider = $bindable(), displayName, kindLabel, context, models, modelEffortChoices, defaultModel, automaticDefault, saved, baseUrlDraft = $bindable(), signInState, deviceCode, selected, discoveryWaiting, query, listedCount, listingNote = null, isPersisting, only = false, agentSetAddress = false, ontrustaddress, onremoveprovider, onmanualadd, onremovemodel, ondefault, onselect, onquery, onrefresh, onbegin, oncheck, oncopy, onend }: Props = $props();
  // A provider is open while it is the one being worked on, until the person
  // opens or closes it themselves.
  let openChoice = $state<boolean | null>(null);
  const collapsed = $derived(!(openChoice ?? (selected || only)));
  function toggle(): void {
    const opening = collapsed;
    openChoice = opening;
    if (opening && !selected) onselect(id);
  }
  let confirmingRemoval = $state(false);
  // The base URL leads for a provider that names its own address; for a
  // hosted provider it is an override, kept with the other rarely-set fields.
  const baseUrlLeads = untrack(() => Boolean(provider.base_url) || provider.protocol === "plugin");
  let manualModelId = $state("");

  // The gateway answers what a turn does with this provider's rows as the
  // page holds them, so a row just added or a protocol just changed shows
  // its own effort levels and earlier-reasoning control before any save.
  const capabilityRequest = $derived(JSON.stringify({
    protocol: provider.protocol,
    models: Object.fromEntries(models.map(([key, model]) => [key, {
      model_id: model.model_id,
      api: provider.protocol === "openai" ? provider.api ?? model.answers?.api?.answer ?? null : null,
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
  const effortChoices = $derived({ ...modelEffortChoices, ...capabilities?.answer.effort_choices });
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
  // A base URL the page refuses is held as a draft (by the page, so the save
  // state counts it); the provider keeps its last accepted URL until then.
  const baseUrlText = $derived(baseUrlDraft ?? provider.base_url ?? "");
  function endpointError(value: string): string | null {
    if (value) return providerBaseUrlError(value);
    return provider.protocol === "plugin" ? "Enter the base URL this plugin provider connects to." : null;
  }

  const baseUrlError = $derived(endpointError(baseUrlText.trim()));

  function editBaseUrl(event: Event): void {
    const text = (event.currentTarget as HTMLInputElement).value;
    const value = text.trim();
    if (endpointError(value)) {
      baseUrlDraft = text;
      return;
    }
    baseUrlDraft = undefined;
    provider.base_url = value || null;
  }
  const selectedSecret = $derived(secrets.find((secret) => secret.reference === provider.api_key_secret_ref));
  const credentialSource = $derived(provider.api_key_secret_ref
    ? selectedSecret?.backend_kind === "managed" ? "Key stored"
      : selectedSecret?.backend_kind === "env" ? "Key from the environment"
      : selectedSecret?.backend_kind === "file" ? "Key from a file" : "Key saved"
    : provider.api_key_env ? "Key from the environment" : "No key");
  const canPasteCredential = $derived(!provider.api_key_secret_ref || selectedSecret?.backend_kind === "managed");
  const credentialGuidance = $derived(canPasteCredential
    ? provider.has_credential
      ? "A key is stored on this machine and is never shown again. Paste a new one to replace it."
      : "Paste the key from your provider's account. It is stored on this machine and never shown again."
    : selectedSecret?.backend_kind === "env" ? selectedSecret.external_reference ? `This key is read from the environment variable ${selectedSecret.external_reference}. Change it there.` : "This key is read from an environment variable. Change it there."
    : selectedSecret?.backend_kind === "file" ? selectedSecret.external_reference ? `This key is read from the file ${selectedSecret.external_reference}. Change it there.` : "This key is read from a file. Change it there."
    : "The saved key this provider names cannot be found. Choose another under More connection options, or choose none there and paste a key here.");
  const offeredSecrets = $derived(secrets.filter((secret) => secret.scope_kind === "global" || (secret.scope_kind === "provider" && secret.scope_id === id)));
  // Which of OpenAI's APIs a person set the provider to; "" leaves Swage to
  // find it for each model. A provider stored with the Responses protocol was
  // set to that API before this was a setting of its own.
  const speaksOpenAi = $derived(provider.protocol === "openai" || provider.protocol === "openai-responses");
  const apiByHand = $derived<OpenAiApi | "">(provider.protocol === "openai-responses" ? "responses" : provider.api ?? "");
  function setApi(value: OpenAiApi | ""): void {
    provider.protocol = "openai";
    provider.api = value || undefined;
  }
  const advancedSet = $derived((speaksOpenAi && apiByHand !== "") || (provider.plaintext_credentials ?? "warn") !== "warn" || (!!provider.api_key_secret_ref && selectedSecret?.backend_kind !== "managed"));
  const program = $derived(installedProgram(provider.protocol));
  const signInWords = $derived(signInState?.status === "signed_in" ? "Signed in" : signInState?.status === "signing_in" ? "Sign-in pending" : signInState?.status === "expired" ? "Sign-in expired" : signInState?.status === "not_on_plan" ? "Not on a subscription" : !signInState && program?.signInArguments ? "Sign-in not checked" : "Signed out");
  const offeredModels = $derived(models.filter(([, model]) => model.offered !== false).length);
  function selectSecret(event: Event): void {
    provider.api_key_secret_ref = (event.currentTarget as HTMLSelectElement).value || null;
    provider.api_key_env = null;
    provider.api_key = "";
  }
  const missingSignIn = $derived(program && signInState?.status !== "signed_in" ? program.account : null);
</script>

{#snippet baseUrlRow()}
  <div class="setting">
    <div class="setting-text">
      <label for={`provider-${id}-base-url`}>{settingsLabels["providers.*.base_url"]}</label>
      <small id={`provider-${id}-base-url-help`}>{provider.protocol === "anthropic"
        ? "Where requests are sent, for example https://api.anthropic.com. Leave off /v1: Swage adds /v1/messages."
        : baseUrlLeads ? "Where requests are sent." : "Leave empty to use the provider's own address. Set it to go through a proxy."}</small>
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
        oninput={editBaseUrl}
        placeholder={baseUrlLeads ? "https://" : "The provider's own address"}
        autocomplete="off"
      />
      {#if baseUrlError}<p id={`provider-${id}-base-url-error`} class="setting-error field-error" role="alert">{baseUrlError}</p>{/if}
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
      <span class="credential-status" class:set={provider.has_credential || signInState?.status === "signed_in"}>{program ? signInWords : credentialSource}</span>
    </button>
  </div>
  {#if !collapsed}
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
        {#if baseUrlLeads}{@render baseUrlRow()}{/if}
        <div class="setting">
          <div class="setting-text">
            <label for={`provider-${id}-key`}>{settingsLabels["providers.*.api_key"]}</label>
            <small>{credentialGuidance}</small>
          </div>
          <div class="setting-control key-val">
            <input
              id={`provider-${id}-key`}
              aria-label={`${settingsLabels["providers.*.api_key"]} for ${displayName}`}
              type="password"
              class="input mono"
              disabled={!canPasteCredential}
              bind:value={provider.api_key}
              placeholder={provider.api_key_secret_ref ? "•••••••• stored" : provider.api_key_env ? `Read from ${provider.api_key_env}` : "Paste the key"}
              autocomplete="off"
            />
            <span class="credential-status" class:set={!!provider.api_key_secret_ref || !!provider.api_key_env}>{provider.api_key ? isPersisting ? "Saving the key…" : "Key not saved yet" : credentialSource}</span>
          </div>
        </div>
        <details class="advanced" open={advancedSet || undefined}>
          <summary><Icon name="chevron" size={0.75} /><span>More connection options</span></summary>
          {#if !baseUrlLeads}{@render baseUrlRow()}{/if}
          {#if speaksOpenAi}
            <div class="setting">
              <div class="setting-text">
                <label for={`provider-${id}-api`}>{settingsLabels["providers.*.api"]}</label>
                <small id={`provider-${id}-api-help`}>Swage asks each model which of OpenAI's two APIs it answers before it is first used. Choose one here to use it for every model on this provider without asking.</small>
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
              <label for={`provider-${id}-secret`}>{settingsLabels["providers.*.api_key_secret_ref"]}</label>
              <small>Use a key Swage already holds in place of pasting one: one stored for another provider, or one read from a file or the environment.</small>
            </div>
            <div class="setting-control">
              <select id={`provider-${id}-secret`} class="input" aria-label={`${settingsLabels["providers.*.api_key_secret_ref"]} for ${displayName}`} value={provider.api_key_secret_ref ?? ""} onchange={selectSecret}>
                <option value="">None chosen</option>
                {#if provider.api_key_secret_ref && !secrets.some((secret) => secret.reference === provider.api_key_secret_ref)}<option value={provider.api_key_secret_ref}>The key in use now</option>{/if}
                {#each offeredSecrets as secret (secret.id)}<option value={secret.reference}>{secret.name}</option>{/each}
              </select>
              {#if secretsError}<p class="setting-note" role="status">{secretsError} <button type="button" class="text-btn" onclick={onretrysecrets}>Try again</button></p>{/if}
            </div>
          </div>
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
        <ProgramAuthentication providerId={id} {program} command={provider.command} {saved} state={signInState} {oncheck} />
      {:else}
        <CodexProviderAuthentication providerId={id} {saved} state={signInState} {deviceCode} {onbegin} {oncheck} {oncopy} {onend} />
      {/if}
      {#if discoveryWaiting}<p class="setting-note waiting" role="status">The provider's list of models is read as soon as these changes are saved.</p>{/if}
      <ProviderModelManagement {context} providerId={id} providerName={displayName} {models} modelEffortChoices={effortChoices} {defaultModel} {automaticDefault} {missingSignIn} canBeChecked={saved && !program && provider.protocol !== "plugin"} listingReadOnItsOwn={!program} supportsReasoningReplay={sendsEarlierReasoning} acceptsSuppliedReasoning={capabilities?.answer.accepts_supplied_reasoning ?? null} dropsEarlierReasoning={capabilities?.answer.drops_earlier_reasoning ?? null} effortChangeCostsCache={capabilities?.answer.effort_change_costs_cache ?? null} carriesImages={capabilities?.answer.carries_images ?? false} readsImages={capabilities?.answer.reads_images ?? null} supportsTools={capabilities?.answer.supports_tools ?? null} {selected} {query} {listedCount} {listingNote} {isPersisting} bind:manualModelId {onmanualadd} onremove={onremovemodel} {ondefault} {onselect} {onquery} {onrefresh} />

      <div class="removal">
        {#if confirmingRemoval}
          <p role="alert">Remove {displayName}? Its key reference and everything set on its {models.length} {models.length === 1 ? "model" : "models"} go with it.</p>
          <button type="button" class="btn small danger" aria-label={`Remove provider ${displayName}`} onclick={() => onremoveprovider(id)}>Remove provider</button>
          <button type="button" class="btn small quiet" onclick={() => (confirmingRemoval = false)}>Keep it</button>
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

  .key-val .input {
    flex: 1;
    min-width: 12rem;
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
