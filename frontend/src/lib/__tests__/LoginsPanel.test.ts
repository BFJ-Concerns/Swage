// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";
import LoginsPanel from "../components/settings/LoginsPanel.svelte";
import * as generated from "../protocol/client";
import { emptySettings } from "./fixtures/settings";

vi.mock("../protocol/client", () => ({
  listSecrets: vi.fn(), createSecret: vi.fn(), changeSecret: vi.fn(), rotateSecret: vi.fn(), revokeSecret: vi.fn(),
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
  listSchedules: vi.fn(async () => ({ schedules: [{ id: "n1", message: "Back up the notes" }] })),
}));

const secret = (over: object = {}) => ({
  id: "l1", name: "Library card", material_kind: "password", owner_kind: "operator", backend_kind: "managed",
  scope_kind: "global", scope_id: null, reference: "secret://managed/l1", metadata: {}, details: {},
  status: "active", created_at: "2026-12-01T00:00:00Z", updated_at: "2026-12-01T00:00:00Z", ...over,
});
const holds = (...secrets: object[]) => vi.mocked(generated.listSecrets).mockResolvedValue({ secrets, problems: [] } as never);
const asks = (...requests: object[]) => vi.mocked(generated.listLoginRequests).mockResolvedValue({ requests } as never);

let component: ReturnType<typeof mount>;
beforeEach(() => { holds(); asks(); });
afterEach(() => { unmount(component); document.body.innerHTML = ""; vi.clearAllMocks(); });
async function settle() {
  for (let i = 0; i < 12; i++) await new Promise((resolve) => setTimeout(resolve, 0));
}
async function open(settings = emptySettings(), savedStore = settings.logins) {
  component = mount(LoginsPanel, {
    target: document.body,
    props: {
      settings, savedStore, refusals: {},
      openChannel: () => ({ onSignal: () => {}, onReconnect: () => {}, close: () => {} }),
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
  expect(document.querySelector('[aria-label="What Swage signs in with itself"]')!.textContent).toContain("Model key");
});

it("adds a login, and keeps what was typed where it is not stored", async () => {
  await open();
  expect(document.body.textContent).toContain("You have no logins stored.");
  button("Add a login").click();
  await settle();
  type(field("Name"), "Work mail");
  type(field("Password"), "hunter2");
  vi.mocked(generated.createSecret).mockRejectedValueOnce(new Error("A login called “Work mail” is already stored."));
  button("Store login").click();
  await settle();
  expect(document.querySelector("[role=alert]")!.textContent).toContain("already stored");
  expect(field("Password").value).toBe("hunter2");

  vi.mocked(generated.createSecret).mockResolvedValueOnce(secret() as never);
  button("Store login").click();
  await settle();
  expect(generated.createSecret).toHaveBeenLastCalledWith(expect.objectContaining({
    name: "Work mail", material_kind: "password", owner_kind: "operator", scope_kind: "global", value: "hunter2",
    details: expect.objectContaining({ agents: null, waits_for_yes: false, kept_until: null }),
  }));
  expect(document.querySelector('input[type="password"]')).toBeNull();
  expect(document.querySelector("[role=status]")!.textContent).toContain("Work mail is stored.");
});

it("changes what is kept with a login without asking for its value", async () => {
  holds(secret({ details: { agents: ["writer"], username: "ada" } }));
  vi.mocked(generated.changeSecret).mockResolvedValue(secret() as never);
  await open();
  button("Change Library card").click();
  await settle();
  expect(document.querySelector('input[type="password"]')).toBeNull();
  type(field("What it is for"), "Renewing books");
  button("Save").click();
  await settle();
  expect(generated.changeSecret).toHaveBeenCalledWith("l1", {
    name: "Library card",
    details: { purpose: "Renewing books", username: "ada", agents: ["writer"], waits_for_yes: false, kept_until: null },
  });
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
  button("Save").click();
  await settle();
  expect(generated.rotateSecret).toHaveBeenCalledWith("l1", { value: "new-value" });
  expect(document.querySelector('input[type="password"]')).toBeNull();

  holds(secret({ status: "revoked" }));
  button("Revoke Library card").click();
  await settle();
  expect(document.querySelector("li")!.textContent).toContain("nothing can use it");
  expect(button("Replace the value of Library card")).toBeUndefined();
  holds(secret());
  button("Restore Library card").click();
  await settle();
  expect(generated.restoreSecret).toHaveBeenCalledWith("l1");

  button("Remove Library card").click();
  await settle();
  expect(generated.removeSecret).not.toHaveBeenCalled();
  expect(document.body.textContent).toContain("This cannot be undone.");
  holds();
  button("Remove login").click();
  await settle();
  expect(generated.removeSecret).toHaveBeenCalledWith("l1");
  expect(document.body.textContent).toContain("You have no logins stored.");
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
  button("Store login").click();
  await settle();
  expect(generated.storeRequestedLogin).toHaveBeenCalledWith("r1", expect.objectContaining({
    name: "mail", value: "s3cret", details: expect.objectContaining({ agents: ["writer"] }),
  }));
  button("Don’t store bank").click();
  await settle();
  expect(generated.declineLoginRequest).toHaveBeenCalledWith("r2");
});

it("lets the agent that asked use the login the person has", async () => {
  asks({
    id: "r1", session_id: "s1", agent_id: "writer", name: "library card", purpose: "To renew a book",
    material_kind: "password", state: "waiting", created_at: "2026-12-01T00:00:00Z",
    already_stored: secret({ details: { agents: ["tidier"] } }),
  });
  vi.mocked(generated.allowStoredLogin).mockResolvedValue({} as never);
  await open();
  const waiting = document.querySelector('[aria-label="Logins agents are waiting for"]')!;
  expect(waiting.textContent).toContain("You already have a login called Library card");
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
  expect(document.body.textContent).toContain("Its value stays where it is kept");
  button("Remove login").click();
  await settle();
  expect(document.querySelector("[role=status]")!.textContent).toBe(
    "Library card is removed from Swage. Its value is still in your password store, where this command reads it: pass show mine",
  );
});

it("puts a secret that needs attention above the logins", async () => {
  vi.mocked(generated.listSecrets).mockResolvedValue({
    secrets: [secret()],
    problems: [{ secret_id: "l1", name: "Library card", kind: "unreadable", detail: "Swage cannot read it." }],
  } as never);
  await open();
  expect(document.querySelector('[aria-label="Stored secrets that need attention"]')!.textContent).toContain("Swage cannot read it.");
});

it("keeps what is typed in one form while another is saved", async () => {
  const request = {
    id: "r1", session_id: "s1", agent_id: "writer", name: "mail", purpose: "To send the newsletter",
    material_kind: "password", state: "waiting", created_at: "2026-12-01T00:00:00Z",
  };
  holds(secret(), secret({ id: "l2", name: "Bank" }));
  asks(request);
  vi.mocked(generated.changeSecret).mockResolvedValue(secret() as never);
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
  expect(generated.changeSecret).toHaveBeenCalled();
  expect(Array.from(document.querySelectorAll<HTMLInputElement>('input[type="password"]')).map((input) => input.value))
    .toEqual(["for-the-agent", "a-new-one", "for-the-bank"]);
});

it("tells where a login is kept by the commands that are saved, not by those being typed", async () => {
  const typed = emptySettings();
  typed.logins = { save_command: "pass insert", read_command: "pass show", remove_command: "pass rm" };
  holds(secret({ backend_kind: "command", external_reference: "pass show", in_own_store: false }));
  await open(typed, { save_command: "", read_command: "", remove_command: "" });
  expect(document.body.textContent).toContain("Read with the command pass show");
  expect(document.body.textContent).toContain("Swage keeps logins itself, encrypted.");
  button("Remove Library card").click();
  await settle();
  expect(document.body.textContent).toContain("Its value stays where it is kept");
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
