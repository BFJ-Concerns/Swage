<!--
  A field for what is typed into the picture of a page: a phone's keyboard,
  an input method and a voice each need one, and the picture is not one. It
  stands for the field of the page that has the cursor, where that is known.
  What is typed here is for that field, and stays so if the cursor moves on
  before it is sent.
  Beside it are the keys a phone's keyboard lacks.
-->
<script lang="ts">
  import { fieldName, type BrowserPageField as Field } from "../browser-page-field";
  import type { BrowserPageInput } from "../protocol/BrowserPageInput";
  import type { BrowserPagePart } from "../protocol/BrowserPagePart";

  interface Props {
    parts: BrowserPagePart[];
    onInput: (...inputs: BrowserPageInput[]) => Promise<BrowserPageInput[]>;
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

  /**
   * What was typed for one field, or for wherever the cursor is where no field
   * was known to have it. `secret` once the page has hidden that field, and
   * for as long as the draft lasts.
   */
  type Draft = { text: string; field: Field | null; secret: boolean };

  // What the page has not been given, the first of it shown. There is more
  // than one where the page gave some back after the next was begun.
  let drafts = $state.raw<Draft[]>([]);

  const fields = $derived(parts.filter((part) => part.kind === "field"));
  const focused = $derived(fields.find((field) => field.focused) ?? null);
  const draft = $derived(drafts[0]);
  const text = $derived(draft?.text ?? "");
  const own = $derived(draft?.field ?? null);
  // The field as the page has it now, or as it was last.
  const into = $derived(own ? fields.find((field) => field.reference === own.reference) ?? own : focused);
  const gone = $derived(own !== null && !fields.some((field) => field.reference === own.reference));
  const secret = $derived(Boolean(draft?.secret || own?.secret || into?.secret));
  const label = $derived(into?.label || into?.place ? `Type in “${fieldName(into)}” on the page` : "Type where the page’s cursor is");

  // Typed before the page showed which field has the cursor.
  $effect(() => {
    if (draft && !draft.field && focused) drafts = [{ ...draft, field: focused }, ...drafts.slice(1)];
  });
  // A page may hide its field for no more than a while. What was hidden then
  // stays off the screen.
  $effect.pre(() => {
    if (draft && secret && !draft.secret) drafts = [{ ...draft, secret: true }, ...drafts.slice(1)];
  });

  function write(text: string): void {
    const rest = drafts.slice(1);
    drafts = text ? [{ text, field: draft ? draft.field : focused, secret }, ...rest] : rest;
  }

  function key(name: string): BrowserPageInput {
    return { kind: "key", key: name, shift: false, control: false, alt: false, meta: false };
  }

  async function type(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    if (!draft || gone) return;
    const { text, field, secret } = draft;
    drafts = drafts.slice(1);
    const left = await onInput({ kind: "text", text, into: field?.reference });
    // What the page did not take is given back, before anything typed since.
    // A code goes on in the box it had reached.
    for (const input of left) {
      if (input.kind !== "text") continue;
      const back: Draft = {
        text: input.text,
        field: fields.find((one) => one.reference === input.into) ?? (field && { ...field, reference: input.into ?? field.reference }),
        secret,
      };
      const [next, ...rest] = drafts;
      drafts = next && next.field?.reference === field?.reference
        ? [{ ...back, text: back.text + next.text, secret: secret || next.secret }, ...rest]
        : [back, ...drafts];
    }
  }
</script>

<form onsubmit={type}>
  <label for="browser-page-typing">{label}</label>
  <div class="row">
    <input
      id="browser-page-typing"
      class="input"
      type={secret ? "password" : "text"}
      autocomplete={(secret ? "off" : into?.autocomplete ?? "off") as "off"}
      inputmode={(into?.input_mode ?? undefined) as "numeric" | undefined}
      autocapitalize="none"
      spellcheck="false"
      value={text}
      oninput={(event) => write(event.currentTarget.value)}
      aria-describedby={gone ? "browser-page-typing-gone" : undefined}
    />
    <button type="submit" class="btn" disabled={!text || gone}>Send</button>
    {#if gone}<button type="button" class="btn" onclick={() => write("")}>Clear</button>{/if}
  </div>
  {#if gone}
    <p id="browser-page-typing-gone" class="gone" role="status">
      The page no longer shows the field this was typed for. Clear it to type somewhere else.
    </p>
  {/if}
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

  .gone {
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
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
