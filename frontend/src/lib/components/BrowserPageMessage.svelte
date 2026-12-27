<!--
  A message a page is showing through its browser. Nothing else on the page
  can be used until it is answered, so it takes the focus as it arrives.
-->
<script lang="ts">
  import { onMount } from "svelte";
  import type { BrowserPageDialog } from "../protocol/BrowserPageDialog";
  import type { BrowserPageInput } from "../protocol/BrowserPageInput";

  interface Props {
    address: string;
    dialog: BrowserPageDialog;
    onInput: (...inputs: BrowserPageInput[]) => Promise<BrowserPageInput[]>;
  }

  let { address, dialog, onInput }: Props = $props();

  // The buttons of each kind of message: going on, and not.
  const ANSWERS: Record<BrowserPageDialog["kind"], { accept: string; refuse: string | null }> = {
    alert: { accept: "Close", refuse: null },
    confirm: { accept: "OK", refuse: "Cancel" },
    prompt: { accept: "OK", refuse: "Cancel" },
    leaving: { accept: "Leave page", refuse: "Stay" },
  };
  const site = $derived.by(() => {
    const url = URL.parse(address);
    return url && ["https:", "http:"].includes(url.protocol) ? url.origin : null;
  });
  const answers = $derived(ANSWERS[dialog.kind]);
  const says = $derived(dialog.message || (dialog.kind === "leaving" ? "What you typed on this page may be lost." : ""));

  let box: HTMLElement | undefined = $state();
  let written = $state<string | null>(null);
  let answered = $state(false);

  onMount(() => box?.focus());

  async function answer(accept: boolean): Promise<void> {
    answered = true;
    const left = await onInput({
      kind: "answer_dialog", id: dialog.id, accept,
      text: accept && dialog.kind === "prompt" ? written ?? dialog.suggestion ?? "" : null,
    });
    // One that was answered goes with the page's next view.
    answered = left.length === 0;
  }
</script>

<div
  class="message float" role="alertdialog" tabindex="-1" bind:this={box}
  aria-labelledby="browser-page-message" aria-describedby="browser-page-message-says"
>
  <h2 id="browser-page-message">{site ? `${site} says` : "Message from an unknown site"}</h2>
  <p id="browser-page-message-says">{says}</p>
  <form onsubmit={(event) => { event.preventDefault(); void answer(true); }}>
    {#if dialog.kind === "prompt"}
      <input
        class="input" type="text" aria-label="Your answer" autocomplete="off"
        value={written ?? dialog.suggestion ?? ""} readonly={answered}
        oninput={(event) => (written = event.currentTarget.value)}
      />
    {/if}
    <button type="submit" class="btn primary" disabled={answered}>{answers.accept}</button>
    {#if answers.refuse}
      <button type="button" class="btn" disabled={answered} onclick={() => void answer(false)}>{answers.refuse}</button>
    {/if}
  </form>
</div>

<style>
  .message {
    display: grid;
    gap: var(--space-3);
    padding: var(--space-4);
  }

  h2 {
    font-size: var(--font-title-3);
    overflow-wrap: anywhere;
  }

  p {
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  form {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
  }

  .input {
    flex-basis: 100%;
    max-width: 30rem;
  }
</style>
