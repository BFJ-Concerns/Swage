// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";
import WebsitePasswords from "../components/settings/WebsitePasswords.svelte";
import * as generated from "../protocol/client";

vi.mock("../protocol/client", () => ({
  listSecrets: vi.fn(), createSecret: vi.fn(), rotateSecret: vi.fn(), revokeSecret: vi.fn(), restoreSecret: vi.fn(),
}));

const secret = (over: object) => ({
  id: "s1", name: "Library card", material_kind: "password", owner_kind: "operator", backend_kind: "managed",
  scope_kind: "site", scope_id: "https://example.org", reference: "secret://managed/s1", metadata: {},
  status: "active", created_at: "", updated_at: "", ...over,
});
const holds = (...secrets: object[]) => vi.mocked(generated.listSecrets).mockResolvedValue({ secrets } as never);

let component: ReturnType<typeof mount>;
beforeEach(() => holds());
afterEach(() => { unmount(component); document.body.innerHTML = ""; vi.resetAllMocks(); });
async function settle() {
  for (let i = 0; i < 12; i++) await new Promise((resolve) => setTimeout(resolve, 0));
}
async function open() {
  component = mount(WebsitePasswords, { target: document.body });
  await settle();
}
function type(selector: string, value: string) {
  const input = document.querySelector<HTMLInputElement>(selector)!;
  input.value = value;
  input.dispatchEvent(new Event("input", { bubbles: true }));
}
const button = (label: string) => Array.from(document.querySelectorAll("button"))
  .find((entry) => (entry.getAttribute("aria-label") ?? entry.textContent) === label)!;

it("stores a password for one website and clears what was typed", async () => {
  vi.mocked(generated.createSecret).mockResolvedValue(secret({}) as never);
  await open();
  expect(document.body.textContent).toContain("No password is kept for a website.");
  type("#website-password-site", "example.org/login");
  type("#website-password-value", "hunter2");
  await settle();
  expect(document.body.textContent).toContain("Typed on https://example.org only.");
  holds(secret({ name: "example.org" }));
  button("Store password").click();
  await settle();
  expect(generated.createSecret).toHaveBeenCalledWith({
    name: "example.org", material_kind: "password", owner_kind: "operator", backend_kind: "managed",
    scope_kind: "site", scope_id: "https://example.org", value: "hunter2",
  });
  expect(document.querySelector<HTMLInputElement>("#website-password-value")!.value).toBe("");
  expect(document.querySelector("li")!.textContent).toContain("example.org — https://example.org");
  expect(document.querySelector("li code")!.textContent).toBe("secret://managed/s1");
});

it("keeps what was typed and says why when a password is not stored", async () => {
  vi.mocked(generated.createSecret).mockRejectedValue(new Error("no encryption key"));
  await open();
  type("#website-password-site", "not a site");
  type("#website-password-value", "hunter2");
  await settle();
  button("Store password").click();
  await settle();
  expect(generated.createSecret).not.toHaveBeenCalled();
  expect(document.querySelector("[role=alert]")!.textContent).toContain("such as example.org");
  type("#website-password-site", "example.org");
  await settle();
  button("Store password").click();
  await settle();
  expect(document.querySelector("[role=alert]")!.textContent).toContain("no encryption key");
  expect(document.querySelector<HTMLInputElement>("#website-password-value")!.value).toBe("hunter2");
});

it("lists only the secrets kept for a website, and replaces, revokes and restores one", async () => {
  holds(secret({ owner_kind: "agent" }), secret({ id: "s2", name: "Provider key", scope_kind: "global", scope_id: null }));
  await open();
  expect(document.querySelectorAll("li")).toHaveLength(1);
  expect(document.querySelector("li")!.textContent).toContain("Stored by an agent");

  button("Replace the value of Library card").click();
  await settle();
  type("li input", "new-value");
  await settle();
  button("Save").click();
  await settle();
  expect(generated.rotateSecret).toHaveBeenCalledWith("s1", { value: "new-value" });
  expect(document.querySelector("li input")).toBeNull();

  holds(secret({ status: "revoked" }));
  button("Revoke Library card").click();
  await settle();
  expect(generated.revokeSecret).toHaveBeenCalledWith("s1");
  expect(document.querySelector("li")!.textContent).toContain("revoked: typed nowhere");
  expect(button("Replace the value of Library card")).toBeUndefined();
  button("Restore Library card").click();
  await settle();
  expect(generated.restoreSecret).toHaveBeenCalledWith("s1");
});

it("keeps what is typed while a password is being stored", async () => {
  const pending = Promise.withResolvers<never>();
  vi.mocked(generated.createSecret).mockReturnValue(pending.promise);
  await open();
  type("#website-password-site", "example.org");
  type("#website-password-value", "hunter2");
  await settle();
  button("Store password").click();
  await settle();
  // The next website's, begun before the first has been answered.
  type("#website-password-site", "example.com");
  type("#website-password-value", "correct horse");
  pending.resolve(secret({}) as never);
  await settle();
  expect(document.querySelector("[role=status]")!.textContent).toContain("Password stored for https://example.org.");
  expect(document.querySelector<HTMLInputElement>("#website-password-site")!.value).toBe("example.com");
  expect(document.querySelector<HTMLInputElement>("#website-password-value")!.value).toBe("correct horse");
});

it("never leaves the password just stored beside a website typed meanwhile", async () => {
  const pending = Promise.withResolvers<never>();
  vi.mocked(generated.createSecret).mockReturnValue(pending.promise);
  await open();
  type("#website-password-site", "example.org");
  type("#website-password-value", "hunter2");
  await settle();
  button("Store password").click();
  await settle();
  type("#website-password-site", "example.com");
  pending.resolve(secret({}) as never);
  await settle();
  expect(document.querySelector<HTMLInputElement>("#website-password-site")!.value).toBe("example.com");
  expect(document.querySelector<HTMLInputElement>("#website-password-value")!.value).toBe("");
});

it("keeps a further value typed while a replacement is being saved", async () => {
  holds(secret({}));
  const pending = Promise.withResolvers<never>();
  vi.mocked(generated.rotateSecret).mockReturnValue(pending.promise);
  await open();
  button("Replace the value of Library card").click();
  await settle();
  type("li input", "new-value");
  await settle();
  button("Save").click();
  await settle();
  type("li input", "newer-value");
  pending.resolve(secret({}) as never);
  await settle();
  expect(generated.rotateSecret).toHaveBeenCalledWith("s1", { value: "new-value" });
  expect(document.querySelector<HTMLInputElement>("li input")!.value).toBe("newer-value");
});
