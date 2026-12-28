<!--
  The shared surface library — the catalogue of surfaces saved for reuse.

  Each entry carries the name, description and tags written when it was
  saved; the catalogue never carries content. From a session, an entry is
  added as a new surface of that session (with its saved content inside the
  entry's origin topic, the bare shape elsewhere). Entries
  can be removed here; removal leaves every surface seeded from the entry
  untouched. An entry's name, description and tags can be changed here too:
  the entry stays the one it was, with what it saved.

  A change being made to an entry is not the page's to hold. It is kept in
  the store's drafts by its entry, so changing a second entry leaves the
  first's as it was typed, and so does a look at the session and back. It
  goes when the person saves it or drops it.

  Adding an entry to the session is kept there too, by session and entry:
  each entry is busy on its own while its surface is being made, and stays
  so for someone who leaves the page and comes back, since asking again
  would make a second copy. What came of it is said beside the entry
  wherever the person was not here to be shown the new surface.
-->
<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { ApiError } from "../api/error";
  import { deleteLibraryEntry, updateLibraryEntry } from "../api/surfaces";
  import { momentWords } from "../schedule-words";
  import { tagAsKept, withTag } from "../tag-lists";
  import Icon from "./Icon.svelte";
  import TagsField from "./TagsField.svelte";
  import type { SurfacesStore } from "../stores/surfaces";
  import { NOT_ADDED } from "../stores/surface-drafts";
  import type { Addition, EntryEdit } from "../stores/surface-drafts";
  import type { LibraryEntryResponse } from "../protocol/LibraryEntryResponse";
  import type { LibraryEntrySummary } from "../protocol/LibraryEntrySummary";
  import type { SurfaceResponse } from "../protocol/SurfaceResponse";
  import type { Topic } from "../types";

  interface Props {
    store: SurfacesStore;
    // The session an entry is added to; null on the front door.
    sessionId: string | null;
    // Names the scope each entry was saved from.
    topics?: Topic[];
    generalName?: string;
    onClose?: () => void;
    // An entry was added as a surface of the session, and the person is
    // here to see it: show it.
    onSurfaceAdded?: (surfaceId: string) => void;
    // The gateway has no such session to add to: it was deleted, and this
    // page had not heard.
    onSessionGone?: (sessionId: string) => void;
  }

  let { store, sessionId, topics = [], generalName = "General", onClose, onSurfaceAdded, onSessionGone }: Props = $props();

  // Why something was refused, in the gateway's words. A request that got
  // no answer fails in the browser's ("Failed to fetch"), which say nothing
  // of what the person was doing: `otherwise` says that.
  function said(error: unknown, otherwise: string): string {
    return error instanceof ApiError ? error.message : otherwise;
  }

  function originName(topicId: string | undefined): string {
    if (!topicId) return generalName;
    return topics.find((topic) => topic.id === topicId)?.name ?? "another topic";
  }

  let filter = $state("");
  // The entries being removed, each until its own removal answers.
  let removing = $state<readonly string[]>([]);
  let pendingRemove = $state<string | null>(null);
  // Why removing an entry was refused. A change to an entry that was
  // refused says so in its own form, and an addition beside its entry.
  let error = $state<string | null>(null);

  // The change being made to each entry, read from the store each time: a
  // save can settle after the person has left this page.
  const edits = $derived(store.drafts.entries.all);
  // Changes begun on entries the library no longer has: someone removed the
  // entry meanwhile. Each is shown, for the person to read and drop.
  const editsOfRemoved = $derived(
    store.libraryRead === "read"
      ? Object.entries(edits).filter(([entryId]) => !store.library.some((entry) => entry.id === entryId))
      : [],
  );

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
    // The session as the person asked: another may be the library's by the
    // time the surface is made.
    const asked = sessionId;
    if (!asked || store.drafts.addition(asked, entryId).adding) return;
    store.drafts.writeAddition(asked, entryId, { adding: true, added: null, error: null });
    let surface: SurfaceResponse;
    try {
      surface = await store.createSurface(asked, name, entryId);
    } catch (err) {
      if (err instanceof ApiError && err.status === 404) {
        // The session is gone, which is the page's to say, and nothing
        // more is to be added to it from here.
        store.drafts.writeAddition(asked, entryId, null);
        onSessionGone?.(asked);
        return;
      }
      store.drafts.writeAddition(asked, entryId, {
        adding: false,
        added: null,
        error: said(err, "Could not add this surface to the session."),
      });
      return;
    }
    if (left || sessionId !== asked) {
      // The surface is made, and the person is no longer where they asked
      // for it. They are not taken back: it is said beside the entry, for
      // when they come to the library of that session again.
      store.drafts.writeAddition(asked, entryId, {
        adding: false,
        added: { surfaceId: surface.id, title: surface.title },
        error: null,
      });
      return;
    }
    store.drafts.writeAddition(asked, entryId, null);
    void store.openSurface(surface);
    onSurfaceAdded?.(surface.id);
  }

  /** Go to a surface that was added while the person was away from here. */
  function openAdded(session: string, entryId: string, surfaceId: string): void {
    store.drafts.writeAddition(session, entryId, null);
    onSurfaceAdded?.(surfaceId);
  }

  // The tags an entry is left with by a change to them: those it has, less
  // the ones taken off, with the ones added.
  function tagsAfter(has: readonly string[], change: Pick<EntryEdit, "removed" | "added">): string[] {
    const kept = has.filter((tag) => !change.removed.includes(tag));
    return [...kept, ...change.added.filter((tag) => !kept.includes(tag))];
  }

  // Gateway times are UTC. Compare the fractional seconds too, as two
  // writes can share the same JavaScript millisecond.
  function later(a: string, b: string): boolean {
    return a.replace(/Z$/, "") > b.replace(/Z$/, "");
  }

  // The tags an entry has, as far as this page knows. The catalogue follows
  // what anybody changes, and the form has the entry as its own last save
  // left it, which a catalogue not read again since does not show yet: the
  // later of the two is how the entry stands.
  function tagsOf(entryId: string, edit: EntryEdit): readonly string[] {
    const listed = store.library.find((entry) => entry.id === entryId);
    return listed && !later(edit.from.updated_at, listed.updated_at) ? listed.tags : edit.from.tags;
  }

  function startEditing(entry: LibraryEntrySummary): void {
    const { name, description, updated_at } = entry;
    store.drafts.entries.open(entry.id, {
      from: { name, description, tags: [...entry.tags], updated_at },
      name,
      description,
      removed: [],
      added: [],
      newTag: "",
      saving: false,
      error: null,
    });
    pendingRemove = null;
  }

  function changeEdit(entryId: string, change: Partial<EntryEdit>): void {
    store.drafts.entries.change(entryId, change);
  }

  // During a save, the catalogue can show the write, miss it or already
  // show somebody else's next edit. Keep each explicit choice until the
  // answer, even if the catalogue happens to agree with it right now.
  function setTag(entryId: string, edit: EntryEdit, tag: string, keep: boolean, typed?: string): void {
    const pending = edit.unconfirmed;
    const listed = tagsOf(entryId, edit).includes(tag);
    const unsettled = edit.saving || pending?.tags.includes(tag);
    const clearInput = typed === undefined && (keep || tagAsKept(edit.newTag) === tag);
    changeEdit(entryId, {
      newTag: typed ?? (clearInput ? "" : edit.newTag),
      unconfirmed: pending && {
        ...pending,
        input: clearInput ? "" : pending.input,
        changed: withTag(pending.changed, tag),
      },
      added: keep && (unsettled || !listed)
        ? withTag(edit.added, tag)
        : edit.added.filter((added) => added !== tag),
      removed: !keep && (unsettled || listed)
        ? withTag(edit.removed, tag)
        : edit.removed.filter((removed) => removed !== tag),
    });
  }

  function typeTag(entryId: string, edit: EntryEdit, newTag: string): void {
    const pending = edit.unconfirmed;
    if (!pending?.input) {
      changeEdit(entryId, { newTag });
      return;
    }
    // Replacing the input undoes the tag sent straight from it. Pressing
    // Add instead confirms it and frees the input for a different tag.
    setTag(entryId, edit, pending.input, tagAsKept(newTag) === pending.input, newTag);
  }

  // Save the edit as a change to the entry itself. Only what the person
  // altered is sent, so a field somebody else changed meanwhile is kept.
  async function saveEdit(entryId: string): Promise<void> {
    // The form as it is sent. Its fields stay open to typing while the save
    // is out, and what is typed then is not in it.
    const sent = edits[entryId];
    if (!sent || sent.saving) return;
    const name = sent.name.trim();
    const description = sent.description.trim();
    if (!name || !description) return;
    // A tag typed and not yet added is one the person means the entry to have.
    const typed = tagAsKept(sent.newTag);
    const present = tagsOf(entryId, sent).includes(typed) && !sent.unconfirmed?.tags.includes(typed);
    const added = present ? sent.added : withTag(sent.added, typed);
    const taken = sent.removed.filter((tag) => tag !== typed);
    // The input can supply a new tag or cancel a removal. Clearing it
    // while the request is out undoes either choice.
    const input = !sent.added.includes(typed) && (!present || sent.removed.includes(typed)) ? typed : "";
    const sendName = name !== sent.from.name || !!sent.unconfirmed?.name;
    const sendDescription = description !== sent.from.description || !!sent.unconfirmed?.description;
    changeEdit(entryId, {
      unconfirmed: { name: sendName, description: sendDescription, tags: [...added, ...taken], input, changed: [] },
    });
    const answer = store.drafts.entries.send(entryId);
    let saved: LibraryEntryResponse;
    try {
      saved = await updateLibraryEntry(entryId, {
        name: sendName ? name : undefined,
        description: sendDescription ? description : undefined,
        ...(added.length ? { add_tags: [...added] } : {}),
        ...(taken.length ? { remove_tags: taken } : {}),
      });
    } catch (err) {
      // A refusal settles this request. A lost response leaves the draft
      // responsible for undoing even a write the catalogue has yet to show.
      const refused = err instanceof ApiError && err.status >= 400 && err.status < 500;
      answer(() => ({
        ...(refused ? { unconfirmed: sent.unconfirmed } : {}),
        error: said(err, "Could not save this change."),
      }));
      return;
    }
    // The answer is for the form that sent it. One opened since, after a
    // Cancel while the save was out, began from the entry as the page then
    // showed it and is measured against that: this answer is none of its
    // own, and would have its next save send the older name back.
    answer((held) => {
      const listed = store.library.find((entry) => entry.id === entryId);
      const latest = listed && later(listed.updated_at, saved.updated_at) ? listed : saved;
      // Only choices made since Save can still be outstanding. Compare
      // those with the newest row, including a reversal by another editor.
      const changed = held.unconfirmed?.changed ?? [];
      const removed = held.removed.filter((tag) => changed.includes(tag) && latest.tags.includes(tag));
      const stillToAdd = held.added.filter((tag) => changed.includes(tag) && !latest.tags.includes(tag));
      const nameAsSent = held.name === sent.name;
      const descriptionAsSent = held.description === sent.description;
      if (
        nameAsSent && descriptionAsSent && held.newTag === sent.newTag &&
        removed.length === 0 && stillToAdd.length === 0
      ) {
        return null;
      }
      // Something was typed since. It stays, measured from here on against
      // the entry as just saved, so the next save sends it alone. A field
      // that is still as it was sent takes what the entry now holds with
      // the measure. Where the person had changed it, that is what they
      // typed, as the gateway keeps it. Where they had not, somebody else
      // may have changed it meanwhile, and the next save would otherwise
      // send the older text back over theirs. A field typed in since the
      // save went out is theirs, even where they have put it back as it
      // was before.
      const from = {
        name: latest.name,
        description: latest.description,
        tags: [...latest.tags],
        updated_at: latest.updated_at,
      };
      return {
        from,
        removed,
        unconfirmed: undefined,
        added: stillToAdd,
        ...(held.newTag === sent.newTag ? { newTag: "" } : {}),
        ...(nameAsSent ? { name: from.name } : {}),
        ...(descriptionAsSent ? { description: from.description } : {}),
      };
    });
    // The change is saved, whatever comes of reading the catalogue again:
    // the store reads it again itself, and on the signal the change sends.
    // The catalogue has the entry as it was saved meanwhile, so a change
    // begun before that read starts from these tags and not the older ones.
    const { name: savedName, description: savedDescription, tags: savedTags, updated_at } = saved;
    await store.refreshLibrary((entries) => entries.map((entry) => entry.id === entryId && later(updated_at, entry.updated_at)
      ? { ...entry, name: savedName, description: savedDescription, tags: savedTags, updated_at }
      : entry));
  }

  async function remove(entryId: string): Promise<void> {
    removing = [...removing, entryId];
    error = null;
    try {
      await deleteLibraryEntry(entryId);
      // A change the person was making to it goes with it, by their own act.
      store.drafts.entries.close(entryId);
      await store.refreshLibrary();
    } catch (err) {
      error = said(err, "Could not remove this surface from the library.");
    } finally {
      removing = removing.filter((other) => other !== entryId);
      // The question that was answered is put away, and no other entry's.
      if (pendingRemove === entryId) pendingRemove = null;
    }
  }
