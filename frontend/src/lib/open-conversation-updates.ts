import { ApiError } from "./api/error";
import { openSharedWorkSurfaceChannel } from "./api/work-surface";
import type { WorkSurfaceChannel } from "./api/work-surface";

export interface OpenConversationWatch {
  /** The conversation this tab has open, if any. */
  openConversationId(): string | null;
  /** The conversation this tab is opening, until its first read is in view. */
  openingConversationId(): string | null;
  /** Resolves once no conversation is being opened: its first read is in view, or was given up. */
  opened(): Promise<void>;
  /** Whether this tab holds the open conversation's socket. */
  holdsSocket(): boolean;
  /** Re-read the open conversation from the gateway. */
  refresh(): Promise<void>;
  /** Re-read the open conversation's branches from the gateway. */
  refreshBranches(): Promise<void>;
  /** The open conversation is no longer in the gateway: it was deleted. */
  deleted(conversationId: string): void;
}

/**
 * Keep an open conversation current with what its socket does not carry.
 * Its branches can be made or set aside from anywhere, so they are read
 * again on each of the gateway's session signals. Its transcript is read
 * again only when this tab does not hold its socket: the turn's own events
 * go to the tab that does, so a turn that starts, stops or settles reaches
 * this one only as that signal. A signal sent while the conversation was
 * still being opened is answered once it is open, in the same way: its
 * first read may have been answered before the change. A deletion is
 * announced by the same signal, and a read the gateway then answers with
 * "not found" is how this tab learns of it.
 */
export function watchOpenConversation(
  watch: OpenConversationWatch,
  createChannel: () => WorkSurfaceChannel = openSharedWorkSurfaceChannel,
): () => void {
  const channel = createChannel();
  let refreshing = false;
  let pending = false;
  // Whether a read owed is for the conversation already open, whose
  // transcript may be owed with its branches.
  let transcriptOwed = false;
  // The conversation a read is owed for that was still being opened when
  // the signal came: what is owed is decided once it is open.
  let owedOnceOpen: string | null = null;

  async function refresh(alreadyOpen: boolean, beingOpened: string | null = null): Promise<void> {
    pending = true;
    transcriptOwed ||= alreadyOpen;
    owedOnceOpen = beingOpened ?? owedOnceOpen;
    if (refreshing) return;
    refreshing = true;
    try {
      while (pending) {
        pending = false;
        if (owedOnceOpen !== null) {
          const awaited = owedOnceOpen;
          owedOnceOpen = null;
          await watch.opened();
          // Left unopened, it has no transcript here to bring up to date.
          transcriptOwed ||= watch.openConversationId() === awaited;
        }
        const transcript = transcriptOwed && !watch.holdsSocket();
        transcriptOwed = false;
        const open = watch.openConversationId();
        let missing = false;
        // A failed read leaves the conversation as it was shown, unless
        // what it failed on is that the conversation is not there.
        const quietly = (read: Promise<void>) => read.catch((error: unknown) => {
          missing ||= error instanceof ApiError && error.status === 404;
        });
        await Promise.all([
          transcript ? quietly(watch.refresh()) : undefined,
          quietly(watch.refreshBranches()),
        ]);
        if (missing && open !== null && watch.openConversationId() === open) watch.deleted(open);
      }
    } finally {
      refreshing = false;
    }
  }

  // After a gap in delivery anything may have changed, for the conversation
  // open and for one being opened.
  function refreshAfterGap(): void {
    const opening = watch.openingConversationId();
    if (watch.openConversationId() !== null || opening !== null) {
      void refresh(watch.openConversationId() !== null, opening);
    }
  }

  channel.onSignal((event) => {
    if (event.type === "lagged") refreshAfterGap();
    else if (event.type === "session_updated") {
      // A conversation open here that is being opened again, on another
      // thread say, is owed both: the read on its way may predate the signal.
      const open = event.session_id === watch.openConversationId();
      const opening = event.session_id === watch.openingConversationId();
      if (open || opening) void refresh(open, opening ? event.session_id : null);
    }
  });
  channel.onReconnect(refreshAfterGap);
  return () => channel.close();
}
