// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { buttonContaining } from "./fixtures/buttons";
import { flushSync, mount, unmount } from "svelte";
import { createClassComponent } from "svelte/legacy";
import { fromStore, writable } from "svelte/store";
import { emptySettings } from "./fixtures/settings";
import SettingsPage from "../components/SettingsPage.svelte";
import type { SettingsResponse } from "../types";
import { ApiError } from "../api/error";
import * as settingsApi from "../api/settings";
import * as pluginsApi from "../api/plugins";
import {
  buttonLabelled,
  buttonNamed,
  choose,
  closeInstallation,
  configuredProvider,
  descriptionOf,
  editingAcrossReadings,
  fieldError,
  flushUi,
  gatewayAnswers,
  listing,
  openInstallation,
  openProvider,
  pluginWithProviders,
  providerHead,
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

describe("SettingsPage: providers", () => {
  let component: MountedComponent | undefined;

  beforeEach(openInstallation);

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    closeInstallation();
  });

  // Two providers on the one Codex, the first of them open.
  function codexProviders(): SettingsResponse {
    const settings = emptySettings();
    for (const [id, name] of [["codex", "Codex"], ["codex-work", "Codex at work"]] as const) {
      settings.providers[id] = { protocol: "codex", display_name: name, has_credential: false };
    }
    settings.default_provider = "codex";
    return settings;
  }

  function providerSection(id: string): HTMLElement {
    return document.querySelector<HTMLElement>(`section[data-provider-id="${id}"]`)!;
  }

  function pressIn(id: string, name: string): void {
    const button = [...providerSection(id).querySelectorAll("button")].find((candidate) => candidate.textContent?.trim() === name);
    if (!button) throw new Error(`Button not found in ${id}: ${name}`);
    flushSync(() => button.click());
  }

  const deviceSignIn = { method: "device_code", verification_url: "https://auth.example/device", user_code: "CODE-1234", login_id: "device" } as const;
  const browserSignIn = { method: "browser", auth_url: "https://auth.example/", login_id: "browser" } as const;

  it("shows a device code beside the provider it signs in to, until another sign-in is started", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(codexProviders());
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_out", account: null });
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider("codex-work");
    await openProvider("codex");

    vi.mocked(settingsApi.startProviderSignIn).mockResolvedValue(deviceSignIn);
    pressIn("codex", "Use device code");
    await flushUi();
    expect(providerSection("codex").querySelector<HTMLInputElement>(".device-code")?.value).toBe("CODE-1234");
    expect(providerSection("codex-work").querySelector(".device-code")).toBeNull();
    expect(providerSection("codex-work").textContent).not.toContain("Sign-in pending");

    vi.mocked(settingsApi.startProviderSignIn).mockResolvedValue(browserSignIn);
    pressIn("codex", "Sign in with browser");
    await flushUi();
    expect(providerSection("codex").querySelector(".device-code")).toBeNull();
    expect(providerSection("codex").textContent).toContain("Sign-in pending");
    open.mockRestore();
  });

  it("takes a device code away once it can no longer be used", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(codexProviders());
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_out", account: null });
    vi.mocked(settingsApi.startProviderSignIn).mockResolvedValue(deviceSignIn);
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider("codex");
    vi.useFakeTimers();
    pressIn("codex", "Use device code");
    await vi.advanceTimersByTimeAsync(14 * 60_000);
    flushSync();
    expect(providerSection("codex").querySelector(".device-code")).not.toBeNull();
    await vi.advanceTimersByTimeAsync(2 * 60_000);
    flushSync();
    expect(providerSection("codex").querySelector(".device-code")).toBeNull();
    expect(providerSection("codex").textContent).toContain("Signed out");
    expect(providerSection("codex").textContent).toContain("not finished in time");
    open.mockRestore();
  });

  it("clears a failed sign-in check's error once a check goes through", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(codexProviders());
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_out", account: null });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider("codex");
    vi.mocked(settingsApi.fetchProviderSignIn).mockRejectedValueOnce(new Error("Codex did not answer"));
    pressIn("codex", "Check now");
    await flushUi();
    expect(providerSection("codex").textContent).toContain("Codex did not answer");
    pressIn("codex", "Check now");
    await flushUi();
    expect(document.body.textContent).not.toContain("Codex did not answer");
  });

  it("clears a failed check's error on both providers that share a sign-in once another is started", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(codexProviders());
    vi.mocked(settingsApi.fetchProviderSignIn).mockRejectedValue(new Error("Codex did not answer"));
    vi.mocked(settingsApi.startProviderSignIn).mockResolvedValue(browserSignIn);
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider("codex-work");
    await openProvider("codex");
    for (const id of ["codex", "codex-work"]) expect(providerSection(id).textContent).toContain("Codex did not answer");
    pressIn("codex", "Sign in with browser");
    await flushUi();
    for (const id of ["codex", "codex-work"]) expect(providerSection(id).textContent).not.toContain("Codex did not answer");
    open.mockRestore();
  });

  it("lists the models of the provider whose sign-in is checked, whichever was opened last", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(codexProviders());
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_out", account: null });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider("codex");
    await openProvider("codex-work");
    vi.mocked(settingsApi.discoverModels).mockClear();
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_in", account: null });
    pressIn("codex", "Check now");
    await flushUi();
    expect(settingsApi.discoverModels).toHaveBeenCalledWith("codex", undefined, undefined);
  });

  it("shows a sign-in, a newer attempt and a sign-out on every provider that shares it", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(codexProviders());
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_out", account: null });
    vi.mocked(settingsApi.signOutProvider).mockResolvedValue({ status: "signed_out", account: null });
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider("codex-work");
    await openProvider("codex");
    const status = (id: string) => providerSection(id).querySelector(".credential-status")?.textContent;

    vi.mocked(settingsApi.startProviderSignIn).mockResolvedValue(deviceSignIn);
    pressIn("codex", "Use device code");
    await flushUi();
    pressIn("codex-work", "Use device code");
    await flushUi();
    expect(providerSection("codex").querySelector(".device-code")).toBeNull();
    expect(providerSection("codex-work").querySelector(".device-code")).not.toBeNull();

    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_in", account: null });
    pressIn("codex-work", "Check now");
    await flushUi();
    expect([status("codex"), status("codex-work")]).toEqual(["Signed in", "Signed in"]);

    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_out", account: null });
    pressIn("codex", "Sign out");
    await flushUi();
    expect([status("codex"), status("codex-work")]).toEqual(["Signed out", "Signed out"]);
    open.mockRestore();
  });

  it("stays signed out when a check from before the sign-out answers after it", async () => {
    const settings = codexProviders();
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_in", account: null });
    vi.mocked(settingsApi.signOutProvider).mockResolvedValue({ status: "signed_out", account: null });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider("codex");
    let answer = (_: Awaited<ReturnType<typeof settingsApi.fetchProviderSignIn>>) => {};
    vi.mocked(settingsApi.fetchProviderSignIn).mockReturnValueOnce(new Promise((resolve) => { answer = resolve; }));
    pressIn("codex", "Check now");
    pressIn("codex", "Sign out");
    await flushUi();
    answer({ status: "signed_in", account: null });
    await flushUi();
    expect(providerSection("codex").querySelector(".credential-status")?.textContent).toBe("Signed out");
  });

  it.each([
    { account: { kind: "subscription", email: "person@example.com", plan: "plus" }, says: "your ChatGPT plan (plus)" },
    { account: { kind: "api_key" }, says: "not to a ChatGPT plan" },
    { account: { kind: "amazon_bedrock" }, says: "Amazon Web Services account" },
  ] as const)("says what a Codex provider signed in with $account.kind is billed to", async ({ account, says }) => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(codexProviders());
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_in", account });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider("codex");
    expect(providerSection("codex").textContent).toContain(says);
  });

  it("does not call Antigravity's Google sign-in a plan, which it may not have", async () => {
    const settings = emptySettings();
    settings.providers.antigravity = { protocol: "antigravity", display_name: "Antigravity", has_credential: false };
    settings.default_provider = "antigravity";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_in", account: { kind: "account", email: "person@example.com" } });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider("antigravity");
    expect(providerSection("antigravity").textContent).toContain("to its plan where it has one, and otherwise by what they use");
  });

  it("lets Claude Code work on what it is set up with once the person says so, and names it", async () => {
    const settings = emptySettings();
    settings.providers.claude = { protocol: "claude-subscription", display_name: "Claude", has_credential: false, command: "claude" };
    settings.default_provider = "claude";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    const account = { kind: "own_setup", named: "ANTHROPIC_AUTH_TOKEN" } as const;
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "not_on_plan", account });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider("claude");
    const section = providerSection("claude");
    expect(section.querySelector(".sign-in-guidance")?.textContent).toContain("set up with ANTHROPIC_AUTH_TOKEN");
    expect(section.querySelector(".sign-in-guidance")?.textContent).not.toContain("Swage starts it with");
    // What the person agrees to by the switch is said beside it.
    const agreedTo = section.querySelector("#provider-claude-own-setup-help")?.textContent;
    for (const handedOver of ["the commands that sign it in", "your choice of models", "the variables they set"]) {
      expect(agreedTo).toContain(handedOver);
    }

    expect(section.textContent).toContain("reads nothing else of it");

    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_in", account });
    flushSync(() => section.querySelector<HTMLInputElement>("#provider-claude-own-setup")!.click());
    // Swage reads the person's settings of the program from now on, keys and all.
    expect(section.textContent).not.toContain("reads nothing else");
    expect(section.textContent).toContain("can hold an address or a key");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers.claude).toMatchObject({ program_setup: true, command: "claude" });
    await vi.waitFor(() => expect(section.textContent).toContain("Turns are billed to what Claude Code is set up with: ANTHROPIC_AUTH_TOKEN."));

    vi.mocked(settingsApi.saveSettings).mockClear();
    const command = section.querySelector<HTMLInputElement>("#provider-claude-command")!;
    command.value = "/opt/tools/claude-through-the-gateway";
    flushSync(() => command.dispatchEvent(new Event("change", { bubbles: true })));
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers.claude.command).toBe("/opt/tools/claude-through-the-gateway");
  });

  it("shows the command Claude Code is started with while it may not use its own setup, and lets the person clear it", async () => {
    const settings = emptySettings();
    settings.providers.claude = { protocol: "claude-subscription", display_name: "Claude", has_credential: false, command: "/opt/tools/claude-through-the-gateway", program_setup: false };
    settings.default_provider = "claude";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "not_on_plan", account: { kind: "own_setup", named: "ANTHROPIC_AUTH_TOKEN" } });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider("claude");
    const section = providerSection("claude");
    expect(section.querySelector(".sign-in-guidance")?.textContent).toContain("Swage starts it with /opt/tools/claude-through-the-gateway, which may be what sets it up that way. If so, empty “Command” below");

    const command = section.querySelector<HTMLInputElement>("#provider-claude-command")!;
    expect(command.value).toBe("/opt/tools/claude-through-the-gateway");
    command.value = "";
    flushSync(() => command.dispatchEvent(new Event("change", { bubbles: true })));
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers.claude.command).toBeNull();
    expect(section.querySelector(".sign-in-guidance")?.textContent).not.toContain("Swage starts it with");
  });

  it.each(["environment", "stored", "none"] as const)("reports %s credential source truthfully", async (source) => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider(source));
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: source === "stored" ? [{ id: "existing", name: "Homelab proxy API key", reference: "secret:existing", material_kind: "provider_key", owner_kind: "provider", backend_kind: "managed", scope_kind: "global", metadata: { provider_id: "proxy" }, details: {}, status: "active", created_at: "2026-01-01", updated_at: "2026-01-01" }] : [], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    // The closed heading says which key the provider has.
    const header = document.querySelector('button[aria-label^="Provider Homelab proxy"]')!;
    expect(header.textContent).toContain(source === "environment" ? "Key from the environment" : source === "stored" ? "Key stored" : "No key");
    await openProvider();
    // Opened, the key's own field says which key that is and where it is kept.
    const input = document.querySelector<HTMLInputElement>('input[aria-label="API key for Homelab proxy"]')!;
    expect(descriptionOf(input)).toContain(source === "environment"
      ? "This provider's key is read from the environment variable PROXY_KEY."
      : source === "stored"
        ? "This provider's key is stored on this machine as “Homelab proxy API key” and is never shown again."
        : "This provider has no key yet.");
    expect(input.placeholder).toBe(source === "none" ? "Paste the key" : "Paste a new key");
    if (source === "none") expect(document.body.textContent).not.toContain("Authenticated turns cannot run");
  });

  it("keeps checking a ChatGPT sign-in until the account is there", async () => {
    const settings = emptySettings();
    settings.providers.codex = { protocol: "codex", display_name: "Codex", has_credential: false };
    settings.default_provider = "codex";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_out", account: null });
    vi.mocked(settingsApi.startProviderSignIn).mockResolvedValue({ method: "browser", auth_url: "https://auth.example/", login_id: "login" });
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    vi.useFakeTimers();
    flushSync(() => buttonNamed("Sign in with browser").click());
    await vi.advanceTimersByTimeAsync(10_000);
    flushSync();
    expect(document.body.textContent).toContain("Sign-in pending");
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_in", account: { kind: "subscription", email: "person@example.com", plan: null } });
    await vi.advanceTimersByTimeAsync(2_000);
    flushSync();
    expect(document.body.textContent).toContain("Signed in as person@example.com");
    const checks = vi.mocked(settingsApi.fetchProviderSignIn).mock.calls.length;
    await vi.advanceTimersByTimeAsync(10_000);
    expect(settingsApi.fetchProviderSignIn).toHaveBeenCalledTimes(checks);
    open.mockRestore();
  });

  it("stops watching a sign-in begun just before the page is left", async () => {
    const settings = emptySettings();
    settings.providers.codex = { protocol: "codex", display_name: "Codex", has_credential: false };
    settings.default_provider = "codex";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_out", account: null });
    const begun = Promise.withResolvers<{ method: "browser"; auth_url: string; login_id: string }>();
    vi.mocked(settingsApi.startProviderSignIn).mockReturnValue(begun.promise);
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    flushSync(() => buttonNamed("Sign in with browser").click());
    await unmount(component);
    component = undefined;
    vi.useFakeTimers();
    vi.mocked(settingsApi.fetchProviderSignIn).mockClear();
    begun.resolve({ method: "browser", auth_url: "https://auth.example/", login_id: "login" });
    await vi.advanceTimersByTimeAsync(10_000);
    expect(open).toHaveBeenCalledWith("https://auth.example/", "_blank", "noopener,noreferrer");
    expect(settingsApi.fetchProviderSignIn).not.toHaveBeenCalled();
    open.mockRestore();
  });

  it("says which address an agent set and lets the person trust it", async () => {
    const settings = configuredProvider();
    settings.agent_set_addresses = ["providers.proxy.base_url"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    vi.mocked(settingsApi.trustServiceAddress).mockResolvedValue({ ...configuredProvider(), agent_set_addresses: [] });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    expect(document.body.textContent).toContain("Set by an agent.");

    buttonNamed("Trust this address").click();
    await flushUi();
    expect(settingsApi.trustServiceAddress).toHaveBeenCalledWith({ providers: { proxy: { base_url: "https://Proxy.Example/v1" } } });
    expect(document.body.textContent).not.toContain("Set by an agent.");
  });

  it("promises the start-up and hourly listing read only to a provider that gets it", async () => {
    const settings = configuredProvider();
    settings.providers.codex = { protocol: "codex", display_name: "Codex", base_url: null, api_key_secret_ref: null, api_key_env: null, has_credential: false, command: "codex", state_dir: null };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    // Each provider opens from its heading; both stay open once opened.
    flushSync(() => document.querySelector<HTMLButtonElement>('button[aria-label^="Provider Codex"]')!.click());
    flushSync(() => document.querySelector<HTMLButtonElement>('button[aria-label^="Provider Homelab proxy"]')!.click());
    await flushUi();
    const titles = [...document.querySelectorAll<HTMLButtonElement>("button")]
      .filter((button) => button.textContent?.trim() === "Refresh models")
      .map((button) => [button.closest("[data-provider-id]")?.getAttribute("data-provider-id"), button.title]);
    expect(Object.fromEntries(titles)).toEqual({
      codex: "Ask the provider for its list of models now. For this provider Swage asks only when you do.",
      proxy: "Ask the provider for its list of models now. Swage also asks when the gateway starts and every hour.",
    });
  });

  it("keeps pending key refusals and searches with the provider that asked", async () => {
    const { ApiError } = await import("../api/error");
    const settings = configuredProvider("stored");
    settings.providers.second = { ...settings.providers.proxy, display_name: "Second" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    const pending = Promise.withResolvers<never>();
    vi.mocked(settingsApi.discoverModels).mockReturnValueOnce(pending.promise);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider("proxy");
    const input = document.querySelector<HTMLInputElement>('input[type="search"]')!;
    type(input, "mixed");
    await openProvider("second");
    pending.reject(new ApiError(502, "provider_refused_key", "Key refused"));
    await flushUi();
    expect(providerHead("proxy").textContent).toContain("Key refused");
    expect(providerHead("second").textContent).not.toContain("Key refused");
    input.focus();
    await flushUi();
    expect(input.value).toBe("mixed");
    expect(settingsApi.discoverModels).toHaveBeenCalledTimes(2);
  });

  it("removing a provider leaves closed providers alone", async () => {
    const settings = configuredProvider("stored");
    settings.providers.second = { ...settings.providers.proxy, display_name: "Second" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider("second");
    flushSync(() => buttonNamed("Remove this provider…").click());
    buttonLabelled("Remove provider Second").click();
    await flushUi();
    expect(vi.mocked(settingsApi.discoverModels).mock.calls.map(([id]) => id)).toEqual(["second"]);
  });

  it("keeps a plugin provider's adapter through a save and model discovery", async () => {
    const settings = configuredProvider("stored");
    settings.providers.proxy = { ...settings.providers.proxy, protocol: "plugin", adapter: "catalogue-provider/catalogue" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [{ id: "existing", name: "Stored key", reference: "secret:existing", material_kind: "provider_key", owner_kind: "provider", backend_kind: "managed", scope_kind: "global", metadata: {}, details: {}, status: "active", created_at: "2026-01-01", updated_at: "2026-01-01" }], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const input = document.querySelector<HTMLInputElement>('input[type="password"]')!;
    input.value = "replacement-key"; input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers.proxy;
    expect(sent.protocol).toBe("plugin");
    expect(sent.adapter).toBe("catalogue-provider/catalogue");
    buttonNamed("Refresh models").click();
    await flushUi();
    expect(settingsApi.discoverModels).toHaveBeenCalledWith("proxy", undefined, expect.objectContaining({
      protocol: "plugin",
      adapter: "catalogue-provider/catalogue",
    }));
  });

  it("updates available provider keys and plugin adapters on each settings reading", async () => {
    const revision = writable(0);
    const live = fromStore(revision);
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("environment"));
    component = mount(SettingsPage, { target: document.body, props: {
      tab: "providers", get settingsRevision() { return live.current; },
    } });
    await flushUi();
    await openProvider();
    buttonContaining("Add provider").click();
    await flushUi();
    const key = () => document.querySelector<HTMLSelectElement>('select[aria-label="Use another saved key for Homelab proxy"]');
    expect(document.body.textContent).not.toContain("Plugin adapter");
    const managed_backend = { status: "ready" as const, detail: "", key_source: null };
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [{
      id: "chosen", name: "Added key", reference: "secret:chosen", material_kind: "provider_key", owner_kind: "provider",
      backend_kind: "managed", scope_kind: "global", metadata: {}, details: {}, status: "active", created_at: "2026-01-01", updated_at: "2026-01-01",
    }], problems: [], managed_backend });
    vi.mocked(pluginsApi.readPluginListing).mockResolvedValue(listing([pluginWithProviders("catalogue-provider", ["catalogue"])]));
    revision.set(1);
    await flushUi();
    expect(buttonContaining("Plugin adapter")).toBeDefined();
    expect(key()?.textContent).toContain("Added key");
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [], problems: [], managed_backend });
    vi.mocked(pluginsApi.readPluginListing).mockResolvedValue(listing([]));
    revision.set(2);
    await flushUi();
    expect(document.body.textContent).not.toContain("Plugin adapter");
    expect(key()?.textContent ?? "").not.toContain("Added key");
  });

  it("adds a provider served by the installed plugin adapter chosen for it", async () => {
    vi.mocked(pluginsApi.readPluginListing).mockResolvedValue(listing([
      pluginWithProviders("catalogue-provider", ["catalogue"]),
      pluginWithProviders("ledger-provider", ["ledger", "archive"], ["providers.archive"]),
      pluginWithProviders("archive-alternate", ["archive"], ["providers.archive"]),
    ]));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    buttonContaining("Add provider").click(); await flushUi();
    buttonContaining("Plugin adapter").click(); await flushUi();
    const adapter = document.querySelector<HTMLSelectElement>("#compatible-adapter")!;
    expect([...adapter.options].map((option) => option.value)).toEqual(["", "catalogue-provider/catalogue", "ledger-provider/ledger", "providers.archive"]);
    type(document.querySelector<HTMLInputElement>("#compatible-base-url")!, "http://127.0.0.1:9000/v1");
    buttonContaining("Add this provider").click(); await flushUi();
    expect(document.querySelector("#compatible-base-url-error")?.textContent).toBe("Choose an adapter for this endpoint.");
    choose(adapter, "providers.archive");
    type(document.querySelector<HTMLInputElement>("#compatible-name")!, "Archive endpoint");
    await flushUi();
    buttonContaining("Add this provider").click(); await flushUi();

    const added = document.querySelector('section[aria-label="Provider archive-endpoint"]')!;
    expect(added.querySelector("h2")?.textContent).toBe("Archive endpoint");
    expect(added.querySelector('button[aria-expanded]')?.textContent).toContain("Plugin adapter");
    expect(document.querySelector<HTMLSelectElement>("#provider-archive-endpoint-adapter")?.value).toBe("providers.archive");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers["archive-endpoint"]).toMatchObject({
      display_name: "Archive endpoint",
      protocol: "plugin",
      adapter: "providers.archive",
      base_url: "http://127.0.0.1:9000/v1",
    });
    buttonNamed("Refresh models").click(); await flushUi();
    expect(settingsApi.discoverModels).toHaveBeenLastCalledWith("archive-endpoint", undefined, expect.objectContaining({
      protocol: "plugin",
      adapter: "providers.archive",
      base_url: "http://127.0.0.1:9000/v1",
    }));
  });

  it("reads and shows a plugin's per-model settings only for offered catalogue keys", async () => {
    vi.mocked(pluginsApi.listPlugins).mockResolvedValue([{
      ...pluginWithProviders("tuned", []),
      provides: { tools: [], settings_sections: [{
        name: "editing", label: "Editing", varies_by: "model",
        fields: { mode: { label: "Mode", default: "normal" } },
      }] },
    }]);
    const model = { provider_id: "local", model_id: "upstream", aliases: [] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue({
      ...emptySettings(),
      models: {
        "quick-route": model,
        "slow-route": { ...model, offered: true },
        "local/disabled": { ...model, model_id: "disabled", offered: false },
      },
    });
    component = mount(SettingsPage, { target: document.body, props: { tab: "plugins" } });
    await flushUi();
    expect(document.querySelector('form[aria-label="quick-route"]')).not.toBeNull();
    expect(document.querySelector('form[aria-label="slow-route"]')).not.toBeNull();
    expect(pluginsApi.getPluginSettingsSection).toHaveBeenCalledWith("tuned", "editing", "slow-route");
    expect(pluginsApi.getPluginSettingsSection).not.toHaveBeenCalledWith("tuned", "editing", "local/disabled");
    expect(document.querySelector('form[aria-label="local/disabled"]')).toBeNull();
  });

  it("shows what stands around every provider call, and where the list is kept", async () => {
    vi.mocked(pluginsApi.readPluginListing).mockResolvedValueOnce(listing([], {
      file: "/home/person/.swage/provider-calls.toml",
      wrappers: [
        {
          plugin: "attested-calls",
          wrapper: "attested",
          revision: 2,
          problem: null,
          evidence: [
            { name: "report", path: "/v1/attestation/report", max_age_seconds: 0 },
            { name: "keys", path: "/v1/attestation/keys", max_age_seconds: 300 },
          ],
        },
        { plugin: "sealed-calls", wrapper: "sealed", revision: 3, problem: "the wrapper 'sealed' of plugin 'sealed-calls' placed around provider calls in provider-calls.toml is not installed" },
      ],
    }));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    const placement = document.querySelector<HTMLElement>('[aria-label="Provider call wrappers"]')!;
    expect([...placement.querySelectorAll("li .name")].map((name) => name.textContent)).toEqual([
      "attested · attested-calls · revision 2",
      "sealed · sealed-calls · revision 3",
    ]);
    expect(placement.textContent).toContain("/home/person/.swage/provider-calls.toml");
    // What a wrapper has read from each provider on a person's calls is
    // shown beside it, and nothing beside one that reads nothing.
    const reads = [...placement.querySelectorAll<HTMLElement>("li li")].map((read) => read.textContent?.trim());
    expect(reads).toEqual([
      "/v1/attestation/report — before every call",
      "/v1/attestation/keys — read once, then reused by later calls for up to 5 minutes",
    ]);
    // Only the first is read before each call, so the heading does not say that of both.
    expect(placement.textContent).toContain("Reads from the provider's address (without your key):");
    expect(placement.textContent).not.toContain("before each call");
    expect(placement.querySelector('[aria-label="What attested reads from each provider"]')).not.toBeNull();
    expect(placement.querySelector('[aria-label="What sealed reads from each provider"]')).toBeNull();
    expect(placement.querySelector('[role="alert"]')?.textContent).toContain("is not installed");
    expect(placement.textContent).toContain("Installed programs (such as Codex) bypass wrappers.");
    expect(pluginsApi.readPluginListing).toHaveBeenCalledTimes(1);
  });

  it("shows the placement path before the first wrapper is placed", async () => {
    vi.mocked(pluginsApi.readPluginListing).mockResolvedValueOnce(listing([], {
      file: "/home/person/.swage/provider-calls.toml",
      wrappers: [],
    }));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    const placement = document.querySelector('[aria-label="Provider call wrappers"]');
    expect(placement?.textContent).toContain("None active");
    expect(placement?.textContent).toContain("/home/person/.swage/provider-calls.toml");
    expect(placement?.textContent).toContain("No installed plugin offers a wrapper.");
  });

  it("saves the list of wrappers around provider calls, then restarts Swage to use it", async () => {
    const attested = { plugin: "attested-calls", wrapper: "attested", revision: 2 };
    const sealed = { plugin: "sealed-calls", wrapper: "sealed", revision: 3 };
    const file = "/home/person/.swage/provider-calls.toml";
    vi.mocked(pluginsApi.readPluginListing).mockResolvedValue(listing([], { file, wrappers: [attested] }));
    // The plugin has moved to revision 3 since revision 2 was placed.
    const newer = { ...attested, revision: 3 };
    vi.mocked(settingsApi.fetchProviderWrappers).mockResolvedValueOnce({
      file, saved: [{ ...attested, problem: "the plugin is serving revision 3" }], restart_required: false, offered: [newer, sealed],
    });
    vi.mocked(settingsApi.saveProviderWrappers).mockResolvedValue({
      file, saved: [sealed, newer], restart_required: true, offered: [newer, sealed],
    });
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue({ ...emptySettings(), can_restart: true });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    const placement = document.querySelector<HTMLElement>('[aria-label="Provider call wrappers"]')!;
    const saved = () => [...placement.querySelectorAll('[aria-label="Saved provider call wrappers"] .name')].map((name) => name.textContent);
    expect(saved()).toEqual(["attested · attested-calls · revision 2"]);
    expect(placement.textContent).toContain("Cannot be used now: the plugin is serving revision 3.");

    const adding = placement.querySelector<HTMLSelectElement>('[aria-label="Wrapper to add"]')!;
    for (const offer of ["attested · attested-calls · revision 3 (replaces the one listed)", "sealed · sealed-calls · revision 3"]) {
      choose(adding, [...adding.options].find((option) => option.textContent === offer)!.value);
      await flushUi();
      buttonNamed("Add wrapper").click();
      await flushUi();
    }
    document.querySelector<HTMLButtonElement>('[aria-label="Move sealed · sealed-calls up"]')!.click();
    await flushUi();
    expect(saved()).toEqual(["sealed · sealed-calls · revision 3", "attested · attested-calls · revision 3"]);
    buttonNamed("Save").click();
    await flushUi();
    expect(settingsApi.saveProviderWrappers).toHaveBeenCalledWith([sealed, newer], [attested]);
    expect(placement.textContent).toContain("Restart Swage to apply it");

    // The page waits for the new run, through the requests that fail while
    // no gateway answers, and then reads what is in force again.
    const restarted = { ...emptySettings(), can_restart: true, revision: { gateway_run: "second-run", number: 0 } };
    vi.mocked(settingsApi.restartGateway).mockImplementation(async () => {
      vi.mocked(settingsApi.fetchSettings).mockRejectedValueOnce(new Error("Failed to fetch")).mockResolvedValue(restarted);
      return { restart_required: true, can_restart: true, guidance: "" };
    });
    vi.mocked(pluginsApi.readPluginListing).mockResolvedValue(listing([], { file, wrappers: [sealed, newer] }));
    vi.mocked(settingsApi.fetchProviderWrappers).mockResolvedValueOnce({
      file, saved: [sealed, newer], restart_required: false, offered: [newer, sealed],
    });
    buttonNamed("Restart Swage").click();
    await flushUi();
    expect(document.body.textContent).toContain("Restarting Swage…");
    await vi.waitFor(() => expect(document.body.textContent).toContain("Swage restarted."), { timeout: 10_000 });
    await flushUi();
    expect(settingsApi.restartGateway).toHaveBeenCalledTimes(1);
    expect(document.querySelector('[aria-label="Provider call wrappers"] .name')?.textContent).toBe("sealed · sealed-calls · revision 3");
    expect(document.body.textContent).not.toContain("It takes effect when Swage restarts");
  });

  it.each(["a hand edit", "a notified save"])("shows the next-start list after undoing a wrapper addition following %s", async (source) => {
    const a = { plugin: "first", wrapper: "a", revision: 1 };
    const b = { plugin: "second", wrapper: "b", revision: 1 };
    const listing = { file: "provider-calls.toml", saved: [], restart_required: false, offered: [a, b] };
    vi.mocked(settingsApi.fetchProviderWrappers).mockResolvedValueOnce(listing)
      .mockResolvedValue({ ...listing, saved: [b], restart_required: true });
    const revision = writable(0);
    const readings = fromStore(revision);
    component = mount(SettingsPage, {
      target: document.body, props: { tab: "providers", get settingsRevision() { return readings.current; } },
    });
    await flushUi();
    const choices = document.querySelector<HTMLSelectElement>('[aria-label="Wrapper to add"]')!;
    choose(choices, choices.options[1].value);
    await flushUi();
    buttonNamed("Add wrapper").click();
    await flushUi();
    if (source === "a notified save") revision.update(n => n + 1);
    await flushUi();
    document.querySelector<HTMLButtonElement>('[aria-label="Remove a · first"]')!.click();
    await flushUi();
    expect(document.querySelector('[aria-label="Saved provider call wrappers"]')?.textContent).toContain("b · second");
    expect(document.body.textContent).toContain("Restart Swage to apply it");
    expect(settingsApi.saveProviderWrappers).not.toHaveBeenCalled();
  });

  it("withholds a stale restart on undoing a wrapper removal until the file can be read again", async () => {
    const a = { plugin: "first", wrapper: "a", revision: 1 };
    const saved = { file: "provider-calls.toml", saved: [a], restart_required: true, offered: [a] };
    const pending = Promise.withResolvers<typeof saved>();
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue({ ...emptySettings(), can_restart: true });
    vi.mocked(settingsApi.fetchProviderWrappers).mockResolvedValueOnce(saved)
      .mockReturnValueOnce(pending.promise)
      .mockResolvedValue({ ...saved, saved: [], restart_required: false });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    const panel = document.querySelector<HTMLElement>('[aria-label="Provider call wrappers"]')!;
    expect(buttonNamed("Restart Swage").disabled).toBe(false);
    panel.querySelector<HTMLButtonElement>('[aria-label="Remove a · first"]')!.click();
    await flushUi();
    const choices = panel.querySelector<HTMLSelectElement>('[aria-label="Wrapper to add"]')!;
    choose(choices, choices.options[1].value);
    await flushUi();
    buttonNamed("Add wrapper").click();
    await flushUi();
    expect(panel.textContent).not.toContain("Restart Swage");
    expect(panel.querySelector('[aria-label="Saved provider call wrappers"]')).toBeNull();
    pending.reject(new Error("List unavailable"));
    await flushUi();
    expect(panel.textContent).toContain("List unavailable");
    panel.querySelector<HTMLButtonElement>('[role="alert"] button')!.click();
    await flushUi();
    expect(panel.textContent).not.toContain("List unavailable");
    expect(panel.textContent).not.toContain("Restart Swage");
    expect(panel.textContent).toMatch(/Next start.*\bNone\b/s);
    expect(settingsApi.saveProviderWrappers).not.toHaveBeenCalled();
  });

  it("shows a hand edit that became unreadable while undoing a wrapper reorder", async () => {
    const a = { plugin: "first", wrapper: "a", revision: 1 };
    const b = { plugin: "second", wrapper: "b", revision: 1 };
    const saved = { file: "provider-calls.toml", saved: [a, b], restart_required: true, offered: [a, b] };
    vi.mocked(settingsApi.fetchProviderWrappers).mockResolvedValueOnce(saved)
      .mockResolvedValue({ ...saved, saved: [], restart_required: false, problem: "Unfinished hand edit", unreadable_revision: "second" });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    for (const name of ["b · second", "a · first"]) {
      document.querySelector<HTMLButtonElement>(`[aria-label="Move ${name} up"]`)!.click();
      await flushUi();
    }
    expect(document.body.textContent).toContain("Unfinished hand edit");
    expect(buttonNamed("Replace unreadable file").disabled).toBe(false);
    expect(settingsApi.saveProviderWrappers).not.toHaveBeenCalled();
  });

  it("only replaces a malformed file on a separate choice against the reading shown", async () => {
    const wrapper = { plugin: "first", wrapper: "a", revision: 1 };
    const valid = { file: "provider-calls.toml", saved: [], restart_required: false, offered: [wrapper] };
    vi.mocked(settingsApi.fetchProviderWrappers).mockResolvedValueOnce(valid)
      .mockResolvedValue({ ...valid, problem: "Unfinished hand edit", unreadable_revision: "second" });
    vi.mocked(settingsApi.saveProviderWrappers).mockRejectedValueOnce(new Error("The list changed."))
      .mockResolvedValue({ ...valid, saved: [wrapper], restart_required: true });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    const choices = document.querySelector<HTMLSelectElement>('[aria-label="Wrapper to add"]')!;
    choose(choices, choices.options[1].value);
    await flushUi();
    buttonNamed("Add wrapper").click();
    await flushUi();
    buttonNamed("Save").click();
    await flushUi();
    expect(settingsApi.saveProviderWrappers).toHaveBeenCalledExactlyOnceWith([wrapper], []);
    expect(document.body.textContent).toContain("Unfinished hand edit");
    buttonNamed("Replace unreadable file").click();
    await flushUi();
    expect(settingsApi.saveProviderWrappers).toHaveBeenLastCalledWith([wrapper], [], "second");
    expect(document.body.textContent).not.toContain("Unfinished hand edit");
  });

  it("reconciles an unconfirmed save that the file now shows as complete", async () => {
    const wrapper = { plugin: "sealed-calls", wrapper: "sealed", revision: 1 };
    const file = "provider-calls.toml";
    vi.mocked(settingsApi.fetchProviderWrappers)
      .mockResolvedValueOnce({ file, saved: [], restart_required: false, offered: [wrapper] })
      .mockResolvedValue({ file, saved: [wrapper], restart_required: true, offered: [wrapper] });
    const response = new Response(JSON.stringify({ code: "save_unconfirmed", message: "Check the list." }), { status: 409 });
    vi.mocked(settingsApi.saveProviderWrappers).mockRejectedValueOnce(await ApiError.fromResponse(response, "PUT", file));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    const choices = document.querySelector<HTMLSelectElement>('[aria-label="Wrapper to add"]')!;
    choose(choices, choices.options[1].value);
    await flushUi();
    buttonNamed("Add wrapper").click();
    await flushUi();
    buttonNamed("Save").click();
    await flushUi();
    const panel = document.querySelector<HTMLElement>('[aria-label="Provider call wrappers"]')!;
    expect(panel.textContent).toContain("Restart Swage");
    expect(panel.textContent).toContain("sealed · sealed-calls");
    expect(panel.textContent).not.toContain("saving again");
    expect(panel.textContent).not.toContain("save_unconfirmed");
    expect(settingsApi.saveProviderWrappers).toHaveBeenCalledTimes(1);
    expect([...panel.querySelectorAll("button")].some(button => button.textContent === "Save")).toBe(false);
  });

  it("keeps local wrapper removals and moves alongside a new remote revision and addition", async () => {
    const wrap = (name: string) => ({ plugin: name, wrapper: name, revision: 1 });
    const [a, b, c, d] = ["a", "b", "c", "d"].map(wrap);
    const newer = { ...a, revision: 2 };
    const file = "provider-calls.toml";
    const remote = { file, saved: [newer, d, b, c], restart_required: true, offered: [newer, b, c, d] };
    vi.mocked(settingsApi.fetchProviderWrappers)
      .mockResolvedValueOnce({ file, saved: [a, b, c], restart_required: false, offered: [a, b, c] })
      .mockResolvedValue(remote);
    vi.mocked(settingsApi.saveProviderWrappers)
      .mockRejectedValueOnce(new Error("The saved list changed."))
      .mockResolvedValue({ ...remote, saved: [c, d, newer] });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    document.querySelector<HTMLButtonElement>('[aria-label="Remove b · b"]')!.click();
    await flushUi();
    document.querySelector<HTMLButtonElement>('[aria-label="Move c · c up"]')!.click();
    await flushUi();
    buttonNamed("Save").click();
    await flushUi();
    expect(settingsApi.saveProviderWrappers).toHaveBeenLastCalledWith([c, a], [a, b, c]);
    buttonNamed("Save").click();
    await flushUi();
    expect(settingsApi.saveProviderWrappers).toHaveBeenLastCalledWith([c, d, newer], remote.saved);
  });

  it("follows a save and a restart made elsewhere, and says when the list it changed has moved on", async () => {
    const attested = { plugin: "attested-calls", wrapper: "attested", revision: 2 };
    const sealed = { plugin: "sealed-calls", wrapper: "sealed", revision: 3 };
    const file = "/home/person/.swage/provider-calls.toml";
    const read = (saved: typeof attested[], restart_required: boolean) =>
      vi.mocked(settingsApi.fetchProviderWrappers).mockResolvedValue({ file, saved, restart_required, offered: [attested, sealed] });
    vi.mocked(pluginsApi.readPluginListing).mockResolvedValue(listing([], { file, wrappers: [] }));
    read([], false);
    const revision = writable(0);
    const revisionValue = fromStore(revision);
    component = mount(SettingsPage, {
      target: document.body, props: { tab: "providers", get settingsRevision() { return revisionValue.current; } },
    });
    await flushUi();
    const placement = document.querySelector<HTMLElement>('[aria-label="Provider call wrappers"]')!;
    const saved = () => [...placement.querySelectorAll('[aria-label="Saved provider call wrappers"] .name')].map((name) => name.textContent);
    const choices = placement.querySelector<HTMLSelectElement>('[aria-label="Wrapper to add"]')!;
    choose(choices, [...choices.options].find((option) => option.textContent?.startsWith("sealed"))!.value);
    await flushUi();
    buttonNamed("Add wrapper").click();
    await flushUi();

    // Another page places a wrapper while this one's change is unsaved.
    const fresh = { plugin: "fresh-calls", wrapper: "fresh", revision: 1 };
    vi.mocked(settingsApi.fetchProviderWrappers).mockResolvedValue({ file, saved: [attested], restart_required: true, offered: [attested, sealed, fresh] });
    revision.update((count) => count + 1);
    await flushUi();
    expect(placement.textContent).toContain("Restart Swage to apply it");
    expect(choices.textContent).toContain("fresh · fresh-calls");
    expect(saved()).toEqual(["sealed · sealed-calls · revision 3"]);
    vi.mocked(settingsApi.saveProviderWrappers).mockRejectedValueOnce(new Error("Nothing was saved: the saved list has changed."));
    buttonNamed("Save").click();
    await flushUi();
    expect(settingsApi.saveProviderWrappers).toHaveBeenLastCalledWith([sealed], []);
    expect(placement.textContent).toContain("Nothing was saved: the saved list has changed.");
    expect(saved()).toEqual(["attested · attested-calls · revision 2", "sealed · sealed-calls · revision 3"]);
    vi.mocked(settingsApi.saveProviderWrappers).mockResolvedValueOnce({ file, saved: [attested, sealed], restart_required: true, offered: [attested, sealed] });
    buttonNamed("Save").click();
    await flushUi();
    expect(settingsApi.saveProviderWrappers).toHaveBeenLastCalledWith([attested, sealed], [attested]);

    // And restarts Swage, which this page hears of as it reconnects.
    read([attested], false);
    vi.mocked(pluginsApi.readPluginListing).mockResolvedValue(listing([], { file, wrappers: [attested] }));
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue({ ...emptySettings(), revision: { gateway_run: "second-run", number: 0 } });
    revision.update((count) => count + 1);
    await flushUi();
    expect(placement.textContent).not.toContain("None active");
    expect(placement.textContent).not.toContain("It takes effect when Swage restarts");
  });

  it("says what stands around provider calls is unknown where the listing fails, and reads it again", async () => {
    vi.mocked(pluginsApi.readPluginListing).mockRejectedValueOnce(new Error("503 Service Unavailable"))
      .mockResolvedValue(listing([], {
        file: "/home/person/.swage/provider-calls.toml",
        wrappers: [{ plugin: "attested-calls", wrapper: "attested", revision: 2, problem: null }],
      }));
    const revision = writable(0);
    const revisionValue = fromStore(revision);
    component = mount(SettingsPage, {
      target: document.body, props: { tab: "providers", get settingsRevision() { return revisionValue.current; } },
    });
    await flushUi();
    expect(document.querySelector('[aria-label="Provider call wrappers"]')).toBeNull();
    const note = [...document.querySelectorAll('[role="status"]')].find((status) => status.textContent?.includes("Could not load installed plugins"));
    // Where the listing fails, what stands around provider calls is unknown
    // to the page and no less in force, and the page says both.
    expect(note?.textContent).toContain(
      "Could not load installed plugins, so this page cannot offer plugin adapters. Nor can it tell which plugins provider calls pass through: any that were wrapping them still are.",
    );
    expect(note?.textContent).not.toContain("unavailable");
    buttonNamed("Reload").click();
    await flushUi();
    expect(document.querySelector('[aria-label="Provider call wrappers"]')?.textContent).toContain("attested · attested-calls");
    expect(pluginsApi.readPluginListing).toHaveBeenCalledTimes(2);

    // A later reading that fails leaves the earlier one on the page, said to be that.
    vi.mocked(pluginsApi.readPluginListing).mockRejectedValueOnce(new Error("Failed to fetch"));
    revision.update((count) => count + 1);
    await flushUi();
    const later = [...document.querySelectorAll('[role="status"]')].find((status) => status.textContent?.includes("Could not load installed plugins"));
    expect(later?.textContent).toContain(
      "The plugins shown below as wrapping provider calls are as this page last read them, and may have changed since.",
    );
    expect(document.querySelector('[aria-label="Provider call wrappers"]')?.textContent).toContain("attested · attested-calls");
  });

  it("offers no plugin kind while no installed plugin declares an adapter", async () => {
    vi.mocked(pluginsApi.readPluginListing).mockResolvedValue(listing([pluginWithProviders("notes", [])]));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    buttonContaining("Add provider").click(); await flushUi();
    expect(document.body.textContent).toContain("OpenAI compatible");
    expect(document.body.textContent).not.toContain("Plugin adapter");
  });

  it("saves a plugin provider's changed adapter and keeps one no longer installed in view", async () => {
    vi.mocked(pluginsApi.readPluginListing).mockResolvedValue(listing([pluginWithProviders("ledger-provider", ["ledger"])]));
    const settings = configuredProvider("stored");
    settings.providers.proxy = { ...settings.providers.proxy, protocol: "plugin", adapter: "catalogue-provider/catalogue" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const adapter = document.querySelector<HTMLSelectElement>("#provider-proxy-adapter")!;
    expect(adapter.value).toBe("catalogue-provider/catalogue");
    expect(adapter.selectedOptions[0].textContent).toBe("catalogue-provider/catalogue — not installed");
    choose(adapter, "ledger-provider/ledger");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers.proxy.adapter).toBe("ledger-provider/ledger");
  });

  it("counts what a saved provider's listing names as the gateway last saved it, models that answer no chat included", async () => {
    const settings = configuredProvider("stored");
    settings.listed_model_counts = { proxy: 2 };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    const revision = writable(0);
    const revisionValue = fromStore(revision);
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "providers", get settingsRevision() { return revisionValue.current; } },
    });
    await flushUi();
    await openProvider();
    const note = () => document.querySelector(".listing-note")?.textContent ?? null;
    await vi.waitFor(() => expect(note()).toBe("The provider's listing names 2 models."));

    // A background read adds embedding models: no row appears, the count
    // follows the gateway's.
    const live = configuredProvider("stored");
    live.listed_model_counts = { proxy: 5 };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
    revision.set(1);
    await vi.waitFor(() => expect(note()).toBe("The provider's listing names 5 models."));
    const fewer = configuredProvider("stored");
    fewer.listed_model_counts = { proxy: 3 };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(fewer);
    revision.set(2);
    await vi.waitFor(() => expect(note()).toBe("The provider's listing names 3 models."));
  });

  it("retries the first plugin listing from the Providers screen", async () => {
    vi.mocked(pluginsApi.readPluginListing).mockRejectedValueOnce(new Error("503 Service Unavailable"))
      .mockResolvedValue(listing([pluginWithProviders("catalogue-provider", ["catalogue"])]));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();

    expect(document.body.textContent).toContain("Could not load installed plugins");
    buttonNamed("Reload").click();
    await flushUi();
    buttonContaining("Add provider").click();
    await flushUi();
    expect(buttonContaining("Plugin adapter")).toBeDefined();
  });

  it("waits for the saved destination before discovering with a stored credential", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("stored"));
    let finishSave!: (value: SettingsResponse) => void;
    vi.mocked(settingsApi.saveSettings).mockImplementationOnce(() => new Promise((resolve) => { finishSave = resolve; }));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    vi.mocked(settingsApi.discoverModels).mockClear();

    const baseUrl = document.querySelector<HTMLInputElement>('input[aria-label^="Base URL for"]')!;
    const destination = "https://new-endpoint.example/v1";
    type(baseUrl, destination);
    await waitForSaveCall();
    buttonNamed("Refresh models").click();
    await flushUi();
    expect(settingsApi.discoverModels).not.toHaveBeenCalled();

    const answer = configuredProvider("stored");
    answer.providers.proxy.base_url = destination;
    finishSave(answer);
    await vi.waitFor(() => expect(settingsApi.discoverModels).toHaveBeenCalledWith("proxy", undefined, expect.objectContaining({ base_url: destination })));
  });

  it("refreshes discovery after rotating a credential under the same reference", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("stored"));
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [{ id: "existing", name: "Stored key", reference: "secret:existing", material_kind: "provider_key", owner_kind: "provider", backend_kind: "managed", scope_kind: "global", metadata: {}, details: {}, status: "active", created_at: "2026-01-01", updated_at: "2026-01-01" }], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
    const revision = writable(0);
    const revisionValue = fromStore(revision);
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "providers", get settingsRevision() { return revisionValue.current; } },
    });
    await flushUi();
    await openProvider();
    const note = () => document.querySelector(".listing-note")?.textContent ?? null;
    await vi.waitFor(() => expect(note()).toBe("The provider's listing names 1 model."));

    gatewayAnswers.listedCounts = { proxy: 1 };
    vi.mocked(settingsApi.discoverModels).mockResolvedValue({
      provider_id: "proxy", models: [{ id: "rotated", name: "Rotated" }, { id: "other", name: "Other" }],
    });
    type(document.querySelector<HTMLInputElement>('input[type="password"]')!, "replacement");
    await flushUi();
    await vi.waitFor(() => expect(settingsApi.discoverModels).toHaveBeenLastCalledWith("proxy", undefined, expect.objectContaining({ api_key_secret_ref: "secret:existing" })));
    // The count follows the gateway's saved listing, which the change
    // brings, not the answer to the read.
    await vi.waitFor(() => expect(note()).toBe("The provider's listing names 1 model."));
    const live = configuredProvider("stored");
    live.models["proxy/other"] = { provider_id: "proxy", model_id: "other", aliases: [], generation_preset: null, from_listing: true };
    live.listed_model_counts = { proxy: 2 };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
    revision.set(1);
    await vi.waitFor(() => expect(note()).toBe("The provider's listing names 2 models."));
  });

  it("holds a blank plugin endpoint while other settings save", async () => {
    const settings = configuredProvider();
    settings.providers.proxy = { ...settings.providers.proxy, protocol: "plugin", adapter: "catalogue-provider/catalogue" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    const tab = writable<"providers" | "tools">("providers");
    const currentTab = fromStore(tab);
    component = mount(SettingsPage, { target: document.body, props: { get tab() { return currentTab.current; } } });
    await flushUi();
    await openProvider();
    const baseUrl = document.querySelector<HTMLInputElement>('input[aria-label^="Base URL for"]')!;
    type(baseUrl, "");
    await flushUi();
    expect(baseUrl.getAttribute("aria-invalid")).toBe("true");

    tab.set("tools");
    await flushUi();
    type(document.querySelector<HTMLInputElement>('input[aria-label="Archive sessions after days"]')!, "9");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].providers.proxy.base_url).toBe(settings.providers.proxy.base_url);
    tab.set("providers");
    await flushUi();
    expect(document.querySelector<HTMLInputElement>('input[aria-label^="Base URL for"]')?.value).toBe("");
  });

  it("does not call an adapter missing when the installed plugins could not be listed", async () => {
    vi.mocked(pluginsApi.readPluginListing).mockRejectedValueOnce(new Error("503 Service Unavailable"));
    const settings = configuredProvider("stored");
    settings.providers.proxy = { ...settings.providers.proxy, protocol: "plugin", adapter: "catalogue-provider/catalogue" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const adapter = () => document.querySelector<HTMLSelectElement>("#provider-proxy-adapter")!;
    expect(adapter().selectedOptions[0].textContent).toBe("catalogue-provider/catalogue");
    expect(document.body.textContent).not.toContain("not installed");
    expect(document.body.textContent).toContain("Could not load installed plugins");
    vi.mocked(pluginsApi.readPluginListing).mockResolvedValue(listing([pluginWithProviders("catalogue-provider", ["catalogue"])]));
    buttonNamed("Reload").click();
    await flushUi();
    expect(adapter().selectedOptions[0].textContent).toBe("catalogue — catalogue-provider");
    expect(document.body.textContent).not.toContain("Could not load installed plugins");
  });

  it("keeps the chosen provider name through creation and autosave", async () => {
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    buttonContaining("Add provider").click(); await flushUi();
    buttonContaining("OpenAI compatible").click(); await flushUi();
    const name = document.querySelector<HTMLInputElement>("#compatible-name")!;
    name.value = "Homelab proxy"; name.dispatchEvent(new Event("input", { bubbles: true }));
    const url = document.querySelector<HTMLInputElement>("#compatible-base-url")!;
    url.value = "https://Proxy.Example/v1"; url.dispatchEvent(new Event("input", { bubbles: true })); await flushUi();
    buttonContaining("Add this provider").click(); await flushUi();
    expect(document.querySelector('section[aria-label="Provider homelab-proxy"] h2')?.textContent).toBe("Homelab proxy");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers["homelab-proxy"].display_name).toBe("Homelab proxy");
  });

  it("opens the page with every provider's section closed, an only provider's included, and asks for no listing", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("stored"));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    expect(providerHead("proxy").getAttribute("aria-expanded")).toBe("false");
    // The closed heading still says what the provider is and whether it has a key.
    expect(providerHead("proxy").textContent).toContain("Homelab proxy");
    expect(providerHead("proxy").textContent).toContain("1 model offered");
    expect(providerHead("proxy").textContent).toContain("Key saved");
    expect(document.querySelector('input[aria-label="API key for Homelab proxy"]')).toBeNull();
    expect(settingsApi.discoverModels).not.toHaveBeenCalled();

    // Opening the section is what asks for its listing.
    await openProvider();
    expect(vi.mocked(settingsApi.discoverModels).mock.calls[0]?.[0]).toBe("proxy");
  });

  it("opens a provider as it is added, and leaves each section as it was when another is opened or closed", async () => {
    const settings = configuredProvider("stored");
    settings.providers.second = { ...settings.providers.proxy, display_name: "Second proxy" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    expect(providerHead("proxy").getAttribute("aria-expanded")).toBe("false");
    expect(providerHead("second").getAttribute("aria-expanded")).toBe("false");

    buttonContaining("Add provider").click();
    await flushUi();
    buttonContaining("Use the Anthropic Messages API.").click();
    await flushUi();
    expect(providerHead("anthropic").getAttribute("aria-expanded")).toBe("true");
    expect(providerHead("proxy").getAttribute("aria-expanded")).toBe("false");

    // Opening another leaves the added one open, and closing that one
    // leaves the added one open still.
    await openProvider("second");
    expect(providerHead("second").getAttribute("aria-expanded")).toBe("true");
    expect(providerHead("anthropic").getAttribute("aria-expanded")).toBe("true");
    flushSync(() => providerHead("second").click());
    expect(providerHead("second").getAttribute("aria-expanded")).toBe("false");
    expect(providerHead("anthropic").getAttribute("aria-expanded")).toBe("true");
    expect(providerHead("proxy").getAttribute("aria-expanded")).toBe("false");
  });

  it("puts a hosted provider's address in view above its key, with nothing to unfold", async () => {
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    buttonContaining("Add provider").click();
    await flushUi();
    buttonContaining("Use the Anthropic Messages API.").click();
    await flushUi();
    const section = document.querySelector('section[aria-label="Provider anthropic"]')!;
    const address = section.querySelector<HTMLInputElement>('input[aria-label="Base URL for Anthropic"]')!;
    const key = section.querySelector<HTMLInputElement>('input[aria-label="API key for Anthropic"]')!;
    expect(address.closest("details")).toBeNull();
    expect(address.compareDocumentPosition(key) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(descriptionOf(address)).toContain("Leave empty to use the provider's own address.");
  });

  it("puts a missing environment variable at the key without claiming the provider refused it", async () => {
    const { ApiError } = await import("../api/error");
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("environment"));
    const cause = "Environment variable 'PROXY_KEY' is not set. No request was sent.";
    vi.mocked(settingsApi.discoverModels).mockRejectedValue(new ApiError(422, "provider_key_unavailable", cause));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const input = document.querySelector<HTMLInputElement>('input[aria-label="API key for Homelab proxy"]')!;
    expect(fieldError(input)?.textContent).toBe(cause);
    expect(input.getAttribute("aria-invalid")).toBe("true");
    expect(providerHead("proxy").textContent).toContain("Key unavailable");
    expect(document.body.textContent).not.toContain("refused this key");
  });

  it.each([
    ["stored", "key_refused", "Key refused"],
    ["none", "key_refused", "Key needed"],
    ["environment", "key_unavailable", "Key unavailable"],
    ["stored", "not_reached", "Cannot connect"],
  ] as const)("says of a closed provider with its key %s that it met %s, and opened says so where nothing newer is known", async (source, problem, status) => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue({ ...configuredProvider(source), provider_problems: { proxy: problem } });
    vi.mocked(settingsApi.discoverModels).mockReturnValue(new Promise(() => {}));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    const badge = () => providerHead("proxy").querySelector(".credential-status")!;
    expect(badge().textContent).toBe(status);
    expect(badge().classList.contains("set")).toBe(false);
    await openProvider();
    expect(badge().textContent).toBe(status);
  });

  it("takes a provider that lists its models as reached, and its key as refused until a message is answered", async () => {
    const settings = configuredProvider("stored");
    settings.providers.second = { ...settings.providers.proxy, display_name: "Second" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue({ ...settings, provider_problems: { proxy: "not_reached", second: "key_refused" } });
    vi.mocked(settingsApi.discoverModels).mockImplementation(async (id) => ({ provider_id: id, models: [] }));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider("proxy");
    await openProvider("second");
    await vi.waitFor(() => expect(providerHead("proxy").textContent).not.toContain("Cannot connect"));
    expect(providerHead("second").textContent).toContain("Key refused");
    expect(document.body.textContent).toContain("Second refused this key, so its models cannot be used.");
  });

  it("says in the heading and below it that a provider's server could not be reached", async () => {
    const { ApiError } = await import("../api/error");
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("stored"));
    const cause = "model discovery at https://proxy.example failed: nothing is listening at that address";
    vi.mocked(settingsApi.discoverModels).mockRejectedValue(new ApiError(502, "provider_unreachable", cause));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    expect(providerHead("proxy").querySelector(".credential-status")!.textContent).toBe("Cannot connect");
    expect(document.body.textContent).toContain(cause);
  });

  it("says at the key's field that the provider refused the key, beside no banner and no stored badge", async () => {
    const { ApiError } = await import("../api/error");
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("stored"));
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [{ id: "existing", name: "Homelab proxy API key", reference: "secret:existing", material_kind: "provider_key", owner_kind: "provider", backend_kind: "managed", scope_kind: "global", metadata: { provider_id: "proxy" }, details: {}, status: "active", created_at: "2026-01-01", updated_at: "2026-01-01" }], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
    vi.mocked(settingsApi.discoverModels).mockRejectedValue(new ApiError(502, "provider_refused_key", "https://proxy.example did not give its list of models: it refuses the key it was sent, or wants one and was sent none (HTTP 401 Unauthorized)"));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();

    const input = document.querySelector<HTMLInputElement>('input[aria-label="API key for Homelab proxy"]')!;
    expect(fieldError(input)?.textContent).toBe("Homelab proxy refused this key, so its models cannot be used. Paste a new key here to replace it.");
    expect(input.getAttribute("aria-invalid")).toBe("true");
    const badges = [...document.querySelectorAll(".credential-status")];
    expect(badges.map((badge) => badge.textContent)).toEqual(["Key refused", "Key refused"]);
    expect(badges.some((badge) => badge.classList.contains("set"))).toBe(false);
    expect(document.querySelector(".notice.error")).toBeNull();

    // A new key pasted in the same field is asked about afresh.
    vi.mocked(settingsApi.discoverModels).mockResolvedValue({ provider_id: "proxy", models: [] });
    type(input, "another-key");
    flushSync();
    expect(fieldError(input)).toBeNull();
    await waitForSaveCall();
    await vi.waitFor(() => expect(providerHead("proxy").textContent).toContain("Key stored"));
    expect(fieldError(input)).toBeNull();
  });

  it("keeps the key of a provider called good when only its listing is kept from the key", async () => {
    const { ApiError } = await import("../api/error");
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("stored"));
    const reason = "https://proxy.example does not let this key list its models (HTTP 403). The key may still run them: add the ones you use by their ids";
    vi.mocked(settingsApi.discoverModels).mockRejectedValue(new ApiError(502, "provider_error", reason));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    await vi.waitFor(() => expect(document.body.textContent).toContain(reason));
    const mark = providerHead("proxy").querySelector(".credential-status")!;
    expect(mark.textContent).toBe("Key saved");
    expect(mark.classList.contains("set")).toBe(true);
    expect(document.body.textContent).not.toContain("cannot be used");
    expect(document.body.textContent).not.toContain("Key refused");
  });

  it("says an address that wants a key asks for one, where the provider has none yet, and raises no error", async () => {
    const { ApiError } = await import("../api/error");
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider());
    vi.mocked(settingsApi.discoverModels).mockRejectedValue(new ApiError(502, "provider_refused_key", "https://proxy.example did not give its list of models"));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    expect(document.querySelector(".listing-note")?.textContent).toBe("This address asks for a key. Enter the API key and this provider's models are listed here.");
    expect(document.querySelector(".notice.error")).toBeNull();
    expect(providerHead("proxy").textContent).toContain("No key");
    expect(document.querySelector('[role="alert"]')).toBeNull();
  });

  it("speaks of no key where a provider without one could not be listed for another reason", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider());
    vi.mocked(settingsApi.discoverModels).mockRejectedValue(new Error("model discovery at https://proxy.example failed: the address did not answer"));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    expect(document.querySelector(".listing-note")?.textContent).toBe("Could not load models from this provider: model discovery at https://proxy.example failed: the address did not answer");
  });

  it("selects the provider a failure link names", async () => {
    const settings = configuredProvider();
    settings.providers.second = { ...settings.providers.proxy, display_name: "Second proxy" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers", provider: "second" } });
    await flushUi();
    const selected = document.querySelector('[data-provider-id="second"]');
    expect(selected).not.toBeNull();
    expect(vi.mocked(settingsApi.discoverModels).mock.calls[0]?.[0]).toBe("second");
  });

  it("starts a provider closed where it takes the name of the one a link opened", async () => {
    const refresh = await editingAcrossReadings("providers", configuredProvider(), { provider: "proxy" });
    expect(providerHead("proxy").getAttribute("aria-expanded")).toBe("true");
    await refresh(emptySettings());
    vi.mocked(settingsApi.discoverModels).mockClear();
    const live = configuredProvider();
    live.providers.proxy.base_url = "https://theirs.example";
    await refresh(live);
    expect(providerHead("proxy").getAttribute("aria-expanded")).toBe("false");
    expect(settingsApi.discoverModels).not.toHaveBeenCalled();
  });

  it("asks a provider for nothing when its sign-in is confirmed after the page is left", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(codexProviders());
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    const answer = Promise.withResolvers<Awaited<ReturnType<typeof settingsApi.fetchProviderSignIn>>>();
    vi.mocked(settingsApi.fetchProviderSignIn).mockReturnValue(answer.promise);
    await openProvider("codex");
    await unmount(component);
    component = undefined;
    vi.mocked(settingsApi.discoverModels).mockClear();
    answer.resolve({ status: "signed_in", account: { kind: "subscription", email: "person@example.com", plan: null } });
    await flushUi();
    expect(settingsApi.discoverModels).not.toHaveBeenCalled();
  });

  it("explains the empty state and each protocol choice", async () => {
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } }); await flushUi();
    expect(document.body.textContent).toContain("Swage needs a provider before it can answer a message: a service that runs models, such as OpenAI or Anthropic, or a server of your own. Add one, give it its key, and its models are ready to use.");
    buttonContaining("Add provider").click(); await flushUi();
    const kinds = document.querySelector('[role="group"][aria-label="Kind of provider"]')!;
    const options = [...kinds.querySelectorAll("li button")];
    expect(options).toHaveLength(8);
    for (const option of options) expect(option.querySelector(".kind-guidance")?.textContent?.length ?? 0).toBeGreaterThan(15);
    // Which of OpenAI's APIs an endpoint speaks is found out, not asked.
    expect(kinds.textContent).not.toContain("Responses");
    expect(kinds.textContent).not.toContain("Chat Completions");
  });

  it("warns on immediate reload and flushes provider edits on navigation", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider());
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } }); await flushUi();
    await openProvider();
    const input = document.querySelector<HTMLInputElement>('.provider-section input[type="text"]')!;
    input.value = "https://Changed.Example/v1"; input.dispatchEvent(new Event("input", { bubbles: true })); await flushUi();
    const event = new Event("beforeunload", { cancelable: true }); window.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(true);
    await unmount(component); component = undefined; await flushUi();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)?.[0].providers.proxy.base_url).toBe("https://Changed.Example/v1");
  });

  it("saves provider edits after switching settings tabs", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider());
    const page = createClassComponent({ component: SettingsPage, target: document.body, props: { tab: "providers" as "providers" | "agents" } });
    await flushUi();
    try {
      await openProvider();
      const input = document.querySelector<HTMLInputElement>('.provider-section input[type="text"]')!;
      input.value = "https://TabSwitch.Example/v1";
      input.dispatchEvent(new Event("input", { bubbles: true })); await flushUi();
      page.$set({ tab: "agents" }); await waitForSaveCall();
      expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)?.[0].providers.proxy.base_url).toBe("https://TabSwitch.Example/v1");
    } finally { page.$destroy(); }
  });

  it.each(["rejected", "in-flight"])("protects %s provider saves after switching tabs", async (state) => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider());
    if (state === "rejected") vi.mocked(settingsApi.saveSettings).mockRejectedValue(new Error("Save rejected"));
    else vi.mocked(settingsApi.saveSettings).mockImplementation(() => new Promise(() => {}));
    const page = createClassComponent({ component: SettingsPage, target: document.body, props: { tab: "providers" as "providers" | "agents" } });
    await flushUi();
    try {
      await openProvider();
      const input = document.querySelector<HTMLInputElement>('.provider-section input[type="text"]')!;
      input.value = "https://Unsaved.Example/v1";
      input.dispatchEvent(new Event("input", { bubbles: true }));
      await waitForSaveCall(); await flushUi();
      page.$set({ tab: "agents" }); await flushUi();
      const event = new Event("beforeunload", { cancelable: true });
      window.dispatchEvent(event);
      expect(event.defaultPrevented).toBe(true);
      expect(settingsApi.saveSettings).toHaveBeenCalledTimes(1);
    } finally { page.$destroy(); }
  });

  it("discovers models for a newly-added provider without saving first", async () => {
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "providers" },
    });
    await flushUi();

    buttonContaining("Add provider").click();
    await flushUi();
    buttonContaining("OpenAI compatible").click();
    await flushUi();
    type(document.querySelector<HTMLInputElement>("#compatible-name")!, "Local server");
    type(document.querySelector<HTMLInputElement>("#compatible-base-url")!, "http://127.0.0.1:8080/v1");
    await flushUi();
    buttonContaining("Add this provider").click();
    await flushUi();
    buttonNamed("Refresh models").click();
    await flushUi();

    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    expect(settingsApi.discoverModels).toHaveBeenCalledWith("local-server", undefined, {
      protocol: "openai",
      base_url: "http://127.0.0.1:8080/v1",
      api_key_secret_ref: null,
      api_key_env: null,
    });
    expect(document.body.textContent).not.toContain(
      "Save settings before discovering models for a new provider.",
    );
    expect(document.body.textContent).toContain("The provider's listing names 1 model.");
  });

  it("asks a hosted provider for its listing only once it has a key, and says so beside its models", async () => {
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "providers" },
    });
    await flushUi();

    buttonContaining("Add provider").click();
    await flushUi();
    buttonContaining("Use the Anthropic Messages API.").click();
    await flushUi();
    buttonNamed("Refresh models").click();
    await flushUi();

    expect(settingsApi.discoverModels).not.toHaveBeenCalled();
    const section = document.querySelector('section[aria-label="Provider anthropic"]')!;
    expect(section.querySelector(".listing-note")?.textContent).toBe("Enter the API key and this provider's models are listed here.");
  });

  it("reads a first provider's listing as soon as it is saved", async () => {
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "providers" },
    });
    await flushUi();

    buttonContaining("Add provider").click();
    await flushUi();
    buttonContaining("OpenRouter").click();
    await flushUi();
    expect(settingsApi.discoverModels).not.toHaveBeenCalled();
    await waitForSaveCall();

    await vi.waitFor(() => expect(settingsApi.discoverModels).toHaveBeenCalledWith(
      "openrouter",
      undefined,
      expect.objectContaining({ protocol: "openrouter", base_url: "https://openrouter.ai/api/v1" }),
    ));
  });

  it("adds Codex as the installed program, asking for a sign-in and no key", async () => {
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    buttonContaining("Add provider").click();
    await flushUi();
    buttonContaining("signed in to a ChatGPT account").click();
    await flushUi();
    await waitForSaveCall();

    const added = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers.codex;
    expect(added).toMatchObject({ protocol: "codex", command: "codex", base_url: null });
    expect(document.body.textContent).toContain("Uses a ChatGPT sign-in instead of an API key.");
    expect(document.querySelector('input[aria-label^="API key"]')).toBeNull();
  });

  it.each([
    { kind: "Google's Antigravity CLI", id: "antigravity", protocol: "antigravity", command: "agy", signIn: "agy login" },
    { kind: "Use a Claude subscription.", id: "claude-subscription", protocol: "claude-subscription", command: "claude", signIn: "claude auth login" },
  ])("adds $id as an installed program, saying what to run to sign in", async ({ kind, id, protocol, command, signIn }) => {
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_out", account: null });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    buttonContaining("Add provider").click();
    await flushUi();
    buttonContaining(kind).click();
    await flushUi();
    await waitForSaveCall();

    const added = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers[id];
    expect(added).toMatchObject({ protocol, command, base_url: null });
    const section = document.querySelector(`section[aria-label="Provider ${id}"]`)!;
    expect(section.querySelector(".sign-in-guidance code")?.textContent).toBe(signIn);
    expect(section.textContent).not.toContain("Sign in with browser");
    expect(section.querySelector('input[aria-label^="API key"]')).toBeNull();

    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_in", account: { kind: "subscription", email: "someone@example.com", plan: null } });
    buttonNamed("Check now").click();
    await flushUi();
    expect(section.textContent).toContain("Signed in as someone@example.com");
    expect(settingsApi.discoverModels).toHaveBeenCalledWith(id, undefined, undefined);

    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "not_on_plan", account: null });
    buttonNamed("Check now").click();
    await flushUi();
    expect(section.textContent).not.toContain("Signed in as");
    expect(section.querySelector(".credential-status")?.textContent).toBe("Not on a subscription");
    expect(section.querySelector(".sign-in-guidance")?.textContent).toContain("billed another way");
    expect(section.querySelector(".sign-in-guidance code")?.textContent).toBe(signIn);

    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValueOnce({ status: "signed_in", account: null });
    buttonNamed("Check now").click();
    await flushUi();
    vi.mocked(settingsApi.fetchProviderSignIn).mockRejectedValue(new Error("the program did not answer"));
    buttonNamed("Check now").click();
    await flushUi();
    expect(section.querySelector(".credential-status")?.textContent).toBe("Sign-in not checked");
  });

  it("asks every installed program where its sign-in stands, the providers not open included", async () => {
    const saved = structuredClone(await settingsApi.fetchSettings());
    const subscription = { ...Object.values(saved.providers)[0]!, base_url: null };
    saved.providers = {
      ...saved.providers,
      antigravity: { ...subscription, protocol: "antigravity" },
      "claude-subscription": { ...subscription, protocol: "claude-subscription" },
    };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(saved);
    vi.mocked(settingsApi.fetchProviderSignIn).mockImplementation(async (id) => {
      if (id === "claude-subscription") return { status: "signed_in", account: null };
      throw new Error("the program did not answer");
    });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await flushUi();

    const status = (id: string) => document.querySelector(`section[data-provider-id="${id}"] .credential-status`)?.textContent;
    // The first provider is the one open.
    expect(status("antigravity")).toBe("Sign-in not checked");
    expect(status("claude-subscription")).toBe("Signed in");
  });

  it("keeps the answer of the latest sign-in check when an earlier one fails after it", async () => {
    const saved = structuredClone(await settingsApi.fetchSettings());
    saved.providers = { antigravity: { ...Object.values(saved.providers)[0]!, base_url: null, protocol: "antigravity" } };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(saved);
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_out", account: null });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    await flushUi();

    let fail = (_: Error) => {};
    vi.mocked(settingsApi.fetchProviderSignIn).mockReturnValueOnce(new Promise((_, reject) => { fail = reject; }));
    buttonNamed("Check now").click();
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_in", account: null });
    buttonNamed("Check now").click();
    await flushUi();
    fail(new Error("the program did not answer"));
    await flushUi();
    expect(document.querySelector('section[data-provider-id="antigravity"] .credential-status')?.textContent).toBe("Signed in");
  });

  it("adds OpenRouter with its canonical base URL", async () => {
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "providers" },
    });
    await flushUi();

    buttonContaining("Add provider").click();
    await flushUi();
    buttonContaining("OpenRouter").click();
    await flushUi();
    await waitForSaveCall();

    expect(settingsApi.saveSettings).toHaveBeenCalledWith(
      expect.objectContaining({
        providers: expect.objectContaining({
          openrouter: expect.objectContaining({
            protocol: "openrouter",
            base_url: "https://openrouter.ai/api/v1",
          }),
        }),
      }),
    );
  });

  it("collapses provider sections", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue({
      ...emptySettings(),
      providers: {
        openai: {
          protocol: "openai",
          base_url: null,
          api_key_secret_ref: null,
          api_key_env: null,
          has_credential: false,
          api_key: "",
        },
      },
      default_provider: "openai",
    });
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "providers" },
    });
    await flushUi();
    await openProvider();

    expect(document.body.textContent).toContain("Base URL");

    // The whole provider header bar is the collapse trigger (UI audit f-22).
    const collapse = document.querySelector<HTMLButtonElement>(".provider-collapse");
    if (!collapse) throw new Error("Provider collapse trigger not found");
    expect(collapse.getAttribute("aria-expanded")).toBe("true");
    collapse.click();
    await flushUi();

    expect(document.body.textContent).not.toContain("Base URL");
    expect(collapse.getAttribute("aria-expanded")).toBe("false");
  });

  it("preserves a manual model draft while its provider is collapsed", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue({
      ...emptySettings(),
      providers: {
        openai: {
          protocol: "openai",
          base_url: null,
          api_key_secret_ref: null,
          api_key_env: null,
          has_credential: false,
          api_key: "",
        },
      },
      default_provider: "openai",
    });
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "providers" },
    });
    await flushUi();
    await openProvider();

    const draft = document.querySelector<HTMLInputElement>('input[aria-label="Add model by id for OpenAI"]');
    const collapse = document.querySelector<HTMLButtonElement>(".provider-collapse");
    if (!draft || !collapse) throw new Error("Provider model draft controls not found");
    draft.value = "half-typed-model";
    draft.dispatchEvent(new Event("input", { bubbles: true }));
    collapse.click();
    await flushUi();
    collapse.click();
    await flushUi();

    expect(document.querySelector<HTMLInputElement>('input[aria-label="Add model by id for OpenAI"]')?.value).toBe(
      "half-typed-model",
    );
  });

  it("keeps a locally refused address across navigation until it is corrected", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider());
    const active = writable(true);
    const route = fromStore(active);
    let retained = false;
    component = mount(SettingsPage, {
      target: document.body,
      props: {
        tab: "providers",
        get active() { return route.current; },
        get retainDraft() { return retained; },
        set retainDraft(value: boolean) { retained = value; },
      },
    });
    await flushUi();
    await openProvider();
    const address = () => document.querySelector<HTMLInputElement>('input[aria-label^="Base URL for"]')!;
    const original = address().value;
    type(address(), "not-a-url");
    flushSync(() => active.set(false));
    expect(retained).toBe(true);
    const event = new Event("beforeunload", { cancelable: true });
    window.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(true);
    flushSync(() => active.set(true));
    await flushUi();
    expect(address().value).toBe("not-a-url");
    expect(fieldError(address())?.textContent).toContain("must start with http");
    type(address(), original);
    flushSync(() => active.set(false));
    expect(retained).toBe(false);
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
  });

  it("counts a refused provider base URL as not saved", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider());
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    expect(saveState()).toBe("All changes saved");
    const url = document.querySelector<HTMLInputElement>('input[aria-label^="Base URL for"]')!;
    url.value = "not-a-url";
    url.dispatchEvent(new Event("input", { bubbles: true }));
    await new Promise((resolve) => setTimeout(resolve, 850));
    await flushUi();
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    expect(fieldError(url)?.textContent).toContain("must start with http");
    expect(saveState()).toBe("Changes not saved yet");
    url.value = "http://127.0.0.1:9000/v1";
    url.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(Object.values(payload.providers)[0].base_url).toBe("http://127.0.0.1:9000/v1");
  });
});
