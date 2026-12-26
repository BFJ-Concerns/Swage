import { get } from "svelte/store";
import { describe, expect, it } from "vitest";

import type { Shelf } from "../kept-in-browser";
import {
  addDraftPictures, appendToDraft, clearDraftRetry, discardDraft, draftOf, drafts, forgetDraftsForTest, keepDrafts,
  keepTogether, moveDraft, removeDraftPictures, UNSTARTED_SESSION, writeDraftText,
} from "../stores/drafts";

/** A browser's kept records, held in memory, with a way to change one as another tab would. */
function shelfHolding(records: Record<string, unknown> = {}) {
  const kept = new Map(Object.entries(records));
  const listeners: ((key: string) => void)[] = [];
  const shelf: Shelf = {
    entries: async () => new Map(kept),
    get: async (key) => kept.get(key),
    put: (key, value) => { kept.set(key, value); },
    remove: (key) => { kept.delete(key); },
    onChangedElsewhere: (listener) => { listeners.push(listener); },
  };
  return {
    shelf,
    kept,
    changeElsewhere(key: string, value: unknown) {
      if (value === undefined) kept.delete(key);
      else kept.set(key, value);
      for (const listener of listeners) listener(key);
    },
  };
}

const picture = { name: "chart.png", url: "data:image/png;base64,Y2hhcnQ=" };

describe("a draft", () => {
  it("is its conversation's, and another conversation's is left alone", () => {
    writeDraftText("first", "to the first");
    writeDraftText("second", "to the second");
    addDraftPictures("first", [picture]);

    expect(draftOf(get(drafts), "first").text).toBe("to the first");
    expect(draftOf(get(drafts), "first").pictures).toMatchObject([picture]);
    expect(draftOf(get(drafts), "second")).toEqual({ text: "to the second", pictures: [] });
    expect(draftOf(get(drafts), "third")).toEqual({ text: "", pictures: [] });
  });

  it("goes after what is already written where the person now is", () => {
    writeDraftText(UNSTARTED_SESSION, "begun before the session");
    addDraftPictures(UNSTARTED_SESSION, [picture]);
    writeDraftText("created", "already here");

    moveDraft(UNSTARTED_SESSION, "created");

    expect(draftOf(get(drafts), "created").text).toBe("already here\n\nbegun before the session");
    expect(draftOf(get(drafts), "created").pictures).toMatchObject([picture]);
    expect(get(drafts).has(UNSTARTED_SESSION)).toBe(false);
  });

  it("loses only the pictures that were removed", () => {
    addDraftPictures("first", [picture, { name: "second.png", url: "data:image/png;base64,c2Vjb25k" }]);
    const [first] = draftOf(get(drafts), "first").pictures;

    removeDraftPictures("first", [first.id]);

    expect(draftOf(get(drafts), "first").pictures.map(({ name }) => name)).toEqual(["second.png"]);
  });
});

