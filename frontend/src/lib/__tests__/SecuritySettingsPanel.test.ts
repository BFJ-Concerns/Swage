// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";
import SecuritySettingsPanel from "../components/settings/SecuritySettingsPanel.svelte";
import * as api from "../api/settings";
import type { SecuritySettingsResponse } from "../protocol/SecuritySettingsResponse";
import type { SaveSecuritySettingsRequest } from "../protocol/SaveSecuritySettingsRequest";
import { WAYS_OF_RUNNING } from "../ways-of-running";
import { savedInstallSecurity, securityRequestOrder } from "../stores/install-security";

// An install save made elsewhere on the page, published as the API layer does.
function savedElsewhere(value: SecuritySettingsResponse): void {
  savedInstallSecurity.set({ asked: securityRequestOrder(), value });
}

vi.mock("../api/settings", () => ({
  fetchInstallSecuritySettings: vi.fn(), saveInstallSecuritySettings: vi.fn(),
  fetchTopicSecuritySettings: vi.fn(), saveTopicSecuritySettings: vi.fn(),
}));
vi.mock("../protocol/client", async (importOriginal) => ({
  ...await importOriginal<typeof import("../protocol/client")>(),
  hostSandbox: async () => ({ sandbox_enabled: true, allow_degraded_execution: false }),
}));
let component: ReturnType<typeof mount>;
afterEach(() => { unmount(component); document.body.innerHTML = ""; vi.resetAllMocks(); savedInstallSecurity.set(null); });
async function settle() {
  for (let i = 0; i < 12; i++) await new Promise(resolve => setTimeout(resolve, 0));
}
it.each([false, true])("sandbox-only stale form preserves a permanent approval (topic=%s)", async (topic) => {
  const reading: SecuritySettingsResponse = {
    available_tools: ["shell", "file_write"],
    scope: topic ? { kind: "topic", topic_id: "topic-1" } : { kind: "install" },
    effective: { local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: "open" as const, access_gate: "warn", require_approval: ["shell", "file_write"] },
    overrides: { sandbox_enabled: true, access_gate: topic ? undefined : "warn", require_approval: ["shell", "file_write"] },
    relaxed: [],
  };
  const copy = () => JSON.parse(JSON.stringify(reading));
  vi.mocked(api.fetchInstallSecuritySettings).mockImplementation(async () => copy());
  vi.mocked(api.fetchTopicSecuritySettings).mockImplementation(async () => copy());
  const save = vi.fn(async (overrides: SaveSecuritySettingsRequest) => {
    Object.assign(reading.overrides, JSON.parse(JSON.stringify(overrides)));
    Object.assign(reading.effective, reading.overrides);
    return copy();
  });
  // An install save is published to the page, as the API layer does.
  vi.mocked(api.saveInstallSecuritySettings).mockImplementation(async (overrides) => {
    const value = await save(overrides);
    savedElsewhere(value);
    return value;
  });
  vi.mocked(api.saveTopicSecuritySettings).mockImplementation(async (_id, overrides) => save(overrides));
  component = mount(SecuritySettingsPanel, { target: document.body, props: { topicId: topic ? "topic-1" : null } });
  await settle();
  // Another approval action persists its decision after this form has loaded.
  reading.overrides.require_approval = ["file_write"];
  reading.effective.require_approval = ["file_write"];
  const sandbox = document.querySelector<HTMLSelectElement>(`[aria-label="Sandbox for ${topic ? "this topic" : "the install"}"]`)!;
  sandbox.value = "off"; sandbox.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  expect(reading.overrides.require_approval, "sandbox-only save restored a permanently approved tool").toEqual(["file_write"]);
  expect(save).toHaveBeenLastCalledWith({ sandbox_enabled: false });
  // A saved form has no pending edits, so a second save sends no overrides.
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  expect(save).toHaveBeenLastCalledWith({});
  // A later explicit approval edit still replaces the list, including clearing it.
  document.querySelector<HTMLButtonElement>('[aria-label="Remove file_write approval"]')!.click();
  await settle();
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  expect(save).toHaveBeenLastCalledWith({ require_approval: [] });
});

