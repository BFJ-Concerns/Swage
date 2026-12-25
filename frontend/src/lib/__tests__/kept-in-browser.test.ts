// @vitest-environment jsdom
import { IDBFactory } from "fake-indexeddb";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { forgetWhatIsKept, openShelf } from "../kept-in-browser";

// Writes land when their transaction completes, which the shelf does not
// make its callers wait for: a read begun after one is queued behind it.
async function written(): Promise<void> {
  await new Promise((resolve) => setTimeout(resolve, 0));
}

describe("what the browser keeps for a person", () => {
  beforeEach(() => {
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
});
