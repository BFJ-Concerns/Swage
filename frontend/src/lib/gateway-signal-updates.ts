import { openSharedWorkSurfaceChannel } from "./api/work-surface";
import type { WorkSurfaceChannel } from "./api/work-surface";
import type { ServerEvent } from "./types";

/**
 * Re-read something mounted whenever the gateway sends one of the named
 * signals, and after a gap in delivery. Signals sent together are answered
 * by one read, and nothing is read while the page is hidden. Returns the
 * function that stops watching.
 */
export function watchGatewaySignals(
  signals: ReadonlySet<ServerEvent["type"]>,
  refresh: () => Promise<void>,
  createChannel: () => WorkSurfaceChannel = openSharedWorkSurfaceChannel,
): () => void {
  const channel = createChannel();
  let timer: ReturnType<typeof setTimeout> | undefined;
  let refreshing = false;
  let pending = false;
  let closed = false;

  function scheduleRefresh(): void {
    if (closed || document.hidden) return;
    pending = true;
    if (refreshing || timer !== undefined) return;
    // Coalesce signals emitted together, including a turn's start and input.
    timer = setTimeout(runRefresh, 0);
  }

  async function runRefresh(): Promise<void> {
    timer = undefined;
    if (closed || document.hidden) return;
    pending = false;
    refreshing = true;
    try {
      await refresh();
    } finally {
      refreshing = false;
      if (pending) scheduleRefresh();
    }
  }

  channel.onSignal((event) => {
    if (signals.has(event.type)) scheduleRefresh();
  });
  channel.onReconnect(scheduleRefresh);
  document.addEventListener("visibilitychange", scheduleRefresh);
  return () => {
    closed = true;
    clearTimeout(timer);
    document.removeEventListener("visibilitychange", scheduleRefresh);
    channel.close();
  };
}

const SESSION_LIST_SIGNALS: ReadonlySet<ServerEvent["type"]> = new Set(["session_updated", "schedules_changed", "settings_changed", "lagged"]);

/** Re-read a mounted session list on gateway changes and gaps in delivery. */
export function watchSessionList(
  refresh: () => Promise<void>,
  createChannel?: () => WorkSurfaceChannel,
): () => void {
  return watchGatewaySignals(SESSION_LIST_SIGNALS, refresh, createChannel);
}

/** Both the schedules and Activity reflect sessions, agents and runs. */
export const WORK_SIGNALS: ReadonlySet<ServerEvent["type"]> = new Set([
  "schedules_changed", "session_updated", "workflow_run_updated", "agent_definitions_changed", "settings_changed", "lagged",
]);
