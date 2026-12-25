// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";
import PermissionPresetControl from "../components/PermissionPresetControl.svelte";
import * as generated from "../protocol/client";
import * as operator from "../api/operator";
import type { WorkSurfaceChannel } from "../api/work-surface";
import type { ServerEvent } from "../types";
import type { PermissionPresetResponse } from "../protocol/PermissionPresetResponse";

vi.mock("../protocol/client", () => ({
  getPermissionPreset: vi.fn(), switchPermissionPreset: vi.fn(),
  hostSandbox: vi.fn(async () => ({ sandbox_enabled: true, allow_degraded_execution: false })),
}));
vi.mock("../api/operator", () => ({ approvePendingAction: vi.fn(), rejectPendingAction: vi.fn() }));

let component: ReturnType<typeof mount>;
afterEach(() => { unmount(component); document.body.innerHTML = ""; vi.resetAllMocks(); });
async function settle() {
  for (let i = 0; i < 12; i++) await new Promise(resolve => setTimeout(resolve, 0));
}

function fakeChannel() {
  const handlers: ((event: ServerEvent) => void)[] = [];
  const channel: WorkSurfaceChannel & { closed: boolean } = {
    closed: false,
    onSignal: (handler) => { handlers.push(handler); },
    onReconnect: () => {},
    close() { this.closed = true; },
  };
  return { channel, signal: (event: ServerEvent) => handlers.forEach((handler) => handler(event)) };
}

const shown = () => (document.querySelector("select") as HTMLSelectElement).value;

it("shows a switch made from another client when the session signal arrives", async () => {
  const fake = fakeChannel();
  vi.mocked(generated.getPermissionPreset).mockResolvedValue({ status: "current", preset: "workspace" });
  component = mount(PermissionPresetControl, {
    target: document.body,
    props: { sessionId: "s1", initial: "workspace", openChannel: () => fake.channel },
  });
  await settle();
  expect(shown()).toBe("workspace");

  vi.mocked(generated.getPermissionPreset).mockResolvedValue({ status: "current", preset: "read_only" });
  fake.signal({ type: "session_updated", session_id: "other" });
  await settle();
  expect(shown()).toBe("workspace");

  fake.signal({ type: "session_updated", session_id: "s1" });
  await settle();
  expect(shown()).toBe("read_only");
  expect(generated.getPermissionPreset).toHaveBeenLastCalledWith("s1");
});

it("answers a switch to no limits through the session's own question", async () => {
  const fake = fakeChannel();
  const waiting: PermissionPresetResponse = {
    status: "confirmation_required",
    current_preset: "read_only",
    preset: "unrestricted",
    prompt: "Confirm this permission switch.",
    approval_id: "q1",
    subject: { kind: "unrestricted" },
    offered: ["once", "everywhere"],
  };
  vi.mocked(generated.getPermissionPreset).mockResolvedValue(waiting);
  component = mount(PermissionPresetControl, {
    target: document.body,
    props: { sessionId: "s1", initial: "workspace", openChannel: () => fake.channel },
  });
  await settle();
  expect(document.querySelector("[aria-label='Approval required']")).not.toBeNull();
  expect((document.querySelector("select") as HTMLSelectElement).disabled).toBe(true);
  expect(shown()).toBe("read_only");
  expect(document.body.textContent).toContain(waiting.prompt);

  const allow = [...document.querySelectorAll("button")].find((button) => button.textContent?.trim() === "Switch");
  allow!.click();
  await settle();
  expect(operator.approvePendingAction).toHaveBeenCalledWith("q1", "approval card", "once");

  vi.mocked(generated.getPermissionPreset).mockResolvedValue({ status: "current", preset: "unrestricted" });
  fake.signal({ type: "session_updated", session_id: "s1" });
  await settle();
  expect(document.querySelector("[aria-label='Approval required']")).toBeNull();
  expect(shown()).toBe("unrestricted");
});

function selectPreset(preset: string): void {
  const control = document.querySelector("select")!;
  control.value = preset;
  control.dispatchEvent(new Event("change", { bubbles: true }));
}

