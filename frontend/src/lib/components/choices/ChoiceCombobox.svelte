<!--
  A field that finds one of the things the installation offers. Typing
  narrows the list by what each choice is called and by what it does, so a
  choice can be found by someone who has never seen its name; the arrow keys
  move through the list and Enter takes the one marked. Where the setting
  takes more than the list holds, what was typed can be taken as it stands.

  Nothing is taken while the person is still typing: a choice is taken when
  it is picked, and typed text when the person presses Enter on it or, with
  `takeOnLeave`, leaves the field.
-->
<script lang="ts">
  import { tick, untrack } from "svelte";
  import { choiceLabel, matchingChoices, namedChoice, type SettingsChoice } from "../../settings-choices";

  interface Props {
    id: string;
    /** The field's accessible name. */
    label: string;
    choices: readonly SettingsChoice[];
    /** Whether the offered choices have been read. */
    known?: boolean;
    /** What the field shows while nothing is being typed. */
    text?: string;
    selectedValue?: string;
    /** Whether text that names no choice can be taken as it stands. */
    allowOther?: boolean;
    /** What taking such text is called in the list, such as “Use” or “Add”. */
    otherVerb?: string;
    /** Whether typed text is taken when the field is left, as a text box's is. */
    takeOnLeave?: boolean;
    placeholder?: string;
    disabled?: boolean;
    invalid?: boolean;
    describedBy?: string;
    mono?: boolean;
    onpick: (value: string) => void;
    /** Called when the field is emptied and left; absent, an emptied field goes back to what it showed. */
    onclear?: () => void;
  }

  let {
    id, label, choices, known = true, text = "", selectedValue, allowOther = false, otherVerb = "Use", takeOnLeave = false,
    placeholder, disabled = false, invalid = false, describedBy, mono = false, onpick, onclear,
  }: Props = $props();

  // What the person has typed since the field last took a value; null while
  // the field shows `text`.
  let typed = $state<string | null>(null);
  let open = $state(false);
  // Track a keyboard selection by value so a refresh cannot move it to
  // another item. Null means the extra option for taking what was typed.
  let cursor = $state<string | null>();
  // Whether the mark was set before the choices were read, by a person who
  // has not moved it since.
  let early = $state(false);
  const listId = $derived(`${id}-choices`);
  const matches = $derived(typed === null ? [...choices] : matchingChoices(choices, typed));
  // What was typed, where it can be taken as it stands and names no choice.
  const other = $derived.by(() => {
    const words = typed?.trim() ?? "";
    return allowOther && words !== "" && !namedChoice(choices, words) ? words : null;
  });
  // The matches under their headings, each heading once and in the order
  // its first match came, so the best match leads the list.
  const groups = $derived.by(() => {
    const byHeading = new Map<string, SettingsChoice[]>();
    for (const choice of matches) {
      const heading = choice.group ?? "";
      const members = byHeading.get(heading);
      if (members) members.push(choice);
      else byHeading.set(heading, [choice]);
    }
    let index = 0;
    return [...byHeading].map(([heading, members]) => ({
      heading,
      members: members.map((choice) => ({ choice, index: index++ })),
    }));
  });
  // The choices in the order the list shows them, which the arrow keys follow.
  const shown = $derived(groups.flatMap(({ members }) => members.map(({ choice }) => choice)));
  const count = $derived(shown.length + (other === null ? 0 : 1));
  const marked = $derived(cursor === null ? (other === null ? -1 : shown.length)
    : shown.findIndex(choice => choice.value === cursor));

  // Choose a starting value only on user input. A refresh may leave
  // nothing marked until the person moves the cursor again.
  function markInitial(): void {
    early = !known;
    const saved = typed === null && shown.find(choice =>
      selectedValue === undefined ? choiceLabel(choice) === text : choice.value === selectedValue);
    cursor = (saved || shown[0])?.value ?? (other === null ? undefined : null);
  }
  // The first reading of the choices is no refresh: what was typed is judged
  // against them as if they had been there.
  $effect.pre(() => {
    if (known && early) untrack(markInitial);
  });
  const optionId = (index: number) => `${id}-choice-${index}`;
  const markedId = $derived(open && marked >= 0 ? optionId(marked) : undefined);

  $effect(() => {
    const target = markedId;
    if (target) void tick().then(() => document.getElementById(target)?.scrollIntoView?.({ block: "nearest" }));
  });

  // Opens the list; while nothing is typed it opens on the choice the field
  // shows.
  function unfold(): void {
    if (open) return;
    open = true;
    markInitial();
  }

  let field = $state<HTMLInputElement>();

  // The field holds nothing typed any more. A page that watches for text
  // typed and not yet taken hears of it as it hears of a field being left.
  function settled(): void {
    typed = null;
    open = false;
    cursor = undefined;
    early = false;
    if (!field) return;
    // Text typed and settled within one update leaves nothing for the next
    // drawing to change, so the field is put back by hand.
    field.value = text;
    field.dispatchEvent(new Event("change", { bubbles: true }));
  }

  function take(value: string): void {
    settled();
    onpick(value);
  }

  function takeMarked(): void {
    if (marked < shown.length) take(shown[marked].value);
    else if (other !== null) take(other);
  }

  // What leaving the field, or Enter on it, does with text still typed in
  // it: the choice it names is taken, or the text itself where the setting
  // takes such text; otherwise the field goes back to what it showed.
  function takeTyped(): void {
    if (typed === null) return;
    const words = typed.trim();
    const named = namedChoice(choices, words);
    settled();
    if (words === "") onclear?.();
    else if (named) onpick(named.value);
    else if (allowOther) onpick(words);
  }

  function onkeydown(event: KeyboardEvent): void {
    if (event.isComposing || event.altKey || event.ctrlKey || event.metaKey) return;
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      if (!open) {
        unfold();
      } else if (count > 0) {
        const down = event.key === "ArrowDown";
        const index = marked < 0 ? (down ? 0 : count - 1) : (marked + (down ? 1 : count - 1)) % count;
        cursor = shown[index]?.value ?? null;
        early = false;
      }
    } else if (event.key === "Enter") {
      // Enter in a field of a form would otherwise submit the form.
      if (!open && typed === null) return;
      event.preventDefault();
      if (open && marked < 0 && cursor !== undefined) return;
      if (open && marked >= 0) takeMarked();
      else takeTyped();
    } else if (event.key === "Escape") {
      if (!open && typed === null) return;
      event.preventDefault();
      event.stopPropagation();
      if (open) open = false;
      else settled();
    }
  }
