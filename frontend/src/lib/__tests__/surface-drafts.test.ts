/**
 * What a person is writing about surfaces, kept by what it was written for:
 * one surface's writing is never another's, nor one library entry's, and a
 * save that settles after the person dropped a draft brings nothing back.
 */
import { describe, it, expect } from "vitest";
import { createSurfaceDrafts, NOTHING_WRITTEN, NO_NEW_SURFACE, writing } from "../stores/surface-drafts";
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
    drafts.write(FIRST, (now) => ({ ...now, title: writing("A new name") }));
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
    from: { name, description: "A plan", tags: ["ops"] },
    name,
    description: "A plan",
    tags: ["ops"],
    newTags: "",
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
    drafts.entries.open("entry-1", { ...edit("Plan"), saving: true });
    drafts.entries.close("entry-1");
    drafts.entries.change("entry-1", { saving: false, error: "Could not save change." });

    expect(drafts.entries.all).toEqual({});
  });
});
