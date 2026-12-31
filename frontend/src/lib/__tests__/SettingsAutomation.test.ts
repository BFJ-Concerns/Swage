// @vitest-environment jsdom
import { savedInstallSecurity, securityRequestOrder } from "../stores/install-security";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { createClassComponent } from "svelte/legacy";
import { fromStore, writable } from "svelte/store";
import { parseRoute } from "../router";
import { emptySettings } from "./fixtures/settings";
import SettingsPage from "../components/SettingsPage.svelte";
import type { SecuritySettingsResponse } from "../protocol/SecuritySettingsResponse";
import type { SettingsResponse } from "../types";
import * as settingsApi from "../api/settings";
import {
  addBundle,
  buttonLabelled,
  buttonNamed,
  choose,
  closeInstallation,
  configuredProvider,
  descriptionOf,
  field,
  fieldError,
  finder,
  flushUi,
  keyIn,
  openInstallation,
  openProvider,
  pick,
  saveState,
  type,
  waitForSaveCall,
  type MountedComponent,
} from "./fixtures/settings-page";

vi.mock("../api/settings", async () => (await import("./fixtures/settings-page-mocks")).settingsApi());
vi.mock("../api/agent-definitions", async () => (await import("./fixtures/settings-page-mocks")).agentDefinitionsApi());
vi.mock("../api/skills", async () => (await import("./fixtures/settings-page-mocks")).skillsApi());
vi.mock("../api/workflows", async () => (await import("./fixtures/settings-page-mocks")).workflowsApi());
vi.mock("../api/plugins", async () => (await import("./fixtures/settings-page-mocks")).pluginsApi());

