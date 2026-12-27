<!--
  The tags something is to carry, and the box that adds one more. A tag is
  added on its own and kept whole, so it may hold a comma: nothing typed
  here is cut into several. It is shown in the lower case it is stored in. Each tag has a button that takes it off again.

  The field holds nothing itself. What is typed and what was added are the
  form's, which is told of each change and keeps them with the rest of what
  the person is writing.
-->
<script lang="ts">
  import { tagAsKept } from "../tag-lists";
  import Icon from "./Icon.svelte";

  interface Props {
    /** Names the group of tags among a form's other fields. */
    label: string;
    tags: readonly string[];
    /** A further tag as it is being typed. */
    typed: string;
    onTyped: (text: string) => void;
    /** A tag was added, by the button or the Enter key: the form empties `typed`. */
    onAdd: (tag: string) => void;
    onRemove: (tag: string) => void;
  }

  let { label, tags, typed, onTyped, onAdd, onRemove }: Props = $props();

  const tag = $derived(tagAsKept(typed));

  // Enter adds the tag being typed, in place of sending the whole form. With
  // nothing typed it is the form's, as in any other box.
  function addOnEnter(event: KeyboardEvent): void {
    if (event.key !== "Enter" || event.isComposing || !tag) return;
    event.preventDefault();
    onAdd(tag);
  }
</script>

<div class="tags-field" role="group" aria-label={label}>
  <span>Tags</span>
  {#if tags.length > 0}
    <ul class="kept-tags" aria-label="Tags">
      {#each tags as kept (kept)}
        <li class="tag">
          <span>{kept}</span>
          <button type="button" class="icon-btn" aria-label={`Remove tag ${kept}`} title="Remove this tag" onclick={() => onRemove(kept)}><Icon name="close" size={0.75} /></button>
        </li>
      {/each}
    </ul>
  {/if}
  <div class="add">
    <label>
      <span>Add a tag</span>
      <input class="input" aria-label="Tag to add" autocomplete="off" bind:value={() => typed, onTyped} onkeydown={addOnEnter} />
    </label>
    <button type="button" class="btn small" disabled={!tag} onclick={() => onAdd(tag)}>Add tag</button>
  </div>
  <p class="hint">Add tags one at a time. A tag is kept in lower case, and can hold a comma.</p>
</div>

<style>
  .tags-field,
  label {
    display: grid;
    gap: var(--space-1);
    color: var(--ink-soft);
    font-size: var(--font-label-md);
  }

  .kept-tags {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
    padding: 0;
    list-style: none;
  }

  .kept-tags .tag {
    display: inline-flex;
    align-items: center;
    gap: var(--space-1);
  }

  .add {
    display: flex;
    align-items: flex-end;
    gap: var(--space-2);
  }

  label {
    flex: 1;
    min-width: 0;
  }

  .hint {
    color: var(--ink-mute);
    font-size: var(--font-body-sm);
  }
</style>
