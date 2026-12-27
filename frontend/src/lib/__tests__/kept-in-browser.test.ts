// @vitest-environment jsdom
import { IDBFactory, IDBObjectStore } from "fake-indexeddb";
import { saveInline } from "./fixtures/inline-picture";
import { get } from "svelte/store";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { forgetDraftsForTest, keepDrafts, prepareRescue } from "../stores/drafts";
import { createStreamingStore, type KeptSend } from "../stores/streaming";
import { forgetWhatIsKept, keepsBetweenVisits, openShelf } from "../kept-in-browser";

const PENDING = "swage-kept-pending:";

/** What is set down for the browser's database and not yet in it, by key. */
function pending(): string[] {
  return Object.keys(localStorage).filter((key) => key.startsWith(PENDING)).map((key) => key.slice(PENDING.length));
}

// Writes land when their transaction completes, which the shelf does not
// make its callers wait for: it then clears what it set down of them,
// however long a busy machine takes over it.
async function written(): Promise<void> {
  await vi.waitFor(() => expect(pending()).toEqual([]), { timeout: 4_000 });
}

/**
 * Have the browser's database take no write, as one with no room left does,
 * and as one does whose page is reloaded before it has written. `make` asks
 * for the writes; the database takes them again once they have failed.
 */
async function withNoRoom(make: () => void | Promise<unknown>, allowDeletes = false): Promise<void> {
  const warned = vi.spyOn(console, "warn").mockImplementation(() => {});
  const refuse = function (this: { transaction: IDBTransaction }): IDBRequest {
    this.transaction.abort();
    return {} as IDBRequest;
  };
  const put = vi.spyOn(IDBObjectStore.prototype, "put").mockImplementation(refuse);
  const remove = allowDeletes ? undefined : vi.spyOn(IDBObjectStore.prototype, "delete").mockImplementation(refuse);
  try {
    await make();
    await vi.waitFor(() => expect(warned).toHaveBeenCalled(), { timeout: 4_000 });
  } finally {
    put.mockRestore();
    remove?.mockRestore();
    warned.mockRestore();
  }
}

