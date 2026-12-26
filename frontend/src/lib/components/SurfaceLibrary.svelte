<!--
  The shared surface library — the catalogue of surfaces saved for reuse.

  Each entry carries the name, description and tags written when it was
  saved; the catalogue never carries content. From a session, an entry is
  added as a new surface of that session (with its saved content inside the
  entry's origin topic, the bare shape elsewhere). Entries
  can be removed here; removal leaves every surface seeded from the entry
  untouched. An entry's name, description and tags can be changed here too:
  the entry stays the one it was, with what it saved.
-->
<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { deleteLibraryEntry, updateLibraryEntry } from "../api/surfaces";
  import { momentWords } from "../schedule-words";
  import Icon from "./Icon.svelte";
  import type { SurfacesStore } from "../stores/surfaces";
  import type { LibraryEntrySummary } from "../protocol/LibraryEntrySummary";
  import type { Topic } from "../types";

  interface Props {
    store: SurfacesStore;
    // The session an entry is added to; null on the front door.
    sessionId: string | null;
    // Names the scope each entry was saved from.
    topics?: Topic[];
    generalName?: string;
    onClose?: () => void;
    // The entry was added as a surface of the session: show it.
    onSurfaceAdded?: (surfaceId: string) => void;
  }

  let { store, sessionId, topics = [], generalName = "General", onClose, onSurfaceAdded }: Props = $props();

  function originName(topicId: string | undefined): string {
    if (!topicId) return generalName;
    return topics.find((topic) => topic.id === topicId)?.name ?? "another topic";
  }

  let filter = $state("");
  let busyEntryId = $state<string | null>(null);
  let pendingRemove = $state<string | null>(null);
  let error = $state<string | null>(null);
  // The entry whose name, description and tags are being changed, if any.
  let editing = $state.raw<LibraryEntrySummary | null>(null);
  let editName = $state("");
  let editDescription = $state("");
  // The tags the entry keeps, each whole, and those typed to be added. A
  // tag is never put into one line of text with the others and cut out of
  // it again: one that holds a comma would come back as two.
  let editTags = $state.raw<string[]>([]);
  let editNewTags = $state("");

  onMount(() => {
    // A read that fails is said on the page, from the store's own account of it.
    void store.refreshLibrary();
  });

  // The person left the library. A surface still being added is added, and
  // is in the session's list when they go there; it does not take them out
  // of where they went.
  let left = false;
  onDestroy(() => {
    left = true;
  });

  const entries = $derived.by(() => {
    const needle = filter.trim().toLowerCase();
    if (!needle) return store.library;
    return store.library.filter(
      (entry) =>
        entry.name.toLowerCase().includes(needle) ||
        entry.description.toLowerCase().includes(needle) ||
        entry.tags.some((tag) => tag.includes(needle)),
    );
  });

  async function addToSession(entryId: string, name: string): Promise<void> {
    if (!sessionId) return;
    busyEntryId = entryId;
    error = null;
    try {
      const surface = await store.createSurface(sessionId, name, entryId);
      if (!surface || left || surface.session_id !== sessionId) return;
      void store.openSurface(surface);
      onSurfaceAdded?.(surface.id);
    } catch (err) {
      error = err instanceof Error ? err.message : "Could not add surface to session.";
    } finally {
      busyEntryId = null;
    }
  }

  function startEditing(entry: LibraryEntrySummary): void {
    // Compare the form to what was shown when it opened. A live refresh
    // while typing must not turn an untouched field into an overwrite.
    editing = { ...entry, tags: [...entry.tags] };
    editName = entry.name;
    editDescription = entry.description;
    editTags = [...entry.tags];
    editNewTags = "";
    pendingRemove = null;
    error = null;
  }

  // Save the edit as a change to the entry itself. Only what the person
  // altered is sent, so a field somebody else changed meanwhile is kept.
  async function saveEdit(): Promise<void> {
    const entry = editing;
    if (!entry) return;
    const name = editName.trim();
    const description = editDescription.trim();
    if (!name || !description) return;
    const tags = [...editTags, ...editNewTags.split(",").map((tag) => tag.trim()).filter(Boolean)];
    const tagsChanged = tags.length !== entry.tags.length || tags.some((tag, at) => tag !== entry.tags[at]);
    // The form as it was sent. The fields stay open to typing while the
    // save is out, and what is typed then is not in it.
    const sent = { name: editName, description: editDescription, tags: editTags, newTags: editNewTags };
    busyEntryId = entry.id;
    error = null;
    try {
      await updateLibraryEntry(entry.id, {
        name: name === entry.name ? undefined : name,
        description: description === entry.description ? undefined : description,
        tags: tagsChanged ? tags : undefined,
      });
      if (editing === entry) {
        const tagsAsSent = editTags === sent.tags && editNewTags === sent.newTags;
        if (editName === sent.name && editDescription === sent.description && tagsAsSent) {
          editing = null;
        } else {
          // Something was typed since. It stays, measured from here on
          // against the entry as just saved, so the next save sends it alone.
          editing = { ...entry, name, description, tags };
          if (tagsAsSent) {
            editTags = tags;
            editNewTags = "";
          }
        }
      }
    } catch (err) {
      error = err instanceof Error ? err.message : "Could not save change.";
      return;
    } finally {
      busyEntryId = null;
    }
    // The change is saved, whatever comes of reading the catalogue again:
    // the store reads it again itself, and on the signal the change sends.
    await store.refreshLibrary();
  }

  async function remove(entryId: string): Promise<void> {
    busyEntryId = entryId;
    error = null;
    try {
      await deleteLibraryEntry(entryId);
      await store.refreshLibrary();
    } catch (err) {
      error = err instanceof Error ? err.message : "Could not remove surface from library.";
    } finally {
      busyEntryId = null;
      pendingRemove = null;
    }
  }
</script>

<section class="page-column surface-library" aria-label="Surface library">
  <header class="page-head">
    <div>
      <h1>Surface library</h1>
      <p>
        Surfaces saved to use again. Adding one gives a session its own copy to change; the saved one stays as it was.
      </p>
    </div>
    {#if onClose}
      <button type="button" class="btn quiet" onclick={onClose} aria-label="Close library">
        <Icon name="back" /><span>Back to session</span>
      </button>
    {/if}
  </header>

  <div class="tools">
    <input
      type="search"
      class="input"
      aria-label="Filter the library"
      placeholder="Find by name, description or tag"
      bind:value={filter}
    />
    {#if !sessionId}
      <p class="note">Open a session to add one of these to it.</p>
    {/if}
  </div>

  {#if error}
    <p class="notice error" role="alert"><span>{error}</span></p>
  {/if}

  {#if store.libraryRead === "failed"}
    <p class="notice error" role="alert">
      <span>{store.library.length ? "Could not refresh the library. Showing the last list." : "Could not load the library."}</span>
      <button type="button" class="text-btn" onclick={() => void store.refreshLibrary()}>Try again</button>
    </p>
  {/if}

  {#if store.libraryRead === "pending"}
    <p class="empty" role="status">Loading library…</p>
  {:else if store.libraryRead === "read" && store.library.length === 0}
    <div class="empty">
      <p class="empty-title">No saved surfaces yet</p>
      <p>In a session, open a surface and save it to the library. It is then listed here for every session to use.</p>
    </div>
  {:else if store.libraryRead === "read" && entries.length === 0}
    <p class="empty">Nothing in the library matches “{filter.trim()}”.</p>
  {:else if entries.length > 0}
    <ul class="ruled-list entries">
      {#each entries as entry (entry.id)}
        <li class="entry">
          <div class="entry-text">
            <strong class="entry-name">{entry.name}</strong>
            {#if entry.description}<span class="entry-description">{entry.description}</span>{/if}
            <span class="entry-meta">
              <span class="entry-origin">Saved from {entry.origin_topic_deleted ? "a topic since deleted" : originName(entry.origin_topic_id ?? undefined)}</span>
              <time datetime={entry.created_at}>{momentWords(entry.created_at)}</time>
              {#each entry.tags as tag (tag)}
                <span class="tag">{tag}</span>
              {/each}
            </span>
          </div>
          <div class="entry-actions">
            {#if pendingRemove === entry.id}
              <span class="confirm">Remove it from the library? Copies in sessions are kept.</span>
              <button type="button" class="btn small danger" disabled={busyEntryId === entry.id} onclick={() => void remove(entry.id)}>Remove</button>
              <button type="button" class="btn small quiet" onclick={() => (pendingRemove = null)}>Cancel</button>
            {:else}
              {#if sessionId}
                <button
                  type="button"
                  class="btn small"
                  disabled={busyEntryId === entry.id}
                  onclick={() => void addToSession(entry.id, entry.name)}
                >
                  <Icon name="plus" /><span>Add to session</span>
                </button>
              {/if}
              <button type="button" class="text-btn" aria-expanded={editing?.id === entry.id} onclick={() => (editing?.id === entry.id ? (editing = null) : startEditing(entry))}>Edit</button>
              <button type="button" class="text-btn" onclick={() => (pendingRemove = entry.id)}>Remove…</button>
            {/if}
          </div>
          {#if editing?.id === entry.id}
            <form
              class="entry-edit"
              aria-label={`Edit ${entry.name}`}
              onsubmit={(event) => {
                event.preventDefault();
                void saveEdit();
              }}
            >
              <label><span>Name</span><input class="input" aria-label="Entry name" bind:value={editName} /></label>
              <label><span>Description</span><textarea class="input" aria-label="Entry description" rows="3" bind:value={editDescription}></textarea></label>
              <div class="entry-tags" role="group" aria-label="Entry tags">
                <span>Tags</span>
                {#if editTags.length > 0}
                  <ul class="kept-tags" aria-label="Tags on this entry">
                    {#each editTags as tag (tag)}
                      <li class="tag">
                        <span>{tag}</span>
                        <button type="button" class="icon-btn" aria-label={`Remove tag ${tag}`} title="Remove this tag" onclick={() => (editTags = editTags.filter((kept) => kept !== tag))}><Icon name="close" size={0.75} /></button>
                      </li>
                    {/each}
                  </ul>
                {/if}
                <label><span>Add tags, separated by commas</span><input class="input" aria-label="Tags to add" bind:value={editNewTags} /></label>
              </div>
              <p class="note">Surfaces already started from this entry are not changed.</p>
              <div class="edit-actions">
                <button type="submit" class="btn small primary" disabled={busyEntryId === entry.id || !editName.trim() || !editDescription.trim()}>Save</button>
                <button type="button" class="btn small quiet" onclick={() => (editing = null)}>Cancel</button>
              </div>
            </form>
          {/if}
        </li>
      {/each}
    </ul>
  {/if}
</section>

<style>
  .tools {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-3) var(--space-4);
    padding-bottom: var(--space-4);
  }

  .tools .input {
    width: 22rem;
    max-width: 100%;
  }

  .note,
  .empty {
    max-width: var(--measure);
    color: var(--ink-mute);
    font-size: var(--font-body-sm);
  }

  .empty {
    padding: var(--space-5) 0;
  }

  .empty-title {
    padding-bottom: var(--space-1);
    color: var(--ink);
    font-size: var(--font-title-3);
    font-weight: 600;
  }

  .entry {
    display: flex;
    flex-wrap: wrap;
    align-items: flex-start;
    gap: var(--space-4);
    padding: var(--space-4) 0;
  }

  .entry-edit {
    flex-basis: 100%;
    display: grid;
    gap: var(--space-3);
    max-width: var(--measure);
  }

  .entry-edit label,
  .entry-tags {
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

  .edit-actions {
    display: flex;
    gap: var(--space-2);
  }

  .entry-text {
    flex: 1;
    display: grid;
    gap: var(--space-1);
    min-width: 0;
  }

  .entry-name {
    color: var(--ink);
    font-weight: 500;
  }

  .entry-description {
    max-width: var(--measure);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    line-height: 1.5;
  }

  .entry-meta {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-1) var(--space-3);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .entry-actions {
    display: flex;
    flex: none;
    flex-wrap: wrap;
    align-items: center;
    justify-content: flex-end;
    gap: var(--space-2);
    max-width: 24rem;
  }

  .confirm {
    flex-basis: 100%;
    color: var(--ink-soft);
    font-size: var(--font-label-md);
    text-align: right;
  }

  @media (max-width: 640px) {
    .entry {
      flex-direction: column;
    }

    .entry-actions {
      justify-content: flex-start;
    }

    .confirm {
      text-align: left;
    }
  }
</style>
