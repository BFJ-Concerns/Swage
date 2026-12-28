<!--
  The stored secrets that need the person's attention: one Swage cannot read,
  one too short to be hidden, or one left in the person's own password store
  after its end. Each says what is wrong and what can be done about it here.
  Nothing is shown while every secret is sound.
-->
<script lang="ts">
  import { removalWords, revocationWords } from "../../logins";
  import * as generated from "../../protocol/client";
  import type { SecretProblem } from "../../protocol/SecretProblem";
  import type { SecretResponse } from "../../protocol/SecretResponse";

  interface Props {
    problems: readonly SecretProblem[];
    secrets: readonly SecretResponse[];
    /** Read the secrets again, after a change made here. */
    changed: () => Promise<void>;
    onEdited?: (id: string, edited: boolean) => void;
  }

  let { problems, secrets, changed, onEdited }: Props = $props();

  /** The new values being typed, by secret. */
  let replacements = $state<Record<string, string>>({});
  const id = $props.id();
  const edited = $derived(problems.some((problem) => Boolean(replacements[problem.secret_id])));
  $effect(() => {
    if (!edited || !onEdited) return;
    const report = onEdited;
    report(id, true);
    return () => report(id, false);
  });
  let busy = $state(false);
  let error = $state<string | null>(null);
  let notice = $state("");

  const isAKeyFile = (id: string) => secrets.some((secret) => secret.id === id && secret.material_kind === "ssh_key");
  const takesAValue = (id: string) => secrets.some((secret) => secret.id === id && (secret.backend_kind === "managed" || secret.in_own_store));

  async function change<T>(act: () => Promise<T>, done: string | ((came: T) => string), failed: string, finished?: () => void): Promise<void> {
    if (busy) return;
    busy = true;
    error = null;
    notice = "";
    try {
      const came = await act();
      finished?.();
      notice = typeof done === "string" ? done : done(came);
      await changed();
    } catch (err) {
      error = err instanceof Error ? err.message : failed;
      // A change that failed can leave another entry to be told of.
      await changed();
    } finally {
      busy = false;
    }
  }

  function replace(event: SubmitEvent, problem: SecretProblem): void {
    event.preventDefault();
    void change(
      () => generated.rotateSecret(problem.secret_id, { value: replacements[problem.secret_id] }),
      `${problem.name} has its new value.`,
      "Failed to save the value.",
      () => stopReplacing(problem.secret_id),
    );
  }

  function startReplacing(id: string): void {
    replacements[id] = "";
  }

  function stopReplacing(id: string): void {
    delete replacements[id];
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
              {#if takesAValue(problem.secret_id) && !(problem.secret_id in replacements)}
                <button type="button" class="btn small" aria-label={`Give ${problem.name} a new value`} disabled={busy} onclick={() => startReplacing(problem.secret_id)}>New value</button>
              {/if}
              {#if problem.kind === "left_in_own_store" && !secrets.some((secret) => secret.id === problem.secret_id)}
                <button
                  type="button" class="btn small" aria-label={`Clear notice for ${problem.name}`} disabled={busy}
                  onclick={() => change(() => generated.removeSecret(problem.secret_id), "Notice cleared. Nothing was deleted from your password store.", "Could not clear the notice. Try again.")}
                >Clear notice</button>
              {:else if problem.kind === "left_in_own_store"}
                <button
                  type="button" class="btn small" aria-label={`Remove ${problem.name}`} disabled={busy}
                  onclick={() => change(() => generated.removeSecret(problem.secret_id), removalWords, "Nothing was changed. Try again.")}
                >Remove</button>
              {:else}<button
                type="button" class="btn small" aria-label={`Revoke ${problem.name}`} disabled={busy}
                onclick={() => change(() => generated.revokeSecret(problem.secret_id), revocationWords(problem.name), "Failed to revoke the secret.")}
              >Revoke</button>{/if}
            </div>
            {#if problem.secret_id in replacements}
              <form class="actions" inert={busy} onsubmit={(event) => replace(event, problem)}>
                {#if isAKeyFile(problem.secret_id)}
                  <textarea class="input mono" rows="4" autocomplete="off" spellcheck="false" aria-label={`New value for ${problem.name}`} bind:value={replacements[problem.secret_id]} {@attach (field) => field.focus()}></textarea>
                {:else}
                  <input class="input" type="password" autocomplete="new-password" aria-label={`New value for ${problem.name}`} bind:value={replacements[problem.secret_id]} {@attach (field) => field.focus()} />
                {/if}
                <button type="submit" class="btn small primary" disabled={busy || !replacements[problem.secret_id]}>Save</button>
                <button type="button" class="btn small" disabled={busy} onclick={() => stopReplacing(problem.secret_id)}>Cancel</button>
                {#if replacements[problem.secret_id]}<small>The new value is not saved until you choose “Save”.</small>{/if}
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