</script>

{#snippet outcome(sessionId: string, entryId: string, addition: Addition)}
  {#if addition.error}
    <p class="notice error addition" role="alert">
      <span>{addition.error}</span>
      <button type="button" class="text-btn" onclick={() => store.drafts.writeAddition(sessionId, entryId, null)}>Dismiss</button>
    </p>
  {:else if addition.added}
    {@const added = addition.added}
    <p class="notice success addition" role="status">
      <span>Added to the session as “{added.title}”.</span>
      <button type="button" class="text-btn" onclick={() => openAdded(sessionId, entryId, added.surfaceId)}>Open it</button>
      <button type="button" class="text-btn" onclick={() => store.drafts.writeAddition(sessionId, entryId, null)}>Dismiss</button>
    </p>
  {/if}
{/snippet}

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

  {#if sessionId}
    {#each store.drafts.additionsFor(sessionId) as [entryId, addition] (entryId)}
      {#if !entries.some((entry) => entry.id === entryId)}
        {@render outcome(sessionId, entryId, addition)}
      {/if}
    {/each}
  {/if}

  {#each editsOfRemoved as [entryId, edit] (entryId)}
    {@const tagsLeft = tagsAfter(edit.from.tags, { removed: edit.removed, added: withTag(edit.added, edit.newTag) })}
    <div class="removed-edit" role="group" aria-label={`Your change to ${edit.from.name}, which was removed`}>
      <p class="notice warning">
        <span>“{edit.from.name}” was removed from the library while you were changing it. What you had typed for it is below.</span>
        <button type="button" class="text-btn" onclick={() => store.drafts.entries.close(entryId)}>Discard</button>
      </p>
      <dl>
        <dt>Name</dt>
        <dd>{edit.name}</dd>
        <dt>Description</dt>
        <dd>{edit.description}</dd>
        {#if tagsLeft.length > 0}
          <dt>Tags</dt>
          <dd>
            {#each tagsLeft as tag (tag)}
              <span class="tag">{tag}</span>
            {/each}
          </dd>
        {/if}
      </dl>
    </div>
  {/each}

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
        {@const edit = edits[entry.id]}
        {@const addition = sessionId ? store.drafts.addition(sessionId, entry.id) : NOT_ADDED}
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
              <button type="button" class="btn small danger" disabled={removing.includes(entry.id)} onclick={() => void remove(entry.id)}>Remove</button>
              <button type="button" class="btn small quiet" onclick={() => (pendingRemove = null)}>Cancel</button>
            {:else}
              {#if sessionId}
                <button
                  type="button"
                  class="btn small"
                  disabled={addition.adding}
                  onclick={() => void addToSession(entry.id, entry.name)}
                >
                  <Icon name="plus" /><span>{addition.adding ? "Adding…" : "Add to session"}</span>
                </button>
              {/if}
              {#if !edit}
                <button type="button" class="text-btn" onclick={() => startEditing(entry)}>Edit</button>
              {/if}
              <button type="button" class="text-btn" onclick={() => (pendingRemove = entry.id)}>Remove…</button>
            {/if}
          </div>
          {#if sessionId}{@render outcome(sessionId, entry.id, addition)}{/if}
          {#if edit}
            <form
              class="entry-edit"
              aria-label={`Edit ${entry.name}`}
              onsubmit={(event) => {
                event.preventDefault();
                void saveEdit(entry.id);
              }}
            >
              <label><span>Name</span><input class="input" aria-label="Entry name" bind:value={() => edit.name, (name: string) => changeEdit(entry.id, { name })} /></label>
              <label><span>Description</span><textarea class="input" aria-label="Entry description" rows="3" bind:value={() => edit.description, (description: string) => changeEdit(entry.id, { description })}></textarea></label>
              <TagsField
                label="Entry tags"
                tags={tagsAfter(tagsOf(entry.id, edit), edit)}
                typed={edit.newTag}
                onTyped={(newTag) => typeTag(entry.id, edit, newTag)}
                onAdd={(tag) => setTag(entry.id, edit, tag, true)}
                onRemove={(tag) => setTag(entry.id, edit, tag, false)}
              />
              <p class="note">Surfaces already started from this entry are not changed.</p>
              {#if edit.error}<p class="notice error" role="alert"><span>{edit.error}</span></p>{/if}
              <div class="edit-actions">
                <button type="submit" class="btn small primary" disabled={edit.saving || !edit.name.trim() || !edit.description.trim()}>{edit.saving ? "Saving…" : "Save"}</button>
                <button type="button" class="btn small quiet" onclick={() => store.drafts.entries.close(entry.id)}>Cancel</button>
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

  /* The form takes a row of its own under the entry. Its width is the
     row's, so that it wraps there, and its fields keep to the measure: a
     form no wider than the measure fits beside the entry's text on a wide
     page and squeezes it to a few letters a line. */
  .entry-edit {
    flex: none;
    width: 100%;
    display: grid;
    gap: var(--space-3);
  }

  .entry-edit > * {
    max-width: var(--measure);
  }

  .entry-edit > label {
    display: grid;
    gap: var(--space-1);
    color: var(--ink-soft);
    font-size: var(--font-label-md);
  }

  /* What came of adding the entry takes a row of its own under it. */
  .addition {
    flex: none;
    width: 100%;
  }

  .edit-actions {
    display: flex;
    gap: var(--space-2);
  }

  .removed-edit {
    display: grid;
    gap: var(--space-2);
    max-width: var(--measure);
    padding-bottom: var(--space-4);
  }

  .removed-edit dl {
    display: grid;
    grid-template-columns: auto 1fr;
    gap: var(--space-1) var(--space-3);
    font-size: var(--font-body-sm);
  }

  .removed-edit dt {
    color: var(--ink-mute);
  }

  .removed-edit dd {
    color: var(--ink-soft);
    overflow-wrap: anywhere;
    white-space: pre-wrap;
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
