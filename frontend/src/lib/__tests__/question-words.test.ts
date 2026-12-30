import { describe, expect, it } from "vitest";
import { allowedWords, answerWords, reachWords, rememberedForWords, standingYesWords } from "../question-words";

describe("the words for a question about a tool call", () => {
  it("names a trusted skill and where it is kept", () => {
    const subject = { kind: "skill" as const, name: "demo", directory: "/skills/demo", digest: "1234567890abcdef" };
    expect(allowedWords(subject)).toBe("Trust demo and its scripts (/skills/demo)");
  });

  it("names the tool alone where the tool is asked about as a whole", () => {
    const subject = { kind: "tool_call" as const, tool: "shell" };
    expect(allowedWords(subject)).toBe("Run shell");
  });

  it("names the action an answer is for where the tool is asked about by action", () => {
    const subject = { kind: "tool_call" as const, tool: "page_act", action: "click" };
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

describe("the words for an answer", () => {
  it("says what each kind of question would do", () => {
    expect(answerWords({ kind: "tool_call", tool: "shell" })).toMatchObject({ allow: "Allow", deny: "Don’t allow" });
    expect(answerWords({ kind: "keep_change", change: "the model" })).toMatchObject({ allow: "Keep it", deny: "Put it back" });
    expect(answerWords({ kind: "unrestricted" })).toMatchObject({ allow: "Switch", deny: "Don’t switch" });
    expect(answerWords({ kind: "sign_in", site: "https://example.org", session_id: "s1" })).toMatchObject({
      allow: "Open the page", deny: "Not now",
    });
  });

  it("says whom a kept one is for", () => {
    const schedules = (id: string) => (id === "s1" ? "Back up the photos" : undefined);
    const words = (rememberedFor: Parameters<typeof rememberedForWords>[0]) =>
      rememberedForWords(rememberedFor, undefined, undefined, schedules);
    expect(words({ scope: "schedule", schedule_id: "s1" })).toBe("every time the schedule “Back up the photos” runs");
    expect(words({ scope: "schedule", schedule_id: "s2" })).toBe("in the runs of one schedule");
    expect(words({ scope: "agent", agent_id: "steward" })).toBe("for the agent steward");
    expect(words({ scope: "everywhere" })).toBe("everywhere");
  });

  it("says what one for longer than this once allows", () => {
    const shell = { kind: "tool_call" as const, tool: "shell" };
    expect(standingYesWords(shell, "once")).toBeNull();
    expect(standingYesWords(shell, "session")).toBe("Allows, for this conversation: Run shell, whatever it is given");
    expect(standingYesWords({ kind: "location", path: "/srv/notes", access: "read" }, "everywhere")).toBe(
      "Allows, for every agent, everywhere: Read /srv/notes",
    );
  });

  it("says how long a yes for this once lasts", () => {
    const login = { kind: "resource" as const, resource: { item: { kind: "login" as const, name: "Bank" } } };
    const service = { kind: "resource" as const, resource: { item: { kind: "local_service" as const, path: "/run/x.sock" } } };
    const untilDone = "until the agent has finished this turn";
    expect(reachWords("once", { kind: "tool_call", tool: "shell" })).toBe("just this once");
    expect(reachWords("once", login)).toBe("for this command");
    expect(reachWords("once", { kind: "location", path: "/srv/notes", access: "write" })).toBe(untilDone);
    expect(reachWords("once", service)).toBe(untilDone);
    expect(reachWords("once", { kind: "location", path: "/srv/notes", access: "write" }, "action")).toBe("for this action");
    expect(reachWords("once", service, "action")).toBe("for this action");
    expect(reachWords("session", login)).toBe("for this conversation");
  });

  it("describes a website grant as contacting the host, not only using the browser", () => {
    const site = { kind: "site" as const, host: "example.org" };
    const siteResource = { kind: "resource" as const, resource: { item: { kind: "site" as const, host: "example.org" } } };
    expect(allowedWords(site)).toBe("Contact example.org");
    expect(allowedWords(siteResource)).toBe("Contact example.org");
  });

  it("lists everything a schedule was allowed at once", () => {
    expect(allowedWords({
      kind: "schedule_needs",
      schedule_id: "s1",
      needs: [{ item: { kind: "administrator" } }, { item: { kind: "folder", path: "/srv/photos", access: "write" } }],
    })).toBe("Run commands as an administrator; Read and write /srv/photos");
  });
});
