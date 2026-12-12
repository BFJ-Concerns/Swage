<script lang="ts">
  import { onMount } from "svelte";
  import { listPluginSecrets } from "../api/plugins";
  import type { PluginSummary } from "../protocol/PluginSummary";
  import type { SecretResponse } from "../protocol/SecretResponse";
  import type { SetPluginSecretBinding } from "../protocol/SetPluginSecretBinding";

  interface Props {
    plugin: PluginSummary;
    disabled: boolean;
    onchange: (plugin: PluginSummary, binding: SetPluginSecretBinding) => Promise<void>;
  }

  let { plugin, disabled, onchange }: Props = $props();
  let inventory = $state<SecretResponse[]>([]);
  let choices = $state<Record<string, string>>({});
  let loading = $state(false);
  let inventoryError = $state<string | null>(null);

  const canGrant = $derived(plugin.profile === "isolate" && plugin.service.state !== "failed");
  const eligible = $derived(inventory.filter((secret) =>
    secret.status === "active" &&
    (secret.scope_kind === "global" || (secret.scope_kind === "plugin" && secret.scope_id === plugin.name))
  ));

  onMount(() => { if (canGrant) void loadInventory(); });

  async function loadInventory() {
    loading = true;
    inventoryError = null;
    try {
      inventory = (await listPluginSecrets()).secrets;
    } catch (error) {
      inventoryError = error instanceof Error ? error.message : "Failed to load held secrets.";
    } finally {
      loading = false;
    }
  }

  function grantLabel(secretId: string): string {
    const secret = inventory.find((entry) => entry.id === secretId);
    if (!secret) return "Grant recorded";
    return secret.status === "active" ? `Granted ${secret.name}` : `${secret.name} is revoked`;
  }
</script>

{#if loading}
  <p role="status">Reading the secrets held…</p>
{:else if inventoryError}
  <p role="alert">{inventoryError} <button type="button" class="text-btn" onclick={loadInventory}>Read them again</button></p>
{:else if canGrant && eligible.length === 0}
  <p>No secret is held that this plugin could be given.</p>
{/if}

<ul>
  {#each plugin.secrets as secret (secret.name)}
    <li>
      <span><code>{secret.name}</code> — {secret.description}</span>
      {#if plugin.profile === "isolate"}
        <span role="status">{secret.secret_id ? grantLabel(secret.secret_id) : "Not given a secret"}</span>
        <div class="controls">
          {#if canGrant && eligible.length}
            <select class="input" aria-label={`Held secret for ${secret.name}`} bind:value={choices[secret.name]} {disabled}>
              <option value="">Choose a secret</option>
              {#each eligible as held (held.id)}
                <option value={held.id} disabled={secret.secret_id === held.id}>{held.name}</option>
              {/each}
            </select>
            <button
              type="button"
              class="btn small primary"
              aria-label={`Grant ${secret.name}`}
              disabled={disabled || !choices[secret.name] || secret.secret_id === choices[secret.name]}
              onclick={() => void onchange(plugin, {
                action: "grant", name: secret.name, revision: plugin.revision, secret_id: choices[secret.name],
              })}
            >Grant</button>
          {/if}
          {#if secret.secret_id}
            <button
              type="button"
              class="btn small"
              aria-label={`Revoke ${secret.name}`}
              {disabled}
              onclick={() => void onchange(plugin, {
                action: "revoke", name: secret.name, revision: plugin.revision,
              })}
            >Revoke</button>
          {/if}
        </div>
      {/if}
    </li>
  {/each}
</ul>

<style>
  p {
    padding-bottom: var(--space-2);
    color: var(--ink-mute);
    font-size: var(--font-body-sm);
  }

  ul {
    display: grid;
    gap: var(--space-3);
    list-style: none;
  }

  li {
    display: grid;
    gap: var(--space-1);
    font-size: var(--font-body-sm);
  }

  code {
    font-family: var(--font-mono);
    font-size: var(--font-label-md);
  }

  [role="status"] {
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .controls {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-2);
  }

  select {
    width: auto;
    max-width: 100%;
  }
</style>
