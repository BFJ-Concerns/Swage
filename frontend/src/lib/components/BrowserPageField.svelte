<!--
  A field of a page as a field of Swage's own, kept in step with it. What is
  typed goes to the page once the person leaves the field or presses Enter,
  in place of what was there.
-->
<script lang="ts">
  import { fieldName, type BrowserPageField } from "../browser-page-field";
  import type { BrowserPageInput } from "../protocol/BrowserPageInput";

  interface Props {
    field: BrowserPageField;
    /** Resolves to what the page did not take, once that is known. */
    onInput: (...inputs: BrowserPageInput[]) => Promise<BrowserPageInput[]>;
  }

  let { field, onInput }: Props = $props();

  // The kinds of field a browser gives a keyboard or a chooser of its own.
  const KNOWN_TYPES = new Set([
    "text", "email", "tel", "url", "search", "number", "password", "date", "time", "datetime-local", "month", "week", "color",
  ]);

  const id = $props.id();
  // What the person has typed here that the page has not taken yet.
  let draft = $state<string | null>(null);
  // Whether the page has hidden the field at any time since that was begun.
  let hidden = $state(false);
  $effect.pre(() => {
    if (field.secret) hidden = true;
    else if (draft === null) hidden = false;
  });

  const secret = $derived(field.secret || hidden);
  const type = $derived(secret ? "password" : KNOWN_TYPES.has(field.input_type) ? field.input_type : "text");
  const shown = $derived(draft ?? field.value ?? "");
  const name = $derived(fieldName(field));
  // Which one the site has moved on to is not told by a name it has not got.
  const hasCursor = $derived(!field.label && field.focused);
  // A code sent to a phone is offered by the phone's own keyboard. A password
  // is for another website, so Swage's browser has none to offer or to keep.
  const autocomplete = $derived((secret ? "off" : field.autocomplete ?? "off") as "off");
  const notes = $derived([
    field.hint,
    field.secret && field.filled && draft === null ? "Something is typed here. Typing again replaces it." : null,
    field.invalid ? "The page marked this field as invalid." : null,
  ].filter((note) => note));

  async function send(...then: BrowserPageInput[]): Promise<void> {
    const sent = draft;
    if (sent === null) return;
    const left = await onInput({ kind: "fill", reference: field.reference, text: sent }, ...then);
    // Not taken, or typed further meanwhile, it is still to send.
    if (draft === sent && !left.some((input) => input.kind === "fill")) draft = null;
  }

  function keyDown(event: KeyboardEvent): void {
    if (event.key !== "Enter" || event.isComposing || field.multiline) return;
    event.preventDefault();
    // With nothing left to send, the page's own field takes the key.
    if (draft === null) void onInput({ kind: "press", reference: field.reference });
    else void send({ kind: "key", key: "Enter", shift: false, control: false, alt: false, meta: false });
  }

  function typed(event: Event & { currentTarget: HTMLInputElement | HTMLTextAreaElement }): void {
    draft = event.currentTarget.value;
  }
</script>

<div class="field">
  <label for={id}>{name}{#if field.required}<span class="required">{" (required)"}</span>{/if}{#if hasCursor}<span class="cursor">{" (has the cursor)"}</span>{/if}</label>
  {#if field.multiline}
    <textarea
      {id} class="input" class:secret value={shown} disabled={field.disabled} {autocomplete}
      autocapitalize="none" spellcheck="false"
      aria-invalid={field.invalid} aria-describedby={notes.length > 0 ? `${id}-notes` : undefined}
      oninput={typed} onchange={() => void send()}
    ></textarea>
  {:else}
    <input
      {id} class="input" {type} value={shown} disabled={field.disabled} {autocomplete}
      inputmode={(field.input_mode ?? undefined) as "numeric" | undefined}
      autocapitalize="none" spellcheck="false"
      aria-invalid={field.invalid} aria-describedby={notes.length > 0 ? `${id}-notes` : undefined}
      oninput={typed} onchange={() => void send()} onkeydown={keyDown}
    />
  {/if}
  {#if notes.length > 0}<p class="notes" id={`${id}-notes`}>{notes.join(" ")}</p>{/if}
</div>

<style>
  .field {
    display: grid;
    gap: var(--space-1);
    max-width: 30rem;
  }

  label {
    font-size: var(--font-body-sm);
    font-weight: 500;
  }

  /* A field of several lines has no kind that hides what is typed in it. */
  textarea.secret {
    -webkit-text-security: disc;
  }

  .required,
  .cursor {
    color: var(--ink-mute);
    font-weight: 400;
  }

  .notes {
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }
</style>
