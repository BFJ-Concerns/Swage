<!--
  The stored secrets that need the person's attention: one Swage cannot read,
  or one too short to be hidden. Each says what is wrong and can be given its
  value again or revoked here. Nothing is shown while every secret is sound.
-->
<script lang="ts">
  import { onMount } from "svelte";
  import * as generated from "../../protocol/client";
  import type { SecretListResponse } from "../../protocol/SecretListResponse";
  import type { SecretProblem } from "../../protocol/SecretProblem";

  let listed = $state<SecretListResponse | null>(null);
  let replacing = $state<string | null>(null);
  let replacement = $state("");
  let busy = $state(false);
  let loadError = $state<string | null>(null);
  let error = $state<string | null>(null);
  let notice = $state("");

  const keptBySwage = (id: string) =>
    listed?.secrets.find((secret) => secret.id === id)?.backend_kind === "managed";

  onMount(load);

  async function load(): Promise<void> {
    loadError = null;
    try {
      listed = await generated.listSecrets();
    } catch (err) {
      loadError = err instanceof Error ? err.message : "Failed to check the stored secrets.";
    }
  }

  async function change(act: () => Promise<unknown>, done: string, failed: string): Promise<void> {
    if (busy) return;
    busy = true;
    error = null;
    notice = "";
    try {
      await act();
      stopReplacing();
      notice = done;
      await load();
    } catch (err) {
      error = err instanceof Error ? err.message : failed;
    } finally {
      busy = false;
    }
  }

  function replace(event: SubmitEvent, problem: SecretProblem): void {
    event.preventDefault();
    void change(
      () => generated.rotateSecret(problem.secret_id, { value: replacement }),
      `${problem.name} has its new value.`,
      "Failed to save the value.",
    );
  }

  function startReplacing(id: string): void {
    replacing = id;
    replacement = "";
  }

  function stopReplacing(): void {
    replacing = null;
    replacement = "";
  }
</script>

{#if listed?.problems.length || loadError || error || notice}
  <section class="settings-group" aria-label="Stored secrets that need attention">
    <div class="settings-group-head"><h2>Stored secrets that need attention</h2></div>
    {#if loadError}
      <p class="notice error" role="alert"><span>{loadError}</span> <button type="button" class="btn small" onclick={load}>Try again</button></p>
    {/if}
    {#if listed?.problems.length}
      <ul class="ruled-list">
        {#each listed.problems as problem (problem.secret_id)}
          <li>
            <p><strong>{problem.name}</strong><br />{problem.detail}</p>
            <div class="actions">
              {#if keptBySwage(problem.secret_id) && replacing !== problem.secret_id}
                <button type="button" class="btn small" aria-label={`Give ${problem.name} a new value`} disabled={busy} onclick={() => startReplacing(problem.secret_id)}>New value</button>
              {/if}
              <button
                type="button" class="btn small" aria-label={`Revoke ${problem.name}`} disabled={busy}
                onclick={() => change(() => generated.revokeSecret(problem.secret_id), `${problem.name} is revoked. If it is your Telegram bot token, restart Swage to stop the bot using it.`, "Failed to revoke the secret.")}
              >Revoke</button>
            </div>
            {#if replacing === problem.secret_id}
              <form class="actions" onsubmit={(event) => replace(event, problem)}>
                <input class="input" type="password" autocomplete="new-password" aria-label={`New value for ${problem.name}`} bind:value={replacement} {@attach (field) => field.focus()} />
                <button type="submit" class="btn small primary" disabled={busy || !replacement}>Save</button>
                <button type="button" class="btn small" disabled={busy} onclick={stopReplacing}>Cancel</button>
              </form>
            {/if}
          </li>
        {/each}
      </ul>
    {/if}
    {#if error}<p class="notice error" role="alert"><span>{error}</span></p>{/if}
    {#if notice}<p class="notice success" role="status"><span>{notice}</span></p>{/if}
  </section>
{/if}

<style>
  li {
    display: grid;
    gap: var(--space-2);
    padding: 0.5rem 0;
    font-size: var(--font-body-sm);
  }

  p {
    overflow-wrap: anywhere;
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
  }
</style>
