// Surfaces store — the session's work surfaces, the one currently open, and
// the shared library's catalogue.
//
// The store subscribes to the page’s signal channel on creation, so an open
// surface hears about changes whether or not the person
// reading it has a conversation selected. The surface_updated signal is only a
// signal (surface id + module id); the store refetches the surface, so content
// always comes from the authoritative read path, never from event payloads.
// Annotations — the notes the user and the agent hang on the same module —
// travel with the surface on that refetch, so an agent's note appears without a
// reload by the same route a module edit does. The library_updated signal
// refetches the shared catalogue the same way, so an entry saved by an agent
// or from another session is offered here without a reload.
//
// The open surface, session list and catalogue are kept as last read
// (`keptRead`, in `kept-read.ts`): a read that settles late never replaces a
// newer one, a view can tell a list that is empty from one that could not be
// read, and a read that failed is made again without anyone asking.
//
// What the person is writing on a surface and has not saved is kept beside
// them (`drafts`, in `surface-drafts.ts`): it is theirs, no read replaces it,
// and it outlives the pane that shows it.

import { fromStore, get, writable } from "svelte/store";
import type { SurfaceResponse } from "../protocol/SurfaceResponse";
import type { WriteSurfaceModuleResponse } from "../protocol/WriteSurfaceModuleResponse";
import type { SurfaceSummary } from "../protocol/SurfaceSummary";
import type { LibraryEntrySummary } from "../protocol/LibraryEntrySummary";
import type { ServerEvent } from "../types";
import * as surfacesApi from "../api/surfaces";
import { openSharedWorkSurfaceChannel } from "../api/work-surface";
import type { WorkSurfaceChannel } from "../api/work-surface";
import { keptRead } from "./kept-read";
import type { ReadState } from "./kept-read";
import { createSurfaceDrafts } from "./surface-drafts";
import type { SurfaceDrafts } from "./surface-drafts";

export interface SurfacesStore {
  readonly surfaces: SurfaceSummary[];
  /** Whether the session's surfaces are known, so an empty list can be told from an unread one. */
  readonly listRead: ReadState;
  /** The choice survives a failed first read, so the person can retry it. */
  readonly selectedSurfaceId: string | null;
  readonly activeSurface: SurfaceResponse | null;
  readonly activeRead: ReadState;
  /** The library's catalogue: names, descriptions and tags, never content. */
  readonly library: LibraryEntrySummary[];
  /** Whether the catalogue is known. */
  readonly libraryRead: ReadState;
  /** What the person is writing on surfaces and has not saved. */
  readonly drafts: SurfaceDrafts;
  // Read the session's surfaces and, unless only titles are wanted, the
  // catalogue. It resolves once each read has answered or failed, and never
  // rejects: `listRead` and `libraryRead` say what came of them. Calling it
  // again for the same session reads again, which is how a view retries.
  loadSurfaces(sessionId: string, options?: { titlesOnly?: boolean }): Promise<void>;
  // A view that just created a surface already has its contents.
  openSurface(surface: string | SurfaceResponse): Promise<void>;
  closeSurface(): void;
  // Create a surface for the session: blank, or seeded from a library entry.
  // The session's list becomes the one on show, if another's was, and the
  // new surface is listed there without being opened: only the requesting
  // view knows whether it is still there to open the result. The surface is
  // given back whatever has come on show meanwhile, since it was made, and
  // a view told nothing would have the person make a second.
  createSurface(
    sessionId: string,
    title: string,
    libraryEntryId?: string,
  ): Promise<SurfaceResponse>;
  // Reread the shared catalogue — the library page's own load, and the
  // answer to a library_updated signal. It resolves when the read has
  // answered or failed and never rejects: `libraryRead` says which.
  // `known` is a change just made to the catalogue, an entry as it was
  // saved say: it shows at once, and stays if the read cannot be made.
  refreshLibrary(known?: (entries: LibraryEntrySummary[]) => LibraryEntrySummary[]): Promise<void>;
  // Preserve a surface in the library. Opens nothing; the catalogue refreshes.
  saveToLibrary(
    surfaceId: string,
    name: string,
    description: string,
    tags?: string[],
  ): Promise<void>;
  // Write a module: append one (moduleId null), or replace one's source
  // against the revision the editor opened with. Resolves to the gateway's
  // own answer. A write that landed gives the module as it was written,
  // with the revision the write made: what the person goes on typing is
  // measured from that, whatever a later read of the surface shows or
  // fails to. A save refused because the module changed since the editor's
  // revision gives the module as it now stands — the caller shows that,
  // and a save naming the newer revision is the deliberate act of
  // replacing it.
  writeModule(
    surfaceId: string,
    moduleId: string | null,
    source: string,
    expectedRevision: number | null,
  ): Promise<WriteSurfaceModuleResponse>;
  // Remove a module and the notes on it; both survive in the surface's
  // history, which is where `restoreModule` puts them back from.
  deleteModule(surfaceId: string, moduleId: string): Promise<void>;
  // Put a deleted module back as it was: its source, its notes, its place.
  restoreModule(surfaceId: string, moduleId: string): Promise<void>;
  // Place a module at a position among the surface's modules (0 is first).
  moveModule(surfaceId: string, moduleId: string, position: number): Promise<void>;
  // Leave a note on one of the surface's modules — the only anchor there is.
  annotate(
    surfaceId: string,
    moduleId: string,
    body: string,
    tags?: string[],
  ): Promise<void>;
  // Reword a note in place; the annotation keeps its module and author.
  updateAnnotation(
    surfaceId: string,
    annotationId: string,
    body: string,
    tags?: string[],
  ): Promise<void>;
  removeAnnotation(surfaceId: string, annotationId: string): Promise<void>;
  // Put a removed note back on its module, which must still be there.
  restoreAnnotation(surfaceId: string, annotationId: string): Promise<void>;
  renameSurface(surfaceId: string, title: string): Promise<void>;
  resolveAnnotation(surfaceId: string, annotationId: string): Promise<void>;
  // Release this store’s subscription to the live channel, and stop trying
  // failed reads again.
  stopListening(): void;
}