it("sends explicit null only for controls changed to inherit", async () => {
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue({
    available_tools: [], scope: { kind: "install" },
    effective: { local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: false, sandbox_network: "open" as const, access_gate: "off", require_approval: [] },
    overrides: { sandbox_enabled: false, access_gate: "off", require_approval: [] }, relaxed: [],
  });
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  for (const select of document.querySelectorAll<HTMLSelectElement>("select")) {
    select.value = "inherit"; select.dispatchEvent(new Event("change", { bubbles: true }));
  }
  await settle();
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  expect(api.saveInstallSecuritySettings).toHaveBeenCalledWith({
    sandbox_enabled: null, sandbox_network: null, require_approval: null, access_gate: null,
    permission_preset: null, ask_before_changes: null, local_sockets: null, browser_hosts: null,
  });
});

it.each(["open", "none"] as const)("leaves out the list of hosts while the sandbox's network is %s", async (network) => {
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue({
    available_tools: [], scope: { kind: "install" },
    effective: { local_sockets: [], egress_hosts: ["*.example.org"], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: network, access_gate: "token", require_approval: [] },
    overrides: { egress_hosts: ["*.example.org"] }, relaxed: [],
  });
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  expect(document.querySelector('[aria-label="Local sockets for the install"]')).not.toBeNull();
  expect(document.querySelector('[aria-label="Hosts reached without asking for the install"]')).toBeNull();
  expect(document.body.textContent).not.toContain("*.example.org");
});

it.each([false, true])("saves the sockets and hosts a sandboxed command may reach (topic=%s)", async (topic) => {
  const reading: SecuritySettingsResponse = {
    available_tools: [], scope: topic ? { kind: "topic", topic_id: "topic-1" } : { kind: "install" },
    effective: { local_sockets: ["/run/docker.sock"], egress_hosts: [], browser_hosts: [], environment_passthrough: ["EDITOR"], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: "proxy", access_gate: "token", require_approval: [] },
    overrides: {}, relaxed: [],
  };
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(reading);
  vi.mocked(api.fetchTopicSecuritySettings).mockResolvedValue(reading);
  vi.mocked(api.saveInstallSecuritySettings).mockResolvedValue(reading);
  vi.mocked(api.saveTopicSecuritySettings).mockResolvedValue(reading);
  component = mount(SecuritySettingsPanel, { target: document.body, props: { topicId: topic ? "topic-1" : null } });
  await settle();
  const readout = document.querySelector('[aria-label="Effective security checks"]')!;
  expect(readout.textContent).toContain("Local sockets: /run/docker.sock");
  expect(readout.textContent).toContain("Variables passed to commands: EDITOR");

  const scope = topic ? "this topic" : "the install";
  const mode = document.querySelector<HTMLSelectElement>(`[aria-label="Local sockets for ${scope}"]`)!;
  mode.value = "own"; mode.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  // A scope's own list starts from the one it was following.
  const sockets = document.querySelector<HTMLTextAreaElement>('[aria-label="Local sockets, one to a line"]')!;
  expect(sockets.value).toBe("/run/docker.sock");
  sockets.value = "/run/docker.sock\n\n  ~/db/  \n"; sockets.dispatchEvent(new Event("input", { bubbles: true }));
  const hosts = document.querySelector<HTMLSelectElement>(`[aria-label="Hosts reached without asking for ${scope}"]`)!;
  hosts.value = "own"; hosts.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  const names = document.querySelector<HTMLTextAreaElement>('[aria-label="Hosts reached without asking, one to a line"]')!;
  names.value = "*.example.org"; names.dispatchEvent(new Event("input", { bubbles: true }));
  await settle();
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  const sent = { local_sockets: ["/run/docker.sock", "~/db/"], egress_hosts: ["*.example.org"] };
  if (topic) expect(api.saveTopicSecuritySettings).toHaveBeenCalledWith("topic-1", sent);
  else expect(api.saveInstallSecuritySettings).toHaveBeenCalledWith(sent);
});

it("shows the confinement and questions new sessions with no limits use", async () => {
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue({
    available_tools: ["shell"], scope: { kind: "install" },
    effective: {
      local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [],
      permission_preset: "unrestricted", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true,
      sandbox_network: "open", access_gate: "token", require_approval: ["shell"],
    },
    overrides: { permission_preset: "unrestricted" }, relaxed: [],
  });
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  const readout = document.querySelector('[aria-label="Effective security checks"]')!;
  expect(readout.textContent).toContain("Sandbox for new sessions: Off");
  expect(readout.textContent).toContain("Approval prompts for new sessions: none");
});

