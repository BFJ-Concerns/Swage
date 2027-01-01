// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";
import LoginsPanel from "../components/settings/LoginsPanel.svelte";
import { createSeparateLogin, changeLogin } from "../api/operator";
import type { ServerEvent } from "../types";
import { loginDrafts } from "../login-drafts.svelte";
import * as generated from "../protocol/client";
import { emptySettings } from "./fixtures/settings";

vi.mock("../protocol/client", () => ({
  listSecrets: vi.fn(), getSecret: vi.fn(), rotateSecret: vi.fn(), revokeSecret: vi.fn(),
  restoreSecret: vi.fn(), removeSecret: vi.fn(), listLoginRequests: vi.fn(), storeRequestedLogin: vi.fn(),
  declineLoginRequest: vi.fn(), allowStoredLogin: vi.fn(),
}));
vi.mock("../api/agent-definitions", () => ({
  listEffectiveAgentDefinitions: vi.fn(async (topic: string | null) => [
    { id: "writer", display_name: "Writer", source_scope: "global" },
    ...(topic ? [{ id: "gardener", display_name: "Gardener", source_scope: "topic" }] : []),
  ]),
  globalAgentDefinitions: vi.fn(async () => ({ definitions: [{ id: "tidier", display_name: "Tidier" }] })),
}));
vi.mock("../api/topics", () => ({
  listTopics: vi.fn(async () => [{ id: "general", name: "General", isGeneral: true }, { id: "t1", name: "Allotment" }]),
}));
vi.mock("../api/operator", () => ({
  createSeparateLogin: vi.fn(),
  changeLogin: vi.fn(),
  listSchedules: vi.fn(async () => ({ schedules: [
    { id: "n1", message: "Back up the notes", status: "paused" },
    { id: "n2", message: "Finished", status: "completed" },
  ] })),
  fetchScheduleRuns: vi.fn(async () => ({ runs: [] })),
}));

const secret = (over: object = {}) => ({
  id: "l1", name: "Library card", material_kind: "password", owner_kind: "operator", backend_kind: "managed",
  scope_kind: "global", scope_id: null, reference: "secret://managed/l1", metadata: {}, details: {},
  status: "active", created_at: "2026-12-01T00:00:00Z", updated_at: "2026-12-01T00:00:00Z", ...over,
});
const holds = (...secrets: object[]) => vi.mocked(generated.listSecrets).mockResolvedValue({ secrets, problems: [] } as never);
const asks = (...requests: object[]) => vi.mocked(generated.listLoginRequests).mockResolvedValue({ requests } as never);

let component: ReturnType<typeof mount>;
let signal: (event: ServerEvent) => void;
beforeEach(() => {
  holds();
  asks();
  vi.mocked(generated.getSecret).mockResolvedValue(secret());
  vi.mocked(changeLogin).mockResolvedValue(secret());
});
afterEach(() => {
  unmount(component);
  document.body.innerHTML = "";
  vi.clearAllMocks();
  // As a reload of the page does.
  for (const key of Object.keys(loginDrafts)) delete loginDrafts[key];
});
async function settle() {
  for (let i = 0; i < 12; i++) await new Promise((resolve) => setTimeout(resolve, 0));
}
async function open(settings = emptySettings(), savedStore = settings.logins) {
  component = mount(LoginsPanel, {
    target: document.body,
    props: {
      settings, savedStore, refusals: {},
      openChannel: () => ({ onSignal: (handler) => { signal = handler; }, onReconnect: () => {}, close: () => {} }),
    },
  });
  await settle();
}
const button = (label: string) => Array.from(document.querySelectorAll("button"))
  .find((entry) => (entry.getAttribute("aria-label") ?? entry.textContent?.trim()) === label)!;
