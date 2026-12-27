/**
 * Tests for the client-side URL router.
 *
 * The router runs in jsdom so window.location, window.history, and popstate
 * are available. Each test resets location to "/" to prevent state leaking.
 */
import { describe, it, expect, vi, beforeEach } from "vitest";

import { ApiError } from "../api/error";
import { browserPagePath, newBrowserPagePath } from "../browser-page";
import { conversationThreadPath, createRouter, libraryPath, modelCallsPath, parseRoute, shownThreadPath } from "../router";

// ---------------------------------------------------------------------------
// Setup
// ---------------------------------------------------------------------------

beforeEach(() => {
  // Reset URL to a clean state before each test.
  window.history.replaceState(null, "", "/");
  // Clear all event listeners by replacing the window's popstate behaviour.
  vi.restoreAllMocks();
});

// ---------------------------------------------------------------------------
// parseRoute (pure function — no browser state needed)
// ---------------------------------------------------------------------------

describe("parseRoute", () => {
  it("maps '/' to a root route with no conversation ID", () => {
    expect(parseRoute("/")).toEqual({
      path: "/",
      conversationId: null,
      namesThread: false,
      branchId: null,
      surfaceId: null,
      library: false,
      librarySessionId: null,
      place: null,
      modelCalls: null,
      workflowRunId: null,
      browser: null,
      settingsTab: null,
      settingsTopicSlug: null,
      settingsTopicTab: null,
      settingsMemoryPage: null,
      settingsProvider: null,
      notFound: false,
      deleted: false,
    });
  });

  it("maps '/conversations/:id' to a route with that conversation ID", () => {
    expect(parseRoute("/conversations/abc-123")).toEqual({
      path: "/conversations/abc-123",
      conversationId: "abc-123",
      namesThread: false,
      branchId: null,
      surfaceId: null,
      library: false,
      librarySessionId: null,
      place: null,
      modelCalls: null,
      workflowRunId: null,
      browser: null,
      settingsTab: null,
      settingsTopicSlug: null,
      settingsTopicTab: null,
      settingsMemoryPage: null,
      settingsProvider: null,
      notFound: false,
      deleted: false,
    });
  });

  it("round-trips a branch and a surface in one address", () => {
    const path = conversationThreadPath("conv", "branch+1", "surface/1");
    expect(path).toBe("/conversations/conv/surfaces/surface%2F1?branch=branch%2B1");
    expect(parseRoute(path)).toMatchObject({
      conversationId: "conv", namesThread: true, branchId: "branch+1", surfaceId: "surface/1",
    });
  });

  it("names the thread in an address that already has a query and a fragment, keeping both", () => {
    const rest = { query: "?tab=plot&zoom=2", fragment: "#legend" };
    expect(conversationThreadPath("conv", "branch+1", "chart", rest))
      .toBe("/conversations/conv/surfaces/chart?tab=plot&zoom=2&branch=branch%2B1#legend");
    expect(conversationThreadPath("conv", null, "chart", { fragment: "#legend" }))
      .toBe("/conversations/conv/surfaces/chart?branch=main#legend");
    // A thread the address already named is replaced where it stood.
    const renamed = conversationThreadPath("conv", "second", null, { query: "?branch=first&tab=plot" });
    expect(renamed).toBe("/conversations/conv?branch=second&tab=plot");
    expect(parseRoute(renamed)).toMatchObject({ conversationId: "conv", namesThread: true, branchId: "second" });
  });

  it("maps '/workflow-runs/:id' to that run's own surface", () => {
    expect(parseRoute("/workflow-runs/run-42")).toEqual({
      path: "/workflow-runs/run-42",
      conversationId: null,
      namesThread: false,
      branchId: null,
      surfaceId: null,
      library: false,
      librarySessionId: null,
      place: null,
      modelCalls: null,
      workflowRunId: "run-42",
      browser: null,
      settingsTab: null,
      settingsTopicSlug: null,
      settingsTopicTab: null,
      settingsMemoryPage: null,
      settingsProvider: null,
      notFound: false,
      deleted: false,
    });
  });

  it("maps '/browser' to the form that opens a website, and '/browser/:id' to a page", () => {
    expect(parseRoute("/browser")).toMatchObject({
      path: "/browser", conversationId: null, browser: { pageId: null, sessionId: null, website: null },
    });
    expect(parseRoute(newBrowserPagePath("session-1", "https://example.org"))).toMatchObject({
      path: "/browser", browser: { pageId: null, sessionId: "session-1", website: "https://example.org" },
    });
    expect(parseRoute(browserPagePath("page/1"))).toMatchObject({
      path: "/browser/page%2F1", browser: { pageId: "page/1", sessionId: null, website: null },
    });
  });

  it.each(["/other/path", "/settings/constructor"])("maps the unrecognised path %s to the root route", (path) => {
    expect(parseRoute(path)).toEqual({
      path: "/",
      conversationId: null,
      namesThread: false,
      branchId: null,
      surfaceId: null,
      library: false,
      librarySessionId: null,
      place: null,
      modelCalls: null,
      workflowRunId: null,
      browser: null,
      settingsTab: null,
      settingsTopicSlug: null,
      settingsTopicTab: null,
      settingsMemoryPage: null,
      settingsProvider: null,
      notFound: false,
      deleted: false,
    });
  });

  it("maps '' (empty string) to the root route", () => {
    expect(parseRoute("")).toEqual({
      path: "/",
      conversationId: null,
      namesThread: false,
      branchId: null,
      surfaceId: null,
      library: false,
      librarySessionId: null,
      place: null,
      modelCalls: null,
      workflowRunId: null,
      browser: null,
      settingsTab: null,
      settingsTopicSlug: null,
      settingsTopicTab: null,
      settingsMemoryPage: null,
      settingsProvider: null,
      notFound: false,
      deleted: false,
    });
  });

  it("maps '/workflow-runs/:id' to a route with that run ID", () => {
    expect(parseRoute("/workflow-runs/run-9")).toEqual({
      path: "/workflow-runs/run-9",
      conversationId: null,
      namesThread: false,
      branchId: null,
      surfaceId: null,
      library: false,
      librarySessionId: null,
      place: null,
      modelCalls: null,
      workflowRunId: "run-9",
      browser: null,
      settingsTab: null,
      settingsTopicSlug: null,
      settingsTopicTab: null,
      settingsMemoryPage: null,
      settingsProvider: null,
      notFound: false,
      deleted: false,
    });
  });

  it.each(["activity", "schedules"])("maps '/%s' to its cross-session page", (place) => {
    const path = `/${place}`;
    expect(parseRoute(path)).toEqual({
      path,
      conversationId: null,
      namesThread: false,
      branchId: null,
      surfaceId: null,
      library: false,
      librarySessionId: null,
      place,
      modelCalls: null,
      workflowRunId: null,
      browser: null,
      settingsTab: null,
      settingsTopicSlug: null,
      settingsTopicTab: null,
      settingsMemoryPage: null,
      settingsProvider: null,
      notFound: false,
      deleted: false,
    });
  });

  it("maps settings routes to their active tab", () => {
    expect(parseRoute("/settings/generation")).toEqual({
      path: "/settings/generation",
      conversationId: null,
      namesThread: false,
      branchId: null,
      surfaceId: null,
      library: false,
      librarySessionId: null,
      place: null,
      modelCalls: null,
      workflowRunId: null,
      browser: null,
      settingsTab: "generation",
      settingsTopicSlug: null,
      settingsTopicTab: null,
      settingsMemoryPage: null,
      settingsProvider: null,
      notFound: false,
      deleted: false,
    });
  });

  it.each([
    ["tools", "tools"],
    ["automation", "tools"],
    ["appearance", "appearance"],
    ["display", "appearance"],
    ["accessibility", "accessibility"],
  ])("maps '/settings/%s' to the '%s' tab", (slug, settingsTab) => {
    const path = `/settings/${slug}`;
    expect(parseRoute(path)).toMatchObject({ path, settingsTab });
  });

  it("maps the agent definitions settings route", () => {
    expect(parseRoute("/settings/agents").settingsTab).toBe("agents");
  });

  it("maps the activity route's calls to the session whose model calls it asks for", () => {
    expect(parseRoute("/activity?calls=0b0f6c0e-1111-4222-8333-444455556666")).toMatchObject({
      path: "/activity",
      place: "activity",
      modelCalls: { sessionId: "0b0f6c0e-1111-4222-8333-444455556666" },
    });
    expect(parseRoute("/activity?calls=none")).toMatchObject({ place: "activity", modelCalls: { sessionId: null } });
    expect(parseRoute("/activity?calls=").modelCalls).toBeNull();
    expect(parseRoute("/schedules?calls=none").modelCalls).toBeNull();
    expect(parseRoute(modelCallsPath("session 1"))).toMatchObject({ modelCalls: { sessionId: "session 1" } });
    expect(modelCallsPath(null)).toBe("/activity?calls=none");
  });

  it("reads the session the library was opened from out of its address", () => {
    expect(parseRoute("/library")).toMatchObject({ path: "/library", library: true, librarySessionId: null });
    expect(parseRoute(libraryPath("session 1"))).toMatchObject({
      path: "/library", library: true, librarySessionId: "session 1", conversationId: null,
    });
    expect(libraryPath("session 1")).toBe("/library?session=session%201");
    expect(libraryPath(null)).toBe("/library");
  });

  it("maps the memory settings route and the page its notice link names", () => {
    expect(parseRoute("/settings/memory")).toMatchObject({ settingsTab: "memory", settingsMemoryPage: null });
    expect(parseRoute("/settings/providers?provider=openai-2")).toMatchObject({ settingsTab: "providers", settingsProvider: "openai-2" });
    expect(parseRoute("/settings/memory?reference=general%2Fpeople%2Falice")).toMatchObject({
      path: "/settings/memory",
      settingsTab: "memory",
      settingsMemoryPage: { scope: null, reference: "general/people/alice" },
      settingsProvider: null,
    });
    expect(parseRoute("/settings/memory?scope=topic-1&reference=topic%2Fconventions").settingsMemoryPage).toEqual({
      scope: "topic-1",
      reference: "topic/conventions",
    });
    expect(parseRoute("/settings/agents?reference=general%2Fprofile").settingsMemoryPage).toBeNull();
  });

  it("maps command and skill settings routes", () => {
    expect(parseRoute("/settings/commands").settingsTab).toBe("commands");
    expect(parseRoute("/settings/skills").settingsTab).toBe("skills");
  });

  it("maps topic settings routes to their topic slug and tab", () => {
    expect(parseRoute("/settings/topic/research/workspaces")).toEqual({
      path: "/settings/topic/research/workspaces",
      conversationId: null,
      namesThread: false,
      branchId: null,
      surfaceId: null,
      library: false,
      librarySessionId: null,
      place: null,
      modelCalls: null,
      workflowRunId: null,
      browser: null,
      settingsTab: null,
      settingsTopicSlug: "research",
      settingsTopicTab: "workspaces",
      settingsMemoryPage: null,
      settingsProvider: null,
      notFound: false,
      deleted: false,
    });
    expect(parseRoute("/settings/topic/research/security").settingsTopicTab).toBe("security");
    expect(parseRoute("/settings/topic/research/surfaces")).toEqual({
      path: "/settings/topic/research/surfaces",
      conversationId: null,
      namesThread: false,
      branchId: null,
      surfaceId: null,
      library: false,
      librarySessionId: null,
      place: null,
      modelCalls: null,
      workflowRunId: null,
      browser: null,
      settingsTab: null,
      settingsTopicSlug: "research",
      settingsTopicTab: "surfaces",
      settingsMemoryPage: null,
      settingsProvider: null,
      notFound: false,
      deleted: false,
    });
  });

  it("handles UUID-style conversation IDs", () => {
    const id = "00000000-0000-0000-0000-000000000001";
    const route = parseRoute(`/conversations/${id}`);
    expect(route.conversationId).toBe(id);
  });
});

