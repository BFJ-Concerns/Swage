import { describe, expect, it } from "vitest";

import { deletionOutcome, scheduleName } from "../deletion-words";
import { listed } from "../utils/listed";

describe("scheduleName", () => {
  it("names a schedule by its message, as plain words", () => {
    expect(scheduleName("Read the **inbox** folder\nand summarise it")).toBe("“Read the inbox folder and summarise it”");
  });

  it("takes only the opening of a long message", () => {
    const name = scheduleName(`Check ${"the post ".repeat(40)}`);
    expect(name.length).toBeLessThanOrEqual(82);
    expect(name.endsWith("…”")).toBe(true);
  });
});

describe("listed", () => {
  it("joins names as a sentence does", () => {
    expect(listed(["a"])).toBe("a");
    expect(listed(["a", "b"])).toBe("a and b");
    expect(listed(["a", "b", "c"])).toBe("a, b and c");
  });
});

describe("deletionOutcome", () => {
  it("has nothing to tell of a deletion that kept no folder and deleted no schedule", () => {
    expect(deletionOutcome("session", { folders_kept: [], changes_kept: [], schedules_deleted: [] })).toEqual([]);
  });

  it("tells of each folder kept, with its path and the reason given", () => {
    expect(deletionOutcome("session", {
      folders_kept: [
        { path: "/home/sam/.swage/workspaces/notes", because: "you allowed other sessions to use /home/sam/.swage/workspaces/notes" },
        { path: "/srv/shared", because: "it could not be removed (permission denied)." },
      ],
      changes_kept: [], schedules_deleted: [],
    })).toEqual([
      "The folder /home/sam/.swage/workspaces/notes was kept, because you allowed other sessions to use /home/sam/.swage/workspaces/notes.",
      "The folder /srv/shared was kept, because it could not be removed (permission denied).",
    ]);
  });

  it("tells of an agent's change that stays, as the gateway words it", () => {
    const kept = "“local:second” still answers in new conversations. You can choose another in Settings.";
    expect(deletionOutcome("session", { folders_kept: [], changes_kept: [kept], schedules_deleted: [] })).toEqual([kept]);
  });

  it("names the schedules deleted with a session or a topic by their messages", () => {
    expect(deletionOutcome("session", {
      folders_kept: [],
      changes_kept: [], schedules_deleted: [{ id: "s1", message: "Read the inbox" }],
    })).toEqual(["The schedule “Read the inbox” was deleted with the session."]);
    expect(deletionOutcome("topic", {
      folders_kept: [],
      changes_kept: [], schedules_deleted: [{ id: "s1", message: "Read the inbox" }, { id: "s2", message: "Water the plants" }],
    })).toEqual(["The schedules “Read the inbox” and “Water the plants” were deleted with the topic."]);
  });
});
