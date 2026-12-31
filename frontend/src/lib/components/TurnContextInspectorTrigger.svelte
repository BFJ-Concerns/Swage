<script module lang="ts">
  let nextTriggerId = 0;
  let inspectedTurn = $state<{ triggerId: number; turnId: string } | null>(null);
</script>

<script lang="ts">
  import { onDestroy } from "svelte";
  import TurnContextInspector from "./TurnContextInspector.svelte";

  interface Props {
    turnId: string;
    inherited?: boolean;
    label?: string;
    presentation?: "message" | "history";
    inspectorTarget?: HTMLElement;
  }

  let {
    turnId,
    inherited = false,
    label = "context",
    presentation = "message",
    inspectorTarget,
  }: Props = $props();

  const triggerId = nextTriggerId++;
  let trigger: HTMLButtonElement | undefined = $state();

  // Closing hands the keyboard back to the control that opened the panel.
  function close(): void {
    inspectedTurn = null;
    trigger?.focus();
  }

  onDestroy(() => {
    if (inspectedTurn?.triggerId === triggerId) {
      inspectedTurn = null;
    }
  });

  function portal(node: HTMLElement, target: HTMLElement | undefined) {
    const originalParent = node.parentNode;
    const originalNextSibling = node.nextSibling;

    function move(destination: HTMLElement | undefined) {
      if (destination && node.parentNode !== destination) {
        destination.appendChild(node);
      }
    }

    move(target);

    return {
      update: move,
      destroy() {
        if (originalParent && node.parentNode !== originalParent) {
          // What it stood before may have been removed first; it then goes last.
          const before = originalNextSibling?.parentNode === originalParent ? originalNextSibling : null;
          originalParent.insertBefore(node, before);
        }
      },
    };
  }
</script>

<button
  type="button"
  class:message={presentation === "message"}
  class:history={presentation === "history"}
  class="context-link"
  bind:this={trigger}
  onclick={() => (inspectedTurn = { triggerId, turnId })}
>
  {label}
</button>

<div class="inspector-portal" use:portal={inspectorTarget}>
  {#if inspectedTurn?.triggerId === triggerId}
    <TurnContextInspector
      turnId={inspectedTurn.turnId}
      {inherited}
      onClose={close}
    />
  {/if}
</div>

<style>
  .context-link {
    border-bottom: 1px solid var(--rule-soft);
    color: var(--ink-soft);
    font-size: var(--font-label-md);
    transition: color 0.15s, border-color 0.15s;
  }

  .context-link.history {
    margin-top: 0.5rem;
  }

  .context-link:hover {
    border-color: var(--accent-text);
    color: var(--accent-text);
  }
</style>
