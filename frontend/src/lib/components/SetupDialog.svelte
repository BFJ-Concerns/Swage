<!--
  What a new install asks before it is used: how its agents run. The way
  offered first is already chosen, so Enter alone answers it, and skipping
  the question writes that one too. An install that has answered is not asked
  again, and a window whose answer comes after another's is told so, with how
  agents run now.
-->
<script lang="ts">
  import { onMount } from "svelte";
  import { answerSetup, getSetup } from "../protocol/client";
  import type { PermissionPreset } from "../protocol/PermissionPreset";
  import type { SetupResponse } from "../protocol/SetupResponse";
  import { hostSandboxFound } from "../stores/host-sandbox";
  import { OFFERED_WAYS, THE_SHORT_LIST, WAYS_OF_RUNNING, limitWarning } from "../ways-of-running";

  /** Called once the choice is saved. */
  let { onAnswered }: { onAnswered?: () => void } = $props();

  let setup = $state<SetupResponse | null>(null);
  let chosen = $state<PermissionPreset>("workspace");
  let busy = $state(false);
  let error = $state<string | null>(null);
  /** What this window asked for, where an answer already stood. */
  let tooLate = $state<PermissionPreset | null>(null);
  let dialog: HTMLDialogElement | undefined = $state();

  const waiting = $derived(setup?.waiting ?? false);
  const first = $derived(setup?.offered_first ?? "workspace");
  const ways = $derived([first, ...OFFERED_WAYS.filter((way) => way !== first)]);
  const warning = $derived(limitWarning(chosen, $hostSandboxFound?.sandbox_enabled ?? true, $hostSandboxFound));

  onMount(async () => {
    try {
      setup = await getSetup();
      chosen = setup.offered_first;
    } catch (cause) {
      // The question waits on the gateway and is asked at the next visit.
      console.warn("Could not read whether this install has been set up:", cause);
    }
  });

  $effect(() => { if (waiting) dialog?.showModal(); });

  async function answer(preset: PermissionPreset | null): Promise<void> {
    if (busy) return;
    busy = true;
    error = null;
    try {
      setup = await answerSetup(preset === null ? {} : { permission_preset: preset });
      onAnswered?.();
    } catch (cause) {
      error = cause instanceof Error ? cause.message : "Your choice could not be saved. Try again.";
      // Another window may have answered meanwhile, and its answer stands.
      try {
        const now = await getSetup();
        if (!now.waiting) tooLate = preset ?? now.offered_first;
        setup = now;
      } catch {
        // The failure above is what the person is told.
      }
    } finally {
      busy = false;
    }
  }

  function close(): void {
    tooLate = null;
    onAnswered?.();
  }
</script>

