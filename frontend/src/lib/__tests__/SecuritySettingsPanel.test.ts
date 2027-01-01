// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";
import SecuritySettingsPanel from "../components/settings/SecuritySettingsPanel.svelte";
import * as api from "../api/settings";
import * as topicsApi from "../api/topics";
import type { Topic } from "../types";
import type { SecuritySettingsResponse } from "../protocol/SecuritySettingsResponse";
import type { SaveSecuritySettingsRequest } from "../protocol/SaveSecuritySettingsRequest";
import { ApiError } from "../api/error";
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
// The install's page lists the topics to say which relax a check of their
// own; none does unless a test says so.
vi.mock("../api/topics", () => ({ listTopics: vi.fn() }));
beforeEach(() => { vi.mocked(topicsApi.listTopics).mockResolvedValue([]); });
let component: ReturnType<typeof mount>;
afterEach(() => { unmount(component); document.body.innerHTML = ""; vi.resetAllMocks(); savedInstallSecurity.set(null); });
async function settle() {
  for (let i = 0; i < 12; i++) await new Promise(resolve => setTimeout(resolve, 0));
}
it.each([false, true])("sandbox-only stale form preserves a permanent approval (topic=%s)", async (topic) => {
  const reading: SecuritySettingsResponse = {
    available_tools: ["shell", "file_write"],
    scope: topic ? { kind: "topic", topic_id: "topic-1" } : { kind: "install" },
    effective: { waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: "open" as const, access_gate: "warn", require_approval: ["shell", "file_write"] },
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
  // Undoing a choice leaves the next editor's change alone.
  for (const [id, changed, original] of [
    ["network", "none", "inherit"], ["preset", "takes_what_it_needs", "inherit"],
    ["approvals", "inherit", "own"], ["local_sockets", "own", "inherit"],
    ...(topic ? [] : [["access", "off", "warn"]]),
  ]) {
    const control = document.querySelector<HTMLSelectElement>("#security-" + id)!;
    for (const value of [changed, original]) {
      control.value = value;
      control.dispatchEvent(new Event("change", { bubbles: true }));
      await settle();
    }
  }
  const timeout = document.querySelector<HTMLInputElement>('[aria-label="Timeout for shell"]')!;
  for (const value of ["27", ""]) {
    timeout.value = value;
    timeout.dispatchEvent(new Event("change", { bubbles: true }));
    await settle();
  }
  reading.overrides.sandbox_network = "proxy";
  reading.effective.sandbox_network = "proxy";
  // Another approval action persists its decision after this form has loaded.
  reading.overrides.require_approval = ["file_write"];
  reading.effective.require_approval = ["file_write"];
  const sandbox = document.querySelector<HTMLSelectElement>(`[aria-label="Sandbox for ${topic ? "this topic" : "this installation"}"]`)!;
  sandbox.value = "off"; sandbox.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  expect(reading.overrides.require_approval, "sandbox-only save restored a permanently approved tool").toEqual(["file_write"]);
  expect(save).toHaveBeenLastCalledWith({ sandbox_enabled: false });
  // Reverting the sandbox and host modes also leaves no changes.
  for (const [id, values] of [["sandbox", ["on", "off"]], ["egress_hosts", ["own", "inherit"]]] as const) {
    const control = document.querySelector<HTMLSelectElement>("#security-" + id)!;
    for (const value of values) {
      control.value = value;
      control.dispatchEvent(new Event("change", { bubbles: true }));
      await settle();
    }
  }
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  expect(save).toHaveBeenLastCalledWith({});
  // A later explicit approval edit still replaces the list, including clearing it.
  document.querySelector<HTMLButtonElement>('[aria-label="Remove file_write approval"]')!.click();
  await settle();
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  expect(save).toHaveBeenLastCalledWith({ require_approval: [], list_baseline: { require_approval: ["file_write"] } });
});

it("sends explicit null only for controls changed to inherit", async () => {
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue({
    available_tools: [], scope: { kind: "install" },
    effective: { waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: false, sandbox_network: "open" as const, access_gate: "off", require_approval: [] },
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
    list_baseline: { require_approval: [] }, sandbox_enabled: null, require_approval: null, access_gate: null,
  });
});

it.each(["open", "none"] as const)("leaves out the list of hosts while the sandbox's network is %s", async (network) => {
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue({
    available_tools: [], scope: { kind: "install" },
    effective: { waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: [], egress_hosts: ["*.example.org"], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: network, access_gate: "token", require_approval: [] },
    overrides: { egress_hosts: ["*.example.org"] }, relaxed: [],
  });
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  expect(document.querySelector('[aria-label="Local sockets for this installation"]')).not.toBeNull();
  expect(document.querySelector('[aria-label="Allowed proxy hosts for this installation"]')).toBeNull();
  expect(document.body.textContent).not.toContain("*.example.org");
});

it.each([false, true])("saves the sockets and hosts a sandboxed command may reach (topic=%s)", async (topic) => {
  const reading: SecuritySettingsResponse = {
    available_tools: [], scope: topic ? { kind: "topic", topic_id: "topic-1" } : { kind: "install" },
    effective: { waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: ["/run/docker.sock"], egress_hosts: [], browser_hosts: [], environment_passthrough: ["EDITOR"], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: "proxy", access_gate: "token", require_approval: [] },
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

  const scope = topic ? "this topic" : "this installation";
  const mode = document.querySelector<HTMLSelectElement>(`[aria-label="Local sockets for ${scope}"]`)!;
  mode.value = "own"; mode.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  // A scope's own list starts from the one it was following.
  const sockets = document.querySelector<HTMLTextAreaElement>('[aria-label="Local sockets, one to a line"]')!;
  expect(sockets.value).toBe("/run/docker.sock");
  sockets.value = "/run/docker.sock\n\n  ~/db/  \n"; sockets.dispatchEvent(new Event("input", { bubbles: true }));
  const hosts = document.querySelector<HTMLSelectElement>(`[aria-label="Allowed proxy hosts for ${scope}"]`)!;
  hosts.value = "own"; hosts.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  const names = document.querySelector<HTMLTextAreaElement>('[aria-label="Allowed proxy hosts, one to a line"]')!;
  names.value = "*.example.org"; names.dispatchEvent(new Event("input", { bubbles: true }));
  await settle();
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  const sent = { list_baseline: { local_sockets: ["/run/docker.sock"], egress_hosts: [] }, local_sockets: ["/run/docker.sock", "~/db/"], egress_hosts: ["*.example.org"] };
  if (topic) expect(api.saveTopicSecuritySettings).toHaveBeenCalledWith("topic-1", sent);
  else expect(api.saveInstallSecuritySettings).toHaveBeenCalledWith(sent);
});

it("shows the confinement and questions new sessions with no limits use", async () => {
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue({
    available_tools: ["shell"], scope: { kind: "install" },
    effective: {
      waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [],
      permission_preset: "unrestricted", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true,
      sandbox_network: "open", access_gate: "token", require_approval: ["shell"],
    },
    overrides: { permission_preset: "unrestricted" }, relaxed: [],
  });
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  const readout = document.querySelector('[aria-label="Effective security checks"]')!;
  expect(readout.textContent).toContain("Sandbox for new sessions: Off");
  expect(readout.textContent).toContain("Tools new sessions ask about: none");
  expect(readout.textContent).toContain("Actions that always ask in new sessions: nothing");
  expect(readout.textContent).not.toContain("administrator");
});

it("shows and sets asking before changes with the preset it goes with", async () => {
  const reading = (asks: boolean): SecuritySettingsResponse => ({
    available_tools: [], scope: { kind: "topic", topic_id: "topic-1" },
    effective: { local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", waits_for_yes: [], ask_before_changes: asks, questions_skipped: false, sandbox_enabled: true, sandbox_network: "open", access_gate: "token", require_approval: ["shell"] },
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
  // The preset is as it was, so only the box is sent.
  expect(api.saveTopicSecuritySettings).toHaveBeenLastCalledWith("topic-1", { ask_before_changes: false });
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
    effective: { waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: "open", access_gate: "token", require_approval: [] },
    overrides: {}, relaxed: [],
  });
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  const network = document.querySelector<HTMLSelectElement>('[aria-label="Sandbox network for this installation"]')!;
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
    effective: { waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], sandbox_enabled: enabled, sandbox_network: "open", access_gate: "token", require_approval: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false },
    overrides: enabled ? {} : { sandbox_enabled: false },
    relaxed: [],
  });
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(reading(true));
  component = mount(SecuritySettingsPanel, { target: document.body, props: { topicId: null } });
  await settle();
  const select = () => document.querySelector<HTMLSelectElement>('[aria-label="Sandbox for this installation"]')!;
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
    effective: { waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], sandbox_enabled: true, sandbox_network: "open", access_gate: "token", require_approval: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false },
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
    effective: { waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], sandbox_enabled: enabled, sandbox_network: "open", access_gate: "token", require_approval: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false },
    overrides: enabled ? {} : { sandbox_enabled: false },
    relaxed: [],
  };
}

