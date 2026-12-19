<script lang="ts">
  import { untrack } from "svelte";

  let { text, active, nested, initial, remember }: {
    text: string;
    active: boolean;
    nested: boolean;
    initial?: boolean;
    remember: (expanded: boolean) => void;
  } = $props();

  // Follow the model while it thinks. Once the reader takes control, keep
  // their choice when the answer starts.
  let expanded = $state(untrack(() => initial));
</script>

{#if nested}
  <details open={expanded ?? active} class:active>
    <summary onclick={(event) => {
      event.preventDefault();
      expanded = !(expanded ?? active);
      remember(expanded);
    }}>{active ? "Thinking…" : "Reasoning"}</summary>
    <div>{text}</div>
  </details>
{:else}
  <div>{text}</div>
{/if}

<style>
  details,
  div {
    min-width: 0;
    font-size: var(--font-body-sm);
    color: var(--ink-soft);
    line-height: 1.55;
  }

  summary {
    width: fit-content;
    cursor: pointer;
    font-weight: 500;
  }

  summary:hover {
    color: var(--ink);
  }

  .active summary {
    color: var(--accent-text);
  }

  div {
    margin-top: var(--space-2);
    padding-left: var(--space-3);
    border-left: 2px solid var(--rule-soft);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
</style>
