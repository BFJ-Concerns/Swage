<script lang="ts">
  import { onDestroy } from "svelte";

  let { text }: { text: string } = $props();
  let feedback = $state("");
  let reset: ReturnType<typeof setTimeout> | undefined;
  onDestroy(() => clearTimeout(reset));

  async function copy() {
    clearTimeout(reset);
    feedback = "";
    try {
      await navigator.clipboard.writeText(text);
      feedback = "Copied";
    } catch {
      feedback = "Could not copy. Select the text and copy it yourself.";
    }
    reset = setTimeout(() => (feedback = ""), 5000);
  }
</script>

<button type="button" class="text-btn" onclick={copy}>Copy message</button>
<span role="status">{feedback}</span>

<style>
  span {
    color: var(--ink-soft);
    font-size: var(--font-label-md);
  }

  span:empty {
    position: absolute;
  }
</style>
