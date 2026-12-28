<!--
  One choice from what the installation offers: a field that finds a choice
  by its name or by what it does, says what the one chosen is, and says so
  when the one saved is no longer offered, so that it can be replaced.
-->
<script lang="ts">
  import ChoiceCombobox from "./ChoiceCombobox.svelte";
  import { choiceLabel, offeredChoice, type SettingsChoice } from "../../settings-choices";

  interface Props {
    id: string;
    label: string;
    /** What the setting holds; empty where nothing is chosen. */
    value: string;
    choices: readonly SettingsChoice[];
    /** Whether the offered choices have been read, so that a value outside them can be told from one not yet looked up. */
    known?: boolean;
    /** Whether the setting takes a value the list does not hold. */
    allowOther?: boolean;
    /** What nothing chosen means, such as “Not set”; absent, the setting always holds a choice. */
    emptyWords?: string;
    disabled?: boolean;
    invalid?: boolean;
    describedBy?: string;
    onchange: (value: string) => void;
  }

  let {
    id, label, value, choices, known = true, allowOther = false, emptyWords,
    disabled = false, invalid = false, describedBy, onchange,
  }: Props = $props();

  const chosen = $derived(offeredChoice(choices, value));
  const clearable = $derived(emptyWords !== undefined);
  const noteId = $derived(`${id}-chosen`);
  const absent = $derived(value !== "" && known && !chosen);
  const describes = $derived([describedBy, chosen?.description || absent ? noteId : null].filter(Boolean).join(" ") || undefined);
</script>

<div class="choice-field">
  <div class="row">
    <ChoiceCombobox
      {id}
      {label}
      {choices}
      {known}
      selectedValue={value}
      text={chosen ? choiceLabel(chosen) : value}
      {allowOther}
      takeOnLeave
      mono
      placeholder={emptyWords}
      {disabled}
      {invalid}
      describedBy={describes}
      onpick={onchange}
      onclear={clearable ? () => onchange("") : undefined}
    />
    {#if clearable && value !== ""}
      <button type="button" class="btn small" {disabled} aria-label={`Clear ${label}`} onclick={() => onchange("")}>Clear</button>
    {/if}
  </div>
  {#if absent}
    <small class="setting-note absent" id={noteId}>
      {#if allowOther}
        “{value}” is not among what is offered here now. It stays as it is until you choose another.
      {:else}
        “{value}” is no longer offered here. Choose another{clearable ? ", or clear it" : ""}.
      {/if}
    </small>
  {:else if chosen?.description}
    <small class="setting-note" id={noteId}>{chosen.description}</small>
  {/if}
</div>

<style>
  .choice-field {
    display: grid;
    gap: var(--space-1);
    width: 100%;
    max-width: 30rem;
  }

  .row {
    display: flex;
    align-items: center;
    gap: var(--space-2);
  }

  .absent {
    color: var(--warning);
  }
</style>