export interface SurfacesStoreOptions {
  // Injectable factory for the live signal channel — overridden in tests.
  channelFactory?: () => WorkSurfaceChannel;
}

export function createSurfacesStore(options?: SurfacesStoreOptions): SurfacesStore {
  const selection = writable<string | null>(null);
  const selected = fromStore(selection);
  const active = keptRead<SurfaceResponse | null>(null);
  const list = keptRead<SurfaceSummary[]>([]);
  const catalogue = keptRead<LibraryEntrySummary[]>([]);
  const drafts = createSurfaceDrafts();

  let currentSessionId: string | null = null;

  // A retry and every outstanding answer belong to just one selection.
  function select(id: string | null): void {
    if (id === get(selection)) return;
    active.reset();
    selection.set(id);
  }

  // Make `sessionId` the session whose surfaces are on show. A switch
  // closes the previous session's surface — the pane must never leave
  // another session's surface visible and writable — and empties the list
  // until the new session's has been read.
  function turnTo(sessionId: string): void {
    if (currentSessionId === sessionId) return;
    select(null);
    currentSessionId = sessionId;
    list.reset();
  }

  // A write can finish after the person has moved on. Never let its
  // reread replace the new selection or cancel that selection's retry.
  async function refreshActive(surfaceId: string): Promise<void> {
    if (surfaceId !== get(selection)) return;
    await active.read(async () => {
      const surface = await surfacesApi.getSurface(surfaceId);
      if (surface.id !== surfaceId || (currentSessionId !== null && surface.session_id !== currentSessionId)) {
        throw new Error("The reply did not contain the selected surface.");
      }
      return surface;
    });
  }

  // Read the list of the session on show; a session that is not on show has
  // no list here to refresh. `known` is a change just made to that list,
  // shown at once. Never rejects: `listRead` says what came of the read.
  async function refreshList(
    sessionId: string,
    known?: (rows: SurfaceSummary[]) => SurfaceSummary[],
  ): Promise<void> {
    if (sessionId !== currentSessionId) return;
    await list.read(async () => (await surfacesApi.listSurfaces(sessionId)).surfaces, known);
  }

  async function refreshLibrary(
    known?: (entries: LibraryEntrySummary[]) => LibraryEntrySummary[],
  ): Promise<void> {
    await catalogue.read(async () => (await surfacesApi.listLibrary()).entries, known);
  }

  // Signals were missed, and one of them may have been the only word of a
  // change to the open surface, its session's list or the shared catalogue.
  function rereadAll(): void {
    const id = get(selection);
    if (id) void refreshActive(id);
    if (currentSessionId) void refreshList(currentSessionId);
    void refreshLibrary();
  }

  // Keep surfaces live whenever the store is in use.
  function handleSignal(event: ServerEvent): void {
    if (event.type === "lagged") {
      // The server dropped signals.
      rereadAll();
      return;
    }
    if (event.type === "library_updated") {
      // The catalogue is shared: whoever saved or removed an entry, the
      // picker offering it must show the library as it now is.
      void refreshLibrary();
      return;
    }
    if (event.type !== "surface_updated") return;
    // Refetch rather than patch: the event carries identity, not content.
    void refreshActive(event.surface_id);
    if (currentSessionId) void refreshList(currentSessionId);
  }

  const channel = (options?.channelFactory ?? openSharedWorkSurfaceChannel)();
  channel.onSignal(handleSignal);
  // Nothing was heard while the connection was down. The list is read
  // again with the open surface, since reply cards name surfaces by it
  // whether or not the pane is open.
  channel.onReconnect(rereadAll);

  return {
    get surfaces() {
      return list.current;
    },
    get listRead() {
      return list.state;
    },
    get selectedSurfaceId() {
      return selected.current;
    },
    get activeRead() {
      return active.state;
    },
    get activeSurface() {
      return active.current;
    },
    get library() {
      return catalogue.current;
    },
    get libraryRead() {
      return catalogue.state;
    },
    drafts,

    async loadSurfaces(sessionId: string, options?: { titlesOnly?: boolean }): Promise<void> {
      turnTo(sessionId);
      // Neither read waits on the other: a list that cannot be read still
      // leaves the catalogue to start a surface from. The library is
      // shared, one catalogue whichever session is open.
      const reads = [refreshList(sessionId)];
      if (!options?.titlesOnly) reads.push(refreshLibrary());
      await Promise.all(reads);
    },

    async openSurface(surface): Promise<void> {
      if (typeof surface === "string") {
        select(surface);
        await refreshActive(surface);
      } else {
        if (currentSessionId !== null && surface.session_id !== currentSessionId) return;
        select(surface.id);
        await active.read(async () => surface);
      }
    },

    closeSurface(): void {
      select(null);
    },

    async createSurface(
      sessionId: string,
      title: string,
      libraryEntryId?: string,
    ): Promise<SurfaceResponse> {
      // The list on show is the session's the surface is made for. It may
      // be none yet (the library page of a reloaded tab) or another's (the
      // library reached again through the browser's history, with no
      // session open): the new row needs its own session's list.
      turnTo(sessionId);
      const surface = await surfacesApi.createSurface(sessionId, title, libraryEntryId);
      // Once creation succeeds a retry would make a second copy, so the
      // confirmed row goes into the list at once, whatever comes of reading
      // the list again: a read begun before the surface existed and
      // settling afterwards cannot take the row out.
      const withCreated = (rows: SurfaceSummary[]): SurfaceSummary[] => {
        const { id, title, updated_at } = surface;
        return rows.some((row) => row.id === id) ? rows : [...rows, { id, title, updated_at }];
      };
      // Another session may be on show by now. The row is then not its
      // list's to hold, and the surface is in its own session's list when
      // that is read.
      await refreshList(sessionId, withCreated);
      return surface;
    },

    refreshLibrary,

    async saveToLibrary(surfaceId, name, description, tags = []): Promise<void> {
      await surfacesApi.saveSurfaceToLibrary(surfaceId, { name, description, tags });
      await refreshLibrary();
    },

    async writeModule(
      surfaceId: string,
      moduleId: string | null,
      source: string,
      expectedRevision: number | null,
    ): Promise<WriteSurfaceModuleResponse> {
      const response = await surfacesApi.writeSurfaceModule(surfaceId, {
        module_id: moduleId ?? undefined,
        source,
        expected_revision: expectedRevision ?? undefined,
      });
      // Either way the surface is refetched: a landed write for its own
      // change, a refused one for the change it was refused over.
      await refreshActive(surfaceId);
      return response;
    },

    async deleteModule(surfaceId: string, moduleId: string): Promise<void> {
      await surfacesApi.deleteSurfaceModule(surfaceId, moduleId);
      await refreshActive(surfaceId);
    },

    async restoreModule(surfaceId: string, moduleId: string): Promise<void> {
      await surfacesApi.restoreSurfaceModule(surfaceId, moduleId);
      await refreshActive(surfaceId);
    },

    async moveModule(surfaceId: string, moduleId: string, position: number): Promise<void> {
      await surfacesApi.moveSurfaceModule(surfaceId, moduleId, position);
      await refreshActive(surfaceId);
    },

    async annotate(
      surfaceId: string,
      moduleId: string,
      body: string,
      tags: string[] = [],
    ): Promise<void> {
      await surfacesApi.createSurfaceAnnotation(surfaceId, {
        module_id: moduleId,
        body,
        tags,
      });
      // The note comes back through the same read path as everything else
      // on the surface — the response body is a receipt, not the source.
      await refreshActive(surfaceId);
    },

    async updateAnnotation(
      surfaceId: string,
      annotationId: string,
      body: string,
      tags: string[] = [],
    ): Promise<void> {
      await surfacesApi.updateSurfaceAnnotation(annotationId, { body, tags });
      await refreshActive(surfaceId);
    },

    async removeAnnotation(
      surfaceId: string,
      annotationId: string,
    ): Promise<void> {
      await surfacesApi.deleteSurfaceAnnotation(annotationId);
      await refreshActive(surfaceId);
    },

    async restoreAnnotation(surfaceId: string, annotationId: string): Promise<void> {
      await surfacesApi.restoreSurfaceAnnotation(surfaceId, annotationId);
      await refreshActive(surfaceId);
    },

    async renameSurface(surfaceId, title): Promise<void> {
      await surfacesApi.renameSurface(surfaceId, title);
      await refreshActive(surfaceId);
      if (currentSessionId) await refreshList(currentSessionId);
    },

    async resolveAnnotation(surfaceId, annotationId): Promise<void> {
      await surfacesApi.resolveSurfaceAnnotation(surfaceId, annotationId);
      await refreshActive(surfaceId);
    },

    stopListening(): void {
      channel.close();
      active.release();
      list.release();
      catalogue.release();
    },
  };
}
