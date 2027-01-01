import { describe, expect, it } from "vitest";
import {
  answer, creation, dayOf, draftDetails, draftFor, draftOf, draftProblem, emptyDraft, endWords, fetchCommand, loginChange, whoWords,
} from "../logins";
import type { LoginRequest } from "../protocol/LoginRequest";
import type { SecretResponse } from "../protocol/SecretResponse";

const login = (over: Partial<SecretResponse> = {}): SecretResponse => ({
  id: "l1", name: "work mail", material_kind: "password", owner_kind: "operator", backend_kind: "managed",
  scope_kind: "global", reference: "secret://managed/l1", metadata: {}, status: "active",
  created_at: "2026-12-01T00:00:00Z", updated_at: "2026-12-01T00:00:00Z", details: {}, ...over,
});

const request: LoginRequest = {
  id: "r1", session_id: "s1", agent_id: "writer", name: "mail", purpose: "To send the newsletter",
  material_kind: "token", username: "ada@example.org", state: "waiting", created_at: "2026-12-01T00:00:00Z",
};

describe("a login as it is entered", () => {
  it("goes to the agent that asked and nobody else until the person says otherwise", () => {
    const draft = { ...draftFor(request), value: "s3cret" };
    expect(answer(draft)).toEqual({
      name: "mail", value: "s3cret", material_kind: "token", site: null,
      details: {
        purpose: "To send the newsletter", username: "ada@example.org", agents: ["writer"],
        waits_for_yes: false, kept_until: null,
      },
    });
  });

  it("is kept for one website where one is named, and called after it where it has no name", () => {
    const stored = creation(emptyDraft({ address: "example.org/login", value: "hunter2" }));
    expect(stored).toMatchObject({ name: "example.org", scope_kind: "site", scope_id: "https://example.org" });
    expect(creation(emptyDraft({ name: "mail", value: "x" }))).not.toHaveProperty("scope_id");
  });

  it("is kept through the whole of its last day", () => {
    const { kept_until } = draftDetails(emptyDraft({ end: "date", lastDay: "2027-01-31" }));
    if (kept_until?.kind !== "date") throw new Error("a date was chosen");
    const end = new Date(kept_until.at);
    expect(dayOf(end)).toBe("2027-01-31");
    expect(end.getHours()).toBe(23);
  });

  it("keeps the moment it ends when something else is changed", () => {
    const kept_until = { kind: "date" as const, at: "2027-01-31T14:05:06.789Z" };
    const draft = draftOf(login({ details: { kept_until } }));
    expect(draftDetails({ ...draft, purpose: "Backups" }).kept_until).toEqual(kept_until);
    const moved = draftDetails({ ...draft, lastDay: "2027-03-01" }).kept_until;
    expect(moved?.kind === "date" && dayOf(new Date(moved.at))).toBe("2027-03-01");
    expect(endWords(kept_until, () => "")).not.toContain("end of");
  });

  it("opens to be changed as it was saved", () => {
    const details = {
      purpose: "Backups", username: "ada", agents: ["writer"], waits_for_yes: true,
      kept_until: { kind: "schedule" as const, schedule_id: "n1" },
    };
    expect(draftDetails(draftOf(login({ details })))).toEqual(details);
    const conversation = { ...details, kept_until: { kind: "conversation" as const, session_id: "s1" } };
    expect(draftDetails(draftOf(login({ details: conversation })))).toEqual(conversation);
  });

  it("treats agents as one unordered choice and never merges incompatible grants or expiry choices", () => {
    const initial = draftOf(login({ details: { agents: ["writer", "reader"] } }));
    const current = login({ details: {
      agents: ["writer", "reader", "gardener"],
      kept_until: { kind: "schedule", schedule_id: "n1" },
    } });
    expect(loginChange(initial, { ...initial, agents: ["reader", "writer"] }, current).details)
      .toMatchObject(current.details);
    expect(() => loginChange(initial, { ...initial, agents: [] }, current)).toThrow("who may use");
    expect(() => loginChange(initial, { ...initial, anyAgent: true }, current)).toThrow("who may use");
    expect(() => loginChange(initial, { ...initial, end: "date", lastDay: "2030-01-01" }, current))
      .toThrow("how long to keep");
    expect(loginChange(initial, { ...initial, end: "schedule", scheduleId: "n1" }, current).details)
      .toMatchObject(current.details);
  });

  it("says what is missing", () => {
    expect(draftProblem(emptyDraft({ value: "x" }), true)).toBe("Give the login a name.");
    expect(draftProblem(emptyDraft({ name: "mail" }), true)).toBe("Enter the password.");
    expect(draftProblem(emptyDraft({ name: "mail" }), false)).toBeNull();
    expect(draftProblem(emptyDraft({ name: "mail", value: "x", address: "not a site" }), true)).toContain("example.org");
    expect(draftProblem(emptyDraft({ name: "mail", value: "x", end: "date" }), true)).toBe("Choose the last day to keep it.");
  });
});

describe("a stored login in words", () => {
  const agents = [{ id: "writer", display_name: "Writer" }, { id: "researcher", display_name: "Researcher" }];

  it("says who may use it", () => {
    expect(whoWords({}, agents)).toBe("Any agent");
    expect(whoWords({ agents: [] }, agents)).toBe("No agent");
    expect(whoWords({ agents: ["writer", "researcher"], waits_for_yes: true }, agents))
      .toBe("Writer and Researcher only, asking you first when prompts apply");
    expect(whoWords({ agents: ["gone"] }, agents)).toBe("gone only");
  });

  it("says how long it is kept", () => {
    expect(endWords(null, () => "")).toBeNull();
    expect(endWords({ kind: "schedule", schedule_id: "n1" }, () => "the schedule “Back up”"))
      .toBe("Kept until the schedule “Back up” finishes or is deleted");
  });

  it("gives the command a program fetches it with, and none for a website's own", () => {
    expect(fetchCommand(login({ name: "mail" }))).toBe("swage-login mail");
    expect(fetchCommand(login())).toBe("swage-login 'work mail'");
    expect(fetchCommand(login({ name: "ada's" }))).toBe(`swage-login 'ada'\\''s'`);
    expect(fetchCommand(login({ name: "-odd" }))).toBe("swage-login -- -odd");
    expect(fetchCommand(login({ name: "login:mail" }))).toBe("swage-login login:login:mail");
    expect(fetchCommand(login({ scope_kind: "site", scope_id: "https://example.org" }))).toBeNull();
  });
});
