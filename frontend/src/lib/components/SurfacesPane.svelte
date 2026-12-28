<!--
  A session's surfaces, beside its conversation. A surface is a page of
  modules that the person and the agent both write: the agent through its
  tools, the person here. Each module carries the notes left on it, so either
  can point at a place instead of describing it. The pane refreshes when the
  gateway says a surface changed; nothing is drawn from the events themselves.

  A surface belongs to its session. The library is how one reaches another
  session: save it here, add it there. The open surface has an address, so
  the pane opens the one the URL names and reports the one the person opens.

  What the person is writing is not the pane's to hold. Each form and draft
  is kept in the store's drafts by what it was written for, so it is shown
  only there, is found again on coming back, and goes only when the person
  saves it or drops it. A save that fails says so beside what was typed.

  A module or a note is removed at a press, with nothing asked. What it said
  stands where it was with a way to put it back, until the person takes it or
  dismisses it.

  A save's answer is for the draft that sent it. Whatever was typed into
  that draft while the save was out stays in it, and a draft begun in its
  place meanwhile, after a Cancel, is left exactly as it is.
-->
<script lang="ts">
  import { onDestroy, tick, untrack } from "svelte";
  import DOMPurify from "dompurify";
  import Icon from "./Icon.svelte";
  import TagsField from "./TagsField.svelte";
  import { marked, Marked } from "marked";
  import { ApiError } from "../api/error";
  import type { SurfacesStore } from "../stores/surfaces";
  import { NOTHING_WRITTEN, NO_NEW_SURFACE, writing } from "../stores/surface-drafts";
  import type { Removed } from "../stores/surface-drafts";
  import { withTag } from "../tag-lists";
  import type { SurfaceAnnotationView } from "../protocol/SurfaceAnnotationView";
  import type { SurfaceModuleView } from "../protocol/SurfaceModuleView";
  import type { SurfaceResponse } from "../protocol/SurfaceResponse";
  import type { WriteSurfaceModuleResponse } from "../protocol/WriteSurfaceModuleResponse";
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

  // The session by its id alone. The id can reach this pane out of a record
  // that is replaced at every message, and whatever reads it there runs
  // again each time. Read through here, it runs again for another session
  // and for nothing else.
  const session = $derived(sessionId);

  // What is being written is read from the store each time and never held
  // here: a save can settle after the pane has closed, and what it leaves
  // is still the person's.
  //
  // The form that makes a surface, which is this session's own. It shows
  // when asked for, and whenever the session has no surface: making the
  // first is then the only thing to do here.
  const form = $derived(store.drafts.newSurface(session));
  // The library entry the new surface is to start from is not among those
  // listed. Where the library has been read since, the entry has left it,
  // and nothing can be started from it. Where the library could not be
  // read, it may well be there still.
  const entryUnlisted = $derived(form.entryId !== "" && !store.library.some((entry) => entry.id === form.entryId));
  const entryGone = $derived(entryUnlisted && store.libraryRead === "read");
  // What is being written on the surface on show.
  const written = $derived(store.activeSurface ? store.drafts.onSurface(store.activeSurface.id) : NOTHING_WRITTEN);

  // A list that was read and is empty, as distinct from one not read yet or
  // one whose read failed: only the first means the session has no surfaces.
  const noSurfaces = $derived(store.surfaces.length === 0 && store.listRead === "read");
  // A failed refresh can leave earlier rows or a confirmed creation on show.
  const listFailed = $derived(store.listRead === "failed");

  // What was being written for something the surface no longer has: a module
  // the other party removed, a note since resolved. It is shown apart, for
  // the person to place or drop, and never left out of sight.
  const orphans = $derived.by(() => {
    const surface = store.activeSurface;
    const modules = new Set(surface?.modules.map((module) => module.id));
    const openNotes = new Set(
      surface?.modules.flatMap((module) =>
        module.annotations.filter((note) => !note.resolved_at).map((note) => note.id),
      ),
    );
    return {
      edits: Object.entries(written.edits).filter(([moduleId]) => !modules.has(moduleId)),
      notes: Object.entries(written.notes).filter(([moduleId]) => !modules.has(moduleId)),
      rewordings: Object.entries(written.rewordings).filter(([noteId]) => !openNotes.has(noteId)),
    };
  });

  // When a live update removes the part under the cursor, continue in
  // its draft at the same selection. Leave focus elsewhere alone.
  $effect.pre(() => {
    for (const [id] of orphans.edits) {
      const editor = document.activeElement;
      if (!(editor instanceof HTMLTextAreaElement) || editor.id !== `editing-${id}`) continue;
      const { selectionStart, selectionEnd, selectionDirection } = editor;
      void tick().then(() => {
        if (left || document.activeElement !== document.body) return;
        const draft = document.getElementById(`removed-${id}`);
        if (draft instanceof HTMLTextAreaElement) {
          draft.focus();
          draft.setSelectionRange(selectionStart, selectionEnd, selectionDirection);
        }
      });
    }
  });

  $effect(() => {
    const shown = session;
    const from = store;
    // Only another session, or another store, reads the list again from
    // here: the store reads it again itself when something changes.
    untrack(() => void from.loadSurfaces(shown));
  });

  // The person left the pane, for the library or Settings or by closing it.
  // A creation still on its way finishes and is listed when they come back;
  // it does not take them out of where they went.
  let left = false;
  onDestroy(() => {
    left = true;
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

  function moduleHeading(module: SurfaceModuleView): string | undefined {
    return module.source.match(/^#{1,6}[ \t]+(.+?)(?:[ \t]+#+)?[ \t]*$/m)?.[1];
  }

  function moduleLabel(module: SurfaceModuleView, index: number): string {
    const heading = moduleHeading(module);
    return heading ? `${index + 1}. ${heading}` : `Module ${index + 1}`;
  }

  function renderDocument(source: string): string {
    // Same discipline as conversation markdown: parse, then sanitise —
    // module source is shared work product and may quote anything.
    const raw = marked.parse(source) as string;
    return DOMPurify.sanitize(raw);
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

  // Why something was refused, in the gateway's words. A request that got
  // no answer fails in the browser's ("Failed to fetch"), which say nothing
  // of what the person was doing: `otherwise` says that.
  function said(error: unknown, otherwise: string): string {
    return error instanceof ApiError ? error.message : otherwise;
  }

  // A change the gateway refused can mean the surface is not as it is shown
  // here (the module is gone, the surface is not this session's), so it is
  // read again. What was typed stays where it is.
  async function readAgain(surfaceId: string): Promise<void> {
    if (store.activeSurface?.id === surfaceId) await store.openSurface(surfaceId);
  }

  function sayOfSurface(surfaceId: string, error: string | null): void {
    store.drafts.say(surfaceId, { error });
  }

  // Something done to a surface that leaves nothing typed behind: a move, a
  // removal, a note resolved. A refusal is said at the head of the surface.
  // Gives back whether it was done.
  async function act(surfaceId: string, change: () => Promise<unknown>, otherwise: string): Promise<boolean> {
    sayOfSurface(surfaceId, null);
    try {
      await change();
      return true;
    } catch (error) {
      sayOfSurface(surfaceId, said(error, otherwise));
      await readAgain(surfaceId);
      return false;
    }
  }

  // --- Removing, and putting back ---

  // What was removed and can be put back here. A module that is on the
  // surface again needs no offer, and a note has nowhere to go back to while
  // its module is gone.
  const offers = $derived.by(() => {
    const modules = store.activeSurface?.modules ?? [];
    const ids = new Set(modules.map((module) => module.id));
    const notes = new Set(modules.flatMap((module) => module.annotations.map((note) => note.id)));
    const atModule: Record<string, Removed[]> = {};
    const atEnd: Removed[] = [];
    const onModule: Record<string, Removed[]> = {};
    for (const offer of written.removed) {
      if (offer.noteOn !== null) {
        if (ids.has(offer.noteOn) && !notes.has(offer.id)) (onModule[offer.noteOn] ??= []).push(offer);
        continue;
      }
      if (ids.has(offer.id)) continue;
      const next = offer.before.find((id) => ids.has(id));
      if (next === undefined) atEnd.push(offer);
      else (atModule[next] ??= []).push(offer);
    }
    return { atModule, atEnd, onModule };
  });

  // The removals still out, so that a second press of the same button asks
  // for nothing.
  const removing = new Set<string>();

  async function remove(surfaceId: string, change: () => Promise<unknown>, otherwise: string, offer: Pick<Removed, "id" | "noteOn" | "said" | "before">): Promise<void> {
    if (removing.has(offer.id)) return;
    removing.add(offer.id);
    try {
      if (!(await act(surfaceId, change, otherwise))) return;
    } finally {
      removing.delete(offer.id);
    }
    store.drafts.offerBack(surfaceId, { ...offer, undoing: false, error: null });
    await takeKeyboard(undoId(offer.id));
  }

  function removeModule(surface: SurfaceResponse, module: SurfaceModuleView): Promise<void> {
    const heading = moduleHeading(module);
    const notes = module.annotations.length;
    const what = heading ? `“${heading}” was deleted` : "The module was deleted";
    return remove(surface.id, () => store.deleteModule(surface.id, module.id), "Could not delete this module.", {
      id: module.id,
      noteOn: null,
      said: notes === 0 ? `${what}.` : `${what}, with ${notes === 1 ? "its note" : `its ${notes} notes`}.`,
      before: surface.modules.slice(surface.modules.indexOf(module) + 1).map((later) => later.id),
    });
  }

  function removeNote(surfaceId: string, moduleId: string, note: SurfaceAnnotationView): Promise<void> {
    return remove(surfaceId, () => store.removeAnnotation(surfaceId, note.id), "Could not remove this note.", {
      id: note.id,
      noteOn: moduleId,
      said: "The note was removed.",
      before: [],
    });
  }

  async function putBack(surfaceId: string, offer: Removed): Promise<void> {
    if (offer.undoing) return;
    store.drafts.changeOffer(surfaceId, offer.id, { undoing: true, error: null });
    try {
      if (offer.noteOn === null) await store.restoreModule(surfaceId, offer.id);
      else await store.restoreAnnotation(surfaceId, offer.id);
    } catch (error) {
      store.drafts.changeOffer(surfaceId, offer.id, { undoing: false, error: said(error, "Could not put it back.") });
      await readAgain(surfaceId);
      return;
    }
    store.drafts.changeOffer(surfaceId, offer.id, null);
    await takeKeyboard(offer.noteOn === null ? `surface-module-${offer.id}` : `surface-note-kept-${offer.id}`);
  }

  function undoId(id: string): string {
    return `surface-undo-${id}`;
  }

  // The button just pressed has gone from the page, and the keyboard with
  // it. It goes to what took the button's place, unless the person has put
  // it somewhere else by now.
  async function takeKeyboard(id: string): Promise<void> {
    await tick();
    if (document.activeElement && document.activeElement !== document.body) return;
    document.getElementById(id)?.focus({ preventScroll: true });
  }

  // --- A new surface ---

  async function createSurface(): Promise<void> {
    const asked = session;
    const { title: typed, entryId, creating } = store.drafts.newSurface(asked);
    const title = typed.trim();
    if (!title || creating || entryGone) return;
    const previousRoute = routedSurfaceId;
    const previousSurface = store.selectedSurfaceId;
    store.drafts.writeNewSurface(asked, { open: true, creating: true, error: null });
    let created: SurfaceResponse;
    try {
      created = await store.createSurface(asked, title, entryId || undefined);
    } catch (error) {
      store.drafts.writeNewSurface(asked, { creating: false, error: said(error, "Could not create the surface.") });
      return;
    }
    // The surface is made, so the form that asked for it is done with,
    // wherever the person is by now: left filled in, it would make a second.
    store.drafts.writeNewSurface(asked, NO_NEW_SURFACE);
    // It is opened only for someone still where they asked for it.
    if (left || session !== asked) return;
    if (previousRoute !== routedSurfaceId || previousSurface !== store.selectedSurfaceId) return;
    void store.openSurface(created);
    onOpenSurface?.(created.id);
  }

  // --- The surface's name ---

  async function renameSurface(surfaceId: string): Promise<void> {
    const sent = store.drafts.onSurface(surfaceId).title;
    const title = sent?.text.trim();
    if (!sent || !title || sent.saving) return;
    const answer = store.drafts.titles.send(surfaceId);
    try {
      await store.renameSurface(surfaceId, title);
    } catch (error) {
      answer(() => ({ error: said(error, "Could not save the title.") }));
      await readAgain(surfaceId);
      return;
    }
    // Saved. Anything typed while the save was out is not in it, and stays.
    answer((held) => (held.text === sent.text ? null : {}));
  }

  // --- Saving the surface to the library ---

  function startSaving(surface: SurfaceResponse): void {
    store.drafts.librarySaves.open(surface.id, {
      name: surface.title,
      description: "",
      tags: [],
      newTag: "",
      saving: false,
      error: null,
    });
    store.drafts.say(surface.id, { librarySaved: null });
  }

  async function saveToLibrary(surfaceId: string): Promise<void> {
    const sent = store.drafts.onSurface(surfaceId).librarySave;
    if (!sent || sent.saving) return;
    const name = sent.name.trim();
    const description = sent.description.trim();
    if (!name || !description) return;
    // A tag typed and not yet added is one the person means the entry to have.
    const tags = withTag(sent.tags, sent.newTag);
    const duplicate = store.library.some((entry) => entry.name === name);
    const answer = store.drafts.librarySaves.send(surfaceId);
    try {
      await store.saveToLibrary(surfaceId, name, description, [...tags]);
    } catch (error) {
      answer(() => ({ error: said(error, "Could not save this surface to the library.") }));
      return;
    }
    // A form changed while the save was out holds something not saved.
    answer((held) =>
      held.name === sent.name && held.description === sent.description &&
        held.tags === sent.tags && held.newTag === sent.newTag
        ? null
        : {},
    );
    // The entry is in the library, whichever form is on show by now.
    store.drafts.say(surfaceId, {
      librarySaved: duplicate
        ? `Saved to the library as a second entry named “${name}”. The earlier one is unchanged.`
        : `Saved to the library as “${name}”.`,
    });
  }

  // --- A module's source ---

  function startEditing(surfaceId: string, module: SurfaceModuleView): void {
    store.drafts.edits.open(surfaceId, module.id, { ...writing(module.source), revision: module.revision, newer: null });
  }

  async function saveEdit(surfaceId: string, moduleId: string): Promise<void> {
    const sent = store.drafts.onSurface(surfaceId).edits[moduleId];
    if (!sent || sent.saving) return;
    const answer = store.drafts.edits.send(surfaceId, moduleId);
    let written: WriteSurfaceModuleResponse;
    try {
      written = await store.writeModule(surfaceId, moduleId, sent.text, sent.revision);
    } catch (error) {
      // If the module is gone, the read shows the edit as a draft without one.
      answer(() => ({ error: said(error, "Could not save this module.") }));
      await readAgain(surfaceId);
      return;
    }
    if (written.outcome === "stale") {
      answer(() => ({ newer: written.current }));
      return;
    }
    // More may have been typed while the save was out. It goes on from the
    // revision this save wrote, as the gateway gave it: the surface may
    // not have been read again since, or another may be on show.
    answer((held) => (held.text === sent.text ? null : { revision: written.module.revision }));
  }

  // The user has seen the newer version and still wants their edit: save
  // again naming the revision they have now seen.
  function replaceAnyway(surfaceId: string, moduleId: string): void {
    const newer = store.drafts.onSurface(surfaceId).edits[moduleId]?.newer;
    if (!newer) return;
    store.drafts.edits.change(surfaceId, moduleId, { revision: newer.revision, newer: null });
    void saveEdit(surfaceId, moduleId);
  }

  // The module the draft was for is gone (the other party removed it): the
  // draft becomes a new module, or is discarded — never lost in state.
  async function appendDraft(surfaceId: string, moduleId: string): Promise<void> {
    const sent = store.drafts.onSurface(surfaceId).edits[moduleId];
    if (!sent || sent.saving) return;
    const answer = store.drafts.edits.send(surfaceId, moduleId);
    try {
      await store.writeModule(surfaceId, null, sent.text, null);
    } catch (error) {
      answer(() => ({ error: said(error, "Could not add this module.") }));
      await readAgain(surfaceId);
      return;
    }
    answer((held) => (held.text === sent.text ? null : {}));
  }

  // One tick is saved at a time: the next is worked out from the source
  // that tick leaves.
  let ticking = false;

  // A tick is saved as it is made, against the revision on show, and is
  // nobody's draft. It goes through no editor, so it cannot take the place
  // of an edit the person has open.
  async function toggleChecklist(event: Event, surfaceId: string, module: SurfaceModuleView): Promise<void> {
    const target = event.target;
    if (!(target instanceof HTMLInputElement) || target.type !== "checkbox") return;
    const offset = Number(target.dataset.taskOffset);
    // The box shows what is saved until the tick is.
    target.checked = module.source[offset]?.toLowerCase() === "x";
    if (target.dataset.taskOffset === undefined || !taskOffsets(module.source).includes(offset) || ticking) return;
    const source = module.source.slice(0, offset) + (target.checked ? " " : "x") + module.source.slice(offset + 1);
    ticking = true;
    try {
      await act(surfaceId, async () => {
        const written = await store.writeModule(surfaceId, module.id, source, module.revision);
        if (written.outcome === "stale") {
          sayOfSurface(
            surfaceId,
            "This module changed before your tick was saved, so nothing was ticked. It is shown as it now reads.",
          );
        }
      }, "Could not save the tick.");
    } finally {
      ticking = false;
    }
  }

  // --- Notes ---

  // The module whose note the person has just asked to leave. Its box takes
  // the keyboard as it appears. A note that was already being written when
  // its surface came back on show takes it from nowhere.
  let noteAsked: string | null = null;

  function startNote(surfaceId: string, moduleId: string): void {
    // Asking again for a note already begun leaves what is in it.
    const box = document.getElementById(noteBoxId(moduleId));
    if (box) {
      box.focus();
      return;
    }
    noteAsked = moduleId;
    store.drafts.notes.open(surfaceId, moduleId, writing());
  }

  function noteBoxId(moduleId: string): string {
    return `surface-note-${moduleId}`;
  }

  function takeKeyboardIfAsked(box: HTMLInputElement, moduleId: string): void {
    if (noteAsked !== moduleId) return;
    noteAsked = null;
    box.focus();
  }

  async function saveNote(surfaceId: string, moduleId: string): Promise<void> {
    const sent = store.drafts.onSurface(surfaceId).notes[moduleId];
    const body = sent?.text.trim();
    if (!sent || !body || sent.saving) return;
    const answer = store.drafts.notes.send(surfaceId, moduleId);
    try {
      await store.annotate(surfaceId, moduleId, body);
    } catch (error) {
      answer(() => ({ error: said(error, "Could not save this note.") }));
      await readAgain(surfaceId);
      return;
    }
    answer((held) => (held.text === sent.text ? null : {}));
  }

  function startRewording(surfaceId: string, note: SurfaceAnnotationView): void {
    if (!store.drafts.onSurface(surfaceId).rewordings[note.id]) store.drafts.rewordings.open(surfaceId, note.id, writing(note.body));
  }

  async function saveRewording(surfaceId: string, noteId: string, tags: string[]): Promise<void> {
    const sent = store.drafts.onSurface(surfaceId).rewordings[noteId];
    const body = sent?.text.trim();
    if (!sent || !body || sent.saving) return;
    const answer = store.drafts.rewordings.send(surfaceId, noteId);
    try {
      await store.updateAnnotation(surfaceId, noteId, body, tags);
    } catch (error) {
      answer(() => ({ error: said(error, "Could not save this note.") }));
      await readAgain(surfaceId);
      return;
    }
    answer((held) => (held.text === sent.text ? null : {}));
  }
</script>

{#snippet offerBack(surfaceId: string, offer: Removed)}
  <div class="offer">
    <p class="notice" role="status">
      <span>{offer.said}</span>
      <button type="button" class="text-btn" id={undoId(offer.id)} disabled={offer.undoing} onclick={() => void putBack(surfaceId, offer)}>{offer.undoing ? "Putting it back…" : "Undo"}</button>
      <button type="button" class="text-btn" disabled={offer.undoing} onclick={() => store.drafts.changeOffer(surfaceId, offer.id, null)}>Dismiss</button>
    </p>
    {#if offer.error}<p class="notice error" role="alert">{offer.error}</p>{/if}
  </div>
{/snippet}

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
          <button type="button" class="surface-tab add" aria-expanded={form.open} disabled={form.creating} onclick={() => store.drafts.writeNewSurface(session, { open: !form.open })}><Icon name="plus" size={0.75} /><span>New</span></button>
        </li>
      {/if}
    </ul>
  </nav>

  {#if listFailed}
    <div class="list-state">
      <p class="notice error" role="alert">
        <span>Could not load this session's surfaces.</span>
        <button type="button" class="text-btn" onclick={() => void store.loadSurfaces(session)}>Try again</button>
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

  {#if form.open || noSurfaces}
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
        <input
          class="input"
          disabled={form.creating}
          autocomplete="off"
          bind:value={() => form.title, (title: string) => store.drafts.writeNewSurface(session, { title })}
        />
      </label>
      <!-- The choice is on show whenever one was made, though the library
           holds nothing now: what the form will send is never out of sight,
           and a blank surface is always there to choose in its place. -->
      {#if store.library.length > 0 || entryUnlisted}
        <label class="stack">
          <span>Start from</span>
          <select
            class="input"
            aria-label="From the library"
            disabled={form.creating}
            bind:value={() => form.entryId, (entryId: string) => store.drafts.writeNewSurface(session, { entryId })}
          >
            <option value="">A blank surface</option>
            {#if entryUnlisted}
              <option value={form.entryId}>{entryGone ? "An entry no longer in the library" : "The entry you chose"}</option>
            {/if}
            {#each store.library as entry (entry.id)}
              <option value={entry.id} title={entry.description}>{entry.name}</option>
            {/each}
          </select>
        </label>
      {/if}
      {#if entryGone}
        <p class="notice warning" role="alert">The entry you chose to start from is no longer in the library. Choose another, or a blank surface.</p>
      {/if}
      {#if store.libraryRead === "failed"}
        <p class="hint" role="alert">
          {store.library.length
            ? "Could not refresh the library. Showing the last list."
            : entryUnlisted
              ? "Could not load the library. This surface will start from the entry you chose, if it is still there."
              : "Could not load the library, so this surface will start blank."}
          <button type="button" class="text-btn" onclick={() => void store.refreshLibrary()}>Try again</button>
        </p>
      {/if}
      {#if form.error}<p class="notice error" role="alert">{form.error}</p>{/if}
      <div class="row">
        <button type="submit" class="btn small primary" disabled={form.creating || !form.title.trim() || entryGone}>{form.creating ? "Creating…" : "Create"}</button>
        {#if !noSurfaces}
          <button type="button" class="btn small quiet" disabled={form.creating} onclick={() => store.drafts.writeNewSurface(session, NO_NEW_SURFACE)}>Cancel</button>
        {/if}
      </div>
    </form>
  {/if}

  <section class="surface" aria-label="Surface">
    {#if store.activeSurface}
      {@const surface = store.activeSurface}
      <div class="surface-head">
        {#if written.title}
          {@const title = written.title}
          <form class="rename" onsubmit={(event) => { event.preventDefault(); void renameSurface(surface.id); }}>
            <input class="input" aria-label="Surface title" bind:value={() => title.text, (text: string) => store.drafts.titles.change(surface.id, { text })} />
            <button type="submit" class="btn small primary" disabled={title.saving || !title.text.trim()}>{title.saving ? "Saving…" : "Save title"}</button>
            <button type="button" class="btn small quiet" onclick={() => store.drafts.titles.close(surface.id)}>Cancel</button>
          </form>
        {:else}
          <h3>{surface.title}</h3>
          <button type="button" class="btn small quiet" aria-label="Rename surface" onclick={() => store.drafts.titles.open(surface.id, writing(surface.title))}><Icon name="edit" /><span>Rename</span></button>
          {#if !written.librarySave}
            <button type="button" class="btn small quiet" onclick={() => startSaving(surface)}>Save to library</button>
          {/if}
        {/if}
      </div>
      {#if written.title?.error}<p class="notice error" role="alert">{written.title?.error}</p>{/if}
      {#if written.librarySaved}
        <p class="notice success" role="status">
          <span>{written.librarySaved}</span>
          <button type="button" class="text-btn" onclick={() => store.drafts.say(surface.id, { librarySaved: null })}>Dismiss</button>
        </p>
      {/if}
      {#if surface.shape_only}
        <p class="lineage">This copy has the saved layout only. Its modules start empty, because the saved content stays where it was saved.</p>
      {/if}
      {#if surface.seeded_from_name}
        <p class="lineage">Started from the library entry <strong>{surface.seeded_from_name}</strong>. Edits here do not change the entry.</p>
      {/if}
      {#if written.librarySave}
        {@const save = written.librarySave}
        <form
          class="save-form"
          aria-label="Save to the library"
          onsubmit={(event) => {
            event.preventDefault();
            void saveToLibrary(surface.id);
          }}
        >
          <label class="stack"><span>Name</span><input class="input" aria-label="Library name" bind:value={() => save.name, (name: string) => store.drafts.librarySaves.change(surface.id, { name })} /></label>
          <label class="stack"><span>Description</span><textarea class="input" aria-label="Library description" rows="3" bind:value={() => save.description, (description: string) => store.drafts.librarySaves.change(surface.id, { description })}></textarea></label>
          <TagsField
            label="Library tags"
            tags={save.tags}
            typed={save.newTag}
            onTyped={(newTag) => store.drafts.librarySaves.change(surface.id, { newTag })}
            onAdd={(tag) => store.drafts.librarySaves.change(surface.id, { tags: withTag(save.tags, tag), newTag: "" })}
            onRemove={(tag) => store.drafts.librarySaves.change(surface.id, { tags: save.tags.filter((kept) => kept !== tag) })}
          />
          <p class="hint">Sessions in the same topic get the content. Sessions elsewhere get the layout with empty modules. Notes stay with this session.</p>
          {#if save.error}<p class="notice error" role="alert">{save.error}</p>{/if}
          <div class="row">
            <button type="submit" class="btn small primary" disabled={save.saving || !save.name.trim() || !save.description.trim()}>{save.saving ? "Saving…" : "Save"}</button>
            <button type="button" class="btn small quiet" onclick={() => store.drafts.librarySaves.close(surface.id)}>Cancel</button>
          </div>
        </form>
      {/if}
      {#if written.error}
        <p class="notice error" role="alert">{written.error}</p>
      {/if}
      {#if surface.modules.length > 1}
        <nav class="module-nav" aria-label="Modules">
          {#each surface.modules as module, index (module.id)}
            <a href={`#surface-module-${module.id}`}>{moduleLabel(module, index)}</a>
          {/each}
        </nav>
      {/if}
      {#each orphans.edits as [moduleId, edit] (moduleId)}
        <article class="module orphaned-draft" aria-label="Draft of a removed module">
          <p class="notice warning">The module you were editing has been removed. Your draft is below.</p>
          <textarea id={`removed-${moduleId}`} class="input mono" aria-label="Draft of the removed module, in Markdown" rows="8" bind:value={() => edit.text, (text: string) => store.drafts.edits.change(surface.id, moduleId, { text })}></textarea>
          {#if edit.error}<p class="notice error" role="alert">{edit.error}</p>{/if}
          <div class="module-actions shown">
            <button type="button" class="btn small" disabled={edit.saving} onclick={() => void appendDraft(surface.id, moduleId)}>Add as new module</button>
            <button type="button" class="btn small quiet" onclick={() => store.drafts.edits.close(surface.id, moduleId)}>Discard draft</button>
          </div>
        </article>
      {/each}
      {#each orphans.notes as [moduleId, note] (moduleId)}
        <article class="module orphaned-draft" aria-label="Note for a removed module">
          <p class="notice warning">The module this note was for has been removed. Your note is below.</p>
          <div class="annotation-form">
            <input class="input" aria-label="Note for the removed module" bind:value={() => note.text, (text: string) => store.drafts.notes.change(surface.id, moduleId, { text })} />
            <button type="button" class="btn small quiet" onclick={() => store.drafts.notes.close(surface.id, moduleId)}>Discard note</button>
          </div>
        </article>
      {/each}
      {#each orphans.rewordings as [noteId, rewording] (noteId)}
        <article class="module orphaned-draft" aria-label="Rewording of a note that is gone">
          <p class="notice warning">The note you were rewording has been resolved or removed. Your wording is below.</p>
          <div class="annotation-form">
            <input class="input" aria-label="Wording for the note that is gone" bind:value={() => rewording.text, (text: string) => store.drafts.rewordings.change(surface.id, noteId, { text })} />
            <button type="button" class="btn small quiet" onclick={() => store.drafts.rewordings.close(surface.id, noteId)}>Discard wording</button>
          </div>
        </article>
      {/each}
      {#each surface.modules as module, index (module.id)}
        {@const openNotes = module.annotations.filter((annotation) => !annotation.resolved_at)}
        {@const edit = written.edits[module.id]}
        {@const note = written.notes[module.id]}
        {#each offers.atModule[module.id] ?? [] as offer (offer.id)}{@render offerBack(surface.id, offer)}{/each}
        <article class="module" id={`surface-module-${module.id}`} data-kind={module.kind} tabindex="-1">
          {#if module.delivery}
            <p class="module-delivery">
              {deliveredBy(module.delivery)},
              <time datetime={module.delivery.delivered_at}>{new Date(module.delivery.delivered_at).toLocaleString()}</time>
            </p>
          {/if}
          {#if edit}
            {#if edit.newer}
              <div class="stale-notice" role="alert">
                <p class="notice warning">This module changed while you were editing it. It now reads:</p>
                <!-- eslint-disable-next-line svelte/no-at-html-tags — sanitised above -->
                <div class="module-content prose-tables">{@html renderDocument(edit.newer.source)}</div>
                <div class="module-actions shown">
                  <button type="button" class="btn small" onclick={() => replaceAnyway(surface.id, module.id)}>Replace with my edit</button>
                  <button type="button" class="btn small quiet" onclick={() => store.drafts.edits.close(surface.id, module.id)}>Keep current version</button>
                </div>
              </div>
            {/if}
            <textarea id={`editing-${module.id}`} class="input mono" aria-label="Module source, in Markdown" rows="10" bind:value={() => edit.text, (text: string) => store.drafts.edits.change(surface.id, module.id, { text })}></textarea>
            {#if edit.error}<p class="notice error" role="alert">{edit.error}</p>{/if}
            <div class="module-actions shown">
              {#if !edit.newer}
                <button type="button" class="btn small primary" disabled={edit.saving} onclick={() => void saveEdit(surface.id, module.id)}>{edit.saving ? "Saving…" : "Save"}</button>
              {/if}
              <button type="button" class="btn small quiet" onclick={() => store.drafts.edits.close(surface.id, module.id)}>Cancel</button>
            </div>
          {:else if module.kind === "document"}
            {#if module.source.trim()}
              <!-- eslint-disable-next-line svelte/no-at-html-tags — sanitised above -->
              <!-- svelte-ignore a11y_no_static_element_interactions, a11y_click_events_have_key_events — native checkboxes supply keyboard activation -->
              <div class="module-content prose-tables" onclick={(event) => void toggleChecklist(event, surface.id, module)}>{@html renderChecklist(module.source)}</div>
            {:else}
              <p class="module-empty">This module is empty.</p>
            {/if}
            <div class="module-actions">
              <button type="button" class="btn small quiet" onclick={() => startEditing(surface.id, module)}><Icon name="edit" /><span>Edit</span></button>
              <button type="button" class="btn small quiet" onclick={() => startNote(surface.id, module.id)}>Add note</button>
              <span class="spacer"></span>
              <button
                type="button"
                class="icon-btn up"
                aria-label="Move module up"
                title="Move up"
                disabled={index === 0}
                onclick={() => void act(surface.id, () => store.moveModule(surface.id, module.id, index - 1), "Could not move this module.")}
              ><Icon name="chevron-down" /></button>
              <button
                type="button"
                class="icon-btn"
                aria-label="Move module down"
                title="Move down"
                disabled={index === surface.modules.length - 1}
                onclick={() => void act(surface.id, () => store.moveModule(surface.id, module.id, index + 1), "Could not move this module.")}
              ><Icon name="chevron-down" /></button>
              <button type="button" class="icon-btn" aria-label="Delete module" title="Delete" onclick={() => void removeModule(surface, module)}><Icon name="trash" /></button>
            </div>
          {/if}

          {#if openNotes.length > 0}
            <ul class="annotations" aria-label="Notes on this module">
              {#each openNotes as annotation (annotation.id)}
                {@const rewording = written.rewordings[annotation.id]}
                <li data-annotation-id={annotation.id} id={`surface-note-kept-${annotation.id}`} tabindex="-1">
                  <span class="annotation-author">{annotation.author}{annotation.edited_by && annotation.edited_by !== annotation.author ? `, edited by ${annotation.edited_by}` : ""}</span>
                  {#if rewording}
                    <form
                      class="annotation-form"
                      aria-label="Edit note"
                      onsubmit={(event) => {
                        event.preventDefault();
                        void saveRewording(surface.id, annotation.id, annotation.tags);
                      }}
                    >
                      <input class="input" aria-label="Note text" bind:value={() => rewording.text, (text: string) => store.drafts.rewordings.change(surface.id, annotation.id, { text })} />
                      <button type="submit" class="btn small primary" disabled={rewording.saving || !rewording.text.trim()}>Save</button>
                      <button type="button" class="btn small quiet" onclick={() => store.drafts.rewordings.close(surface.id, annotation.id)}>Cancel</button>
                    </form>
                    {#if rewording.error}<p class="notice error" role="alert">{rewording.error}</p>{/if}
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
                        onclick={() => startRewording(surface.id, annotation)}
                      >Edit</button>
                      <button type="button" class="text-btn" title="Mark this note as dealt with" onclick={() => void act(surface.id, () => store.resolveAnnotation(surface.id, annotation.id), "Could not resolve this note.")}>Resolve</button>
                      <button
                        type="button"
                        class="text-btn annotation-remove"
                        onclick={() => void removeNote(surface.id, module.id, annotation)}
                      >Remove</button>
                    </span>
                  {/if}
                </li>
              {/each}
            </ul>
          {/if}

          {#each offers.onModule[module.id] ?? [] as offer (offer.id)}{@render offerBack(surface.id, offer)}{/each}

          {#if note}
            <form
              class="annotation-form"
              onsubmit={(event) => {
                event.preventDefault();
                void saveNote(surface.id, module.id);
              }}
            >
              <input
                class="input"
                id={noteBoxId(module.id)}
                aria-label="Note on this module"
                placeholder="Note on this module"
                bind:value={() => note.text, (text: string) => store.drafts.notes.change(surface.id, module.id, { text })}
                use:takeKeyboardIfAsked={module.id}
              />
              <button type="submit" class="btn small primary" disabled={note.saving || !note.text.trim()}>Save note</button>
              <button type="button" class="btn small quiet" onclick={() => store.drafts.notes.close(surface.id, module.id)}>Cancel</button>
            </form>
            {#if note.error}<p class="notice error" role="alert">{note.error}</p>{/if}
          {/if}
        </article>
      {/each}
      {#each offers.atEnd as offer (offer.id)}{@render offerBack(surface.id, offer)}{/each}
      <button type="button" class="btn small quiet append" onclick={() => void act(surface.id, () => store.writeModule(surface.id, null, "", null), "Could not add a module.")}><Icon name="plus" size={0.75} /><span>Add module</span></button>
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

  /* A refused save is said under the note it was for, the width of the row. */
  .annotations .notice {
    flex-basis: 100%;
  }

  .append {
    margin-top: var(--space-4);
  }
</style>
