import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { openPage, type OpenPage } from "../open-pages";
import { lockManager } from "./fixtures/locks";

/** The browser's channels, which carry a message to every other page. */
class Channel extends EventTarget {
  static open = new Set<Channel>();
  constructor(readonly name: string) {
    super();
    Channel.open.add(this);
  }
  postMessage(data: unknown): void {
    for (const other of Channel.open) {
      if (other !== this && other.name === this.name) {
        queueMicrotask(() => {
          if (Channel.open.has(other)) other.dispatchEvent(new MessageEvent("message", { data }));
        });
      }
    }
  }
  close(): void {
    Channel.open.delete(this);
  }
}

describe.each([
  ["by the browser's locks", true],
  ["by asking one another, where the browser gives no locks", false],
])("the open pages of a browser, told %s", (_how, withLocks) => {
  let opened: OpenPage[] = [];
  let locks: LockManager | undefined;

  beforeEach(() => {
    vi.useFakeTimers();
    vi.stubGlobal("navigator", {});
    vi.stubGlobal("BroadcastChannel", Channel);
    locks = withLocks ? lockManager() : undefined;
  });

  afterEach(() => {
    for (const page of opened) page.close();
    opened = [];
    Channel.open.clear();
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });

  function open(id: string): OpenPage {
    const page = openPage(id, locks);
    opened.push(page);
    return page;
  }

  /** Whether `page` has come to answer for `other`, kept as time passes. */
  function succession(page: OpenPage, other: string): { done: boolean } {
    const state = { done: false };
    void page.succeed(other).then(() => { state.done = true; });
    return state;
  }

  it("leave a page that is still open to answer for itself, however long it is", async () => {
    open("first");
    const second = succession(open("second"), "first");
    await vi.advanceTimersByTimeAsync(60_000);
    expect(second.done).toBe(false);
  });

  it("take over from a page that is gone, before this one opened or since", async () => {
    const second = open("second");
    const longGone = succession(second, "closed yesterday");
    await vi.advanceTimersByTimeAsync(2_000);
    expect(longGone.done).toBe(true);

    const first = open("first");
    const goesLater = succession(second, "first");
    await vi.advanceTimersByTimeAsync(2_000);
    expect(goesLater.done).toBe(false);
    first.close();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(goesLater.done).toBe(true);
  });

  it("take over one at a time, and the next when that one goes too", async () => {
    const successors = ["a", "b", "c"].map((id) => {
      const page = open(id);
      return { page, took: succession(page, "gone") };
    });
    await vi.advanceTimersByTimeAsync(30_000);
    while (successors.length) {
      const first = successors.filter(({ took }) => took.done);
      expect(first).toHaveLength(1);
      first[0].page.close();
      successors.splice(successors.indexOf(first[0]), 1);
      await vi.advanceTimersByTimeAsync(10_000);
    }
  });
});
