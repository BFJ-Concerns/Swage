// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";
import StoredSecretProblems from "../components/settings/StoredSecretProblems.svelte";
import * as generated from "../protocol/client";

vi.mock("../protocol/client", () => ({ listSecrets: vi.fn(), rotateSecret: vi.fn(), revokeSecret: vi.fn() }));

const lists = (problems: object[], backend_kind = "managed") =>
  vi.mocked(generated.listSecrets).mockResolvedValue({ secrets: [{ id: "s1", backend_kind }], problems } as never);
const unreadable = { secret_id: "s1", name: "Mail password", kind: "unreadable", detail: "Swage cannot read it." };

let component: ReturnType<typeof mount>;
afterEach(() => { unmount(component); document.body.innerHTML = ""; vi.resetAllMocks(); });
async function settle() {
  for (let i = 0; i < 12; i++) await new Promise((resolve) => setTimeout(resolve, 0));
}
async function open() {
  component = mount(StoredSecretProblems, { target: document.body });
  await settle();
}
const button = (label: string) => Array.from(document.querySelectorAll("button"))
  .find((entry) => (entry.getAttribute("aria-label") ?? entry.textContent) === label);

it("shows nothing while every secret is sound", async () => {
  lists([]);
  await open();
  expect(document.body.textContent!.trim()).toBe("");
});

it("names a secret Swage cannot read and takes its value again", async () => {
  lists([unreadable]);
  await open();
  expect(document.querySelector("li")!.textContent).toContain("Mail password");
  expect(document.querySelector("li")!.textContent).toContain("Swage cannot read it.");
  button("Give Mail password a new value")!.click();
  await settle();
  const input = document.querySelector<HTMLInputElement>("input")!;
  expect(document.activeElement).toBe(input);
  input.value = "correct horse";
  input.dispatchEvent(new Event("input", { bubbles: true }));
  await settle();
  lists([]);
  button("Save")!.click();
  await settle();
  expect(generated.rotateSecret).toHaveBeenCalledWith("s1", { value: "correct horse" });
  expect(document.querySelector("li")).toBeNull();
  expect(document.querySelector("[role=status]")!.textContent).toBe("Mail password has its new value.");
});

it("offers no new value for a secret read from elsewhere, and says why a change failed", async () => {
  lists([unreadable], "env");
  vi.mocked(generated.revokeSecret).mockRejectedValue(new Error("the store is busy"));
  await open();
  expect(button("Give Mail password a new value")).toBeUndefined();
  button("Revoke Mail password")!.click();
  await settle();
  expect(document.querySelector("[role=alert]")!.textContent).toBe("the store is busy");
});