it("shows a save made elsewhere while keeping the draft being edited", async () => {
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(installReading(true));
  component = mount(SecuritySettingsPanel, { target: document.body, props: { topicId: null } });
  await settle();
  const network = document.querySelector<HTMLSelectElement>('[aria-label="Sandbox network for this installation"]')!;
  network.value = "none"; network.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  savedElsewhere(installReading(false));
  await settle();
  expect(document.body.textContent).toContain("Sandbox: Off");
  expect(document.querySelector<HTMLSelectElement>('[aria-label="Sandbox for this installation"]')!.value).toBe("off");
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
  expect(document.querySelector<HTMLSelectElement>('[aria-label="Sandbox for this installation"]')!.value).toBe("off");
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
    effective: { local_sockets: [], egress_hosts: [], browser_hosts: ["wiki.example.org"], environment_passthrough: [], permission_preset: "workspace", waits_for_yes: [], ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: "open", access_gate: "token", require_approval: [] },
    overrides: { browser_hosts: ["wiki.example.org"] }, relaxed: [],
  });
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  expect(document.querySelector('[aria-label="Effective security checks"]')!.textContent)
    .toContain("Allowed browser sites: wiki.example.org");
  const sites = document.querySelector<HTMLTextAreaElement>('[aria-label="Allowed browser sites, one to a line"]')!;
  sites.value = "wiki.example.org\n192.168.1.20\n"; sites.dispatchEvent(new Event("input", { bubbles: true }));
  await settle();
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  expect(api.saveInstallSecuritySettings).toHaveBeenLastCalledWith({
    browser_hosts: ["wiki.example.org", "192.168.1.20"],
    list_baseline: { browser_hosts: ["wiki.example.org"] },
  });
});

