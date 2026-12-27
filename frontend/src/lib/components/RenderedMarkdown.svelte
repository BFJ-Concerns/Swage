<!--
  Text an agent wrote, drawn as the Markdown it is: a worker's answer on a
  run's page, a reply quoted in a list. Parsed, then sanitised, since the
  text is work product and may quote anything.

  A conversation draws its own replies, with their passages still being
  written; this is for the places that show such text once. A link the
  agent wrote to another session opens that session here as it does in a
  conversation (`session-links.ts`), within the page where `onNavigate` is
  given.
-->
<script lang="ts" module>
  import DOMPurify from "dompurify";

  import { followPageLinks, sessionLinkPath } from "../session-links";

  // A sanitiser of this component's own, so its hook is on no other's.
  const sanitiser = DOMPurify();
  sanitiser.addHook("uponSanitizeAttribute", (node, attribute) => {
    if (node.nodeName !== "A" || attribute.attrName !== "href" ||
        node.getAttribute("href") !== attribute.attrValue) return;
    let url: URL;
    try {
      url = new URL(attribute.attrValue, window.location.href);
    } catch {
      return;
    }
    attribute.attrValue = sessionLinkPath(attribute.attrValue, url) ?? attribute.attrValue;
  });
</script>

<script lang="ts">
  import { marked } from "marked";

  let { text, onNavigate }: { text: string; onNavigate?: (path: string) => void } = $props();

  const rendered = $derived(sanitiser.sanitize(marked.parse(text) as string));
</script>

<div class="rendered-markdown prose-tables" use:followPageLinks={() => onNavigate}>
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