function field(label: string): HTMLInputElement {
  const entry = Array.from(document.querySelectorAll("label"))
    .find((candidate) => candidate.querySelector("span")?.textContent === label)!;
  return document.getElementById(entry.htmlFor) as HTMLInputElement;
}
function type(input: HTMLInputElement, value: string) {
  input.value = value;
  input.dispatchEvent(new Event("input", { bubbles: true }));
}

it("shows what each login is for, who may use it, how long it is kept and when it was last used", async () => {
  holds(
    secret({
      last_used_at: "2026-12-20T09:30:00Z",
      details: { purpose: "Renewing books", username: "ada", agents: ["writer", "tidier"], kept_until: { kind: "schedule", schedule_id: "n1" } },
    }),
    secret({ id: "k1", name: "Model key", material_kind: "provider_key", presented_by_swage: "a model provider's key" }),
  );
  await open();
  const yours = document.querySelector('[aria-label="Your logins"]')!;
  expect(yours.querySelectorAll("li")).toHaveLength(1);
  for (const words of [
    "Library card", "Renewing books", "Password for ada", "Writer and Tidier only", "Last used", "“Back up the notes”",
    "swage-login 'Library card'",
  ]) expect(yours.textContent).toContain(words);
  expect(document.querySelector('[aria-label="Swage credentials"]')!.textContent).toContain("Model key");
});

it("adds a login, and keeps what was typed where it is not stored", async () => {
  await open();
  expect(document.body.textContent).toContain("No logins stored yet.");
  button("Add a login").click();
  await settle();
  type(field("Name"), "Work mail");
  type(field("Password"), "hunter2");
  vi.mocked(createSeparateLogin).mockRejectedValueOnce(new Error("A login called “Work mail” is already stored."));
  button("Store login").click();
  await settle();
  expect(document.querySelector("[role=alert]")!.textContent).toContain("already stored");
  expect(field("Password").value).toBe("hunter2");

  vi.mocked(createSeparateLogin).mockResolvedValueOnce(secret() as never);
  button("Store login").click();
  await settle();
  expect(createSeparateLogin).toHaveBeenLastCalledWith(expect.objectContaining({
    name: "Work mail", material_kind: "password", owner_kind: "operator", scope_kind: "global", value: "hunter2",
    details: expect.objectContaining({ agents: null, waits_for_yes: false, kept_until: null }),
  }));
  expect(document.querySelector('input[type="password"]')).toBeNull();
  expect(document.querySelector("[role=status]")!.textContent).toContain("Stored Work mail.");
});

it("changes what is kept with a login without asking for its value", async () => {
  const current = secret({ details: { agents: ["writer"], username: "ada" } });
  holds(current);
  vi.mocked(generated.getSecret).mockResolvedValue(current);
  await open();
  button("Change Library card").click();
  await settle();
  expect(document.querySelector('input[type="password"]')).toBeNull();
  type(field("Purpose"), "Renewing books");
  button("Save").click();
  await settle();
  expect(changeLogin).toHaveBeenCalledWith(current, {
    name: "Library card",
    details: { purpose: "Renewing books", username: "ada", agents: ["writer"], waits_for_yes: false, kept_until: null },
  });
});

it("saves an edit over a rename, a new grant and limits set while the form was open", async () => {
  holds(secret({ details: { agents: ["writer"] } }));
  await open();
  button("Change Library card").click();
  await settle();
  type(field("Purpose"), "Renewing books");
  const details = {
    agents: ["writer", "gardener"], waits_for_yes: true, username: "ada",
    kept_until: { kind: "date", at: "2030-01-02T12:00:00Z" },
  };
  const current = secret({ name: "Books", details, updated_at: "2026-12-22T11:11:11.123456Z" });
  holds(current);
  signal({ type: "session_updated", session_id: "s1" });
  await settle();
  expect(field("Name").value).toBe("Library card");
  expect(generated.getSecret).not.toHaveBeenCalled();
  vi.mocked(generated.getSecret).mockResolvedValue(current);
  button("Save").click();
  await settle();
  expect(generated.getSecret).toHaveBeenCalledWith("l1");
  expect(changeLogin).toHaveBeenCalledWith(current, {
    name: "Books", details: { ...details, purpose: "Renewing books" },
  });
  expect(document.body.textContent).toContain("Saved changes to Books.");
});