it.each([false, true])("offers the ways an agent can run with what the chosen one means (topic=%s)", async (topic) => {
  const reading: SecuritySettingsResponse = {
    available_tools: [], scope: topic ? { kind: "topic", topic_id: "topic-1" } : { kind: "install" },
    effective: { local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", waits_for_yes: [], ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: "open", access_gate: "token", require_approval: [] },
    overrides: {}, relaxed: [],
  };
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(reading);
  vi.mocked(api.fetchTopicSecuritySettings).mockResolvedValue(reading);
  component = mount(SecuritySettingsPanel, { target: document.body, props: { topicId: topic ? "topic-1" : null } });
  await settle();
  const scope = topic ? "this topic" : "this installation";
  const menu = document.querySelector<HTMLSelectElement>(`[aria-label="How agents run in new sessions in ${scope}"]`)!;
  const meaning = () => document.getElementById("security-preset-meaning")!.textContent;
  expect([...menu.options].map((option) => option.value))
    .toEqual(["inherit", "workspace", "takes_what_it_needs", "unrestricted_but_asks", "unrestricted"]);
  expect(meaning()).toContain(WAYS_OF_RUNNING.workspace.meaning);
  expect(meaning()).not.toContain("The sandbox is off,");

  menu.value = "takes_what_it_needs"; menu.dispatchEvent(new Event("change", { bubbles: true }));
  const sandbox = document.querySelector<HTMLSelectElement>(`[aria-label="Sandbox for ${scope}"]`)!;
  sandbox.value = "off"; sandbox.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  expect(meaning()).toContain(WAYS_OF_RUNNING.takes_what_it_needs.meaning);
  // The limit is not claimed for the sandbox about to be turned off.
  expect(meaning()).toContain("The sandbox is off,");
});

// A reading with every check in force, for the scope given.
function inForce(scope: SecuritySettingsResponse["scope"]): SecuritySettingsResponse {
  return {
    available_tools: [], scope,
    effective: { waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: "open", access_gate: "token", require_approval: [] },
    overrides: {}, relaxed: [],
  };
}

function topicWith(id: string, name: string, security: Partial<Pick<Topic, "security" | "security_error" | "isGeneral">>): Topic {
  return { id, name, slug: name.toLowerCase(), description: "", created_at: "2026-12-01T00:00:00Z", ...security };
}

it.each([
  ["local_sockets", "Local sockets", "Sandboxed commands may connect to /run/docker.sock."],
  ["command_environment", "Command environment", "Commands are passed EDITOR from the gateway's environment."],
] as const)("lists a relaxed %s check like the others, and does not say every check is in force", async (check, label, detail) => {
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue({
    ...inForce({ kind: "install" }),
    relaxed: [{ check, relaxed_by: { kind: "install" }, detail }],
  });
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  const relaxed = document.querySelector('[aria-label="Relaxed checks"]')!;
  expect(relaxed.textContent).toContain(`${label} — relaxed by this installation`);
  expect(relaxed.textContent).toContain(detail);
  expect(document.body.textContent).not.toContain("All default checks are on");
});

it("says beside the install's checks which topics relax one of their own, with the way to each", async () => {
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(inForce({ kind: "install" }));
  const ownSocket = { check: "local_sockets", relaxed_by: { kind: "topic", topic_id: "topic-1" }, detail: "Sandboxed commands may connect to /run/docker.sock." } as const;
  const ownSandbox = { check: "sandbox", relaxed_by: { kind: "topic", topic_id: "topic-1" }, detail: "The sandbox is off." } as const;
  vi.mocked(topicsApi.listTopics).mockResolvedValue([
    topicWith("general", "General", {
      isGeneral: true,
      security: { ...inForce({ kind: "topic", topic_id: "general" }), relaxed: [{ ...ownSocket, relaxed_by: { kind: "topic", topic_id: "general" } }] },
    }),
    topicWith("topic-1", "Research", { security: { ...inForce({ kind: "topic", topic_id: "topic-1" }), relaxed: [ownSandbox, ownSocket] } }),
    // A check the install relaxed is the install's to list, and a topic with none of its own is not named.
    topicWith("topic-2", "Garden", {
      security: { ...inForce({ kind: "topic", topic_id: "topic-2" }), relaxed: [{ check: "sandbox", relaxed_by: { kind: "install" }, detail: "The sandbox is off." }] },
    }),
    topicWith("topic-3", "Ledger", { security_error: "its settings file could not be parsed" }),
  ]);
  const onNavigate = vi.fn();
  component = mount(SecuritySettingsPanel, { target: document.body, props: { onNavigate } });
  await settle();

  const relaxed = document.querySelector('[aria-label="Relaxed checks"]')!;
  const lines = [...relaxed.querySelectorAll("p")].map((line) => line.textContent?.replace(/\s+/g, " ").trim());
  // The install's own sentence stays, about the install.
  expect(lines[0]).toBe("All default checks are on for this installation.");
  expect(lines.slice(1)).toEqual([
    "General relaxes Local sockets. Open General’s Security settings",
    "Research relaxes Sandbox and Local sockets. Open Research’s Security settings",
    "Could not load security overrides for Ledger: its settings file could not be parsed Open Ledger’s Security settings",
  ]);
  const link = [...relaxed.querySelectorAll("a")].find((anchor) => anchor.textContent?.includes("Research"))!;
  expect(link.getAttribute("href")).toBe("/settings/topic/research/security");
  link.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true }));
  expect(onNavigate).toHaveBeenCalledExactlyOnceWith("/settings/topic/research/security");
});

