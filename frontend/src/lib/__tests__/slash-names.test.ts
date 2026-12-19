import { describe, expect, it } from "vitest";
import { slashContext } from "../slash-names";

const at = (text: string) => slashContext(text, text.length);

describe("slashContext", () => {
  it("reads the name around the caret", () => {
    expect(slashContext("Use /no here", "Use /no".length)).toEqual({
      query: "no", start: 4, end: 7, following: "",
    });
    expect(slashContext("Use /note.", "Use /no".length)?.following).toBe("te");
  });

  it.each([
    "``x /no``",
    "see `/no` here",
    "``a ` /no``",
    "```sh\n/no",
    "````\n```\n/no",
    "~~~\n/no",
    "> ~~~\n> /no",
    "Example:\n\n- ~~~~\n  /no",
    "Example:\n\n    /no",
  ])("offers nothing inside code: %j", (text) => {
    expect(at(text)).toBeNull();
  });

  it.each([
    "/no",
    "Try /no",
    "``a`` /no",
    "Try \\` then /no",
    "a stray ` then /no",
    "``unclosed /no",
    "```\ncode\n```\n/no",
    "> quoted /no",
  ])("offers a name in prose: %j", (text) => {
    expect(at(text)?.query).toBe("no");
  });

  it("offers nothing for a path", () => {
    expect(slashContext("a/no", 4)).toBeNull();
  });
});