describe("what the browser keeps for a person", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.stubGlobal("indexedDB", new IDBFactory());
  });

  afterEach(() => {
    forgetDraftsForTest();
    vi.unstubAllGlobals();
  });

  it("is there when the page is opened again by the same install and sign-in", async () => {
    const first = await openShelf("this install");
    first!.put("draft-text:conv-1", "half a thought");
    first!.put("sent:send-1", { content: "on its way" });
    await written();

    const again = await openShelf("this install");
    expect(await again!.get("draft-text:conv-1")).toBe("half a thought");
    expect(await again!.entries()).toEqual(new Map<string, unknown>([
      ["draft-text:conv-1", "half a thought"],
      ["sent:send-1", { content: "on its way" }],
    ]));
  });

  it("is removed unread where another install, or another sign-in, opens the page", async () => {
    const first = await openShelf("this install");
    first!.put("draft-text:conv-1", "not for the next person");
    await written();

    const other = await openShelf("another install");
    expect(await other!.entries()).toEqual(new Map());

    // Nor is it there for the first again: it was removed, not hidden.
    const back = await openShelf("this install");
    expect(await back!.entries()).toEqual(new Map());
  });

  it("is removed when someone pairs the browser afresh", async () => {
    const first = await openShelf("this install");
    first!.put("draft-text:conv-1", "written before the pairing");
    await written();
    await withNoRoom(() => first!.put("draft-text:conv-2", "not yet in the browser's database"));

    await forgetWhatIsKept();
    expect(pending()).toEqual([]);

    const paired = await openShelf("this install");
    expect(await paired!.entries()).toEqual(new Map());
  });

  it("forgets a record that is removed", async () => {
    const shelf = await openShelf("this install");
    shelf!.put("draft-text:conv-1", "cleared by the person");
    shelf!.remove("draft-text:conv-1");
    await written();

    expect(await (await openShelf("this install"))!.entries()).toEqual(new Map());
  });

  it("keeps nothing, and says so to its caller and the page, where the browser offers no storage", async () => {
    expect(await openShelf("this install")).not.toBeNull();
    expect(get(keepsBetweenVisits)).toBe(true);
    vi.stubGlobal("indexedDB", undefined);
    expect(await openShelf("this install")).toBeNull();
    expect(get(keepsBetweenVisits)).toBe(false);
    await expect(forgetWhatIsKept()).resolves.toBeUndefined();
  });

  it("stops a tab left open on an earlier install from writing into another install's storage", async () => {
    const oldTab = await openShelf("install-a");
    oldTab!.put("draft-text:conv-1", "from install a");
    await written();

    // Another install opens at the same address and claims storage.
    const newTab = await openShelf("install-b");
    newTab!.put("draft-text:conv-2", "from install b");
    await written();

    // The old tab tries to write a draft after install-b claimed storage.
    oldTab!.put("draft-text:conv-1", "leaked from install a");
    oldTab!.remove("draft-text:conv-2");
    await written();

    const reopened = await openShelf("install-b");
    expect(await reopened!.entries()).toEqual(new Map<string, unknown>([
      ["draft-text:conv-2", "from install b"],
    ]));
  });

  it("leaves a cleared draft cleared where the page is reloaded before the browser has written it", async () => {
    const shelf = await openShelf("this install");
    shelf!.put("draft-text:conv-1", "Name one garden flower.");
    await written();
    await withNoRoom(() => shelf!.remove("draft-text:conv-1"));

    const reloaded = await openShelf("this install");
    expect(await reloaded!.get("draft-text:conv-1")).toBeUndefined();
    expect(await reloaded!.entries()).toEqual(new Map());
    // It is written on that opening, and is no longer waiting to be.
    await written();
    expect(await reloaded!.entries()).toEqual(new Map());
  });

  it.each([
    ["a message sent again", "sent:retry-large", {
      client_id: "retry-large", conversation_id: "conv-1", thread_id: null, content: "Retry with large picture",
      attachments: [{ kind: "image_url", url: `data:image/png;base64,${"A".repeat(300_000)}` }],
      retry_of: "failed-turn-1", timestamp: "2026-12-26T00:00:00Z", state: "written",
    }],
    ["a draft", "draft-pictures:conv-1", [
      { id: "p-1", name: "big.png", url: `data:image/png;base64,${"B".repeat(300_000)}` },
    ]],
  ])("has the whole of a large picture of %s after an immediate reload", async (_whose, key, value) => {
    const shelf = await openShelf("this install");
    await withNoRoom(() => shelf!.put(key, value));

    const reloaded = await openShelf("this install");
    expect(await reloaded!.get(key)).toEqual(value);
    await written();
    expect(await reloaded!.get(key)).toEqual(value);
  });

  async function openPageStore(page: string) {
    const shelf = (await openShelf("this install"))!;
    await keepDrafts(shelf);
    const sendMessage = vi.fn(() => false);
    const store = createStreamingStore({
      page,
      conversationStore: {
        activeConversation: { id: "conv-1", messages: [] },
        appendOptimisticUserMessage: vi.fn(), appendAssistantMessage: vi.fn(),
      },
      connectionStore: { sendMessage },
      keptSends: {
        put: (send) => shelf.put("sent:" + send.client_id, send),
        remove: (id) => shelf.remove("sent:" + id),
      },
    });
    return { shelf, store, sendMessage };
  }

  it.each(["waiting", "written"])(
    "preserves a %s message in shared storage when a different tab deletes its session", async (state) => {
      vi.stubGlobal("BroadcastChannel", undefined);
      const sender = await openPageStore("sender");
      const attachments = [{ kind: "image_url" as const, url: "data:image/png;base64,YQ==" }];
      await sender.store.startTurn("Keep the plan", null, null, null, attachments);
      const [key] = (await sender.shelf.entries()).keys();
      const id = key.slice("sent:".length);
      if (state === "written") sender.store.messagesWritten("conv-1", [id]);
      await written();

      const deleting = await openPageStore("deleting");
      const successor = await openPageStore("successor");
      for (const tab of [deleting, successor]) {
        const send = await tab.shelf.get(key) as KeptSend;
        expect(send).toMatchObject({ state, attachments });
        tab.store.takeUpKeptSends([send], 0, "open");
        expect(tab.store.streamFor("conv-1").waitingSends).toEqual([]);
      }
      deleting.store.forgetSends("conv-1");
      await written();
      // Deliver the shared storage state before either page learns of the deletion.
      for (const tab of [sender, successor]) {
        await tab.store.syncKeptSendFromStorage(id, () => tab.shelf.get(key));
      }
      expect(sender.store.hasKeptSend("conv-1", id)).toBe(true);
      const rescue = () => successor.store.forgetSends("conv-1", (sends) => prepareRescue("conv-1", sends));
      await rescue();
      const inherited = await successor.shelf.get(key) as KeptSend;
      expect(inherited).toMatchObject({ state, attachments });
      const readAt = successor.store.keptSendChanges;
      successor.store.takeUpKeptSends([inherited], readAt, "closed");
      await rescue();
      successor.store.takeUpKeptSends([inherited], readAt, "closed");
      expect(successor.store.hasKeptSend("conv-1", id)).toBe(false);
      await written();
      const reloaded = (await openShelf("this install"))!;
      expect(await reloaded.get(key)).toBeUndefined();
      expect(await reloaded.get("draft-text:unstarted")).toBe("Keep the plan");
      expect(await reloaded.get("draft-pictures:unstarted")).toEqual([expect.objectContaining({ url: attachments[0].url })]);
    },
  );

  it.each(["queued", "queued before acknowledgement", "running", "answered", "missing", "never reconnected"])(
    "checks a saved waiting message after reopening when it was %s", async (outcome) => {
      vi.stubGlobal("BroadcastChannel", undefined);
      const first = await openPageStore("first");
      const attachments = [{ kind: "image_url" as const, url: "data:image/png;base64,YQ==" }];
      await first.store.startTurn("Hello", null, null, null, attachments);
      await written();
      const [[key, saved]] = [...await first.shelf.entries()] as [string, KeptSend][];
      expect(saved).toMatchObject({ state: "waiting", content: "Hello", attachments });
      const id = saved.client_id;
      const queued = {
        id: "queue-1", client_id: id, thread_id: "root", origin: "user" as const,
        content: saved.content, attachments, queued_at: saved.timestamp,
      };
      if (outcome !== "never reconnected") {
        // Admission flushes the frame even when neither store can save the new state.
        localStorage.setItem("full", "x".repeat(4_999_990));
        await withNoRoom(async () => {
          first.store.messagesWritten("conv-1", [id]);
          first.store.connectionReplaced("conv-1", new Set([id]));
          expect(first.store.streamFor("conv-1").awaitingConnection.size).toBe(0);
          if (outcome === "queued") {
            first.store.handleServerEvent({ type: "message_queued", session_id: "conv-1", queued }, "conv-1");
            expect(first.store.adriftSends("conv-1")).toHaveLength(1);
          }
          expect(await first.shelf.get(key)).toEqual(saved);
        }, true);
        localStorage.removeItem("full");
      }

      const { shelf, store, sendMessage } = await openPageStore("next");
      const reopened = await shelf.get(key) as KeptSend;
      expect(reopened).toEqual(saved);
      store.takeUpKeptSends([reopened]);
      expect(store.givenBackIn).toEqual([]);
      const looking = store.sendsLookedFor("conv-1", null);
      expect(looking.has(id)).toBe(true);
      const messages = outcome === "answered" || outcome === "running" ? [{
        ...queued, role: "user" as const, timestamp: saved.timestamp, turn_id: "turn-1",
        turn_state: outcome === "answered" ? "completed" as const : "pending" as const,
      }] : [];
      store.reconcileWaitingSends("conv-1", null, messages, outcome.startsWith("queued") ? [queued] : [], looking);
      expect(sendMessage).not.toHaveBeenCalled();
      if (outcome === "missing" || outcome === "never reconnected") {
        expect(store.streamFor("conv-1").refusedSends).toEqual([expect.objectContaining({
          client_id: id, content: "Hello", attachments, reason: expect.stringContaining("was not sent"),
        })]);
      } else {
        expect(store.givenBackIn).toEqual([]);
        expect(store.streamFor("conv-1").waitingSends).toEqual([]);
        if (outcome === "answered") expect(await shelf.get(key)).toBeUndefined();
        else expect(await shelf.get(key)).toMatchObject({ state: "held", attachments });
      }
    },
  );

  // A picture that alone is more than the browser's quick store holds.
  const oversized = {
    client_id: "big", conversation_id: "conv-1", content: "Every word of this", state: "waiting",
    attachments: [{ kind: "image_url", url: `data:image/png;base64,${"C".repeat(5_600_000)}` }],
  };

  it.each([
    ["draft", "none"], ["draft", "grouped"], ["draft", "standalone"],
    ["send", "none"], ["send", "grouped"], ["send", "standalone"],
  ] as const)("keeps an inline picture in the original %s if only its reference fits (pending update = %s)", async (from, update) => {
    const shelf = (await openShelf("this install"))!;
    const draft = [{ id: "photo", name: "photo.png", url: oversized.attachments[0].url }];
    const source = from === "draft" ? "draft-pictures:conv-1" : "sent:big";
    const destination = from === "draft" ? "sent:big" : "draft-pictures:conv-1";
    const original = from === "draft" ? draft : oversized;
    const moved = from === "draft" ? oversized : draft;
    await saveInline(source, original);
    expect(await shelf.get(source)).toEqual(original);
    const move = () => shelf.together!(() => {
      shelf.put(destination, moved);
      shelf.remove(source);
    });
    await withNoRoom(async () => {
      // Move immediately, before the preceding write can commit or fail.
      if (update === "grouped") shelf.together!(() => shelf.put(source, original));
      if (update === "standalone") shelf.put(source, original);
      expect(await move()).toBe(false);
      expect(await move()).toBe(false);
    });
    const reopened = (await openShelf("this install"))!;
    expect(await reopened.get(source)).toEqual(original);
    expect(await reopened.get(destination)).toBeUndefined();
    await move();
    expect(await reopened.get(source)).toBeUndefined();
    expect(await reopened.get(destination)).toEqual(moved);
  });

  it("keeps a picture through a failed move, a resend and recovery until its last use is cleared", async () => {
    const first = (await openShelf("this install"))!;
    const key = "draft-pictures:conv-1";
    const url = oversized.attachments[0].url;
    const original = { id: "p-1", name: "map.png", url };
    first.put(key, [original]);
    await written();

    const other = (await openShelf("this install"))!;
    expect(await other.get(key)).toHaveLength(1);
    const changed = vi.fn();
    other.onChangedElsewhere(changed);
    const retry = { ...oversized, client_id: "retry", state: "written" };
    await withNoRoom(async () => {
      first.together!(() => {
        first.put("sent:big", oversized);
        first.remove(key);
      });
      await vi.waitFor(() => expect(changed).toHaveBeenCalledWith(key));
      expect(await other.get(key)).toBeUndefined();
      expect(await other.get("sent:big")).toEqual(oversized);
      other.together!(() => {
        other.put("sent:retry", retry);
        other.remove("sent:big");
      });
      // Reopening can commit the deletions before any put succeeds.
      const reopened = (await openShelf("this install"))!;
      expect(await reopened.entries()).toEqual(new Map([["sent:retry", retry]]));
    }, true);

    const recovered = (await openShelf("this install"))!;
    await written();
    expect(await recovered.get("sent:retry")).toEqual(retry);
    recovered.together!(() => {
      recovered.put(key, [original, { ...original, id: "p-2" }]);
      recovered.remove("sent:retry");
    });
    await written();
    recovered.put(key, [original]);
    await written();
    expect(await recovered.get(key)).toEqual([original]);
    recovered.remove(key);
    await written();
    // A hidden picture would still consume space after the user cleared it.
    const database = await new Promise<IDBDatabase>((resolve, reject) => {
      const request = indexedDB.open("swage-kept");
      request.onsuccess = () => resolve(request.result);
      request.onerror = () => reject(request.error);
    });
    try {
      await vi.waitFor(async () => {
        const keys = await new Promise<IDBValidKey[]>((resolve, reject) => {
          const request = database.transaction("kept").objectStore("kept").getAllKeys();
          request.onsuccess = () => resolve(request.result);
          request.onerror = () => reject(request.error);
        });
        expect(keys).toEqual(["owner"]);
      });
    } finally {
      database.close();
    }
  });

  it("waits for every picture when only one of two was staged on the first save", async () => {
    const shelf = (await openShelf("this install"))!;
    const small = { kind: "image_url", url: "data:image/png;base64,AAAA" };
    const both = { ...oversized, attachments: [small, ...oversized.attachments] };
    const move = () => shelf.together!(() => {
      shelf.put("draft-pictures:conv-1", both.attachments);
      shelf.remove("sent:big");
    });
    await withNoRoom(async () => {
      shelf.put("sent:big", both);
      expect(await move()).toBe(false);
    });
    const reopened = (await openShelf("this install"))!;
    expect(await reopened.get("sent:big")).toMatchObject({ attachments: [small], left_out: ["attachments"] });
    expect(await reopened.get("draft-pictures:conv-1")).toBeUndefined();
    await move();
    expect(await reopened.get("draft-pictures:conv-1")).toEqual(both.attachments);
    expect(await reopened.get("sent:big")).toBeUndefined();
  });

  it("retries a picture still in memory on a later change once there is room", async () => {
    const shelf = (await openShelf("this install"))!;
    await withNoRoom(() => shelf.put("sent:big", oversized));
    const held = { ...oversized, state: "held" };
    shelf.put("sent:big", held);
    await written();
    expect(await (await openShelf("this install"))!.get("sent:big")).toEqual(held);
  });

  it("keeps the words of a message whose picture is too large to keep at once, and says what it left out", async () => {
    const shelf = await openShelf("this install");
    await withNoRoom(() => shelf!.put("sent:big", oversized));

    const { attachments: _picture, ...words } = oversized;
    expect(await (await openShelf("this install"))!.get("sent:big")).toEqual({ ...words, left_out: ["attachments"] });
  });

  it("keeps the only pending picture when a refusal leaves no room for the whole message", async () => {
    const shelf = (await openShelf("this install"))!;
    const waiting = { ...oversized, attachments: [{ kind: "image_url", url: "data:image/png;base64,AAAA" }] };
    await withNoRoom(() => shelf.put("sent:big", waiting));
    const refused = { ...waiting, state: "returned", reason: "The plugin refused this picture" };
    const write = Storage.prototype.setItem;
    const quota = vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key, value) {
      if (value.includes("image_url")) throw new DOMException("Full", "QuotaExceededError");
      write.call(this, key, value);
    });
    try {
      await withNoRoom(() => shelf.put("sent:big", refused));
    } finally {
      quota.mockRestore();
    }
    const reopened = (await openShelf("this install"))!;
    expect(await reopened.get("sent:big")).toMatchObject({ attachments: waiting.attachments });
  });

  it("leaves only the later picture in the draft when the first goes with a send", async () => {
    const shelf = (await openShelf("this install"))!;
    const later = { kind: "image_url", url: "data:image/png;base64,AAAA" };
    const original = [...oversized.attachments, later];
    shelf.put("draft-pictures:conv-1", original);
    expect(await shelf.get("draft-pictures:conv-1")).toHaveLength(2);
    await withNoRoom(() => shelf.together!(() => {
      shelf.put("sent:big", oversized);
      shelf.put("draft-pictures:conv-1", [later]);
    }));
    const records = await (await openShelf("this install"))!.entries();
    expect(records.get("draft-pictures:conv-1")).toEqual([later]);
    expect(records.get("sent:big")).toEqual(oversized);
  });

  it("keeps the picture too where only the last change to its message was cut off", async () => {
    const shelf = await openShelf("this install");
    shelf!.put("sent:big", oversized);
    await written();
    await withNoRoom(() => shelf!.put("sent:big", { ...oversized, state: "written" }));

    const reloaded = await openShelf("this install");
    expect(await reloaded!.get("sent:big")).toEqual({ ...oversized, state: "written" });
    await written();
    expect(await reloaded!.get("sent:big")).toEqual({ ...oversized, state: "written" });
  });

  it("still opens, and reads everything, where the browser has no room to write", async () => {
    const shelf = await openShelf("this install");
    shelf!.put("draft-text:conv-1", "written while there was room");
    shelf!.put("sent:send-1", { content: "sent while there was room" });
    await written();

    await withNoRoom(async () => {
      shelf!.put("draft-text:conv-2", "written once it was full");
      await vi.waitFor(() => expect(console.warn).toHaveBeenCalled(), { timeout: 4_000 });

      const everything = new Map<string, unknown>([
        ["draft-text:conv-1", "written while there was room"],
        ["draft-text:conv-2", "written once it was full"],
        ["sent:send-1", { content: "sent while there was room" }],
      ]);
      // However often the page is opened, and whatever that tries to write.
      for (let opening = 0; opening < 2; opening += 1) {
        const opened = await openShelf("this install");
        expect(opened).not.toBeNull();
        expect(await opened!.entries()).toEqual(everything);
        expect(await opened!.get("draft-text:conv-2")).toBe("written once it was full");
      }
    });
    expect(pending()).toEqual(["draft-text:conv-2"]);

    // With room again, the next opening writes what was waiting.
    const opened = await openShelf("this install");
    await written();
    expect(await opened!.get("draft-text:conv-2")).toBe("written once it was full");
  });

  it("leaves what another tab has set down where it is", async () => {
    const here = await openShelf("this install");
    const there = await openShelf("this install");
    await withNoRoom(() => there!.put("draft-text:conv-2", "written in the other tab"));

    here!.put("draft-text:conv-1", "written in this one");
    await vi.waitFor(() => expect(pending()).toEqual(["draft-text:conv-2"]), { timeout: 4_000 });
    expect(await here!.get("draft-text:conv-2")).toBe("written in the other tab");
  });

  it("puts nothing older over a change made while an earlier one is written again", async () => {
    const shelf = await openShelf("this install");
    await withNoRoom(() => shelf!.put("draft-text:conv-1", "cut off"));

    const reloaded = await openShelf("this install");
    reloaded!.put("draft-text:conv-1", "typed since");
    await written();
    expect(await reloaded!.get("draft-text:conv-1")).toBe("typed since");
  });

  it("moves text and saved pictures back into drafts when writes fail", async () => {
    const shelf = await openShelf("this install");
    shelf!.put("sent:small", { content: "A few words" });
    shelf!.put("sent:big", oversized);
    await written();
    await withNoRoom(() => {
      shelf!.together!(() => {
        shelf!.put("draft-text:conv-1", "A few words");
        shelf!.remove("sent:small");
      });
    });
    // The saved picture can move back to a draft by reference.
    await withNoRoom(() => {
      shelf!.together!(() => {
        shelf!.put("draft-text:conv-2", oversized.content);
        shelf!.put("draft-pictures:conv-2", oversized.attachments);
        shelf!.remove("sent:big");
      });
    });

    expect(await (await openShelf("this install"))!.entries()).toEqual(new Map<string, unknown>([
      ["draft-text:conv-1", "A few words"],
      ["draft-text:conv-2", oversized.content],
      ["draft-pictures:conv-2", oversized.attachments],
    ]));
  });
});