it("says so where the topics' own checks could not be read", async () => {
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(inForce({ kind: "install" }));
  vi.mocked(topicsApi.listTopics).mockRejectedValue(new Error("the gateway did not answer"));
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  expect(document.querySelector('[aria-label="Relaxed checks"]')!.textContent)
    .toContain("Could not check topic security overrides: the gateway did not answer");
});

it("names no other topic on a topic's own page", async () => {
  vi.mocked(api.fetchTopicSecuritySettings).mockResolvedValue(inForce({ kind: "topic", topic_id: "topic-1" }));
  component = mount(SecuritySettingsPanel, { target: document.body, props: { topicId: "topic-1" } });
  await settle();
  expect(topicsApi.listTopics).not.toHaveBeenCalled();
  expect(document.querySelector('[aria-label="Relaxed checks"]')!.textContent?.trim()).toBe("All default checks are on for this topic.");
});

it("keeps a timeout being typed through an install refresh and saves from its original rules", async () => {
  const reading: SecuritySettingsResponse = {
    available_tools: ["shell", "file_write"], scope: { kind: "install" },
    effective: { waits_for_yes: [], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false,
      questions_skipped: false, sandbox_enabled: true, sandbox_network: "open", access_gate: "warn", require_approval: ["shell"] },
    overrides: { require_approval: ["shell"] }, relaxed: [],
  };
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(reading);
  vi.mocked(api.saveInstallSecuritySettings).mockResolvedValue(reading);
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  const timeout = document.querySelector<HTMLInputElement>('[aria-label="Timeout for shell"]')!;
  timeout.focus();
  timeout.value = "27";
  timeout.dispatchEvent(new Event("input", { bubbles: true }));
  savedElsewhere({ ...reading, overrides: { require_approval: [{ tool: "shell", timeout: 48 }, "file_write"] } });
  await settle();
  expect(timeout.value).toBe("27");
  timeout.dispatchEvent(new Event("change", { bubbles: true }));
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  expect(api.saveInstallSecuritySettings).toHaveBeenCalledWith({
    list_baseline: { require_approval: ["shell"] },
    require_approval: [{ tool: "shell", timeout: 27, timeout_policy: null }],
  });
});

