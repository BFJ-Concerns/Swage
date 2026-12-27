// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";
import HostSandboxNotice from "../components/HostSandboxNotice.svelte";
import * as client from "../protocol/client";
import * as settings from "../api/settings";
import type { HostSandboxResponse } from "../protocol/HostSandboxResponse";
import type { SecuritySettingsResponse } from "../protocol/SecuritySettingsResponse";
import { savedInstallSecurity, securityRequestOrder, topicSecuritySaves } from "../stores/install-security";

// An install save published as the API layer does.
function publish(value: SecuritySettingsResponse): void {
  savedInstallSecurity.set({ asked: securityRequestOrder(), value });
}

vi.mock("../protocol/client", () => ({ hostSandbox: vi.fn() }));
vi.mock("../api/settings", () => ({ saveInstallSecuritySettings: vi.fn() }));

let component: ReturnType<typeof mount>;
afterEach(() => { unmount(component); document.body.innerHTML = ""; vi.resetAllMocks(); savedInstallSecurity.set(null); localStorage.clear(); });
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
  allow_degraded_execution: false,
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
  show({ problem: "cannot_start", detail: "No permissions to create new namespace", sandbox_enabled: true, allow_degraded_execution: false });
  await settle();
  expect(document.body.textContent).toContain("Let bubblewrap start a sandbox on this machine");
});

it.each([
  { problem: undefined, sandbox_enabled: true, allow_degraded_execution: false },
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
    publish(saved);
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
  publish({ effective: { sandbox_enabled: false } } as SecuritySettingsResponse);
  await settle();
  expect(document.querySelector('[aria-label="Sandbox unavailable"]')).toBeNull();
  publish({ effective: { sandbox_enabled: true } } as SecuritySettingsResponse);
  await settle();
  expect(document.querySelector('[aria-label="Sandbox unavailable"]')).not.toBeNull();
});

it("reads a save made before it opened without rewriting its finding again and again", async () => {
  publish({ effective: { sandbox_enabled: true } } as SecuritySettingsResponse);
  show(missing);
  await settle();
  expect(document.querySelector('[aria-label="Sandbox unavailable"]')).not.toBeNull();
  expect(client.hostSandbox).toHaveBeenCalledTimes(1);
});

it("says a turn asks, what an approval allows later, and where it is not the install's to say", async () => {
  show(missing);
  await settle();
  const text = (document.body.textContent ?? "").replace(/\s+/g, " ");
  expect(text).toContain("attended turns in a session with Only what you gave it ask before falling back to running without isolation");
  expect(text).toContain("allowing once lets later attended turns in that session do the same");
  expect(text).toContain("turns in the other sessions that use the sandbox, unattended and delegated turns fail without asking");
  expect(text).toContain("sessions with No limits skip the sandbox altogether");
  expect(text).toContain("unless a topic or agent sets otherwise");
  expect(text).toContain("For turns using that fallback, Landlock still restricts shell and Python writes");
  expect(text).toContain("as far as this machine's kernel supports it");
  // The yes is asked for here, so what stays open to such a turn is named.
  expect(text).toContain("blocks them from this gateway and from most of your local sockets");
  expect(text).toContain(
    "The sockets left open to them are your SSH agent's, those in the folders the turn was given, the system's lookups of names, and any you have listed under Settings → Security.",
  );
});

it("says turns run without asking where the install's configuration permits it", async () => {
  show({ ...missing, allow_degraded_execution: true });
  await settle();
  const text = document.body.textContent ?? "";
  expect(text).toContain("without asking");
  expect(text).not.toContain("ask before");
});

it("keeps a save made while its own reading was still on its way", async () => {
  let answer!: (finding: HostSandboxResponse) => void;
  vi.mocked(client.hostSandbox).mockReturnValue(new Promise(resolve => { answer = resolve; }));
  component = mount(HostSandboxNotice, { target: document.body });
  await settle();
  publish({ effective: { sandbox_enabled: false } } as SecuritySettingsResponse);
  await settle();
  // The reading was taken before the save, and still says the sandbox is on.
  answer(missing);
  await settle();
  expect(document.querySelector('[aria-label="Sandbox unavailable"]')).toBeNull();
});

const limited: HostSandboxResponse = {
  sandbox_enabled: true,
  allow_degraded_execution: false,
  limits: {
    gaps: ["gateway_api", "local_sockets"],
    finding: "A command can call this gateway as you do.",
    way_out: "Run Linux 7.1 or later. It is open for the topic Orchard.",
  },
};
const limits = () => document.querySelector('[aria-label="Sandbox limited by this machine\'s kernel"]');

it.each([true, false])("says what the kernel cannot refuse some turn's commands, the install's sandbox on or off (%s)", async (sandbox_enabled) => {
  show({ ...limited, sandbox_enabled });
  await settle();
  const text = (limits()?.textContent ?? "").replace(/\s+/g, " ");
  expect(text).toContain("cannot fully keep sandboxed commands from acting as you");
  expect(text).toContain("A command can call this gateway as you do.");
  expect(text).toContain("open for the topic Orchard");
});

it("says it within the notice of a sandbox that cannot run", async () => {
  show({ ...missing, limits: limited.limits });
  await settle();
  expect(document.querySelector('[aria-label="Sandbox unavailable"]')?.textContent).toContain("A command can call this gateway as you do.");
  expect(limits()).toBeNull();
});

it.each([
  ["the install's", () => publish({ effective: { sandbox_enabled: true } } as SecuritySettingsResponse)],
  ["a topic's", () => topicSecuritySaves.update((count) => count + 1)],
])("asks the gateway again once %s checks are saved", async (_whose, save) => {
  show({ ...limited, limits: undefined });
  await settle();
  expect(limits()).toBeNull();
  vi.mocked(client.hostSandbox).mockResolvedValue(limited);
  save();
  await settle();
  expect(limits()).not.toBeNull();
  vi.mocked(client.hostSandbox).mockResolvedValue({ ...limited, limits: undefined });
  save();
  await settle();
  expect(limits()).toBeNull();
});

it("keeps the latest reading when an earlier one answers after it", async () => {
  let answer!: (finding: HostSandboxResponse) => void;
  vi.mocked(client.hostSandbox).mockReturnValueOnce(new Promise(resolve => { answer = resolve; })).mockResolvedValue(limited);
  component = mount(HostSandboxNotice, { target: document.body });
  await settle();
  topicSecuritySaves.update((count) => count + 1);
  await settle();
  answer({ ...limited, limits: undefined });
  await settle();
  expect(limits()).not.toBeNull();
});

it("stays put aside in this browser until the gaps differ", async () => {
  show(limited);
  await settle();
  limits()!.querySelector("button")!.click();
  await settle();
  expect(limits()).toBeNull();
  unmount(component);
  show(limited);
  await settle();
  expect(limits()).toBeNull();
  unmount(component);
  show({ ...limited, limits: { ...limited.limits!, gaps: ["local_sockets"] } });
  await settle();
  expect(limits()).not.toBeNull();
});
