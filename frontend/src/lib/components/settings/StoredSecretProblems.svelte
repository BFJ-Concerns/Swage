<!--
  The stored secrets that need the person's attention: one Swage cannot read,
  one too short to be hidden, or one left in the person's own password store
  after its end. Each says what is wrong and what can be done about it here.
  Nothing is shown while every secret is sound.
-->
<script lang="ts">
  import { removalWords } from "../../logins";
  import * as generated from "../../protocol/client";
  import type { SecretProblem } from "../../protocol/SecretProblem";
  import type { SecretResponse } from "../../protocol/SecretResponse";

  interface Props {
    problems: readonly SecretProblem[];
    secrets: readonly SecretResponse[];
    /** Read the secrets again, after a change made here. */
    changed: () => Promise<void>;
  }

  let { problems, secrets, changed }: Props = $props();

  let replacing = $state<string | null>(null);
  let replacement = $state("");
  let busy = $state(false);
  let error = $state<string | null>(null);
  let notice = $state("");

  const keptBySwage = (id: string) => secrets.find((secret) => secret.id === id)?.backend_kind === "managed";

  async function change<T>(act: () => Promise<T>, done: string | ((came: T) => string), failed: string): Promise<void> {
    if (busy) return;
    busy = true;
    error = null;
    notice = "";
    try {
      const came = await act();
      stopReplacing();
      notice = typeof done === "string" ? done : done(came);
      await changed();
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

{#if problems.length || error || notice}
  <section class="settings-group" aria-label="Stored secrets that need attention">
    <div class="settings-group-head"><h2>Stored secrets that need attention</h2></div>
    {#if problems.length}
      <ul class="ruled-list">
        {#each problems as problem (problem.secret_id)}
          <li>
            <p><strong>{problem.name}</strong><br />{problem.detail}</p>
            <div class="actions">
              {#if keptBySwage(problem.secret_id) && replacing !== problem.secret_id}
                <button type="button" class="btn small" aria-label={`Give ${problem.name} a new value`} disabled={busy} onclick={() => startReplacing(problem.secret_id)}>New value</button>
              {/if}
              {#if problem.kind === "left_in_own_store"}
                <button
                  type="button" class="btn small" aria-label={`Remove ${problem.name}`} disabled={busy}
                  onclick={() => change(() => generated.removeSecret(problem.secret_id), removalWords, "Nothing was changed. Try again.")}
                >Remove</button>
              {:else}<button
                type="button" class="btn small" aria-label={`Revoke ${problem.name}`} disabled={busy}
                onclick={() => change(() => generated.revokeSecret(problem.secret_id), `${problem.name} is revoked. If it is your Telegram bot token, restart Swage to stop the bot using it.`, "Failed to revoke the secret.")}
              >Revoke</button>{/if}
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
