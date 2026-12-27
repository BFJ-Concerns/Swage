/**
 * What a person is writing about surfaces, kept by what it was written for:
 * one surface's writing is never another's, nor one library entry's, and a
 * save that settles after the person dropped a draft brings nothing back.
 */
import { describe, it, expect } from "vitest";
import { createSurfaceDrafts, NOTHING_WRITTEN, NOT_ADDED, NO_NEW_SURFACE, writing } from "../stores/surface-drafts";
import type { EntryEdit } from "../stores/surface-drafts";

const FIRST = "surface-1";
const SECOND = "surface-2";

describe("what is being written on a surface", () => {
  it("is nothing on a surface nobody has written on", () => {
    const drafts = createSurfaceDrafts();
    expect(drafts.onSurface(FIRST)).toEqual(NOTHING_WRITTEN);
    expect(drafts.newSurface("session-1")).toEqual(NO_NEW_SURFACE);
  });

  it("keeps each surface's writing apart from every other's", () => {
    const drafts = createSurfaceDrafts();
    drafts.notes.open(FIRST, "module-1", writing("On the first"));
    drafts.titles.open(FIRST, writing("A new name"));
    drafts.edits.open(SECOND, "module-1", { ...writing("# On the second"), revision: 2, newer: null });

    expect(drafts.onSurface(FIRST).notes).toEqual({ "module-1": writing("On the first") });
    expect(drafts.onSurface(FIRST).title).toEqual(writing("A new name"));
    expect(drafts.onSurface(FIRST).edits).toEqual({});
    expect(drafts.onSurface(SECOND).notes).toEqual({});
    expect(drafts.onSurface(SECOND).title).toBeNull();
    expect(drafts.onSurface(SECOND).edits["module-1"]?.text).toBe("# On the second");
  });

  it("holds a note for each module, and drops one without touching the rest", () => {
    const drafts = createSurfaceDrafts();
    drafts.notes.open(FIRST, "module-1", writing("One"));
    drafts.notes.open(FIRST, "module-2", writing("Two"));
    drafts.notes.change(FIRST, "module-2", { text: "Two, reworded", saving: true });
    drafts.notes.close(FIRST, "module-1");

    expect(drafts.onSurface(FIRST).notes).toEqual({
      "module-2": { text: "Two, reworded", saving: true, error: null },
    });
  });

  it("brings nothing back when a save settles after the person dropped what it was saving", () => {
    const drafts = createSurfaceDrafts();
    drafts.rewordings.open(FIRST, "note-1", { ...writing("Reworded"), saving: true });
    drafts.rewordings.close(FIRST, "note-1");
    // The save that was out fails, and says so to a draft that is gone.
    drafts.rewordings.change(FIRST, "note-1", { saving: false, error: "Could not save this note." });

    expect(drafts.onSurface(FIRST).rewordings).toEqual({});
  });
});

describe("a save's answer", () => {
  it("settles the draft that sent it, with what was typed into it since", () => {
    const drafts = createSurfaceDrafts();
    drafts.edits.open(FIRST, "module-1", { ...writing("# Sent"), revision: 3, newer: null });
    const answer = drafts.edits.send(FIRST, "module-1");
    expect(drafts.onSurface(FIRST).edits["module-1"]).toMatchObject({ saving: true, error: null });
    drafts.edits.change(FIRST, "module-1", { text: "# Sent, and more" });

    const reached = answer((held) => (held.text === "# Sent" ? null : { revision: 4 }));

    expect(reached).toBe(true);
    expect(drafts.onSurface(FIRST).edits["module-1"]).toEqual({
      text: "# Sent, and more", revision: 4, newer: null, saving: false, error: null,
    });
  });

  it("drops the draft that sent it where the answer leaves nothing of it to keep", () => {
    const drafts = createSurfaceDrafts();
    drafts.notes.open(FIRST, "module-1", writing("Check the dates"));
    const answer = drafts.notes.send(FIRST, "module-1");

    expect(answer(() => null)).toBe(true);
    expect(drafts.onSurface(FIRST).notes).toEqual({});
  });

  it("is none of a draft begun in its place, whatever that one holds", () => {
    const drafts = createSurfaceDrafts();
    drafts.titles.open(FIRST, writing("A new name"));
    const answer = drafts.titles.send(FIRST);
    // Dropped while the save was out, and begun again with the same words.
    drafts.titles.close(FIRST);
    drafts.titles.open(FIRST, writing("A new name"));

    expect(answer(() => ({ error: "That title is taken" }))).toBe(false);
    expect(answer(() => null)).toBe(false);
    expect(drafts.onSurface(FIRST).title).toEqual(writing("A new name"));
  });

  it("is none of a draft opened over the one that sent it, without a drop between", () => {
    const drafts = createSurfaceDrafts();
    drafts.edits.open(FIRST, "module-1", { ...writing("# Sent"), revision: 3, newer: null });
    const answer = drafts.edits.send(FIRST, "module-1");
    drafts.edits.open(FIRST, "module-1", { ...writing("# Begun again"), revision: 3, newer: null });

    expect(answer(() => null)).toBe(false);
    expect(drafts.onSurface(FIRST).edits["module-1"]?.text).toBe("# Begun again");
  });

  it("reaches its own draft and not the same module's on another surface, nor another kind of draft there", () => {
    const drafts = createSurfaceDrafts();
    drafts.notes.open(FIRST, "module-1", writing("On the first"));
    drafts.notes.open(SECOND, "module-1", writing("On the second"));
    drafts.rewordings.open(FIRST, "module-1", writing("A rewording"));
    const answer = drafts.notes.send(FIRST, "module-1");

    answer(() => null);

    expect(drafts.onSurface(FIRST).notes).toEqual({});
    expect(drafts.onSurface(SECOND).notes).toEqual({ "module-1": writing("On the second") });
    expect(drafts.onSurface(FIRST).rewordings).toEqual({ "module-1": writing("A rewording") });
  });

  it("goes nowhere when nothing was there to send", () => {
    const drafts = createSurfaceDrafts();
    const answer = drafts.librarySaves.send(FIRST);
    drafts.librarySaves.open(FIRST, { name: "Plan", description: "", tags: [], newTag: "", saving: false, error: null });

    expect(answer(() => null)).toBe(false);
    expect(drafts.onSurface(FIRST).librarySave?.name).toBe("Plan");
  });
});