it("refuses conflicting edits, keeps the draft and opens on the latest details after Cancel", async () => {
  holds(secret());
  await open();
  button("Change Library card").click();
  await settle();
  type(field("Username"), "ada");
  vi.mocked(generated.getSecret).mockResolvedValue(secret({ details: { username: "jo" } }));
  button("Save").click();
  await settle();
  expect(changeLogin).not.toHaveBeenCalled();
  expect(document.querySelector("[role=alert]")?.textContent).toContain("changed the username");
  expect(field("Username").value).toBe("ada");
  button("Cancel").click();
  await settle();
  button("Change Library card").click();
  await settle();
  expect(field("Username").value).toBe("jo");
});

it("leaves the form open when a change races the conditional save", async () => {
  holds(secret());
  await open();
  button("Change Library card").click();
  await settle();
  type(field("Name"), "Books");
  vi.mocked(changeLogin).mockRejectedValueOnce(new Error("The login changed again."));
  button("Save").click();
  await settle();
  expect(document.querySelector("[role=alert]")?.textContent).toContain("The login changed again.");
  expect(field("Name").value).toBe("Books");
  expect(changeLogin).toHaveBeenCalledTimes(1);
});

it("gives a login a new value, stops it, brings it back, and removes it once that is confirmed", async () => {
  holds(secret());
  for (const act of ["rotateSecret", "revokeSecret", "restoreSecret", "removeSecret"] as const) {
    vi.mocked(generated[act]).mockResolvedValue(secret() as never);
  }
  await open();
  button("Replace the value of Library card").click();
  await settle();
  type(document.querySelector('input[type="password"]')!, "new-value");
  await settle();
  expect(document.body.textContent).toContain("Unsaved until you save.");
  button("Save").click();
  await settle();
  expect(generated.rotateSecret).toHaveBeenCalledWith("l1", { value: "new-value" });
  expect(document.querySelector('input[type="password"]')).toBeNull();

  holds(secret({ status: "revoked" }));
  button("Revoke Library card").click();
  await settle();
  for (const selector of ["li", "[role=status]"]) {
    expect(document.querySelector(selector)?.textContent).toContain("Nothing can use it until you or an agent with the secret tool restores it.");
  }
  expect(button("Replace the value of Library card")).toBeUndefined();
  holds(secret());
  button("Restore Library card").click();
  await settle();
  expect(generated.restoreSecret).toHaveBeenCalledWith("l1");

  button("Remove Library card").click();
  await settle();
  expect(generated.removeSecret).not.toHaveBeenCalled();
  expect(document.body.textContent).toContain("permanently deleted");
  holds();
  button("Remove login").click();
  await settle();
  expect(generated.removeSecret).toHaveBeenCalledWith("l1");
  expect(document.body.textContent).toContain("No logins stored yet.");
});

it("says what commands that go by a login's name cannot do", async () => {
  const byName = { save_command: 'pass insert "$SWAGE_LOGIN_NAME"', read_command: 'pass show "$SWAGE_LOGIN_NAME"', remove_command: 'pass rm "$SWAGE_LOGIN_NAME"' };
  await open(emptySettings(), byName);
  expect(document.body.textContent).toContain("To change a login already saved that way, update it directly in your password store.");
  expect(document.body.textContent).toContain("replace logins saved afterwards here");
  expect(document.body.textContent).toContain("no longer offer New value");
});

it("says nothing of names where the commands go by the entry's id", async () => {
  const byId = { save_command: 'pass insert "$SWAGE_LOGIN_ID"', read_command: 'pass show "$SWAGE_LOGIN_ID"', remove_command: 'pass rm "$SWAGE_LOGIN_ID"' };
  await open(emptySettings(), byId);
  expect(document.body.textContent).not.toContain("To change a login already saved that way");
});

