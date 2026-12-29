// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";
import SetupDialog from "../components/SetupDialog.svelte";
import * as generated from "../protocol/client";
import type { PermissionPreset } from "../protocol/PermissionPreset";
import { WAYS_OF_RUNNING } from "../ways-of-running";

vi.mock("../protocol/client", () => ({ getSetup: vi.fn(), answerSetup: vi.fn(), hostSandbox: vi.fn() }));

let component: ReturnType<typeof mount>;
const onAnswered = vi.fn();

beforeEach(() => {
  // jsdom draws no modal dialog.
  HTMLDialogElement.prototype.showModal = vi.fn(function (this: HTMLDialogElement) { this.open = true; });
  vi.mocked(generated.hostSandbox).mockResolvedValue({ sandbox_enabled: true, allow_degraded_execution: false });
});
afterEach(() => { unmount(component); document.body.innerHTML = ""; vi.resetAllMocks(); });

async function settle() {
  for (let i = 0; i < 12; i++) await new Promise((resolve) => setTimeout(resolve, 0));
}

async function open(offeredFirst: PermissionPreset, waiting = true) {
  vi.mocked(generated.getSetup).mockResolvedValue({ waiting, offered_first: offeredFirst, in_force: "workspace" });
  vi.mocked(generated.answerSetup).mockResolvedValue({ waiting: false, offered_first: offeredFirst, in_force: offeredFirst });
  component = mount(SetupDialog, { target: document.body, props: { onAnswered } });
  await settle();
}

const dialog = () => document.querySelector("dialog");
const ways = () => [...document.querySelectorAll<HTMLInputElement>('input[type="radio"]')];
const submit = () => document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));

it("does not ask an install that is not waiting to be told", async () => {
  await open("workspace", false);
  expect(dialog()).toBeNull();
});

it.each(["workspace", "takes_what_it_needs"] as const)("offers %s first and already chosen where new installs start on it", async (first) => {
  await open(first);
  expect(dialog()!.open).toBe(true);
  expect(ways()).toHaveLength(4);
  expect(ways()[0].value).toBe(first);
  expect(ways().filter((way) => way.checked).map((way) => way.value)).toEqual([first]);
  submit();
  await settle();
  expect(generated.answerSetup).toHaveBeenCalledExactlyOnceWith({ permission_preset: first });
  expect(dialog()).toBeNull();
  expect(onAnswered).toHaveBeenCalledOnce();
});

it("saves the way chosen, each described by its own sentence", async () => {
  await open("workspace");
  const free = ways().find((way) => way.value === "unrestricted")!;
  expect(document.getElementById(free.getAttribute("aria-describedby")!)!.textContent).toBe(WAYS_OF_RUNNING.unrestricted.meaning);
  expect(document.getElementById(free.getAttribute("aria-labelledby")!)!.textContent).toBe(WAYS_OF_RUNNING.unrestricted.name);
  free.click();
  await settle();
  submit();
  await settle();
  expect(generated.answerSetup).toHaveBeenCalledWith({ permission_preset: "unrestricted" });
});

it.each(["button", "Escape"])("skips the question by the %s, leaving the default to be written", async (by) => {
  await open("workspace");
  if (by === "button") {
    [...document.querySelectorAll("button")].find((button) => button.textContent!.startsWith("Skip"))!.click();
  } else {
    dialog()!.dispatchEvent(new Event("cancel", { cancelable: true }));
  }
  await settle();
  expect(generated.answerSetup).toHaveBeenCalledExactlyOnceWith({});
  expect(dialog()).toBeNull();
});

it("stays open with the reason where the choice is not saved", async () => {
  await open("workspace");
  vi.mocked(generated.answerSetup).mockRejectedValue(new Error("The disk is full."));
  submit();
  await settle();
  expect(dialog()!.querySelector('[role="alert"]')!.textContent).toBe("The disk is full.");
  expect(ways()).toHaveLength(4);
});

it("tells a window that answers second that the first answer stands, and which it was", async () => {
  await open("workspace");
  ways().find((way) => way.value === "unrestricted")!.click();
  await settle();
  vi.mocked(generated.answerSetup).mockRejectedValue(new Error("Already chosen."));
  vi.mocked(generated.getSetup).mockResolvedValue({ waiting: false, offered_first: "workspace", in_force: "takes_what_it_needs" });
  submit();
  await settle();
  expect(dialog()!.open).toBe(true);
  expect(ways()).toHaveLength(0);
  const told = dialog()!.textContent!;
  expect(told).toContain(`your choice of “${WAYS_OF_RUNNING.unrestricted.name}” was not saved`);
  expect(told).toContain(`New sessions start with “${WAYS_OF_RUNNING.takes_what_it_needs.name}”`);
  submit();
  await settle();
  expect(dialog()).toBeNull();
  expect(onAnswered).toHaveBeenCalledOnce();
});

it("says so where this machine cannot hold an agent to the way chosen", async () => {
  vi.mocked(generated.hostSandbox).mockResolvedValue({ sandbox_enabled: true, allow_degraded_execution: false, problem: "missing" });
  await open("workspace");
  expect(dialog()!.textContent).toContain("This machine cannot run the sandbox");
  ways().find((way) => way.value === "unrestricted")!.click();
  await settle();
  expect(dialog()!.textContent).not.toContain("This machine cannot run the sandbox");
});
