<script module lang="ts">
  import { webAction, webActionStatus, type WebActions } from "../web-actions";

  const name = "copy_message";
  const copyText = webAction({
    name,
    input: (text: string) => text,
    builtIn: text => text,
    result: bytes => new TextDecoder("utf-8", { fatal: true }).decode(bytes),
  });
</script>

<script lang="ts">
  import { onDestroy } from "svelte";

  let { actions, text }: { actions: WebActions; text: string } = $props();
  const status = $derived(webActionStatus(actions, name));
  let feedback = $state("");
  let reset: ReturnType<typeof setTimeout> | undefined;
  onDestroy(() => clearTimeout(reset));

  async function copy() {
    clearTimeout(reset);
    feedback = "";
    try {
      const output = copyText(actions, text);
      // Keep the clipboard request within the button press even when the
      // selected module is still running and the browser requires a gesture.
      if (typeof output === "string") {
        await navigator.clipboard.writeText(output);
      } else if (typeof ClipboardItem !== "undefined" && navigator.clipboard?.write) {
        const item = new ClipboardItem({
          "text/plain": output.then(value => new Blob([value], { type: "text/plain" })),
        });
        await navigator.clipboard.write([item]);
      } else {
        const value = await output;
        await navigator.clipboard.writeText(value);
      }
      feedback = "Copied";
    } catch {
      feedback = "Could not copy. Select the text and copy it yourself.";
    }
    reset = setTimeout(() => (feedback = ""), 5000);
  }
</script>

<button type="button" class="text-btn" disabled={status !== "ready"}
  title={status === "pending" ? "Loading copy options…" : undefined}
  onclick={copy}>Copy message</button>
{#if status === "unavailable"}
  <span>Copy unavailable. Select the text to copy it.</span>
{:else}
  <span role="status">{feedback}</span>
{/if}

<style>
  span {
    color: var(--ink-soft);
    font-size: var(--font-label-md);
  }

  span:empty {
    position: absolute;
  }
</style>