it("offers what the person's own password store keeps to be replaced and removed there", async () => {
  const settings = emptySettings();
  settings.logins = { save_command: "pass insert", read_command: "pass show", remove_command: "pass rm" };
  holds(
    secret({ backend_kind: "command", external_reference: "pass show", in_own_store: true }),
    secret({ id: "l2", name: "Elsewhere", backend_kind: "env", external_reference: "MAIL_PASSWORD" }),
  );
  await open(settings);
  expect(document.body.textContent).toContain("Kept in your own password store");
  expect(document.body.textContent).toContain("Read from the environment variable MAIL_PASSWORD");
  expect(button("Replace the value of Library card")).toBeDefined();
  expect(button("Replace the value of Elsewhere")).toBeUndefined();
  button("Remove Library card").click();
  await settle();
  expect(document.body.textContent).toContain("ask your password store to delete its value");
  expect(document.body.textContent).toContain("which entry to check");
});

it("takes the login an agent waits for, and tells the agent no", async () => {
  const request = {
    id: "r1", session_id: "s1", agent_id: "writer", name: "mail", purpose: "To send the newsletter",
    material_kind: "password", state: "waiting", created_at: "2026-12-01T00:00:00Z",
  };
  asks(request, { ...request, id: "r2", name: "bank" });
  vi.mocked(generated.storeRequestedLogin).mockResolvedValue(request as never);
  vi.mocked(generated.declineLoginRequest).mockResolvedValue(request as never);
  await open();
  expect(document.querySelector('[aria-label="Logins agents are waiting for"]')!.textContent).toContain("Writer asked for this");
  button("Enter mail").click();
  await settle();
  type(field("Password"), "s3cret");
  field("Keep it").value = "schedule";
  field("Keep it").dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  expect(field("Schedule").textContent).toContain("Back up the notes");
  expect(field("Schedule").textContent).not.toContain("Finished");
  field("Schedule").value = "n1";
  field("Schedule").dispatchEvent(new Event("change", { bubbles: true }));
  button("Store login").click();
  await settle();
  expect(generated.storeRequestedLogin).toHaveBeenCalledWith("r1", expect.objectContaining({
    name: "mail", value: "s3cret", details: expect.objectContaining({ agents: ["writer"], kept_until: { kind: "schedule", schedule_id: "n1" } }),
  }));
  button("Decline bank").click();
  await settle();
  expect(generated.declineLoginRequest).toHaveBeenCalledWith("r2");
});

it("lets the agent that asked use the login the person has", async () => {
  asks({
    id: "r1", session_id: "s1", agent_id: "writer", name: "library card", purpose: "To renew a book",
    material_kind: "password", state: "waiting", created_at: "2026-12-01T00:00:00Z",
    already_stored: secret({ details: { agents: ["tidier"] } }), already_stored_fits: true,
  });
  vi.mocked(generated.allowStoredLogin).mockResolvedValue({} as never);
  await open();
  const waiting = document.querySelector('[aria-label="Logins agents are waiting for"]')!;
  expect(waiting.textContent).toContain("You already have a login named Library card");
  expect(waiting.textContent).toContain("Tidier only");
  asks();
  button("Let Writer use it").click();
  await settle();
  expect(generated.allowStoredLogin).toHaveBeenCalledWith("r1", { secret_id: "l1" });
  expect(document.body.textContent).toContain("Writer can use Library card.");
});

it("says where the value of a removed login still is", async () => {
  holds(secret({ backend_kind: "command", external_reference: "pass show mine" }));
  vi.mocked(generated.removeSecret).mockResolvedValue({
    id: "l1", name: "Library card", value_left_in: "your password store, where this command reads it: pass show mine",
  } as never);
  await open();
  button("Remove Library card").click();
  await settle();
  expect(document.body.textContent).toContain("stays in its external source");
  button("Remove login").click();
  await settle();
  expect(document.querySelector("[role=status]")!.textContent).toBe(
    "Removed Library card from Swage. Its value may still be in your password store, where this command reads it: pass show mine",
  );
});

