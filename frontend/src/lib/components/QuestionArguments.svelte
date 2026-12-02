<!--
  The arguments of the call a question asks about, shown with the question
  so the person sees what they are deciding: the conversation's card and the
  running-work view render the same block.
-->
<script lang="ts">
  interface Props {
    // The call's arguments as recorded: any JSON, usually an object.
    args: unknown;
  }

  let { args }: Props = $props();

  // Nothing is shown for absent arguments or an empty object.
  const shown = $derived(
    args == null || (typeof args === "object" && Object.keys(args).length === 0)
      ? null
      : JSON.stringify(args, null, 2),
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
