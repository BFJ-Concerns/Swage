import { describe, expect, it } from "vitest";
import { allowLabel, allowedWords } from "../question-words";

describe("the words for a question about a tool call", () => {
  it("names the tool alone where the tool is asked about as a whole", () => {
    const subject = { kind: "tool_call" as const, tool: "shell" };
    expect(allowLabel(subject, "session")).toBe("Allow shell for this session");
    expect(allowedWords(subject)).toBe("Run shell");
  });

  it("names the action an answer is for where the tool is asked about by action", () => {
    const subject = { kind: "tool_call" as const, tool: "page_act", action: "click" };
    expect(allowLabel(subject, "everywhere")).toBe("Allow page_act click everywhere");
    expect(allowedWords(subject)).toBe("Run page_act click");
  });

  it("says so where a call of such a tool named no action", () => {
    const subject = { kind: "tool_call" as const, tool: "page_act", action: "" };
    expect(allowedWords(subject)).toBe("Run page_act with no action named");
  });
});
