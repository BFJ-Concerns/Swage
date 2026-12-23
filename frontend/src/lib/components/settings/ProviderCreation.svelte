<!--
  Adding a provider: choose its kind, and for a kind with no address of its
  own, say where it is. The provider then appears in the list, open, ready
  for its key.
-->
<script lang="ts">
  import Icon from "../Icon.svelte";
  import { settingsLabels } from "../../protocol/settings-labels";
  import type { ProviderProtocol } from "../../types";

  export type ProviderKind = "OpenAi" | "OpenAiResponses" | "Anthropic" | "Google" | "OpenRouter" | "OpenAiCompatible" | "Plugin" | "Codex" | "Antigravity" | "ClaudeSubscription";
  export type ProviderKindDefinition = { id: ProviderKind; label: string; description: string; protocol: ProviderProtocol };
  /** An installed plugin's model provider adapter, by function or package. */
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
    /** Whether any provider exists yet: with none, adding the first is the page's one job. */
    hasProviders: boolean;
  }

  let { kinds, adapters, onpick, onconnect, onclearerror, hasProviders }: Props = $props();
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

<div class="creation">
  {#if !adding}
    <button type="button" class="btn" class:primary={!hasProviders} class:reactive={!hasProviders} onclick={toggle}>
      <Icon name="plus" size={0.8} /><span>Add provider</span>
    </button>
  {:else}
    <div class="kinds float" role="group" aria-label="Kind of provider">
      <div class="kinds-head">
        <h3>What kind of provider?</h3>
        <button type="button" class="btn small quiet" onclick={toggle}>Cancel</button>
      </div>
      <ul>
        {#each kinds as kind (kind.id)}
          <li>
            <button type="button" class="kind reactive" aria-pressed={endpoint?.kind.id === kind.id} onclick={() => pick(kind)}>
              <span class="kind-name">{kind.label}</span>
              <span class="kind-guidance">{kind.description}</span>
            </button>
          </li>
        {/each}
      </ul>
      {#if endpoint}
        <form class="endpoint" onsubmit={(event) => { event.preventDefault(); connect(); }}>
          <label class="stack" for="compatible-name">
            <span>Provider name</span>
            <input id="compatible-name" type="text" class="input" bind:value={endpoint.draft.name} placeholder={placeholders[endpoint.kind.id]?.name} autocomplete="off" />
          </label>
          {#if endpoint.kind.id === "Plugin"}
            <label class="stack" for="compatible-adapter">
              <span>{settingsLabels["providers.*.adapter"]}</span>
              <select id="compatible-adapter" class="input" value={endpoint.draft.adapter} onchange={(event) => { if (endpoint) endpoint.draft.adapter = event.currentTarget.value; connectError = null; }} aria-describedby="compatible-adapter-help">
                <option value="" disabled>Choose an adapter</option>
                {#each adapters as adapter (adapter.value)}<option value={adapter.value}>{adapter.label}</option>{/each}
              </select>
              <small id="compatible-adapter-help" class="field-help">The installed plugin that translates this endpoint's requests and replies.</small>
            </label>
          {/if}
          <label class="stack" for="compatible-base-url">
            <span>{settingsLabels["providers.*.base_url"]}</span>
            <input id="compatible-base-url" type="text" class="input" value={endpoint.draft.baseUrl} oninput={(event) => { if (endpoint) endpoint.draft.baseUrl = event.currentTarget.value; connectError = null; }} placeholder={placeholders[endpoint.kind.id]?.baseUrl} aria-invalid={!!connectError} aria-describedby="compatible-base-url-help compatible-base-url-error" autocomplete="off" />
            <small id="compatible-base-url-help" class="field-help">{endpoint.kind.id === "Plugin" ? "The address the adapter's routes are relative to." : "The address requests are sent to, usually ending in /v1."}</small>
          </label>
          <p id="compatible-base-url-error" class="setting-error" role="alert">{connectError ?? ""}</p>
          <div><button type="submit" class="btn primary reactive">Add this provider</button></div>
        </form>
      {/if}
    </div>
  {/if}
</div>

<style>
  .creation {
    padding: var(--space-3) 0 var(--space-2);
  }

  .kinds {
    padding: var(--space-3);
  }

  .kinds-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-3);
    padding: 0 var(--space-1) var(--space-2);
  }

  h3 {
    font-size: var(--font-body-lg);
    font-weight: 600;
  }

  ul {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(15rem, 1fr));
    gap: var(--space-2);
    list-style: none;
  }

  .kind {
    display: grid;
    gap: var(--space-1);
    width: 100%;
    height: 100%;
    padding: var(--space-3);
    border: var(--border);
    border-radius: var(--radius);
    text-align: left;
    transition: border-color 0.15s, background 0.15s;
  }

  .kind:hover {
    border-color: var(--rule-strong);
    background: var(--surface-2);
  }

  .kind[aria-pressed="true"] {
    border-color: var(--accent);
    background: var(--surface-2);
  }

  .kind-name {
    font-weight: 600;
  }

  .kind-guidance {
    color: var(--ink-mute);
    font-size: var(--font-label-md);
    line-height: 1.4;
  }

  .endpoint {
    display: grid;
    gap: var(--space-3);
    max-width: 32rem;
    margin-top: var(--space-4);
    padding: var(--space-4) var(--space-1) var(--space-1);
    border-top: var(--border);
  }

  .stack {
    display: grid;
    gap: var(--space-1);
    color: var(--ink-soft);
    font-size: var(--font-label-md);
  }

  .field-help {
    color: var(--ink-mute);
  }

  .setting-error:empty {
    display: none;
  }
</style>