it("lets a removed approval bundle be added back alongside newly installed tools", async () => {
  const reading: SecuritySettingsResponse = {
    available_tools: ["old"],
    scope: { kind: "install" },
    effective: {
      waits_for_yes: [], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false,
      questions_skipped: false, sandbox_enabled: true, sandbox_network: "open", access_gate: "warn",
      require_approval: ["review"],
    },
    overrides: { require_approval: ["review"] }, relaxed: [],
  };
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(reading);
  vi.mocked(api.saveInstallSecuritySettings).mockResolvedValue(reading);
  component = mount(SecuritySettingsPanel, { target: document.body, props: {
    choices: { tool_grants: [{ value: "workflow_save" }], catalogues: [{ catalogue: "tool", choices: [{ value: "fresh" }, { value: "shared" }] }] },
    bundles: { review: ["fresh"], shared: ["fresh"] },
  } });
  await settle();
  document.querySelector<HTMLButtonElement>('[aria-label="Remove review approval"]')!.click();
  await settle();
  const select = document.querySelector<HTMLSelectElement>('[aria-label="Tool to require approval"]')!;
  expect(Array.from(select.options, option => option.value)).toEqual(["", "fresh", "shared", "workflow_save", "review"]);
  select.value = "review";
  select.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  select.parentElement!.querySelector("button")!.click();
  await settle();
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  expect(document.querySelector('[aria-label="Remove review approval"]')).not.toBeNull();
  expect(api.saveInstallSecuritySettings).toHaveBeenCalledWith({});
});

it.each(["remove", "reset"])("keeps the original list when another window changes it before save (%s)", async (edit) => {
  const original = ["site:house.test"];
  const reading: SecuritySettingsResponse = {
    available_tools: [], scope: { kind: "install" },
    effective: { waits_for_yes: original, local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: "open", access_gate: "token", require_approval: [] },
    overrides: { waits_for_yes: original }, relaxed: [],
  };
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(reading);
  vi.mocked(api.saveInstallSecuritySettings).mockResolvedValue(reading);
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  if (edit === "remove") {
    document.querySelector<HTMLButtonElement>('button[aria-label^="Stop asking:"]')!.click();
  } else {
    const select = document.querySelector<HTMLSelectElement>("#security-waits")!;
    select.value = "inherit";
    select.dispatchEvent(new Event("change", { bubbles: true }));
  }
  await settle();
  const newer = [...original, "site:bank.test"];
  savedElsewhere({ ...reading, overrides: { waits_for_yes: newer }, effective: { ...reading.effective, waits_for_yes: newer } });
  await settle();
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  expect(api.saveInstallSecuritySettings).toHaveBeenCalledWith({
    waits_for_yes: edit === "reset" ? null : [], list_baseline: { waits_for_yes: original },
  });
});

function hostsControl(): HTMLTextAreaElement {
  return document.querySelector<HTMLTextAreaElement>('[aria-label$=", one to a line"][placeholder="*.example.org"]')!;
}

function proxiedReading(hosts: string[]): SecuritySettingsResponse {
  return {
    available_tools: [], scope: { kind: "install" },
    effective: { waits_for_yes: [], local_sockets: [], egress_hosts: hosts, browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: "proxy", access_gate: "token", require_approval: [] },
    overrides: { egress_hosts: hosts, sandbox_network: "proxy" }, relaxed: [],
  };
}