// ---------------------------------------------------------------------------
// createRouter — initial state
// ---------------------------------------------------------------------------

describe("createRouter initial state", () => {
  it("initialises currentRoute from window.location.pathname", () => {
    window.history.replaceState(null, "", "/conversations/init-test");
    const router = createRouter();
    expect(router.currentRoute.conversationId).toBe("init-test");
  });

  it("opens the memory page a notice link names when the app loads at it", () => {
    window.history.replaceState(null, "", "/settings/memory?reference=general%2Fpeople%2Falice");
    const router = createRouter();
    expect(router.currentRoute.settingsTab).toBe("memory");
    expect(router.currentRoute.settingsMemoryPage).toEqual({ scope: null, reference: "general/people/alice" });
  });

  it("starts at root when URL is '/'", () => {
    const router = createRouter();
    expect(router.currentRoute.path).toBe("/");
    expect(router.currentRoute.conversationId).toBeNull();
  });
});

// ---------------------------------------------------------------------------
// navigate
// ---------------------------------------------------------------------------

describe("navigate", () => {
  it("notifies its consumer with the new route", () => {
    const onRouteChange = vi.fn();
    const router = createRouter({ onRouteChange });

    router.navigate("/settings/providers");

    expect(onRouteChange).toHaveBeenCalledOnce();
    expect(onRouteChange).toHaveBeenCalledWith(router.currentRoute, false);
  });

  it("updates currentRoute to the new path", () => {
    const router = createRouter();
    router.navigate("/conversations/nav-test");
    expect(router.currentRoute.conversationId).toBe("nav-test");
  });

  it("pushes an entry to browser history", () => {
    const router = createRouter();
    const before = window.history.length;
    router.navigate("/conversations/hist-test");
    expect(window.history.length).toBe(before + 1);
  });

  it("does not push the current path but still updates currentRoute", () => {
    const router = createRouter();
    router.navigate("/conversations/previous");
    window.history.replaceState(null, "", "/");
    const before = window.history.length;

    router.navigate("/");

    expect(window.history.length).toBe(before);
    expect(router.currentRoute.path).toBe("/");
    expect(router.currentRoute.conversationId).toBeNull();
  });

  it("updates currentRoute to root when navigating to '/'", () => {
    const router = createRouter();
    router.navigate("/conversations/some-id");
    router.navigate("/");
    expect(router.currentRoute.conversationId).toBeNull();
    expect(router.currentRoute.path).toBe("/");
  });
  it.each([
    [new ApiError(404, "not_found", "conversation missing"), "/", true],
    [new Error("HTTP 503 gateway unavailable"), "/conversations/kept-conv", false],
  ])("settles a failed conversation link without an unhandled rejection (%s)", async (failure, expectedPath, notFound) => {
    window.history.replaceState(null, "", "/workflow-runs/source-run");
    const router = createRouter({ conversationStore: {
      activeConversationId: "kept-conv",
      checkConversationExists: vi.fn(), clearActiveConversation: vi.fn(),
      selectConversation: vi.fn().mockRejectedValue(failure),
    } });
    router.navigate("/conversations/unavailable");
    await vi.waitFor(() => expect(window.location.pathname).toBe(expectedPath));
    expect(router.currentRoute.notFound).toBe(notFound);
  });

});

