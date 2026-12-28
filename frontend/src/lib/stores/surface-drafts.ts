// What a person is writing about surfaces and has not saved yet. In the pane
// beside a conversation: a new surface's title, a surface's new name, the
// form that saves it to the library, a module being rewritten, a note being
// left or reworded. On the library's page: the change being made to an
// entry, and an entry being added to a session.
//
// Each is kept by what it was written for: the new-surface form by its
// session, a library entry's change by the entry, everything else by its
// surface, and within a surface by the module or the note. Looking at
// another surface, session or entry therefore shows that one's own writing,
// and coming back finds this one's as it was left. Nothing here is cleared
// by a page that reads something again. It goes when the person saves it or
// drops it.
//
// A save's answer belongs to the draft the save was sent from. The person
// can drop that draft while the save is out and begin another in its place,
// and the answer is then none of the new one's: `send` gives back the only
// way to settle a save, which reaches the draft that sent it and no other.
//
// It is kept for the life of the page, outside the views that show it, so
// closing the pane or going to the library and coming back loses nothing. A
// reload starts with none.

import { fromStore, get, writable } from "svelte/store";
import type { SurfaceModuleView } from "../protocol/SurfaceModuleView";

/** What every draft says of the last attempt to save it. */
export interface Saved {
  /** A save of it is out. */
  saving: boolean;
  /** Why the last save of it failed, to be said beside it. */
  error: string | null;
}

