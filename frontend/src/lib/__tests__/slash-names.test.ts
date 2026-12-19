import { describe, expect, it } from "vitest";
import { openInCode, slashContext } from "../slash-names";

describe("openInCode", () => {
  it.each([
    ["plain", false],
    ["a `span", true],
    ["a `span` closed", false],
    ["``a ` b", true],
    ["``a ` b``", false],
    ["first `para\n\nsecond", false],
    ["```sh\ncode", true],
    ["```sh\ncode\n```\n", false],
    ["````\n```\n", true],
    ["~~~\nx\n~~~\n", false],
    ["    ```\nindented", true],
    ["``` has ` tick\n", true],
  ])("%j is in code: %s", (text, expected) => {
    expect(openInCode(text)).toBe(expected);
  });
});

describe("slashContext", () => {
  it("reads the name around the caret", () => {
    expect(slashContext("Use /no here", "Use /no".length)).toEqual({
      query: "no", start: 4, end: 7, following: "",
    });
    expect(slashContext("Use /note.", "Use /no".length)?.following).toBe("te");
  });

  it("offers nothing inside code or a path", () => {
    expect(slashContext("``x /no", "``x /no".length)).toBeNull();
    expect(slashContext("a/no", 4)).toBeNull();
  });
});