// ---------------------------------------------------------------------------
// popstate (back/forward navigation)
// ---------------------------------------------------------------------------

describe("popstate", () => {
  it.each([
    ["a missing conversation", new ApiError(404, "not_found", "conversation x not found")],
    ["an id the gateway cannot parse", new ApiError(422, "validation_error", "Invalid URL")],
  ])("falls back to the root with a notice for %s", async (_label, failure) => {
    window.history.replaceState(null, "", "/conversations/not-an-id");
    const router = createRouter({
      conversationStore: {
        activeConversationId: null,
        checkConversationExists: async () => {},
        clearActiveConversation: vi.fn(),
        selectConversation: async () => {
          throw failure;
        },
      },
    });

    await router.init();

    expect(router.currentRoute.notFound).toBe(true);
    expect(router.currentRoute.path).toBe("/");
    expect(window.location.pathname).toBe("/");
  });

  it("ignores a stale 404 from an earlier non-active selection after newer navigation", async () => {
    window.history.replaceState(null, "", "/conversations/active-conv");
    let popstateHandler: EventListener | null = null;
    vi.spyOn(window, "addEventListener").mockImplementation((type, listener) => {
      if (type === "popstate") {
        popstateHandler =
          typeof listener === "function"
            ? listener
            : (event) => listener.handleEvent(event);
      }
    });
    let rejectEarlierSelection: (error: Error) => void = () => {
      throw new Error("earlier selection was not started");
    };
    let resolveNewerSelection: () => void = () => {
      throw new Error("newer selection was not started");
    };
    const selectConversation = vi.fn((id: string) => {
      if (id === "earlier-conv") {
        return new Promise<void>((_resolve, reject) => {
          rejectEarlierSelection = reject;
        });
      }
      return new Promise<void>((resolve) => {
        resolveNewerSelection = resolve;
      });
    });
    const router = createRouter({
      conversationStore: {
        activeConversationId: "active-conv",
        checkConversationExists: vi.fn().mockResolvedValue(undefined),
        clearActiveConversation: vi.fn(),
        selectConversation,
      },
    });
    await router.init();
    expect(popstateHandler).not.toBeNull();

    window.history.replaceState(null, "", "/conversations/earlier-conv");
    popstateHandler!(new PopStateEvent("popstate"));
    await vi.waitFor(() => expect(selectConversation).toHaveBeenCalledWith("earlier-conv", expect.any(Function), undefined));
    window.history.replaceState(null, "", "/conversations/newer-conv");
    popstateHandler!(new PopStateEvent("popstate"));
    await vi.waitFor(() => expect(selectConversation).toHaveBeenCalledWith("newer-conv", expect.any(Function), undefined));

    rejectEarlierSelection(
      new Error("HTTP 404 from GET /api/conversations/earlier-conv"),
    );
    await Promise.resolve();

    expect(window.location.pathname).toBe("/conversations/newer-conv");
    expect(router.currentRoute.conversationId).toBe("newer-conv");
    expect(router.currentRoute.notFound).toBe(false);

    resolveNewerSelection();
  });

  it("restores the active route when selecting browser history fails", async () => {
    window.history.replaceState(null, "", "/conversations/active-conv");
    const onRouteChange = vi.fn();
    const router = createRouter({
      onRouteChange,
      conversationStore: {
        activeConversationId: "active-conv",
        checkConversationExists: vi.fn().mockResolvedValue(undefined),
        clearActiveConversation: vi.fn(),
        selectConversation: vi.fn().mockRejectedValue(new Error("HTTP 503 gateway unavailable")),
      },
    });
    await router.init();
    onRouteChange.mockClear();

    window.history.replaceState(null, "", "/conversations/unavailable-conv");
    window.dispatchEvent(new PopStateEvent("popstate"));
    await vi.waitFor(() =>
      expect(window.location.pathname).toBe("/conversations/active-conv"),
    );

    expect(router.currentRoute.conversationId).toBe("active-conv");
    expect(onRouteChange).toHaveBeenLastCalledWith(router.currentRoute, false);
  });

  it("notifies its consumer after browser navigation", async () => {
    const onRouteChange = vi.fn();
    const router = createRouter({ onRouteChange });
    await router.init();
    onRouteChange.mockClear();

    window.history.replaceState(null, "", "/conversations/restored");
    window.dispatchEvent(new PopStateEvent("popstate"));

    expect(onRouteChange).toHaveBeenCalledOnce();
    expect(onRouteChange).toHaveBeenCalledWith(router.currentRoute, false);
  });

  it("updates currentRoute when the browser navigates back", () => {
    const router = createRouter();
    router.init();

    // Push a new entry, then simulate the browser going back.
    router.navigate("/conversations/forward");
    expect(router.currentRoute.conversationId).toBe("forward");

    // Simulate the browser restoring the previous URL ("/").
    window.history.replaceState(null, "", "/");
    window.dispatchEvent(new PopStateEvent("popstate"));

    expect(router.currentRoute.conversationId).toBeNull();
  });
});

