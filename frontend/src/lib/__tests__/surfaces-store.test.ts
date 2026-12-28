// Surfaces store — list/open behaviour and the live-refresh contract: a
// surface_updated signal is a signal only, answered by refetching the surface
// through the authoritative read path.
//
// Signals are delivered the way the product delivers them — through the
// work-surface channel the store opens for itself. The store exposes no
// direct event entry point, so a test cannot reach past the wiring: if the
// store stopped subscribing, every live test here would fail.

import { describe, it, expect, vi, beforeEach, onTestFinished } from "vitest";
import { createSurfacesStore } from "../stores/surfaces";
import type { WorkSurfaceChannel } from "../api/work-surface";
import type { ServerEvent } from "../types";

// A stand-in for the server end of the work-surface channel: whatever the
// store subscribed with is what `emit` pushes into.
function fakeChannel(): WorkSurfaceChannel & { emit(event: unknown): void; reconnect(): void } {
  const handlers: ((event: ServerEvent) => void)[] = [];
  const reconnectHandlers: (() => void)[] = [];
  return {
    onSignal(handler) {
      handlers.push(handler);
    },
    close() {},
    emit(event: unknown) {
      for (const handler of handlers) handler(event as ServerEvent);
    },
    onReconnect(handler) {
      reconnectHandlers.push(handler);
    },
    reconnect() {
      for (const handler of reconnectHandlers) handler();
    },
  };
}

const SURFACE_ID = "11111111-1111-4111-8111-111111111111";
const MODULE_ID = "22222222-2222-4222-8222-222222222222";
const SESSION_ID = "33333333-3333-4333-8333-333333333333";
const OTHER_SESSION_ID = "66666666-6666-4666-8666-666666666666";
const ANNOTATION_ID = "44444444-4444-4444-8444-444444444444";

function jsonResponse(body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { "Content-Type": "application/json" },
  });
}

function annotationBody(body: string, author: string) {
  return {
    id: ANNOTATION_ID,
    module_id: MODULE_ID,
    body,
    tags: ["question"],
    author,
    created_at: "2026-08-28T00:00:00Z",
    updated_at: "2026-08-28T00:00:00Z",
  };
}

function surfaceBody(source: string, annotations: unknown[] = []) {
  return {
    id: SURFACE_ID,
    session_id: SESSION_ID,
    title: "Planning",
    created_at: "2026-08-28T00:00:00Z",
    updated_at: "2026-08-28T00:00:00Z",
    modules: [
      {
        id: MODULE_ID,
        kind: "document",
        position: 0,
        source,
        revision: 0,
        updated_at: "2026-08-28T00:00:00Z",
        annotations,
      },
    ],
  };
}

const listBody = {
  surfaces: [
    { id: SURFACE_ID, title: "Planning", updated_at: "2026-08-28T00:00:00Z" },
  ],
};

const ENTRY_ID = "44444444-4444-4444-8444-444444444444";

const libraryBody = {
  entries: [
    {
      id: ENTRY_ID,
      name: "Standup",
      description: "Daily standup notes — use at the start of a working day.",
      tags: ["standup"],
      created_at: "2026-08-28T00:00:00Z",
      updated_at: "2026-08-28T00:00:00Z",
    },
  ],
};

const otherListBody = {
  surfaces: [
    { id: "77777777-7777-4777-8777-777777777777", title: "Other planning", updated_at: "2026-08-28T00:00:00Z" },
  ],
};

function requestBody(call: unknown[]): Record<string, unknown> {
  const init = call[1] as RequestInit;
  return JSON.parse(init.body as string) as Record<string, unknown>;
}