describe("what is said of a surface apart from any draft", () => {
  it("is kept beside the drafts and leaves them as they are", () => {
    const drafts = createSurfaceDrafts();
    drafts.titles.open(FIRST, writing("A new name"));
    drafts.say(FIRST, { error: "Could not move this module." });
    drafts.say(FIRST, { librarySaved: "Saved to the library as “Plan”." });

    expect(drafts.onSurface(FIRST)).toEqual({
      ...NOTHING_WRITTEN,
      title: writing("A new name"),
      error: "Could not move this module.",
      librarySaved: "Saved to the library as “Plan”.",
    });
    expect(drafts.onSurface(SECOND)).toEqual(NOTHING_WRITTEN);
  });
});

describe("a library entry being added to a session", () => {
  it("is kept by its session and its entry, and forgotten when told", () => {
    const drafts = createSurfaceDrafts();
    expect(drafts.addition("session-1", "entry-1")).toEqual(NOT_ADDED);
    drafts.writeAddition("session-1", "entry-1", { ...NOT_ADDED, adding: true });

    expect(drafts.addition("session-1", "entry-1").adding).toBe(true);
    expect(drafts.addition("session-1", "entry-2")).toEqual(NOT_ADDED);
    expect(drafts.addition("session-2", "entry-1")).toEqual(NOT_ADDED);

    drafts.writeAddition("session-1", "entry-1", null);
    expect(drafts.addition("session-1", "entry-1")).toEqual(NOT_ADDED);
  });
});

describe("the form that makes a new surface", () => {
  it("is each session's own", () => {
    const drafts = createSurfaceDrafts();
    drafts.writeNewSurface("session-1", { open: true, title: "Boreal plan" });
    drafts.writeNewSurface("session-1", { entryId: "saved" });

    expect(drafts.newSurface("session-1")).toEqual({ ...NO_NEW_SURFACE, open: true, title: "Boreal plan", entryId: "saved" });
    expect(drafts.newSurface("session-2")).toEqual(NO_NEW_SURFACE);
  });
});

describe("the change being made to a library entry", () => {
  const edit = (name: string): EntryEdit => ({
    from: { name, description: "A plan", tags: ["ops"], updated_at: "2026-10-01T10:00:00Z" },
    name,
    description: "A plan",
    removed: [],
    added: [],
    newTag: "",
    saving: false,
    error: null,
  });

  it("is each entry's own, and one is dropped without touching another", () => {
    const drafts = createSurfaceDrafts();
    drafts.entries.open("entry-1", edit("Plan"));
    drafts.entries.open("entry-2", edit("Rota"));
    drafts.entries.change("entry-2", { name: "Night rota" });
    drafts.entries.close("entry-1");

    expect(drafts.entries.all).toEqual({ "entry-2": { ...edit("Rota"), name: "Night rota" } });
  });

  it("stays dropped when its save settles afterwards", () => {
    const drafts = createSurfaceDrafts();
    drafts.entries.open("entry-1", edit("Plan"));
    const answer = drafts.entries.send("entry-1");
    drafts.entries.close("entry-1");

    expect(answer(() => ({ error: "Could not save change." }))).toBe(false);
    expect(drafts.entries.all).toEqual({});
  });
});