describe("SettingsPage: automation", () => {
  let component: MountedComponent | undefined;

  beforeEach(openInstallation);

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    closeInstallation();
  });

  const compaction = () => document.querySelector<HTMLSelectElement>('select[aria-label="Conversation compaction"]')!;

  it("previews compaction for each model without changing the default", async () => {
    const settings = configuredProvider();
    settings.models.listed = {
      provider_id: "proxy", model_id: "listed", aliases: [],
      listed: { context_window: 10_000, output_limit: 500 },
    };
    settings.models.own = {
      ...settings.models.listed, model_id: "own", context_window: 20_000,
      generation_preset: "short", capabilities: { output_limit: 1_000 },
    };
    settings.generation_presets.short = { max_tokens: 100 };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    const preview = document.querySelector<HTMLSelectElement>('select[aria-label="Preview compaction for model"]')!;
    expect(preview.value).toBe(settings.default_model);
    const rule = () => descriptionOf(compaction());
    expect(rule()).toContain("32,768 tokens");
    expect(rule()).toContain("20,972 tokens");
    flushSync(() => choose(preview, "listed"));
    expect(rule()).toContain("10,000 tokens");
    expect(rule()).toContain("7,600 tokens");
    flushSync(() => choose(preview, "own"));
    expect(rule()).toContain("20,000 tokens");
    expect(rule()).toContain("15,920 tokens");
    expect(rule()).toContain("short");
    document.querySelector<HTMLInputElement>('input[aria-label="Diagnose repeated failures"]')!.click();
    await waitForSaveCall();
    const body = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0];
    expect(body.default_model).toBe(settings.default_model);
    expect(body.context?.compaction_threshold).toBeUndefined();
  });

  it("keeps a message override until a valid token count replaces it, then restores automatic compaction", async () => {
    const settings = configuredProvider();
    settings.context.compaction_threshold = { messages: 12 };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    expect(descriptionOf(compaction())).toContain("12 messages");
    expect(descriptionOf(compaction())).toContain("26,215 tokens");
    flushSync(() => choose(compaction(), "tokens"));
    const tokens = field("Compaction threshold in tokens");
    expect(tokens.value).toBe("");
    flushSync(() => type(tokens, "0"));
    expect(fieldError(tokens)).toBeTruthy();
    document.querySelector<HTMLInputElement>('input[aria-label="Diagnose repeated failures"]')!.click();
    await waitForSaveCall();
    const saves = vi.mocked(settingsApi.saveSettings);
    expect(saves.mock.calls.at(-1)![0].context?.compaction_threshold).toEqual({ messages: 12 });
    saves.mockClear();
    flushSync(() => type(tokens, "50000"));
    expect(fieldError(tokens)).toBeNull();
    expect(descriptionOf(compaction())).toContain("50,000 tokens");
    expect(descriptionOf(compaction())).toContain("26,215 tokens");
    await waitForSaveCall();
    expect(saves.mock.calls.at(-1)![0].context?.compaction_threshold).toEqual({ tokens: 50_000 });
    saves.mockClear();
    flushSync(() => choose(compaction(), "automatic"));
    await waitForSaveCall();
    expect(saves.mock.calls.at(-1)![0].context?.compaction_threshold).toBeNull();
    expect(descriptionOf(compaction())).toContain("20,972 tokens");
  });

  it("caps the reply reserve on a small model and saves an explicit message threshold", async () => {
    const settings = configuredProvider();
    settings.models[settings.default_model].listed = { context_window: 10_000, output_limit: 32_000 };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    expect(descriptionOf(compaction())).toContain("6,400 tokens");
    flushSync(() => choose(compaction(), "messages"));
    const messages = field("Compaction threshold in messages");
    flushSync(() => type(messages, "4294967296"));
    expect(fieldError(messages)).toBeTruthy();
    flushSync(() => type(messages, "6"));
    expect(descriptionOf(compaction())).toContain("6 messages");
    expect(descriptionOf(compaction())).toContain("8,000 tokens");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].context?.compaction_threshold)
      .toEqual({ messages: 6 });
  });

  it("lets the person switch off diagnosis without changing the failure limit", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider());
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    const diagnosis = document.querySelector<HTMLInputElement>('input[aria-label="Diagnose repeated failures"]')!;
    expect(diagnosis.checked).toBe(true);
    diagnosis.click();
    await waitForSaveCall();
    const body = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0];
    expect(body.context?.diagnose_failures).toBe(false);
    expect(body.tools).toBeUndefined();
  });

  it("saves a cleared approval timeout as no timer", async () => {
    const settings = configuredProvider();
    settings.hitl = { timeout: 1, timeout_policy: "reject" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    vi.useFakeTimers();
    flushSync(() => {
      const input = document.querySelector<HTMLInputElement>('input[aria-label="Approval timeout"]')!;
      type(input, "");
    });
    await vi.advanceTimersByTimeAsync(700);
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(1);
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].hitl?.timeout).toBeNull();
  });

  it("says which kinds of question keep their own timer when the timer for every kind is cleared", async () => {
    const settings = configuredProvider();
    settings.hitl = { timeout: 30, timeout_policy: "reject", location: { timeout: 60 } };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    expect(document.querySelector(".kind-timers")).toBeNull();
    flushSync(() => {
      const input = document.querySelector<HTMLInputElement>('input[aria-label="Approval timeout"]')!;
      type(input, "");
    });
    const note = document.querySelector(".kind-timers")?.textContent ?? "";
    expect(note).toContain("a location outside the granted ones");
    expect(note).not.toContain("a tool's call");
  });

  it("omits security fields from an Automation autosave holding an old snapshot", async () => {
    const old = emptySettings();
    old.sandbox.enabled = false;
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(old);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    const newer = { available_tools: [], scope: { kind: "install" as const },
      effective: { waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], sandbox_enabled: true, sandbox_network: "open" as const, access_gate: "token" as const, require_approval: ["shell"], permission_preset: "workspace" as const, ask_before_changes: false, questions_skipped: false },
      overrides: { sandbox_enabled: true, require_approval: ["shell"] }, relaxed: [] };
    vi.mocked(settingsApi.saveInstallSecuritySettings).mockResolvedValue(newer);
    await settingsApi.saveInstallSecuritySettings(newer.overrides);
    addBundle("inspect");
    pick("Add to Tools in inspect", "file_read");
    await waitForSaveCall();
    const body = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0];
    expect(body).not.toHaveProperty("sandbox");
    expect(body).not.toHaveProperty("restart_required");
    expect(body).not.toHaveProperty("can_restart");
    expect(body.tools).not.toHaveProperty("require_approval");
    expect(body.tools?.bundles).toEqual({ inspect: ["file_read"] });
  });

  it("leaves an unsaved edit elsewhere on the page as it was when Security saves", async () => {
    const reading: SecuritySettingsResponse = {
      available_tools: ["shell"], scope: { kind: "install" as const },
      effective: { waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: "open" as const, access_gate: "token" as const, require_approval: [] },
      overrides: {}, relaxed: [],
    };
    vi.mocked(settingsApi.fetchInstallSecuritySettings).mockResolvedValue(reading);
    vi.mocked(settingsApi.saveInstallSecuritySettings).mockResolvedValue({
      ...reading, effective: { ...reading.effective, sandbox_enabled: false }, overrides: { sandbox_enabled: false },
    });
    const page = createClassComponent({ component: SettingsPage, target: document.body, props: { tab: "tools" as "tools" | "security" } });
    await flushUi();
    try {
      const depth = document.querySelector<HTMLInputElement>('[aria-label="Maximum delegation depth"]')!;
      type(depth, "0");
      await flushUi();
      page.$set({ tab: "security" }); await flushUi();
      const unsandboxed = emptySettings();
      unsandboxed.sandbox.enabled = false;
      vi.mocked(settingsApi.fetchSettings).mockResolvedValue(unsandboxed);
      const sandbox = document.querySelector<HTMLSelectElement>('[aria-label="Sandbox for this installation"]')!;
      sandbox.value = "off"; sandbox.dispatchEvent(new Event("change", { bubbles: true }));
      buttonNamed("Save security settings").click(); await flushUi();
      page.$set({ tab: "tools" }); await flushUi();
      expect(document.querySelector<HTMLInputElement>('[aria-label="Maximum delegation depth"]')!.value).toBe("0");
    } finally { page.$destroy(); }
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
  });

  it("keeps the browser's sites Security saved when another page's edit saves after it", async () => {
    const reading: SecuritySettingsResponse = {
      available_tools: [], scope: { kind: "install" as const },
      effective: { local_sockets: [], egress_hosts: [], browser_hosts: ["wiki.example.org"], environment_passthrough: [], permission_preset: "workspace", waits_for_yes: [], ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: "open" as const, access_gate: "token" as const, require_approval: [] },
      overrides: { browser_hosts: ["wiki.example.org"] }, relaxed: [],
    };
    vi.mocked(settingsApi.fetchInstallSecuritySettings).mockResolvedValue(reading);
    vi.mocked(settingsApi.saveInstallSecuritySettings).mockResolvedValue(reading);
    const page = createClassComponent({ component: SettingsPage, target: document.body, props: { tab: "security" as "tools" | "security" } });
    await flushUi();
    try {
      const saved = emptySettings();
      saved.tools.browser.allow_hosts = ["wiki.example.org"];
      vi.mocked(settingsApi.fetchSettings).mockResolvedValue(saved);
      buttonNamed("Save security settings").click(); await flushUi();
      page.$set({ tab: "tools" }); await flushUi();
      addBundle("inspect");
      pick("Add to Tools in inspect", "file_read");
      await waitForSaveCall();
    } finally { page.$destroy(); }
    const body = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0];
    expect(body.tools?.browser.allow_hosts).toEqual(["wiki.example.org"]);
  });

  it("opens Security from the Automation link without leaving the app", async () => {
    const onNavigate = vi.fn();
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", onNavigate } });
    await flushUi();
    const link = Array.from(document.querySelectorAll("a")).find((a) => a.textContent === "Security")!;
    const click = new MouseEvent("click", { bubbles: true, cancelable: true, button: 0 });
    link.dispatchEvent(click);
    expect(click.defaultPrevented).toBe(true);
    expect(onNavigate).toHaveBeenCalledWith("/settings/security");
  });

  it("edits install security through its own reading and saves picker timeouts and removals", async () => {
    expect(parseRoute("/settings/security").settingsTab).toBe("security");
    const reading: SecuritySettingsResponse = {
      available_tools: ["shell", "file_write"], scope: { kind: "install" as const },
      effective: { waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: "open" as const, access_gate: "token" as const, require_approval: [] },
      overrides: {}, relaxed: [],
    };
    vi.mocked(settingsApi.fetchInstallSecuritySettings).mockResolvedValue(reading);
    vi.mocked(settingsApi.saveInstallSecuritySettings).mockImplementation(async (overrides) => {
      Object.assign(reading.overrides, JSON.parse(JSON.stringify(overrides)));
      // An override left unset (absent or null) leaves the effective value.
      const set = Object.fromEntries(Object.entries(reading.overrides).filter(([, value]) => value != null));
      reading.effective = { ...reading.effective, ...set };
      const value = JSON.parse(JSON.stringify(reading));
      savedInstallSecurity.set({ asked: securityRequestOrder(), value });
      return value;
    });
    component = mount(SettingsPage, { target: document.body, props: { tab: "security" } });
    await flushUi();
    expect(document.querySelector('[aria-label="Sandbox for this installation"]')).not.toBeNull();
    expect(document.body.textContent).not.toContain("require a gateway restart");
    const choose = (label: string, value: string) => {
      const select = document.querySelector<HTMLSelectElement>(`[aria-label="${label}"]`)!;
      select.value = value; select.dispatchEvent(new Event("change", { bubbles: true }));
    };
    choose("Sandbox for this installation", "off");
    choose("Access gate for this installation", "warn");
    choose("Approval prompts for this installation", "own");
    await flushUi();
    choose("Tool to require approval", "shell");
    await flushUi(); buttonNamed("Add tool").click(); await flushUi();
    const timeout = document.querySelector<HTMLInputElement>('[aria-label="Timeout for shell"]')!;
    timeout.value = "42"; timeout.dispatchEvent(new Event("change", { bubbles: true }));
    await flushUi(); buttonNamed("Save security settings").click(); await flushUi();
    expect(settingsApi.saveInstallSecuritySettings).toHaveBeenLastCalledWith({
      sandbox_enabled: false, access_gate: "warn",
      list_baseline: { require_approval: [] },
      require_approval: [{ tool: "shell", timeout: 42, timeout_policy: null }],
    });
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    choose("Approval prompts for this installation", "own"); await flushUi();
    choose("Tool to require approval", "file_write"); await flushUi();
    buttonNamed("Add tool").click(); await flushUi();
    document.querySelector<HTMLButtonElement>('[aria-label="Remove file_write approval"]')!.click();
    await flushUi(); buttonNamed("Save security settings").click(); await flushUi();
    expect(settingsApi.saveInstallSecuritySettings).toHaveBeenLastCalledWith({});
    unmount(component);
    component = mount(SettingsPage, { target: document.body, props: { tab: "security" } });
    await flushUi();
    expect(document.querySelector<HTMLInputElement>('[aria-label="Timeout for shell"]')?.value).toBe("42");
    expect(document.querySelector('[aria-label="Remove file_write approval"]')).toBeNull();
  });

  it("refuses an approval timeout too large to save instead of saving without it", async () => {
    const reading: SecuritySettingsResponse = {
      available_tools: ["shell"], scope: { kind: "install" as const },
      effective: { waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false, sandbox_enabled: true, sandbox_network: "open" as const, access_gate: "token" as const, require_approval: [] },
      overrides: {}, relaxed: [],
    };
    vi.mocked(settingsApi.fetchInstallSecuritySettings).mockResolvedValue(reading);
    vi.mocked(settingsApi.saveInstallSecuritySettings).mockResolvedValue(reading);
    component = mount(SettingsPage, { target: document.body, props: { tab: "security" } });
    await flushUi();
    const approvals = document.querySelector<HTMLSelectElement>('[aria-label="Approval prompts for this installation"]')!;
    approvals.value = "own"; approvals.dispatchEvent(new Event("change", { bubbles: true }));
    await flushUi();
    const tool = document.querySelector<HTMLSelectElement>('[aria-label="Tool to require approval"]')!;
    tool.value = "shell"; tool.dispatchEvent(new Event("change", { bubbles: true }));
    await flushUi(); buttonNamed("Add tool").click(); await flushUi();
    const timeout = document.querySelector<HTMLInputElement>('[aria-label="Timeout for shell"]')!;
    timeout.value = "9007199254740992"; timeout.dispatchEvent(new Event("change", { bubbles: true }));
    await flushUi();
    expect(timeout.validity.rangeOverflow).toBe(true);
    buttonNamed("Save security settings").click(); await flushUi();
    expect(settingsApi.saveInstallSecuritySettings).not.toHaveBeenCalled();
  });

  it("keeps other clients' list additions and removals before autosave", async () => {
    const initial = emptySettings();
    initial.tools.allow = [];
    initial.tools.bundles = { reading: ["shell"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    vi.mocked(settingsApi.fetchSettingsChoices).mockResolvedValue({ catalogues: [{ catalogue: "tool", choices: [
      { value: "shell", description: "Run a command.", group: "Built in" },
      { value: "file_read", description: "Read a file.", group: "Built in" },
    ] }] });
    const revision = writable(0);
    const current = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", get settingsRevision() { return current.current; } } });
    await flushUi();
    pick("Add to Tool allow rules", "shell");
    pick("Add to Tool deny rules", "browser_*");
    pick("Add to Tools in reading", "file_read");
    pick("Add to Accepted image reference schemes", "http");
    const servers = document.querySelector<HTMLTextAreaElement>('textarea[aria-label="Old servers"]')!;
    servers.value = "local.test";
    servers.dispatchEvent(new Event("input", { bubbles: true }));
    const live = emptySettings();
    live.tools.allow = ["file_read"];
    live.tools.deny = ["file_edit"];
    live.tools.bundles = { reading: ["shell", "url_fetch"] };
    live.attachments.accepted_schemes = ["https"];
    live.connections.old_servers = ["remote.test"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
    revision.set(1);
    await flushUi();
    await waitForSaveCall();
    const [sent] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(sent.tools?.allow).toEqual(["file_read", "shell"]);
    expect(sent.tools?.deny).toEqual(["file_edit", "browser_*"]);
    expect(sent.tools?.bundles).toEqual({ reading: ["shell", "url_fetch", "file_read"] });
    expect(sent.attachments?.accepted_schemes).toEqual(["https", "http"]);
    expect(sent.connections?.old_servers).toEqual(["remote.test", "local.test"]);
  });

  it("sends a refused Automation value as saved so a save from another tab goes through", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider());
    const tab = writable<"tools" | "providers">("tools");
    const currentTab = fromStore(tab);
    component = mount(SettingsPage, { target: document.body, props: { get tab() { return currentTab.current; } } });
    await flushUi();
    const idle = document.querySelector<HTMLInputElement>('[aria-label="Curate memory after idle minutes"]')!;
    type(idle, "");
    const depth = document.querySelector<HTMLInputElement>('[aria-label="Maximum delegation depth"]')!;
    type(depth, "0");
    await new Promise((resolve) => setTimeout(resolve, 850));
    await flushUi();
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    expect(fieldError(idle)?.textContent).toContain("Memory curation idle minutes");
    expect(fieldError(depth)?.textContent).toContain("Delegation depth");
    expect(document.querySelector(".notice.error")).toBeNull();

    tab.set("providers");
    await flushUi();
    await openProvider();
    const input = document.querySelector<HTMLInputElement>('.provider-section input[type="text"]')!;
    input.value = "https://Changed.Example/v1";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForSaveCall();
    await flushUi();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls[0][0];
    expect(sent.providers.proxy.base_url).toBe("https://Changed.Example/v1");
    expect(sent).not.toHaveProperty("memory");
    expect(sent).not.toHaveProperty("sessions");
    expect(document.querySelector(".notice.error")).toBeNull();
  });

  it("withholds a tool found in the list and every tool a typed pattern matches, and says what each entry is", async () => {
    vi.mocked(settingsApi.fetchSettingsChoices).mockResolvedValue({ catalogues: [{ catalogue: "tool", choices: [
      { value: "shell", description: "Run a command.", group: "Built in" },
      { value: "browser_act", description: "Act on a page.", group: "Built in" },
    ] }] });
    const settings = emptySettings();
    settings.tools.deny = ["gone_tool"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    const rules = () => document.querySelector('[role="group"][aria-label="Tool deny rules"]')!;
    // An entry saved earlier that the installation no longer has says so, and can be taken off.
    expect(rules().textContent).toContain("Not among what is offered here now.");
    pick("Add to Tool deny rules", "run a command");
    pick("Add to Tool deny rules", "browser_*");
    buttonLabelled("Remove gone_tool from Tool deny rules").click();
    await waitForSaveCall();
    await flushUi();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].tools?.deny).toEqual(["shell", "browser_*"]);
    expect(rules().textContent).toContain("Run a command.");
    expect(rules().textContent).toContain("A pattern: every tool whose name it matches is withheld.");
    expect(rules().textContent).not.toContain("Not among what is offered here now.");
  });

  it("sends an edit typed during a slow save once that save lands", async () => {
    let release!: () => void;
    const save = vi.mocked(settingsApi.saveSettings).getMockImplementation()!;
    vi.mocked(settingsApi.saveSettings).mockImplementationOnce(async (payload) => {
      await new Promise<void>((resolve) => { release = resolve; });
      return save(payload);
    });
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    const delay = document.querySelector<HTMLInputElement>('[aria-label="Archive sessions after days"]')!;
    type(delay, "8");
    await waitForSaveCall();
    type(delay, "9");
    await new Promise((resolve) => setTimeout(resolve, 850));
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(1);
    release();
    await new Promise((resolve) => setTimeout(resolve, 100));
    await flushUi();
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(2);
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[1][0].sessions?.archive_after_days).toBe(9);
    expect(saveState()).toBe("All changes saved");
  });

  it.each([true, false])("saves a newer draft after an earlier request fails (active: %s)", async (staysActive) => {
    const firstSave = Promise.withResolvers<SettingsResponse>();
    vi.mocked(settingsApi.saveSettings).mockReturnValueOnce(firstSave.promise);
    const active = writable(true);
    const route = fromStore(active);
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "tools", get active() { return route.current; } },
    });
    await flushUi();
    vi.useFakeTimers();

    const delay = document.querySelector<HTMLInputElement>('[aria-label="Archive sessions after days"]')!;
    flushSync(() => type(delay, "8"));
    await vi.advanceTimersByTimeAsync(650);
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(1);
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].sessions?.archive_after_days).toBe(8);

    flushSync(() => type(delay, "9"));
    flushSync(() => active.set(staysActive));
    firstSave.reject(new Error("The earlier save was refused"));
    await vi.advanceTimersByTimeAsync(700);

    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(2);
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[1][0].sessions?.archive_after_days).toBe(9);
    expect(document.querySelector(".notice.error")).toBeNull();
  });

  it("clears a refused save when the user has restored the saved value and closed Settings", async () => {
    const firstSave = Promise.withResolvers<SettingsResponse>();
    vi.mocked(settingsApi.saveSettings).mockReturnValueOnce(firstSave.promise);
    const active = writable(true);
    const route = fromStore(active);
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "tools", get active() { return route.current; } },
    });
    await flushUi();
    vi.useFakeTimers();

    const delay = document.querySelector<HTMLInputElement>('[aria-label="Archive sessions after days"]')!;
    expect(delay.value).toBe("7");
    flushSync(() => type(delay, "8"));
    await vi.advanceTimersByTimeAsync(650);
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(1);
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].sessions?.archive_after_days).toBe(8);

    flushSync(() => type(delay, "7"));
    flushSync(() => active.set(false));
    firstSave.reject(new Error("The save was refused"));
    await vi.advanceTimersByTimeAsync(700);

    expect(document.querySelector(".notice.error")).toBeNull();
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(1);
  });

  it("offers Retry after a failed save and sends the same edits again", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider());
    vi.mocked(settingsApi.saveSettings).mockRejectedValueOnce(new Error("Network unreachable"));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const input = document.querySelector<HTMLInputElement>('.provider-section input[type="text"]')!;
    input.value = "https://Retry.Example/v1";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForSaveCall();
    await flushUi();
    expect(document.querySelector(".save-dock .notice.error")?.textContent).toContain("Network unreachable");
    expect(saveState()).toBe("Not saved");
    buttonNamed("Try again").click();
    await flushUi();
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(2);
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[1][0].providers.proxy.base_url).toBe("https://Retry.Example/v1");
    expect(document.querySelector(".notice.error")).toBeNull();
    expect(saveState()).toBe("All changes saved");
  });

  it("waits for the required search fields before autosaving", async () => {
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "tools", topicId: null },
    });
    await flushUi();
    document.querySelector<HTMLInputElement>('[aria-label="Enable web search"]')!.click();
    await new Promise((resolve) => setTimeout(resolve, 850));
    await flushUi();
    expect(settingsApi.saveSettings, "enabling search must not save an empty endpoint").not.toHaveBeenCalled();
    expect(document.querySelector('[role="alert"]')).toBeNull();

    const url = document.querySelector<HTMLInputElement>('[aria-label="Search base URL"]')!;
    expect(url.required).toBe(true);
    url.value = "   ";
    url.dispatchEvent(new Event("input", { bubbles: true }));
    await new Promise((resolve) => setTimeout(resolve, 850));
    await flushUi();
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    expect(document.querySelector('[role="alert"]')).toBeNull();

    url.value = "http://127.0.0.1:35123";
    url.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].tools?.search).toEqual({
      provider_type: "searxng", base_url: "http://127.0.0.1:35123",
    });
    expect(document.querySelector('[role="alert"]')).toBeNull();
  });

  it("saves other settings while retaining an incomplete search draft", async () => {
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "tools", topicId: null },
    });
    await flushUi();
    document.querySelector<HTMLInputElement>('[aria-label="Enable web search"]')!.click();
    const delay = document.querySelector<HTMLInputElement>('[aria-label="Archive sessions after days"]')!;
    type(delay, "8");
    await new Promise((resolve) => setTimeout(resolve, 850));
    await flushUi();
    expect(settingsApi.saveSettings, "an incomplete search draft must not block other settings").toHaveBeenCalled();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].sessions?.archive_after_days).toBe(8);
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0]).not.toHaveProperty("tools");
    expect(document.querySelector<HTMLInputElement>('[aria-label="Enable web search"]')!.checked).toBe(true);
    expect(document.querySelector<HTMLInputElement>('[aria-label="Search base URL"]')!.value).toBe("");
    expect(document.querySelector('[role="alert"]')).toBeNull();

    vi.mocked(settingsApi.saveSettings).mockClear();
    const url = document.querySelector<HTMLInputElement>('[aria-label="Search base URL"]')!;
    url.value = "http://127.0.0.1:35123";
    url.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].tools?.search).toEqual({
      provider_type: "searxng", base_url: "http://127.0.0.1:35123",
    });

    vi.mocked(settingsApi.saveSettings).mockClear();
    document.querySelector<HTMLInputElement>('[aria-label="Search base URL"]')!.value = "";
    document.querySelector<HTMLInputElement>('[aria-label="Search base URL"]')!.dispatchEvent(new Event("input", { bubbles: true }));
    type(delay, "9");
    await new Promise((resolve) => setTimeout(resolve, 850));
    await flushUi();
    expect(settingsApi.saveSettings).toHaveBeenCalled();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].sessions?.archive_after_days).toBe(9);
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0]).not.toHaveProperty("tools");
    expect(document.querySelector<HTMLInputElement>('[aria-label="Search base URL"]')!.value).toBe("");
    expect(document.querySelector('[role="alert"]')).toBeNull();
  });

  it("edits and disables web search through Settings", async () => {
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "tools", topicId: null },
    });
    await flushUi();
    const enable = document.querySelector<HTMLInputElement>('[aria-label="Enable web search"]');
    expect(enable, "Settings must offer web search configuration").not.toBeNull();
    enable!.click();
    await flushUi();
    const provider = document.querySelector<HTMLSelectElement>('[aria-label="Search provider type"]')!;
    expect([...provider.options].map((option) => option.value)).toEqual(["searxng"]);
    expect(provider.value).toBe("searxng");
    const url = document.querySelector<HTMLInputElement>('[aria-label="Search base URL"]')!;
    type(url, "http://127.0.0.1:35123");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].tools?.search).toEqual({
      provider_type: "searxng", base_url: "http://127.0.0.1:35123",
    });
    vi.mocked(settingsApi.saveSettings).mockClear();
    document.querySelector<HTMLInputElement>('[aria-label="Enable web search"]')!.click();
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].tools?.search).toBeNull();
  });

  it.each(["0", "1.5", ""])("refuses invalid delegation depth %s without saving", async (value) => {
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "tools", topicId: null },
    });
    await flushUi();
    const depth = document.querySelector<HTMLInputElement>('input[aria-label="Maximum delegation depth"]')!;
    type(depth, value);
    await new Promise((resolve) => setTimeout(resolve, 850));
    await flushUi();
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    expect(document.body.textContent).toContain("Delegation depth must be a whole number of at least 1.");
    expect(document.body.textContent).not.toContain("Saved. Changes apply to new turns.");
  });

  it("switches the memory curator off from Automation", async () => {
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", topicId: null } });
    await flushUi();
    const curator = document.querySelector<HTMLInputElement>('input[aria-label="Curate memory from idle conversations"]')!;
    expect(curator.type).toBe("checkbox");
    expect(curator.checked).toBe(true);
    curator.click();
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.memory).toEqual({ curator: false, curator_idle_minutes: 10 });
  });

  it("refuses an image scheme beside its field and still saves another field", async () => {
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", topicId: null } });
    await flushUi();
    pick("Add to Accepted image reference schemes", "https:");
    const schemes = finder("Add to Accepted image reference schemes");
    const idle = document.querySelector<HTMLInputElement>('input[aria-label="Curate memory after idle minutes"]')!;
    type(idle, "27");
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.memory?.curator_idle_minutes).toBe(27);
    expect(payload).not.toHaveProperty("attachments");
    expect(fieldError(schemes)?.textContent)
      .toContain("Image reference schemes cannot include “https:”");
  });

  // The page saves by itself a moment after an edit, so a number is not an
  // edit until the person has finished typing it: the 2 of a 25 would
  // otherwise be saved, and acted on, in a pause between the two digits.
  it("saves a number typed into a field once the person leaves it, and nothing while it is half typed", async () => {
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", topicId: null } });
    await flushUi();
    const idle = document.querySelector<HTMLInputElement>('input[aria-label="Curate memory after idle minutes"]')!;
    keyIn(idle, "2");
    await new Promise((resolve) => setTimeout(resolve, 850));
    await flushUi();
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    // The figure typed is not saved, and the page does not say that it is.
    expect(saveState()).toBe("Changes not saved yet");

    keyIn(idle, "25");
    // Leaving the field, or pressing Enter in it, raises its change event.
    idle.dispatchEvent(new Event("change", { bubbles: true }));
    await waitForSaveCall();
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(1);
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].memory?.curator_idle_minutes).toBe(25);
  });

  // Closing the tab, reloading it and going Back leave no field, so a
  // number typed and not yet left would go with the page.
  it("takes a number typed and not yet left when another Settings page or another place is opened", async () => {
    const page = createClassComponent({
      component: SettingsPage, target: document.body,
      props: { tab: "tools" as "tools" | "providers", topicId: null, active: true },
    });
    try {
      await flushUi();
      const idle = () => document.querySelector<HTMLInputElement>('input[aria-label="Curate memory after idle minutes"]')!;
      keyIn(idle(), "25");
      page.$set({ tab: "providers" });
      await waitForSaveCall();
      expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].memory?.curator_idle_minutes).toBe(25);

      vi.mocked(settingsApi.saveSettings).mockClear();
      page.$set({ tab: "tools" });
      await flushUi();
      keyIn(idle(), "40");
      page.$set({ active: false });
      await waitForSaveCall();
      expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].memory?.curator_idle_minutes).toBe(40);
    } finally {
      page.$destroy();
    }
  });

  it("has the browser ask before a tab is closed on a number typed and not yet left, and saves it if the person stays", async () => {
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", topicId: null } });
    await flushUi();
    const idle = document.querySelector<HTMLInputElement>('input[aria-label="Curate memory after idle minutes"]')!;
    const leaving = () => {
      const event = new Event("beforeunload", { cancelable: true });
      window.dispatchEvent(event);
      return event.defaultPrevented;
    };
    expect(leaving()).toBe(false);

    keyIn(idle, "25");
    expect(leaving()).toBe(true);
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].memory?.curator_idle_minutes).toBe(25);
    await vi.waitFor(() => expect(saveState()).toBe("All changes saved"));
    expect(leaving()).toBe(false);
  });

  it("counts nothing as unsaved once a number typed is put back and the field left", async () => {
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", topicId: null } });
    await flushUi();
    const idle = document.querySelector<HTMLInputElement>('input[aria-label="Curate memory after idle minutes"]')!;
    const before = idle.value;
    keyIn(idle, "25");
    keyIn(idle, before);
    // The browser raises no change for a field left as it was found.
    idle.dispatchEvent(new Event("focusout", { bubbles: true }));
    await flushUi();
    expect(saveState()).toBe("All changes saved");
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
  });

  it.each(["0", "1.5", "", "20000"])("refuses invalid memory curation idle minutes %s without saving", async (value) => {
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", topicId: null } });
    await flushUi();
    const idle = document.querySelector<HTMLInputElement>('input[aria-label="Curate memory after idle minutes"]')!;
    type(idle, value);
    await new Promise((resolve) => setTimeout(resolve, 850));
    await flushUi();
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    expect(document.body.textContent).toContain("Memory curation idle minutes must be a whole number from 1 to 10080.");
  });

  // A value the gateway refuses would fail every save, this tab's and any
  // other's, so the page keeps it beside its field and out of the save.
  it("keeps values above the field maximums out of a save of another field", async () => {
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", topicId: null } });
    await flushUi();
    const idle = document.querySelector<HTMLInputElement>('input[aria-label="Curate memory after idle minutes"]')!;
    type(idle, "20000");
    const delay = document.querySelector<HTMLInputElement>('input[aria-label="Archive sessions after days"]')!;
    type(delay, "5000");
    const limit = document.querySelector<HTMLInputElement>('input[aria-label="Shell command time limit in seconds"]')!;
    type(limit, "45");
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.tools?.shell_timeout_secs).toBe(45);
    expect(payload).not.toHaveProperty("memory");
    expect(payload).not.toHaveProperty("sessions");
    expect(fieldError(delay)?.textContent)
      .toContain("Archive delay must be a whole number of days from 1 to 3650.");
  });

  it.each(["0", "1.5"])("keeps the last saved values for approval timeout %s and invalid context controls", async (approvalTimeout) => {
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    const named = (label: string) => document.querySelector<HTMLInputElement>(`input[aria-label="${label}"]`)!;
    const assembly = named("Context assembly");
    const timeout = named("Context assembly timeout");
    const budget = named("Context token budget");
    const approval = named("Approval timeout");
    for (const [input, value] of [[approval, approvalTimeout], [assembly, " "], [timeout, ""], [budget, "0"]] as const) {
      type(input, value);
    }
    await new Promise((resolve) => setTimeout(resolve, 850));
    await flushUi();
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    const said = Array.from(document.querySelectorAll('[role="alert"]')).map((alert) => alert.textContent);
    expect(said).toEqual([
      "Approval timeout must be a whole number of seconds, at least 1.",
      "Context token budget must be a whole number of at least 1.",
      "Context assembly timeout must be a whole number of seconds, at least 1.",
    ]);
    for (const input of [approval, timeout, budget]) expect(input.getAttribute("aria-invalid")).toBe("true");
    // A setting that must name something goes back to what it held when its field is emptied.
    expect(assembly.value).toBe("default");
    expect(assembly.getAttribute("aria-invalid")).toBeNull();
    expect(saveState()).toBe("Changes not saved yet");

    const limit = document.querySelector<HTMLInputElement>('input[aria-label="Shell command time limit in seconds"]')!;
    type(limit, "45");
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.tools?.shell_timeout_secs).toBe(45);
    expect(payload).not.toHaveProperty("context");
    expect(payload).not.toHaveProperty("hitl");
  });

  it("saves the delegation depth from the automation control", async () => {
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", topicId: null } });
    await flushUi();
    const depth = document.querySelector<HTMLInputElement>('input[aria-label="Maximum delegation depth"]');
    expect(depth, "Automation exposes the delegation limit").not.toBeNull();
    expect(depth!.value).toBe("4");
    type(depth!, "2");
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.sessions?.max_delegation_depth).toBe(2);
  });

  it("autosaves edited image reference schemes from Automation", async () => {
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    const schemes = document.querySelector('[role="group"][aria-label="Accepted image reference schemes"]')!;
    expect([...schemes.querySelectorAll("li .name")].map((entry) => entry.textContent)).toEqual(["https", "data"]);
    buttonLabelled("Remove data from Accepted image reference schemes").click();
    pick("Add to Accepted image reference schemes", "http");
    pick("Add to Accepted image reference schemes", "custom+image");
    await waitForSaveCall();
    expect(settingsApi.saveSettings).toHaveBeenCalledWith(expect.objectContaining({ attachments: { accepted_schemes: ["https", "http", "custom+image"] } }));
  });

  it("saves the session archive delay from the automation tab", async () => {
    vi.useFakeTimers();
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "tools", topicId: null },
    });
    await vi.advanceTimersByTimeAsync(0);

    const delay = document.querySelector<HTMLInputElement>(
      'input[aria-label="Archive sessions after days"]',
    );
    if (!delay) throw new Error("Archive delay input was not rendered");
    expect(delay.value).toBe("7");
    type(delay, "14");
    await vi.advanceTimersByTimeAsync(700);

    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.sessions).toEqual({ archive_after_days: 14, max_delegation_depth: 4 });
  });

  it("explains the archive delay range before editing", async () => {
    vi.useFakeTimers();
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "tools", topicId: null },
    });
    await vi.advanceTimersByTimeAsync(0);

    const delay = document.querySelector<HTMLInputElement>(
      'input[aria-label="Archive sessions after days"]',
    )!;
    const hint = document.getElementById(delay.getAttribute("aria-describedby") ?? "");
    expect(hint?.textContent ?? "").toContain("From 1 to 3650 days");
  });

  it.each([0, -1, 2.5, 4000])("refuses archive delay %s without changing the saved value", async (days) => {
    vi.useFakeTimers();
    // Only the save API can change this persisted snapshot; mounting or
    // reloading reads it without replacing it with the working draft.
    let persisted = structuredClone(emptySettings());
    const save = vi.mocked(settingsApi.saveSettings).getMockImplementation()!;
    vi.mocked(settingsApi.fetchSettings).mockImplementation(async () => structuredClone(persisted));
    vi.mocked(settingsApi.saveSettings).mockImplementation(async (payload) => {
      persisted = structuredClone(await save(payload));
      return structuredClone(persisted);
    });
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "tools", topicId: null },
    });
    await vi.advanceTimersByTimeAsync(0);

    const delay = document.querySelector<HTMLInputElement>(
      'input[aria-label="Archive sessions after days"]',
    )!;
    type(delay, String(days));
    // The number is typed and the field left, which starts the real
    // autosave timer.
    await vi.advanceTimersByTimeAsync(700);

    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    expect(delay.value).toBe(String(days));
    expect(delay.getAttribute("aria-invalid")).toBe("true");
    expect(fieldError(delay)?.textContent)
      .toContain("Archive delay must be a whole number of days from 1 to 3650.");
    expect(document.body.textContent).not.toContain("Saved. Changes apply to new turns.");
    expect(persisted.sessions.archive_after_days).toBe(7);

    await unmount(component);
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "tools", topicId: null },
    });
    await vi.advanceTimersByTimeAsync(0);
    expect(document.querySelector<HTMLInputElement>(
      'input[aria-label="Archive sessions after days"]',
    )?.value).toBe("7");
  });

  it("announces the saved archive delay after correcting a refused draft", async () => {
    vi.useFakeTimers();
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "tools", topicId: null },
    });
    await vi.advanceTimersByTimeAsync(0);

    const delay = document.querySelector<HTMLInputElement>(
      'input[aria-label="Archive sessions after days"]',
    )!;
    type(delay, "0");
    await vi.advanceTimersByTimeAsync(700);
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();

    type(delay, "14");
    await vi.advanceTimersByTimeAsync(700);

    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(1);
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].sessions)
      .toEqual({ archive_after_days: 14, max_delegation_depth: 4 });
    expect(fieldError(delay)).toBeNull();
    expect(document.body.textContent).toContain("Saved. Archive delay set to 14 days.");

    type(delay, "1");
    await vi.advanceTimersByTimeAsync(700);
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(2);
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[1][0].sessions)
      .toEqual({ archive_after_days: 1, max_delegation_depth: 4 });
    expect(document.body.textContent).toContain("Saved. Archive delay set to 1 day.");
  });
});