describe("surfaces store", () => {
  beforeEach(() => {
    vi.restoreAllMocks();
  });

  it("loads titles without the library and clears them immediately on switching sessions", async () => {
    const fetchMock = vi.fn()
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(jsonResponse(otherListBody));
    vi.stubGlobal("fetch", fetchMock);
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.loadSurfaces(SESSION_ID, { titlesOnly: true });
    expect(store.surfaces[0].title).toBe("Planning");
    const switching = store.loadSurfaces(OTHER_SESSION_ID, { titlesOnly: true });
    expect(store.surfaces).toEqual([]);
    await switching;
    expect(store.surfaces[0].title).toBe("Other planning");
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("keeps what is being written on a surface through a switch of session and back", async () => {
    vi.stubGlobal("fetch", vi.fn()
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(jsonResponse(otherListBody))
      .mockResolvedValueOnce(jsonResponse(listBody)));
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.loadSurfaces(SESSION_ID, { titlesOnly: true });
    store.drafts.notes.open(SURFACE_ID, MODULE_ID, { text: "Half a note", saving: false, error: null });
    store.drafts.writeNewSurface(SESSION_ID, { open: true, title: "Half a title" });

    await store.loadSurfaces(OTHER_SESSION_ID, { titlesOnly: true });
    await store.loadSurfaces(SESSION_ID, { titlesOnly: true });

    expect(store.drafts.onSurface(SURFACE_ID).notes[MODULE_ID]?.text).toBe("Half a note");
    expect(store.drafts.newSurface(SESSION_ID).title).toBe("Half a title");
  });

  it("keeps a newer list when the initial card titles arrive late", async () => {
    const first = Promise.withResolvers<Response>();
    vi.stubGlobal("fetch", vi.fn()
      .mockReturnValueOnce(first.promise)
      .mockResolvedValueOnce(jsonResponse(listBody)));
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    const initial = store.loadSurfaces(SESSION_ID, { titlesOnly: true });
    await store.loadSurfaces(SESSION_ID, { titlesOnly: true });
    first.resolve(jsonResponse({ surfaces: [] }));
    await initial;
    expect(store.surfaces[0].title).toBe("Planning");
  });

  it("loads the session's surfaces and the library, and opens one", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(jsonResponse(libraryBody))
      .mockResolvedValueOnce(jsonResponse(surfaceBody("# Hello")));
    vi.stubGlobal("fetch", fetchMock);

    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.loadSurfaces(SESSION_ID);
    expect(store.surfaces).toHaveLength(1);
    expect(store.surfaces[0].title).toBe("Planning");
    expect(store.library.map((entry) => entry.name)).toEqual(["Standup"]);

    await store.openSurface(SURFACE_ID);
    expect(store.activeSurface?.modules[0].source).toBe("# Hello");
    expect(fetchMock).toHaveBeenCalledWith(
      `/api/sessions/${SESSION_ID}/surfaces`,
      expect.anything(),
    );
    expect(fetchMock).toHaveBeenCalledWith("/api/surface-library", expect.anything());
  });

  it("closes the previous session's surface on a session switch and ignores its late responses", async () => {
    let resolvePreviousLibrary: (response: Response) => void;
    let libraryRequests = 0;
    const previousLibrary = new Promise<Response>((resolve) => {
      resolvePreviousLibrary = resolve;
    });
    const fetchMock = vi.fn((url: string) => {
      if (url === `/api/sessions/${SESSION_ID}/surfaces`) {
        return Promise.resolve(jsonResponse(listBody));
      }
      if (url === `/api/surfaces/${SURFACE_ID}`) {
        return Promise.resolve(jsonResponse(surfaceBody("# Mine")));
      }
      if (url === `/api/sessions/${OTHER_SESSION_ID}/surfaces`) {
        return Promise.resolve(jsonResponse(otherListBody));
      }
      if (url === "/api/surface-library") {
        libraryRequests += 1;
        return libraryRequests === 2
          ? previousLibrary
          : Promise.resolve(jsonResponse(libraryBody));
      }
      throw new Error(`unexpected request: ${url}`);
    });
    vi.stubGlobal("fetch", fetchMock);

    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.loadSurfaces(SESSION_ID);
    await store.openSurface(SURFACE_ID);
    expect(store.activeSurface?.id).toBe(SURFACE_ID);
    const previousLoad = store.loadSurfaces(SESSION_ID);
    await vi.waitFor(() => expect(libraryRequests).toBe(2));

    const currentLoad = store.loadSurfaces(OTHER_SESSION_ID);
    // The other session's surface is never left open and writable.
    expect(store.activeSurface).toBeNull();
    await currentLoad;
    expect(store.surfaces.map((surface) => surface.title)).toEqual(["Other planning"]);

    resolvePreviousLibrary!(jsonResponse(libraryBody));
    await previousLoad;
    expect(store.surfaces.map((surface) => surface.title)).toEqual(["Other planning"]);
  });

  it("refetches the open surface when its surface_updated signal arrives", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(jsonResponse(libraryBody))
      .mockResolvedValueOnce(jsonResponse(surfaceBody("before")))
      // The event answers with a refetch of the surface and the list.
      .mockResolvedValueOnce(jsonResponse(surfaceBody("after")))
      .mockResolvedValueOnce(jsonResponse(listBody));
    vi.stubGlobal("fetch", fetchMock);

    const channel = fakeChannel();
    const store = createSurfacesStore({ channelFactory: () => channel });
    await store.loadSurfaces(SESSION_ID);
    await store.openSurface(SURFACE_ID);
    expect(store.activeSurface?.modules[0].source).toBe("before");

    channel.emit({
      type: "surface_updated",
      surface_id: SURFACE_ID,
      module_id: MODULE_ID,
    });
    await vi.waitFor(() => {
      expect(store.activeSurface?.modules[0].source).toBe("after");
    });
  });

  it("refetches the open surface after reconnecting, even when no surface signal arrived", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(jsonResponse(libraryBody))
      .mockResolvedValueOnce(jsonResponse(surfaceBody("before disconnect")))
      // Reconnecting reads the surface, the list and the catalogue again.
      .mockResolvedValueOnce(jsonResponse(surfaceBody("written while disconnected")))
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(jsonResponse(libraryBody));
    vi.stubGlobal("fetch", fetchMock);

    const channel = fakeChannel();
    const store = createSurfacesStore({ channelFactory: () => channel });
    await store.loadSurfaces(SESSION_ID);
    await store.openSurface(SURFACE_ID);

    channel.reconnect();
    await vi.waitFor(() => {
      expect(store.activeSurface?.modules[0].source).toBe("written while disconnected");
    });
  });

  it.each(["reconnect", "lagged", "surface_updated", "rename"])(
    "retries the open surface independently of its list after %s", async (trigger) => {
      vi.useFakeTimers();
      onTestFinished(() => { vi.useRealTimers(); });
      let unavailable = false;
      let revised = false;
      let writes = 0;
      vi.stubGlobal("fetch", vi.fn(async (url: string, init?: RequestInit) => {
        const title = revised ? "Revised" : "Plan";
        if (init?.method === "POST") {
          writes++;
          return jsonResponse({ ...surfaceBody("New"), title });
        }
        if (unavailable && (trigger !== "rename" || url === `/api/surfaces/${SURFACE_ID}`)) {
          return new Response("Unavailable", { status: 503 });
        }
        if (url === "/api/surface-library") return jsonResponse(libraryBody);
        if (url === `/api/sessions/${SESSION_ID}/surfaces`) {
          return jsonResponse({ surfaces: [{ ...listBody.surfaces[0], title }] });
        }
        return jsonResponse({ ...surfaceBody(revised ? "New" : "Original"), title });
      }));
      const channel = fakeChannel();
      const store = createSurfacesStore({ channelFactory: () => channel });
      onTestFinished(() => store.stopListening());
      await store.loadSurfaces(SESSION_ID);
      await store.openSurface(SURFACE_ID);
      revised = unavailable = true;
      if (trigger === "reconnect") channel.reconnect();
      else if (trigger === "rename") await store.renameSurface(SURFACE_ID, "Revised");
      else channel.emit({ type: trigger, surface_id: SURFACE_ID });
      await vi.waitFor(() => expect(store.activeRead).toBe("failed"));
      expect(store.activeSurface?.title).toBe("Plan");
      expect(store.activeSurface?.modules[0].source).toBe("Original");
      if (trigger === "reconnect" || trigger === "lagged") {
        expect([store.listRead, store.libraryRead]).toEqual(["failed", "failed"]);
      }
      unavailable = false;
      await vi.advanceTimersByTimeAsync(1000);
      await vi.waitFor(() => expect(store.activeRead).toBe("read"));
      expect([store.listRead, store.libraryRead]).toEqual(["read", "read"]);
      expect(store.surfaces[0].title).toBe("Revised");
      expect(store.activeSurface?.title).toBe("Revised");
      expect(store.activeSurface?.modules[0].source).toBe("New");
      expect(writes).toBe(trigger === "rename" ? 1 : 0);
    },
  );

  it.each(["close", "switch surface", "switch session", "release"])(
    "stops a failed surface read on %s", async (action) => {
      vi.useFakeTimers();
      onTestFinished(() => { vi.useRealTimers(); });
      const fetchMock = vi.fn(async (url: string) => {
        if (url === `/api/surfaces/${SURFACE_ID}`) return new Response("Unavailable", { status: 503 });
        if (url.includes("/sessions/")) return jsonResponse(otherListBody);
        return jsonResponse({ ...surfaceBody("Other"), id: "other" });
      });
      vi.stubGlobal("fetch", fetchMock);
      const store = createSurfacesStore({ channelFactory: fakeChannel });
      await store.openSurface(SURFACE_ID);
      expect(store.activeRead).toBe("failed");
      if (action === "close") store.closeSurface();
      if (action === "switch surface") await store.openSurface("other");
      if (action === "switch session") await store.loadSurfaces(OTHER_SESSION_ID, { titlesOnly: true });
      if (action === "release") store.stopListening();
      fetchMock.mockClear();
      await vi.advanceTimersByTimeAsync(30000);
      expect(fetchMock).not.toHaveBeenCalled();
      expect(store.activeSurface?.id ?? null).toBe(action === "switch surface" ? "other" : null);
    },
  );

  it("keeps the latest open surface when an older read answers late", async () => {
    const older = Promise.withResolvers<Response>();
    vi.stubGlobal("fetch", vi.fn().mockReturnValueOnce(older.promise)
      .mockResolvedValueOnce(jsonResponse(surfaceBody("Current"))));
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    const earlier = store.openSurface(SURFACE_ID);
    await store.openSurface(SURFACE_ID);
    older.resolve(jsonResponse(surfaceBody("Earlier")));
    await earlier;
    expect(store.activeSurface?.modules[0].source).toBe("Current");
  });

  it("shows an agent's note on its module after the signal, without a reload", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(jsonResponse(libraryBody))
      .mockResolvedValueOnce(jsonResponse(surfaceBody("# Draft")))
      // The signal answers with a refetch: the note the agent left arrives
      // on the module it names, through the authoritative read path.
      .mockResolvedValueOnce(
        jsonResponse(
          surfaceBody("# Draft", [
            annotationBody("this claim needs a source", "assistant"),
          ]),
        ),
      )
      .mockResolvedValueOnce(jsonResponse(listBody));
    vi.stubGlobal("fetch", fetchMock);

    const channel = fakeChannel();
    const store = createSurfacesStore({ channelFactory: () => channel });
    await store.loadSurfaces(SESSION_ID);
    await store.openSurface(SURFACE_ID);
    expect(store.activeSurface?.modules[0].annotations).toEqual([]);

    channel.emit({
      type: "surface_updated",
      surface_id: SURFACE_ID,
      module_id: MODULE_ID,
      // A payload the store must never render: content comes from the
      // refetch, so nothing shaped like this may reach the surface.
      body: "words smuggled on the event",
    });

    await vi.waitFor(() => {
      expect(store.activeSurface?.modules[0].annotations).toHaveLength(1);
    });
    const note = store.activeSurface!.modules[0].annotations[0];
    expect(note.body).toBe("this claim needs a source");
    expect(note.author).toBe("assistant");
    expect(note.module_id).toBe(MODULE_ID);
    expect(JSON.stringify(store.activeSurface)).not.toContain("smuggled");
  });

  it("posts a user note against the module it hangs on, then refetches", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(jsonResponse(libraryBody))
      .mockResolvedValueOnce(jsonResponse(surfaceBody("# Draft")))
      .mockResolvedValueOnce(
        jsonResponse(annotationBody("mine, on this module", "user")),
      )
      .mockResolvedValueOnce(
        jsonResponse(
          surfaceBody("# Draft", [annotationBody("mine, on this module", "user")]),
        ),
      );
    vi.stubGlobal("fetch", fetchMock);

    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.loadSurfaces(SESSION_ID);
    await store.openSurface(SURFACE_ID);

    await store.annotate(SURFACE_ID, MODULE_ID, "mine, on this module");

    const [url, init] = fetchMock.mock.calls[3];
    expect(url).toBe(`/api/surfaces/${SURFACE_ID}/annotations`);
    expect(JSON.parse(init.body as string)).toEqual({
      module_id: MODULE_ID,
      body: "mine, on this module",
      tags: [],
    });
    expect(store.activeSurface?.modules[0].annotations[0].body).toBe(
      "mine, on this module",
    );
  });

  it("deletes the named annotation and shows the resulting surface from the gateway", async () => {
    const remaining = { ...annotationBody("keep this note", "assistant"), id: "other-note" };
    const fetchMock = vi.fn()
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(jsonResponse(libraryBody))
      .mockResolvedValueOnce(jsonResponse(surfaceBody("# Draft", [
        annotationBody("remove this note", "user"), remaining,
      ])))
      .mockResolvedValueOnce(jsonResponse({ deleted: true }))
      .mockResolvedValueOnce(jsonResponse(surfaceBody("# Refreshed draft", [remaining])));
    vi.stubGlobal("fetch", fetchMock);

    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.loadSurfaces(SESSION_ID);
    await store.openSurface(SURFACE_ID);
    expect(store.activeSurface?.modules[0].annotations.map((note) => note.id))
      .toEqual([ANNOTATION_ID, remaining.id]);

    await store.removeAnnotation(SURFACE_ID, ANNOTATION_ID);

    expect(fetchMock).toHaveBeenNthCalledWith(
      4, `/api/surface-annotations/${ANNOTATION_ID}`, expect.objectContaining({ method: "DELETE" }),
    );
    expect(fetchMock).toHaveBeenNthCalledWith(
      5, `/api/surfaces/${SURFACE_ID}`, expect.objectContaining({ method: "GET" }),
    );
    expect(store.activeSurface?.modules[0].source).toBe("# Refreshed draft");
    expect(store.activeSurface?.modules[0].annotations).toEqual([remaining]);
  });

  it("saves against the revision the editor opened at, and hands back the newer module when refused", async () => {
    const newer = { ...surfaceBody("# Someone else's").modules[0], revision: 1 };
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(jsonResponse(libraryBody))
      .mockResolvedValueOnce(jsonResponse(surfaceBody("# Draft")))
      .mockResolvedValueOnce(jsonResponse({ outcome: "stale", current: newer }))
      .mockResolvedValueOnce(jsonResponse({ ...surfaceBody("# Someone else's"), modules: [newer] }))
      .mockResolvedValueOnce(jsonResponse({ outcome: "written", module: { ...newer, source: "# Mine", revision: 2 } }))
      .mockResolvedValueOnce(jsonResponse(surfaceBody("# Mine")));
    vi.stubGlobal("fetch", fetchMock);

    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.loadSurfaces(SESSION_ID);
    await store.openSurface(SURFACE_ID);

    const refused = await store.writeModule(SURFACE_ID, MODULE_ID, "# Mine", 0);
    expect(requestBody(fetchMock.mock.calls[3])).toEqual({
      module_id: MODULE_ID,
      source: "# Mine",
      expected_revision: 0,
    });
    expect(refused).toEqual({ outcome: "stale", current: newer });
    expect(store.activeSurface?.modules[0].source).toBe(
      "# Someone else's",
      // the refused save still refetches: the surface shows what the saver was refused over
    );

    const landed = await store.writeModule(SURFACE_ID, MODULE_ID, "# Mine", 1);
    expect(requestBody(fetchMock.mock.calls[5]).expected_revision).toBe(1);
    // The write's own answer says which revision it made.
    expect(landed).toMatchObject({ outcome: "written", module: { source: "# Mine", revision: 2 } });
    expect(store.activeSurface?.modules[0].source).toBe("# Mine");
  });

  it("removes a module and moves one through their own routes, then refetches", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(jsonResponse(libraryBody))
      .mockResolvedValueOnce(jsonResponse(surfaceBody("# Draft")))
      .mockResolvedValueOnce(jsonResponse(surfaceBody("# Draft")))
      .mockResolvedValueOnce(jsonResponse(surfaceBody("# Draft")))
      .mockResolvedValueOnce(jsonResponse({ deleted: true, annotations_removed: 0 }))
      .mockResolvedValueOnce(jsonResponse({ ...surfaceBody("# Draft"), modules: [] }));
    vi.stubGlobal("fetch", fetchMock);

    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.loadSurfaces(SESSION_ID);
    await store.openSurface(SURFACE_ID);

    await store.moveModule(SURFACE_ID, MODULE_ID, 2);
    const [moveUrl, moveInit] = fetchMock.mock.calls[3];
    expect(moveUrl).toBe(`/api/surfaces/${SURFACE_ID}/modules/${MODULE_ID}/position`);
    expect(JSON.parse(moveInit.body as string)).toEqual({ position: 2 });

    await store.deleteModule(SURFACE_ID, MODULE_ID);
    const [deleteUrl, deleteInit] = fetchMock.mock.calls[5];
    expect(deleteUrl).toBe(`/api/surfaces/${SURFACE_ID}/modules/${MODULE_ID}`);
    expect((deleteInit as RequestInit).method).toBe("DELETE");
    expect(store.activeSurface?.modules).toEqual([]);
  });

  it("puts a deleted module and a removed note back, and shows them", async () => {
    const back = surfaceBody("# Draft");
    const gone = { ...back, modules: [] };
    const fetchMock = vi.fn(async (url: string, init?: RequestInit) => {
      if (init?.method === "POST") return jsonResponse(back);
      if (!url.endsWith(SURFACE_ID)) return jsonResponse(listBody);
      return jsonResponse(fetchMock.mock.calls.some(([, sent]) => sent?.method === "POST") ? back : gone);
    });
    vi.stubGlobal("fetch", fetchMock);
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.openSurface(SURFACE_ID);
    expect(store.activeSurface?.modules).toEqual([]);

    await store.restoreModule(SURFACE_ID, MODULE_ID);
    expect(store.activeSurface?.modules.map((module) => module.id)).toEqual([MODULE_ID]);
    await store.restoreAnnotation(SURFACE_ID, ANNOTATION_ID);

    expect(fetchMock.mock.calls.filter(([, init]) => init?.method === "POST").map(([url]) => url)).toEqual([
      `/api/surfaces/${SURFACE_ID}/modules/${MODULE_ID}/restore`,
      `/api/surfaces/${SURFACE_ID}/annotations/${ANNOTATION_ID}/restore`,
    ]);
  });

  it("ignores surface_updated for a surface that is not open", async () => {
    const fetchMock = vi.fn().mockResolvedValue(jsonResponse(listBody));
    vi.stubGlobal("fetch", fetchMock);

    const channel = fakeChannel();
    const store = createSurfacesStore({ channelFactory: () => channel });
    channel.emit({
      type: "surface_updated",
      surface_id: SURFACE_ID,
      module_id: MODULE_ID,
    });
    // No topic loaded, nothing open: the signal is inert.
    expect(fetchMock).not.toHaveBeenCalled();
    expect(store.activeSurface).toBeNull();
  });
  it("refetches what is open when the server reports dropped signals", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(jsonResponse(libraryBody))
      .mockResolvedValueOnce(jsonResponse(surfaceBody("before the gap")))
      .mockResolvedValueOnce(jsonResponse(surfaceBody("written during the gap")))
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(jsonResponse({ entries: [{ ...libraryBody.entries[0], name: "New checklist" }] }));
    vi.stubGlobal("fetch", fetchMock);

    const channel = fakeChannel();
    const store = createSurfacesStore({ channelFactory: () => channel });
    await store.loadSurfaces(SESSION_ID);
    await store.openSurface(SURFACE_ID);

    channel.emit({ type: "lagged", dropped: 3 });
    await vi.waitFor(() => {
      expect(store.activeSurface?.modules[0].source).toBe("written during the gap");
      expect(store.library.map((entry) => entry.name)).toEqual(["New checklist"]);
    });
  });

  it("drops a surface read that settles after the session it belonged to was left", async () => {
    let resolveOldRead: (response: Response) => void;
    const oldRead = new Promise<Response>((resolve) => {
      resolveOldRead = resolve;
    });
    const fetchMock = vi.fn((url: string) => {
      if (url === `/api/sessions/${SESSION_ID}/surfaces`) return Promise.resolve(jsonResponse(listBody));
      if (url === `/api/sessions/${OTHER_SESSION_ID}/surfaces`) return Promise.resolve(jsonResponse(otherListBody));
      if (url === "/api/surface-library") return Promise.resolve(jsonResponse(libraryBody));
      if (url === `/api/surfaces/${SURFACE_ID}`) return oldRead;
      throw new Error(`unexpected request: ${url}`);
    });
    vi.stubGlobal("fetch", fetchMock);

    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.loadSurfaces(SESSION_ID);
    const opening = store.openSurface(SURFACE_ID);
    await store.loadSurfaces(OTHER_SESSION_ID);
    expect(store.activeSurface).toBeNull();

    // The old session's surface arrives late: it must not become visible.
    resolveOldRead!(jsonResponse(surfaceBody("# Mine")));
    await opening;
    expect(store.activeSurface).toBeNull();
  });

  it.each([undefined, ENTRY_ID])("lists a late creation without replacing the open surface after reopening (entry %s)", async (entryId) => {
    const pending = Promise.withResolvers<Response>();
    const created = { ...surfaceBody(""), id: "new", title: "New" };
    let rows = listBody;
    vi.stubGlobal("fetch", vi.fn(async (url: string, init?: RequestInit) => {
      if (init?.method === "POST") return pending.promise;
      if (url === "/api/surface-library") return jsonResponse(libraryBody);
      if (url === `/api/surfaces/${SURFACE_ID}`) return jsonResponse(surfaceBody("Plan"));
      return jsonResponse(rows);
    }));
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.loadSurfaces(SESSION_ID);
    await store.openSurface(SURFACE_ID);
    const adding = store.createSurface(SESSION_ID, "New", entryId);
    await store.loadSurfaces(SESSION_ID, { titlesOnly: true });
    await store.loadSurfaces(SESSION_ID);
    rows = { surfaces: [...listBody.surfaces, created] };
    pending.resolve(jsonResponse(created));
    expect((await adding).id).toBe("new");
    expect(store.surfaces.map(row => row.id)).toEqual([SURFACE_ID, "new"]);
    expect(store.activeSurface?.id).toBe(SURFACE_ID);
  });

  it("drops a late open after selecting a different surface in the same session", async () => {
    const pending = Promise.withResolvers<Response>();
    vi.stubGlobal("fetch", vi.fn().mockReturnValueOnce(pending.promise)
      .mockResolvedValueOnce(jsonResponse({ ...surfaceBody(""), id: "new" })));
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    const earlier = store.openSurface(SURFACE_ID);
    await store.openSurface("new");
    pending.resolve(jsonResponse(surfaceBody("Plan")));
    await earlier;
    expect(store.activeSurface?.id).toBe("new");
  });

  it("offers the library and adds a surface seeded from the chosen entry", async () => {
    const seeded = {
      ...surfaceBody("## Yesterday"),
      library_entry_id: ENTRY_ID,
      seeded_at: "2026-08-28T00:00:00Z",
    };
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(jsonResponse(libraryBody))
      // The create, then the list refresh that follows it.
      .mockResolvedValueOnce(jsonResponse(seeded))
      .mockResolvedValueOnce(jsonResponse(listBody));
    vi.stubGlobal("fetch", fetchMock);

    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.loadSurfaces(SESSION_ID);
    expect(store.library.map((entry) => entry.name)).toEqual(["Standup"]);

    const created = await store.createSurface(SESSION_ID, "Monday standup", ENTRY_ID);
    expect(store.activeSurface).toBeNull();
    await store.openSurface(created);
    const createCall = fetchMock.mock.calls[2];
    expect(createCall[0]).toBe(`/api/sessions/${SESSION_ID}/surfaces`);
    expect(requestBody(createCall)).toEqual({
      title: "Monday standup",
      library_entry_id: ENTRY_ID,
    });
    // The seeded modules and the recorded origin come back on the surface the
    // create returned — the pane reads lineage from there.
    expect(store.activeSurface?.modules[0].source).toBe("## Yesterday");
    expect(store.activeSurface?.library_entry_id).toBe(ENTRY_ID);
  });

  it("creates a blank surface when no entry is chosen", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(jsonResponse(libraryBody))
      .mockResolvedValueOnce(jsonResponse(surfaceBody("")))
      .mockResolvedValueOnce(jsonResponse(listBody));
    vi.stubGlobal("fetch", fetchMock);

    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.loadSurfaces(SESSION_ID);
    await store.createSurface(SESSION_ID, "Scratch");
    expect(requestBody(fetchMock.mock.calls[2]).library_entry_id).toBeUndefined();
  });

  it.each([true, false])("shows a created surface even if the list refresh fails (refresh succeeds: %s)", async (refreshes) => {
    // The library page reached straight from a conversation: the store has
    // no session yet, and the entry is added to the one in view.
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse(surfaceBody("## Yesterday")));
    if (refreshes) fetchMock.mockResolvedValueOnce(jsonResponse(listBody));
    else fetchMock.mockRejectedValueOnce(new Error("List unavailable"));
    vi.stubGlobal("fetch", fetchMock);

    const store = createSurfacesStore({ channelFactory: fakeChannel });
    // A list read that failed is tried again later: not after this test.
    onTestFinished(() => store.stopListening());
    const created = await store.createSurface(SESSION_ID, "Standup", ENTRY_ID);

    expect(created.id).toBe(SURFACE_ID);
    expect(store.activeSurface).toBeNull();
    await store.openSurface(created);
    expect(store.activeSurface?.id).toBe(SURFACE_ID);
    expect(store.surfaces.map((surface) => surface.id)).toEqual([SURFACE_ID]);
  });

  it("gives back a surface made for a session whose list was not the one on show, and lists it there", async () => {
    // The library reached again through the browser's history with no
    // session open: its address names one session, and the list last read
    // was another's.
    const made = { ...surfaceBody("## Yesterday"), id: "made", session_id: OTHER_SESSION_ID, title: "Standup" };
    const listed = { surfaces: [...otherListBody.surfaces, { id: "made", title: "Standup", updated_at: made.updated_at }] };
    const fetchMock = vi.fn(async (url: string, init?: RequestInit) => {
      if (init?.method === "POST") return jsonResponse(made);
      if (url === `/api/sessions/${OTHER_SESSION_ID}/surfaces`) return jsonResponse(listed);
      return jsonResponse(listBody);
    });
    vi.stubGlobal("fetch", fetchMock);
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.loadSurfaces(SESSION_ID, { titlesOnly: true });

    const created = await store.createSurface(OTHER_SESSION_ID, "Standup", ENTRY_ID);

    // The page is told what was made: told nothing, it offers the entry
    // again and the person makes a second copy.
    expect(created.id).toBe("made");
    expect(fetchMock.mock.calls.filter(([, init]) => init?.method === "POST")).toHaveLength(1);
    expect(store.surfaces.map((row) => row.id)).toEqual(listed.surfaces.map((row) => row.id));
  });

  it("gives back a surface whose session is no longer the one on show, and keeps it out of the other's list", async () => {
    const pending = Promise.withResolvers<Response>();
    vi.stubGlobal("fetch", vi.fn(async (url: string, init?: RequestInit) => {
      if (init?.method === "POST") return pending.promise;
      if (url === `/api/sessions/${OTHER_SESSION_ID}/surfaces`) return jsonResponse(otherListBody);
      return jsonResponse(listBody);
    }));
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.loadSurfaces(SESSION_ID, { titlesOnly: true });
    const adding = store.createSurface(SESSION_ID, "New");
    await store.loadSurfaces(OTHER_SESSION_ID, { titlesOnly: true });
    pending.resolve(jsonResponse({ ...surfaceBody(""), id: "new", title: "New" }));

    expect((await adding).id).toBe("new");
    expect(store.surfaces.map((row) => row.id)).toEqual(otherListBody.surfaces.map((row) => row.id));
  });

  it("keeps a created surface listed when an older read of the list settles after the refresh that failed", async () => {
    const older = Promise.withResolvers<Response>();
    vi.stubGlobal("fetch", vi.fn()
      // The titles read, begun before the surface exists.
      .mockReturnValueOnce(older.promise)
      // The creation, then the list refresh that follows it and fails.
      .mockResolvedValueOnce(jsonResponse(surfaceBody("")))
      .mockRejectedValueOnce(new Error("List unavailable")));
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    onTestFinished(() => store.stopListening());
    const titles = store.loadSurfaces(SESSION_ID, { titlesOnly: true });

    await store.createSurface(SESSION_ID, "Planning");
    expect(store.surfaces.map((surface) => surface.id)).toEqual([SURFACE_ID]);

    older.resolve(jsonResponse({ surfaces: [] }));
    await titles;
    expect(store.surfaces.map((surface) => surface.id)).toEqual([SURFACE_ID]);
  });

  it("tells a list that could not be read from an empty one, and reads it again unasked", async () => {
    vi.useFakeTimers();
    onTestFinished(() => { vi.useRealTimers(); });
    const fetchMock = vi.fn()
      .mockRejectedValueOnce(new TypeError("Failed to fetch"))
      .mockResolvedValueOnce(jsonResponse(listBody));
    vi.stubGlobal("fetch", fetchMock);
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    onTestFinished(() => store.stopListening());
    expect(store.listRead).toBe("pending");

    // The load reports the failure in the list's state and does not reject.
    await store.loadSurfaces(SESSION_ID, { titlesOnly: true });
    expect(store.listRead).toBe("failed");
    expect(store.surfaces).toEqual([]);
    expect(fetchMock).toHaveBeenCalledTimes(1);

    // Nothing signals and nobody opens the pane: the titles are read again.
    await vi.advanceTimersByTimeAsync(1_000);
    await vi.waitFor(() => expect(store.listRead).toBe("read"));
    expect(store.surfaces[0].title).toBe("Planning");
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("does not ask again for a list the gateway refused", async () => {
    vi.useFakeTimers();
    onTestFinished(() => { vi.useRealTimers(); });
    const fetchMock = vi.fn().mockImplementation(async () => new Response(
      JSON.stringify({ code: "not_found", message: "Conversation not found" }),
      { status: 404, headers: { "Content-Type": "application/json" } },
    ));
    vi.stubGlobal("fetch", fetchMock);
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    onTestFinished(() => store.stopListening());

    await store.loadSurfaces(SESSION_ID, { titlesOnly: true });
    expect(store.listRead).toBe("failed");
    await vi.advanceTimersByTimeAsync(60_000);
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it.each(["reconnect", "lagged", "reopen"])("reports failed refreshes after empty reads on %s until both reads recover", async (trigger) => {
    vi.useFakeTimers();
    onTestFinished(() => { vi.useRealTimers(); });
    let phase = "empty";
    vi.stubGlobal("fetch", vi.fn(async (url: string) => {
      if (phase === "failed") return new Response("Unavailable", { status: 503 });
      const catalogue = url === "/api/surface-library";
      if (phase === "empty") return jsonResponse(catalogue ? { entries: [] } : { surfaces: [] });
      return jsonResponse(catalogue ? libraryBody : listBody);
    }));
    const channel = fakeChannel();
    const store = createSurfacesStore({ channelFactory: () => channel });
    onTestFinished(() => store.stopListening());
    await store.loadSurfaces(SESSION_ID);
    expect([store.listRead, store.libraryRead]).toEqual(["read", "read"]);
    phase = "failed";
    if (trigger === "reconnect") channel.reconnect();
    else if (trigger === "lagged") channel.emit({ type: "lagged" });
    else await store.loadSurfaces(SESSION_ID);
    await vi.waitFor(() => expect([store.listRead, store.libraryRead]).toEqual(["failed", "failed"]));
    phase = "recovered";
    await vi.advanceTimersByTimeAsync(1000);
    await vi.waitFor(() => expect([store.listRead, store.libraryRead]).toEqual(["read", "read"]));
    expect(store.surfaces[0].title).toBe("Planning");
    expect(store.library[0].name).toBe("Standup");
  });

  it("keeps the last list read when a later read of it fails", async () => {
    const fetchMock = vi.fn()
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockRejectedValueOnce(new TypeError("Failed to fetch"));
    vi.stubGlobal("fetch", fetchMock);
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    onTestFinished(() => store.stopListening());
    await store.loadSurfaces(SESSION_ID, { titlesOnly: true });
    await store.loadSurfaces(SESSION_ID, { titlesOnly: true });
    expect(store.listRead).toBe("failed");
    expect(store.surfaces[0].title).toBe("Planning");
  });

  it("reads each of the list and the catalogue though the other cannot be read", async () => {
    const refused = () => new Response(
      JSON.stringify({ code: "validation_error", message: "Refused" }),
      { status: 400, headers: { "Content-Type": "application/json" } },
    );
    let failing = "list";
    vi.stubGlobal("fetch", vi.fn(async (url: string) => {
      const isList = url === `/api/sessions/${SESSION_ID}/surfaces`;
      if (isList === (failing === "list")) return refused();
      return jsonResponse(isList ? listBody : libraryBody);
    }));
    const store = createSurfacesStore({ channelFactory: fakeChannel });

    await store.loadSurfaces(SESSION_ID);
    expect([store.listRead, store.libraryRead]).toEqual(["failed", "read"]);
    expect(store.library.map((entry) => entry.name)).toEqual(["Standup"]);

    // Asking again is how a view retries; this time the catalogue fails.
    failing = "library";
    await store.loadSurfaces(SESSION_ID);
    expect([store.listRead, store.libraryRead]).toEqual(["read", "failed"]);
    expect(store.surfaces[0].title).toBe("Planning");
    // The catalogue read before stays on show.
    expect(store.library.map((entry) => entry.name)).toEqual(["Standup"]);
  });

  it("shows a library entry as it was just changed, and keeps it so when the catalogue cannot be read again", async () => {
    const fetchMock = vi.fn()
      .mockResolvedValueOnce(jsonResponse(libraryBody))
      .mockImplementation(async () => new Response(
        JSON.stringify({ code: "validation_error", message: "Refused" }),
        { status: 400, headers: { "Content-Type": "application/json" } },
      ));
    vi.stubGlobal("fetch", fetchMock);
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.refreshLibrary();
    expect(store.library.map((entry) => entry.tags)).toEqual([libraryBody.entries[0].tags]);

    const reading = store.refreshLibrary((entries) => entries.map((entry) => ({ ...entry, tags: ["daily"] })));
    // At once, before the read answers.
    expect(store.library.map((entry) => entry.tags)).toEqual([["daily"]]);
    await reading;

    expect(store.libraryRead).toBe("failed");
    expect(store.library.map((entry) => entry.tags)).toEqual([["daily"]]);
  });

  it("says the catalogue could not be read when its first read fails", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => new Response(
      JSON.stringify({ code: "validation_error", message: "Refused" }),
      { status: 400, headers: { "Content-Type": "application/json" } },
    )));
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    expect(store.libraryRead).toBe("pending");
    // The read's failure is in the catalogue's state: nothing is thrown.
    await store.refreshLibrary();
    expect(store.libraryRead).toBe("failed");
    expect(store.library).toEqual([]);
  });

  it("still reads a list again when its latest read failed and an older one then answered", async () => {
    vi.useFakeTimers();
    onTestFinished(() => { vi.useRealTimers(); });
    const older = Promise.withResolvers<Response>();
    const renamed = { surfaces: [{ ...listBody.surfaces[0], title: "Renamed since" }] };
    const fetchMock = vi.fn()
      .mockReturnValueOnce(older.promise)
      .mockRejectedValueOnce(new TypeError("Failed to fetch"))
      .mockResolvedValueOnce(jsonResponse(renamed));
    vi.stubGlobal("fetch", fetchMock);
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    onTestFinished(() => store.stopListening());
    const first = store.loadSurfaces(SESSION_ID, { titlesOnly: true });
    // A second read, made for a change since the first began, fails.
    await store.loadSurfaces(SESSION_ID, { titlesOnly: true });
    expect(store.listRead).toBe("failed");

    // The first answers. It is shown, but it may predate that change.
    older.resolve(jsonResponse(listBody));
    await first;
    expect(store.listRead).toBe("failed");
    expect(store.surfaces[0].title).toBe("Planning");
    expect(fetchMock).toHaveBeenCalledTimes(2);

    // So the read that failed is still made again.
    await vi.advanceTimersByTimeAsync(1_000);
    await vi.waitFor(() => expect(store.surfaces[0].title).toBe("Renamed since"));
    expect(fetchMock).toHaveBeenCalledTimes(3);
  });

  it("reports a surface saved to the library as saved though the catalogue cannot then be read", async () => {
    let catalogueReads = 0;
    const fetchMock = vi.fn(async (url: string, init?: RequestInit) => {
      if (url === `/api/sessions/${SESSION_ID}/surfaces`) return jsonResponse(listBody);
      if (url === "/api/surface-library") {
        if (catalogueReads++ === 0) return jsonResponse(libraryBody);
        throw new TypeError("Failed to fetch");
      }
      if (url === `/api/surfaces/${SURFACE_ID}/save` && init?.method === "POST") {
        return jsonResponse({
          id: "99999999-9999-4999-8999-999999999999",
          name: "Planning",
          description: "A planning board.",
          tags: [],
          created_at: "2026-08-28T00:00:00Z",
          updated_at: "2026-08-28T00:00:00Z",
          modules: [],
        });
      }
      throw new Error(`unexpected request: ${url}`);
    });
    vi.stubGlobal("fetch", fetchMock);
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    // The catalogue read that failed is tried again later: not after this test.
    onTestFinished(() => store.stopListening());
    await store.loadSurfaces(SESSION_ID);

    // Saying this save failed would have the person save again, and a
    // second save makes a second entry.
    await expect(store.saveToLibrary(SURFACE_ID, "Planning", "A planning board.")).resolves.toBeUndefined();
    expect(fetchMock.mock.calls.filter(([url]) => url === `/api/surfaces/${SURFACE_ID}/save`)).toHaveLength(1);
    expect(store.libraryRead).toBe("failed");
    expect(store.library.map((entry) => entry.name)).toEqual(["Standup"]);
  });

  it("reads the session's titles again when the signal connection comes back, with no surface open", async () => {
    const renamed = { surfaces: [{ ...listBody.surfaces[0], title: "Renamed while away" }] };
    let lists = 0;
    vi.stubGlobal("fetch", vi.fn(async (url: string) => {
      if (url === `/api/sessions/${SESSION_ID}/surfaces`) return jsonResponse(lists++ === 0 ? listBody : renamed);
      if (url === "/api/surface-library") return jsonResponse(libraryBody);
      throw new Error(`unexpected request: ${url}`);
    }));
    const channel = fakeChannel();
    const store = createSurfacesStore({ channelFactory: () => channel });
    // The pane is closed: only the titles reply cards show were read.
    await store.loadSurfaces(SESSION_ID, { titlesOnly: true });
    expect(store.surfaces[0].title).toBe("Planning");

    channel.reconnect();
    await vi.waitFor(() => expect(store.surfaces[0].title).toBe("Renamed while away"));
  });

  it("saves the open surface to the library with its description and tags, then refreshes the catalogue", async () => {
    const saved = {
      id: "99999999-9999-4999-8999-999999999999",
      name: "Planning",
      description: "A planning board — use when a piece of work needs sequencing.",
      tags: ["planning"],
      created_at: "2026-08-28T00:00:00Z",
      updated_at: "2026-08-28T00:00:00Z",
    };
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(jsonResponse(libraryBody))
      .mockResolvedValueOnce(jsonResponse({ ...saved, modules: [] }))
      .mockResolvedValueOnce(jsonResponse({ entries: [saved, ...libraryBody.entries] }));
    vi.stubGlobal("fetch", fetchMock);

    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.loadSurfaces(SESSION_ID);
    await store.saveToLibrary(SURFACE_ID, "Planning", saved.description, ["planning"]);

    const [url, init] = fetchMock.mock.calls[2];
    expect(url).toBe(`/api/surfaces/${SURFACE_ID}/save`);
    expect(JSON.parse(init.body as string)).toEqual({
      name: "Planning",
      description: saved.description,
      tags: ["planning"],
    });
    // Saving opened nothing: the session's own list is untouched.
    expect(store.surfaces).toHaveLength(1);
    expect(store.library.map((entry) => entry.name)).toEqual(["Planning", "Standup"]);
  });
  it("sends rename and resolution requests then refetches authoritative state", async () => {
    const fetchMock = vi.fn().mockImplementation(async (url: string) => {
      if (url.includes("/surfaces") && url.includes("/sessions")) return jsonResponse(listBody);
      if (url === "/api/surface-library") return jsonResponse(libraryBody);
      return jsonResponse(surfaceBody("# Draft"));
    });
    vi.stubGlobal("fetch", fetchMock);
    const store = createSurfacesStore({ channelFactory: fakeChannel });
    await store.loadSurfaces(SESSION_ID);
    await store.openSurface(SURFACE_ID);
    fetchMock.mockClear();
    let renameError: unknown;
    try { await store.renameSurface(SURFACE_ID, "Boreal"); } catch (error) { renameError = error; }
    expect(renameError).toBeUndefined();
    expect(fetchMock.mock.calls.map(([url, init]) => [url, init?.method ?? "GET"])).toEqual([
      [`/api/surfaces/${SURFACE_ID}`, "POST"],
      [`/api/surfaces/${SURFACE_ID}`, "GET"],
      [`/api/sessions/${SESSION_ID}/surfaces`, "GET"],
    ]);
    expect(requestBody(fetchMock.mock.calls[0])).toEqual({ title: "Boreal" });
    fetchMock.mockClear();
    await store.resolveAnnotation(SURFACE_ID, ANNOTATION_ID);
    expect(fetchMock.mock.calls.map(([url, init]) => [url, init?.method ?? "GET"])).toEqual([
      [`/api/surfaces/${SURFACE_ID}/annotations/${ANNOTATION_ID}/resolve`, "POST"],
      [`/api/surfaces/${SURFACE_ID}`, "GET"],
    ]);
    store.stopListening();
  });

});
