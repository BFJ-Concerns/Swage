import { openSharedWorkSurfaceChannel } from "./api/work-surface";
import type { WorkSurfaceChannel } from "./api/work-surface";

export interface OpenConversationWatch {
  /** The conversation this tab has open, if any. */
  openConversationId(): string | null;
  /** Whether this tab holds the open conversation's socket. */
  holdsSocket(): boolean;
  /** Re-read the open conversation from the gateway. */
  refresh(): Promise<void>;
  /** Re-read the open conversation's branches from the gateway. */
  refreshBranches(): Promise<void>;
}

/**
 * Keep an open conversation current with what its socket does not carry.
 * Its branches can be made or set aside from anywhere, so they are read
 * again on each of the gateway's session signals. Its transcript is read
 * again only when this tab does not hold its socket: the turn's own events
 * go to the tab that does, so a turn that starts, stops or settles reaches
 * this one only as that signal.
 */
export function watchOpenConversation(
  watch: OpenConversationWatch,
  createChannel: () => WorkSurfaceChannel = openSharedWorkSurfaceChannel,
): () => void {
  const channel = createChannel();
  let refreshing = false;
  let pending = false;

  async function refresh(): Promise<void> {
    if (watch.openConversationId() === null) return;
    pending = true;
    if (refreshing) return;
    refreshing = true;
    // A failed read leaves the conversation as it was shown.
    const quietly = (read: Promise<void>) => read.catch(() => undefined);
    try {
      while (pending) {
        pending = false;
        await Promise.all([
          watch.holdsSocket() ? undefined : quietly(watch.refresh()),
          quietly(watch.refreshBranches()),
        ]);
      }
    } finally {
      refreshing = false;
    }
  }

  channel.onSignal((event) => {
    if (
      (event.type === "session_updated" && event.session_id === watch.openConversationId()) ||
      event.type === "lagged"
    ) {
      void refresh();
    }
  });
  channel.onReconnect(() => void refresh());
  return () => channel.close();
}
