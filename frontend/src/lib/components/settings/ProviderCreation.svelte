<script lang="ts">
  import { SETTINGS_LABELS } from "../../settings-labels";
  import type { ProviderProtocol } from "../../types";

  export type ProviderKind = "OpenAi" | "OpenAiResponses" | "Anthropic" | "Google" | "OpenRouter" | "OpenAiCompatible" | "Plugin" | "Codex";
  export type ProviderKindDefinition = { id: ProviderKind; label: string; description: string; protocol: ProviderProtocol };
  /** An installed plugin's model provider adapter, as `<plugin>/<provider>`. */
  export type ProviderAdapterChoice = { value: string; label: string };
  /** What an endpoint kind's form collects before the provider is added. */
  export type EndpointDraft = { name: string; baseUrl: string; adapter: string };

  interface Props {
    kinds: readonly ProviderKindDefinition[];
    adapters: readonly ProviderAdapterChoice[];
    onpick: (kind: ProviderKindDefinition) => void;
    // Adds a provider whose kind needs its endpoint named first; answers
    // the reason it cannot be added, or null once it is.
    onconnect: (kind: ProviderKindDefinition, draft: EndpointDraft) => string | null;
    onclearerror: () => void;
  }

  let { kinds, adapters, onpick, onconnect, onclearerror }: Props = $props();
  let adding = $state(false);
  let endpoint = $state<{ kind: ProviderKindDefinition; draft: EndpointDraft } | null>(null);
  let connectError = $state<string | null>(null);
  const placeholders: Partial<Record<ProviderKind, { name: string; baseUrl: string }>> = {
    OpenAiCompatible: { name: "My OpenAI proxy", baseUrl: "https://api.example.com/v1" },
    Plugin: { name: "My model endpoint", baseUrl: "https://models.example.com/v1" },
  };

  // Kinds that cannot be added until their endpoint is named.
  function needsEndpoint(kind: ProviderKindDefinition): boolean {
    return kind.id === "OpenAiCompatible" || kind.id === "Plugin";
  }

  function toggle(): void {
    adding = !adding;
    if (!adding) endpoint = null;
    connectError = null;
    onclearerror();
  }

  function pick(kind: ProviderKindDefinition): void {
    if (needsEndpoint(kind)) {
      endpoint = endpoint?.kind.id === kind.id ? null : { kind, draft: { name: "", baseUrl: "", adapter: adapters.length === 1 ? adapters[0].value : "" } };
      connectError = null;
      onclearerror();
      return;
    }
    onpick(kind);
    adding = false;
    endpoint = null;
  }

  function connect(): void {
    if (!endpoint) return;
    connectError = onconnect(endpoint.kind, endpoint.draft);
    if (!connectError) {
      adding = false;
      endpoint = null;
    }
  }
</script>

