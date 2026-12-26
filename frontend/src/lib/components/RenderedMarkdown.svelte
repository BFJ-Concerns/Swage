<!--
  Text an agent wrote, drawn as the Markdown it is: a worker's answer on a
  run's page, a reply quoted in a list. Parsed, then sanitised, since the
  text is work product and may quote anything.

  A conversation draws its own replies, with their links and their passages
  still being written; this is for the places that show such text once.
-->
<script lang="ts">
  import { marked } from "marked";
  import DOMPurify from "dompurify";

  let { text }: { text: string } = $props();

  const rendered = $derived(DOMPurify.sanitize(marked.parse(text) as string));
</script>

<div class="rendered-markdown prose-tables">
  <!-- The rendered text is sanitised above. -->
  <!-- eslint-disable-next-line svelte/no-at-html-tags -->
  {@html rendered}
</div>

<style>
  .rendered-markdown {
    font-size: var(--font-body-sm);
    line-height: 1.55;
    overflow-wrap: anywhere;
  }

  /* These reach into rendered output, which carries no scoping class. */

  .rendered-markdown :global(:is(h1, h2, h3, h4)) {
    margin: 1.1em 0 0.4em;
    padding: 0;
    color: var(--ink);
    font-size: var(--font-body-md);
    font-weight: 600;
  }

  .rendered-markdown :global(:is(p, ul, ol, pre, blockquote)) {
    margin: 0.5em 0;
  }

  .rendered-markdown :global(> :first-child) {
    margin-top: 0;
  }

  .rendered-markdown :global(> :last-child) {
    margin-bottom: 0;
  }

  .rendered-markdown :global(:is(ul, ol)) {
    padding-left: 1.4em;
    list-style: revert;
  }

  .rendered-markdown :global(li) {
    display: list-item;
    padding: 0;
    border: 0;
    margin: 0.2em 0;
  }

  .rendered-markdown :global(pre) {
    padding: var(--space-3);
    border: var(--border);
    border-radius: var(--radius);
    background: var(--surface-2);
    overflow-x: auto;
    white-space: pre;
  }

  .rendered-markdown :global(code) {
    font-family: var(--font-mono);
    font-size: 0.92em;
  }

  .rendered-markdown :global(blockquote) {
    padding-left: var(--space-3);
    border-left: 2px solid var(--rule-strong);
    color: var(--ink-soft);
  }

  .rendered-markdown :global(a) {
    color: var(--accent-text);
    text-decoration: underline;
    text-underline-offset: 0.15em;
  }
</style>
