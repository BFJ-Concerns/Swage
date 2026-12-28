<!--
  The list of what waits for the person's yes: each entry in words with a way
  to take it off, and a way to add another. The fixed entry is shown first
  and cannot be taken off.
-->
<script lang="ts">
  import { ALWAYS_WAITS, FIXED_ENTRIES, NAMED_KINDS, waitsWords } from "../../waits-for-yes";

  interface Props {
    entries: string[];
    onChange: (entries: string[]) => void;
  }

  let { entries, onChange }: Props = $props();

  let choice = $state("");
  let which = $state("");
  const named = $derived(NAMED_KINDS.find(({ kind }) => kind === choice));
  const entry = $derived(named ? (which.trim() ? `${choice}:${which.trim()}` : "") : choice);
  const addable = $derived(entry !== "" && !entries.includes(entry));

  function add(): void {
    if (!addable) return;
    onChange([...entries, entry]);
    choice = "";
    which = "";
  }
</script>

<div class="waits" role="group" aria-label="What waits for your yes">
  <ul class="ruled-list">
    <li><span>{ALWAYS_WAITS}</span><span class="tag">Except under No limits</span></li>
    {#each entries as listed (listed)}
      <li>
        <span>{waitsWords(listed)}</span>
        <button
          type="button"
          class="btn small"
          aria-label={`Stop asking: ${waitsWords(listed)}`}
          onclick={() => onChange(entries.filter((other) => other !== listed))}
        >Remove</button>
      </li>
    {/each}
  </ul>
  <div class="add">
    <select class="input" aria-label="What else should wait for your yes" bind:value={choice}>
      <option value="">Add something…</option>
      {#each FIXED_ENTRIES.filter((fixed) => !entries.includes(fixed)) as fixed (fixed)}
        <option value={fixed}>{waitsWords(fixed)}</option>
      {/each}
      {#each NAMED_KINDS as { kind, label } (kind)}<option value={kind}>{label}</option>{/each}
    </select>
    {#if named}
      <input
        class="input"
        aria-label={`${named.label}: which one`}
        placeholder={named.placeholder}
        bind:value={which}
        onkeydown={(event) => { if (event.key === "Enter") { event.preventDefault(); add(); } }}
      />
    {/if}
    <button type="button" class="btn small" disabled={!addable} onclick={add}>Add</button>
  </div>
</div>

<style>
  .waits {
    display: grid;
    gap: var(--space-3);
  }

  li {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-4);
    padding: 0.5rem 0;
    font-size: var(--font-body-sm);
    overflow-wrap: anywhere;
  }

  .add {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-3);
  }

  .add .input {
    flex: 1;
    min-width: 10rem;
  }
</style>
