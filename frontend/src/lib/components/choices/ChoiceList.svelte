<!--
  Several choices from what the installation offers: each one chosen is
  listed with what it is and a way to take it off, and a field below finds
  another to add. Where the setting takes more than the list holds, such as
  a pattern, what was typed can be added as it stands; an entry the
  installation does not offer says so.
-->
<script lang="ts">
  import ChoiceCombobox from "./ChoiceCombobox.svelte";
  import { choiceLabel, offeredChoice, type SettingsChoice } from "../../settings-choices";

  interface Props {
    id: string;
    label: string;
    values: readonly string[];
    choices: readonly SettingsChoice[];
    /** Whether the offered choices have been read. */
    known?: boolean;
    /** Whether the setting takes an entry the list does not hold. */
    allowOther?: boolean;
    /** What an entry the list does not hold is, where the setting gives such entries a meaning; null where it is only absent. */
    describeOther?: (value: string) => string | null;
    /** What the list says while it holds nothing. */
    emptyWords: string;
    /** What the adding field says before anything is typed. */
    addWords?: string;
    disabled?: boolean;
    invalid?: boolean;
    describedBy?: string;
    onchange: (values: string[]) => void;
  }

  let {
    id, label, values, choices, known = true, allowOther = false, describeOther, emptyWords,
    addWords = "Find one to add…", disabled = false, invalid = false, describedBy, onchange,
  }: Props = $props();

  // A saved list may hold an entry twice, which means no more than holding
  // it once: it is listed once, and any change made here leaves it once.
  const entries = $derived([...new Set(values)]);
  const remaining = $derived(choices.filter((choice) => !entries.includes(choice.value)));

  // What an entry is: what the installation says of it, what the setting
  // makes of an entry outside the list, or that it is not offered here.
  function entry(value: string): { name: string; held: string | null; words: string | null; absent: boolean } {
    const choice = offeredChoice(choices, value);
    if (choice) {
      const name = choiceLabel(choice);
      return { name, held: name === value ? null : value, words: choice.description ?? null, absent: false };
    }
    const meaning = describeOther?.(value) ?? null;
    if (meaning !== null) return { name: value, held: null, words: meaning, absent: false };
    return { name: value, held: null, words: known ? "Not among what is offered here now." : null, absent: known };
  }
</script>

<div class="choice-list" role="group" aria-label={label}>
  {#if entries.length > 0}
    <ul class="ruled-list">
      {#each entries as value (value)}
        {@const { name, held, words, absent } = entry(value)}
        <li>
          <span class="what">
            <span class="name">{name}</span>
            {#if held}<span class="held">{held}</span>{/if}
            {#if words}<small class:absent>{words}</small>{/if}
          </span>
          <button
            type="button"
            class="btn small"
            {disabled}
            aria-label={`Remove ${name} from ${label}`}
            onclick={() => onchange(entries.filter((other) => other !== value))}
          >Remove</button>
        </li>
      {/each}
    </ul>
  {:else}
    <p class="setting-note">{emptyWords}</p>
  {/if}
  <ChoiceCombobox
    {id}
    label={`Add to ${label}`}
    choices={remaining}
    {known}
    {allowOther}
    takeOnLeave={allowOther}
    otherVerb="Add"
    mono
    placeholder={addWords}
    {disabled}
    {invalid}
    {describedBy}
    onpick={(value) => { if (!entries.includes(value)) onchange([...entries, value]); }}
  />
</div>

<style>
  .choice-list {
    display: grid;
    gap: var(--space-2);
    width: 100%;
    max-width: 30rem;
  }

  li {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: var(--space-4);
    padding: var(--space-2) 0;
    overflow-wrap: anywhere;
  }

  .what {
    min-width: 0;
  }

  .name,
  .held {
    font-family: var(--font-mono);
    font-size: var(--font-label-md);
    color: var(--ink);
  }

  .held {
    margin-left: var(--space-2);
    color: var(--ink-mute);
  }

  small {
    display: block;
    color: var(--ink-mute);
    font-size: var(--font-label-md);
    line-height: 1.45;
  }

  small.absent {
    color: var(--warning);
  }
</style>
