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
// The session's list and the catalogue are each kept as their latest read
// (`keptRead`): a read that settles late never replaces a newer one, a view
// can tell a list that is empty from one that could not be read, and a read
// that failed is made again without anyone asking.

import { fromStore, writable } from "svelte/store";
import type { SurfaceResponse } from "../protocol/SurfaceResponse";
import type { SurfaceModuleView } from "../protocol/SurfaceModuleView";
import type { SurfaceSummary } from "../protocol/SurfaceSummary";
import type { LibraryEntrySummary } from "../protocol/LibraryEntrySummary";
import type { ServerEvent } from "../types";
import * as surfacesApi from "../api/surfaces";
import { ApiError } from "../api/error";
import { openSharedWorkSurfaceChannel } from "../api/work-surface";
import type { WorkSurfaceChannel } from "../api/work-surface";

/**
 * Whether something the views show is known: `pending` until its first read
 * answers, `failed` when that read failed and nothing is known of it, and
 * `read` once one has answered. A later read that fails leaves it `read`,
 * showing what was last read.
 */
export type ReadState = "pending" | "read" | "failed";

export interface SurfacesStore {
  readonly surfaces: SurfaceSummary[];
  /** Whether the session's surfaces are known, so an empty list can be told from an unread one. */
  readonly listRead: ReadState;
  readonly activeSurface: SurfaceResponse | null;
  /** The library's catalogue: names, descriptions and tags, never content. */
  readonly library: LibraryEntrySummary[];
  /** Whether the catalogue is known. */
  readonly libraryRead: ReadState;
  // Read the session's surfaces and, unless only titles are wanted, the
  // catalogue. It resolves once each read has answered or failed, and never
  // rejects: `listRead` and `libraryRead` say what came of them. Calling it
  // again for the same session reads again, which is how a view retries.
  loadSurfaces(sessionId: string, options?: { titlesOnly?: boolean }): Promise<void>;
  openSurface(surfaceId: string): Promise<void>;
  closeSurface(): void;
  // Create a surface for the session: blank, or seeded from a library entry.
  // Resolves to the surface, or null when the session was left meanwhile.
  createSurface(
    sessionId: string,
    title: string,
    libraryEntryId?: string,
  ): Promise<SurfaceResponse | null>;
  // Reread the shared catalogue — the library page's own load, and the
  // answer to a library_updated signal. Rejects when the read fails.
  refreshLibrary(): Promise<void>;
  // Preserve a surface in the library. Opens nothing; the catalogue refreshes.
  saveToLibrary(
    surfaceId: string,
    name: string,
    description: string,
    tags?: string[],
  ): Promise<void>;
  // Write a module: append one (moduleId null), or replace one's source
  // against the revision the editor opened with. Resolves to null when the
  // write landed, or to the module as it now stands when the save was
  // refused because the module changed since that revision — the caller
  // shows that, and a save naming the newer revision is the deliberate act
  // of replacing it.
  writeModule(
    surfaceId: string,
    moduleId: string | null,
    source: string,
    expectedRevision: number | null,
  ): Promise<SurfaceModuleView | null>;
  // Remove a module and the notes on it; both survive in the surface's history.
  deleteModule(surfaceId: string, moduleId: string): Promise<void>;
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

// How long after a failed read the next is made: doubling from the first to
// the last, as the signal channel's own reconnection does.
const RETRY_BASE_MS = 1_000;
const RETRY_MAX_MS = 30_000;

// A failure that may pass: the gateway could not be reached, or said the
// fault was its own or that it was busy. A request it refused for what it
// asked would be refused again.
function mayPass(error: unknown): boolean {
  return !(error instanceof ApiError) || error.status >= 500 || error.status === 429;
}

/**
 * One thing the views show, kept as its latest read. `show` installs a
 * read's answer. Answers are installed in the order their reads began, so
 * one that settles late never replaces a newer one. `state` says whether
 * anything is known yet. A read that fails for a reason that may pass is
 * made again, at a lengthening interval, until one succeeds or `reset` says
 * that what is being read has changed.
 */
function keptRead<T>(show: (value: T) => void) {
  const stateStore = writable<ReadState>("pending");
  const state = fromStore(stateStore);
  // Counts what is being read, so a read begun for the last subject is dropped.
  let subject = 0;
  let begun = 0;
  let shown = 0;
  let retryTimer: ReturnType<typeof setTimeout> | undefined;
  let retryDelay = RETRY_BASE_MS;
  // Set once nobody is left to show a read to: nothing is tried again.
  let released = false;

  function stopRetrying(): void {
    clearTimeout(retryTimer);
    retryTimer = undefined;
    retryDelay = RETRY_BASE_MS;
  }

  // Make a read by `ask`. `otherwise` is what to show if it fails:
  // something known by another route, which takes this read's place in the
  // order. Rejects with the read's failure either way.
  async function read(ask: () => Promise<T>, otherwise?: () => T): Promise<void> {
    const asked = subject;
    const turn = ++begun;
    const install = (value: T): boolean => {
      if (asked !== subject || turn < shown) return false;
      shown = turn;
      show(value);
      return true;
    };
    let value: T;
    try {
      value = await ask();
    } catch (error) {
      if (asked === subject && turn >= shown) {
        if (otherwise) install(otherwise());
        if (state.current !== "read") stateStore.set("failed");
        if (!released && mayPass(error) && retryTimer === undefined) {
          retryTimer = setTimeout(() => {
            retryTimer = undefined;
            // A retry that fails arranges the next; its failure is already shown.
            void read(ask).catch(() => {});
          }, retryDelay);
          retryDelay = Math.min(retryDelay * 2, RETRY_MAX_MS);
        }
      }
      throw error;
    }
    if (install(value)) {
      stateStore.set("read");
      stopRetrying();
    }
  }

  return {
    state,
    read,
    // What is being read has changed: nothing is known of the new subject
    // yet, and whatever was begun or arranged for the last one is dropped.
    reset(): void {
      subject++;
      stopRetrying();
      stateStore.set("pending");
    },
    release(): void {
      released = true;
      stopRetrying();
    },
  };
}

export function createSurfacesStore(options?: SurfacesStoreOptions): SurfacesStore {
  const surfacesStore = writable<SurfaceSummary[]>([]);
  const activeSurfaceStore = writable<SurfaceResponse | null>(null);
  const libraryStore = writable<LibraryEntrySummary[]>([]);
  const surfacesState = fromStore(surfacesStore);
  const activeSurfaceState = fromStore(activeSurfaceStore);
  const libraryState = fromStore(libraryStore);
  const list = keptRead<SurfaceSummary[]>((rows) => surfacesStore.set(rows));
  const catalogue = keptRead<LibraryEntrySummary[]>((entries) => libraryStore.set(entries));

  let currentSessionId: string | null = null;

  // Make `sessionId` the session whose surfaces are on show. A switch
  // closes the previous session's surface — the pane must never leave
  // another session's surface visible and writable — and empties the list
  // until the new session's has been read.
  function turnTo(sessionId: string): void {
    if (currentSessionId === sessionId) return;
    if (currentSessionId !== null) {
      activeSurfaceStore.set(null);
      surfacesStore.set([]);
    }
    currentSessionId = sessionId;
    list.reset();
  }

  // The surface read is checked against the session current when it
  // settles, not when it started: a read that outlives a session switch
  // must never reinstate the previous session's surface.
  async function refreshActive(surfaceId: string): Promise<void> {
    const surface = await surfacesApi.getSurface(surfaceId);
    if (currentSessionId !== null && surface.session_id !== currentSessionId) return;
    activeSurfaceStore.set(surface);
  }

  // Read the list of the session on show; a session that is not on show has
  // no list here to refresh. `otherwise` is what the list is taken to be if
  // the read fails.
  async function refreshList(
    sessionId: string,
    otherwise?: () => SurfaceSummary[],
  ): Promise<void> {
    if (sessionId !== currentSessionId) return;
    await list.read(async () => (await surfacesApi.listSurfaces(sessionId)).surfaces, otherwise);
  }

  async function refreshLibrary(): Promise<void> {
    await catalogue.read(async () => (await surfacesApi.listLibrary()).entries);
  }

  // Signals were missed, and one of them may have been the only word of a
  // change to the open surface, its session's list or the shared catalogue.
  function rereadAll(): void {
    const active = activeSurfaceState.current;
    if (active) void refreshActive(active.id).catch(() => {});
    if (currentSessionId) void refreshList(currentSessionId).catch(() => {});
    void refreshLibrary().catch(() => {});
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
      void refreshLibrary().catch(() => {});
      return;
    }
    if (event.type !== "surface_updated") return;
    // Refetch rather than patch: the event carries identity, not content.
    const active = activeSurfaceState.current;
    if (active && active.id === event.surface_id) {
      void refreshActive(active.id).catch(() => {
        // A failed refresh leaves the last-known surface; the next signal or
        // manual open retries.
      });
    }
    if (currentSessionId) {
      void refreshList(currentSessionId).catch(() => {});
    }
  }