/** Something being written, with what came of the last attempt to save it. */
export interface Writing extends Saved {
  text: string;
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
export interface LibrarySave extends Saved {
  name: string;
  description: string;
  // The tags the entry is to carry, each whole. A tag is never put into one
  // line of text with the others and cut out of it again: one that holds a
  // comma would come back as two.
  tags: readonly string[];
  /** A further tag as it is being typed, not yet added to the rest. */
  newTag: string;
}

// A module or a note the person took off a surface, for as long as they are
// offered it back: until they take it or dismiss the offer.
export interface Removed {
  id: string;
  /** The module a note was on; null where a module itself was removed. */
  noteOn: string | null;
  /** What was removed, said as a sentence. */
  said: string;
  /** The modules that came after a removed module, nearest first. */
  before: readonly string[];
  /** It is being put back. */
  undoing: boolean;
  /** Why it could not be put back, to be said beside the offer. */
  error: string | null;
}

/** Everything being written on one surface. */
export interface SurfaceWriting {
  /** The surface's new name, while it is being renamed. */
  readonly title: Writing | null;
  readonly librarySave: LibrarySave | null;
  /** What the last save to the library did, until the person dismisses it. */
  librarySaved: string | null;
  /** Module sources being rewritten, by module. */
  edits: Readonly<Record<string, ModuleEdit>>;
  /** Notes being left, by the module each is for. */
  notes: Readonly<Record<string, Writing>>;
  /** Notes being reworded, by note. */
  rewordings: Readonly<Record<string, Writing>>;
  /** What the person removed and can still have back, oldest first. */
  removed: readonly Removed[];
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
export interface EntryEdit extends Saved {
  // The entry as the form opened on it, or as the form's last save left it.
  // A save sends only what differs from this, so what somebody else changed
  // meanwhile in a field the person left alone is kept.
  from: {
    name: string;
    description: string;
    tags: readonly string[];
    /** When the entry last changed to this: what tells it from a later reading of the entry. */
    updated_at: string;
  };
  name: string;
  description: string;
  // The change to the entry's tags, as the tags taken off and the tags
  // added, each whole. It is kept as a change and never as the list it
  // would leave: the entry's tags are read where the change is shown or
  // saved, so a tag somebody else has added meanwhile is still there.
  removed: readonly string[];
  added: readonly string[];
  // A lost reply leaves the write unconfirmed. Any field sent may have
  // changed on the server, even when the draft has gone back to its start.
  unconfirmed?: {
    name: boolean;
    description: boolean;
    tags: readonly string[];
    /** The tag sent straight from the input, until it is confirmed or removed. */
    input: string;
    /** Tags explicitly edited since Save. */
    changed: readonly string[];
  };
  /** A further tag as it is being typed, not yet added to the rest. */
  newTag: string;
}

/** A library entry being added to a session as a surface, and what came of it. */
export interface Addition {
  /** The request is out. Asking again would make a second copy. */
  adding: boolean;
  // The surface it made, where the person was not there to be shown it:
  // said beside the entry until they open it or dismiss the line.
  added: { surfaceId: string; title: string } | null;
  /** Why it was refused, to be said beside the entry. */
  error: string | null;
}

// Gives a save's answer to the draft the save was sent from. `settle` is
// handed that draft as it now stands, with whatever was typed since, and
// says how it is left: the fields to change, or null where nothing is left
// to keep and it goes. Its save is over either way. Where the draft was
// dropped, or another begun in its place, nothing is changed and the answer
// is false.
export type Answer<T> = (settle: (held: T) => Partial<T> | null) => boolean;

// One kind of draft, each kept at a place: a module of a surface, a
// surface, a library entry.
export interface Drafts<Place extends string[], T extends Saved> {
  /** Begin one, in place of any already held there. */
  open(...at: [...Place, T]): void;
  // Change one that is held. One the person has dropped since stays
  // dropped: this is for what they type, and a save's answer goes through
  // what `send` gave.
  change(...at: [...Place, Partial<T>]): void;
  close(...at: Place): void;
  // A save of the draft held there is going out: it is marked as saving,
  // without the last failure. What comes back settles the save.
  send(...at: Place): Answer<T>;
}

/** The changes being made to library entries, each kept by its entry. */
export interface EntryEdits extends Drafts<[entryId: string], EntryEdit> {
  /** Every change being made, by entry. */
  readonly all: Readonly<Record<string, EntryEdit>>;
}

export interface SurfaceDrafts {
  /** What is being written on a surface: nothing, where none is. */
  onSurface(surfaceId: string): SurfaceWriting;
  // Say something of the surface that belongs to no draft: why a move, a
  // removal or a tick was refused, or what a save to the library did.
  say(surfaceId: string, said: Partial<Pick<SurfaceWriting, "error" | "librarySaved">>): void;
  // Offer something just removed back, in place of any earlier offer of it.
  offerBack(surfaceId: string, removed: Removed): void;
  /** Change an offer that still stands, or with null withdraw it. */
  changeOffer(surfaceId: string, id: string, change: Partial<Removed> | null): void;
  /** Module sources being rewritten, by surface and module. */
  readonly edits: Drafts<[surfaceId: string, moduleId: string], ModuleEdit>;
  /** Notes being left, by surface and the module each is for. */
  readonly notes: Drafts<[surfaceId: string, moduleId: string], Writing>;
  /** Notes being reworded, by surface and note. */
  readonly rewordings: Drafts<[surfaceId: string, noteId: string], Writing>;
  /** Surfaces' new names. */
  readonly titles: Drafts<[surfaceId: string], Writing>;
  /** The forms that save surfaces to the library. */
  readonly librarySaves: Drafts<[surfaceId: string], LibrarySave>;
  /** A session's new-surface form: closed and empty, where it was never used. */
  newSurface(sessionId: string): NewSurfaceForm;
  writeNewSurface(sessionId: string, change: Partial<NewSurfaceForm>): void;
  readonly entries: EntryEdits;
  /** How adding a library entry to a session stands: not asked for, where it was not. */
  additionsFor(sessionId: string): [string, Addition][];
  addition(sessionId: string, entryId: string): Addition;
  /** Record how one stands, or with null forget it. */
  writeAddition(sessionId: string, entryId: string, next: Addition | null): void;
}

/** A surface nobody is writing on. */
export const NOTHING_WRITTEN: SurfaceWriting = {
  title: null,
  librarySave: null,
  librarySaved: null,
  edits: {},
  notes: {},
  rewordings: {},
  removed: [],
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

/** A library entry nobody has asked to add to the session. */
export const NOT_ADDED: Addition = { adding: false, added: null, error: null };

/** Something a person has just begun to write, or begun from what is saved. */
export function writing(text = ""): Writing {
  return { text, saving: false, error: null };
}

/** `kept` without what it holds for `key`. */
function without<T>(kept: Readonly<Record<string, T>>, key: string): Readonly<Record<string, T>> {
  return Object.fromEntries(Object.entries(kept).filter(([other]) => other !== key));
}

export function createSurfaceDrafts(): SurfaceDrafts {
  const surfacesStore = writable<Readonly<Record<string, SurfaceWriting>>>({});
  const surfaces = fromStore(surfacesStore);
  const formsStore = writable<Readonly<Record<string, NewSurfaceForm>>>({});
  const forms = fromStore(formsStore);
  const entriesStore = writable<Readonly<Record<string, EntryEdit>>>({});
  const entries = fromStore(entriesStore);
  const additionsStore = writable<Readonly<Record<string, Addition>>>({});
  const additions = fromStore(additionsStore);

  // A surface's writing as it stands, read without a view coming to depend
  // on it: the drafts' own workings ask, and no view is to run again for it.
  function writtenOn(surfaceId: string): SurfaceWriting {
    return get(surfacesStore)[surfaceId] ?? NOTHING_WRITTEN;
  }

  function write(surfaceId: string, change: (now: SurfaceWriting) => SurfaceWriting): void {
    const now = writtenOn(surfaceId);
    const next = change(now);
    if (next !== now) surfacesStore.set({ ...get(surfacesStore), [surfaceId]: next });
  }

  // Drafts are numbered as they are begun, across every kind, so that one
  // begun in another's place is told from it.
  let begun = 0;

  // One kind of draft. `held` reads the draft kept at a place, and `put`
  // keeps another there, or with null nothing.
  function drafts<Place extends string[], T extends Saved>(
    held: (...at: Place) => T | undefined,
    put: (next: T | null, ...at: Place) => void,
  ): Drafts<Place, T> {
    // Which draft is at each place, by the number it was begun with.
    const there = new Map<string, number>();
    const named = (at: Place): string => at.join("\n");
    function close(...at: Place): void {
      there.delete(named(at));
      if (held(...at) !== undefined) put(null, ...at);
    }
    function alter(at: Place, change: Partial<T>): void {
      const now = held(...at);
      if (now !== undefined) put({ ...now, ...change }, ...at);
    }
    return {
      open(...args): void {
        const at = args.slice(0, -1) as unknown as Place;
        there.set(named(at), ++begun);
        put(args.at(-1) as T, ...at);
      },
      change(...args): void {
        alter(args.slice(0, -1) as unknown as Place, args.at(-1) as Partial<T>);
      },
      close,
      send(...at): Answer<T> {
        const sent = there.get(named(at));
        alter(at, { saving: true, error: null } as Partial<T>);
        return (settle) => {
          const now = held(...at);
          if (sent === undefined || there.get(named(at)) !== sent || now === undefined) return false;
          const left = settle(now);
          if (left === null) close(...at);
          else put({ ...now, ...left, saving: false }, ...at);
          return true;
        };
      },
    };
  }

  // One kind of draft of which a surface holds many, by module or by note.
  function manyToASurface<T extends Saved>(
    kept: (now: SurfaceWriting) => Readonly<Record<string, T>>,
    keep: (now: SurfaceWriting, drafts: Readonly<Record<string, T>>) => SurfaceWriting,
  ): Drafts<[string, string], T> {
    return drafts(
      (surfaceId, key) => kept(writtenOn(surfaceId))[key],
      (next, surfaceId, key) =>
        write(surfaceId, (now) => keep(now, next === null ? without(kept(now), key) : { ...kept(now), [key]: next })),
    );
  }

  const entryEdits = drafts<[string], EntryEdit>(
    (entryId) => get(entriesStore)[entryId],
    (next, entryId) => {
      const all = get(entriesStore);
      entriesStore.set(next === null ? without(all, entryId) : { ...all, [entryId]: next });
    },
  );

  const additionOf = (sessionId: string, entryId: string): string => `${sessionId}\n${entryId}`;

  return {
    onSurface(surfaceId): SurfaceWriting {
      return surfaces.current[surfaceId] ?? NOTHING_WRITTEN;
    },
    say(surfaceId, said): void {
      write(surfaceId, (now) => {
        const next = { ...now, ...said };
        return next.error === now.error && next.librarySaved === now.librarySaved ? now : next;
      });
    },
    offerBack(surfaceId, removed): void {
      write(surfaceId, (now) => ({
        ...now,
        removed: [...now.removed.filter((other) => other.id !== removed.id), removed],
      }));
    },
    changeOffer(surfaceId, id, change): void {
      write(surfaceId, (now) => ({
        ...now,
        removed: change === null
          ? now.removed.filter((offer) => offer.id !== id)
          : now.removed.map((offer) => (offer.id === id ? { ...offer, ...change } : offer)),
      }));
    },
    edits: manyToASurface((now) => now.edits, (now, edits) => ({ ...now, edits })),
    notes: manyToASurface((now) => now.notes, (now, notes) => ({ ...now, notes })),
    rewordings: manyToASurface((now) => now.rewordings, (now, rewordings) => ({ ...now, rewordings })),
    titles: drafts(
      (surfaceId) => writtenOn(surfaceId).title ?? undefined,
      (title, surfaceId) => write(surfaceId, (now) => ({ ...now, title })),
    ),
    librarySaves: drafts(
      (surfaceId) => writtenOn(surfaceId).librarySave ?? undefined,
      (librarySave, surfaceId) => write(surfaceId, (now) => ({ ...now, librarySave })),
    ),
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
      ...entryEdits,
    },
    additionsFor(sessionId) {
      const prefix = additionOf(sessionId, "");
      return Object.entries(additions.current)
        .filter(([key]) => key.startsWith(prefix))
        .map(([key, addition]) => [key.slice(prefix.length), addition]);
    },
    addition(sessionId, entryId): Addition {
      return additions.current[additionOf(sessionId, entryId)] ?? NOT_ADDED;
    },
    writeAddition(sessionId, entryId, next): void {
      const all = get(additionsStore);
      const key = additionOf(sessionId, entryId);
      additionsStore.set(next === null ? without(all, key) : { ...all, [key]: next });
    },
  };
}
