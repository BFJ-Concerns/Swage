// Which open page of this browser answers for a message on its way.
//
// A person may have Swage open in several tabs, and every one of them reads
// what the browser keeps. A message still on its way is the business of the
// page that sent it: that page has the connection it went out on and hears
// what becomes of it. Another page that took the message up as well would
// call it lost while it was only slow, and the person would send it twice.
//
// Once that page goes, one other page takes over its outstanding writes.
// Queued messages and refusals no longer need the original connection.

/** How long a page is waited for before it is taken to be gone. */
const ANSWER_MS = 1_000;
/** How long until a page that answered is asked again. */
const ASK_AGAIN_MS = 5_000;

const CHANNEL = "swage-pages";

export interface OpenPage {
  readonly id: string;
  /**
   * Resolves once `page` is gone and this page answers for what it left. No
   * other open page is told so while this one stays open. Silence alone
   * cannot distinguish a closed page from one the browser has frozen.
   */
  succeed(page: string): Promise<"closed" | "silent">;
  /** Answer for nothing any longer, as when the page goes. */
  close(): void;
}

/** Say that the page `id` is open, for as long as it is. */
export function openPage(
  id: string,
  locks: LockManager | undefined = typeof navigator === "undefined" ? undefined : navigator.locks,
): OpenPage {
  // The browser releases a page's locks the moment it goes, so a lock tells
  // at once and without fail. It gives locks to secure pages alone, and the
  // web UI is also opened over plain HTTP from another machine on a trusted
  // network: there the pages ask one another instead, and a page that does
  // not answer is gone.
  return locks ? pageByLock(id, locks) : pageByAsking(id);
}

function pageByLock(id: string, locks: LockManager): OpenPage {
  let release = (): void => {};
  const closed = new Promise<void>((resolve) => { release = resolve; });
  const hold = (page: string): ReturnType<OpenPage["succeed"]> => new Promise((resolve) => {
    locks.request(`swage-page:${page}`, () => {
      resolve("closed");
      return closed;
      // A browser that refuses the lock can say nothing of the other page, and
      // a message nobody takes up would never come back.
    }).catch(() => resolve("silent"));
  });
  void hold(id);
  return { id, succeed: hold, close: release };
}

function pageByAsking(id: string): OpenPage {
  const channel = typeof BroadcastChannel === "undefined" ? null : new BroadcastChannel(CHANNEL);
  // The pages this one answers for: itself, and those it has succeeded.
  const answersFor = new Set([id]);
  // The pages it is asking after, and whether one was answered for.
  const asking = new Map<string, boolean>();
  let closed = false;

  channel?.addEventListener("message", (event: MessageEvent) => {
    const heard = event.data as { ask?: unknown; by?: unknown; here?: unknown; to?: unknown } | null;
    if (typeof heard?.here === "string") {
      if (heard.to === id && asking.has(heard.here)) asking.set(heard.here, true);
      return;
    }
    if (typeof heard?.ask !== "string" || typeof heard.by !== "string") return;
    const page = heard.ask;
    // Answer just the page that asked. Otherwise, with three candidates
    // the middle one's answer to the last can also silence the first.
    if (answersFor.has(page) || (asking.has(page) && id < heard.by)) channel.postMessage({ here: page, to: heard.by });
    else if (asking.has(page)) asking.set(page, true);
  });

  const wait = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

  return {
    id,
    async succeed(page) {
      while (!answersFor.has(page)) {
        if (channel) {
          asking.set(page, false);
          channel.postMessage({ ask: page, by: id });
          await wait(ANSWER_MS);
          // A closed page takes nothing up: this never resolves for it.
          if (closed) return new Promise(() => {});
          const answered = asking.get(page);
          asking.delete(page);
          if (answered) {
            await wait(ASK_AGAIN_MS);
            if (closed) return new Promise(() => {});
            continue;
          }
        }
        answersFor.add(page);
      }
      return "silent";
    },
    close() {
      closed = true;
      channel?.close();
    },
  };
}
