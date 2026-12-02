// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";
import HostSandboxNotice from "../components/HostSandboxNotice.svelte";
import * as client from "../protocol/client";
import * as settings from "../api/settings";
import type { HostSandboxResponse } from "../protocol/HostSandboxResponse";
import type { SecuritySettingsResponse } from "../protocol/SecuritySettingsResponse";
import { savedInstallSecurity } from "../stores/install-security";

vi.mock("../protocol/client", () => ({ hostSandbox: vi.fn() }));
vi.mock("../api/settings", () => ({ saveInstallSecuritySettings: vi.fn() }));

let component: ReturnType<typeof mount>;
afterEach(() => { unmount(component); document.body.innerHTML = ""; vi.resetAllMocks(); savedInstallSecurity.set(null); });
async function settle() {
  for (let i = 0; i < 12; i++) await new Promise(resolve => setTimeout(resolve, 0));
}
function show(finding: HostSandboxResponse) {
  vi.mocked(client.hostSandbox).mockResolvedValue(finding);
  component = mount(HostSandboxNotice, { target: document.body });
}
const missing: HostSandboxResponse = {
  problem: "missing",
  detail: "bwrap not found on PATH",
  sandbox_enabled: true,
};

it("names what stops the sandbox and both ways out", async () => {
  show(missing);
  await settle();
  const text = document.body.textContent ?? "";
  expect(text).toContain("bwrap not found on PATH");
  expect(text).toContain("Install bubblewrap and restart the gateway");
  expect(text).toContain("run this install without the sandbox");
});

it("names the start failure's own way out", async () => {
  show({ problem: "cannot_start", detail: "No permissions to create new namespace", sandbox_enabled: true });
  await settle();
  expect(document.body.textContent).toContain("Let bubblewrap start a sandbox on this machine");
});

it.each([
  { problem: undefined, sandbox_enabled: true },
  { ...missing, sandbox_enabled: false },
])("says nothing where the sandbox runs or the install has turned it off (%o)", async (finding) => {
  show(finding);
  await settle();
  expect(document.querySelector('[aria-label="Sandbox unavailable"]')).toBeNull();
});

it("turns the install's sandbox off through its security settings and goes away", async () => {
  show(missing);
  vi.mocked(settings.saveInstallSecuritySettings).mockImplementation(async () => {
    const saved = { effective: { sandbox_enabled: false } } as SecuritySettingsResponse;
    savedInstallSecurity.set(saved);
    return saved;
  });
  await settle();
  [...document.querySelectorAll("button")].find(button => button.textContent?.includes("Run without the sandbox"))!.click();
  await settle();
  expect(settings.saveInstallSecuritySettings).toHaveBeenCalledWith({ sandbox_enabled: false });
  expect(document.querySelector('[aria-label="Sandbox unavailable"]')).toBeNull();
});

it("keeps the notice and says why when the setting cannot be saved", async () => {
  show(missing);
  vi.mocked(settings.saveInstallSecuritySettings).mockRejectedValue(new Error("settings are read-only"));
  await settle();
  [...document.querySelectorAll("button")].find(button => button.textContent?.includes("Run without the sandbox"))!.click();
  await settle();
  expect(document.querySelector('[role="alert"]')?.textContent).toContain("settings are read-only");
  expect(document.querySelector('[aria-label="Sandbox unavailable"]')).not.toBeNull();
});

it("goes when the install's sandbox is turned off in Settings → Security, and returns when turned on", async () => {
  show(missing);
  await settle();
  savedInstallSecurity.set({ effective: { sandbox_enabled: false } } as SecuritySettingsResponse);
  await settle();
  expect(document.querySelector('[aria-label="Sandbox unavailable"]')).toBeNull();
  savedInstallSecurity.set({ effective: { sandbox_enabled: true } } as SecuritySettingsResponse);
  await settle();
  expect(document.querySelector('[aria-label="Sandbox unavailable"]')).not.toBeNull();
});

it("reads a save made before it opened without rewriting its finding again and again", async () => {
  savedInstallSecurity.set({ effective: { sandbox_enabled: true } } as SecuritySettingsResponse);
  show(missing);
  await settle();
  expect(document.querySelector('[aria-label="Sandbox unavailable"]')).not.toBeNull();
  expect(client.hostSandbox).toHaveBeenCalledTimes(1);
});
