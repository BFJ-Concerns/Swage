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
  <p role="status">Loading held secrets…</p>
{:else if inventoryError}
  <p role="alert">{inventoryError} <button type="button" onclick={loadInventory}>Retry</button></p>
{:else if canGrant && eligible.length === 0}
  <p>No active held secrets are available for this plugin.</p>
{/if}

<ul>
  {#each plugin.secrets as secret (secret.name)}
    <li>
      <span><code>{secret.name}</code> — {secret.description}</span>
      {#if plugin.profile === "isolate"}
        <span role="status">{secret.secret_id ? grantLabel(secret.secret_id) : "No grant"}</span>
        <div class="controls">
          {#if canGrant && eligible.length}
            <select aria-label={`Held secret for ${secret.name}`} bind:value={choices[secret.name]} {disabled}>
              <option value="">Choose a held secret</option>
              {#each eligible as held (held.id)}
                <option value={held.id} disabled={secret.secret_id === held.id}>{held.name}</option>
              {/each}
            </select>
            <button
              type="button"
              class="grant"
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
  p { margin: 0 0 8px; }
  ul { margin: 0; padding: 0; list-style: none; display: grid; gap: 12px; }
  li { display: grid; gap: 4px; }
  .controls { display: flex; align-items: center; flex-wrap: wrap; gap: 6px; }
  select, button {
    min-height: 32px;
    border: 1px solid var(--ink);
    background: var(--paper);
    color: var(--ink);
    font: inherit;
    padding: 4px 8px;
  }
  select { max-width: 100%; }
  button { cursor: pointer; }
  .grant { background: var(--ink); color: var(--paper); }
  button:disabled { opacity: .5; cursor: default; }
</style>
