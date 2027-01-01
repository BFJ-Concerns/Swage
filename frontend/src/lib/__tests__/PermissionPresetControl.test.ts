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

/** The way shown, and "+ask" where the page says that changes wait. */
const shown = () => (document.querySelector("select") as HTMLSelectElement).value
  + (document.querySelector("button[aria-expanded]")?.textContent?.includes("Asks before changes") ? "+ask" : "");

it("shows a switch made from another client when the session signal arrives", async () => {
  const fake = fakeChannel();
  vi.mocked(generated.getPermissionPreset).mockResolvedValue({ status: "current", preset: "workspace", ask_before_changes: false });
  component = mount(PermissionPresetControl, {
    target: document.body,
    props: { sessionId: "s1", initial: { preset: "workspace", ask_before_changes: false }, openChannel: () => fake.channel },
  });
  await settle();
  expect(shown()).toBe("workspace");

  vi.mocked(generated.getPermissionPreset).mockResolvedValue({ status: "current", preset: "workspace", ask_before_changes: true });
  fake.signal({ type: "session_updated", session_id: "other" });
  await settle();
  expect(shown()).toBe("workspace");

  fake.signal({ type: "session_updated", session_id: "s1" });
  await settle();
  expect(shown()).toBe("workspace+ask");
  expect(generated.getPermissionPreset).toHaveBeenLastCalledWith("s1");
});

it("answers a switch to no limits through the session's own question", async () => {
  const fake = fakeChannel();
  const waiting: PermissionPresetResponse = {
    status: "confirmation_required",
    current_preset: "workspace",
    current_ask_before_changes: true,
    preset: "unrestricted",
    ask_before_changes: false,
    prompt: "Confirm this permission switch.",
    approval_id: "q1",
    subject: { kind: "unrestricted" },
    offered: ["once", "everywhere"],
  };
  vi.mocked(generated.getPermissionPreset).mockResolvedValue(waiting);
  component = mount(PermissionPresetControl, {
    target: document.body,
    props: { sessionId: "s1", initial: { preset: "workspace", ask_before_changes: false }, openChannel: () => fake.channel },
  });
  await settle();
  expect(document.querySelector("[aria-label='Your answer is needed']")).not.toBeNull();
  expect((document.querySelector("select") as HTMLSelectElement).disabled).toBe(true);
  expect(shown()).toBe("workspace+ask");
  expect(document.body.textContent).toContain(waiting.prompt);

  const allow = [...document.querySelectorAll("button")].find((button) => button.textContent?.trim() === "Switch");
  allow!.click();
  await settle();
  expect(operator.approvePendingAction).toHaveBeenCalledWith("q1", "approval card", "once");

  vi.mocked(generated.getPermissionPreset).mockResolvedValue({ status: "current", preset: "unrestricted", ask_before_changes: false });
  fake.signal({ type: "session_updated", session_id: "s1" });
  await settle();
  expect(document.querySelector("[aria-label='Your answer is needed']")).toBeNull();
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
  vi.mocked(generated.getPermissionPreset).mockResolvedValue({ status: "current", preset: "workspace", ask_before_changes: false });
  vi.mocked(generated.switchPermissionPreset)
    .mockReturnValueOnce(older.promise)
    .mockResolvedValueOnce({ status: "current", preset: "workspace", ask_before_changes: false });
  component = mount(PermissionPresetControl, {
    target: document.body,
    props: { sessionId: "s1", initial: { preset: "workspace", ask_before_changes: false }, openChannel: () => fake.channel },
  });
  await settle();

  selectPreset("takes_what_it_needs");
  expect(shown()).toBe("workspace");
  selectPreset("workspace");
  await settle();
  expect(generated.switchPermissionPreset).toHaveBeenNthCalledWith(1, "s1", { preset: "takes_what_it_needs", ask_before_changes: false });
  expect(generated.switchPermissionPreset).toHaveBeenNthCalledWith(2, "s1", { preset: "workspace", ask_before_changes: false });

  if (ending === "response") older.resolve({ status: "current", preset: "takes_what_it_needs", ask_before_changes: false });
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
    .mockResolvedValueOnce({ status: "current", preset: "workspace", ask_before_changes: false })
    .mockReturnValueOnce(older.promise)
    .mockResolvedValue({ status: "current", preset: "takes_what_it_needs", ask_before_changes: false });
  vi.mocked(generated.switchPermissionPreset).mockReturnValueOnce(switching.promise);
  component = mount(PermissionPresetControl, {
    target: document.body,
    props: { sessionId: "s1", initial: { preset: "workspace", ask_before_changes: false }, openChannel: () => fake.channel },
  });
  await settle();

  fake.signal({ type: "session_updated", session_id: "s1" });
  expect(generated.getPermissionPreset).toHaveBeenCalledTimes(2);
  selectPreset("takes_what_it_needs");
  fake.signal({ type: "session_updated", session_id: "s1" });
  expect(generated.getPermissionPreset).toHaveBeenCalledTimes(2);
  switching.resolve({ status: "current", preset: "takes_what_it_needs", ask_before_changes: false });
  await settle();
  expect(generated.getPermissionPreset).toHaveBeenCalledTimes(3);

  older.resolve({
    status: "confirmation_required",
    current_preset: "takes_what_it_needs",
    current_ask_before_changes: false,
    preset: "unrestricted",
    ask_before_changes: false,
    prompt: "Confirm this permission switch.",
    approval_id: "superseded",
    subject: { kind: "unrestricted" },
    offered: ["once"],
  });
  await settle();
  expect(shown()).toBe("takes_what_it_needs");
  expect(document.querySelector("[aria-label='Your answer is needed']")).toBeNull();
});

