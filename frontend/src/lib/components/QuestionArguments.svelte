<!--
  The arguments of the call a question asks about, shown with the question
  so the person sees what they are deciding: the conversation's card and the
  running-work view render the same block.
-->
<script lang="ts">
  interface Props {
    args: Record<string, unknown> | null | undefined;
  }

  let { args }: Props = $props();

  const shown = $derived(
    args && Object.keys(args).length > 0 ? JSON.stringify(args, null, 2) : null,
  );
</script>

{#if shown}
  <pre class="question-arguments" aria-label="Call arguments">{shown}</pre>
{/if}

<style>
  .question-arguments {
    margin: 0;
    font-family: var(--font-mono);
    font-size: var(--font-label-sm);
    line-height: 1.5;
    white-space: pre-wrap;
    word-break: break-word;
    background: var(--paper-deep);
    color: var(--ink);
    padding: 8px 10px;
    border-left: 2px solid var(--ink);
    max-height: 240px;
    overflow-y: auto;
  }
</style>
