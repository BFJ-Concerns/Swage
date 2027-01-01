<!--
  How the agent of a session that has not started will run. It shows what
  the session's topic, or the install, gives, and follows a change of topic
  until the person picks a way here; the session then starts under theirs.

  Starting with no limits is confirmed first, as switching a session to it
  is, and as there, not again once the person has said never to ask.
-->
<script lang="ts">
  import { listRememberedAnswers } from "../protocol/client";
  import type { ChosenPermissions } from "../types";
  import { meaningOf, needsConfirming, type PermissionChoice } from "../ways-of-running";
  import PermissionSelect from "./PermissionSelect.svelte";

  interface Props {
    /** What the topic or the install starts a session with; null until known. */
    given: PermissionChoice | null;
    sandboxEnabled: boolean;
    questionsSkipped?: boolean;
    chosen: ChosenPermissions | null;
    onChoose: (chosen: ChosenPermissions) => void;
  }

  let { given, sandboxEnabled, questionsSkipped = false, chosen, onChoose }: Props = $props();

  const current = $derived<PermissionChoice | null>(chosen ?? given);
  // What waits to be confirmed, or null.
  let confirming = $state<PermissionChoice | null>(null);
  let confirmButton: HTMLButtonElement | undefined = $state();

  $effect(() => { if (confirming) confirmButton?.focus(); });

  async function choose(next: PermissionChoice): Promise<void> {
    // Only another way is confirmed: one already confirmed stays so.
    if (chosen && next.preset === chosen.preset) return onChoose({ ...next, confirmed: chosen.confirmed });
    if (needsConfirming(given?.preset ?? null, next.preset) && !(await neverAsks())) confirming = next;
    else onChoose({ ...next, confirmed: false });
  }

  /** Whether the person has said a switch to no limits is not to be
   *  confirmed. The gateway decides it again as the session starts. */
  async function neverAsks(): Promise<boolean> {
    try {
      const { answers } = await listRememberedAnswers();
      return answers.some((answer) =>
        answer.subject.kind === "unrestricted" && answer.remembered_for.scope === "everywhere");
    } catch (error) {
      console.warn("Could not read the remembered answers, so this is confirmed:", error);
      return false;
    }
  }
</script>

<PermissionSelect
  choice={current}
  {sandboxEnabled}
  {questionsSkipped}
  disabled={confirming !== null}
  onChoose={(next) => void choose(next)}
/>
{#if confirming}
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="confirm" onkeydown={(event) => { if (event.key === "Escape") confirming = null; }}>
    <div class="card float" role="alertdialog" aria-labelledby="draft-no-limits" aria-describedby="draft-no-limits-meaning" tabindex="-1">
      <h2 id="draft-no-limits">Start this session with no limits?</h2>
      <p id="draft-no-limits-meaning">{meaningOf(confirming)}</p>
      <div class="actions">
        <button
          type="button"
          class="btn primary"
          bind:this={confirmButton}
          onclick={() => {
            const next = confirming;
            confirming = null;
            if (next) onChoose({ ...next, confirmed: true });
          }}
        >Start with no limits</button>
        <button type="button" class="btn quiet" onclick={() => (confirming = null)}>Cancel</button>
      </div>
    </div>
  </div>
{/if}

<style>
  /* It hangs below the header, where the question a switch waits on does. */
  .confirm {
    position: absolute;
    z-index: 15;
    left: 0;
    right: 0;
    top: 100%;
  }

  .card {
    max-width: 34rem;
    margin: 0 auto;
    padding: var(--space-4);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    line-height: 1.5;
  }

  .card h2 {
    margin-bottom: var(--space-1);
    color: var(--ink);
    font-size: var(--font-body-lg);
    font-weight: 600;
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
    margin-top: var(--space-3);
  }
</style>
