// What the tests of the surfaces pane and the library page share: a surface
// and its modules as the gateway gives them, and a store that answers as the
// tests say while keeping what is being written as the real one does.

import { vi } from "vitest";
import { flushSync } from "svelte";
import { fromStore, writable } from "svelte/store";
import { ApiError } from "../api/error";
import type { SurfacesStore } from "../stores/surfaces";
import { createSurfaceDrafts } from "../stores/surface-drafts";
import type { ReadState } from "../stores/kept-read";
import type { LibraryEntrySummary } from "../protocol/LibraryEntrySummary";
import type { SurfaceResponse } from "../protocol/SurfaceResponse";
import type { SurfaceModuleView } from "../protocol/SurfaceModuleView";
import type { WriteSurfaceModuleResponse } from "../protocol/WriteSurfaceModuleResponse";

export const SURFACE_ID = "11111111-1111-4111-8111-111111111111";
export const SESSION_ID = "33333333-3333-4333-8333-333333333333";
export const MODULE_EDITOR = 'article textarea[aria-label="Module source, in Markdown"]';

export function module(id: string, source: string, position: number): SurfaceModuleView {
  return {
    id,
    kind: "document",
    position,
    source,
    revision: 0,
    updated_at: "2026-10-04T10:00:00Z",
    delivery: null,
    annotations: [],
  };
}

export function surface(modules: SurfaceModuleView[]): SurfaceResponse {
  return {
    id: SURFACE_ID,
    session_id: SESSION_ID,
    shape_only: false,
    title: "Planning",
    created_at: "2026-10-04T10:00:00Z",
    updated_at: "2026-10-04T10:00:00Z",
    modules,
  };
}

export function fakeStore(initial: SurfaceResponse) {
  // Reactive, as the real store's is: the pane re-reads it when it changes.
  const activeStore = writable<SurfaceResponse | null>(initial);
  const activeState = fromStore(activeStore);
  const store = {
    surfaces: [{ id: initial.id, title: initial.title, updated_at: initial.updated_at }],
    listRead: "read" as ReadState,
    selectedSurfaceId: initial.id,
    activeRead: "read" as ReadState,
    libraryRead: "read" as ReadState,
    get activeSurface() {
      return activeState.current;
    },
    setActive(next: SurfaceResponse | null) {
      activeStore.set(next);
    },
    library: [],
    // What is being written is the store's to keep, as in the real one.
    drafts: createSurfaceDrafts(),
    loadSurfaces: vi.fn(async () => {}),
    openSurface: vi.fn(async () => {}),
    closeSurface: vi.fn(),
    createSurface: vi.fn(async (_sessionId: string, title: string): Promise<SurfaceResponse> => ({
      ...initial,
      id: "made",
      title,
      modules: [],
    })),
    refreshLibrary: vi.fn(async (_known?: (entries: LibraryEntrySummary[]) => LibraryEntrySummary[]) => {}),
    saveToLibrary: vi.fn(async () => {}),
    // A write lands unless a test says otherwise, as the next revision of
    // the module it replaced or as a new one.
    writeModule: vi.fn(async (
      _surfaceId: string,
      moduleId: string | null,
      source: string,
      expectedRevision: number | null,
    ): Promise<WriteSurfaceModuleResponse> => written({
      ...module(moduleId ?? "appended", source, 0),
      revision: expectedRevision === null ? 0 : expectedRevision + 1,
    })),
    deleteModule: vi.fn(async (_surfaceId: string, _moduleId: string) => {}),
    restoreModule: vi.fn(async (_surfaceId: string, _moduleId: string) => {}),
    moveModule: vi.fn(async () => {}),
    annotate: vi.fn(async () => {}),
    updateAnnotation: vi.fn(async () => {}),
    removeAnnotation: vi.fn(async (_surfaceId: string, _annotationId: string) => {}),
    restoreAnnotation: vi.fn(async (_surfaceId: string, _annotationId: string) => {}),
    renameSurface: vi.fn(async () => {}),
    resolveAnnotation: vi.fn(async () => {}),
    stopListening: vi.fn(),
  };
  return store as typeof store & SurfacesStore;
}

export function button(label: string, within: ParentNode = document): HTMLButtonElement {
  const found = within.querySelector(`button[aria-label="${label}"]`) ??
    Array.from(within.querySelectorAll("button")).find(
      (candidate) => candidate.textContent?.trim() === label,
    );
  if (!(found instanceof HTMLButtonElement)) throw new Error(`no "${label}" button`);
  return found;
}

/** The answer to a module write that landed, leaving the module as given. */
export function written(module: SurfaceModuleView): WriteSurfaceModuleResponse {
  return { outcome: "written", module };
}

/** The answer to a module write refused because the module had changed, to what is given. */
export function stale(current: SurfaceModuleView): WriteSurfaceModuleResponse {
  return { outcome: "stale", current };
}

/** A change the gateway answered with a refusal, in its own words. */
export function refusal(message: string): ApiError {
  return new ApiError(409, "conflict", message);
}

export async function settled(): Promise<void> {
  await new Promise((resolve) => setTimeout(resolve, 0));
  flushSync();
}