it("shows and sets asking before changes with the preset it goes with", async () => {
  const reading = (asks: boolean): SecuritySettingsResponse => ({
    available_tools: [], scope: { kind: "topic", topic_id: "topic-1" },
    effective: { local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: asks, questions_skipped: false, sandbox_enabled: true, sandbox_network: "open", access_gate: "token", require_approval: ["shell"] },
    overrides: asks ? { permission_preset: "workspace", ask_before_changes: true } : {}, relaxed: [],
  });
  vi.mocked(api.fetchTopicSecuritySettings).mockResolvedValue(reading(true));
  vi.mocked(api.saveTopicSecuritySettings).mockImplementation(async (_, sent) => reading(sent.ask_before_changes === true));
  component = mount(SecuritySettingsPanel, { target: document.body, props: { topicId: "topic-1" } });
  await settle();
  const readout = document.querySelector('[aria-label="Effective security checks"]')!;
  const menu = document.querySelector<HTMLSelectElement>("#security-preset")!;
  expect(readout.textContent).toContain("How agents run in new sessions: Only what you gave it");
  expect(readout.textContent).toContain("Approval prompts for new sessions: before each change");
  const box = () => document.querySelector<HTMLInputElement>("fieldset input[type='checkbox'][aria-describedby$='-meaning']");
  expect(menu.value).toBe("workspace");
  expect(box()!.checked).toBe(true);

  const save = async () => {
    document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await settle();
  };
  box()!.click();
  await save();
  expect(api.saveTopicSecuritySettings).toHaveBeenLastCalledWith("topic-1", { permission_preset: "workspace", ask_before_changes: false });
  menu.value = "workspace"; menu.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  box()!.click();
  await save();
  expect(api.saveTopicSecuritySettings).toHaveBeenLastCalledWith("topic-1", { permission_preset: "workspace", ask_before_changes: true });
  menu.value = "inherit"; menu.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  // A scope that follows the one beneath follows it in both.
  expect(box()).toBeNull();
  await save();
  expect(api.saveTopicSecuritySettings).toHaveBeenLastCalledWith("topic-1", { permission_preset: null, ask_before_changes: null });
});

it("confines the sandbox network for the install", async () => {
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue({
    available_tools: [], scope: { kind: "install" },
    effective: { local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: "open", access_gate: "token", require_approval: [] },
    overrides: {}, relaxed: [],
  });
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  const network = document.querySelector<HTMLSelectElement>('[aria-label="Sandbox network for the install"]')!;
  expect([...network.options].map((option) => option.value)).toEqual(["inherit", "open", "none"]);
  network.value = "none"; network.dispatchEvent(new Event("change", { bubbles: true }));
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  expect(api.saveInstallSecuritySettings).toHaveBeenLastCalledWith({ sandbox_network: "none" });
});

it("follows the install's sandbox saved elsewhere on the page", async () => {
  const reading = (enabled: boolean): SecuritySettingsResponse => ({
    available_tools: ["shell"],
    scope: { kind: "install" },
    effective: { local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], sandbox_enabled: enabled, sandbox_network: "open", access_gate: "token", require_approval: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false },
    overrides: enabled ? {} : { sandbox_enabled: false },
    relaxed: [],
  });
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(reading(true));
  component = mount(SecuritySettingsPanel, { target: document.body, props: { topicId: null } });
  await settle();
  const select = () => document.querySelector<HTMLSelectElement>('[aria-label="Sandbox for the install"]')!;
  expect(select().value).toBe("inherit");
  savedElsewhere(reading(false));
  await settle();
  expect(select().value).toBe("off");
  expect(document.body.textContent).toContain("Sandbox: Off");
});

it("reloads a topic's checks once for a save made elsewhere, and only then", async () => {
  const reading = (): SecuritySettingsResponse => ({
    available_tools: ["shell"],
    scope: { kind: "topic", topic_id: "topic-1" },
    effective: { local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], sandbox_enabled: true, sandbox_network: "open", access_gate: "token", require_approval: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false },
    overrides: {},
    relaxed: [],
  });
  // A save made before the panel opened is still held for the page.
  savedElsewhere({ ...reading(), scope: { kind: "install" } });
  vi.mocked(api.fetchTopicSecuritySettings).mockImplementation(async () => reading());
  component = mount(SecuritySettingsPanel, { target: document.body, props: { topicId: "topic-1" } });
  await settle();
  expect(api.fetchTopicSecuritySettings).toHaveBeenCalledTimes(1);
  savedElsewhere({ ...reading(), scope: { kind: "install" } });
  await settle();
  await settle();
  expect(api.fetchTopicSecuritySettings).toHaveBeenCalledTimes(2);
});