  const channel = (options?.channelFactory ?? openSharedWorkSurfaceChannel)();
  channel.onSignal(handleSignal);
  // Nothing was heard while the connection was down. The list is read
  // again with the open surface, since reply cards name surfaces by it
  // whether or not the pane is open.
  channel.onReconnect(rereadAll);

  return {
    get surfaces() {
      return surfacesState.current;
    },
    get listRead() {
      return list.state.current;
    },
    get activeSurface() {
      return activeSurfaceState.current;
    },
    get library() {
      return libraryState.current;
    },
    get libraryRead() {
      return catalogue.state.current;
    },

    async loadSurfaces(sessionId: string, options?: { titlesOnly?: boolean }): Promise<void> {
      turnTo(sessionId);
      // Neither read waits on the other: a list that cannot be read still
      // leaves the catalogue to start a surface from. The library is
      // shared, one catalogue whichever session is open.
      const reads = [refreshList(sessionId)];
      if (!options?.titlesOnly) reads.push(refreshLibrary());
      await Promise.allSettled(reads);
    },

    async openSurface(surfaceId: string): Promise<void> {
      await refreshActive(surfaceId);
    },

    closeSurface(): void {
      activeSurfaceStore.set(null);
    },

    async createSurface(
      sessionId: string,
      title: string,
      libraryEntryId?: string,
    ): Promise<SurfaceResponse | null> {
      // A session that has not listed its surfaces yet (the library page
      // reached straight from a conversation) becomes the current one: the
      // surface it just gained is the one to show.
      if (currentSessionId === null) turnTo(sessionId);
      const surface = await surfacesApi.createSurface(sessionId, title, libraryEntryId);
      // Once creation succeeds a retry would make a second copy. If the
      // list cannot be read, the confirmed row stands in for that read, in
      // its place among the reads: one begun before the surface existed and
      // settling afterwards cannot take the row out again.
      const withCreated = (): SurfaceSummary[] => {
        const rows = surfacesState.current;
        const { id, title, updated_at } = surface;
        return rows.some((row) => row.id === id) ? rows : [...rows, { id, title, updated_at }];
      };
      try {
        await refreshList(sessionId, withCreated);
      } catch (err) {
        if (sessionId !== currentSessionId) return null;
        console.error("Failed to refresh the surface list after creation", err);
      }
      if (sessionId !== currentSessionId) return null;
      activeSurfaceStore.set(surface);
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
    ): Promise<SurfaceModuleView | null> {
      const response = await surfacesApi.writeSurfaceModule(surfaceId, {
        module_id: moduleId ?? undefined,
        source,
        expected_revision: expectedRevision ?? undefined,
      });
      // Either way the surface is refetched: a landed write for its own
      // change, a refused one for the change it was refused over.
      await refreshActive(surfaceId);
      return response.outcome === "stale" ? response.current : null;
    },

    async deleteModule(surfaceId: string, moduleId: string): Promise<void> {
      await surfacesApi.deleteSurfaceModule(surfaceId, moduleId);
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
      list.release();
      catalogue.release();
    },
  };
}
