// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";
import StoredSecretProblems from "../components/settings/StoredSecretProblems.svelte";
import * as generated from "../protocol/client";

vi.mock("../protocol/client", () => ({ rotateSecret: vi.fn(), revokeSecret: vi.fn(), removeSecret: vi.fn() }));

const unreadable = { secret_id: "s1", name: "Mail password", kind: "unreadable", detail: "Swage cannot read it." };
const changed = vi.fn(async () => {});

let component: ReturnType<typeof mount>;
afterEach(() => { unmount(component); document.body.innerHTML = ""; vi.resetAllMocks(); });
async function settle() {
  for (let i = 0; i < 12; i++) await new Promise((resolve) => setTimeout(resolve, 0));
}
async function open(problems: object[], backend_kind = "managed") {
  component = mount(StoredSecretProblems, {
    target: document.body, props: { problems, secrets: [{ id: "s1", backend_kind }], changed } as never,
  });
  await settle();
}
const button = (label: string) => Array.from(document.querySelectorAll("button"))
  .find((entry) => (entry.getAttribute("aria-label") ?? entry.textContent) === label);

it("shows nothing while every secret is sound", async () => {
  await open([]);
  expect(document.body.textContent!.trim()).toBe("");
});

it("names a secret Swage cannot read and takes its value again", async () => {
  await open([unreadable]);
  expect(document.querySelector("li")!.textContent).toContain("Mail password");
  expect(document.querySelector("li")!.textContent).toContain("Swage cannot read it.");
  button("Give Mail password a new value")!.click();
  await settle();
  const input = document.querySelector<HTMLInputElement>("input")!;
  expect(document.activeElement).toBe(input);
  input.value = "correct horse";
  input.dispatchEvent(new Event("input", { bubbles: true }));
  await settle();
  button("Save")!.click();
  await settle();
  expect(generated.rotateSecret).toHaveBeenCalledWith("s1", { value: "correct horse" });
  expect(changed).toHaveBeenCalledOnce();
  expect(document.querySelector("[role=status]")!.textContent).toBe("Mail password has its new value.");
});

it("offers no new value for a secret read from elsewhere, and says why a change failed", async () => {
  vi.mocked(generated.revokeSecret).mockRejectedValue(new Error("the store is busy"));
  await open([unreadable], "env");
  expect(button("Give Mail password a new value")).toBeUndefined();
  button("Revoke Mail password")!.click();
  await settle();
  expect(document.querySelector("[role=alert]")!.textContent).toBe("the store is busy");
});

it("removes a login left in the person's own password store after its end, and says where its value still is", async () => {
  vi.mocked(generated.removeSecret).mockResolvedValue({
    id: "s1", name: "Mail password", value_left_in: "your password store, where this command reads it: pass show s1",
  } as never);
  await open([{ ...unreadable, kind: "left_in_own_store" }], "command");
  expect(button("Revoke Mail password")).toBeUndefined();
  button("Remove Mail password")!.click();
  await settle();
  expect(generated.removeSecret).toHaveBeenCalledWith("s1");
  expect(document.querySelector("[role=status]")!.textContent).toContain("Its value is still in your password store");
});