it("offers the ways an agent can run, and beside them that changes wait for a yes", async () => {
  const fake = fakeChannel();
  vi.mocked(generated.getPermissionPreset).mockResolvedValue({ status: "current", preset: "workspace", ask_before_changes: true });
  component = mount(PermissionPresetControl, {
    target: document.body,
    props: { sessionId: "s1", openChannel: () => fake.channel },
  });
  await settle();
  expect([...document.querySelectorAll("option")].map((option) => option.value))
    .toEqual(["workspace", "takes_what_it_needs", "unrestricted_but_asks", "unrestricted"]);

  // Another way keeps what is asked, and the box changes that alone.
  vi.mocked(generated.switchPermissionPreset)
    .mockResolvedValueOnce({ status: "current", preset: "takes_what_it_needs", ask_before_changes: true })
    .mockResolvedValueOnce({ status: "current", preset: "takes_what_it_needs", ask_before_changes: false });
  selectPreset("takes_what_it_needs");
  await settle();
  expect(generated.switchPermissionPreset).toHaveBeenLastCalledWith("s1", { preset: "takes_what_it_needs", ask_before_changes: true });
  expect(shown()).toBe("takes_what_it_needs+ask");

  document.querySelector<HTMLButtonElement>("button[aria-expanded]")!.click();
  await settle();
  const box = document.querySelector<HTMLInputElement>("input[type='checkbox']")!;
  expect(box.checked).toBe(true);
  box.click();
  await settle();
  expect(generated.switchPermissionPreset).toHaveBeenLastCalledWith("s1", { preset: "takes_what_it_needs", ask_before_changes: false });
  expect(box.checked).toBe(false);
  expect(shown()).toBe("takes_what_it_needs");
});

it("says beside the menu, before it is opened, that a limit is not in force", async () => {
  const fake = fakeChannel();
  vi.mocked(generated.getPermissionPreset).mockResolvedValue({ status: "current", preset: "workspace", ask_before_changes: false });
  component = mount(PermissionPresetControl, {
    target: document.body,
    props: { sessionId: "s1", initial: { preset: "workspace", ask_before_changes: false }, sandboxEnabled: false, openChannel: () => fake.channel },
  });
  await settle();
  const button = document.querySelector<HTMLButtonElement>("button[aria-expanded]")!;
  expect(button.textContent).toContain("Not fully in force");
  button.click();
  await settle();
  expect(button.getAttribute("aria-expanded")).toBe("true");
  expect(document.getElementById(button.getAttribute("aria-controls")!)!.textContent).toContain("The sandbox is off,");
  button.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  await settle();
  expect(button.getAttribute("aria-expanded")).toBe("false");
});

it("says what a program with a sandbox of its own does not hold, and nothing where there are no limits", async () => {
  const fake = fakeChannel();
  const reply = (preset: "workspace" | "unrestricted", program?: "antigravity" | "codex") =>
    vi.mocked(generated.getPermissionPreset).mockResolvedValue({ status: "current", preset, ask_before_changes: false, program });
  const button = () => document.querySelector<HTMLButtonElement>("button[aria-expanded]")!;
  const said = () => document.getElementById(button().getAttribute("aria-controls")!)!.textContent;
  reply("workspace", "antigravity");
  component = mount(PermissionPresetControl, {
    target: document.body,
    props: { sessionId: "s1", openChannel: () => fake.channel },
  });
  await settle();
  expect(button().textContent).toContain("Not fully in force");
  button().click();
  await settle();
  expect(said()).toContain("Antigravity's own sandbox, not Swage, decides");

  const now = async (...answer: Parameters<typeof reply>) => {
    reply(...answer);
    fake.signal({ type: "session_updated", session_id: "s1" });
    await settle();
  };
  await now("unrestricted", "antigravity");
  expect(said()).not.toContain("Antigravity");
  expect(button().textContent).not.toContain("Not fully in force");

  await now("workspace", "codex");
  expect(said()).toContain("Codex holds its own commands to these limits");
  expect(button().textContent).not.toContain("Not fully in force");

  await now("workspace");
  expect(said()).not.toContain("Codex");
});

it("explains skipped questions in the conversation Permissions popover when ask_before_changes is off", async () => {
  const fake = fakeChannel();
  vi.mocked(generated.getPermissionPreset).mockResolvedValue({
    status: "current",
    preset: "workspace",
    ask_before_changes: false,
  });
  component = mount(PermissionPresetControl, {
    target: document.body,
    props: { sessionId: "s1", questionsSkipped: true, openChannel: () => fake.channel },
  });
  await settle();
  const button = document.querySelector<HTMLButtonElement>("button[aria-expanded]")!;
  button.click();
  await settle();
  const popover = document.getElementById(button.getAttribute("aria-controls")!)!.textContent!;
  expect(popover).toContain("Questions are skipped in this scope");
  expect(popover).toContain("Acting or posting in your place still asks each time (reading for you does not)");
  expect(popover).not.toContain("Asks before using files outside the folders you gave it.");
});
