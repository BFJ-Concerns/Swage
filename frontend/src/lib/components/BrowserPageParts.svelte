<!--
  A page of the gateway's browser as headings, text and controls of Swage's
  own, in the page's reading order, so that a keyboard, a screen reader or a
  voice uses the page as it uses any other. Each control keeps its place in
  the document, and its focus, for as long as the page keeps the one it
  stands for.
-->
<script lang="ts">
  import type { BrowserPageInput } from "../protocol/BrowserPageInput";
  import type { BrowserPagePart } from "../protocol/BrowserPagePart";
  import BrowserPageField from "./BrowserPageField.svelte";

  interface Props {
    parts: BrowserPagePart[];
    /** Whether some of the page is in the picture alone. */
    missing: boolean;
    onInput: (...inputs: BrowserPageInput[]) => Promise<BrowserPageInput[]>;
  }

  let { parts, missing, onInput }: Props = $props();

  // A control is known by its reference. Text has none, and is known by what
  // it says and how many times that was said before it.
  const keyed = $derived.by(() => {
    const said = new Map<string, number>();
    return parts.map((part) => {
      const name = "reference" in part ? `${part.kind} ${part.reference}` : `${part.kind} ${part.text}`;
      const before = said.get(name) ?? 0;
      said.set(name, before + 1);
      return { key: `${name} ${before}`, part };
    });
  });

  function press(reference: string): void {
    void onInput({ kind: "press", reference });
  }

  /** The page decides whether the mark moves, and its next view shows it. */
  function check(event: MouseEvent, reference: string): void {
    event.preventDefault();
    press(reference);
  }

  function choose(event: Event & { currentTarget: HTMLSelectElement }, reference: string): void {
    void onInput({ kind: "choose", reference, position: Number(event.currentTarget.value) });
  }
</script>

<section class="parts" aria-labelledby="browser-page-parts">
  <h2 id="browser-page-parts" tabindex="-1">The page as a list</h2>
  <p class="about">The same page, for a keyboard, a screen reader or your voice.</p>
  {#if missing}
    <p class="notice"><span>Some of this page is in the picture only.</span></p>
  {/if}
  {#each keyed as { key, part } (key)}
    {#if part.kind === "heading"}
      <p class="heading" role="heading" aria-level={Math.min(part.level + 2, 6)}>{part.text}</p>
    {:else if part.kind === "text"}
      <p>{part.text}</p>
    {:else if part.kind === "alert"}
      <p class="notice warning" role="alert"><span>{part.text}</span></p>
    {:else if part.kind === "link"}
      <button type="button" role="link" class="text-btn link" onclick={() => press(part.reference)}>{part.text || "Link with no name"}</button>
    {:else if part.kind === "button"}
      <button type="button" class="btn" disabled={part.disabled} onclick={() => press(part.reference)}>{part.text || "Button with no name"}</button>
    {:else if part.kind === "field"}
      <BrowserPageField field={part} {onInput} />
    {:else if part.kind === "check"}
      <label class="check">
        <input
          type={part.single ? "radio" : "checkbox"}
          checked={part.checked}
          disabled={part.disabled}
          onclick={(event) => check(event, part.reference)}
        />
        <span>{part.label || (part.single ? "Choice with no name" : "Checkbox with no name")}</span>
      </label>
    {:else if part.kind === "choice"}
      <label class="choice">
        <span>{part.label || "List with no name"}</span>
        <select
          class="input"
          value={String(part.options.findIndex((option) => option.chosen))}
          disabled={part.disabled}
          onchange={(event) => choose(event, part.reference)}
        >
          {#each part.options as option, position (position)}
            <option value={String(position)} disabled={option.disabled}>{option.text}</option>
          {/each}
        </select>
      </label>
    {/if}
  {:else}
    <p class="about">Nothing on this page can be listed.</p>
  {/each}
</section>

<style>
  .parts {
    display: grid;
    justify-items: start;
    gap: var(--space-3);
  }

  h2 {
    font-size: var(--font-title-3);
  }

  .about {
    color: var(--ink-mute);
    font-size: var(--font-body-sm);
  }

  p {
    max-width: var(--measure);
    overflow-wrap: anywhere;
  }

  .heading {
    font-weight: 600;
  }

  .notice {
    width: 100%;
  }

  .link {
    justify-content: start;
    text-align: start;
    font-size: var(--font-body-sm);
  }

  .btn {
    max-width: 100%;
    white-space: normal;
  }

  .parts > :global(.field),
  .choice {
    width: 100%;
  }

  .choice {
    display: grid;
    gap: var(--space-1);
    max-width: 30rem;
    font-size: var(--font-body-sm);
  }
</style>