function installReading(enabled: boolean): SecuritySettingsResponse {
  return {
    available_tools: ["shell"],
    scope: { kind: "install" },
    effective: { local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], sandbox_enabled: enabled, sandbox_network: "open", access_gate: "token", require_approval: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false },
    overrides: enabled ? {} : { sandbox_enabled: false },
    relaxed: [],
  };
}

it("shows a save made elsewhere while keeping the draft being edited", async () => {
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(installReading(true));
  component = mount(SecuritySettingsPanel, { target: document.body, props: { topicId: null } });
  await settle();
  const network = document.querySelector<HTMLSelectElement>('[aria-label="Sandbox network for the install"]')!;
  network.value = "none"; network.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  savedElsewhere(installReading(false));
  await settle();
  expect(document.body.textContent).toContain("Sandbox: Off");
  expect(document.querySelector<HTMLSelectElement>('[aria-label="Sandbox for the install"]')!.value).toBe("off");
  expect(network.value, "the draft survives the save shown beneath it").toBe("none");
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  expect(api.saveInstallSecuritySettings).toHaveBeenLastCalledWith({ sandbox_network: "none" });
});

it("keeps a save made elsewhere while its first reading was still on its way", async () => {
  let answer!: (reading: SecuritySettingsResponse) => void;
  vi.mocked(api.fetchInstallSecuritySettings).mockReturnValue(new Promise(resolve => { answer = resolve; }));
  component = mount(SecuritySettingsPanel, { target: document.body, props: { topicId: null } });
  await settle();
  savedElsewhere(installReading(false));
  await settle();
  // The reading was taken before the save, and still says the sandbox is on.
  answer(installReading(true));
  await settle();
  expect(document.body.textContent).toContain("Sandbox: Off");
  expect(document.querySelector<HTMLSelectElement>('[aria-label="Sandbox for the install"]')!.value).toBe("off");
});

it("keeps a topic draft through the reading a save elsewhere starts", async () => {
  const reading = (enabled: boolean): SecuritySettingsResponse => ({
    ...installReading(enabled),
    scope: { kind: "topic", topic_id: "topic-1" },
    overrides: {},
  });
  vi.mocked(api.fetchTopicSecuritySettings).mockResolvedValueOnce(reading(true));
  component = mount(SecuritySettingsPanel, { target: document.body, props: { topicId: "topic-1" } });
  await settle();
  let answer!: (value: SecuritySettingsResponse) => void;
  vi.mocked(api.fetchTopicSecuritySettings).mockReturnValueOnce(new Promise(resolve => { answer = resolve; }));
  savedElsewhere(installReading(false));
  await settle();
  // Edited while the topic's checks are being read again.
  const sandbox = document.querySelector<HTMLSelectElement>('[aria-label="Sandbox for this topic"]')!;
  sandbox.value = "on"; sandbox.dispatchEvent(new Event("change", { bubbles: true }));
  answer(reading(false));
  await settle();
  expect(document.body.textContent).toContain("Sandbox: Off");
  expect(sandbox.value, "the edit made during the read survives it").toBe("on");
});

it("clears a failed reading once a later reading is shown", async () => {
  vi.mocked(api.fetchInstallSecuritySettings).mockRejectedValue(new Error("gateway unavailable"));
  component = mount(SecuritySettingsPanel, { target: document.body, props: { topicId: null } });
  await settle();
  const alert = () => document.querySelector('[aria-label="Security settings"] [role="alert"]');
  expect(alert()?.textContent).toBe("gateway unavailable");
  savedElsewhere(installReading(false));
  await settle();
  expect(document.body.textContent).toContain("Sandbox: Off");
  expect(alert(), "the recovered panel still shows the failed read").toBeNull();
});

it("shows the install's newer state when a topic save answers after the reading it started", async () => {
  const reading = (enabled: boolean): SecuritySettingsResponse => ({
    ...installReading(enabled),
    scope: { kind: "topic", topic_id: "topic-1" },
    overrides: {},
  });
  vi.mocked(api.fetchTopicSecuritySettings).mockResolvedValue(reading(true));
  component = mount(SecuritySettingsPanel, { target: document.body, props: { topicId: "topic-1" } });
  await settle();
  let answerSave!: (value: SecuritySettingsResponse) => void;
  vi.mocked(api.saveTopicSecuritySettings).mockReturnValueOnce(new Promise(resolve => { answerSave = resolve; }));
  const network = document.querySelector<HTMLSelectElement>('[aria-label="Sandbox network for this topic"]')!;
  network.value = "none"; network.dispatchEvent(new Event("change", { bubbles: true }));
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  // The install's sandbox is switched off while the topic save is on its
  // way; the topic's checks are read again and show it.
  vi.mocked(api.fetchTopicSecuritySettings).mockResolvedValue(reading(false));
  savedElsewhere(installReading(false));
  await settle();
  expect(document.body.textContent).toContain("Sandbox: Off");
  // The save, applied before the install changed, answers last.
  answerSave(reading(true));
  await settle();
  expect(document.body.textContent, "the topic save's older answer undid the install's change").toContain("Sandbox: Off");
  expect(document.querySelector('[role="status"]')?.textContent).toContain("Saved.");
});

