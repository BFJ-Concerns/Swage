// What a person is writing about surfaces and has not saved yet. In the pane
// beside a conversation: a new surface's title, a surface's new name, the
// form that saves it to the library, a module being rewritten, a note being
// left or reworded. On the library's page: the change being made to an entry.
//
// Each is kept by what it was written for: the new-surface form by its
// session, a library entry's change by the entry, everything else by its
// surface, and within a surface by the module or the note. Looking at
// another surface, session or entry therefore shows that one's own writing,
// and coming back finds this one's as it was left. Nothing here is cleared
// by a page that reads something again. It goes when the person saves it or
// drops it.
//
// It is kept for the life of the page, outside the views that show it, so
// closing the pane or going to the library and coming back loses nothing. A
// reload starts with none.

import { fromStore, get, writable } from "svelte/store";
import type { SurfaceModuleView } from "../protocol/SurfaceModuleView";

/** Something being written, with what came of the last attempt to save it. */
export interface Writing {
  text: string;
  /** A save of it is out. */
  saving: boolean;
  /** Why the last save of it failed, to be said beside it. */
  error: string | null;
}

/** A module's source being rewritten. */
export interface ModuleEdit extends Writing {
  // The revision the editor opened at. A save names it, so a change made
  // meanwhile is never written over unseen.
  revision: number | null;
  // The module as it now stands, when a save was refused because it changed
  // while the editor was open. Replacing it is a deliberate second act.
  newer: SurfaceModuleView | null;
}

/** The form that saves a surface to the library. */
export interface LibrarySave {
  name: string;
  description: string;
  /** As typed: names separated by commas. */
  tags: string;
  saving: boolean;
  error: string | null;
}

/** Everything being written on one surface. */
export interface SurfaceWriting {
  /** The surface's new name, while it is being renamed. */
  title: Writing | null;
  librarySave: LibrarySave | null;
  /** What the last save to the library did, until the person dismisses it. */
  librarySaved: string | null;
  /** Module sources being rewritten, by module. */
  edits: Readonly<Record<string, ModuleEdit>>;
  /** Notes being left, by the module each is for. */
  notes: Readonly<Record<string, Writing>>;
  /** Notes being reworded, by note. */
  rewordings: Readonly<Record<string, Writing>>;
  // Why something done to the surface that left nothing typed was refused:
  // a move, a removal, a tick.
  error: string | null;
}

/** The form that makes a session a new surface. */
export interface NewSurfaceForm {
  /** Shown because the person asked for it. */
  open: boolean;
  title: string;
  /** The library entry to start from, "" for a blank surface. */
  entryId: string;
  creating: boolean;
  error: string | null;
}

/** The change being made to a library entry's name, description and tags. */
export interface EntryEdit {
  // The entry as the form opened on it, or as the form's last save left it.
  // A save sends only what differs from this, so what somebody else changed
  // meanwhile in a field the person left alone is kept. It is replaced
  // whole and never changed in place, so a save knows by it whether the
  // form that answers is the one it was sent from.
  from: { name: string; description: string; tags: readonly string[] };
  name: string;
  description: string;
  // The tags the entry keeps, each whole. A tag is never put into one line
  // of text with the others and cut out of it again: one that holds a comma
  // would come back as two.
  tags: readonly string[];
  /** As typed: tags to add, separated by commas. */
  newTags: string;
  saving: boolean;
  error: string | null;
}

/** The changes being made to library entries, each kept by its entry. */
export interface EntryEdits {
  /** Every change being made, by entry. */
  readonly all: Readonly<Record<string, EntryEdit>>;
  /** Begin one, in place of any already held for the entry. */
  open(entryId: string, edit: EntryEdit): void;
  /** Change one that is held. One the person has dropped since stays dropped. */
  change(entryId: string, change: Partial<EntryEdit>): void;
  close(entryId: string): void;
}

/** One kind of writing on a surface, kept by what each piece is for. */
export interface KeyedDrafts<T> {
  /** Begin one, in place of any already held for the same thing. */
  open(surfaceId: string, key: string, draft: T): void;
  // Change one that is held. One the person has dropped since stays
  // dropped, so a save that settles late brings nothing back.
  change(surfaceId: string, key: string, change: Partial<T>): void;
  close(surfaceId: string, key: string): void;
}

