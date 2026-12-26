// @vitest-environment jsdom
import { IDBFactory } from "fake-indexeddb";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { forgetWhatIsKept, openShelf } from "../kept-in-browser";

// Writes land when their transaction completes, which the shelf does not
// make its callers wait for: a read begun after one is queued behind it.
async function written(): Promise<void> {
  await new Promise((resolve) => setTimeout(resolve, 20));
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
});
