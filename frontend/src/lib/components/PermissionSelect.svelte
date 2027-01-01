<!--
  The Permissions menu in a session's header: the ways an agent can run, and
  beside it what the one in force means and whether changes wait for a yes.
  That they do, or that Swage cannot hold commands to that way here, the
  button beside the menu says without being opened.
-->
<script lang="ts">
  import type { PermissionPreset } from "../protocol/PermissionPreset";
  import type { SelfConfiningProgram } from "../protocol/SelfConfiningProgram";
  import { hostSandboxFound } from "../stores/host-sandbox";
  import { OFFERED_WAYS, WAYS_OF_RUNNING, heldByProgram, limitWarning, type PermissionChoice } from "../ways-of-running";
  import AskBeforeChanges from "./AskBeforeChanges.svelte";
  import Icon from "./Icon.svelte";
  import WayMeaning from "./WayMeaning.svelte";

  interface Props {
    /** What is in force; null until it is known. */
    choice: PermissionChoice | null;
    sandboxEnabled: boolean;
    /** Whether `dangerously_skip_permissions` skips prompts in this scope. */
    questionsSkipped?: boolean;
    /** The program the session's model runs in, where it confines its own commands. */
    program?: SelfConfiningProgram | null;
    disabled?: boolean;
    onChoose: (choice: PermissionChoice) => void;
  }

  let { choice, sandboxEnabled, questionsSkipped = false, program = null, disabled = false, onChoose }: Props = $props();

  const uid = $props.id();
  let open = $state(false);
  let root: HTMLElement | undefined = $state();
  let opener: HTMLButtonElement | undefined = $state();
  let menu: HTMLSelectElement | undefined = $state();
  let chosenHere = false;
  const preset = $derived(choice?.preset ?? null);
  const unheld = $derived(
    preset !== null &&
      (limitWarning(preset, sandboxEnabled, $hostSandboxFound) !== null || heldByProgram(preset, program)?.inFull === false),
  );

  $effect(() => {
    if (!open) return;
    function onPointerDown(event: PointerEvent): void {
      if (root && !root.contains(event.target as Node)) open = false;
    }
    document.addEventListener("pointerdown", onPointerDown);
    return () => document.removeEventListener("pointerdown", onPointerDown);
  });

  // A question about the choice disables the menu, which loses the focus.
  // Once it is answered or cancelled, someone at a keyboard is back here.
  $effect(() => {
    if (disabled || !chosenHere) return;
    chosenHere = false;
    if (document.activeElement === document.body) menu?.focus();
  });

  function onKeydown(event: KeyboardEvent): void {
    if (event.key !== "Escape" || !open) return;
    open = false;
    opener?.focus();
  }
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="permissions" bind:this={root} onkeydown={onKeydown}>
  <label for={`${uid}-ways`} class="preset-label">Permissions</label>
  <select
    id={`${uid}-ways`}
    class="input"
    bind:this={menu}
    aria-label="Permissions"
    value={preset ?? ""}
    disabled={disabled || preset === null}
    onchange={(event) => {
      const control = event.currentTarget;
      const next = control.value as PermissionPreset;
      // The menu shows what is in force, which this choice may not yet be.
      control.value = preset ?? "";
      chosenHere = true;
      onChoose({ preset: next, ask_before_changes: choice?.ask_before_changes ?? false });
    }}
  >
    {#if preset === null}<option value="">Not known yet</option>{/if}
    {#each OFFERED_WAYS as way (way)}
      <option value={way}>{WAYS_OF_RUNNING[way].name}</option>
    {/each}
  </select>
  {#if choice && preset}
    <button
      type="button"
      class="btn small quiet"
      class:unheld
      bind:this={opener}
      aria-expanded={open}
      aria-controls={`${uid}-meaning`}
      aria-label={unheld ? "Limits not fully in force: what this means" : choice.ask_before_changes ? "Asks before changes: what this means" : "What this permission means"}
      title={unheld ? "Limits not fully in force" : "What this means"}
      onclick={() => (open = !open)}
    >{#if unheld}<Icon name="alert" /><span class="unheld-words">Not fully in force</span>{:else if choice.ask_before_changes}<span>Asks before changes</span>{:else}<span aria-hidden="true">?</span>{/if}</button>
    <div class="popover float" id={`${uid}-meaning`} hidden={!open} role="region" aria-label={WAYS_OF_RUNNING[preset].name}>
      {#if open}
        <h2>{WAYS_OF_RUNNING[preset].name}</h2>
        <WayMeaning {choice} {sandboxEnabled} {questionsSkipped} {program} />
        <AskBeforeChanges
          checked={choice.ask_before_changes}
          {disabled}
          onChoose={(ask_before_changes) => onChoose({ preset, ask_before_changes })}
        />
      {/if}
    </div>
  {/if}
</div>

<style>
  .permissions {
    position: relative;
    display: flex;
    align-items: center;
    gap: var(--space-2);
    min-width: 0;
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  select {
    width: auto;
    min-width: 0;
    max-width: 100%;
    min-height: 1.75rem;
    padding-block: 0.15rem;
    font-size: var(--font-label-md);
    text-overflow: ellipsis;
  }

  .btn {
    flex: none;
  }

  .unheld {
    color: var(--warning);
  }

  .popover {
    position: absolute;
    z-index: 20;
    top: calc(100% + var(--space-1));
    right: 0;
    width: min(26rem, calc(100vw - 2 * var(--space-3)));
    padding: var(--space-3);
  }

  .popover h2 {
    margin-bottom: var(--space-1);
    color: var(--ink);
    font-size: var(--font-body-sm);
    font-weight: 600;
  }

  /* A finger needs more room than a pointer. */
  @media (pointer: coarse) {
    select,
    .permissions .btn {
      min-height: 2.75rem;
    }

    .permissions .btn {
      min-width: 2.75rem;
      justify-content: center;
    }
  }

  /* Where the header is short of room the menu fills what its neighbours
     leave, and what it means hangs across the header's width. */
  @container session-header (max-width: 36rem) {
    .permissions {
      position: static;
      flex: 1;
    }

    select {
      flex: 1;
    }

    .unheld-words {
      display: none;
    }

    .popover {
      left: var(--space-3);
      right: var(--space-3);
      width: auto;
      max-width: 26rem;
    }
  }
</style>