{#if setup && tooLate}
  <dialog
    {@attach (shown) => (shown as HTMLDialogElement).showModal()}
    class="float"
    aria-labelledby="setup-answered-title"
    aria-describedby="setup-answered"
    oncancel={(event) => { event.preventDefault(); close(); }}
  >
    <form onsubmit={(event) => { event.preventDefault(); close(); }}>
      <div class="scroll">
        <h1 id="setup-answered-title">How your agents run was already chosen</h1>
        <div id="setup-answered">
          {#if tooLate !== setup.in_force}
            <p>Another window answered first, so your choice of “{WAYS_OF_RUNNING[tooLate].name}” was not saved.</p>
          {/if}
          <p>New sessions start with “{WAYS_OF_RUNNING[setup.in_force].name}”. {WAYS_OF_RUNNING[setup.in_force].meaning}</p>
          <p>You can change this at any time in Settings, under Security.</p>
        </div>
      </div>
      <div class="actions">
        <button type="submit" class="btn primary">Continue</button>
      </div>
    </form>
  </dialog>
{:else if waiting}
  <dialog
    bind:this={dialog}
    class="float"
    aria-labelledby="setup-title"
    aria-describedby="setup-lead"
    oncancel={(event) => { event.preventDefault(); void answer(null); }}
  >
    <form onsubmit={(event) => { event.preventDefault(); void answer(chosen); }}>
      <div class="scroll">
        <h1 id="setup-title">How should your agents run?</h1>
        <p id="setup-lead">This is what every new session starts with. You can choose differently for a topic or a single session, and change it at any time in Settings, under Security.</p>
        <fieldset disabled={busy}>
          <legend class="sr-only">How agents run in new sessions</legend>
          {#each ways as way (way)}
            <label class="way" class:chosen={chosen === way}>
              <!-- svelte-ignore a11y_autofocus -->
              <input type="radio" name="way" value={way} bind:group={chosen} autofocus={way === first} aria-labelledby={`setup-${way}-name`} aria-describedby={`setup-${way}`} />
              <span class="words">
                <span class="name" id={`setup-${way}-name`}>{WAYS_OF_RUNNING[way].name}</span>
                <span class="meaning" id={`setup-${way}`}>{WAYS_OF_RUNNING[way].meaning}</span>
              </span>
            </label>
          {/each}
        </fieldset>
        <p class="short-list">{THE_SHORT_LIST}</p>
        <div aria-live="polite">{#if warning}<p class="notice warning"><span>{warning}</span></p>{/if}</div>
        {#if error}<p class="notice error" role="alert"><span>{error}</span></p>{/if}
      </div>
      <div class="actions">
        <button type="submit" class="btn primary" disabled={busy}>{busy ? "Saving…" : "Use this"}</button>
        <button type="button" class="btn quiet" disabled={busy} onclick={() => void answer(null)}>Skip and use “{WAYS_OF_RUNNING[first].name}”</button>
      </div>
    </form>
  </dialog>
{/if}

<style>
  dialog {
    width: min(42rem, calc(100vw - 2 * var(--space-3)));
    max-height: calc(100dvh - 2 * var(--space-3));
    margin: auto;
    padding: 0;
    overflow: hidden;
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    line-height: 1.5;
  }

  dialog::backdrop {
    background: color-mix(in srgb, var(--ground) 82%, transparent);
  }

  /* The buttons stay in reach while the ways scroll on a small screen. */
  form {
    display: flex;
    flex-direction: column;
    max-height: inherit;
  }

  .scroll {
    display: grid;
    gap: var(--space-3);
    min-height: 0;
    padding: var(--space-5) var(--space-5) var(--space-3);
    overflow-y: auto;
  }

  #setup-answered {
    display: grid;
    gap: var(--space-2);
  }

  h1 {
    color: var(--ink);
    font-size: var(--font-title-2);
  }

  fieldset {
    display: grid;
    gap: var(--space-2);
    min-width: 0;
    border: 0;
  }

  .way {
    display: flex;
    gap: var(--space-3);
    min-height: 2.75rem;
    padding: var(--space-3);
    border: var(--border);
    border-radius: var(--radius);
    cursor: pointer;
  }

  .way:hover {
    border-color: var(--rule-strong);
  }

  .way.chosen {
    border-color: var(--accent);
    background: var(--surface-2);
  }

  .way:focus-within {
    outline: 2px solid var(--focus);
    outline-offset: 1px;
  }

  .way input {
    flex: none;
    width: 1.1rem;
    height: 1.1rem;
    margin-top: 0.15rem;
    accent-color: var(--accent);
  }

  /* The whole choice is outlined, so the button in it need not be. */
  .way input:focus-visible {
    outline: none;
  }

  .words {
    display: grid;
    gap: 0.15rem;
    min-width: 0;
  }

  .name {
    color: var(--ink);
    font-weight: 600;
  }

  .short-list {
    color: var(--ink-mute);
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
    padding: var(--space-3) var(--space-5) var(--space-4);
    border-top: var(--border);
  }

  .actions .btn {
    min-height: 2.75rem;
    white-space: normal;
  }

  @media (max-width: 640px) {
    .scroll {
      padding: var(--space-4) var(--space-4) var(--space-3);
    }

    .actions {
      padding-inline: var(--space-4);
    }

    .actions .btn {
      flex: 1 1 100%;
    }
  }
</style>
