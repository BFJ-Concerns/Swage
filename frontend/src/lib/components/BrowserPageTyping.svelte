<!--
  A field for what is typed into the picture of a page: a phone's keyboard,
  an input method and a voice each need one, and the picture is not one. It
  stands for the field of the page that has the cursor, where that is known.
  Beside it are the keys a phone's keyboard lacks.
-->
<script lang="ts">
  import type { BrowserPageInput } from "../protocol/BrowserPageInput";
  import type { BrowserPagePart } from "../protocol/BrowserPagePart";

  interface Props {
    parts: BrowserPagePart[];
    onInput: (...inputs: BrowserPageInput[]) => Promise<boolean>;
  }

  let { parts, onInput }: Props = $props();

  const KEYS: readonly { key: string; label: string }[] = [
    { key: "Enter", label: "Enter" },
    { key: "Tab", label: "Tab" },
    { key: "Escape", label: "Escape" },
    { key: "Backspace", label: "Backspace" },
    { key: "ArrowUp", label: "Up" },
    { key: "ArrowDown", label: "Down" },
    { key: "ArrowLeft", label: "Left" },
    { key: "ArrowRight", label: "Right" },
  ];

  let text = $state("");

  const field = $derived(parts.find((part) => part.kind === "field" && part.focused));
  const into = $derived(field?.kind === "field" ? field : null);
  const label = $derived(into?.label ? `Type in “${into.label}” on the page` : "Type where the page’s cursor is");

  function key(name: string): BrowserPageInput {
    return { kind: "key", key: name, shift: false, control: false, alt: false, meta: false };
  }

  async function type(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    const typed = text;
    if (!typed) return;
    text = "";
    // What the page did not take is given back, before anything typed since.
    if (!(await onInput({ kind: "text", text: typed }))) text = typed + text;
  }
</script>

<form onsubmit={type}>
  <label for="browser-page-typing">{label}</label>
  <div class="row">
    <input
      id="browser-page-typing"
      class="input"
      type={into?.secret ? "password" : "text"}
      autocomplete={(into?.secret ? "off" : into?.autocomplete ?? "off") as "off"}
      inputmode={(into?.input_mode ?? undefined) as "numeric" | undefined}
      autocapitalize="none"
      spellcheck="false"
      value={text}
      oninput={(event) => (text = event.currentTarget.value)}
    />
    <button type="submit" class="btn" disabled={!text}>Type it</button>
  </div>
  <div class="keys" role="group" aria-label="Keys to press on the page">
    {#each KEYS as entry (entry.key)}
      <button type="button" class="btn small" onclick={() => void onInput(key(entry.key))}>{entry.label}</button>
    {/each}
  </div>
</form>

<style>
  form {
    display: grid;
    gap: var(--space-2);
  }

  label {
    font-size: var(--font-body-sm);
    font-weight: 500;
  }

  .row {
    display: flex;
    gap: var(--space-2);
    max-width: 34rem;
  }

  .keys {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
  }

  @media (hover: none) {
    .keys .btn {
      min-height: 2.5rem;
    }
  }
</style>