it("says beside the button that a save was refused, and lists nothing typed as in force", async () => {
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(proxiedReading(["held.test"]));
  vi.mocked(api.saveInstallSecuritySettings).mockRejectedValue(new ApiError(400, "validation_error", "invalid settings: config.toml line 3 is unfinished"));
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  hostsControl().value = "held.test\ntyped.test";
  hostsControl().dispatchEvent(new Event("input", { bubbles: true }));
  await settle();
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  const refusal = document.querySelector('form [role="alert"]')!;
  expect(refusal.textContent).toContain("Not saved");
  expect(refusal.textContent).toContain("config.toml line 3 is unfinished");
  expect(document.body.textContent!.split("config.toml line 3 is unfinished")).toHaveLength(2);
  const inForce = document.querySelector('[aria-label="Effective security checks"]')!.textContent!;
  expect(inForce).toContain("held.test");
  expect(inForce).not.toContain("typed.test");
  expect(hostsControl().value).toContain("typed.test");
});

it("shows what is running after a save that got no answer, and keeps what was typed", async () => {
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValueOnce(proxiedReading(["held.test"]))
    .mockResolvedValue(proxiedReading(["held.test", "typed.test"]));
  vi.mocked(api.saveInstallSecuritySettings).mockRejectedValue(new TypeError("Failed to fetch"));
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  hostsControl().value = "held.test\ntyped.test";
  hostsControl().dispatchEvent(new Event("input", { bubbles: true }));
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  expect(document.querySelector('form [role="alert"]')!.textContent).toContain("Could not confirm whether this saved");
  expect(document.querySelector('[aria-label="Effective security checks"]')!.textContent).toContain("typed.test");
  expect(hostsControl().value).toContain("typed.test");
});

it("says a save was made though the rest of Settings could not be read after it", async () => {
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(proxiedReading(["held.test"]));
  vi.mocked(api.saveInstallSecuritySettings).mockResolvedValue(proxiedReading(["held.test", "typed.test"]));
  const onSaved = vi.fn().mockRejectedValue(new ApiError(400, "validation_error", "config.toml line 3 is unfinished"));
  component = mount(SecuritySettingsPanel, { target: document.body, props: { onSaved } });
  await settle();
  hostsControl().value = "held.test\ntyped.test";
  hostsControl().dispatchEvent(new Event("input", { bubbles: true }));
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  expect(onSaved).toHaveBeenCalledOnce();
  expect(document.querySelector('form [role="alert"]')).toBeNull();
  expect(document.body.textContent).toContain("Saved.");
  expect(document.body.textContent).toContain("Could not refresh other Settings pages");
  expect(document.querySelector<HTMLFieldSetElement>("form fieldset")!.disabled).toBe(false);
});

it("tells what is running from what a hand edit put in the file", async () => {
  const reading = proxiedReading(["running.test"]);
  reading.overrides.egress_hosts = ["written.test"];
  reading.after_restart = { ...reading.effective, egress_hosts: ["written.test"], sandbox_enabled: false, tools_asked_about: [] };
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(reading);
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  const inForce = document.querySelector('[aria-label="Effective security checks"]')!.textContent!;
  expect(inForce).toContain("running.test");
  expect(inForce).not.toContain("written.test");
  const later = [...document.querySelectorAll('[aria-label="Checks after a restart"] li')].map((line) => line.textContent);
  expect(later).toHaveLength(2);
  expect(later.join(" ")).toMatch(/Off \(now On\).*written\.test \(now running\.test\)/);
  expect(document.querySelector("form")!.textContent).toContain("These controls show what is in config.toml");
  expect(hostsControl().value).toBe("written.test");
});

const restartLines = () => [...document.querySelectorAll('[aria-label="Checks after a restart"] li')].map((line) => line.textContent);

it("names the tools a rule covers now and after a restart, where only the bundle changed", async () => {
  const reading = installReading(true);
  reading.effective.require_approval = ["editing"];
  reading.tools_asked_about = ["file_edit"];
  reading.after_restart = { ...reading.effective, tools_asked_about: ["file_edit", { tool: "file_write", timeout: 30, timeout_policy: null }] };
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(reading);
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  const inForce = document.querySelector('[aria-label="Effective security checks"]')!.textContent!;
  expect(inForce).toContain("file_edit");
  expect(inForce).not.toContain("editing");
  expect(restartLines()).toHaveLength(1);
  expect(restartLines()[0]).toMatch(/file_edit; file_write, after 30 seconds.*\(now file_edit\)/);
});

