// Client-side URL router for conversation navigation.
//
// Manages browser history and maps URLs to active conversation state.
// This is a minimal SPA router — no framework dependency needed.

import { ApiError } from "./api/error";

// The pages of Settings, by the slug each has in the address.
export type SettingsTab =
  | "providers"
  | "generation"
  | "voice"
  | "agents"
  | "skills"
  | "commands"
  | "memory"
  | "plugins"
  | "turn-graph"
  | "tools"
  | "security"
  | "recovery"
  | "channels"
  | "devices"
  | "appearance"
  | "accessibility";

const SETTINGS_TABS: readonly SettingsTab[] = [
  "providers", "generation", "voice", "agents", "skills", "commands", "memory", "plugins", "turn-graph",
  "tools", "security", "recovery", "channels", "devices", "appearance", "accessibility",
];

// Slugs an address may still carry for a page that has since been renamed.
const RENAMED_SETTINGS_TABS: Readonly<Record<string, SettingsTab>> = {
  automation: "tools",
  display: "appearance",
};

/** A place that spans every session: what is running, and what is scheduled. */
export type Place = "activity" | "schedules";

export type TopicSettingsTab = "agents" | "overview" | "workspaces" | "sessions" | "surfaces" | "security";

export interface Route {
  path: string;
  conversationId: string | null;
  branchId: string | null;
  // Set with `conversationId` when the URL names one of the session's
  // surfaces, so a surface is a place the address bar can point at.
  surfaceId: string | null;
  // Set when the URL is the shared surface library's catalogue.
  library: boolean;
  // Set when the URL names a place that spans every session.
  place: Place | null;
  // Set with the activity place when the URL's `?calls=` asks for model
  // calls: those a session caused, or those that belong to no session.
  modelCalls: ModelCallsAddress | null;
  // Set when the URL names a workflow run, so the run's recorded journal
  // and terminal account can be read back on its own surface.
  workflowRunId: string | null;
  // Set when the URL is that of the gateway's browser, used by the person.
  browser: BrowserAddress | null;
  settingsTab: SettingsTab | null;
  settingsTopicSlug: string | null;
  settingsTopicTab: TopicSettingsTab | null;
  // Set with the memory settings tab when the URL's `?reference=` names the
  // memory page to open — the target of the curator's change notice — with
  // `?scope=` (`general` or a topic id) naming the scope that holds it.
  settingsMemoryPage: MemoryPageAddress | null;
  // Set with the providers settings tab when the URL's `?provider=` names
  // the provider to bring into view — the target of a failed turn's link.
  settingsProvider: string | null;
  // Set when a conversation the URL named, or one open on this page, is not
  // in the gateway. The route falls back to "/" where the URL named it, and
  // the UI shows a notice.
  notFound: boolean;
  // Set with `notFound` when that conversation had been open on this page,
  // which therefore knows what became of it: it was deleted.
  deleted: boolean;
}

// The route every pattern starts from: the front door, nothing selected.
function rootRoute(pathname = "/", notFound = false, deleted = false): Route {
  return {
    path: pathname,
    conversationId: null,
    branchId: null,
    surfaceId: null,
    library: false,
    place: null,
    modelCalls: null,
    workflowRunId: null,
    browser: null,
    settingsTab: null,
    settingsTopicSlug: null,
    settingsTopicTab: null,
    settingsMemoryPage: null,
    settingsProvider: null,
    notFound,
    deleted,
  };
}

export interface Router {
  readonly currentRoute: Route;
  replaceConversationThread(conversationId: string, branchId: string | null): void;
  navigate(path: string, options?: { keepPreviousOnMissing?: boolean; replace?: boolean }): Promise<void>;
  // The conversation open on this page was deleted somewhere else: another
  // tab, or an agent. It leaves the view as a conversation a URL named and
  // the gateway no longer has does, with the route saying it was deleted.
  conversationDeleted(conversationId: string): void;
  // Parse the initial URL, attach popstate listener, and select any
  // conversation referenced by the URL. Returns a Promise so callers
  // (App.svelte) can await initial selection before rendering.
  init(): Promise<void>;
}

export interface RouterOptions {
  // Injected at wiring time (App.svelte). Optional so the router can be
  // constructed and tested in isolation without a live store.
  conversationStore?: {
    readonly activeConversationId: string | null;
    readonly activeThreadId?: string | null;
    checkConversationExists(id: string): Promise<void>;
    clearActiveConversation(): void;
    selectConversation(id: string, isCurrent: () => boolean, sourceThread?: string | null): Promise<void>;
  };
  onRouteChange?: (route: Route, threadReplaced: boolean) => void;
  onNavigationError?: (error: unknown) => void;
}