it.each(["response", "error"] as const)("ignores an older selection's %s", async (ending) => {
  const fake = fakeChannel();
  const older = Promise.withResolvers<PermissionPresetResponse>();
  vi.mocked(generated.getPermissionPreset).mockResolvedValue({ status: "current", preset: "workspace" });
  vi.mocked(generated.switchPermissionPreset)
    .mockReturnValueOnce(older.promise)
    .mockResolvedValueOnce({ status: "current", preset: "workspace" });
  component = mount(PermissionPresetControl, {
    target: document.body,
    props: { sessionId: "s1", initial: "workspace", openChannel: () => fake.channel },
  });
  await settle();

  selectPreset("takes_what_it_needs");
  expect(shown()).toBe("workspace");
  selectPreset("workspace");
  await settle();
  expect(generated.switchPermissionPreset).toHaveBeenNthCalledWith(1, "s1", { preset: "takes_what_it_needs" });
  expect(generated.switchPermissionPreset).toHaveBeenNthCalledWith(2, "s1", { preset: "workspace" });

  if (ending === "response") older.resolve({ status: "current", preset: "takes_what_it_needs" });
  else older.reject(new Error("The older switch failed"));
  await settle();
  expect(shown()).toBe("workspace");
  expect(document.querySelector("[role='alert']")).toBeNull();
});

it("refreshes after a switch without surfacing an older read or its question", async () => {
  const fake = fakeChannel();
  const older = Promise.withResolvers<PermissionPresetResponse>();
  const switching = Promise.withResolvers<PermissionPresetResponse>();
  vi.mocked(generated.getPermissionPreset)
    .mockResolvedValueOnce({ status: "current", preset: "workspace" })
    .mockReturnValueOnce(older.promise)
    .mockResolvedValue({ status: "current", preset: "takes_what_it_needs" });
  vi.mocked(generated.switchPermissionPreset).mockReturnValueOnce(switching.promise);
  component = mount(PermissionPresetControl, {
    target: document.body,
    props: { sessionId: "s1", initial: "workspace", openChannel: () => fake.channel },
  });
  await settle();

  fake.signal({ type: "session_updated", session_id: "s1" });
  expect(generated.getPermissionPreset).toHaveBeenCalledTimes(2);
  selectPreset("takes_what_it_needs");
  fake.signal({ type: "session_updated", session_id: "s1" });
  expect(generated.getPermissionPreset).toHaveBeenCalledTimes(2);
  switching.resolve({ status: "current", preset: "takes_what_it_needs" });
  await settle();
  expect(generated.getPermissionPreset).toHaveBeenCalledTimes(3);

  older.resolve({
    status: "confirmation_required",
    current_preset: "takes_what_it_needs",
    preset: "unrestricted",
    prompt: "Confirm this permission switch.",
    approval_id: "superseded",
    subject: { kind: "unrestricted" },
    offered: ["once"],
  });
  await settle();
  expect(shown()).toBe("takes_what_it_needs");
  expect(document.querySelector("[aria-label='Approval required']")).toBeNull();
});

it("offers the ways an agent can run, and read-only only while the session has it", async () => {
  const fake = fakeChannel();
  const offered = () => [...document.querySelectorAll("option")].map((option) => option.value);
  vi.mocked(generated.getPermissionPreset).mockResolvedValue({ status: "current", preset: "read_only" });
  component = mount(PermissionPresetControl, {
    target: document.body,
    props: { sessionId: "s1", initial: "read_only", openChannel: () => fake.channel },
  });
  await settle();
  const ways = ["workspace", "takes_what_it_needs", "unrestricted_but_asks", "unrestricted"];
  expect(offered()).toEqual(["read_only", ...ways]);

  vi.mocked(generated.switchPermissionPreset).mockResolvedValue({ status: "current", preset: "takes_what_it_needs" });
  const select = document.querySelector("select")!;
  select.value = "takes_what_it_needs";
  select.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  expect(generated.switchPermissionPreset).toHaveBeenCalledWith("s1", { preset: "takes_what_it_needs" });
  expect(shown()).toBe("takes_what_it_needs");
  expect(offered()).toEqual(ways);
});

it("says beside the menu, before it is opened, that a limit is not in force", async () => {
  const fake = fakeChannel();
  vi.mocked(generated.getPermissionPreset).mockResolvedValue({ status: "current", preset: "workspace" });
  component = mount(PermissionPresetControl, {
    target: document.body,
    props: { sessionId: "s1", initial: "workspace", sandboxEnabled: false, openChannel: () => fake.channel },
  });
  await settle();
  const button = document.querySelector<HTMLButtonElement>("button[aria-expanded]")!;
  expect(button.textContent).toContain("Not fully in force");
  button.click();
  await settle();
  expect(button.getAttribute("aria-expanded")).toBe("true");
  expect(document.getElementById(button.getAttribute("aria-controls")!)!.textContent).toContain("The sandbox is off here");
  button.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  await settle();
  expect(button.getAttribute("aria-expanded")).toBe("false");
});
