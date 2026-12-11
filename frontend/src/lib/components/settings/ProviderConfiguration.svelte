<script lang="ts">
  import { untrack } from "svelte";
  import { describeProviderCapabilities } from "../../api/settings";
  import type { ProviderCapabilitiesRequest } from "../../protocol/ProviderCapabilitiesRequest";
  import type { ProviderCapabilitiesResponse } from "../../protocol/ProviderCapabilitiesResponse";
  import { settingsLabels } from "../../protocol/settings-labels";
  import { providerBaseUrlError } from "./provider-endpoint";
  import type { ModelSettings, ProviderSettings, SettingsResponse } from "../../types";
  import type { PlaintextCredentialPolicy } from "../../protocol/PlaintextCredentialPolicy";
  import type { ProviderSignInState } from "../../protocol/ProviderSignInState";
  import CodexProviderAuthentication from "./CodexProviderAuthentication.svelte";
  import ProviderModelManagement from "./ProviderModelManagement.svelte";
  import type { ProviderAdapterChoice } from "./ProviderCreation.svelte";

  interface Props {
    secrets: import("../../protocol/SecretResponse").SecretResponse[]; secretsError: string; onretrysecrets: () => void;
    adapters: readonly ProviderAdapterChoice[]; adapterListing: "loading" | "failed" | "loaded";
    id: string; index: number; provider: ProviderSettings; displayName: string; kindLabel: string;
    models: [string, ModelSettings][]; modelEffortChoices: SettingsResponse["model_effort_choices"]; defaultModel: string; automaticDefault: boolean; saved: boolean; baseUrlDraft?: string;
    signInState: ProviderSignInState | undefined; deviceCode: { code: string; verificationUrl: string } | null;
    selected: boolean; discoveryWaiting: boolean; query: string; listedCount: number | null; isPersisting: boolean;
    onremoveprovider: (id: string) => void; onmanualadd: (id: string, model: string) => string | null;
    onremovemodel: (id: string) => void; ondefault: (id: string) => void; onselect: (id: string) => void;
    onquery: (id: string, query: string) => void; onrefresh: (id: string) => void;
    onbegin: (id: string, method: "browser" | "device_code") => void; oncheck: (id: string) => void; oncopy: () => void; onend: (id: string) => void;
  }

  let { secrets, secretsError, onretrysecrets, adapters, adapterListing, id, index, provider = $bindable(), displayName, kindLabel, models, modelEffortChoices, defaultModel, automaticDefault, saved, baseUrlDraft = $bindable(), signInState, deviceCode, selected, discoveryWaiting, query, listedCount, isPersisting, onremoveprovider, onmanualadd, onremovemodel, ondefault, onselect, onquery, onrefresh, onbegin, oncheck, oncopy, onend }: Props = $props();
  let collapsed = $state(false);
  let manualModelId = $state("");

  // The gateway answers what a turn does with this provider's rows as the
  // page holds them, so a row just added or a protocol just changed shows
  // its own effort levels and earlier-reasoning control before any save.
  const capabilityRequest = $derived(JSON.stringify({
    protocol: provider.protocol,
    models: Object.fromEntries(models.map(([key, model]) => [key, {
      model_id: model.model_id,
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
    ? selectedSecret?.backend_kind === "managed" ? "Stored credential"
      : selectedSecret?.backend_kind === "env" ? "Environment credential"
      : selectedSecret?.backend_kind === "file" ? "File credential" : "Governed credential"
    : provider.api_key_env ? "Environment credential" : "No credential");
  const canPasteCredential = $derived(!provider.api_key_secret_ref || selectedSecret?.backend_kind === "managed");
  const credentialGuidance = $derived(canPasteCredential
    ? "Paste a new value to store or rotate this provider's credential."
    : selectedSecret?.backend_kind === "env" ? selectedSecret.external_reference ? `Update this credential in the environment variable ${selectedSecret.external_reference}.` : "Update this credential in its environment variable."
    : selectedSecret?.backend_kind === "file" ? selectedSecret.external_reference ? `Update this credential in the file ${selectedSecret.external_reference}.` : "Update this credential in its source file."
    : "Credential source unavailable. Choose another credential or clear the selection to store a new key.");
  function selectSecret(event: Event): void {
    provider.api_key_secret_ref = (event.currentTarget as HTMLSelectElement).value || null;
    provider.api_key_env = null;
    provider.api_key = "";
  }
  const codexUsable = $derived(provider.protocol !== "codex" || signInState?.status === "signed_in");
</script>

<section class="provider-section" aria-label={`Provider ${id}`} data-provider-id={id}>
  <div class="provider-head">
    <button type="button" class="provider-collapse" aria-expanded={!collapsed} aria-label={`Provider ${displayName} — ${collapsed ? "expand" : "collapse"}`} onclick={() => collapsed = !collapsed}>
      <span class="chevron" aria-hidden="true">{collapsed ? "▸" : "▾"}</span>
      <span class="provider-head-text"><span class="provider-index">Provider <span class="ix">{String(index + 1).padStart(2, "0")}</span></span><h2>{displayName}</h2><span class="provider-meta-line"><span class="meta-protocol">{kindLabel}</span><span class="meta-key">{id}</span><span class="meta-endpoint">{provider.base_url || "provider default endpoint"}</span></span></span>
      <span class="credential-status" class:set={provider.has_credential || signInState?.status === "signed_in"}>{provider.protocol === "codex" ? signInState?.status === "signed_in" ? "✓ Signed in" : signInState?.status === "signing_in" ? "Sign-in pending" : signInState?.status === "expired" ? "Sign-in expired" : "Signed out" : credentialSource}</span>
    </button>
    <button type="button" class="provider-remove" aria-label={`Remove provider ${displayName}`} title="Remove provider" onclick={() => onremoveprovider(id)}><span aria-hidden="true">×</span></button>
  </div>
  {#if !collapsed}
    <div class="provider-body">
      {#if provider.protocol === "plugin"}
        <div class="field"><div class="key"><label for={`provider-${id}-adapter`}>{settingsLabels["providers.*.adapter"]}</label><small>The installed plugin that translates this endpoint's requests and replies.</small></div><div class="val">
          <select id={`provider-${id}-adapter`} class="text" value={provider.adapter ?? ""} onchange={(event) => provider.adapter = event.currentTarget.value}>
            {#if provider.adapter && !adapters.some((adapter) => adapter.value === provider.adapter)}<option value={provider.adapter}>{provider.adapter}{adapterListing === "loaded" ? " — not installed" : ""}</option>{/if}
            {#each adapters as adapter (adapter.value)}<option value={adapter.value}>{adapter.label}</option>{/each}
          </select>
        </div></div>
      {/if}
      {#if provider.protocol !== "codex"}
        <div class="field"><div class="key">{settingsLabels["providers.*.base_url"]}<small id={`provider-${id}-base-url-help`}>{provider.protocol === "anthropic"
          ? "Use the base address, for example https://api.anthropic.com. Leave off /v1 because Swage adds /v1/messages."
          : "Override the provider's canonical endpoint when needed."}</small></div><div class="val"><input type="text" class="text" aria-label={`${settingsLabels["providers.*.base_url"]} for ${displayName}`} aria-invalid={!!baseUrlError} aria-describedby={`provider-${id}-base-url-help${baseUrlError ? ` provider-${id}-base-url-error` : ""}`} value={baseUrlText} oninput={editBaseUrl} placeholder="Provider default" autocomplete="off" />{#if baseUrlError}<p id={`provider-${id}-base-url-error`} class="field-error" role="alert">{baseUrlError}</p>{/if}</div></div>
        <div class="field"><div class="key">Governed credential<small>Choose an existing governed provider credential.</small></div><div class="val">
          <select class="text" aria-label={`Governed credential for ${displayName}`} value={provider.api_key_secret_ref ?? ""} onchange={selectSecret}>
            <option value="">No governed credential selected</option>
            {#if provider.api_key_secret_ref && !secrets.some((secret) => secret.reference === provider.api_key_secret_ref)}<option value={provider.api_key_secret_ref}>Current credential</option>{/if}
            {#each secrets.filter((secret) => secret.scope_kind === "global" || (secret.scope_kind === "provider" && secret.scope_id === id)) as secret (secret.id)}<option value={secret.reference}>{secret.name}</option>{/each}
          </select>
          {#if secretsError}<p role="status">{secretsError} <button type="button" class="opt" onclick={onretrysecrets}>Retry</button></p>{/if}
        </div></div>
        <div class="field"><div class="key">{settingsLabels["providers.*.api_key"]}<small>{credentialGuidance}</small></div><div class="val key-val"><input aria-label={`${settingsLabels["providers.*.api_key"]} for ${displayName}`} type="password" class="text" disabled={!canPasteCredential} bind:value={provider.api_key} placeholder={provider.api_key_secret_ref ? credentialSource : provider.api_key_env ? `Resolved from ${provider.api_key_env}` : "Paste to store"} autocomplete="off" /><span class="credential-status" class:set={!!provider.api_key_secret_ref || !!provider.api_key_env}>{provider.api_key ? isPersisting ? "Saving credential" : "Credential not saved" : credentialSource}</span></div></div>
        <div class="field">
          <div class="key">
            <label for={`provider-${id}-plaintext`}>{settingsLabels["providers.*.plaintext_credentials"]}</label>
            <small id={`provider-${id}-plaintext-help`}>Applies when a request carries a credential over HTTP to a non-loopback address. Anyone on the network path can read it.</small>
          </div>
          <div class="val">
            <select
              id={`provider-${id}-plaintext`}
              class="text"
              aria-describedby={`provider-${id}-plaintext-help`}
              bind:value={() => provider.plaintext_credentials ?? "warn", (policy: PlaintextCredentialPolicy) => provider.plaintext_credentials = policy}
            >
              <option value="warn">Warn and send (default)</option>
              <option value="refuse">Block requests</option>
              <option value="allow">Send without warning</option>
            </select>
          </div>
        </div>
      {:else}
        <CodexProviderAuthentication providerId={id} {saved} state={signInState} {deviceCode} {onbegin} {oncheck} {oncopy} {onend} />
      {/if}
      {#if discoveryWaiting}<p role="status">The provider's listing is read once the provider changes are saved.</p>{/if}
      <ProviderModelManagement providerId={id} providerName={displayName} {models} modelEffortChoices={effortChoices} {defaultModel} {automaticDefault} {codexUsable} listingReadOnItsOwn={provider.protocol !== "codex"} supportsReasoningReplay={sendsEarlierReasoning} acceptsSuppliedReasoning={capabilities?.answer.accepts_supplied_reasoning ?? null} dropsEarlierReasoning={capabilities?.answer.drops_earlier_reasoning ?? null} carriesImages={capabilities?.answer.carries_images ?? false} readsImages={capabilities?.answer.reads_images ?? null} supportsTools={capabilities?.answer.supports_tools ?? null} {selected} {query} {listedCount} {isPersisting} bind:manualModelId {onmanualadd} onremove={onremovemodel} {ondefault} {onselect} {onquery} {onrefresh} />
    </div>
  {/if}
</section>

<style>
  .provider-section { border-top: 2px solid var(--ink); padding-top: 18px; position: relative; }
  .provider-section::before { content: "+"; position: absolute; top: -10px; left: -2px; width: 14px; height: 14px; display: flex; align-items: center; justify-content: center; background: var(--paper); color: var(--ink-orange); font-family: var(--font-mono); font-weight: 500; font-size: 14px; line-height: 1; }
  .provider-head { display: flex; align-items: stretch; gap: 4px; padding-bottom: 12px; }
  .provider-collapse { flex: 1; min-width: 0; display: grid; grid-template-columns: auto 1fr auto; align-items: center; gap: 12px; background: transparent; border: none; padding: 6px 4px; margin: 0; text-align: left; font: inherit; color: inherit; cursor: pointer; border-radius: 0; }
  .provider-collapse:hover { background: var(--rule-faint); }
  .provider-collapse:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .chevron { font-family: var(--font-mono); font-size: 14px; line-height: 1; color: var(--ink-soft); transition: transform 120ms ease; }
  .provider-head-text { min-width: 0; }
  .provider-collapse .credential-status { justify-self: end; }
  .provider-remove { flex-shrink: 0; align-self: center; background: transparent; border: 1px solid transparent; color: var(--ink-soft); font-size: 16px; line-height: 1; padding: 4px 8px; cursor: pointer; opacity: 0.6; transition: opacity 120ms ease, color 120ms ease, border-color 120ms ease; }
  .provider-remove:hover, .provider-remove:focus-visible { opacity: 1; color: var(--error); border-color: var(--rule-soft); }
  .provider-remove:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .provider-index { display: block; margin-bottom: 6px; font-family: var(--font-mono); font-weight: 500; font-size: var(--font-meta); line-height: 1; letter-spacing: 0.22em; text-transform: uppercase; color: var(--ink-soft); }
  .provider-index .ix { color: var(--ink-orange); }
  .provider-head h2 { margin: 0; font-family: var(--font-display); font-weight: 400; font-size: var(--font-display-3); line-height: 1; letter-spacing: 0.06em; text-transform: none; }
  .provider-meta-line { margin: 8px 0 0; display: flex; flex-wrap: wrap; gap: 6px 14px; font-family: var(--font-mono); font-size: var(--font-label-sm); color: var(--ink-soft); word-break: break-word; }
  .provider-meta-line span { display: inline-flex; align-items: center; gap: 14px; }
  .provider-meta-line span + span::before { content: "·"; color: var(--rule-soft); }
  .provider-meta-line .meta-protocol { color: var(--ink); letter-spacing: 0.06em; text-transform: uppercase; }
  .key-val { align-items: center; }
</style>