// ---------------------------------------------------------------------------
// URL parsing
// ---------------------------------------------------------------------------

/** A memory page as a notice link addresses it; a null scope opens the first scope listing it. */
export interface MemoryPageAddress {
  // `general`, a topic id, or null when the link names no scope.
  scope: string | null;
  reference: string;
}

function memoryPageAddress(query: URLSearchParams): MemoryPageAddress | null {
  const reference = query.get("reference");
  return reference ? { scope: query.get("scope"), reference } : null;
}

/** Whose model calls an address asks for; a null session asks for the calls of no session. */
export interface ModelCallsAddress {
  sessionId: string | null;
}

// The `?calls=` value that asks for the calls of no session.
const CALLS_OF_NO_SESSION = "none";

function modelCallsAddress(query: URLSearchParams): ModelCallsAddress | null {
  const calls = query.get("calls");
  if (!calls) return null;
  return { sessionId: calls === CALLS_OF_NO_SESSION ? null : calls };
}

/**
 * A page of the gateway's browser the person has open, or, with no `pageId`,
 * the form that opens one: for a session and with a website filled in, where
 * the link names them.
 */
export interface BrowserAddress {
  pageId: string | null;
  sessionId: string | null;
  website: string | null;
}

/**
 * Derive a Route from a URL path, optionally carrying a query string.
 *
 * Recognised patterns:
 *   /                                   → root, no active conversation
 *   /conversations/:id                  → load conversation with that ID
 *   /conversations/:id?branch=:thread   → read that conversation on the named branch
 *   /conversations/:id/surfaces/:sid    → that conversation with one of its surfaces open
 *                                         (also accepts ?branch=:thread)
 *   /library                            → the shared surface library's catalogue
 *   /activity                           → what is running and waiting across every session
 *   /activity?calls=:id                 → the model calls that session caused (`none`: those of no session)
 *   /schedules                          → the schedules, and their runs
 *   /workflow-runs/:id                  → read back that run's record and terminal account
 *   /browser                            → open a website in the gateway's browser yourself
 *                                         (accepts ?session=:id and ?website=:address)
 *   /browser/:id                        → a page of that browser you have open
 *   /settings/memory?reference=:ref     → the memory settings tab with that page open
 *   /settings/providers?provider=:id    → the providers settings tab with that provider in view
 *   anything else                       → treated as root (unrecognised paths get SPA fallback)
 */
export function parseRoute(location: string): Route {
  const [address = ""] = location.split("#", 1);
  const queryStart = address.indexOf("?");
  const pathname = queryStart === -1 ? address : address.slice(0, queryStart);
  const query = new URLSearchParams(queryStart === -1 ? "" : address.slice(queryStart + 1));
  const match = pathname.match(/^\/conversations\/([^/]+)(?:\/surfaces\/([^/]+))?$/);
  if (match) {
    return {
      ...rootRoute(pathname),
      conversationId: match[1],
      branchId: query.get("branch"),
      surfaceId: match[2] === undefined ? null : decodeURIComponent(match[2]),
    };
  }
  if (pathname === "/library") {
    return { ...rootRoute(pathname), library: true };
  }
  if (pathname === "/activity") {
    return { ...rootRoute(pathname), place: "activity", modelCalls: modelCallsAddress(query) };
  }
  if (pathname === "/schedules") {
    return { ...rootRoute(pathname), place: "schedules" };
  }
  const workflowRunMatch = pathname.match(/^\/workflow-runs\/([^/]+)$/);
  if (workflowRunMatch) {
    return {
      ...rootRoute(pathname),
      workflowRunId: decodeURIComponent(workflowRunMatch[1]),
    };
  }
  const browserMatch = pathname.match(/^\/browser(?:\/([^/]+))?$/);
  if (browserMatch) {
    return {
      ...rootRoute(pathname),
      browser: {
        pageId: browserMatch[1] === undefined ? null : decodeURIComponent(browserMatch[1]),
        sessionId: query.get("session"),
        website: query.get("website"),
      },
    };
  }
  const topicSettingsMatch = pathname.match(
    /^\/settings\/topic\/([^/]+)(?:\/(overview|agents|workspaces|sessions|surfaces|security))?$/,
  );
  if (topicSettingsMatch) {
    return {
      ...rootRoute(pathname),
      settingsTopicSlug: decodeURIComponent(topicSettingsMatch[1]),
      settingsTopicTab: (topicSettingsMatch[2] as TopicSettingsTab | undefined) ?? "overview",
    };
  }
  const settingsMatch = pathname.match(/^\/settings(?:\/([a-z-]+))?$/);
  if (settingsMatch) {
    const named = settingsMatch[1];
    const settingsTab = named === undefined
      ? "providers"
      : (Object.hasOwn(RENAMED_SETTINGS_TABS, named) ? RENAMED_SETTINGS_TABS[named] : undefined)
        ?? SETTINGS_TABS.find((tab) => tab === named);
    if (settingsTab) {
      return {
        ...rootRoute(pathname),
        settingsTab,
        settingsMemoryPage: settingsTab === "memory" ? memoryPageAddress(query) : null,
        settingsProvider: settingsTab === "providers" ? query.get("provider") : null,
      };
    }
  }
  return rootRoute();
}

