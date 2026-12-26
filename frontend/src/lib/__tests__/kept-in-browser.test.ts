// @vitest-environment jsdom
import { IDBFactory } from "fake-indexeddb";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { forgetWhatIsKept, openShelf } from "../kept-in-browser";

// Writes land when their transaction completes, which the shelf does not
// make its callers wait for: it then clears them from its journal, however
// long a busy machine takes over it.
async function written(): Promise<void> {
  await vi.waitFor(() => expect(localStorage.getItem("swage-kept-pending")).toBeNull(), { timeout: 4_000 });
}

describe("what the browser keeps for a person", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.stubGlobal("indexedDB", new IDBFactory());
  });

  afterEach(() => {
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

    await forgetWhatIsKept();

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

  it("keeps nothing, and says so to its caller, where the browser offers no storage", async () => {
    vi.stubGlobal("indexedDB", undefined);
    expect(await openShelf("this install")).toBeNull();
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

  it("replays a cleared draft from the synchronous journal when a reload cuts off IndexedDB", async () => {
    const first = await openShelf("this install");
    first!.put("draft-text:conv-1", "Name one garden flower.");
    await written();

    // Remove the draft and immediately reload without awaiting IndexedDB commit.
    // Simulate IndexedDB aborting the in-flight delete by leaving the old
    // value in IndexedDB while the synchronous localStorage journal still holds
    // the removal.
    const beforeRemove = await openShelf("this install");
    const journalBefore = localStorage.getItem("swage-kept-pending");
    expect(journalBefore).toBeNull();
    beforeRemove!.remove("draft-text:conv-1");
    const journalDuringSend = localStorage.getItem("swage-kept-pending");
    expect(journalDuringSend).not.toBeNull();
    // Restore the stale IndexedDB row to emulate an aborted transaction on reload.
    await written();
    first!.put("draft-text:conv-1", "Name one garden flower.");
    await written();
    localStorage.setItem("swage-kept-pending", journalDuringSend!);

    const reloaded = await openShelf("this install");
    expect(await reloaded!.get("draft-text:conv-1")).toBeUndefined();
    expect(await reloaded!.entries()).toEqual(new Map());
  });

  it("preserves a large retry picture verbatim across an immediate reload without substituting the draft picture", async () => {
    const first = await openShelf("this install");
    const composerPicture = { id: "draft-pic", name: "composer.png", url: "data:image/png;base64,Q09NUE9TRVI=" };
    first!.put("draft-pictures:conv-1", [composerPicture]);
    await written();

    const retryUrl = `data:image/png;base64,${"A".repeat(300_000)}`;
    const retrySend = {
      client_id: "retry-large",
      conversation_id: "conv-1",
      thread_id: null,
      content: "Retry with large picture",
      attachments: [{ kind: "image_url", url: retryUrl }],
      retry_of: "failed-turn-1",
      timestamp: "2026-12-26T00:00:00Z",
      state: "written",
    };
    first!.put("sent:retry-large", retrySend);

    // Snapshot the synchronous journal before IndexedDB commits, then abort
    // the IndexedDB write by removing the record after it lands and restoring
    // the pending journal snapshot (emulating an immediate reload cutting off IDB).
    const indexSnapshot = localStorage.getItem("swage-kept-pending");
    const valueSnapshot = localStorage.getItem("swage-kept-pending-v:sent:retry-large");
    expect(indexSnapshot).not.toBeNull();
    expect(valueSnapshot).not.toBeNull();
    await written();
    first!.remove("sent:retry-large");
    await written();
    localStorage.setItem("swage-kept-pending", indexSnapshot!);
    localStorage.setItem("swage-kept-pending-v:sent:retry-large", valueSnapshot!);

    const reloaded = await openShelf("this install");
    const replayed = await reloaded!.get("sent:retry-large") as typeof retrySend;
    expect(replayed).toEqual(retrySend);
    expect(replayed.attachments[0].url).toBe(retryUrl);
    expect(localStorage.getItem("swage-kept-pending")).toBeNull();
    expect(localStorage.getItem("swage-kept-pending-v:sent:retry-large")).toBeNull();
  });

  it("preserves a large draft picture across an immediate reload", async () => {
    const first = await openShelf("this install");
    const largeDraftPic = [{ id: "p-1", name: "big.png", url: `data:image/png;base64,${"B".repeat(300_000)}` }];
    first!.put("draft-pictures:conv-1", largeDraftPic);

    const indexSnapshot = localStorage.getItem("swage-kept-pending");
    const valueSnapshot = localStorage.getItem("swage-kept-pending-v:draft-pictures:conv-1");
    expect(indexSnapshot).not.toBeNull();
    expect(valueSnapshot).not.toBeNull();
    await written();
    first!.remove("draft-pictures:conv-1");
    await written();
    localStorage.setItem("swage-kept-pending", indexSnapshot!);
    localStorage.setItem("swage-kept-pending-v:draft-pictures:conv-1", valueSnapshot!);

    const reloaded = await openShelf("this install");
    expect(await reloaded!.get("draft-pictures:conv-1")).toEqual(largeDraftPic);
  });

  // A picture that alone is more than the browser's quick store holds.
  const oversized = {
    client_id: "big", conversation_id: "conv-1", content: "Every word of this", state: "waiting",
    attachments: [{ kind: "image_url", url: `data:image/png;base64,${"C".repeat(5_600_000)}` }],
  };

  it("keeps the words of a message whose picture is too large to keep at once, and says what it left out", async () => {
    const first = await openShelf("this install");
    first!.put("sent:big", oversized, ["attachments"]);
    const journal = localStorage.getItem("swage-kept-pending");
    // The reload cut off the browser's database before it had written.
    vi.stubGlobal("indexedDB", new IDBFactory());
    const claimed = await openShelf("this install");
    expect(await claimed!.get("sent:big")).toBeUndefined();
    localStorage.setItem("swage-kept-pending", journal!);

    const { attachments: _picture, ...words } = oversized;
    expect(await (await openShelf("this install"))!.get("sent:big")).toEqual({ ...words, left_out: ["attachments"] });
  });

  it("keeps the picture too where only the last change to its message was cut off", async () => {
    const first = await openShelf("this install");
    first!.put("sent:big", oversized, ["attachments"]);
    await written();
    first!.put("sent:big", { ...oversized, state: "written" }, ["attachments"]);
    const journal = localStorage.getItem("swage-kept-pending");
    await written();
    first!.put("sent:big", oversized, ["attachments"]);
    await written();
    localStorage.setItem("swage-kept-pending", journal!);

    expect(await (await openShelf("this install"))!.get("sent:big")).toEqual({ ...oversized, state: "written" });
  });

  it("keeps the words where a picture just fits and leaves the journal no room", async () => {
    const shelf = await openShelf("this install");
    // Ten characters short of all that the test's localStorage holds.
    const slot = "swage-kept-pending-v:sent:big";
    const withPicture = (url: string) => ({ ...oversized, attachments: [{ kind: "image_url", url }] });
    const around = slot.length + JSON.stringify(withPicture("")).length;
    shelf!.put("sent:big", withPicture("C".repeat(5_000_000 - around - 10)), ["attachments"]);
    const entry = JSON.parse(localStorage.getItem("swage-kept-pending")!).entries["sent:big"];
    expect(entry.op).toBe("put_partly");
    expect(entry.value.content).toBe(oversized.content);
    expect(localStorage.getItem(slot)).toBeNull();
    await written();
    expect(localStorage.getItem("swage-kept-pending")).toBeNull();
  });
});
