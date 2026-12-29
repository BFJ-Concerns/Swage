<script module lang="ts">
  import { PluginActionFailure, pluginFailureWords, webAction, webActionStatus, type WebActions } from "../web-actions";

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
  // Set while a press that the plugin's replacement failed is on show,
  // with the offer of Swage's own. It stays until the next press.
  let pluginFailed = $state("");
  let reset: ReturnType<typeof setTimeout> | undefined;
  onDestroy(() => clearTimeout(reset));

  async function copy(own = false) {
    clearTimeout(reset);
    feedback = "";
    pluginFailed = "";
    // The clipboard reports its own error for a write whose text never
    // came, so keep what the action itself failed with.
    let failure: unknown;
    try {
      const output = copyText(actions, text, own);
      // Keep the clipboard request within the button press even when the
      // selected module is still running and the browser requires a gesture.
      if (typeof output === "string") {
        await navigator.clipboard.writeText(output);
      } else {
        const copied = output.catch((error: unknown) => {
          failure = error;
          throw error;
        });
        if (typeof ClipboardItem !== "undefined" && navigator.clipboard?.write) {
          const item = new ClipboardItem({
            "text/plain": copied.then(value => new Blob([value], { type: "text/plain" })),
          });
          await navigator.clipboard.write([item]);
        } else {
          await navigator.clipboard.writeText(await copied);
        }
      }
      feedback = "Copied";
    } catch (error) {
      const cause = failure ?? error;
      if (cause instanceof PluginActionFailure) {
        pluginFailed = pluginFailureWords(cause, "Copy message");
        return;
      }
      feedback = "Could not copy. Select the text and copy it yourself.";
    }
    reset = setTimeout(() => (feedback = ""), 5000);
  }
</script>

<button type="button" class="text-btn" disabled={status !== "ready"}
  title={status === "pending" ? "Loading copy options…" : undefined}
  onclick={() => copy()}>Copy message</button>
{#if status === "unavailable"}
  <span>Copy unavailable. Select the text to copy it.</span>
{:else if pluginFailed}
  <span role="status">{pluginFailed}</span>
  <button type="button" class="text-btn" onclick={() => copy(true)}>Copy with Swage’s own</button>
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