it("keeps a failed reading over an older reading that answers after it", async () => {
  const reading = (enabled: boolean): SecuritySettingsResponse => ({
    ...installReading(enabled),
    scope: { kind: "topic", topic_id: "topic-1" },
    overrides: {},
  });
  vi.mocked(api.fetchTopicSecuritySettings).mockResolvedValueOnce(reading(true));
  component = mount(SecuritySettingsPanel, { target: document.body, props: { topicId: "topic-1" } });
  await settle();
  let answerOlder!: (value: SecuritySettingsResponse) => void;
  vi.mocked(api.fetchTopicSecuritySettings)
    .mockReturnValueOnce(new Promise(resolve => { answerOlder = resolve; }))
    .mockRejectedValueOnce(new Error("gateway unavailable"));
  savedElsewhere(installReading(false));
  await settle();
  savedElsewhere(installReading(true));
  await settle();
  const alert = () => document.querySelector('[aria-label="Security settings"] [role="alert"]');
  expect(alert()?.textContent).toBe("gateway unavailable");
  answerOlder(reading(false));
  await settle();
  expect(alert()?.textContent, "an older reading cleared the newer failure").toBe("gateway unavailable");
});

it("saves the sites the browser opens without asking", async () => {
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue({
    available_tools: [], scope: { kind: "install" },
    effective: { local_sockets: [], egress_hosts: [], browser_hosts: ["wiki.example.org"], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: "open", access_gate: "token", require_approval: [] },
    overrides: { browser_hosts: ["wiki.example.org"] }, relaxed: [],
  });
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  expect(document.querySelector('[aria-label="Effective security checks"]')!.textContent)
    .toContain("Sites the browser opens without asking: wiki.example.org");
  const sites = document.querySelector<HTMLTextAreaElement>('[aria-label="Sites the browser opens without asking, one to a line"]')!;
  sites.value = "wiki.example.org\n192.168.1.20\n"; sites.dispatchEvent(new Event("input", { bubbles: true }));
  await settle();
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  expect(api.saveInstallSecuritySettings).toHaveBeenLastCalledWith({ browser_hosts: ["wiki.example.org", "192.168.1.20"] });
});

it.each([false, true])("offers the ways an agent can run with what the chosen one means (topic=%s)", async (topic) => {
  const reading: SecuritySettingsResponse = {
    available_tools: [], scope: topic ? { kind: "topic", topic_id: "topic-1" } : { kind: "install" },
    effective: { local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: "open", access_gate: "token", require_approval: [] },
    overrides: {}, relaxed: [],
  };
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(reading);
  vi.mocked(api.fetchTopicSecuritySettings).mockResolvedValue(reading);
  component = mount(SecuritySettingsPanel, { target: document.body, props: { topicId: topic ? "topic-1" : null } });
  await settle();
  const scope = topic ? "this topic" : "the install";
  const menu = document.querySelector<HTMLSelectElement>(`[aria-label="How agents run in new sessions in ${scope}"]`)!;
  const meaning = () => document.getElementById("security-preset-meaning")!.textContent;
  expect([...menu.options].map((option) => option.value))
    .toEqual(["inherit", "workspace", "takes_what_it_needs", "unrestricted_but_asks", "unrestricted"]);
  expect(meaning()).toContain(WAYS_OF_RUNNING.workspace.meaning);
  expect(meaning()).not.toContain("The sandbox is off here");

  menu.value = "takes_what_it_needs"; menu.dispatchEvent(new Event("change", { bubbles: true }));
  const sandbox = document.querySelector<HTMLSelectElement>(`[aria-label="Sandbox for ${scope}"]`)!;
  sandbox.value = "off"; sandbox.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  expect(meaning()).toContain(WAYS_OF_RUNNING.takes_what_it_needs.meaning);
  // The limit is not claimed for the sandbox about to be turned off.
  expect(meaning()).toContain("The sandbox is off here");
});
