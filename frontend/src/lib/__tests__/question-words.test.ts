import { describe, expect, it } from "vitest";
import { allowLabel, allowedWords, refuseLabel } from "../question-words";

describe("the words for a question about a tool call", () => {
  it("identifies the version of a trusted skill separately from the shell", () => {
    const subject = { kind: "skill" as const, name: "demo", directory: "/skills/demo", digest: "1234567890abcdef" };
    expect(allowLabel(subject, "once")).toBe("Allow once");
    expect(allowLabel(subject, "topic")).toBe("Trust demo in this topic");
    expect(allowedWords(subject)).toBe("Trust demo and its scripts (/skills/demo, version 1234567890ab)");
  });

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

  it("names the secret and the site where a call would enter one", () => {
    const subject = {
      kind: "secret" as const,
      secret_id: "00000000-0000-0000-0000-000000000001",
      name: "Library card",
      site: "https://example.org",
    };
    expect(allowLabel(subject, "session")).toBe("Allow Library card on https://example.org for this session");
    expect(allowedWords(subject)).toBe("Enter the secret Library card on https://example.org");
  });

  it("says what may be done with a folder, and names a login and another machine", () => {
    const words = (item: object, machine?: string) =>
      allowedWords({ kind: "resource", resource: { item, machine } } as never);
    expect(words({ kind: "folder", path: "/srv/notes", access: "read" })).toBe("Read /srv/notes");
    expect(words({ kind: "folder", path: "/srv/notes", access: "write" })).toBe("Read and write /srv/notes");
    expect(words({ kind: "login", name: "mail" })).toContain("mail");
    expect(words({ kind: "login", name: "mail" }, "laptop")).toContain("laptop");
  });
});

it("offers to go and do what only the person can, and to leave it for now", () => {
  const subject = {
    kind: "sign_in" as const, site: "https://example.org", session_id: "00000000-0000-0000-0000-000000000001",
  };
  expect(allowLabel(subject, "once")).toBe("Open the page");
  expect(refuseLabel(subject, false)).toBe("Not now");
  expect(refuseLabel({ kind: "unsandboxed" }, false)).toBe("Deny");
});