// A conversation the URL names is gone (404) or was never an id at all
// (422: the gateway could not parse it). Either way the link is stale. The
// gateway's contract error carries the status; an error outside the contract
// carries it in its message.
function isNotAConversation(error: Error): boolean {
  if (error instanceof ApiError) return error.status === 404 || error.status === 422;
  return error.message.startsWith("HTTP 404 ") || error.message.startsWith("HTTP 422 ");
}

/** The fragment for a recorded message number in a conversation's transcript. */
export function messageAnchor(position: number, branchId?: string | null): string {
  return branchId ? `branch-${branchId}-message-${position}` : `message-${position}`;
}

/** The address of a conversation thread, optionally beside an open surface. */
export function conversationThreadPath(
  conversationId: string, branchId: string | null, surfaceId?: string | null,
): string {
  const path = conversationPath(conversationId, surfaceId);
  return branchId === null ? path : `${path}?branch=${encodeURIComponent(branchId)}`;
}

/** The address of a conversation, or of one of its surfaces. */
export function conversationPath(conversationId: string, surfaceId?: string | null): string {
  const base = `/conversations/${encodeURIComponent(conversationId)}`;
  return surfaceId ? `${base}/surfaces/${encodeURIComponent(surfaceId)}` : base;
}

/** The address of the model calls a session caused, or of those that belong to no session. */
export function modelCallsPath(sessionId: string | null): string {
  return `/activity?calls=${encodeURIComponent(sessionId ?? CALLS_OF_NO_SESSION)}`;
}

// ---------------------------------------------------------------------------
// Router factory
// ---------------------------------------------------------------------------

function currentLocation(): string {
  return window.location.pathname + window.location.search + window.location.hash;
}

function writeAddress(path: string, replace: boolean): void {
  const oldURL = window.location.href;
  const oldFragment = window.location.hash;
  if (replace) window.history.replaceState(null, "", path);
  else window.history.pushState(null, "", path);
  // History API writes do not notify the transcript's fragment listener.
  if (oldFragment !== window.location.hash) {
    window.dispatchEvent(new HashChangeEvent("hashchange", { oldURL, newURL: window.location.href }));
  }
}