</script>

<div class="combobox">
  <input
    {id}
    bind:this={field}
    data-taken-on-leave={takeOnLeave ? "" : undefined}
    class={["input", mono && "mono"]}
    type="text"
    role="combobox"
    autocomplete="off"
    autocapitalize="none"
    spellcheck="false"
    aria-label={label}
    aria-autocomplete="list"
    aria-expanded={open}
    aria-controls={listId}
    aria-activedescendant={markedId}
    aria-invalid={invalid ? "true" : undefined}
    aria-describedby={describedBy}
    {placeholder}
    {disabled}
    value={typed ?? text}
    oninput={(event) => { typed = event.currentTarget.value; open = true; markInitial(); }}
    onclick={unfold}
    onchange={() => { if (takeOnLeave) takeTyped(); }}
    onblur={() => { open = false; if (!takeOnLeave && typed?.trim() === "") typed = null; }}
    {onkeydown}
  />
  {#if open}
    <!-- A press on the list, its scroll bar included, leaves the field in focus. -->
    <div class="choices float" role="presentation" onmousedown={(event) => event.preventDefault()}>
      <div id={listId} role="listbox" aria-label={label}>
        {#each groups as { heading, members } (heading)}
          <div role="group" aria-label={heading || undefined}>
            {#if heading}<div class="heading" aria-hidden="true">{heading}</div>{/if}
            {#each members as { choice, index } (choice.value)}
              <button
                type="button"
                role="option"
                tabindex="-1"
                id={optionId(index)}
                aria-selected={markedId === optionId(index)}
                onclick={() => take(choice.value)}
              >
                <strong class:mono>{choiceLabel(choice)}</strong>
                {#if choice.label && choice.label !== choice.value}<span class="held mono">{choice.value}</span>{/if}
                {#if choice.description}<span class="description">{choice.description}</span>{/if}
              </button>
            {/each}
          </div>
        {/each}
        {#if other !== null}
          <button
            type="button"
            role="option"
            tabindex="-1"
            id={optionId(shown.length)}
            aria-selected={markedId === optionId(shown.length)}
            onclick={() => take(other)}
          >
            <strong>{otherVerb} “{other}”</strong>
            <span class="description">It is not in this list, and is taken as typed.</span>
          </button>
        {/if}
      </div>
      {#if count === 0}
        <div class="nothing">{choices.length === 0 ? "Nothing is offered here." : "Nothing offered here matches."}</div>
      {/if}
      <span class="sr-only" role="status">{count === 1 ? "1 choice" : `${count} choices`}</span>
    </div>
  {/if}
</div>

<style>
  .combobox {
    position: relative;
    width: 100%;
    max-width: 30rem;
  }

  .choices {
    position: absolute;
    z-index: 3;
    inset: calc(100% + var(--space-1)) 0 auto;
    color: var(--ink);
    font-size: var(--font-body-sm);
  }

  [role="listbox"] {
    max-height: min(20rem, 45dvh);
    overscroll-behavior: contain;
    overflow-y: auto;
  }

  .heading,
  .nothing {
    padding: var(--space-2) var(--space-3) var(--space-1);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .nothing {
    padding-bottom: var(--space-2);
  }

  [role="group"] + [role="group"] {
    border-top: var(--rule);
  }

  button {
    display: block;
    width: 100%;
    padding: var(--space-2) var(--space-3);
    text-align: left;
    overflow-wrap: anywhere;
    line-height: 1.45;
  }

  button:hover,
  button[aria-selected="true"] {
    background: var(--surface-2);
  }

  button[aria-selected="true"] {
    box-shadow: inset 3px 0 var(--accent);
  }

  strong {
    margin-right: var(--space-2);
    font-weight: 550;
  }

  .mono {
    font-family: var(--font-mono);
    font-size: var(--font-label-md);
  }

  .held {
    margin-right: var(--space-2);
    color: var(--ink-mute);
  }

  .description {
    display: block;
    color: var(--ink-soft);
    font-size: var(--font-label-md);
  }
</style>