it("puts a secret that needs attention above the logins", async () => {
  vi.mocked(generated.listSecrets).mockResolvedValue({
    secrets: [secret()],
    problems: [{ secret_id: "l1", name: "Library card", kind: "unreadable", detail: "Swage cannot read it." }],
  } as never);
  await open();
  expect(document.querySelector('[aria-label="Secrets needing attention"]')!.textContent).toContain("Swage cannot read it.");
});

it("keeps what is typed in one form while another is saved", async () => {
  const request = {
    id: "r1", session_id: "s1", agent_id: "writer", name: "mail", purpose: "To send the newsletter",
    material_kind: "password", state: "waiting", created_at: "2026-12-01T00:00:00Z",
  };
  holds(secret(), secret({ id: "l2", name: "Bank" }));
  asks(request);
  await open();
  button("Add a login").click();
  button("Enter mail").click();
  button("Replace the value of Bank").click();
  button("Change Library card").click();
  await settle();
  const [asked, added, bank] = Array.from(document.querySelectorAll<HTMLInputElement>('input[type="password"]'));
  type(asked, "for-the-agent");
  type(added, "a-new-one");
  type(bank, "for-the-bank");
  const change = Array.from(document.querySelectorAll("form")).find((form) => !form.querySelector('input[type="password"]'))!;
  change.requestSubmit();
  await settle();
  expect(changeLogin).toHaveBeenCalled();
  expect(Array.from(document.querySelectorAll<HTMLInputElement>('input[type="password"]')).map((input) => input.value))
    .toEqual(["for-the-agent", "a-new-one", "for-the-bank"]);
});

it("tells where a login is kept by the commands that are saved, not by those being typed", async () => {
  const typed = emptySettings();
  typed.logins = { save_command: "pass insert", read_command: "pass show", remove_command: "pass rm" };
  holds(secret({ backend_kind: "command", external_reference: "pass show", in_own_store: false }));
  await open(typed, { save_command: "", read_command: "", remove_command: "" });
  expect(document.body.textContent).toContain("Read with the command pass show");
  expect(document.body.textContent).toContain("Swage encrypts and stores logins itself.");
  button("Remove Library card").click();
  await settle();
  expect(document.body.textContent).toContain("stays in its external source");
});

it("shows the reference a login kept for one website is given to an agent by", async () => {
  holds(secret({ scope_kind: "site", scope_id: "https://example.org" }));
  await open();
  expect(document.querySelector('[aria-label="Your logins"]')!.textContent).toContain("secret://managed/l1");
});

it("offers the agents that only one topic has", async () => {
  await open();
  button("Add a login").click();
  await settle();
  document.querySelectorAll<HTMLInputElement>('fieldset input[type="radio"]')[1].click();
  await settle();
  const offered = document.querySelector("fieldset")!.textContent;
  expect(offered).toContain("Gardener (in Allotment)");
  expect(offered!.match(/Writer/g)).toHaveLength(1);
});

it("shows an entry left behind by a change that failed, and keeps the draft", async () => {
  holds(secret({ in_own_store: true, backend_kind: "command" }));
  await open();
  const left = {
    secret_id: "x1", name: "Library card", kind: "left_in_own_store", detail: "Look for the entry swage-x1 in your password store.",
  };
  vi.mocked(generated.listSecrets).mockResolvedValue({ secrets: [secret({ in_own_store: true, backend_kind: "command" })], problems: [left] } as never);
  button("Replace the value of Library card").click();
  await settle();
  type(document.querySelector<HTMLInputElement>('[aria-label="New value for Library card"]')!, "n3w");
  await settle();
  vi.mocked(generated.rotateSecret).mockRejectedValueOnce(new Error("Your password store did not answer."));
  button("Save").click();
  await settle();
  expect(document.body.textContent).toContain("Your password store did not answer.");
  expect(document.body.textContent).toContain("Look for the entry swage-x1");
  expect(document.querySelector<HTMLInputElement>('[aria-label="New value for Library card"]')!.value).toBe("n3w");
});