export function createRouter(options?: RouterOptions): Router {
  // Seed from the current URL so the initial state is always consistent.
  let currentRoute: Route = parseRoute(currentLocation());
  let navigationGeneration = 0;
  const store = options?.conversationStore;

  function updateRoute(route: Route, threadReplaced = false): void {
    currentRoute = route;
    options?.onRouteChange?.(route, threadReplaced);
  }

  function activeThreadPath(): string {
    const id = store?.activeConversationId;
    if (!id) return "/";
    const surfaceId = currentRoute.conversationId === id ? currentRoute.surfaceId : null;
    return conversationThreadPath(id, store.activeThreadId ?? null, surfaceId);
  }

  function restoreAddress(path: string): void {
    if (currentLocation() === path) return;
    writeAddress(path, true);
    updateRoute(parseRoute(path));
  }

  function addressesThread(route: Route, location: string): boolean {
    const branchInView = store?.activeConversationId === route.conversationId
      ? store.activeThreadId ?? null
      : null;
    return route.branchId !== branchInView ||
      /#(?:branch-.+-)?message-[0-9]+$/.test(location);
  }

  // Called on every URL change (pushState + popstate).
  async function applyLocation(generation: number, keepPreviousOnMissing = false): Promise<void> {
    const location = currentLocation();
    const route = parseRoute(location);
    const selectThread = addressesThread(route, location);
    updateRoute(route);

    if (route.conversationId && store) {
      const isActiveConversation = route.conversationId === store.activeConversationId;
      try {
        if (selectThread) {
          await store.selectConversation(
            route.conversationId, () => generation === navigationGeneration, route.branchId,
          );
        } else if (isActiveConversation) {
          await store.checkConversationExists(route.conversationId);
        } else {
          await store.selectConversation(
            route.conversationId, () => generation === navigationGeneration,
          );
        }
      } catch (error) {
        if (generation !== navigationGeneration) {
          return;
        }
        const fallback = store.activeConversationId;
        if (!(keepPreviousOnMissing && fallback) && error instanceof Error && isNotAConversation(error)) {
          if (isActiveConversation) {
            store.clearActiveConversation();
          }
          // The ID in the URL is stale (conversation deleted or never existed).
          // Fall back to the root and flag the not-found state so the UI
          // can show an appropriate notice. One that was open here existed
          // until now, so it was deleted.
          updateRoute(rootRoute("/", true, isActiveConversation));
          window.history.replaceState(null, "", "/");
        } else if (isActiveConversation) {
          // The transcript in view survives a transient failure to read
          // the destination or check that the session still exists.
          if (selectThread && (store.activeThreadId ?? null) !== route.branchId) {
            restoreAddress(activeThreadPath());
          }
        } else if (options?.onNavigationError) {
          options.onNavigationError(error);
          restoreAddress(activeThreadPath());
        } else {
          throw error;
        }
        return;
      }
      if (generation === navigationGeneration && selectThread &&
          store.activeConversationId === route.conversationId &&
          (store.activeThreadId ?? null) !== route.branchId) {
        restoreAddress(activeThreadPath());
      }
    }
  }

  // An in-page selection of a missing conversation keeps the open
  // conversation and reports the failure. A stale link can show the
  // not-found notice. Restore the active address if an error escapes.
  function followLocation(generation: number, keepPreviousOnMissing = false): Promise<void> {
    return applyLocation(generation, keepPreviousOnMissing).catch(() => {
      if (generation !== navigationGeneration) return;
      restoreAddress(activeThreadPath());
    });
  }

  return {
    get currentRoute() {
      return currentRoute;
    },

    replaceConversationThread(conversationId, branchId) {
      const { conversationId: addressedId, surfaceId, branchId: addressedBranch } = currentRoute;
      if (addressedId !== conversationId || addressedBranch === branchId) return;
      const path = conversationThreadPath(conversationId, branchId, surfaceId);
      navigationGeneration += 1;
      writeAddress(path, true);
      updateRoute(parseRoute(path), true);
    },

    async navigate(path, { keepPreviousOnMissing = false, replace = false } = {}): Promise<void> {
      navigationGeneration += 1;
      if (currentLocation() !== path) writeAddress(path, replace);
      const route = parseRoute(path);
      if (
        store &&
        route.conversationId &&
        (addressesThread(route, path) || route.conversationId !== store.activeConversationId)
      ) {
        await followLocation(navigationGeneration, keepPreviousOnMissing);
      } else {
        // A new session is already installed when its URL is published.
        updateRoute(route);
      }
    },

    conversationDeleted(conversationId) {
      const addressed = currentRoute.conversationId === conversationId;
      if (store?.activeConversationId !== conversationId && !addressed) return;
      // Whatever was being opened or switched to in it has nothing to open.
      navigationGeneration += 1;
      if (store?.activeConversationId === conversationId) store.clearActiveConversation();
      if (addressed) {
        window.history.replaceState(null, "", "/");
        updateRoute(rootRoute("/", true, true));
      } else {
        // Another place is in view, a settings page say: it stays, and the
        // notice is shown over it.
        updateRoute({ ...currentRoute, notFound: true, deleted: true });
      }
    },

    async init(): Promise<void> {
      // Listen for browser back/forward navigation.
      window.addEventListener("popstate", () => {
        const generation = ++navigationGeneration;
        if (currentLocation() === "/" && store?.activeConversationId) {
          store.clearActiveConversation();
        }
        void followLocation(generation);
      });

      // Apply the initial URL — this kicks off conversation selection if
      // the URL contains an ID (e.g. on surface refresh or direct navigation).
      await applyLocation(++navigationGeneration);
    },
  };
}