// ---------------------------------------------------------------------------
// init — conversation selection
// ---------------------------------------------------------------------------

describe("init with conversation store", () => {
  it("does not clear an active conversation when its stale check fails during route selection", async () => {
    window.history.replaceState(null, "", "/conversations/active-conv");
    let popstateHandler: EventListener | null = null;
    vi.spyOn(window, "addEventListener").mockImplementation((type, listener) => {
      if (type === "popstate") {
        popstateHandler =
          typeof listener === "function"
            ? listener
            : (event) => listener.handleEvent(event);
      }
    });
    let rejectExistenceCheck: (error: Error) => void = () => {
      throw new Error("existence check was not started");
    };
    let resolveSelection: () => void = () => {
      throw new Error("selection was not started");
    };
    const clearActiveConversation = vi.fn();
    const selectConversation = vi.fn(
      () =>
        new Promise<void>((resolve) => {
          resolveSelection = resolve;
        }),
    );
    const router = createRouter({
      conversationStore: {
        activeConversationId: "active-conv",
        checkConversationExists: vi.fn(
          () =>
            new Promise<void>((_resolve, reject) => {
              rejectExistenceCheck = reject;
            }),
        ),
        clearActiveConversation,
        selectConversation,
      },
    });

    const initialisation = router.init();
    expect(popstateHandler).not.toBeNull();
    window.history.replaceState(null, "", "/conversations/new-conv");
    popstateHandler!(new PopStateEvent("popstate"));
    await vi.waitFor(() => expect(selectConversation).toHaveBeenCalledWith("new-conv", expect.any(Function), undefined));
    rejectExistenceCheck(new Error("HTTP 404 from GET /api/conversations/active-conv"));
    await initialisation;

    expect(clearActiveConversation).not.toHaveBeenCalled();
    expect(window.location.pathname).toBe("/conversations/new-conv");
    expect(router.currentRoute).toEqual({
      path: "/conversations/new-conv",
      conversationId: "new-conv",
      namesThread: false,
      branchId: null,
      surfaceId: null,
      library: false,
      librarySessionId: null,
      place: null,
      modelCalls: null,
      workflowRunId: null,
      browser: null,
      settingsTab: null,
      settingsTopicSlug: null,
      settingsTopicTab: null,
      settingsMemoryPage: null,
      settingsProvider: null,
      notFound: false,
      deleted: false,
    });

    resolveSelection();
  });

  it("restores the branch address if returning to the main thread fails", async () => {
    window.history.replaceState(null, "", "/settings/providers");
    const selectConversation = vi.fn().mockRejectedValue(new Error("gateway unavailable"));
    const router = createRouter({
      conversationStore: {
        activeConversationId: "conv",
        activeThreadId: "branch",
        checkConversationExists: vi.fn(),
        clearActiveConversation: vi.fn(),
        selectConversation,
      },
    });

    await router.navigate("/conversations/conv?branch=main");

    expect(selectConversation).toHaveBeenCalledWith("conv", expect.any(Function), null);
    expect(window.location.search).toBe("?branch=branch");
    expect(router.currentRoute.branchId).toBe("branch");
  });

  it("reports an in-place thread switch while retaining the addressed surface", async () => {
    const onRouteChange = vi.fn();
    const router = createRouter({ onRouteChange });
    await router.navigate("/conversations/conv/surfaces/notes?branch=first");

    router.replaceConversationThread("conv", "second");

    expect(window.location.pathname).toBe("/conversations/conv/surfaces/notes");
    expect(window.location.search).toBe("?branch=second");
    expect(onRouteChange).toHaveBeenLastCalledWith(router.currentRoute, true);
  });

  it("keeps the newly selected thread when an older branch read finishes", async () => {
    const read = Promise.withResolvers<void>();
    const selectConversation = vi.fn().mockReturnValue(read.promise);
    const store = {
      activeConversationId: "conv",
      activeThreadId: null as string | null,
      checkConversationExists: vi.fn(),
      clearActiveConversation: vi.fn(),
      selectConversation,
    };
    const router = createRouter({ conversationStore: store });

    const navigation = router.navigate("/conversations/conv?branch=first");
    const isCurrent = selectConversation.mock.calls[0]![1];
    expect(isCurrent()).toBe(true);

    store.activeThreadId = "second";
    router.replaceConversationThread("conv", "second");
    read.resolve();
    await navigation;

    expect(isCurrent()).toBe(false);
    expect(window.location.search).toBe("?branch=second");
    expect(router.currentRoute.branchId).toBe("second");
  });

  it("names the main thread in an address, apart from an address that names no thread", () => {
    expect(conversationThreadPath("conv", null)).toBe("/conversations/conv?branch=main");
    expect(parseRoute("/conversations/conv?branch=main")).toMatchObject({
      conversationId: "conv", namesThread: true, branchId: null,
    });
    expect(parseRoute("/conversations/conv")).toMatchObject({
      conversationId: "conv", namesThread: false, branchId: null,
    });
  });

  it("gives a page its plain address until a thread has been named in it", () => {
    const plain = parseRoute("/conversations/conv");
    const named = parseRoute("/conversations/conv?branch=first");
    expect(shownThreadPath(plain, "conv", null)).toBe("/conversations/conv");
    expect(shownThreadPath(plain, "conv", "first", "notes")).toBe("/conversations/conv/surfaces/notes?branch=first");
    expect(shownThreadPath(named, "conv", null)).toBe("/conversations/conv?branch=main");
    // The thread another conversation's address names says nothing of this one.
    expect(shownThreadPath(named, "other", null)).toBe("/conversations/other");
  });

  it("opens a conversation on the thread something last happened on when the address names none", async () => {
    const store = {
      activeConversationId: null as string | null,
      activeThreadId: null as string | null,
      checkConversationExists: vi.fn(),
      clearActiveConversation: vi.fn(),
      selectConversation: vi.fn(async () => {
        store.activeConversationId = "conv";
        store.activeThreadId = "recent";
      }),
    };
    const router = createRouter({ conversationStore: store });

    await router.navigate("/conversations/conv/surfaces/notes");

    expect(store.selectConversation).toHaveBeenCalledWith("conv", expect.any(Function), undefined);
    // The address says which thread came into view, so a reload stays on it.
    expect(window.location.pathname + window.location.search).toBe("/conversations/conv/surfaces/notes?branch=recent");
    expect(router.currentRoute).toMatchObject({ namesThread: true, branchId: "recent", surfaceId: "notes" });
  });

  it("keeps a plain address where the conversation opens on its main thread", async () => {
    const store = {
      activeConversationId: null as string | null,
      activeThreadId: null,
      checkConversationExists: vi.fn(),
      clearActiveConversation: vi.fn(),
      selectConversation: vi.fn(async () => { store.activeConversationId = "conv"; }),
    };
    const router = createRouter({ conversationStore: store });

    await router.navigate("/conversations/conv");

    expect(window.location.pathname + window.location.search).toBe("/conversations/conv");
    expect(router.currentRoute.namesThread).toBe(false);
  });

  it.each([
    ["an address that names it", "/conversations/conv?branch=main"],
    ["the address of one of its messages", "/conversations/conv#message-4"],
  ])("opens the main thread for %s, whatever is newer on a branch", async (_, address) => {
    const store = {
      activeConversationId: null as string | null,
      activeThreadId: null,
      checkConversationExists: vi.fn(),
      clearActiveConversation: vi.fn(),
      selectConversation: vi.fn(async () => { store.activeConversationId = "conv"; }),
    };
    const router = createRouter({ conversationStore: store });

    await router.navigate(address);

    expect(store.selectConversation).toHaveBeenCalledWith("conv", expect.any(Function), null);
    expect(window.location.pathname + window.location.search + window.location.hash).toBe(address);
  });

  it("stays on the branch in view when asked for its conversation with no thread named", async () => {
    window.history.replaceState(null, "", "/browser/page-1");
    const store = {
      activeConversationId: "conv",
      activeThreadId: "branch",
      checkConversationExists: vi.fn(),
      clearActiveConversation: vi.fn(),
      selectConversation: vi.fn(),
    };
    const router = createRouter({ conversationStore: store });

    await router.navigate("/conversations/conv");

    expect(store.selectConversation).not.toHaveBeenCalled();
    expect(window.location.pathname + window.location.search).toBe("/conversations/conv?branch=branch");
    expect(router.currentRoute.branchId).toBe("branch");
  });

  it.each([
    ["goes on naming a main thread chosen by hand", "", "?branch=main", "?branch=main"],
    ["goes on naming a main thread chosen by hand", "/surfaces/chart", "?branch=main", "?branch=main"],
    ["leaves the address plain on a main thread nobody chose", "/surfaces/chart", "", ""],
  ])("%s when asked for the conversation in view%s with no thread named", async (_, surface, shown, expected) => {
    window.history.replaceState(null, "", "/conversations/conv" + shown);
    const store = {
      activeConversationId: "conv",
      activeThreadId: null,
      checkConversationExists: vi.fn(),
      clearActiveConversation: vi.fn(),
      selectConversation: vi.fn(),
    };
    const router = createRouter({ conversationStore: store });

    await router.navigate("/conversations/conv" + surface);

    expect(store.selectConversation).not.toHaveBeenCalled();
    expect(window.location.pathname + window.location.search).toBe("/conversations/conv" + surface + expected);
    expect(router.currentRoute.namesThread).toBe(expected !== "");
  });

  it("names the branch in view when history returns to its conversation's plain address", async () => {
    window.history.replaceState(null, "", "/conversations/conv");
    const store = {
      activeConversationId: "conv",
      activeThreadId: "branch",
      checkConversationExists: vi.fn().mockResolvedValue(undefined),
      clearActiveConversation: vi.fn(),
      selectConversation: vi.fn(),
    };
    const router = createRouter({ conversationStore: store });

    await router.init();

    expect(store.selectConversation).not.toHaveBeenCalled();
    expect(window.location.search).toBe("?branch=branch");
  });

  it("names the main thread once a person has switched to it from a branch", async () => {
    const router = createRouter();
    await router.navigate("/conversations/conv?branch=first");

    router.replaceConversationThread("conv", null);

    expect(window.location.pathname + window.location.search).toBe("/conversations/conv?branch=main");
    expect(router.currentRoute).toMatchObject({ namesThread: true, branchId: null });
  });

  it("names a branch made in a conversation whose address named no thread", async () => {
    const router = createRouter();
    await router.navigate("/conversations/conv");

    router.replaceConversationThread("conv", "made");

    expect(window.location.search).toBe("?branch=made");
  });

  it.each(["", "/surfaces/notes"])(
    "uses the main thread address when a branch link opens the main transcript (%s)",
    async (surfacePath) => {
      const store = {
        activeConversationId: null as string | null,
        activeThreadId: null,
        checkConversationExists: vi.fn(),
        clearActiveConversation: vi.fn(),
        selectConversation: vi.fn(async () => { store.activeConversationId = "conv"; }),
      };
      const router = createRouter({ conversationStore: store });

      const mainAddress = `/conversations/conv${surfacePath}`;
      await router.navigate(`${mainAddress}?branch=missing#branch-missing-message-1`);

      expect(window.location.pathname).toBe(mainAddress);
      expect(window.location.search + window.location.hash).toBe("?branch=main");
      expect(router.currentRoute.branchId).toBeNull();
      expect(router.currentRoute.namesThread).toBe(true);
    },
  );

  it("does not clear a newer selection when an existence check reports 404", async () => {
    window.history.replaceState(null, "", "/conversations/first-conv");
    let rejectExistenceCheck: (error: Error) => void = () => {
      throw new Error("existence check was not started");
    };
    const checkConversationExists = vi.fn(
      () =>
        new Promise<void>((_resolve, reject) => {
          rejectExistenceCheck = reject;
        }),
    );
    const clearActiveConversation = vi.fn();
    const conversationStore = {
      activeConversationId: "first-conv" as string | null,
      checkConversationExists,
      clearActiveConversation,
      selectConversation: vi.fn().mockResolvedValue(undefined),
    };
    const router = createRouter({ conversationStore });

    const initialisation = router.init();
    await vi.waitFor(() => expect(checkConversationExists).toHaveBeenCalledOnce());
    conversationStore.activeConversationId = "second-conv";
    router.navigate("/conversations/second-conv");
    rejectExistenceCheck(
      new Error("HTTP 404 from GET /api/conversations/first-conv"),
    );
    await initialisation;

    expect(clearActiveConversation).not.toHaveBeenCalled();
    expect(window.location.pathname).toBe("/conversations/second-conv");
    expect(router.currentRoute).toEqual({
      path: "/conversations/second-conv",
      conversationId: "second-conv",
      namesThread: false,
      branchId: null,
      surfaceId: null,
      library: false,
      librarySessionId: null,
      place: null,
      modelCalls: null,
      workflowRunId: null,
      browser: null,
      settingsTab: null,
      settingsTopicSlug: null,
      settingsTopicTab: null,
      settingsMemoryPage: null,
      settingsProvider: null,
      notFound: false,
      deleted: false,
    });
  });

  it("calls selectConversation when URL contains a conversation ID", async () => {
    window.history.replaceState(null, "", "/conversations/init-conv");
    const checkConversationExists = vi.fn().mockResolvedValue(undefined);
    const clearActiveConversation = vi.fn();
    const selectConversation = vi.fn().mockResolvedValue(undefined);
    const router = createRouter({
      conversationStore: {
        activeConversationId: null,
        checkConversationExists,
        clearActiveConversation,
        selectConversation,
      },
    });

    await router.init();

    expect(selectConversation).toHaveBeenCalledWith("init-conv", expect.any(Function), undefined);
  });

  it("does not call selectConversation when URL is '/'", async () => {
    const checkConversationExists = vi.fn().mockResolvedValue(undefined);
    const clearActiveConversation = vi.fn();
    const selectConversation = vi.fn().mockResolvedValue(undefined);
    const router = createRouter({
      conversationStore: {
        activeConversationId: null,
        checkConversationExists,
        clearActiveConversation,
        selectConversation,
      },
    });

    await router.init();

    expect(selectConversation).not.toHaveBeenCalled();
  });

  it("does not select the conversation that is already active", async () => {
    window.history.replaceState(null, "", "/conversations/active-conv");
    const checkConversationExists = vi.fn().mockResolvedValue(undefined);
    const clearActiveConversation = vi.fn();
    const selectConversation = vi.fn().mockResolvedValue(undefined);
    const router = createRouter({
      conversationStore: {
        activeConversationId: "active-conv",
        checkConversationExists,
        clearActiveConversation,
        selectConversation,
      },
    });

    await router.init();

    expect(checkConversationExists).toHaveBeenCalledOnce();
    expect(checkConversationExists).toHaveBeenCalledWith("active-conv");
    expect(selectConversation).not.toHaveBeenCalled();
  });

  it("selects a routed conversation when a different one is active", async () => {
    window.history.replaceState(null, "", "/conversations/next-conv");
    const checkConversationExists = vi.fn().mockResolvedValue(undefined);
    const clearActiveConversation = vi.fn();
    const selectConversation = vi.fn().mockResolvedValue(undefined);
    const router = createRouter({
      conversationStore: {
        activeConversationId: "active-conv",
        checkConversationExists,
        clearActiveConversation,
        selectConversation,
      },
    });

    await router.init();

    expect(checkConversationExists).not.toHaveBeenCalled();
    expect(selectConversation).toHaveBeenCalledOnce();
    expect(selectConversation).toHaveBeenCalledWith("next-conv", expect.any(Function), undefined);
  });

  it("sets notFound and navigates to '/' when selectConversation rejects", async () => {
    window.history.replaceState(null, "", "/conversations/stale-id");
    const checkConversationExists = vi.fn().mockResolvedValue(undefined);
    const clearActiveConversation = vi.fn();
    const selectConversation = vi
      .fn()
      .mockRejectedValue(
        new Error("HTTP 404 from GET /api/conversations/stale-id"),
      );
    const router = createRouter({
      conversationStore: {
        activeConversationId: null,
        checkConversationExists,
        clearActiveConversation,
        selectConversation,
      },
    });

    await router.init();

    expect(router.currentRoute.notFound).toBe(true);
    // A link to something this page never had open says nothing of how it went.
    expect(router.currentRoute.deleted).toBe(false);
    expect(router.currentRoute.conversationId).toBeNull();
    expect(window.location.pathname).toBe("/");
  });

  it("clears an active conversation when its existence check returns 404", async () => {
    window.history.replaceState(null, "", "/conversations/deleted-id");
    const checkConversationExists = vi
      .fn()
      .mockRejectedValue(
        new Error("HTTP 404 from GET /api/conversations/deleted-id"),
      );
    const clearActiveConversation = vi.fn();
    const selectConversation = vi.fn().mockResolvedValue(undefined);
    const router = createRouter({
      conversationStore: {
        activeConversationId: "deleted-id",
        checkConversationExists,
        clearActiveConversation,
        selectConversation,
      },
    });

    await router.init();

    expect(clearActiveConversation).toHaveBeenCalledOnce();
    expect(router.currentRoute.notFound).toBe(true);
    // It was open here, so it existed until it was deleted.
    expect(router.currentRoute.deleted).toBe(true);
    expect(window.location.pathname).toBe("/");
  });

  it("takes a conversation deleted elsewhere out of view and says it was deleted", async () => {
    window.history.replaceState(null, "", "/conversations/open-id?branch=thread-1");
    const clearActiveConversation = vi.fn();
    const onRouteChange = vi.fn();
    const router = createRouter({
      conversationStore: {
        activeConversationId: "open-id",
        activeThreadId: "thread-1",
        checkConversationExists: vi.fn().mockResolvedValue(undefined),
        clearActiveConversation,
        selectConversation: vi.fn().mockResolvedValue(undefined),
      },
      onRouteChange,
    });
    await router.init();
    onRouteChange.mockClear();

    router.conversationDeleted("open-id");

    expect(clearActiveConversation).toHaveBeenCalledOnce();
    expect(window.location.pathname + window.location.search).toBe("/");
    expect(router.currentRoute).toMatchObject({ path: "/", conversationId: null, notFound: true, deleted: true });
    expect(onRouteChange).toHaveBeenCalledExactlyOnceWith(router.currentRoute, false);
  });

  it("keeps the place in view when the conversation deleted elsewhere is behind it", async () => {
    window.history.replaceState(null, "", "/settings/security");
    const clearActiveConversation = vi.fn();
    const router = createRouter({
      conversationStore: {
        activeConversationId: "open-id",
        checkConversationExists: vi.fn().mockResolvedValue(undefined),
        clearActiveConversation,
        selectConversation: vi.fn().mockResolvedValue(undefined),
      },
    });
    await router.init();

    router.conversationDeleted("open-id");

    expect(clearActiveConversation).toHaveBeenCalledOnce();
    expect(window.location.pathname).toBe("/settings/security");
    expect(router.currentRoute).toMatchObject({ settingsTab: "security", notFound: true, deleted: true });
  });

  it("stops naming a session in the library's address once it is deleted, and stays at the library", async () => {
    window.history.replaceState(null, "", "/library?session=open-id");
    const clearActiveConversation = vi.fn();
    const router = createRouter({
      conversationStore: {
        activeConversationId: "open-id",
        checkConversationExists: vi.fn().mockResolvedValue(undefined),
        clearActiveConversation,
        selectConversation: vi.fn().mockResolvedValue(undefined),
      },
    });
    await router.init();

    router.conversationDeleted("open-id");

    expect(clearActiveConversation).toHaveBeenCalledOnce();
    expect(window.location.pathname + window.location.search).toBe("/library");
    expect(router.currentRoute).toMatchObject({ library: true, librarySessionId: null, notFound: true, deleted: true });
  });

  it("stops naming a deleted session in the library's address where none was open, and does not say one was", async () => {
    // A page reloaded at the library: only the address knows the session.
    window.history.replaceState(null, "", "/library?session=named-id");
    const clearActiveConversation = vi.fn();
    const router = createRouter({
      conversationStore: {
        activeConversationId: null,
        checkConversationExists: vi.fn().mockResolvedValue(undefined),
        clearActiveConversation,
        selectConversation: vi.fn().mockResolvedValue(undefined),
      },
    });
    await router.init();
    expect(router.currentRoute.librarySessionId).toBe("named-id");

    router.conversationDeleted("named-id");

    expect(clearActiveConversation).not.toHaveBeenCalled();
    expect(window.location.pathname + window.location.search).toBe("/library");
    expect(router.currentRoute).toMatchObject({ library: true, librarySessionId: null, notFound: true, deleted: false });
  });

  it("opens the library without the session its address names where that session is gone", async () => {
    window.history.replaceState(null, "", "/library?session=gone-id");
    const checkConversationExists = vi.fn().mockRejectedValue(new ApiError(404, "not_found", "conversation gone-id not found"));
    const router = createRouter({
      conversationStore: {
        activeConversationId: null,
        checkConversationExists,
        clearActiveConversation: vi.fn(),
        selectConversation: vi.fn().mockResolvedValue(undefined),
      },
    });

    await router.init();

    expect(checkConversationExists).toHaveBeenCalledExactlyOnceWith("gone-id");
    expect(window.location.pathname + window.location.search).toBe("/library");
    expect(router.currentRoute).toMatchObject({ library: true, librarySessionId: null, notFound: true, deleted: false });
  });

  it("keeps the session the library's address names where it is there, or could not be asked after", async () => {
    for (const check of [
      vi.fn().mockResolvedValue(undefined),
      vi.fn().mockRejectedValue(new TypeError("Failed to fetch")),
    ]) {
      window.history.replaceState(null, "", "/library?session=named-id");
      const router = createRouter({
        conversationStore: {
          activeConversationId: null,
          checkConversationExists: check,
          clearActiveConversation: vi.fn(),
          selectConversation: vi.fn().mockResolvedValue(undefined),
        },
      });

      await router.init();

      expect(check).toHaveBeenCalledExactlyOnceWith("named-id");
      expect(window.location.pathname + window.location.search).toBe("/library?session=named-id");
      expect(router.currentRoute).toMatchObject({ library: true, librarySessionId: "named-id", notFound: false });
    }
  });

  it("leaves a library address that names another session to the page, where one is open", async () => {
    // The page acts on the open session and puts the address right itself.
    window.history.replaceState(null, "", "/library?session=named-id");
    const checkConversationExists = vi.fn().mockResolvedValue(undefined);
    const router = createRouter({
      conversationStore: {
        activeConversationId: "open-id",
        checkConversationExists,
        clearActiveConversation: vi.fn(),
        selectConversation: vi.fn().mockResolvedValue(undefined),
      },
    });

    await router.init();

    expect(checkConversationExists).not.toHaveBeenCalled();
    expect(router.currentRoute).toMatchObject({ library: true, librarySessionId: "named-id", notFound: false });
  });

  it("leaves the view alone when the deleted conversation is neither open nor addressed", async () => {
    window.history.replaceState(null, "", "/conversations/open-id");
    const clearActiveConversation = vi.fn();
    const router = createRouter({
      conversationStore: {
        activeConversationId: "open-id",
        checkConversationExists: vi.fn().mockResolvedValue(undefined),
        clearActiveConversation,
        selectConversation: vi.fn().mockResolvedValue(undefined),
      },
    });
    await router.init();

    router.conversationDeleted("another-id");

    expect(clearActiveConversation).not.toHaveBeenCalled();
    expect(window.location.pathname).toBe("/conversations/open-id");
    expect(router.currentRoute.notFound).toBe(false);
  });

  it("keeps an active conversation when its existence check fails transiently", async () => {
    window.history.replaceState(null, "", "/conversations/active-id");
    const checkConversationExists = vi
      .fn()
      .mockRejectedValue(
        new Error("HTTP 503 from GET /api/conversations/active-id"),
      );
    const clearActiveConversation = vi.fn();
    const selectConversation = vi.fn().mockResolvedValue(undefined);
    const router = createRouter({
      conversationStore: {
        activeConversationId: "active-id",
        checkConversationExists,
        clearActiveConversation,
        selectConversation,
      },
    });

    await expect(router.init()).resolves.toBeUndefined();
    expect(clearActiveConversation).not.toHaveBeenCalled();
    expect(router.currentRoute.conversationId).toBe("active-id");
    expect(router.currentRoute.notFound).toBe(false);
  });

  it("rethrows non-404 failures during route restore", async () => {
    window.history.replaceState(null, "", "/conversations/outage-id");
    const checkConversationExists = vi.fn().mockResolvedValue(undefined);
    const clearActiveConversation = vi.fn();
    const selectConversation = vi
      .fn()
      .mockRejectedValue(
        new Error("HTTP 503 from GET /api/conversations/outage-id"),
      );
    const router = createRouter({
      conversationStore: {
        activeConversationId: null,
        checkConversationExists,
        clearActiveConversation,
        selectConversation,
      },
    });

    await expect(router.init()).rejects.toThrow("HTTP 503");
    expect(window.location.pathname).toBe("/conversations/outage-id");
    expect(router.currentRoute.conversationId).toBe("outage-id");
    expect(router.currentRoute.notFound).toBe(false);
  });
});