it("says a restart leaves new sessions without the sandbox where the preset runs without one", async () => {
  const reading = installReading(true);
  reading.tools_asked_about = ["shell"];
  reading.after_restart = { ...reading.effective, permission_preset: "unrestricted", tools_asked_about: ["shell"] };
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(reading);
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  expect(restartLines().find((line) => line!.startsWith("Sandbox:"))).toMatch(/Off for new sessions \(now On\)/);
  expect(restartLines().find((line) => line!.includes("ask about"))).toMatch(/none in new sessions/);
});

it.each(["workspace", "takes_what_it_needs", "unrestricted_but_asks"] as const)("names the tools new sessions ask about under %s", async (preset) => {
  const reading = installReading(true);
  reading.effective.permission_preset = preset;
  reading.effective.require_approval = ["editing"];
  reading.tools_asked_about = ["file_edit"];
  reading.after_restart = { ...reading.effective, tools_asked_about: ["file_edit", "file_write"] };
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValue(reading);
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  expect(document.querySelector('[aria-label="Effective security checks"]')!.textContent).toContain("file_edit");
  expect(restartLines()).toHaveLength(1);
  expect(restartLines()[0]).toContain("file_write");
  expect(restartLines()[0]).not.toContain("none in new sessions");
});

it("does not call a save refused, or lost, when Swage says it is in force", async () => {
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValueOnce(proxiedReading(["held.test"]))
    .mockResolvedValue(proxiedReading(["held.test", "typed.test"]));
  vi.mocked(api.saveInstallSecuritySettings).mockRejectedValue(new ApiError(500, "internal_error", "The settings are saved and in force."));
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  hostsControl().value = "held.test\ntyped.test";
  hostsControl().dispatchEvent(new Event("input", { bubbles: true }));
  document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await settle();
  const alert = document.querySelector('form [role="alert"]')!.textContent!;
  expect(alert).toContain("saved and in force");
  expect(alert).not.toMatch(/not (have been )?saved/i);
  expect(document.querySelector('[aria-label="Effective security checks"]')!.textContent).toContain("typed.test");
});

