<!--
  A session's surfaces, beside its conversation. A surface is a page of
  modules that the person and the agent both write: the agent through its
  tools, the person here. Each module carries the notes left on it, so either
  can point at a place instead of describing it. The pane refreshes when the
  gateway says a surface changed; nothing is drawn from the events themselves.

  A surface belongs to its session. The library is how one reaches another
  session: save it here, add it there. The open surface has an address, so
  the pane opens the one the URL names and reports the one the person opens.
-->
<script lang="ts">
  import { onDestroy, untrack } from "svelte";
  import DOMPurify from "dompurify";
  import Icon from "./Icon.svelte";
  import { marked, Marked } from "marked";
  import type { SurfacesStore } from "../stores/surfaces";
  import type { SurfaceModuleView } from "../protocol/SurfaceModuleView";
  import type { ModuleDelivery } from "../protocol/ModuleDelivery";

  // What delivered a module, for its attribution line: the schedule and run,
  // the workflow run, or the turn — by the ids the run lists show.
  function deliveredBy(delivery: ModuleDelivery): string {
    const short = (id: string) => id.slice(0, 8);
    switch (delivery.by) {
      case "schedule_run":
        return `Written by schedule ${short(delivery.schedule_id)}, run ${short(delivery.run_id)}`;
      case "workflow_run":
        return `Written by workflow run ${short(delivery.run_id)}`;
      case "turn":
        return `Written in turn ${short(delivery.turn_id)}`;
    }
  }

  interface Props {
    store: SurfacesStore;
    sessionId: string;
    // The surface the URL names; opened once the session's list is loaded.
    routedSurfaceId?: string | null;
    // The user opened a surface (or closed one, with null): keep the URL in step.
    onOpenSurface?: (surfaceId: string | null) => void;
    onOpenLibrary?: () => void;
    onClose?: () => void;
  }

  let { store, sessionId, routedSurfaceId = null, onOpenSurface, onOpenLibrary, onClose }: Props = $props();

  // The form that makes a surface shows when asked for, and whenever the
  // session has none: making the first is then the only thing to do here.
  let creating = $state(false);
  let createError = $state<string | null>(null);
  // Counts the views a creation can be asked from: another session, or the
  // pane gone, and a creation asked for before then opens nothing.
  let sessionRevision = 0;
  let adding = $state(false);
  // A list that was read and is empty, as distinct from one not read yet or
  // one whose read failed: only the first means the session has no surfaces.
  const noSurfaces = $derived(store.surfaces.length === 0 && store.listRead === "read");
  // A failed refresh can leave earlier rows or a confirmed creation on show.
  const listFailed = $derived(store.listRead === "failed");

  let newTitle = $state("");
  let renamingSurfaceId = $state<string | null>(null);
  let renamedTitle = $state("");
  let ticking = $state(false);
  // The library entry a new surface is seeded from, "" for a blank surface.
  // The picker reads the catalogue; it never mutates it.
  let newEntryId = $state("");
  // The module currently being edited by the user, if any, and the revision
  // the editor opened at: a save names it, so a change made meanwhile is
  // never written over unseen.
  let editingModuleId = $state<string | null>(null);
  let editingSource = $state("");
  let editingRevision = $state<number | null>(null);
  // The module as it now stands, when a save was refused because it changed
  // while the editor was open. Shown beside the edit; replacing it is a
  // deliberate second act.
  let staleModule = $state<SurfaceModuleView | null>(null);
  // A module mutation the gateway refused outright (the module is gone, the
  // surface is not this session's): shown, and the surface refetched so the
  // view matches what the gateway holds.
  let moduleError = $state<string | null>(null);

  async function refetchAfterFailure(error: unknown, surfaceId: string): Promise<void> {
    stopEditing();
    annotatingModuleId = null;
    await reportAndRefreshFailure(error, surfaceId);
  }

  async function reportAndRefreshFailure(error: unknown, surfaceId: string): Promise<void> {
    if (store.activeSurface?.id !== surfaceId) return;
    moduleError = error instanceof Error ? error.message : "The change was not applied.";
    await store.openSurface(surfaceId);
  }
  // The module whose note the user is currently composing, if any.
  let annotatingModuleId = $state<string | null>(null);
  let annotationBody = $state("");
  // The note being reworded in place, if any.
  let editingAnnotationId = $state<string | null>(null);
  let editingAnnotationBody = $state("");
  // The save-to-library form for the open surface, when it is showing.
  let savingToLibrary = $state(false);
  let saveName = $state("");
  let saveDescription = $state("");
  let saveTags = $state("");
  let saveNotice = $state<string | null>(null);

  $effect(() => {
    // A picker selection belongs to one session's view: switching sessions
    // must not carry a selection into the next create.
    sessionRevision++;
    newTitle = "";
    creating = false;
    createError = null;
    newEntryId = "";
    renamingSurfaceId = null;
    savingToLibrary = false;
    saveNotice = null;
    adding = false;
    void store.loadSurfaces(sessionId);
  });

  // The person left the pane, for the library or Settings or by closing it.
  // A creation still on its way finishes and is listed when they come back;
  // it does not take them out of where they went.
  onDestroy(() => {
    sessionRevision++;
  });

  // The URL names a surface: open it, unless it is already the open one. A
  // surface the session does not have is left unopened — the list shows
  // what there is, and the address is corrected when the user opens one.
  $effect(() => {
    const wanted = routedSurfaceId;
    if (!wanted || untrack(() => store.selectedSurfaceId) === wanted) return;
    if (!store.surfaces.some((surface) => surface.id === wanted)) return;
    void store.openSurface(wanted);
  });

  function open(surfaceId: string): void {
    void store.openSurface(surfaceId);
    onOpenSurface?.(surfaceId);
  }

  function moduleLabel(module: SurfaceModuleView, index: number): string {
    const heading = module.source.match(/^#{1,6}[ \t]+(.+?)(?:[ \t]+#+)?[ \t]*$/m)?.[1];
    return heading ? `${index + 1}. ${heading}` : `Module ${index + 1}`;
  }

  function renderDocument(source: string): string {
    // Same discipline as conversation markdown: parse, then sanitise —
    // module source is shared work product and may quote anything.
    const raw = marked.parse(source) as string;
    return DOMPurify.sanitize(raw);
  }

  async function renameSurface(): Promise<void> {
    const surface = store.activeSurface;
    if (!surface || surface.id !== renamingSurfaceId || !renamedTitle.trim()) return;
    moduleError = null;
    try {
      await store.renameSurface(surface.id, renamedTitle.trim());
      renamingSurfaceId = null;
    } catch (error) { await reportAndRefreshFailure(error, surface.id); }
  }

  async function resolveNote(annotationId: string): Promise<void> {
    const surface = store.activeSurface;
    if (!surface) return;
    moduleError = null;
    try { await store.resolveAnnotation(surface.id, annotationId); }
    catch (error) { await reportAndRefreshFailure(error, surface.id); }
  }

  // Block tokens keep code examples separate from lists. Each descent maps
  // the lexer's de-indented item text back to the saved source characters.
  function taskOffsets(source: string): number[] {
    const offsets: number[] = [];
    function mappedLines(raw: string, body: string, start: number, positions: number[]): number[] | null {
      const rawLines = raw.split("\n");
      const bodyLines = body.split("\n");
      const mapped: number[] = [];
      let rawOffset = start;
      for (let i = 0; i < bodyLines.length; i++) {
        const rawLine = rawLines[i];
        const line = bodyLines[i];
        const at = rawLine?.indexOf(line) ?? -1;
        if (at < 0) return null;
        for (let j = 0; j < line.length; j++) mapped.push(positions[rawOffset + at + j]);
        if (i < bodyLines.length - 1) mapped.push(positions[rawOffset + rawLine.length]);
        rawOffset += rawLine.length + 1;
      }
      return mapped;
    }
    function visit(tokens: ReturnType<typeof marked.lexer> | import("marked").Token[], text: string, positions: number[]): void {
      let cursor = 0;
      for (const token of tokens) {
        const start = text.indexOf(token.raw, cursor);
        if (start < 0) continue;
        cursor = start + token.raw.length;
        if (token.type === "blockquote") {
          const mapped = mappedLines(token.raw, token.text, start, positions);
          if (mapped && token.tokens) visit(token.tokens, token.text, mapped);
        }
        if (token.type !== "list") continue;
        let itemCursor = start;
        for (const item of token.items) {
          const itemStart = text.indexOf(item.raw, itemCursor);
          if (itemStart < 0) continue;
          itemCursor = itemStart + item.raw.length;
          const marker = /^[ \t]*(?:[-+*]|\d+[.)]) +\[([ xX])\]/.exec(item.raw);
          if (item.task && marker) offsets.push(positions[itemStart + marker[0].lastIndexOf("[") + 1]);
          const mapped = mappedLines(item.raw, item.text, itemStart, positions);
          if (mapped) visit(item.tokens, item.text, mapped);
        }
      }
    }
    const normalised = source.replace(/\r\n?/g, "\n");
    const positions: number[] = [];
    for (let i = 0; i < source.length; i++) {
      positions.push(i);
      if (source[i] === "\r" && source[i + 1] === "\n") i++;
    }
    visit(marked.lexer(normalised), normalised, positions);
    return offsets;
  }

  function renderChecklist(source: string): string {
    const offsets = taskOffsets(source);
    let index = 0;
    const raw = new Marked({ renderer: {
      checkbox({ checked }) {
        const offset = offsets[index++];
        const label = (offset === undefined ? "Task" : source.slice(offset + 2).split(/\r?\n/, 1)[0].trim())
          .replaceAll("&", "&amp;").replaceAll('"', "&quot;").replaceAll("<", "&lt;");
        return `<input type="checkbox" aria-label="${label}" ${checked ? "checked" : ""} ${offset === undefined ? "disabled" : `data-task-offset="${offset}"`} />`;
      },
    } }).parse(source) as string;
    return DOMPurify.sanitize(raw);
  }

  async function toggleChecklist(event: Event, module: SurfaceModuleView): Promise<void> {
    const target = event.target;
    if (!(target instanceof HTMLInputElement) || target.type !== "checkbox") return;
    const offset = Number(target.dataset.taskOffset);
    target.checked = module.source[offset]?.toLowerCase() === "x";
    if (target.dataset.taskOffset === undefined || !taskOffsets(module.source).includes(offset) || ticking || editingModuleId !== null) return;
    const surface = store.activeSurface;
    if (!surface) return;
    const source = module.source.slice(0, offset) + (target.checked ? " " : "x") + module.source.slice(offset + 1);
    ticking = true;
    editingModuleId = module.id;
    editingSource = source;
    editingRevision = module.revision;
    try { await saveEdit(); } finally { ticking = false; }
  }

  async function createSurface(): Promise<void> {
    const title = newTitle.trim();
    if (!title || creating) return;
    const revision = sessionRevision;
    const previousRoute = routedSurfaceId;
    const previousSurface = store.selectedSurfaceId;
    creating = true;
    adding = true;
    createError = null;
    let created;
    try {
      created = await store.createSurface(sessionId, title, newEntryId || undefined);
    } catch (err) {
      if (revision === sessionRevision) {
        createError = err instanceof Error ? err.message : "Could not create the surface.";
      }
      return;
    } finally {
      if (revision === sessionRevision) creating = false;
    }
    if (!created || revision !== sessionRevision) return;
    newTitle = "";
    newEntryId = "";
    adding = false;
    if (previousRoute !== routedSurfaceId || previousSurface !== store.selectedSurfaceId) return;
    void store.openSurface(created);
    onOpenSurface?.(created.id);
  }

  function startSaving(): void {
    const surface = store.activeSurface;
    if (!surface) return;
    savingToLibrary = true;
    saveName = surface.title;
    saveDescription = "";
    saveTags = "";
    saveNotice = null;
  }

  async function saveToLibrary(): Promise<void> {
    const surface = store.activeSurface;
    const name = saveName.trim();
    const description = saveDescription.trim();
    if (!surface || !name || !description) return;
    const tags = saveTags.split(",").map((tag) => tag.trim()).filter(Boolean);
    const duplicate = store.library.some((entry) => entry.name === name);
    await store.saveToLibrary(surface.id, name, description, tags);
    savingToLibrary = false;
    saveNotice = duplicate
      ? `Saved to the library as a second entry named “${name}”. The earlier one is unchanged.`
      : `Saved to the library as “${name}”.`;
  }

  function startEditing(module: SurfaceModuleView): void {
    editingModuleId = module.id;
    editingSource = module.source;
    editingRevision = module.revision;
    staleModule = null;
  }

  function stopEditing(): void {
    editingModuleId = null;
    editingRevision = null;
    staleModule = null;
  }

  async function saveEdit(): Promise<void> {
    const surface = store.activeSurface;
    if (!surface || editingModuleId === null) return;
    moduleError = null;
    let newer: SurfaceModuleView | null;
    try {
      newer = await store.writeModule(surface.id, editingModuleId, editingSource, editingRevision);
    } catch (error) {
      stopEditing();
      await reportAndRefreshFailure(error, surface.id);
      return;
    }
    if (newer) {
      staleModule = newer;
      return;
    }
    stopEditing();
  }

  // The module the draft was for is gone (the other party removed it): the
  // draft becomes a new module, or is discarded — never lost in state.
  async function appendDraft(): Promise<void> {
    const surface = store.activeSurface;
    if (!surface) return;
    moduleError = null;
    try {
      await store.writeModule(surface.id, null, editingSource, null);
    } catch (error) {
      await refetchAfterFailure(error, surface.id);
      return;
    }
    stopEditing();
  }

  // The user has seen the newer version and still wants their edit: save
  // again naming the revision they have now seen.
  function replaceAnyway(): void {
    if (!staleModule) return;
    editingRevision = staleModule.revision;
    staleModule = null;
    void saveEdit();
  }

  async function appendModule(): Promise<void> {
    const surface = store.activeSurface;
    if (!surface) return;
    moduleError = null;
    try {
      await store.writeModule(surface.id, null, "", null);
    } catch (error) {
      await refetchAfterFailure(error, surface.id);
    }
  }

  async function removeModule(moduleId: string): Promise<void> {
    const surface = store.activeSurface;
    if (!surface) return;
    if (editingModuleId === moduleId) stopEditing();
    moduleError = null;
    try {
      await store.deleteModule(surface.id, moduleId);
    } catch (error) {
      await refetchAfterFailure(error, surface.id);
    }
  }

  async function moveModule(moduleId: string, position: number): Promise<void> {
    const surface = store.activeSurface;
    if (!surface) return;
    moduleError = null;
    try {
      await store.moveModule(surface.id, moduleId, position);
    } catch (error) {
      await refetchAfterFailure(error, surface.id);
    }
  }

  function startAnnotating(moduleId: string): void {
    annotatingModuleId = moduleId;
    annotationBody = "";
  }

  function startEditingAnnotation(annotationId: string, body: string): void {
    editingAnnotationId = annotationId;
    editingAnnotationBody = body;
  }

  async function saveAnnotationEdit(tags: string[]): Promise<void> {
    const surface = store.activeSurface;
    const body = editingAnnotationBody.trim();
    if (!surface || editingAnnotationId === null || !body) return;
    const annotationId = editingAnnotationId;
    editingAnnotationId = null;
    await store.updateAnnotation(surface.id, annotationId, body, tags);
  }

  async function saveAnnotation(): Promise<void> {
    const surface = store.activeSurface;
    const body = annotationBody.trim();
    if (!surface || annotatingModuleId === null || !body) return;
    const moduleId = annotatingModuleId;
    annotatingModuleId = null;
    annotationBody = "";
    await store.annotate(surface.id, moduleId, body);
  }
