import { describe, expect, it } from "vitest";
import { choiceLabel, choicesOf, matchingChoices, namedChoice, offeredChoice, type SettingsChoice } from "../settings-choices";

const tools: SettingsChoice[] = [
  { value: "shell", description: "Runs a command on the machine.", group: "Built in" },
  { value: "web_search", description: "Searches the web for pages.", group: "Built in" },
  { value: "web_fetch", description: "Reads a page from the web.", group: "Built in" },
  { value: "notes_search", description: "Finds a note by what it says.", group: "From the plugin notes" },
  { value: "local/fast", label: "Quick one", description: "small on local", group: "local" },
];

describe("what the installation offers a setting", () => {
  it("reads one catalogue's choices, and none before the catalogues are read", () => {
    const offered = { catalogues: [{ catalogue: "tool" as const, choices: tools }] };
    expect(choicesOf(offered, "tool")).toBe(tools);
    expect(choicesOf(offered, "voice_model")).toEqual([]);
    expect(choicesOf(null, "tool")).toEqual([]);
  });

  it("calls a choice by its own name where it has one, and by what it holds otherwise", () => {
    expect(choiceLabel(tools[0])).toBe("shell");
    expect(choiceLabel(tools[4])).toBe("Quick one");
    expect(choiceLabel({ value: "plain", label: "" })).toBe("plain");
  });

  it("finds a choice by what it does, for someone who has never seen its name", () => {
    expect(matchingChoices(tools, "command").map((choice) => choice.value)).toEqual(["shell"]);
    expect(matchingChoices(tools, "page web").map((choice) => choice.value)).toEqual(["web_search", "web_fetch"]);
    expect(matchingChoices(tools, "plugin notes").map((choice) => choice.value)).toEqual(["notes_search"]);
    expect(matchingChoices(tools, "QUICK").map((choice) => choice.value)).toEqual(["local/fast"]);
    expect(matchingChoices(tools, "nothing like it")).toEqual([]);
    expect(matchingChoices(tools, "  ")).toEqual(tools);
  });

  it("puts a name that starts with what was typed before one that only mentions it", () => {
    expect(matchingChoices(tools, "search").map((choice) => choice.value)).toEqual(["web_search", "notes_search"]);
    expect(matchingChoices(tools, "web").map((choice) => choice.value)).toEqual(["web_search", "web_fetch"]);
    const named = [
      { value: "research_notes", description: "Keeps notes." },
      { value: "notes", description: "Other notes." },
      { value: "notes_search" },
      { value: "journal", description: "Holds notes too." },
    ];
    expect(matchingChoices(named, "notes").map((choice) => choice.value))
      .toEqual(["notes", "notes_search", "research_notes", "journal"]);
  });

  it("knows the choice typed text names outright, by what it holds or what it is called", () => {
    expect(namedChoice(tools, " shell ")).toBe(tools[0]);
    expect(namedChoice(tools, "quick one")).toBe(tools[4]);
    expect(namedChoice(tools, "local/fast")).toBe(tools[4]);
    expect(namedChoice(tools, "Shell")).toBe(tools[0]);
    expect(namedChoice(tools, "she")).toBeUndefined();
    expect(offeredChoice(tools, "Shell")).toBeUndefined();
  });
});
