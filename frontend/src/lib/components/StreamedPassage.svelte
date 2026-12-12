<!--
  A passage of a running reply, as Markdown. Each block is rendered once it
  is complete and keeps its elements while the passage grows, so more text
  costs the rendering of the passage's last block alone.
-->
<script lang="ts">
  import { createStreamedMarkdown } from "../streamed-markdown";

  interface Props {
    /** The passage so far. */
    text: string;
    /** Gives the HTML of a Markdown source, ready to be shown. */
    render: (source: string) => string;
  }

  let { text, render }: Props = $props();

  const markdown = createStreamedMarkdown((source) => render(source));
  const blocks = $derived(markdown.blocks(text));
</script>

{#each blocks as block, index (index)}
  <!-- eslint-disable-next-line svelte/no-at-html-tags -->
  {@html block}
{/each}
