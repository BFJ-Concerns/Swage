// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import SessionLogins from "../components/SessionLogins.svelte";
import * as generated from "../protocol/client";
import type { ServerEvent } from "../types";

vi.mock("../protocol/client", () => ({
  listLoginRequests: vi.fn(), storeRequestedLogin: vi.fn(), declineLoginRequest: vi.fn(), createSecret: vi.fn(),
  allowStoredLogin: vi.fn(),
}));

const request = (over: object = {}) => ({
  id: "r1", session_id: "s1", agent_id: "writer", name: "mail", purpose: "To send the newsletter",
  material_kind: "password", state: "waiting", created_at: "2026-12-01T00:00:00Z", ...over,
});
const asks = (...requests: object[]) => vi.mocked(generated.listLoginRequests).mockResolvedValue({ requests } as never);

let component: ReturnType<typeof mount> & { open: () => void };
let signal: (event: ServerEvent) => void;
beforeEach(() => { asks(); });
afterEach(() => { unmount(component); document.body.innerHTML = ""; vi.clearAllMocks(); });
async function settle() {
  for (let i = 0; i < 12; i++) await new Promise((resolve) => setTimeout(resolve, 0));
}
async function show() {
  component = mount(SessionLogins, {
    target: document.body,
    props: {
      sessionId: "s1", agentId: "writer", agents: [{ id: "writer", display_name: "Writer" }],
      openChannel: () => ({ onSignal: (handler) => { signal = handler; }, onReconnect: () => {}, close: () => {} }),
    },
  }) as typeof component;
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
  flushSync(() => component.open());
  button("Don’t store it").click();
  await settle();
  expect(generated.declineLoginRequest).toHaveBeenCalledWith("r1");
  expect(document.querySelector("[role=dialog]")).toBeNull();
});

it("offers the login the person has of that name, or to enter another", async () => {
  const already_stored = {
    id: "l1", name: "Mail", material_kind: "password", scope_kind: "global", details: { username: "ada", agents: ["diary"] },
  };
  asks(request({ already_stored }));
  vi.mocked(generated.allowStoredLogin).mockResolvedValue(request({ state: "stored" }) as never);
  await show();
  const box = document.querySelector("[role=dialog]")!;
  expect(box.textContent).toContain("You already have a login called Mail. Writer may not use it");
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
  vi.mocked(generated.createSecret).mockResolvedValue({} as never);
  button("Store login").click();
  await settle();
  expect(generated.createSecret).toHaveBeenCalledWith(expect.objectContaining({
    name: "mail", value: "s3cret", details: expect.objectContaining({ agents: ["writer"] }),
  }));
  expect(document.querySelector("[role=dialog]")).toBeNull();
});
