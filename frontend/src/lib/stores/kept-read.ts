// Something the gateway holds, kept here as it was last read: a list, a
// catalogue, a record that views show and read again as it changes.
//
// It settles what each such read has to get right. An answer that comes late
// never replaces a newer one. A view can tell "there are none" from "not read
// yet" and "could not be read". A read that failed is made again without
// anyone asking. A store or a view keeps one for each thing it reads, and
// shows `current` and `state`:
//
//   const list = keptRead<SurfaceSummary[]>([]);
//   const readList = (sessionId: string) =>
//     list.read(async () => (await api.listSurfaces(sessionId)).surfaces);
//
//   // Another session's list is not this one's: forget it, then read.
//   list.reset();
//   await readList(sessionId);
//
//   // In the view, an empty list says why it is empty.
//   {#if list.current.length === 0 && list.state === "failed"}…{/if}
//
// When to read again is the owner's to say: on opening, when a person asks,
// and on a gateway signal or a gap in them (`watchGatewaySignals`).

import { fromStore, get, writable } from "svelte/store";
import { ApiError } from "../api/error";

/**
 * Whether what is kept is known: `pending` until a read of it settles,
 * `failed` when none has answered, and `read` once one has. A read that fails
 * after that leaves it `read`, showing what was last read.
 */
export type ReadState = "pending" | "read" | "failed";

export interface KeptRead<T> {
  /** What was last read, or the value given for nothing read yet. */
  readonly current: T;
  readonly state: ReadState;
  /**
   * Read it with `ask`, now. Resolves when that read settles and never
   * rejects: `state` says what came of it, so a change that was saved is not
   * reported as failed because the read after it was.
   *
   * `known` is for a change just made here, such as the row of something
   * created: it is applied to what is shown at once, and no read begun before
   * it can take it away again.
   */
  read(ask: () => Promise<T>, known?: (shown: T) => T): Promise<void>;
  /**
   * What is being read has changed, to another session's list say: show
   * nothing until the new one is read, and drop any read of the last.
   */
  reset(): void;
  /** Its owner is going away: nothing is read again unasked. */
  release(): void;
}

// How long after a failed read the next is made: doubling from the first to
// the last, as the gateway's signal channel reconnects.
const RETRY_BASE_MS = 1_000;
const RETRY_MAX_MS = 30_000;

// Whether the same request may yet be answered: the gateway was not reached,
// was at fault or was busy. One it refused would be refused again.
function mayPass(error: unknown): boolean {
  return !(error instanceof ApiError) || error.status >= 500 || error.status === 429;
}

/** Keep one thing as it was last read. `unread` stands for it until then. */
export function keptRead<T>(unread: T): KeptRead<T> {
  const valueStore = writable<T>(unread);
  const stateStore = writable<ReadState>("pending");
  const value = fromStore(valueStore);
  const state = fromStore(stateStore);

  // Reads take turns as they begin. `latest` is the last turn taken, and
  // `shown` the turn of what is on show: only that turn or a later one may
  // replace it.
  let latest = 0;
  let shown = 0;
  // Set only while the latest read is one that failed.
  let retryTimer: ReturnType<typeof setTimeout> | undefined;
  let retryDelay = RETRY_BASE_MS;
  let released = false;

  function show(turn: number, next: T): void {
    shown = turn;
    valueStore.set(next);
  }

  async function read(ask: () => Promise<T>, known?: (shown: T) => T): Promise<void> {
    clearTimeout(retryTimer);
    const turn = ++latest;
    // `get`, so that an effect that reads does not run again on the answer.
    if (known) show(turn, known(get(valueStore)));
    let answer: T;
    try {
      answer = await ask();
    } catch (error) {
      // A read begun since then says how things stand.
      if (turn !== latest) return;
      if (get(stateStore) === "pending") stateStore.set("failed");
      if (released || !mayPass(error)) return;
      retryTimer = setTimeout(() => void read(ask), retryDelay);
      retryDelay = Math.min(retryDelay * 2, RETRY_MAX_MS);
      return;
    }
    if (turn < shown) return;
    // An older read may answer after the latest has failed. It is worth
    // showing, but may predate what the latest was for, so that is still
    // made again.
    show(turn, answer);
    stateStore.set("read");
    retryDelay = RETRY_BASE_MS;
  }

  return {
    get current() {
      return value.current;
    },
    get state() {
      return state.current;
    },
    read,
    reset(): void {
      clearTimeout(retryTimer);
      retryDelay = RETRY_BASE_MS;
      show(++latest, unread);
      stateStore.set("pending");
    },
    release(): void {
      released = true;
      clearTimeout(retryTimer);
    },
  };
}