describe("drafts kept in the browser", () => {
  it("are there again when the page next opens", async () => {
    const { shelf, kept } = shelfHolding();
    await keepDrafts(shelf);
    writeDraftText("first", "typed before the reload");
    addDraftPictures("first", [picture]);
    writeDraftText(UNSTARTED_SESSION, "for a session not yet started");
    const keptBeforeReload = Object.fromEntries(kept);

    // The page is opened afresh: nothing is in hand until what was kept is read.
    forgetDraftsForTest();
    await keepDrafts(shelfHolding(keptBeforeReload).shelf);

    expect(draftOf(get(drafts), "first").text).toBe("typed before the reload");
    expect(draftOf(get(drafts), "first").pictures).toMatchObject([picture]);
    expect(draftOf(get(drafts), UNSTARTED_SESSION).text).toBe("for a session not yet started");
  });

  it("keep nothing of a draft that was sent or cleared", async () => {
    const { shelf, kept } = shelfHolding();
    await keepDrafts(shelf);
    writeDraftText("first", "about to be sent");
    addDraftPictures("first", [picture]);

    discardDraft("first");

    expect([...kept.keys()]).toEqual([]);
  });

  it("do not write the pictures again at each keystroke", async () => {
    const { shelf } = shelfHolding();
    const written: string[] = [];
    await keepDrafts({ ...shelf, put: (key, value) => { written.push(key); shelf.put(key, value); } });
    addDraftPictures("first", [picture]);

    writeDraftText("first", "a");
    writeDraftText("first", "ab");

    expect(written).toEqual(["draft-pictures:first", "draft-text:first", "draft-text:first"]);
  });

  it("leave a draft begun before they were read as the person has it", async () => {
    writeDraftText("first", "typed as the page opened");

    await keepDrafts(shelfHolding({ "draft-text:first": "kept from before" }).shelf);

    expect(draftOf(get(drafts), "first").text).toBe("typed as the page opened");
  });

  it("follow what another tab of the browser writes", async () => {
    const { shelf, changeElsewhere } = shelfHolding();
    await keepDrafts(shelf);

    changeElsewhere("draft-text:first", "written in the other tab");
    await Promise.resolve();
    await Promise.resolve();
    expect(draftOf(get(drafts), "first").text).toBe("written in the other tab");

    changeElsewhere("draft-text:first", undefined);
    await Promise.resolve();
    await Promise.resolve();
    expect(get(drafts).has("first")).toBe(false);
  });

  it("pass over a kept record that is not a draft's", async () => {
    await keepDrafts(shelfHolding({
      "draft-text:first": 7,
      "draft-pictures:first": [{ id: "one", name: "kept.png", url: "data:image/png;base64,a2VwdA==" }, "not a picture"],
      "something-else": "left alone",
    }).shelf);

    expect(draftOf(get(drafts), "first")).toEqual({
      text: "",
      pictures: [{ id: "one", name: "kept.png", url: "data:image/png;base64,a2VwdA==" }],
    });
  });

  it("do not let a deleted draft come back from a stale cross-tab read", async () => {
    const pendingReads: Array<() => void> = [];
    const { shelf, kept, changeElsewhere } = shelfHolding({ "draft-text:first": "old text" });
    const delayedShelf: Shelf = {
      ...shelf,
      get: (key) => new Promise((resolve) => {
        const snapshot = kept.get(key);
        pendingReads.push(() => resolve(snapshot));
      }),
    };
    forgetDraftsForTest();
    await keepDrafts(delayedShelf);

    // Another tab changes the draft; its async read begins while text is present.
    changeElsewhere("draft-text:first", "from other tab");
    const staleResolvers = pendingReads.splice(0);
    // This tab deletes the draft before that read finishes.
    discardDraft("first");
    expect(get(drafts).has("first")).toBe(false);

    // The older cross-tab read resolves later and must not resurrect the draft.
    for (const resolve of staleResolvers) resolve();
    await Promise.resolve();
    await Promise.resolve();
    expect(get(drafts).has("first")).toBe(false);
  });

  it("do not resurrect a draft discarded before browser storage finished opening", async () => {
    forgetDraftsForTest();
    discardDraft("first");
    const { shelf, kept } = shelfHolding({ "draft-text:first": "kept from before" });

    await keepDrafts(shelf);

    expect(get(drafts).has("first")).toBe(false);
    expect(kept.has("draft-text:first")).toBe(false);
  });

  it("keeps a restored retry link across reloads and tabs, and drops it when cleared or moved to another session", async () => {
    const { shelf, kept, changeElsewhere } = shelfHolding();
    await keepDrafts(shelf);

    appendToDraft("conv-1", "Retry me", [], { turnId: "failed-turn-4", threadId: "branch-2" });
    expect(draftOf(get(drafts), "conv-1").retry).toEqual({ turnId: "failed-turn-4", threadId: "branch-2" });
    expect(kept.get("draft-retry:conv-1")).toEqual({ turnId: "failed-turn-4", threadId: "branch-2" });

    // Simulate page reload into a fresh store reading the same browser shelf.
    forgetDraftsForTest();
    await keepDrafts(shelf);
    expect(draftOf(get(drafts), "conv-1")).toEqual({
      text: "Retry me",
      pictures: [],
      retry: { turnId: "failed-turn-4", threadId: "branch-2" },
    });

    // Moving the draft to another session does not carry the original turn id.
    moveDraft("conv-1", "unstarted");
    expect(draftOf(get(drafts), "unstarted").text).toBe("Retry me");
    expect(draftOf(get(drafts), "unstarted").retry).toBeUndefined();
    expect(kept.has("draft-retry:conv-1")).toBe(false);

    // Another tab writing a retry draft updates this tab too.
    kept.set("draft-text:conv-2", "Tab 2 retry");
    changeElsewhere("draft-retry:conv-2", { turnId: "failed-turn-9", threadId: null });
    await Promise.resolve();
    await Promise.resolve();
    expect(draftOf(get(drafts), "conv-2").retry).toEqual({ turnId: "failed-turn-9", threadId: null });

    clearDraftRetry("conv-2");
    expect(draftOf(get(drafts), "conv-2").retry).toBeUndefined();
    expect(draftOf(get(drafts), "conv-2").text).toBe("Tab 2 retry");
  });

  it("move from one place to another in one write, with whatever else goes with them", async () => {
    const { shelf: kept } = shelfHolding();
    const writes: string[][] = [];
    let gathering = 0;
    const record = (change: string) => {
      if (gathering === 0) writes.push([change]);
      else writes.at(-1)!.push(change);
    };
    const shelf: Shelf = {
      ...kept,
      put: (key, value) => { record(`put ${key}`); kept.put(key, value); },
      remove: (key) => { record(`remove ${key}`); kept.remove(key); },
      together: (changes) => {
        if (gathering === 0) writes.push([]);
        gathering += 1;
        changes();
        gathering -= 1;
      },
    };
    await keepDrafts(shelf);
    writeDraftText("first", "half a thought");
    addDraftPictures("first", [picture]);
    writes.length = 0;

    keepTogether(() => {
      moveDraft("first", UNSTARTED_SESSION);
      shelf.remove("sent:elsewhere");
    });

    expect(writes).toEqual([[
      `put draft-text:${UNSTARTED_SESSION}`, `put draft-pictures:${UNSTARTED_SESSION}`,
      "remove draft-text:first", "remove draft-pictures:first", "remove sent:elsewhere",
    ]]);
  });

  it("follow a change made in another tab while they were being read", async () => {
    const { shelf, kept, changeElsewhere } = shelfHolding({ "draft-text:first": "as it was" });
    const reading = Promise.withResolvers<Map<string, unknown>>();
    const taken = keepDrafts({ ...shelf, entries: () => reading.promise });
    const asRead = new Map(kept);
    changeElsewhere("draft-text:first", undefined);
    reading.resolve(asRead);
    await taken;

    expect(get(drafts).has("first")).toBe(false);
  });
});