</script>

<div class="pane">
  <header class="pane-head">
    <h2>Surfaces</h2>
    {#if onOpenLibrary}
      <button type="button" class="btn small quiet" onclick={onOpenLibrary}><Icon name="library" /><span>Library</span></button>
    {/if}
    {#if onClose}
      <button type="button" class="icon-btn" aria-label="Hide surfaces" onclick={onClose}><Icon name="close" /></button>
    {/if}
  </header>

  <nav class="surface-list" aria-label="This session's surfaces">
    <ul>
      {#each store.surfaces as surface (surface.id)}
        <li>
          <button
            type="button"
            class="surface-tab reactive"
            aria-current={store.selectedSurfaceId === surface.id ? "page" : undefined}
            onclick={() => open(surface.id)}
          >{surface.title}</button>
        </li>
      {/each}
      {#if store.surfaces.length > 0 || listFailed}
        <li>
          <button type="button" class="surface-tab add" aria-expanded={adding} disabled={creating} onclick={() => (adding = !adding)}><Icon name="plus" size={0.75} /><span>New</span></button>
        </li>
      {/if}
    </ul>
  </nav>

  {#if listFailed}
    <div class="list-state">
      <p class="notice error" role="alert">
        <span>Could not load this session's surfaces.</span>
        <button type="button" class="text-btn" onclick={() => void store.loadSurfaces(sessionId)}>Try again</button>
      </p>
    </div>
  {:else if store.surfaces.length === 0 && store.listRead === "pending"}
    <div class="list-state">
      <p class="create-lead" role="status">Loading surfaces…</p>
    </div>
  {/if}

  {#if store.selectedSurfaceId && store.activeRead === "failed"}
    {@const selected = store.selectedSurfaceId}
    <div class="list-state">
      <p class="notice error" role="alert">
        <span>{store.activeSurface ? "Could not refresh this surface. Showing the last version." : "Could not load this surface."}</span>
        <button type="button" class="text-btn" onclick={() => void store.openSurface(selected)}>Try again</button>
      </p>
    </div>
  {/if}

  {#if adding || noSurfaces}
    <form
      class="create"
      aria-label="New surface"
      onsubmit={(event) => {
        event.preventDefault();
        void createSurface();
      }}
    >
      {#if noSurfaces}
        <p class="create-lead">This session has no surfaces yet. A surface is a page you and the agent both write: a plan, a checklist, a draft.</p>
      {/if}
      <label class="stack">
        <span>New surface title</span>
        <input class="input" disabled={creating} bind:value={newTitle} autocomplete="off" />
      </label>
      {#if store.library.length > 0}
        <label class="stack">
          <span>Start from</span>
          <select class="input" aria-label="From the library" disabled={creating} bind:value={newEntryId}>
            <option value="">A blank surface</option>
            {#each store.library as entry (entry.id)}
              <option value={entry.id} title={entry.description}>{entry.name}</option>
            {/each}
          </select>
        </label>
      {/if}
      {#if store.libraryRead === "failed"}
        <p class="hint" role="alert">
          {store.library.length ? "Could not refresh the library. Showing the last list." : "Could not load the library, so this surface will start blank."}
          <button type="button" class="text-btn" onclick={() => void store.refreshLibrary()}>Try again</button>
        </p>
      {/if}
      {#if createError}<p class="notice error" role="alert">{createError}</p>{/if}
      <div class="row">
        <button type="submit" class="btn small primary" disabled={creating || !newTitle.trim()}>{creating ? "Creating…" : "Create"}</button>
        {#if !noSurfaces}
          <button type="button" class="btn small quiet" disabled={creating} onclick={() => (adding = false)}>Cancel</button>
        {/if}
      </div>
    </form>
  {/if}

  <section class="surface" aria-label="Surface">
    {#if store.activeSurface}
      <div class="surface-head">
        {#if renamingSurfaceId === store.activeSurface.id}
          <form class="rename" onsubmit={(event) => { event.preventDefault(); void renameSurface(); }}>
            <input class="input" aria-label="Surface title" bind:value={renamedTitle} />
            <button type="submit" class="btn small primary" disabled={!renamedTitle.trim()}>Save title</button>
            <button type="button" class="btn small quiet" onclick={() => (renamingSurfaceId = null)}>Cancel</button>
          </form>
        {:else}
          <h3>{store.activeSurface.title}</h3>
          <button type="button" class="btn small quiet" aria-label="Rename surface" onclick={() => { renamedTitle = store.activeSurface!.title; renamingSurfaceId = store.activeSurface!.id; }}><Icon name="edit" /><span>Rename</span></button>
          {#if !savingToLibrary}
            <button type="button" class="btn small quiet" onclick={startSaving}>Save to library</button>
          {/if}
        {/if}
      </div>
      {#if saveNotice && !savingToLibrary}<p class="notice success" role="status">{saveNotice}</p>{/if}
      {#if store.activeSurface.shape_only}
        <p class="lineage">This copy has the saved layout only. Its modules start empty, because the saved content stays where it was saved.</p>
      {/if}
      {#if store.activeSurface.seeded_from_name}
        <p class="lineage">Started from the library entry <strong>{store.activeSurface.seeded_from_name}</strong>. Edits here do not change the entry.</p>
      {/if}
      {#if savingToLibrary}
        <form
          class="save-form"
          aria-label="Save to the library"
          onsubmit={(event) => {
            event.preventDefault();
            void saveToLibrary();
          }}
        >
          <label class="stack"><span>Name</span><input class="input" aria-label="Library name" bind:value={saveName} /></label>
          <label class="stack"><span>Description</span><textarea class="input" aria-label="Library description" rows="3" bind:value={saveDescription}></textarea></label>
          <label class="stack"><span>Tags, separated by commas</span><input class="input" aria-label="Library tags" bind:value={saveTags} /></label>
          <p class="hint">Sessions in the same topic get the content. Sessions elsewhere get the layout with empty modules. Notes stay with this session.</p>
          <div class="row">
            <button type="submit" class="btn small primary" disabled={!saveName.trim() || !saveDescription.trim()}>Save</button>
            <button type="button" class="btn small quiet" onclick={() => (savingToLibrary = false)}>Cancel</button>
          </div>
        </form>
      {/if}
      {#if moduleError}
        <p class="notice error" role="alert">{moduleError}</p>
      {/if}
      {#if store.activeSurface.modules.length > 1}
        <nav class="module-nav" aria-label="Modules">
          {#each store.activeSurface.modules as module, index (module.id)}
            <a href={`#surface-module-${module.id}`}>{moduleLabel(module, index)}</a>
          {/each}
        </nav>
      {/if}
      {#if editingModuleId !== null && !store.activeSurface.modules.some((candidate) => candidate.id === editingModuleId)}
        <article class="module orphaned-draft" aria-label="Draft of a removed module">
          <p class="notice warning">The module you were editing has been removed. Your draft is below.</p>
          <textarea class="input mono" bind:value={editingSource} rows="8"></textarea>
          <div class="module-actions shown">
            <button type="button" class="btn small" onclick={() => void appendDraft()}>Add it as a new module</button>
            <button type="button" class="btn small quiet" onclick={stopEditing}>Discard the draft</button>
          </div>
        </article>
      {/if}
      {#each store.activeSurface.modules as module, index (module.id)}
        {@const openNotes = module.annotations.filter((note) => !note.resolved_at)}
        <article class="module" id={`surface-module-${module.id}`} data-kind={module.kind}>
          {#if module.delivery}
            <p class="module-delivery">
              {deliveredBy(module.delivery)},
              <time datetime={module.delivery.delivered_at}>{new Date(module.delivery.delivered_at).toLocaleString()}</time>
            </p>
          {/if}
          {#if editingModuleId === module.id}
            {#if staleModule}
              <div class="stale-notice" role="alert">
                <p class="notice warning">This module changed while you were editing it. It now reads:</p>
                <!-- eslint-disable-next-line svelte/no-at-html-tags — sanitised above -->
                <div class="module-content prose-tables">{@html renderDocument(staleModule.source)}</div>
                <div class="module-actions shown">
                  <button type="button" class="btn small" onclick={replaceAnyway}>Replace it with my edit</button>
                  <button type="button" class="btn small quiet" onclick={stopEditing}>Keep the current version</button>
                </div>
              </div>
            {/if}
            <textarea class="input mono" aria-label="Module source, in Markdown" bind:value={editingSource} rows="10"></textarea>
            <div class="module-actions shown">
              {#if !staleModule}
                <button type="button" class="btn small primary" onclick={() => void saveEdit()}>Save</button>
              {/if}
              <button type="button" class="btn small quiet" onclick={stopEditing}>Cancel</button>
            </div>
          {:else if module.kind === "document"}
            {#if module.source.trim()}
              <!-- eslint-disable-next-line svelte/no-at-html-tags — sanitised above -->
              <!-- svelte-ignore a11y_no_static_element_interactions, a11y_click_events_have_key_events — native checkboxes supply keyboard activation -->
              <div class="module-content prose-tables" onclick={(event) => void toggleChecklist(event, module)}>{@html renderChecklist(module.source)}</div>
            {:else}
              <p class="module-empty">This module is empty.</p>
            {/if}
            <div class="module-actions">
              <button type="button" class="btn small quiet" onclick={() => startEditing(module)}><Icon name="edit" /><span>Edit</span></button>
              <button type="button" class="btn small quiet" onclick={() => startAnnotating(module.id)}>Add note</button>
              <span class="spacer"></span>
              <button
                type="button"
                class="icon-btn up"
                aria-label="Move module up"
                title="Move up"
                disabled={index === 0}
                onclick={() => void moveModule(module.id, index - 1)}
              ><Icon name="chevron-down" /></button>
              <button
                type="button"
                class="icon-btn"
                aria-label="Move module down"
                title="Move down"
                disabled={index === store.activeSurface.modules.length - 1}
                onclick={() => void moveModule(module.id, index + 1)}
              ><Icon name="chevron-down" /></button>
              <button type="button" class="icon-btn" aria-label="Delete module" title="Delete" onclick={() => void removeModule(module.id)}><Icon name="trash" /></button>
            </div>
          {/if}

          {#if openNotes.length > 0}
            <ul class="annotations" aria-label="Notes on this module">
              {#each openNotes as annotation (annotation.id)}
                <li data-annotation-id={annotation.id}>
                  <span class="annotation-author">{annotation.author}{annotation.edited_by && annotation.edited_by !== annotation.author ? `, edited by ${annotation.edited_by}` : ""}</span>
                  {#if editingAnnotationId === annotation.id}
                    <form
                      class="annotation-form"
                      aria-label="Edit note"
                      onsubmit={(event) => {
                        event.preventDefault();
                        void saveAnnotationEdit(annotation.tags);
                      }}
                    >
                      <input class="input" aria-label="Note text" bind:value={editingAnnotationBody} />
                      <button type="submit" class="btn small primary">Save</button>
                      <button type="button" class="btn small quiet" onclick={() => (editingAnnotationId = null)}>Cancel</button>
                    </form>
                  {:else}
                    <!-- Notes are other parties' words: sanitised like module
                         source, and rendered as what someone said, never as
                         anything the surface acts on. -->
                    <span class="annotation-body"
                      >{@html renderDocument(annotation.body)}</span
                    >
                    {#each annotation.tags as tag (tag)}
                      <span class="tag annotation-tag">{tag}</span>
                    {/each}
                    <span class="annotation-actions">
                      <button
                        type="button"
                        class="text-btn annotation-edit"
                        onclick={() => startEditingAnnotation(annotation.id, annotation.body)}
                      >Edit</button>
                      <button type="button" class="text-btn" title="Mark this note as dealt with" onclick={() => void resolveNote(annotation.id)}>Resolve</button>
                      <button
                        type="button"
                        class="text-btn annotation-remove"
                        onclick={() =>
                          void store.removeAnnotation(
                            store.activeSurface!.id,
                            annotation.id,
                          )}
                      >Remove</button>
                    </span>
                  {/if}
                </li>
              {/each}
            </ul>
          {/if}

          {#if annotatingModuleId === module.id}
            <form
              class="annotation-form"
              onsubmit={(event) => {
                event.preventDefault();
                void saveAnnotation();
              }}
            >
              <!-- svelte-ignore a11y_autofocus -->
              <input
                class="input"
                aria-label="Note on this module"
                placeholder="Note on this module"
                bind:value={annotationBody}
                autofocus
              />
              <button type="submit" class="btn small primary" disabled={!annotationBody.trim()}>Save note</button>
              <button type="button" class="btn small quiet" onclick={() => (annotatingModuleId = null)}>Cancel</button>
            </form>
          {/if}
        </article>
      {/each}
      <button type="button" class="btn small quiet append" onclick={() => void appendModule()}><Icon name="plus" size={0.75} /><span>Add module</span></button>
    {:else if store.selectedSurfaceId && store.activeRead === "pending"}
      <p class="empty" role="status">Loading surface…</p>
    {:else if !store.selectedSurfaceId && store.surfaces.length > 0}
      <p class="empty">Choose a surface above to open it.</p>
    {/if}
  </section>
</div>

<style>
  .pane {
    display: flex;
    flex-direction: column;
    height: 100%;
    min-height: 0;
  }

  .pane-head {
    flex: none;
    display: flex;
    align-items: center;
    gap: var(--space-2);
    min-height: 3.5rem;
    padding: var(--space-2) var(--space-4);
    border-bottom: var(--border);
  }

  h2 {
    flex: 1;
    font-size: var(--font-body-lg);
    font-weight: 600;
  }

  .surface-list {
    flex: none;
    border-bottom: var(--border);
    overflow-x: auto;
  }

  .surface-list ul {
    display: flex;
    list-style: none;
    padding: 0 var(--space-3);
  }

  .surface-list:has(li) ul {
    min-height: 2.5rem;
  }

  .surface-tab {
    display: inline-flex;
    align-items: center;
    gap: var(--space-1);
    height: 2.5rem;
    max-width: 14rem;
    padding: 0 var(--space-3);
    color: var(--ink-mute);
    font-size: var(--font-body-sm);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    box-shadow: inset 0 -2px 0 transparent;
    transition: color 0.15s, box-shadow 0.15s;
  }

  .surface-tab:hover {
    color: var(--ink);
  }

  .surface-tab[aria-current="page"] {
    color: var(--ink);
    font-weight: 500;
    box-shadow: inset 0 -2px 0 var(--accent);
  }

  .create,
  .save-form {
    display: grid;
    gap: var(--space-3);
    padding: var(--space-4);
    border-bottom: var(--border);
  }

  .save-form {
    padding-inline: 0;
  }

  .list-state {
    padding: var(--space-4);
    border-bottom: var(--border);
  }

  .create-lead,
  .hint,
  .lineage,
  .empty,
  .module-empty {
    color: var(--ink-mute);
    font-size: var(--font-body-sm);
    max-width: var(--measure);
  }

  .stack {
    display: grid;
    gap: var(--space-1);
    color: var(--ink-soft);
    font-size: var(--font-label-md);
  }

  .row {
    display: flex;
    gap: var(--space-2);
  }

  .surface {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: var(--space-4) var(--space-4) var(--space-6);
  }

  .surface-head,
  .rename {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    flex-wrap: wrap;
  }

  .rename {
    flex: 1;
  }

  .rename input {
    flex: 1;
    min-width: 8rem;
    width: auto;
  }

  h3 {
    flex: 1;
    min-width: 0;
    font-size: var(--font-title-3);
    overflow-wrap: anywhere;
  }

  .lineage,
  .surface :global(.notice) {
    margin-top: var(--space-3);
  }

  .module-nav {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-1) var(--space-3);
    margin-top: var(--space-4);
    padding-bottom: var(--space-3);
    border-bottom: var(--border);
    font-size: var(--font-label-md);
  }

  .module-nav a {
    color: var(--ink-mute);
  }

  .module-nav a:hover {
    color: var(--accent-text);
  }

  .module {
    padding: var(--space-4) 0 var(--space-3);
    border-bottom: var(--border);
    scroll-margin-top: var(--space-4);
  }

  .module-delivery {
    margin-bottom: var(--space-2);
    color: var(--ink-mute);
    font-family: var(--font-mono);
    font-size: var(--font-label-sm);
  }

  .module-content {
    font-size: var(--font-body-md);
    line-height: 1.6;
    overflow-wrap: anywhere;
  }

  .module-content :global(:is(h1, h2, h3, h4)) {
    margin: 1.1em 0 0.4em;
    font-size: var(--font-body-lg);
  }

  .module-content :global(h1) {
    font-size: var(--font-title-3);
  }

  .module-content :global(:is(h1, h2, h3, h4):first-child) {
    margin-top: 0;
  }

  .module-content :global(:is(p, ul, ol, pre, blockquote)) {
    margin: 0.6em 0;
  }

  .module-content :global(:is(ul, ol)) {
    padding-left: 1.4em;
  }

  .module-content :global(li:has(> input[type="checkbox"])) {
    list-style: none;
    margin-left: -1.4em;
  }

  .module-content :global(input[type="checkbox"]) {
    margin-right: 0.5em;
    accent-color: var(--accent);
  }

  .module-content :global(pre) {
    padding: var(--space-3);
    border: var(--border);
    border-radius: var(--radius);
    background: var(--surface-2);
    overflow-x: auto;
    font-size: var(--font-body-sm);
  }

  .module-content :global(code) {
    font-family: var(--font-mono);
    font-size: 0.92em;
  }

  .module-content :global(blockquote) {
    padding-left: var(--space-3);
    border-left: 2px solid var(--rule-strong);
    color: var(--ink-soft);
  }

  /* A module's actions stay out of the way until the module has the pointer or the focus. */
  .module-actions {
    display: flex;
    align-items: center;
    gap: var(--space-1);
    margin-top: var(--space-2);
    opacity: 0.45;
    transition: opacity 0.15s;
  }

  .module:hover .module-actions,
  .module:focus-within .module-actions,
  .module-actions.shown {
    opacity: 1;
  }

  .spacer {
    flex: 1;
  }

  .up :global(svg) {
    rotate: 180deg;
  }

  .module textarea {
    margin-top: var(--space-2);
    min-height: 10rem;
    resize: vertical;
  }

  .stale-notice {
    margin-bottom: var(--space-3);
    padding-bottom: var(--space-3);
    border-bottom: var(--border);
  }

  .annotations {
    display: grid;
    gap: var(--space-2);
    margin-top: var(--space-3);
    padding-left: var(--space-3);
    border-left: 2px solid var(--rule-strong);
    list-style: none;
    font-size: var(--font-body-sm);
  }

  .annotations li {
    display: flex;
    align-items: baseline;
    flex-wrap: wrap;
    gap: var(--space-1) var(--space-2);
  }

  .annotation-author {
    color: var(--ink-mute);
    font-family: var(--font-mono);
    font-size: var(--font-label-sm);
  }

  .annotation-body {
    flex: 1;
    min-width: 10rem;
  }

  .annotation-body :global(p) {
    display: inline;
  }

  .annotation-actions {
    display: inline-flex;
    gap: var(--space-2);
  }

  .annotation-form {
    display: flex;
    align-items: center;
    flex: 1;
    gap: var(--space-2);
    margin-top: var(--space-2);
  }

  .annotation-form input {
    flex: 1;
    width: auto;
    min-width: 8rem;
  }

  .append {
    margin-top: var(--space-4);
  }
</style>