<div class="field">
  <div class="key">
    Add provider
    <small>Pick a kind. Swage generates the internal config key.</small>
  </div>
  <div class="val val-stack">
    {#if !adding}
      <div class="opt-row">
        <button type="button" class="opt opt-anchor" onclick={toggle}>
          <span class="anchor-mark" aria-hidden="true">+</span><span>Add provider</span>
        </button>
      </div>
    {:else}
      <div class="opt-row add-row">
        {#each kinds as kind (kind.id)}
          <button type="button" class="opt opt-pick" class:active={endpoint?.kind.id === kind.id} onclick={() => pick(kind)}>
            <span class="pick-mark" aria-hidden="true">+</span><span>{kind.label}<small class="kind-guidance">{kind.description}</small></span>
          </button>
        {/each}
        <button type="button" class="opt opt-cancel" onclick={toggle}><span aria-hidden="true">×</span><span>Cancel</span></button>
      </div>
      {#if endpoint}
        <div class="search-row compatible-form">
          <div class="compatible-field">
            <label class="key" for="compatible-name">Provider name</label>
            <input id="compatible-name" type="text" class="text search" bind:value={endpoint.draft.name} placeholder={placeholders[endpoint.kind.id]?.name} autocomplete="off" />
          </div>
          {#if endpoint.kind.id === "Plugin"}
            <div class="compatible-field">
              <label class="key" for="compatible-adapter">{SETTINGS_LABELS["providers.*.adapter"]}</label>
              <select id="compatible-adapter" class="text" value={endpoint.draft.adapter} onchange={(event) => { if (endpoint) endpoint.draft.adapter = event.currentTarget.value; connectError = null; }} aria-describedby="compatible-adapter-help">
                <option value="" disabled>Choose an adapter</option>
                {#each adapters as adapter (adapter.value)}<option value={adapter.value}>{adapter.label}</option>{/each}
              </select>
              <small id="compatible-adapter-help" class="field-help">The installed plugin that translates this endpoint's requests and replies.</small>
            </div>
          {/if}
          <div class="compatible-field">
            <label class="key" for="compatible-base-url">{SETTINGS_LABELS["providers.*.base_url"]}</label>
            <input id="compatible-base-url" type="text" class="text" value={endpoint.draft.baseUrl} oninput={(event) => { if (endpoint) endpoint.draft.baseUrl = event.currentTarget.value; connectError = null; }} placeholder={placeholders[endpoint.kind.id]?.baseUrl} autocomplete="off" aria-describedby="compatible-base-url-help compatible-base-url-error" />
            <small id="compatible-base-url-help" class="field-help">{endpoint.kind.id === "Plugin" ? "The endpoint the adapter's routes are relative to." : "Override the provider's canonical endpoint."}</small>
            <p id="compatible-base-url-error" class="field-error" role="alert">{connectError ?? ""}</p>
          </div>
          <button type="button" class="opt opt-pick" onclick={connect}><span class="pick-mark" aria-hidden="true">+</span><span>Connect</span></button>
        </div>
      {/if}
    {/if}
  </div>
</div>

<style>
  .kind-guidance { display: block; max-width: 32ch; margin-top: 6px; font-family: var(--font-body); font-size: var(--font-label-sm); line-height: 1.4; text-transform: none; letter-spacing: 0; }
  .opt-anchor { padding: 7px 16px 7px 7px; gap: 12px; border-width: 1.5px; }
  .opt-anchor .anchor-mark { display: inline-flex; align-items: center; justify-content: center; width: 22px; height: 22px; margin: -1px 0; border: 1px solid currentColor; color: var(--ink-orange); font-family: var(--font-mono); font-weight: 500; font-size: 14px; line-height: 1; }
  .opt-anchor:hover:not(:disabled):not(.active) { background: var(--paper); }
  .opt-anchor:hover:not(:disabled):not(.active)::before { content: ""; position: absolute; inset: 0; background: var(--accent); transform: translate(var(--offset), var(--offset)); z-index: -1; mix-blend-mode: var(--shadow-blend); opacity: var(--shadow-opacity); pointer-events: none; }
  .opt-anchor:hover:not(:disabled) .anchor-mark { color: var(--accent); }
  .opt-pick { gap: 8px; padding-left: 10px; }
  .opt-pick .pick-mark { font-family: var(--font-mono); font-weight: 500; font-size: 13px; line-height: 1; color: var(--ink-orange); letter-spacing: 0; }
  .opt-pick.active .pick-mark, .opt-pick:hover:not(:disabled):not(.active) .pick-mark { color: inherit; }
  .opt-cancel { gap: 6px; border-color: transparent; color: var(--ink-soft); padding-left: 10px; padding-right: 10px; }
  .opt-cancel:hover:not(:disabled) { background: transparent; color: var(--ink-orange); }
  .add-row > .opt { animation: chip-in 220ms cubic-bezier(0.4, 0, 0.2, 1) backwards; }
  .add-row > .opt:nth-child(1) { animation-delay: 0ms; }
  .add-row > .opt:nth-child(2) { animation-delay: 35ms; }
  .add-row > .opt:nth-child(3) { animation-delay: 70ms; }
  .add-row > .opt:nth-child(4) { animation-delay: 105ms; }
  .add-row > .opt:nth-child(5) { animation-delay: 140ms; }
  .add-row > .opt:nth-child(6) { animation-delay: 200ms; }
  .text.search { max-width: 320px; }
  .search-row, .opt-row { display: flex; gap: 8px; flex-wrap: wrap; }
  .compatible-form { flex-wrap: wrap; }
  .compatible-field { display: flex; flex-direction: column; gap: 4px; min-width: 220px; flex: 1; }
  .compatible-field .key { font-size: var(--font-meta); color: var(--ink-soft); }
  .field-help { font-family: var(--font-body); font-size: var(--font-label-sm); color: var(--ink-soft); }
  .field-error { margin: 0; font-family: var(--font-mono); font-size: var(--font-label-sm); color: var(--error); min-height: 0; }
  .field-error:empty { display: none; }
  @keyframes chip-in { from { opacity: 0; transform: translateX(-6px); } to { opacity: 1; transform: translateX(0); } }
  @media (prefers-reduced-motion: reduce) { .add-row > .opt { animation: none; } }
</style>