it("shows an entry left behind by a login that could not be added, and keeps the draft", async () => {
  await open();
  button("Add a login").click();
  await settle();
  type(field("Name"), "Work mail");
  type(field("Password"), "hunter2");
  const left = { secret_id: "x2", name: "Work mail", kind: "left_in_own_store", detail: "Look for the entry swage-x2." };
  vi.mocked(generated.listSecrets).mockResolvedValue({ secrets: [], problems: [left] } as never);
  vi.mocked(createSeparateLogin).mockRejectedValueOnce(new Error("Your password store did not answer."));
  button("Store login").click();
  await settle();
  expect(document.body.textContent).toContain("Look for the entry swage-x2.");
  expect(field("Password").value).toBe("hunter2");
});

it("keeps the answer being typed when its request is settled elsewhere, to be stored by itself", async () => {
  asks({
    id: "r1", session_id: "s1", agent_id: "writer", name: "mail", purpose: "To send the newsletter",
    material_kind: "password", state: "waiting", created_at: "2026-12-01T00:00:00Z",
  });
  await open();
  button("Enter mail").click();
  await settle();
  type(field("Password"), "hunter2");
  asks();
  signal({ type: "session_updated", session_id: "s1" } as ServerEvent);
  await settle();
  expect(field("Password").value).toBe("hunter2");
  expect(document.body.textContent).toContain("What you typed has not been saved");
  button("Store login").click();
  await settle();
  expect(generated.storeRequestedLogin).not.toHaveBeenCalled();
  expect(createSeparateLogin).toHaveBeenCalledWith(expect.objectContaining({ name: "mail", value: "hunter2" }));
  expect(document.querySelector('[aria-label="Logins agents are waiting for"]')).toBeNull();
});

it("keeps the answer being typed when the agent puts right what it asks for", async () => {
  const mail = {
    id: "r1", session_id: "s1", agent_id: "writer", name: "mail", purpose: "To send the newsletter",
    material_kind: "password", state: "waiting", created_at: "2026-12-01T00:00:00Z",
  };
  asks(mail);
  await open();
  button("Enter mail").click();
  await settle();
  type(field("Password"), "hunter2");
  await settle();
  asks({ ...mail, id: "r2", site: "https://mail.example.org" });
  signal({ type: "session_updated", session_id: "s1" } as ServerEvent);
  await settle();
  expect(field("Password").value).toBe("hunter2");
  expect(document.body.textContent).toContain("Writer updated its request while you were typing.");
  button("Store login").click();
  await settle();
  expect(generated.storeRequestedLogin).toHaveBeenCalledWith("r2", expect.objectContaining({ value: "hunter2", site: "https://mail.example.org" }));
});

it("reads the list again when a login changes elsewhere", async () => {
  await open();
  holds(secret({ name: "Allotment gate" }));
  signal({ type: "logins_changed" });
  await settle();
  expect(document.body.textContent).toContain("Allotment gate");
});

it("restores a credential of Swage's own that was revoked here", async () => {
  holds(
    secret({ id: "k1", name: "Model key", material_kind: "provider_key", presented_by_swage: "a model provider's key", status: "revoked" }),
    secret({ id: "k2", name: "Bot token", material_kind: "channel_token", presented_by_swage: "a channel's token" }),
  );
  vi.mocked(generated.restoreSecret).mockResolvedValue(secret() as never);
  await open();
  expect(button("Restore Bot token")).toBeUndefined();
  button("Restore Model key").click();
  await settle();
  expect(generated.restoreSecret).toHaveBeenCalledWith("k1");
  expect(document.querySelector("[role=status]")!.textContent).toContain("Restored Model key.");
});