export interface SurfaceDrafts {
  /** What is being written on a surface: nothing, where none is. */
  onSurface(surfaceId: string): SurfaceWriting;
  write(surfaceId: string, change: (now: SurfaceWriting) => SurfaceWriting): void;
  readonly edits: KeyedDrafts<ModuleEdit>;
  readonly notes: KeyedDrafts<Writing>;
  readonly rewordings: KeyedDrafts<Writing>;
  /** A session's new-surface form: closed and empty, where it was never used. */
  newSurface(sessionId: string): NewSurfaceForm;
  writeNewSurface(sessionId: string, change: Partial<NewSurfaceForm>): void;
  readonly entries: EntryEdits;
}

/** A surface nobody is writing on. */
export const NOTHING_WRITTEN: SurfaceWriting = {
  title: null,
  librarySave: null,
  librarySaved: null,
  edits: {},
  notes: {},
  rewordings: {},
  error: null,
};

/** The new-surface form as it starts, and as it is left once its surface is made. */
export const NO_NEW_SURFACE: NewSurfaceForm = {
  open: false,
  title: "",
  entryId: "",
  creating: false,
  error: null,
};

/** Something a person has just begun to write, or begun from what is saved. */
export function writing(text = ""): Writing {
  return { text, saving: false, error: null };
}

export function createSurfaceDrafts(): SurfaceDrafts {
  const surfacesStore = writable<Readonly<Record<string, SurfaceWriting>>>({});
  const surfaces = fromStore(surfacesStore);
  const formsStore = writable<Readonly<Record<string, NewSurfaceForm>>>({});
  const forms = fromStore(formsStore);
  const entriesStore = writable<Readonly<Record<string, EntryEdit>>>({});
  const entries = fromStore(entriesStore);

  function write(surfaceId: string, change: (now: SurfaceWriting) => SurfaceWriting): void {
    const all = get(surfacesStore);
    const now = all[surfaceId] ?? NOTHING_WRITTEN;
    const next = change(now);
    if (next !== now) surfacesStore.set({ ...all, [surfaceId]: next });
  }

  // `kept` reads one kind of writing out of a surface's, and `put` gives the
  // surface's back with that kind replaced.
  function keyed<T>(
    kept: (now: SurfaceWriting) => Readonly<Record<string, T>>,
    put: (now: SurfaceWriting, drafts: Readonly<Record<string, T>>) => SurfaceWriting,
  ): KeyedDrafts<T> {
    return {
      open(surfaceId, key, draft): void {
        write(surfaceId, (now) => put(now, { ...kept(now), [key]: draft }));
      },
      change(surfaceId, key, change): void {
        write(surfaceId, (now) => {
          const held = kept(now)[key];
          return held === undefined ? now : put(now, { ...kept(now), [key]: { ...held, ...change } });
        });
      },
      close(surfaceId, key): void {
        write(surfaceId, (now) => {
          const held = kept(now);
          if (held[key] === undefined) return now;
          return put(now, Object.fromEntries(Object.entries(held).filter(([other]) => other !== key)));
        });
      },
    };
  }

  return {
    onSurface(surfaceId): SurfaceWriting {
      return surfaces.current[surfaceId] ?? NOTHING_WRITTEN;
    },
    write,
    edits: keyed((now) => now.edits, (now, edits) => ({ ...now, edits })),
    notes: keyed((now) => now.notes, (now, notes) => ({ ...now, notes })),
    rewordings: keyed((now) => now.rewordings, (now, rewordings) => ({ ...now, rewordings })),
    newSurface(sessionId): NewSurfaceForm {
      return forms.current[sessionId] ?? NO_NEW_SURFACE;
    },
    writeNewSurface(sessionId, change): void {
      const all = get(formsStore);
      formsStore.set({ ...all, [sessionId]: { ...(all[sessionId] ?? NO_NEW_SURFACE), ...change } });
    },
    entries: {
      get all() {
        return entries.current;
      },
      open(entryId, edit): void {
        entriesStore.set({ ...get(entriesStore), [entryId]: edit });
      },
      change(entryId, change): void {
        const all = get(entriesStore);
        const held = all[entryId];
        if (held !== undefined) entriesStore.set({ ...all, [entryId]: { ...held, ...change } });
      },
      close(entryId): void {
        const all = get(entriesStore);
        if (all[entryId] === undefined) return;
        entriesStore.set(Object.fromEntries(Object.entries(all).filter(([other]) => other !== entryId)));
      },
    },
  };
}