it("keeps Actions that always ask and Questions accurate across presets and restart directions under Ask before changes", async () => {
  // 1a. workspace, ask_before_changes=false, removing bypass (true -> false)
  const skippedOnly = installReading(true);
  skippedOnly.effective.questions_skipped = true;
  skippedOnly.effective.ask_before_changes = false;
  skippedOnly.effective.require_approval = ["file_read"];
  skippedOnly.tools_asked_about = [];
  skippedOnly.after_restart = {
    ...skippedOnly.effective,
    questions_skipped: false,
    tools_asked_about: ["file_read"],
  };
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValueOnce(skippedOnly);
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  const skippedText = document.querySelector('[aria-label="Effective security checks"]')!.textContent!;
  expect(skippedText).toContain("Actions that always ask in new sessions: nothing");
  expect(skippedText).toContain(
    "Questions: skipped (dangerously_skip_permissions; includes model, voice, and provider confirmations)"
  );
  expect(restartLines().find((line) => line!.startsWith("Tools sessions ask about:"))).toContain(
    "file_read (now none)"
  );
  expect(restartLines().find((line) => line!.startsWith("Questions:"))).toContain(
    "asked (including model, voice, and provider confirmations) (now skipped (dangerously_skip_permissions; includes model, voice, and provider confirmations))"
  );
  expect(document.body.textContent).toContain("asks first in sessions that review that list");
  expect(document.querySelector("#security-preset-meaning")!.textContent).toContain(
    "Questions are skipped in this scope"
  );
  expect(document.querySelector("#security-preset-meaning")!.textContent).not.toContain(
    "Asks before using files outside the folders you gave it."
  );
  // Expand the installation's Actions that always ask list and verify the fixed row
  // only states it cannot be removed (no contradictory "Except under No limits").
  const waitsSelect = document.querySelector<HTMLSelectElement>('select[aria-label^="Actions that always ask"]')!;
  waitsSelect.value = "own";
  waitsSelect.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  const waitsGroup = document.querySelector('[role="group"][aria-label="Actions that always ask"]')!.textContent!;
  expect(waitsGroup).toContain("Always on this list");
  expect(waitsGroup).not.toContain("Except under No limits");
  unmount(component);

  // 1b. workspace, ask_before_changes=false, adding bypass (false -> true)
  const addingBypassNoAsk = installReading(true);
  addingBypassNoAsk.effective.questions_skipped = false;
  addingBypassNoAsk.effective.ask_before_changes = false;
  addingBypassNoAsk.effective.require_approval = ["file_read"];
  addingBypassNoAsk.tools_asked_about = ["file_read"];
  addingBypassNoAsk.after_restart = {
    ...addingBypassNoAsk.effective,
    questions_skipped: true,
    tools_asked_about: [],
  };
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValueOnce(addingBypassNoAsk);
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  expect(restartLines().find((line) => line!.startsWith("Tools sessions ask about:"))).toContain(
    "none (now file_read)"
  );
  expect(restartLines().find((line) => line!.startsWith("Questions:"))).toContain(
    "skipped (dangerously_skip_permissions; includes model, voice, and provider confirmations) (now asked (including model, voice, and provider confirmations))"
  );
  unmount(component);

  // 2. workspace, ask_before_changes=true, adding bypass (false -> true)
  const addingBypass = installReading(true);
  addingBypass.effective.questions_skipped = false;
  addingBypass.effective.ask_before_changes = true;
  addingBypass.effective.require_approval = ["file_read"];
  addingBypass.tools_asked_about = ["file_read"];
  addingBypass.after_restart = {
    ...addingBypass.effective,
    questions_skipped: true,
    tools_asked_about: ["file_read"],
  };
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValueOnce(addingBypass);
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  expect(restartLines().find((line) => line!.startsWith("Tools sessions ask about:"))).toBeUndefined();
  expect(restartLines().find((line) => line!.startsWith("Questions:"))).toContain(
    "skipped where Ask me before it changes anything is off (new sessions still ask) (now asked (including model, voice, and provider confirmations))"
  );
  unmount(component);

  // 3. workspace, ask_before_changes=true, removing bypass (true -> false)
  const asking = installReading(true);
  asking.effective.questions_skipped = true;
  asking.effective.ask_before_changes = true;
  asking.effective.require_approval = ["file_read"];
  asking.tools_asked_about = ["file_read"];
  asking.after_restart = {
    ...asking.effective,
    questions_skipped: false,
    tools_asked_about: ["file_read"],
  };
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValueOnce(asking);
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  const text = document.querySelector('[aria-label="Effective security checks"]')!.textContent!;
  expect(text).not.toContain("Actions that always ask in new sessions: nothing");
  expect(text).toContain("administrator");
  expect(text).toContain(
    "Questions: skipped where Ask me before it changes anything is off (new sessions still ask)"
  );
  expect(restartLines().find((line) => line!.startsWith("Tools sessions ask about:"))).toBeUndefined();
  expect(restartLines().find((line) => line!.startsWith("Questions:"))).toContain(
    "asked (including model, voice, and provider confirmations) (now skipped where Ask me before it changes anything is off (new sessions still ask))"
  );
  unmount(component);

  // 4. unrestricted (No limits), ask_before_changes=true, bypass on: never promises tool/folder/site reviews
  const unrestrictedAsking = installReading(true);
  unrestrictedAsking.effective.permission_preset = "unrestricted";
  unrestrictedAsking.effective.questions_skipped = true;
  unrestrictedAsking.effective.ask_before_changes = true;
  unrestrictedAsking.effective.require_approval = ["file_read"];
  unrestrictedAsking.tools_asked_about = ["file_read"];
  unrestrictedAsking.after_restart = {
    ...unrestrictedAsking.effective,
    questions_skipped: false,
    tools_asked_about: ["file_read"],
  };
  vi.mocked(api.fetchInstallSecuritySettings).mockResolvedValueOnce(unrestrictedAsking);
  component = mount(SecuritySettingsPanel, { target: document.body });
  await settle();
  const unrestrictedText = document.querySelector('[aria-label="Effective security checks"]')!.textContent!;
  expect(unrestrictedText).toContain("Actions that always ask in new sessions: nothing");
  expect(unrestrictedText).not.toContain("tool, folder, and site prompts stay on");
  expect(unrestrictedText).toContain(
    "No limits bypasses tool, folder, and site reviews"
  );
  expect(restartLines().find((line) => line!.startsWith("Tools sessions ask about:"))).toBeUndefined();
});
