// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { fromStore, writable } from "svelte/store";
import SessionLogins from "../components/SessionLogins.svelte";
import { createSeparateLogin, fetchScheduleRuns, listSchedules } from "../api/operator";
import { makeSchedule } from "./fixtures/schedules";
import { loginDrafts } from "../login-drafts.svelte";
import * as generated from "../protocol/client";
import type { ScheduleRunListResponse } from "../protocol/ScheduleRunListResponse";
import type { ServerEvent } from "../types";

vi.mock("../protocol/client", () => ({
  listLoginRequests: vi.fn(), storeRequestedLogin: vi.fn(), declineLoginRequest: vi.fn(),
  allowStoredLogin: vi.fn(),
}));
vi.mock("../api/operator", () => ({
  createSeparateLogin: vi.fn(), listSchedules: vi.fn(), fetchScheduleRuns: vi.fn(),
}));

const request = (over: object = {}) => ({
  id: "r1", session_id: "s1", agent_id: "writer", name: "mail", purpose: "To send the newsletter",
  material_kind: "password", state: "waiting", created_at: "2026-12-01T00:00:00Z", ...over,
});
const asks = (...requests: object[]) => vi.mocked(generated.listLoginRequests).mockResolvedValue({ requests } as never);

let component: ReturnType<typeof mount> & { open: () => void; reopenRequests: () => void };
let signal: (event: ServerEvent) => void;
beforeEach(() => {
  asks();
  vi.mocked(listSchedules).mockResolvedValue({ schedules: [] });
  vi.mocked(fetchScheduleRuns).mockResolvedValue({ runs: [] });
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
let showIn: (sessionId: string) => Promise<void>;
async function show() {
  const shown = writable("s1");
  const session = fromStore(shown);
  const props = {
    get sessionId() { return session.current; },
    agentId: "writer", agents: [{ id: "writer", display_name: "Writer" }],
    openChannel: () => ({ onSignal: (handler: typeof signal) => { signal = handler; }, onReconnect: () => {}, close: () => {} }),
  };
  showIn = async (sessionId) => {
    shown.set(sessionId);
    await settle();
  };
  component = mount(SessionLogins, { target: document.body, props }) as typeof component;
  await settle();
}
const button = (label: string) => Array.from(document.querySelectorAll("button"))
  .find((entry) => entry.textContent?.trim() === label)!;
const value = () => document.querySelector<HTMLInputElement>('input[type="password"]');
function type(text: string) {
  const input = value()!;
  input.value = text;
  input.dispatchEvent(new Event("input", { bubbles: true }));
}

it("appears when an agent asks, and sends what is typed to the list of logins alone", async () => {
  await show();
  expect(document.querySelector("[role=dialog]")).toBeNull();
  asks(request());
  signal({ type: "session_updated", session_id: "s1" } as ServerEvent);
  await settle();
  const box = document.querySelector("[role=dialog]")!;
  expect(box.textContent).toContain("Writer asks for a login: mail");
  expect(box.textContent).toContain("To send the newsletter");
  // The person may be writing a message as it appears.
  expect(box.contains(document.activeElement)).toBe(false);
  type("s3cret");

  // The session is read again while the person is typing.
  signal({ type: "session_updated", session_id: "s1" } as ServerEvent);
  await settle();
  expect(value()!.value).toBe("s3cret");

  vi.mocked(generated.storeRequestedLogin).mockResolvedValue(request({ state: "stored" }) as never);
  button("Store login").click();
  await settle();
  expect(generated.storeRequestedLogin).toHaveBeenCalledWith("r1", expect.objectContaining({ name: "mail", value: "s3cret" }));
  expect(document.querySelector("[role=dialog]")).toBeNull();
});

it("can be put away and brought back, and takes no for an answer", async () => {
  asks(request());
  vi.mocked(generated.declineLoginRequest).mockResolvedValue(request({ state: "declined" }) as never);
  await show();
  button("Later").click();
  await settle();
  expect(document.querySelector("[role=dialog]")).toBeNull();
  expect(generated.declineLoginRequest).not.toHaveBeenCalled();
  flushSync(() => component.reopenRequests());
  button("Decline").click();
  await settle();
  expect(generated.declineLoginRequest).toHaveBeenCalledWith("r1");
  expect(document.querySelector("[role=dialog]")).toBeNull();
});

it("offers the login the person has of that name, or to enter another", async () => {
  const already_stored = {
    id: "l1", name: "Mail", material_kind: "password", scope_kind: "global", details: { username: "ada", agents: ["diary"] },
  };
  asks(request({ already_stored, already_stored_fits: true }));
  vi.mocked(generated.allowStoredLogin).mockResolvedValue(request({ state: "stored" }) as never);
  await show();
  const box = document.querySelector("[role=dialog]")!;
  expect(box.textContent).toContain("You already have a login named Mail. Writer is not allowed to use it");
  expect(box.textContent).toContain("diary only");
  expect(value()).toBeNull();
  button("Enter a different login").click();
  await settle();
  expect(value()).not.toBeNull();
  expect(document.activeElement?.tagName).toBe("SELECT");
  expect(document.querySelector<HTMLInputElement>('input[placeholder="Work mail"]')!.value).toBe("");

  unmount(component);
  await show();
  button("Let Writer use it").click();
  await settle();
  expect(generated.allowStoredLogin).toHaveBeenCalledWith("r1", { secret_id: "l1" });
  expect(generated.storeRequestedLogin).not.toHaveBeenCalled();
  expect(document.querySelector("[role=dialog]")).toBeNull();
});

it("adds a login nobody asked for, for this session's agent", async () => {
  await show();
  flushSync(() => component.open());
  expect(document.querySelector("[role=dialog]")!.getAttribute("aria-label")).toBe("Add a login");
  await settle();
  expect(document.activeElement?.tagName).toBe("SELECT");
  const name = document.querySelector<HTMLInputElement>('input[placeholder="Work mail"]')!;
  name.value = "mail";
  name.dispatchEvent(new Event("input", { bubbles: true }));
  type("s3cret");
  vi.mocked(createSeparateLogin).mockResolvedValue({} as never);
  button("Store login").click();
  await settle();
  expect(createSeparateLogin).toHaveBeenCalledWith(expect.objectContaining({
    name: "mail", value: "s3cret", details: expect.objectContaining({ agents: ["writer"] }),
  }));
  expect(document.querySelector("[role=dialog]")).toBeNull();
});

function choose(label: string, choice: string) {
  const field = Array.from(document.querySelectorAll("label"))
    .find((entry) => entry.querySelector("span")?.textContent === label)!.querySelector("select")!;
  flushSync(() => {
    field.value = choice;
    field.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

it("adds a separate login while a request and its draft wait", async () => {
  asks(request());
  vi.mocked(listSchedules).mockResolvedValue({ schedules: [makeSchedule()] });
  await show();
  type("answer in progress");
  flushSync(() => component.open());
  await settle();
  const name = document.querySelector<HTMLInputElement>('input[placeholder="Work mail"]')!;
  name.value = " MAIL ";
  name.dispatchEvent(new Event("input", { bubbles: true }));
  type("separate value");
  vi.mocked(createSeparateLogin).mockRejectedValueOnce(new Error("An agent is waiting for a login with that name. Give this login a different name or answer the request."));
  button("Store login").click();
  await settle();
  expect(document.querySelector("[role=alert]")?.textContent).toContain("different name");
  name.value = "backups";
  name.dispatchEvent(new Event("input", { bubbles: true }));
  choose("Keep it", "schedule");
  choose("Schedule", "schedule-1");
  button("Store login").click();
  await settle();
  expect(createSeparateLogin).toHaveBeenLastCalledWith(expect.objectContaining({
    name: "backups", value: "separate value",
    details: expect.objectContaining({ agents: ["writer"], kept_until: { kind: "schedule", schedule_id: "schedule-1" } }),
  }));
  expect(generated.storeRequestedLogin).not.toHaveBeenCalled();
  expect(generated.declineLoginRequest).not.toHaveBeenCalled();
  expect(value()?.value).toBe("answer in progress");
});

it("offers a final run until it finishes and requires a new choice if the schedule ends", async () => {
  asks(request());
  vi.mocked(listSchedules).mockResolvedValue({ schedules: [
    makeSchedule({ id: "done", message: "Finished", status: "completed" }),
    makeSchedule({ id: "last", message: "Still running", status: "completed" }),
    makeSchedule({ id: "paused", message: "Paused", status: "paused" }),
  ] });
  vi.mocked(fetchScheduleRuns).mockImplementation(async (id): Promise<ScheduleRunListResponse> => ({
    runs: [{
      id: "run", schedule_id: id, state: id === "last" ? "running" : "completed",
      trigger: "tick", session_deleted: false, created_at: "2026-12-01T00:00:00Z",
    }],
  }));
  await show();
  type("s3cret");
  choose("Keep it", "schedule");
  expect(document.body.textContent).not.toContain("Finished");
  expect(document.body.textContent).toContain("Still running");
  expect(document.body.textContent).toContain("Paused");
  choose("Schedule", "last");
  vi.mocked(fetchScheduleRuns).mockResolvedValue({ runs: [] });
  signal({ type: "schedules_changed" });
  await settle();
  expect(document.body.textContent).not.toContain("Still running");
  button("Store login").click();
  await settle();
  expect(generated.storeRequestedLogin).not.toHaveBeenCalled();
  expect(value()?.value).toBe("s3cret");
  choose("Schedule", "paused");
  button("Store login").click();
  await settle();
  expect(generated.storeRequestedLogin).toHaveBeenCalledWith("r1", expect.objectContaining({
    details: expect.objectContaining({ kept_until: { kind: "schedule", schedule_id: "paused" } }),
  }));
});

it("keeps what is typed when a login of that name turns up, and when the request is answered elsewhere", async () => {
  asks(request());
  await show();
  type("s3cret");
  const stored = {
    id: "l1", name: "mail", material_kind: "password", scope_kind: "global", scope_id: null,
    details: { agents: ["tidier"] }, status: "active",
  };
  asks(request({ already_stored: stored, already_stored_fits: true }));
  signal({ type: "session_updated", session_id: "s1" } as ServerEvent);
  await settle();
  expect(value()!.value).toBe("s3cret");
  expect(document.body.textContent).toContain("You already have a login named mail, which Writer is not allowed to use.");
  vi.mocked(generated.allowStoredLogin).mockRejectedValueOnce(new Error("The login has changed."));
  button("Let Writer use mail").click();
  await settle();
  expect(generated.allowStoredLogin).toHaveBeenCalledWith("r1", { secret_id: "l1" });
  expect(document.body.textContent).toContain("The login has changed.");
  expect(value()!.value).toBe("s3cret");

  asks();
  signal({ type: "session_updated", session_id: "s1" } as ServerEvent);
  await settle();
  expect(value()!.value).toBe("s3cret");
  expect(document.body.textContent).toContain("What you typed has not been saved");
  button("Store login").click();
  await settle();
  expect(generated.storeRequestedLogin).not.toHaveBeenCalled();
  expect(createSeparateLogin).toHaveBeenCalledWith(expect.objectContaining({ name: "mail", value: "s3cret" }));
  expect(document.querySelector("[role=dialog]")).toBeNull();
});

it("closes a draft whose request was answered elsewhere without a word to the agent", async () => {
  asks(request());
  await show();
  type("s3cret");
  asks();
  signal({ type: "session_updated", session_id: "s1" } as ServerEvent);
  await settle();
  button("Close").click();
  await settle();
  expect(document.querySelector("[role=dialog]")).toBeNull();
  expect(generated.declineLoginRequest).not.toHaveBeenCalled();
});

it("keeps what was typed while the box is put away or another conversation is open", async () => {
  const asked = request();
  vi.mocked(generated.listLoginRequests).mockImplementation(async (session) => ({
    requests: session === "s2" ? [request({ id: "r2", session_id: "s2", name: "bank" })] : [asked],
  }) as never);
  await show();
  type("half a passw");
  await settle();
  button("Later").click();
  await settle();
  expect(value()).toBeNull();
  flushSync(() => component.reopenRequests());
  await settle();
  expect(value()!.value).toBe("half a passw");

  await showIn("s2");
  expect(document.querySelector("[role=dialog]")!.textContent).toContain("bank");
  expect(value()!.value).toBe("");
  await showIn("s1");
  expect(value()!.value).toBe("half a passw");

  // Once it is stored it is kept here no longer.
  vi.mocked(generated.storeRequestedLogin).mockResolvedValue(request({ state: "stored" }) as never);
  button("Store login").click();
  await settle();
  await showIn("s2");
  await showIn("s1");
  expect(value()!.value).toBe("");
});

it("restores each conversation’s own login when switching between two unfinished drafts", async () => {
  function begin(name: string, password: string) {
    flushSync(() => component.open());
    const input = document.querySelector<HTMLInputElement>('input[placeholder="Work mail"]')!;
    input.value = name;
    input.dispatchEvent(new Event("input", { bubbles: true }));
    type(password);
  }

  await show();
  begin("mail", "first password");
  choose("Keep it", "conversation");
  await showIn("s2");
  begin("calendar", "second password");
  await settle();

  await showIn("s1");
  expect(value()?.value).toBe("first password");
  type("finished password");
  await settle();
  await showIn("s2");
  expect(value()?.value).toBe("second password");
  await showIn("s1");
  vi.mocked(createSeparateLogin).mockResolvedValue({} as never);
  button("Store login").click();
  await settle();
  expect(createSeparateLogin).toHaveBeenCalledWith(expect.objectContaining({
    name: "mail", value: "finished password",
    details: expect.objectContaining({ kept_until: { kind: "conversation", session_id: "s1" } }),
  }));
  await showIn("s2");
  expect(value()?.value).toBe("second password");
});

it("keeps a login being added unasked while another conversation is open", async () => {
  await show();
  flushSync(() => component.open());
  await settle();
  type("half a passw");
  await settle();
  await showIn("s2");
  expect(document.querySelector("[role=dialog]")).toBeNull();
  await showIn("s1");
  expect(document.querySelector("[role=dialog]")!.getAttribute("aria-label")).toBe("Add a login");
  expect(value()!.value).toBe("half a passw");
  button("Cancel").click();
  await settle();
  flushSync(() => component.open());
  await settle();
  expect(value()!.value).toBe("");
});

it("shows an error from letting an agent use a login with that request alone", async () => {
  const already_stored = {
    id: "l1", name: "Mail", material_kind: "password", scope_kind: "global", details: { agents: ["diary"] },
  };
  const second = request({ id: "r2", name: "bank" });
  asks(request(), second);
  await show();
  type("s3cret");
  await settle();
  asks(request({ already_stored, already_stored_fits: true }), second);
  signal({ type: "session_updated", session_id: "s1" } as ServerEvent);
  await settle();
  vi.mocked(generated.allowStoredLogin).mockRejectedValue(new Error("The login has changed."));
  button("Let Writer use Mail").click();
  await settle();
  expect(document.querySelector("[role=alert]")!.textContent).toContain("The login has changed.");
  vi.mocked(generated.declineLoginRequest).mockResolvedValue(request({ state: "declined" }) as never);
  button("Decline").click();
  await settle();
  expect(document.querySelector("[role=dialog]")!.textContent).toContain("bank");
  expect(document.querySelector("[role=alert]")).toBeNull();
});

it("has what was typed when the person comes back from Settings", async () => {
  asks(request());
  await show();
  type("half a passw");
  await settle();
  unmount(component);
  await show();
  expect(value()!.value).toBe("half a passw");

  // Whatever was typed for a request that is answered meanwhile is dropped.
  unmount(component);
  asks();
  await show();
  expect(document.querySelector("[role=dialog]")).toBeNull();
  expect(loginDrafts).toEqual({});
});

it("follows an agent that puts right what it asks for, and keeps the password", async () => {
  asks(request({ username: "ada" }));
  await show();
  type("s3cret");
  asks(request({ id: "r2", username: "grace", site: "https://mail.example.org" }));
  signal({ type: "session_updated", session_id: "s1" } as ServerEvent);
  await settle();
  expect(document.querySelectorAll("[role=dialog]")).toHaveLength(1);
  expect(value()!.value).toBe("s3cret");
  expect(document.body.textContent).toContain("Writer updated its request while you were typing.");
  expect(document.body.textContent).not.toContain("already answered");
  vi.mocked(generated.storeRequestedLogin).mockResolvedValue(request({ state: "stored" }) as never);
  button("Store login").click();
  await settle();
  expect(generated.storeRequestedLogin).toHaveBeenCalledWith("r2", expect.objectContaining({
    value: "s3cret", site: "https://mail.example.org", details: expect.objectContaining({ username: "grace" }),
  }));
});

it("goes on with what was typed when the same thing is asked for again", async () => {
  asks(request());
  await show();
  type("s3cret");
  asks(request({ id: "r2" }));
  signal({ type: "session_updated", session_id: "s1" } as ServerEvent);
  await settle();
  expect(value()!.value).toBe("s3cret");
  expect(document.querySelector("[role=dialog] [role=status]")).toBeNull();
});

it("notices a login of that name stored elsewhere, and asks for another name where it will not do", async () => {
  asks(request());
  await show();
  const already_stored = {
    id: "l1", name: "mail", material_kind: "password", scope_kind: "site", scope_id: "https://example.com", details: {},
  };
  asks(request({ already_stored, already_stored_fits: false }));
  signal({ type: "logins_changed" });
  await settle();
  const box = document.querySelector("[role=dialog]")!;
  expect(box.textContent).toContain("for https://example.com only");
  expect(box.textContent).toContain("different name");
  expect(button("Let Writer use mail")).toBeUndefined();
  expect(value()).not.toBeNull();
});

it("says that the requests could not be read, and tries again", async () => {
  vi.spyOn(console, "warn").mockImplementation(() => {});
  vi.mocked(generated.listLoginRequests).mockRejectedValue(new Error("503"));
  await show();
  expect(document.querySelector("[role=alert]")!.textContent).toContain("Could not check whether an agent is waiting");
  asks(request());
  button("Reload").click();
  await settle();
  expect(document.querySelector("[role=alert]")).toBeNull();
  expect(document.querySelector("[role=dialog]")!.textContent).toContain("mail");
});
