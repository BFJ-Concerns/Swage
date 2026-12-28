// @vitest-environment jsdom
import { savedInstallSecurity, securityRequestOrder } from "../stores/install-security";
import type { ModelAnswer } from "../protocol/ModelAnswer";
import type { ModelAnswers } from "../protocol/ModelAnswers";
import type { ModelCheckResponse } from "../protocol/ModelCheckResponse";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { buttonContaining } from "./fixtures/buttons";
import { flushSync, mount, unmount } from "svelte";
import { compile } from "svelte/compiler";
import defaultModelSource from "../components/settings/ProviderDefaultModel.svelte?raw";
import modelManagementSource from "../components/settings/ProviderModelManagement.svelte?raw";
import { createClassComponent } from "svelte/legacy";
import { fromStore, writable } from "svelte/store";

import { parseRoute } from "../router";
import { emptySettings } from "./fixtures/settings";
import SettingsPage from "../components/SettingsPage.svelte";
import type { SecuritySettingsResponse } from "../protocol/SecuritySettingsResponse";
import type { Topic } from "../types";
import type { SettingsPayload, SettingsResponse } from "../types";

import * as agentDefinitionsApi from "../api/agent-definitions";
import * as operatorApi from "../api/operator";
import * as topicsApi from "../api/topics";
import * as surfaceApi from "../api/work-surface";
import * as generated from "../protocol/client";
import * as settingsApi from "../api/settings";
import * as skillsApi from "../api/skills";
import * as workflowApi from "../api/workflows";
import * as pluginsApi from "../api/plugins";
import type { PluginListResponse } from "../protocol/PluginListResponse";
import type { PluginSummary } from "../protocol/PluginSummary";
import type { ProviderCallPlacement } from "../protocol/ProviderCallPlacement";

const protocolDefaults = {
  accepts_supplied_reasoning: { answer: false, grounds: "the protocol's grounds for supplied reasoning" },
  drops_earlier_reasoning: { answer: true, grounds: "the protocol's grounds for earlier reasoning" },
  effort_change_costs_cache: {},
  carries_images: true,
  reads_images: { answer: true, grounds: "the protocol's grounds for images" },
  supports_tools: { answer: true, grounds: "the protocol's grounds for tools" },
  carries_effort_parameters: true,
};

vi.mock("../api/settings", () => ({
  describeProviderCapabilities: vi.fn(async (request: { protocol: string; models?: Record<string, unknown> }) => ({
    sends_earlier_reasoning: request.protocol !== "plugin" && request.protocol !== "codex",
    effort_choices: {},
    accepts_supplied_reasoning: { answer: request.protocol === "openai", grounds: "the protocol's grounds for supplied reasoning" },
    drops_earlier_reasoning: { answer: request.protocol !== "anthropic", grounds: "the protocol's grounds for earlier reasoning" },
    effort_change_costs_cache: Object.fromEntries(Object.keys(request.models ?? {}).map((key) => [
      key, { answer: request.protocol === "anthropic", grounds: "the protocol's grounds for the cache" },
    ])),
    carries_images: request.protocol !== "plugin" && request.protocol !== "codex",
    reads_images: { answer: request.protocol !== "plugin" && request.protocol !== "codex", grounds: "the protocol's grounds for images" },
    supports_tools: { answer: true, grounds: "the protocol's grounds for tools" },
    carries_effort_parameters: request.protocol === "openai" || request.protocol === "openrouter",
  })),
  fetchInstallSecuritySettings: vi.fn(),
  saveInstallSecuritySettings: vi.fn(),
  discoverModels: vi.fn(),
  fetchProviderSecrets: vi.fn(async () => ({ secrets: [] })),
  fetchProviderSignIn: vi.fn(async () => ({ status: "signed_out", account: null })),
  startProviderSignIn: vi.fn(),
  signOutProvider: vi.fn(),
  fetchSettings: vi.fn(),
  fetchSettingsChoices: vi.fn(),
  fetchProviderWrappers: vi.fn(async () => ({ file: "", saved: [], restart_required: false, offered: [] })),
  saveProviderWrappers: vi.fn(),
  restartGateway: vi.fn(),
  saveSettings: vi.fn(),
  trustServiceAddress: vi.fn(),
  checkProviderModel: vi.fn(),
}));

// The gateway's answers for one row: the protocol's own, but for those given.
function answersOf(given: Partial<ModelAnswers>): ModelAnswers {
  const byDefault: ModelAnswer = { answer: true, source: "protocol_default", why: "The default for its provider's protocol." };
  return {
    accepts_supplied_reasoning: byDefault, drops_earlier_reasoning: byDefault,
    reads_images: byDefault, supports_tools: byDefault, effort_change_costs_cache: byDefault, ...given,
  };
}

vi.mock("../api/agent-definitions", () => ({
  agentCatalogue: vi.fn(),
  listEffectiveAgentDefinitions: vi.fn(async () => []),
  globalAgentDefinitions: vi.fn(),
}));

vi.mock("../api/skills", () => ({
  listEverySkill: vi.fn(),
}));

vi.mock("../api/workflows", () => ({
  checkSpeechModel: vi.fn(),
  downloadRecoveryExport: vi.fn(),
  captureRecoveryExport: vi.fn(),
  listRecoveryExports: vi.fn(),
}));

vi.mock("../api/plugins", () => ({
  listPlugins: vi.fn(async () => []),
  readPluginListing: vi.fn(async () => ({ plugins: [], provider_calls: { file: "", wrappers: [] } })),
  getPluginSettingsSection: vi.fn(async () => ({ revision: 1, values: { mode: "normal" }, overridden: false })),
}));

type MountedComponent = ReturnType<typeof mount>;

async function flushUi(): Promise<void> {
  for (let attempt = 0; attempt < 12; attempt += 1) {
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

// Autosave runs on the page's own debounce, against the real clock. The wait
// below bounds a save that never comes, not how quickly one comes: a loaded
// machine can stall these tests for seconds, so the bound and the file's
// test timeout are generous.
vi.setConfig({ testTimeout: 30_000 });

async function waitForSaveCall(): Promise<void> {
  const deadline = Date.now() + 15_000;
  while (Date.now() < deadline) {
    await flushUi();
    if (vi.mocked(settingsApi.saveSettings).mock.calls.length > 0) return;
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
  throw new Error("Timed out waiting for settings autosave.");
}

// Every provider's section starts closed. A test that works inside one opens
// it first: the provider named, else the default provider, else the first.
async function openProvider(id?: string): Promise<void> {
  const settings = await vi.mocked(settingsApi.fetchSettings).mock.results.at(-1)?.value as SettingsResponse;
  const wanted = id ?? (settings.default_provider || Object.keys(settings.providers).sort()[0]);
  const head = Array.from(document.querySelectorAll<HTMLElement>("[data-provider-id]"))
    .find((section) => section.dataset.providerId === wanted)
    ?.querySelector<HTMLButtonElement>("button.provider-collapse");
  if (!head) throw new Error(`No section for provider ${wanted}\n${document.body.textContent ?? ""}`);
  if (head.getAttribute("aria-expanded") !== "true") flushSync(() => head.click());
  await flushUi();
}


function buttonNamed(name: string): HTMLButtonElement {
  const button = Array.from(document.querySelectorAll("button")).find(
    (candidate) => candidate.textContent?.trim() === name,
  );
  if (!button) throw new Error(`Button not found: ${name}\n${document.body.textContent ?? ""}`);
  return button as HTMLButtonElement;
}

// An installed plugin declaring the model provider adapters named.
function pluginWithProviders(name: string, providers: string[], sharedLocations: string[] = []): PluginSummary {
  return {
    name,
    description: "",
    version: "1",
    revision: 1,
    provides: { tools: [], providers },
    placements: [],
    grants: [],
    secrets: [],
    variant_of: sharedLocations,
    provenance: "installed",
    revisions: [],
    enabled_for_install: true,
    enabled_topics: [],
    disabled_topics: [],
    service: { state: "serving" },
    profile: "isolate",
    sessions: [],
  };
}

// One reading of the installed plugins, with what stands around provider calls.
function listing(plugins: PluginSummary[], providerCalls: ProviderCallPlacement = { file: "", wrappers: [] }): PluginListResponse {
  return { plugins, provider_calls: providerCalls };
}

function choose(select: HTMLSelectElement, value: string): void {
  select.value = value;
  select.dispatchEvent(new Event("change", { bubbles: true }));
}

// Type a value into a field. A number field, or one that finds a choice, is
// then left, as by Tab, which is when the page takes what was typed into it.
function type(input: HTMLInputElement, value: string): void {
  keyIn(input, value);
  if (input.type === "number" || input.role === "combobox") input.dispatchEvent(new Event("change", { bubbles: true }));
}

// The field that finds a choice for the setting named.
function finder(label: string): HTMLInputElement {
  const field = document.querySelector<HTMLInputElement>(`input[role="combobox"][aria-label="${label}"]`);
  if (!field) throw new Error(`No field finds a choice for ${label}\n${document.body.textContent ?? ""}`);
  return field;
}

// Type into a field that finds a choice and take what its list marks: the
// best match, or what was typed where nothing offered matches.
function pick(label: string, typed: string): void {
  const field = finder(label);
  keyIn(field, typed);
  flushSync();
  field.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
  flushSync();
}

function renameBundle(from: string, to: string): void {
  const field = document.querySelector<HTMLInputElement>(`input[aria-label="Name of the bundle ${from}"]`)!;
  field.value = to;
  field.dispatchEvent(new Event("change", { bubbles: true }));
  flushSync();
}

// Start a tool bundle under the name given.
function addBundle(name: string): void {
  keyIn(document.querySelector<HTMLInputElement>('input[aria-label="Name for a new bundle"]')!, name);
  flushSync();
  buttonNamed("Add bundle").click();
  flushSync();
}

// Type into a field and stay in it.
function keyIn(input: HTMLInputElement, value: string): void {
  input.value = value;
  input.dispatchEvent(new Event("input", { bubbles: true }));
}

// A model's own settings stay closed until its row's disclosure opens them.
function openModelSettings(key: string): void {
  const disclosure = document.querySelector<HTMLButtonElement>(`button[aria-label="Settings for ${key}"]`);
  if (!disclosure) throw new Error(`No settings disclosure for ${key}\n${document.body.textContent ?? ""}`);
  if (disclosure.getAttribute("aria-expanded") !== "true") flushSync(() => disclosure.click());
}

// One of a model's settings, opened from its row.
function modelSetting(key: string, label: string): HTMLSelectElement {
  openModelSettings(key);
  return document.querySelector<HTMLSelectElement>(`select[aria-label="${label} for ${key}"]`)!;
}

// The switch that offers a model wherever a model is chosen.
function offerSwitch(key: string): HTMLButtonElement | null {
  return document.querySelector<HTMLButtonElement>(`button[role="switch"][aria-label="Offer ${key}"]`);
}

// A button by its full accessible name, where the words it shows are not the whole of it.
function buttonLabelled(name: string): HTMLButtonElement {
  const button = document.querySelector<HTMLButtonElement>(`button[aria-label="${name}"]`);
  if (!button) throw new Error(`Button not found: ${name}\n${document.body.textContent ?? ""}`);
  return button;
}

// One of the two buttons that switch a provider's models together, by its full name.
function switchTogether(name: string): HTMLButtonElement {
  return buttonLabelled(name);
}

// What the page says of whether its changes are saved.
function saveState(): string | undefined {
  return document.querySelector('.save-dock [role="status"]')?.textContent?.trim();
}

// The refusal a control names among its descriptions, said beside it.
function fieldError(control: Element): HTMLElement | null {
  return (control.getAttribute("aria-describedby") ?? "").split(/\s+/).filter(Boolean)
    .map((id) => document.getElementById(id))
    .find((element) => element?.getAttribute("role") === "alert") ?? null;
}

// The text a control names as its description.
function descriptionOf(control: Element): string {
  return (control.getAttribute("aria-describedby") ?? "").split(/\s+/).filter(Boolean)
    .map((id) => document.getElementById(id)?.textContent ?? "").join(" ");
}

// The topic of the session in view, as the shell passes it to Settings.
const selectedTopic = [{ id: "selected-topic", name: "Selected topic" }] as unknown as Topic[];

describe("SettingsPage", () => {
  let component: MountedComponent | undefined;
  // What the mocked gateway's save answers of each provider's saved listing.
  let listedCountsAfterSave: Record<string, number> = {};

  beforeEach(() => {
    listedCountsAfterSave = {};
    window.localStorage.clear();
    vi.mocked(pluginsApi.listPlugins).mockReset().mockResolvedValue([]);
    vi.mocked(pluginsApi.readPluginListing).mockReset().mockResolvedValue(listing([]));
    vi.mocked(settingsApi.fetchProviderSecrets).mockReset().mockResolvedValue({ secrets: [], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(emptySettings());
    vi.mocked(settingsApi.fetchProviderSignIn).mockReset().mockResolvedValue({ status: "signed_out", account: null });
    vi.mocked(settingsApi.fetchSettingsChoices).mockReset().mockResolvedValue({ catalogues: [] });
    vi.mocked(settingsApi.saveSettings).mockImplementation(async (payload: SettingsPayload) => {
      // As the gateway does, keep each section the save does not name.
      const held = [settingsApi.fetchSettings, settingsApi.saveSettings]
        .flatMap((call) => vi.mocked(call as () => Promise<SettingsResponse>).mock.settledResults)
        .findLast(({ type }) => type === "fulfilled")?.value as SettingsResponse | undefined ?? emptySettings();
      return {
      revision: emptySettings().revision,
      providers: Object.fromEntries(Object.entries(payload.providers).map(([id, { api_key, ...provider }]) => [id, {
        ...provider,
        program_setup: provider.program_setup ?? false,
        api_key_secret_ref: provider.api_key_secret_ref ?? (api_key ? `secret://managed/${id}` : null),
        has_credential: Boolean(provider.api_key_secret_ref || provider.api_key_env || api_key),
      }])),
      default_provider: payload.default_provider,
      models: payload.models,
      model_effort_choices: {},
      default_model: payload.default_model,
      default_model_automatic: payload.default_model_automatic ?? false,
      listed_model_counts: listedCountsAfterSave,
      generation_presets: payload.generation_presets,
      tools: { ...held.tools, ...payload.tools },
      hitl: payload.hitl ?? held.hitl,
      sandbox: emptySettings().sandbox,
      connections: payload.connections ?? held.connections,
      context: payload.context ?? held.context,
      pricing: payload.pricing ?? held.pricing,
      observability: payload.observability ?? held.observability,
      communication: payload.communication ?? held.communication,
      display: payload.display ?? held.display,
      sessions: payload.sessions ?? held.sessions,
      memory: payload.memory ?? held.memory,
      judge: payload.judge ?? held.judge,
      attachments: payload.attachments ?? held.attachments,
      logins: payload.logins ?? held.logins,
      voice: payload.voice ?? held.voice,
      restart_required: true,
      can_restart: false,
    };
    });
    vi.mocked(settingsApi.discoverModels).mockResolvedValue({
      provider_id: "openai",
      models: [{ id: "gpt-4.1-mini", name: "gpt-4.1-mini" }],
    });
    vi.mocked(agentDefinitionsApi.globalAgentDefinitions).mockResolvedValue({ definitions: [] });
    vi.mocked(agentDefinitionsApi.agentCatalogue).mockResolvedValue({ definitions: [], default_agent: null });
    vi.mocked(skillsApi.listEverySkill).mockResolvedValue([]);
    vi.mocked(workflowApi.listRecoveryExports).mockResolvedValue({ exports: [] });
    vi.mocked(workflowApi.captureRecoveryExport).mockResolvedValue({
      id: "export-1", created_at: "2026-12-20T12:00:00Z", size_bytes: 10, topics: 1, workspaces: 0,
      sessions: 0, secrets: 0, channel_links: 0, devices: 0, schedules: 0,
    });
    vi.mocked(workflowApi.downloadRecoveryExport).mockResolvedValue({});
  });

  afterEach(() => {
    savedInstallSecurity.set(null);
    if (component) unmount(component);
    component = undefined;
    document.body.innerHTML = "";
    vi.clearAllMocks();
    vi.useRealTimers();
  });

  it("distinguishes an unsaved login from settings saved automatically", async () => {
    const channel = vi.spyOn(surfaceApi, "openSharedWorkSurfaceChannel").mockReturnValue({
      onSignal() {}, onReconnect() {}, close() {},
    });
    const topics = vi.spyOn(topicsApi, "listTopics").mockResolvedValue([]);
    const schedules = vi.spyOn(operatorApi, "listSchedules").mockResolvedValue({ schedules: [] });
    const requests = vi.spyOn(generated, "listLoginRequests").mockResolvedValue({ requests: [] });
    const secrets = vi.spyOn(generated, "listSecrets").mockResolvedValue({
      secrets: [], problems: [], managed_backend: { status: "ready", detail: "", key_source: null },
    });
    try {
      const tab = fromStore(writable<"logins" | "voice">("logins"));
      const active = fromStore(writable(true));
      let retained = false;
      component = mount(SettingsPage, {
        target: document.body,
        props: {
          get tab() { return tab.current; },
          get active() { return active.current; },
          get retainDraft() { return retained; },
          set retainDraft(value: boolean) { retained = value; },
        },
      });
      await flushUi();
      expect(saveState()).toBe("Settings saved");
      flushSync(() => buttonNamed("Add a login").click());
      const password = document.querySelector<HTMLInputElement>('input[type="password"]')!;
      password.value = "draft";
      password.dispatchEvent(new Event("input", { bubbles: true }));
      await flushUi();
      expect(saveState()).toBe("Login changes not saved");
      expect(document.body.textContent).not.toContain("All changes saved");
      const event = new Event("beforeunload", { cancelable: true });
      window.dispatchEvent(event);
      expect(event.defaultPrevented).toBe(true);
      expect(settingsApi.saveSettings).not.toHaveBeenCalled();
      // Another page of Settings, and another place in the app, leave it be.
      tab.current = "voice";
      await flushUi();
      expect(document.querySelector("h1")!.textContent).toBe("Voice");
      expect(document.body.textContent).toContain("Login changes on the Logins page not saved");
      expect(password.closest("[hidden]")).not.toBeNull();
      active.current = false;
      await flushUi();
      expect(retained).toBe(true);
      active.current = true;
      tab.current = "logins";
      await flushUi();
      const kept = document.querySelector<HTMLInputElement>('input[type="password"]')!;
      expect(kept).toBe(password);
      expect(kept.value).toBe("draft");
      expect(kept.closest("[hidden]")).toBeNull();
      buttonNamed("Cancel").click();
      await flushUi();
      expect(saveState()).toBe("Settings saved");
    } finally {
      for (const spy of [channel, topics, schedules, requests, secrets]) spy.mockRestore();
    }
  });

  it.each(["providers", "generation", "tools", "voice"] as const)(
    "shows quiet transient new-turn feedback after saving %s", async (tab) => {
      vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider());
      const save = vi.mocked(settingsApi.saveSettings).getMockImplementation()!;
      vi.mocked(settingsApi.saveSettings).mockImplementation(async (payload) => ({
        ...await save(payload), restart_required: false, can_restart: true,
      }));
      component = mount(SettingsPage, { target: document.body, props: { tab } });
      await flushUi();
      if (tab === "providers") await openProvider();
      vi.useFakeTimers();
      flushSync(() => {
        if (tab === "providers") {
          const input = document.querySelector<HTMLInputElement>('input[placeholder="model-id"]')!;
          input.value = "added-model";
          input.dispatchEvent(new Event("input", { bubbles: true }));
        } else if (tab === "tools") {
          type(document.querySelector<HTMLInputElement>('input[aria-label="Approval timeout"]')!, "301");
        } else if (tab === "voice") {
          type(document.querySelector<HTMLInputElement>('input[aria-label="Transcription model"]')!, "transcribe");
        }
      });
      if (tab === "providers") flushSync(() => buttonNamed("Add model").click());
      if (tab === "generation") flushSync(() => buttonNamed("+ New").click());
      await vi.advanceTimersByTimeAsync(700);
      expect(settingsApi.saveSettings).toHaveBeenCalledTimes(1);
      const notice = document.querySelector(".notice");
      expect.soft(notice?.textContent?.trim()).toBe("Saved. Changes apply to new turns.");
      expect.soft(notice?.getAttribute("role")).toBe("status");
      expect.soft(notice?.querySelector("button")).toBeNull();
      await vi.advanceTimersByTimeAsync(5000);
      expect(document.querySelector(".notice")).toBeNull();
    },
  );

  it("saves a new generation preset once when the gateway answers its fields in another order", async () => {
    const save = vi.mocked(settingsApi.saveSettings).getMockImplementation()!;
    vi.mocked(settingsApi.saveSettings).mockImplementation(async (payload) => {
      const answer = await save(payload);
      // The gateway serialises a preset's fields in its own declared order.
      answer.generation_presets = Object.fromEntries(Object.entries(answer.generation_presets).map(([id, preset]) => [id, {
        max_tokens: preset.max_tokens ?? null,
        temperature: preset.temperature ?? null,
        stop_sequences: preset.stop_sequences ?? [],
        ...(preset.metadata === undefined ? {} : { metadata: preset.metadata }),
      }]));
      return answer;
    });
    component = mount(SettingsPage, { target: document.body, props: { tab: "generation" } });
    await flushUi();
    vi.useFakeTimers();
    flushSync(() => buttonNamed("+ New").click());
    await vi.advanceTimersByTimeAsync(5000);
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(1);
  });

  it("takes up an externally added provider and its default model before the next save", async () => {
    const initial = emptySettings();
    vi.mocked(settingsApi.fetchSettings).mockResolvedValueOnce(initial);
    const revision = writable(0);
    const revisionValue = fromStore(revision);
    component = mount(SettingsPage, {
      target: document.body, props: { get settingsRevision() { return revisionValue.current; } },
    });
    await vi.waitFor(() => expect(document.body.textContent).toContain("Add provider"));
    const live = emptySettings();
    live.providers.remote = {
      display_name: "Remote gateway", protocol: "openai", base_url: "https://example.test/v1",
      has_credential: false,
    };
    live.models.remote = { provider_id: "remote", model_id: "fast", aliases: [], generation_preset: null };
    live.default_provider = "remote";
    live.default_model = "remote";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
    revision.set(1);
    await vi.waitFor(() => expect(document.body.textContent).toContain("Remote gateway"));
    expect(vi.mocked(settingsApi.saveSettings)).not.toHaveBeenCalled();

    // A provider added elsewhere was not added on this visit: it starts closed.
    await openProvider("remote");
    flushSync(() => buttonNamed("Remove this provider…").click());
    document.querySelector<HTMLButtonElement>('[aria-label="Remove provider Remote gateway"]')!.click();
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls[0]![0];
    expect(sent.model_baseline?.providers.remote?.base_url).toBe("https://example.test/v1");
    expect(sent.default_provider).toBe("");
    expect(sent.providers.remote).toBeUndefined();
  });

  it("takes up a generation preset a model saved elsewhere uses, and sends it back with the next save", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValueOnce(configuredProvider());
    const revision = writable(0);
    const revisionValue = fromStore(revision);
    component = mount(SettingsPage, {
      target: document.body, props: { get settingsRevision() { return revisionValue.current; } },
    });
    await vi.waitFor(() => expect(document.body.textContent).toContain("Homelab proxy"));
    const live = configuredProvider();
    live.generation_presets.careful = { max_tokens: null, temperature: 0.2 };
    live.models["proxy:MixedCase-Model"].generation_preset = "careful";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
    revision.set(1);
    await flushUi();
    await openProvider();

    vi.useFakeTimers();
    flushSync(() => {
      const input = document.querySelector<HTMLInputElement>('input[placeholder="model-id"]')!;
      input.value = "added-model";
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() => buttonNamed("Add model").click());
    await vi.advanceTimersByTimeAsync(700);
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls[0]![0];
    expect(sent.generation_presets.careful).toBeDefined();
    expect(sent.models["proxy:MixedCase-Model"].generation_preset).toBe("careful");
    expect(sent.model_baseline?.generation_presets.careful).toBeDefined();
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

  function configuredProvider(source: "environment" | "stored" | "none" = "none"): SettingsResponse {
    const settings = emptySettings();
    settings.providers.proxy = { protocol: "openai", display_name: "Homelab proxy", base_url: "https://Proxy.Example/v1", api_key_secret_ref: source === "stored" ? "secret:existing" : null, api_key_env: source === "environment" ? "PROXY_KEY" : null, has_credential: source !== "none" };
    settings.models["proxy:MixedCase-Model"] = { provider_id: "proxy", model_id: "MixedCase-Model", aliases: [], generation_preset: null };
    settings.default_model = "proxy:MixedCase-Model";
    settings.default_provider = "proxy";
    if (source === "stored") settings.listed_model_counts = { proxy: 1 };
    return settings;
  }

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

  it("offers the model's reported effort levels and saves the selected level", async () => {
    const settings = configuredProvider();
    const model = "proxy:MixedCase-Model";
    settings.model_effort_choices[model] = { levels: ["low", "high", "xhigh"], served_default: "xhigh" };
    settings.models[model].default_effort = "max";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const select = modelSetting(model, "Default effort");
    expect(Array.from(select.options).filter(option => !option.disabled).map(option => option.textContent))
      .toEqual(["Model default", "Low", "High", "Extra high"]);
    expect(select.selectedOptions[0].textContent).toBe("Maximum (unavailable)");
    expect(select.parentElement?.textContent).toContain("Swage sends Extra high instead.");
    choose(select, "xhigh");
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0];
    expect(sent.models[model].default_effort).toBe("xhigh");
    expect(sent).not.toHaveProperty("model_effort_choices");
  });

  it("asks of a model with an effort control whether a change of effort loses its provider's cache, and saves the answer", async () => {
    const settings = configuredProvider("stored");
    const model = "proxy:MixedCase-Model";
    settings.model_effort_choices[model] = { levels: ["low", "high"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const cache = modelSetting(model, "Prompt cache after an effort change");
    await vi.waitFor(() => expect(cache.options[0].textContent).toBe("Protocol default (Kept)"));
    expect(descriptionOf(cache)).toContain("the protocol's grounds for the cache");
    choose(cache, "true");
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models[model];
    expect(sent.capabilities).toMatchObject({ effort_change_costs_cache: true });
  });

  it("names the listing's word on the cache as a row's inherited answer", async () => {
    const settings = configuredProvider("stored");
    const model = "proxy:MixedCase-Model";
    settings.model_effort_choices[model] = { levels: ["low", "high"] };
    settings.models[model].listed = { effort_change_costs_cache: true };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const cache = modelSetting(model, "Prompt cache after an effort change");
    await vi.waitFor(() => expect(cache.options[0].textContent).toBe("From listing (Lost)"));
  });

  it("does not ask about the cache of a model that takes no effort setting", async () => {
    const settings = configuredProvider("stored");
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    expect(modelSetting("proxy:MixedCase-Model", "Prompt cache after an effort change")).toBeNull();
  });

  it("explains Google's zero budget and keeps permission to turn reasoning off separate", async () => {
    const settings = configuredProvider("stored");
    const key = "proxy:MixedCase-Model";
    settings.providers.proxy.protocol = "google";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    openModelSettings(key);
    buttonNamed("Change supported effort").click();
    await flushUi();
    choose(modelSetting(key, "Reasoning control"), "budget");
    await flushUi();
    const [minimum, maximum] = document.querySelectorAll<HTMLInputElement>('.effort-control input[type="number"]');
    type(minimum, "0");
    type(maximum, "24576");
    await flushUi();
    expect(document.body.textContent).toContain("Swage uses only positive budgets for reasoning levels.");
    buttonNamed("Apply effort control").click();
    await waitForSaveCall();
    const saved = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models[key];
    expect(saved.capabilities?.effort).toEqual({
      control: "budget", min_tokens: 0, max_tokens: 24576, can_disable: false,
    });
  });

  it("offers only Off and the model default when the listing names no On mode", async () => {
    const settings = configuredProvider("stored");
    const key = "proxy:MixedCase-Model";
    settings.providers.proxy.protocol = "anthropic";
    settings.models[key].found = answersOf({
      effort: { answer: { control: "off_only" }, source: "listing", why: "Listed" },
    });
    settings.model_effort_choices[key] = { levels: ["off"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    expect(document.querySelector(".model-facts")!.textContent).toContain("Can switch off only (From listing)");
    const select = modelSetting(key, "Default effort");
    expect([...select.options].map(option => option.textContent)).toEqual(["Model default", "Off"]);
    choose(select, "off");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models[key].default_effort).toBe("off");
  });

  it("can override a named control with Off only and clears a conflicting default", async () => {
    const settings = configuredProvider("stored");
    const key = "proxy:MixedCase-Model";
    settings.providers.proxy.protocol = "anthropic";
    settings.models[key].default_effort = "high";
    settings.model_effort_choices[key] = { levels: ["high"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    openModelSettings(key);
    buttonNamed("Change supported effort").click();
    await flushUi();
    const control = modelSetting(key, "Reasoning control");
    expect([...control.options].map(option => option.value)).not.toContain("switch");
    choose(control, "off_only");
    await flushUi();
    expect(document.body.textContent).toContain("Applying this clears the saved default effort.");
    buttonNamed("Apply effort control").click();
    await waitForSaveCall();
    const saved = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models[key];
    expect(saved.capabilities?.effort).toEqual({ control: "off_only" });
    expect(saved.default_effort).toBeFalsy();
  });

  it("offers a reasoning switch as off and on, and keeps a level saved for on", async () => {
    const settings = configuredProvider();
    const model = "proxy:MixedCase-Model";
    settings.model_effort_choices[model] = { levels: ["off"], switch_on: "medium" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const select = () => modelSetting(model, "Default effort");
    expect(Array.from(select().options).map(option => option.textContent)).toEqual(["Model default", "Off", "On"]);
    choose(select(), "medium");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models[model].default_effort).toBe("medium");
  });

  it("shows a level saved on a reasoning switch as on, not unavailable", async () => {
    const settings = configuredProvider();
    const model = "proxy:MixedCase-Model";
    settings.model_effort_choices[model] = { levels: ["off"], switch_on: "medium" };
    settings.models[model].default_effort = "high";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const select = modelSetting(model, "Default effort");
    expect(Array.from(select.options).map(option => option.textContent)).toEqual(["Model default", "Off", "On"]);
    expect(select.value).toBe("high");
    expect(select.selectedOptions[0].textContent).toBe("On");
  });

  it("names a reasoning switch's listed default as off or on, not as a level", async () => {
    const settings = configuredProvider();
    const model = "proxy:MixedCase-Model";
    settings.model_effort_choices[model] = { levels: ["off"], switch_on: "medium", listed_default: "high" };
    settings.models[model].listed = { default_effort: "high" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const select = () => modelSetting(model, "Default effort");
    expect(Array.from(select().options).map(option => option.textContent)).toEqual(["Model default (On from listing)", "Off", "On"]);
    unmount(component);
    document.body.innerHTML = "";
    settings.model_effort_choices[model] = { levels: ["off"], switch_on: "medium", listed_default: "off" };
    settings.models[model].listed = { default_effort: "off" };
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    expect(select().options[0].textContent).toBe("Model default (Off from listing)");
  });

  it("shows no listed default where the listing's switch gives way to named levels", async () => {
    const settings = configuredProvider();
    const model = "proxy:MixedCase-Model";
    // The gateway serves documented levels and gives no listed default: the
    // listing said only that reasoning starts on, which names no level.
    settings.model_effort_choices[model] = { levels: ["low", "medium", "high"] };
    settings.models[model].listed = { effort: { control: "switch" }, default_effort: "medium" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const select = modelSetting(model, "Default effort");
    expect(select.options[0].textContent).toBe("Model default");
  });

  it("saves and resets the instruction layout for a Chat Completions model", async () => {
    const settings = configuredProvider("stored");
    const key = "proxy:MixedCase-Model";
    settings.models[key].capabilities = { reasoning_replay: "off" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const layout = modelSetting(key, "Instruction layout");
    expect(layout.value).toBe("auto");
    const trouble = layout.closest("details")!;
    expect(trouble.open).toBe(false);
    trouble.querySelector("summary")!.click();
    for (const value of ["single_system", "in_user_message", "auto"]) {
      vi.mocked(settingsApi.saveSettings).mockClear();
      choose(layout, value);
      await waitForSaveCall();
      const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models[key];
      expect(sent.capabilities?.instruction_layout ?? "auto").toBe(value);
      expect(sent.capabilities?.reasoning_replay).toBe("off");
      expect(trouble.open).toBe(true);
    }
  });

  it("clears Chat Completions layouts when the provider is explicitly switched to Responses", async () => {
    const settings = configuredProvider("stored");
    const key = "proxy:MixedCase-Model";
    settings.models[key].capabilities = { instruction_layout: "single_system", reads_images: false };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const layout = modelSetting(key, "Instruction layout");
    expect(layout.value).toBe("single_system");
    expect(layout.closest("details")!.open).toBe(true);
    choose(document.querySelector<HTMLSelectElement>("#provider-proxy-api")!, "responses");
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models[key];
    expect(sent.capabilities).toEqual({ reads_images: false });
    expect(modelSetting(key, "Instruction layout")).toBeNull();
  });

  it.each(["address", "API"])("keeps saved model findings out of a draft %s", async (field) => {
    const settings = configuredProvider("stored");
    const key = "proxy:MixedCase-Model";
    const row = settings.models[key];
    row.answers = row.found = answersOf({
      api: { answer: "responses", source: "check", why: "Only Responses answered." },
      supports_tools: { answer: false, source: "check", why: "Tools refused." },
    });
    row.checked = { through: ["Upstream A"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    expect(modelSetting(key, "Instruction layout")).toBeNull();
    await flushUi();
    expect(document.body.textContent).toContain("Checked through Upstream A");
    expect(document.body.textContent).toContain("Tools No (Found by a check)");
    if (field === "address") type(document.querySelector<HTMLInputElement>('input[aria-label^="Base URL for"]')!, "https://new.example");
    else choose(document.querySelector<HTMLSelectElement>("#provider-proxy-api")!, "chat_completions");
    await flushUi();
    expect(document.body.textContent).toContain("Results from the saved connection are hidden");
    expect(document.body.textContent).not.toContain("Only Responses answered.");
    expect(document.body.textContent).not.toContain("Upstream A");
    expect(document.body.textContent).not.toContain("Found by a check");
    expect(modelSetting(key, "Instruction layout")).toBeTruthy();
    expect(vi.mocked(settingsApi.describeProviderCapabilities).mock.calls.at(-1)![0].models[key].api)
      .toBe(field === "address" ? null : "chat_completions");
  });

  it("shows and saves whether a model's earlier reasoning is sent back", async () => {
    const settings = configuredProvider("stored");
    settings.models["proxy:MixedCase-Model"].capabilities = { reasoning_replay: "tool_rounds", effort: null };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const select = modelSetting("proxy:MixedCase-Model", "Earlier reasoning");
    expect(select.value).toBe("tool_rounds");
    choose(select, "off");
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models["proxy:MixedCase-Model"];
    expect(sent.capabilities).toEqual({ reasoning_replay: "off", effort: null });
    vi.mocked(settingsApi.saveSettings).mockClear();
    choose(select, "");
    await waitForSaveCall();
    const cleared = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models["proxy:MixedCase-Model"];
    expect(cleared.capabilities?.reasoning_replay).toBeUndefined();
  });

  it("shows sourced facts before opening settings and saves capability overrides without a default", async () => {
    const settings = configuredProvider("stored");
    const key = "proxy:MixedCase-Model";
    const model = settings.models[key];
    settings.providers.proxy.protocol = "anthropic";
    model.answers = model.found = answersOf({
      reads_images: { answer: false, source: "listing", why: "Text only" },
      several_tool_calls: { answer: false, source: "not_known", why: "Inconclusive" },
      effort: { answer: { control: "levels", levels: ["high"], can_disable: false }, source: "listing", why: "Listed" },
    });
    settings.model_effort_choices[key] = { levels: ["high"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const facts = document.querySelector(".model-facts")!;
    expect(facts.textContent).toContain("Images No (From listing)");
    expect(facts.textContent).toContain("Multiple calls per reply Unknown");
    expect(facts.textContent).toContain("High · Cannot switch off (From listing)");
    expect(document.querySelector(".model-settings")).toBeNull();
    const effort = modelSetting(key, "Default effort");
    expect([...effort.options].map(option => option.textContent)).toEqual(["Model default", "High"]);
    choose(modelSetting(key, "Multiple tool calls per reply"), "true");
    buttonNamed("Change supported effort").click();
    await flushUi();
    document.querySelector<HTMLInputElement>('fieldset input[value="low"]')!.click();
    await flushUi();
    buttonNamed("Apply effort control").click();
    await waitForSaveCall();
    const saved = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models[key];
    expect(saved.capabilities?.several_tool_calls).toBe(true);
    expect(saved.capabilities?.effort).toEqual({ control: "levels", levels: ["low", "high"], can_disable: false });
    expect(saved.default_effort).toBeFalsy();
  });

  it("states an answer the gateway found for a model with where it came from", async () => {
    const settings = configuredProvider("stored");
    const row = settings.models["proxy:MixedCase-Model"];
    row.found = answersOf({ drops_earlier_reasoning: { answer: false, source: "check", why: "A check of the model on its provider found so." } });
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const earlier = modelSetting("proxy:MixedCase-Model", "Reasoning before the last message");
    expect(earlier.options[0].textContent).toBe("Found by a check (Kept)");
    expect(descriptionOf(earlier)).toContain("A check of the model on its provider found so.");
  });

  it("states an answer a check could not reach as not known, beside what Swage goes by meanwhile", async () => {
    const settings = configuredProvider("stored");
    const row = settings.models["proxy:MixedCase-Model"];
    row.found = answersOf({ drops_earlier_reasoning: { answer: true, source: "not_known", why: "Not known: a check of the model on its provider could not tell." } });
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const earlier = modelSetting("proxy:MixedCase-Model", "Reasoning before the last message");
    expect(earlier.options[0].textContent).toBe("Not known (taken as Dropped)");
  });

  it("says which API a model is used over, checks it again when asked, and says how that went", async () => {
    const settings = configuredProvider("stored");
    const row = settings.models["proxy:MixedCase-Model"];
    row.answers = answersOf({
      api: { answer: "responses", source: "check", why: "Swage asked the model, and this API answered." },
      several_tool_calls: { answer: true, source: "check", why: "A check of the model on its provider found so." },
    });
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    openModelSettings("proxy:MixedCase-Model");
    await flushUi();
    expect(document.body.textContent).toContain("Uses OpenAI's Responses API. Swage asked the model, and this API answered.");
    expect(document.body.textContent).toContain("Multiple calls per reply Yes (Found by a check)");

    const again = () => document.querySelector<HTMLButtonElement>('button[aria-label="Check proxy:MixedCase-Model again"]')!;
    let answer!: (checked: ModelCheckResponse) => void;
    vi.mocked(settingsApi.checkProviderModel).mockReturnValueOnce(new Promise((resolve) => { answer = resolve; }));
    again().click();
    await flushUi();
    expect(settingsApi.checkProviderModel).toHaveBeenCalledWith("proxy", "MixedCase-Model");
    expect(again().disabled).toBe(true);
    answer({ requests: 9, through: "Fireworks" });
    await vi.waitFor(() => expect(document.body.textContent).toContain("Checked through Fireworks. 9 requests sent."));

    vi.mocked(settingsApi.checkProviderModel).mockResolvedValueOnce({ requests: 1, failed: "the provider did not accept the API key" });
    again().click();
    await vi.waitFor(() => expect(document.body.textContent).toContain("The model could not be checked: the provider did not accept the API key. 1 request sent."));
  });

  it("keeps a check with the saved address while a new address is being edited", async () => {
    const settings = configuredProvider("stored");
    settings.models["proxy:MixedCase-Model"].answers = answersOf({});
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    openModelSettings("proxy:MixedCase-Model");
    await flushUi();
    const again = () => document.querySelector<HTMLButtonElement>('button[aria-label="Check proxy:MixedCase-Model again"]')!;
    let finish!: (checked: ModelCheckResponse) => void;
    vi.mocked(settingsApi.checkProviderModel).mockReturnValueOnce(new Promise(resolve => { finish = resolve; }));
    again().click();
    type(document.querySelector<HTMLInputElement>('input[aria-label^="Base URL for"]')!, "https://");
    await flushUi();
    finish({ requests: 3 });
    await flushUi();
    expect(again().disabled).toBe(true);
    expect(document.body.textContent).not.toContain("Checked. 3 requests sent.");
    expect(document.body.textContent).toContain("Save the provider changes before checking this model.");
  });

  it("offers no check of a model an installed program or a plugin sends requests for", async () => {
    const settings = configuredProvider("stored");
    settings.providers.proxy.protocol = "plugin";
    settings.models["proxy:MixedCase-Model"].answers = answersOf({});
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    openModelSettings("proxy:MixedCase-Model");
    await flushUi();
    expect(document.querySelector('button[aria-label="Check proxy:MixedCase-Model again"]')).toBeNull();
  });

  it("lets a person set which of OpenAI's APIs a provider uses, one stored as always Responses included", async () => {
    const settings = configuredProvider("stored");
    settings.providers.proxy.protocol = "openai-responses";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    expect(document.querySelector(".meta-protocol")?.textContent).toBe("OpenAI compatible");
    const api = document.querySelector<HTMLSelectElement>("#provider-proxy-api")!;
    expect(api.value).toBe("responses");
    const sent = () => vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers.proxy;
    choose(api, "chat_completions");
    await waitForSaveCall();
    expect(sent()).toMatchObject({ protocol: "openai", api: "chat_completions" });
    vi.mocked(settingsApi.saveSettings).mockClear();
    choose(api, "");
    await waitForSaveCall();
    expect(sent().protocol).toBe("openai");
    expect(sent().api ?? null).toBeNull();
  });

  it("shows whether a model takes supplied reasoning and whether its provider drops earlier reasoning, and where each comes from", async () => {
    const settings = configuredProvider("stored");
    settings.models["proxy:MixedCase-Model"].capabilities = { drops_earlier_reasoning: false };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const supplied = modelSetting("proxy:MixedCase-Model", "Supplied reasoning");
    const earlier = modelSetting("proxy:MixedCase-Model", "Reasoning before the last message");
    await vi.waitFor(() => expect(supplied.options[0].textContent).toBe("Protocol default (Accepted)"));
    expect(supplied.value).toBe("");
    expect(descriptionOf(supplied)).toContain("the protocol's grounds for supplied reasoning");
    expect(earlier.value).toBe("false");
    expect(earlier.options[0].textContent).toBe("Protocol default (Dropped)");
    expect(earlier.selectedOptions[0].textContent).toBe("Kept");

    choose(supplied, "false");
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models["proxy:MixedCase-Model"];
    expect(sent.capabilities).toMatchObject({ accepts_supplied_reasoning: false, drops_earlier_reasoning: false });
    vi.mocked(settingsApi.saveSettings).mockClear();
    choose(earlier, "");
    await waitForSaveCall();
    const cleared = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models["proxy:MixedCase-Model"];
    expect(cleared.capabilities?.drops_earlier_reasoning).toBeUndefined();
    expect(cleared.capabilities?.accepts_supplied_reasoning).toBe(false);
  });

  it("keeps both reasoning answers through a save of an unrelated edit", async () => {
    const settings = configuredProvider("stored");
    settings.models["proxy:MixedCase-Model"].capabilities = { accepts_supplied_reasoning: true, drops_earlier_reasoning: false };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    choose(modelSetting("proxy:MixedCase-Model", "Earlier reasoning"), "off");
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models["proxy:MixedCase-Model"];
    expect(sent.capabilities).toMatchObject({ accepts_supplied_reasoning: true, drops_earlier_reasoning: false });
  });

  it("names what the provider's listing declares as a row's inherited answer, and lets the row override it", async () => {
    const settings = configuredProvider("stored");
    settings.models["proxy:MixedCase-Model"].listed = { name: "Mixed Case", context_window: 65536, supports_tools: false, reads_images: true };
    settings.models["proxy:MixedCase-Model"].missing_from_listing = true;
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const tools = modelSetting("proxy:MixedCase-Model", "Takes tools");
    await vi.waitFor(() => expect(tools.options[0].textContent).toBe("From listing (No tools)"));
    const reads = modelSetting("proxy:MixedCase-Model", "Reads images");
    expect(reads.options[0].textContent).toBe("From listing (Reads images)");
    expect(document.body.textContent).toContain("65,536 tokens of context");
    expect(document.body.textContent).toContain("Not in the provider's listing");

    choose(tools, "true");
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models["proxy:MixedCase-Model"];
    expect(sent.capabilities).toMatchObject({ supports_tools: true });
    expect(sent.listed).toMatchObject({ supports_tools: false });

    // Choosing the inherited answer again clears the override, so the row
    // goes on following the listing.
    vi.mocked(settingsApi.saveSettings).mockClear();
    choose(tools, "");
    await waitForSaveCall();
    const cleared = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models["proxy:MixedCase-Model"];
    expect(cleared.capabilities?.supports_tools).toBeUndefined();
    expect(cleared.listed).toMatchObject({ supports_tools: false });
  });

  it("switches a model the listing offers off, keeping it in view, and offers no Remove for it", async () => {
    const settings = configuredProvider("stored");
    settings.models["proxy/listed-model"] = {
      provider_id: "proxy",
      model_id: "listed-model",
      aliases: [],
      context_window: null,
      generation_preset: null,
      listed: { name: "Listed Model" },
      from_listing: true,
    };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const offered = offerSwitch("proxy/listed-model")!;
    expect(offered.getAttribute("aria-checked")).toBe("true");
    openModelSettings("proxy/listed-model");
    const row = offered.closest("li")!;
    expect(row.textContent).toContain("Offered because the provider's listing names it.");
    expect([...row.querySelectorAll("button")].map((button) => button.textContent?.trim())).not.toContain("Remove");

    offered.click();
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models["proxy/listed-model"].offered).toBe(false);
    const switchedOff = offerSwitch("proxy/listed-model");
    expect(switchedOff?.getAttribute("aria-checked")).toBe("false");
    expect(switchedOff?.closest("li")?.textContent).toContain("Switched off");
  });

  it("switches the default model off, leaving the next default to the gateway", async () => {
    const settings = configuredProvider("stored");
    settings.models["proxy/listed-model"] = {
      provider_id: "proxy", model_id: "listed-model", aliases: [], context_window: null, generation_preset: null, from_listing: true,
    };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const offered = offerSwitch("proxy:MixedCase-Model")!;
    expect(offered.disabled).toBe(false);

    offered.click();
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0];
    expect(sent.models["proxy:MixedCase-Model"].offered).toBe(false);
    expect(sent.default_model_automatic).toBe(true);
    expect(sent.default_provider).toBe(settings.default_provider);
  });

  it("switches the only model off, leaving the default to the gateway", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("stored"));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();

    offerSwitch("proxy:MixedCase-Model")!.click();
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0];
    expect(sent.models["proxy:MixedCase-Model"].offered).toBe(false);
    expect(sent.default_model_automatic).toBe(true);
  });

  // A provider whose listing names more models than the page draws at first.
  function providerListing(count: number): SettingsResponse {
    const settings = configuredProvider("stored");
    for (let index = 0; index < count; index += 1) {
      const name = `listed-${String(index).padStart(2, "0")}`;
      settings.models[`proxy/${name}`] = {
        provider_id: "proxy", model_id: name, aliases: [], context_window: null, generation_preset: null, from_listing: true,
      };
    }
    return settings;
  }

  it("offers one search result in a single save while keeping required models outside the search", async () => {
    const settings = providerListing(35);
    settings.context.diagnosis_reader_model = "proxy/listed-34";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    type(document.querySelector<HTMLInputElement>('input[type="search"]')!, "listed-01");
    await flushUi();
    buttonLabelled("Offer only proxy/listed-01 from Homelab proxy and keep required models").click();
    await waitForSaveCall();
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(1);
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls[0][0];
    expect(Object.keys(sent.models).filter(key => sent.models[key].offered !== false).sort())
      .toEqual(["proxy/listed-01", "proxy/listed-34"]);
  });

  it("keeps diagnosis models offered by key and alias, even outside the drawn rows", async () => {
    const settings = providerListing(35);
    settings.context.diagnosis_reader_model = "proxy/listed-00";
    settings.context.diagnosis_synthesis_model = "writer";
    settings.models["proxy/listed-34"].aliases = ["writer"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    expect(offerSwitch("proxy/listed-00")?.disabled).toBe(true);
    expect(document.body.textContent).toContain("proxy/listed-00 (diagnosis reader)");
    expect(document.body.textContent).toContain("proxy/listed-34 (diagnosis synthesiser)");
    const off = switchTogether("Switch off 34 available models for Homelab proxy");
    off.click();
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls[0][0];
    expect(Object.keys(sent.models).filter(key => sent.models[key].offered !== false).sort())
      .toEqual(["proxy/listed-00", "proxy/listed-34"]);
    expect(off.disabled).toBe(true);
    type(document.querySelector<HTMLInputElement>('input[type="search"]')!, "listed-34");
    await flushUi();
    expect(offerSwitch("proxy/listed-34")?.disabled).toBe(true);
    expect(document.body.textContent).not.toContain("diagnosis reader");
    expect(switchTogether("Switch off 0 available models for Homelab proxy").disabled).toBe(true);
  });

  it("switches all of a provider's models off and on together, the rows not drawn included", async () => {
    const settings = providerListing(35);
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    expect(offerSwitch("proxy/listed-34")).toBeNull();
    const on = switchTogether("Switch on all 36 of Homelab proxy's models");
    const off = switchTogether("Switch off all 36 of Homelab proxy's models");
    expect(off.parentElement?.textContent).toContain("All 36 models");
    expect(on.disabled).toBe(true);

    off.click();
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0];
    expect(Object.values(sent.models).map((model) => model.offered)).toEqual(Array(36).fill(false));
    expect(sent.default_model_automatic).toBe(true);
    expect(document.body.textContent).toContain("0 of 36 offered");
    expect(off.disabled).toBe(true);

    vi.mocked(settingsApi.saveSettings).mockClear();
    on.click();
    await waitForSaveCall();
    const restored = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0];
    expect(Object.values(restored.models).map((model) => model.offered)).toEqual(Array(36).fill(true));
  });

  it("switches together only the models a search found, and leaves one already there as it was", async () => {
    const settings = providerListing(35);
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    type(document.querySelector<HTMLInputElement>('input[aria-label="Search Homelab proxy\'s models"]')!, "listed-3");
    await flushUi();
    const off = switchTogether("Switch off the 5 of Homelab proxy's models the search found");
    expect(off.parentElement?.textContent).toContain("5 models found");

    off.click();
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0];
    const switchedOff = Object.keys(sent.models).filter((key) => sent.models[key].offered === false);
    expect(switchedOff).toEqual(["proxy/listed-30", "proxy/listed-31", "proxy/listed-32", "proxy/listed-33", "proxy/listed-34"]);
    expect(sent.models["proxy/listed-00"].offered).toBeUndefined();
    expect(sent.default_model_automatic).toBeFalsy();

    type(document.querySelector<HTMLInputElement>('input[aria-label="Search Homelab proxy\'s models"]')!, "no such model");
    await flushUi();
    expect(document.body.textContent).toContain("No model matches the search.");
    expect(document.body.textContent).not.toContain("models found");
  });

  it("offers nothing to switch together where a provider has one model", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("stored"));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    expect(offerSwitch("proxy:MixedCase-Model")).not.toBeNull();
    expect([...document.querySelectorAll("button")].map((button) => button.textContent?.trim())).not.toContain("Switch off");
  });

  it("adds no second row for a model switched off under its listing's key", async () => {
    const settings = configuredProvider("stored");
    settings.models["proxy/listed-model"] = {
      provider_id: "proxy",
      model_id: "listed-model",
      aliases: [],
      context_window: null,
      generation_preset: null,
      offered: false,
    };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();

    const input = document.querySelector<HTMLInputElement>('input[placeholder="model-id"]')!;
    input.value = "listed-model";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await flushUi();
    buttonNamed("Add model").click();
    await flushUi();

    expect(offerSwitch("proxy:listed-model")).toBeNull();
    expect(document.body.textContent).toContain("is already here as 'proxy/listed-model', switched off");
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

  it("filters a provider's models by a search without asking the gateway", async () => {
    const settings = configuredProvider("stored");
    settings.models["proxy/listed-model"] = {
      provider_id: "proxy", model_id: "listed-model", aliases: [], context_window: null, generation_preset: null, from_listing: true,
    };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const calls = vi.mocked(settingsApi.discoverModels).mock.calls.length;
    type(document.querySelector<HTMLInputElement>('input[aria-label="Search Homelab proxy\'s models"]')!, "listed");
    await flushUi();
    expect(offerSwitch("proxy/listed-model")).not.toBeNull();
    expect(offerSwitch("proxy:MixedCase-Model")).toBeNull();
    expect(vi.mocked(settingsApi.discoverModels).mock.calls.length).toBe(calls);
  });

  it("shows whether a model reads images and saves a text-only answer or a return to the protocol default", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("stored"));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const reads = modelSetting("proxy:MixedCase-Model", "Reads images");
    await vi.waitFor(() => expect(reads.options[0].textContent).toBe("Protocol default (Reads images)"));
    expect(reads.value).toBe("");
    expect(descriptionOf(reads)).toContain("the protocol's grounds for images");

    choose(reads, "false");
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models["proxy:MixedCase-Model"];
    expect(sent.capabilities).toMatchObject({ reads_images: false });
    vi.mocked(settingsApi.saveSettings).mockClear();
    choose(reads, "");
    await waitForSaveCall();
    const cleared = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models["proxy:MixedCase-Model"];
    expect(cleared.capabilities?.reads_images).toBeUndefined();
  });

  it.each(["plugin", "codex"] as const)("omits Reads images for %s models, whose adapter carries none", async (protocol) => {
    const settings = configuredProvider("stored");
    settings.providers.proxy.protocol = protocol;
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    expect(document.body.textContent).toContain("MixedCase-Model");
    openModelSettings("proxy:MixedCase-Model");
    await vi.waitFor(() => expect(document.querySelector('select[aria-label^="Supplied reasoning for"]')).not.toBeNull());
    expect(document.querySelector('select[aria-label^="Reads images for"]')).toBeNull();
  });

  it.each(["plugin", "codex"] as const)("omits Earlier reasoning for %s models", async (protocol) => {
    const settings = configuredProvider("stored");
    settings.providers.proxy.protocol = protocol;
    settings.models["proxy:MixedCase-Model"].capabilities = { reasoning_replay: "tool_rounds" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    expect(document.body.textContent).toContain("MixedCase-Model");
    openModelSettings("proxy:MixedCase-Model");
    await vi.waitFor(() => expect(document.querySelector('select[aria-label^="Supplied reasoning for"]')).not.toBeNull());
    expect(document.querySelector('select[aria-label^="Earlier reasoning for"]')).toBeNull();
  });

  it("shows a just-added model's effort levels before the page saves", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider());
    vi.mocked(settingsApi.saveSettings).mockImplementation(() => new Promise(() => {}));
    vi.mocked(settingsApi.describeProviderCapabilities).mockImplementation(async (request) => ({
      ...protocolDefaults,
      sends_earlier_reasoning: true,
      effort_choices: Object.fromEntries(Object.entries(request.models)
        .map(([key, model]) => [key, { levels: model.model_id === "added-model" ? ["low", "xhigh"] : [] }])),
    }));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    flushSync(() => {
      const input = document.querySelector<HTMLInputElement>('input[placeholder="model-id"]')!;
      input.value = "added-model";
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() => buttonNamed("Add model").click());
    await vi.waitFor(() => {
      const select = modelSetting("proxy:added-model", "Default effort") as HTMLSelectElement | null;
      expect(Array.from(select?.options ?? []).map(option => option.textContent)).toEqual(["Model default", "Low", "Extra high"]);
    });
    const asked = vi.mocked(settingsApi.describeProviderCapabilities).mock.calls.at(-1)![0];
    expect(asked.protocol).toBe("openai");
    expect(Object.values(asked.models).map(model => model.model_id).sort()).toEqual(["MixedCase-Model", "added-model"]);
  });

  it("drops a model's earlier-reasoning setting when the gateway answers that its provider cannot send it back", async () => {
    const settings = configuredProvider("stored");
    settings.models["proxy:MixedCase-Model"].capabilities = { reasoning_replay: "tool_rounds", effort: null };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    openModelSettings("proxy:MixedCase-Model");
    expect(document.querySelector('select[aria-label^="Earlier reasoning for"]')).not.toBeNull();
    vi.mocked(settingsApi.describeProviderCapabilities).mockResolvedValue({ ...protocolDefaults, sends_earlier_reasoning: false, effort_choices: {} });
    flushSync(() => {
      const input = document.querySelector<HTMLInputElement>('input[placeholder="model-id"]')!;
      input.value = "second-model";
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() => buttonNamed("Add model").click());
    await vi.waitFor(() => expect(document.querySelector('select[aria-label^="Earlier reasoning for"]')).toBeNull());
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models["proxy:MixedCase-Model"];
    expect(sent.capabilities?.reasoning_replay ?? null).toBeNull();
  });

  it.each(["env", "file"] as const)("says where a key kept in the %s is read from, and stores a pasted key as the provider's own in its place", async (backend) => {
    const settings = configuredProvider("stored");
    const reference = "secret://" + backend + "/chosen";
    settings.providers.proxy.api_key_secret_ref = reference;
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [{ id: "chosen", name: "Proxy credential", reference, material_kind: "provider_key", owner_kind: "provider", backend_kind: backend, scope_kind: "global", scope_id: null, external_reference: backend === "env" ? "PROXY_KEY" : "/run/keys/proxy", metadata: {}, details: {}, status: "active", created_at: "2026-01-01", updated_at: "2026-01-01" }], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const source = backend === "env" ? "Key from the environment" : "Key from a file";
    expect(document.querySelector('button[aria-label^="Provider Homelab proxy"]')?.textContent).toContain(source);
    const input = document.querySelector<HTMLInputElement>('input[aria-label="API key for Homelab proxy"]')!;
    expect(descriptionOf(input)).toContain(backend === "env"
      ? "This provider uses the saved key “Proxy credential”, read from the environment variable PROXY_KEY."
      : "This provider uses the saved key “Proxy credential”, read from the file /run/keys/proxy.");
    expect(descriptionOf(input)).toContain("Paste a key to store one for this provider in its place; the key in use now stays where it is kept.");
    const badges = [...document.querySelectorAll(".credential-status")];
    expect(badges).toHaveLength(2);
    expect(badges.every((badge) => badge.textContent === source)).toBe(true);
    // The key kept elsewhere is not pasted over: the pasted key is sent
    // with no key named, which stores it as this provider's own.
    expect(input.disabled).toBe(false);
    type(input, "pasted-key");
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers.proxy;
    expect(sent.api_key).toBe("pasted-key");
    expect(sent.api_key_secret_ref).toBeNull();
    expect(sent.api_key_env).toBeNull();
  });

  it("puts back the key in use when a key typed over one kept elsewhere is taken out again", async () => {
    const settings = configuredProvider("stored");
    settings.providers.proxy.api_key_secret_ref = "secret://env/chosen";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [{ id: "chosen", name: "Proxy credential", reference: "secret://env/chosen", material_kind: "provider_key", owner_kind: "provider", backend_kind: "env", scope_kind: "global", scope_id: null, external_reference: "PROXY_KEY", metadata: {}, details: {}, status: "active", created_at: "2026-01-01", updated_at: "2026-01-01" }], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
    vi.mocked(settingsApi.saveSettings).mockImplementation(() => new Promise(() => {}));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const input = document.querySelector<HTMLInputElement>('input[aria-label="API key for Homelab proxy"]')!;
    type(input, "p");
    flushSync();
    expect(descriptionOf(input)).toContain("The key you entered is stored on this machine once it is saved");
    type(input, "");
    flushSync();
    expect(descriptionOf(input)).toContain("This provider uses the saved key “Proxy credential”, read from the environment variable PROXY_KEY.");
    expect(document.querySelector('button[aria-label^="Provider Homelab proxy"]')?.textContent).toContain("Key from the environment");
  });

  it("uses no key once the person says so, and says the provider has none", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("stored"));
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [{ id: "existing", name: "Homelab proxy API key", reference: "secret:existing", material_kind: "provider_key", owner_kind: "provider", backend_kind: "managed", scope_kind: "global", metadata: { provider_id: "proxy" }, details: {}, status: "active", created_at: "2026-01-01", updated_at: "2026-01-01" }], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    flushSync(() => document.querySelector<HTMLButtonElement>('button[aria-label="Use no key for Homelab proxy"]')!.click());
    const input = document.querySelector<HTMLInputElement>('input[aria-label="API key for Homelab proxy"]')!;
    expect(descriptionOf(input)).toContain("After saving, this provider will use no key.");
    expect(descriptionOf(input)).toContain("Homelab proxy API key");
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers.proxy;
    expect(sent.api_key_secret_ref).toBeNull();
    expect(sent.api_key).toBe("");
    await vi.waitFor(() => expect(descriptionOf(input)).toContain("This provider has no key yet."));
    // The key is still among the saved ones, to be used again.
    await flushUi();
    const saved = document.querySelector<HTMLSelectElement>('select[aria-label="Use another saved key for Homelab proxy"]')!;
    expect([...saved.options].map((option) => option.textContent)).toContain("Homelab proxy API key — stored on this machine");
  });

  it("distinguishes saved keys with the same display name", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("none"));
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({
      secrets: ["first", "second"].map(id => ({
        id, name: "Proxy API key", reference: `secret:${id}`, material_kind: "provider_key", owner_kind: "provider",
        backend_kind: "managed", scope_kind: "global", metadata: { provider_id: id }, details: {}, status: "active",
        created_at: "2026-01-01", updated_at: "2026-01-01",
      })), problems: [], managed_backend: { status: "ready", detail: "", key_source: null },
    });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    for (const id of ["first", "second"]) {
      expect(document.querySelector(`option[value="secret:${id}"]`)?.textContent).toContain(id);
    }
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

  /** A Tools page open while an agent sets the archive delay to 30 days and the judge model. */
  async function openWhileAnAgentChanges(beforeTheChange: () => void = () => {}) {
    const revision = writable(0);
    const revisionValue = fromStore(revision);
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "tools", topicId: null, get settingsRevision() { return revisionValue.current; } },
    });
    await flushUi();
    beforeTheChange();
    const live = emptySettings();
    live.sessions.archive_after_days = 30;
    live.judge = { model: "agent-choice" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
    return { announce: async () => { revision.set(1); await flushUi(); } };
  }
  const field = (label: string) => document.querySelector<HTMLInputElement>(`input[aria-label="${label}"]`)!;
  function edit(label: string, value: string) {
    type(field(label), value);
  }

  it("shows a runtime setting an agent changed and never sends the old value back", async () => {
    const agent = await openWhileAnAgentChanges();
    await agent.announce();
    expect(field("Archive sessions after days").value).toBe("30");
    expect(field("Judge model").value).toBe("agent-choice");
    expect(saveState()).not.toBe("Changes not saved yet");

    // Another setting of the section the agent changed goes with its new value.
    edit("Maximum delegation depth", "6");
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.sessions).toEqual({ archive_after_days: 30, max_delegation_depth: 6 });
    expect(payload).not.toHaveProperty("judge");
  });

  it("sends an edited section with the section as the page read it, so the gateway changes only what was edited", async () => {
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", topicId: null } });
    await flushUi();
    edit("Maximum delegation depth", "6");
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.sessions).toEqual({ ...emptySettings().sessions, max_delegation_depth: 6 });
    // The reading names the edited section alone: a section left out is kept whole.
    expect(payload.runtime_baseline).toEqual({ sessions: emptySettings().sessions });
  });

  it("keeps a number being typed when an agent changes that setting, and saves it once the field is left", async () => {
    const revision = writable(0);
    const revisionValue = fromStore(revision);
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "tools", topicId: null, get settingsRevision() { return revisionValue.current; } },
    });
    await flushUi();
    const limit = field("Shell command time limit in seconds");
    // Typed, and the field not yet left: the page has not been given the number.
    keyIn(limit, "45");
    const live = emptySettings();
    live.tools.shell_timeout_secs = 120;
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
    revision.set(1);
    await flushUi();
    expect(limit.value, "what was typed stays in the field").toBe("45");
    expect(saveState()).toBe("Changes not saved yet");
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();

    limit.dispatchEvent(new Event("focusout", { bubbles: true }));
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.tools?.shell_timeout_secs).toBe(45);
    expect(payload.runtime_baseline?.tools?.shell_timeout_secs, "measured against the agent's value").toBe(120);
  });

  it("keeps what is typed into the search address while a save is out, and saves it", async () => {
    const configured = emptySettings();
    configured.tools.search = { provider_type: "searxng", base_url: "https://search.example.org" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configured);
    const answer = vi.mocked(settingsApi.saveSettings).getMockImplementation()!;
    let release!: () => void;
    vi.mocked(settingsApi.saveSettings).mockImplementationOnce((payload) => new Promise((resolve) => {
      release = () => resolve(answer(payload));
    }));
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", topicId: null } });
    await flushUi();
    const address = field("Search base URL");
    keyIn(address, "https://search.example.org/first");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].tools?.search?.base_url).toBe("https://search.example.org/first");

    // The person goes on typing before the gateway has answered.
    keyIn(address, "https://search.example.org/first/and-more");
    release();
    await flushUi();
    expect(field("Search base URL").value).toBe("https://search.example.org/first/and-more");
    await vi.waitFor(() => expect(settingsApi.saveSettings).toHaveBeenCalledTimes(2), { timeout: 15_000 });
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[1][0].tools?.search?.base_url).toBe("https://search.example.org/first/and-more");
    await flushUi();
    expect(saveState()).toBe("All changes saved");
  });

  it("keeps an unsaved edit when an agent changes another setting", async () => {
    const agent = await openWhileAnAgentChanges(() => edit("Judge model", "my-choice"));
    await agent.announce();
    expect(field("Judge model").value).toBe("my-choice");
    expect(field("Archive sessions after days").value).toBe("30");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].judge).toEqual({ model: "my-choice" });
  });

  it("leaves an agent's change alone when a save goes before the page hears of it", async () => {
    await openWhileAnAgentChanges();
    vi.mocked(settingsApi.saveSettings).mockImplementationOnce(async (payload) => ({
      ...emptySettings(), judge: { model: "agent-choice" }, sessions: { ...emptySettings().sessions, archive_after_days: 30 },
      memory: payload.memory!,
    }));
    edit("Curate memory after idle minutes", "27");
    await waitForSaveCall();
    await flushUi();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.memory?.curator_idle_minutes).toBe(27);
    expect(payload).not.toHaveProperty("sessions");
    expect(payload).not.toHaveProperty("judge");
    // The answer shows the agent's change on the page, and nothing is owed for it.
    expect(field("Archive sessions after days").value).toBe("30");
    await new Promise((resolve) => setTimeout(resolve, 850));
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(1);
  });

  it("retries a failed Settings revision without waiting for another change", async () => {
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

    const live = configuredProvider("stored");
    live.listed_model_counts = { proxy: 3 };
    vi.mocked(settingsApi.fetchSettings)
      .mockRejectedValueOnce(new Error("temporary failure"))
      .mockResolvedValue(live);
    revision.set(1);
    await vi.waitFor(() => {
      expect(document.querySelector(".listing-note")?.textContent).toBe(
        "The provider's listing names 3 models.",
      );
    }, { timeout: 4_000 });
  });

  it("keeps the saved listing count when discovery fails", async () => {
    const settings = configuredProvider("stored");
    settings.listed_model_counts = { proxy: 2 };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    vi.mocked(settingsApi.discoverModels).mockRejectedValue(new Error("unreachable"));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();

    expect(document.querySelector(".listing-note")?.textContent).toBe(
      "The provider's listing names 2 models.",
    );
  });

  it("lets the automatic default become the owner's from its model row", async () => {
    const settings = configuredProvider("stored");
    settings.default_model_automatic = true;
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();

    buttonNamed("Keep as default").click();
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0];
    expect(sent.default_model).toBe(settings.default_model);
    expect(sent.default_model_automatic).toBe(false);
  });

  it("reads the listing again for the provider's current adapter", async () => {
    vi.mocked(pluginsApi.readPluginListing).mockResolvedValue(listing([pluginWithProviders("catalogue-provider", ["catalogue"]), pluginWithProviders("ledger-provider", ["ledger"])]));
    const settings = configuredProvider("stored");
    settings.providers.proxy = { ...settings.providers.proxy, protocol: "plugin", adapter: "catalogue-provider/catalogue" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    vi.mocked(settingsApi.discoverModels)
      .mockResolvedValueOnce({ provider_id: "proxy", models: [{ id: "catalogue-model", name: "catalogue-model" }] })
      .mockResolvedValue({ provider_id: "proxy", models: [{ id: "ledger-model", name: "ledger-model" }] });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const note = () => document.querySelector(".listing-note")?.textContent ?? null;
    await vi.waitFor(() => expect(note()).toBe("The provider's listing names 1 model."));
    vi.mocked(settingsApi.discoverModels).mockResolvedValue({ provider_id: "proxy", models: [] });
    choose(document.querySelector<HTMLSelectElement>("#provider-proxy-adapter")!, "ledger-provider/ledger");
    await flushUi();
    await vi.waitFor(() => expect(settingsApi.discoverModels).toHaveBeenLastCalledWith("proxy", undefined, expect.objectContaining({ adapter: "ledger-provider/ledger" })));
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

    listedCountsAfterSave = { proxy: 1 };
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

  it("replaces the provider's own stored key with a pasted one", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("stored"));
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [{ id: "existing", name: "Stored key", reference: "secret:existing", material_kind: "provider_key", owner_kind: "provider", backend_kind: "managed", scope_kind: "global", metadata: { provider_id: "proxy" }, details: {}, status: "active", created_at: "2026-01-01", updated_at: "2026-01-01" }], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    expect(document.querySelector('button[aria-label^="Provider Homelab proxy"]')?.textContent).toContain("Key stored");
    const input = document.querySelector<HTMLInputElement>('input[aria-label="API key for Homelab proxy"]')!;
    expect(input.disabled).toBe(false);
    expect(input.placeholder).toBe("Paste a new key");
    expect(descriptionOf(input)).toContain("This provider's key is stored on this machine as “Stored key” and is never shown again.");
    expect(descriptionOf(input)).toContain("Paste a new key to replace it.");
    input.value = "replacement-key"; input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers.proxy;
    expect(sent.api_key_secret_ref).toBe("secret:existing");
    expect(sent.api_key).toBe("replacement-key");
  });

  it("stores a pasted key as the provider's own where another provider shares the key in use, and says who shares it", async () => {
    const settings = configuredProvider("stored");
    settings.providers.second = { ...settings.providers.proxy, display_name: "Second proxy" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [{ id: "existing", name: "Homelab proxy API key", reference: "secret:existing", material_kind: "provider_key", owner_kind: "provider", backend_kind: "managed", scope_kind: "global", metadata: { provider_id: "proxy" }, details: {}, status: "active", created_at: "2026-01-01", updated_at: "2026-01-01" }], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider("proxy");
    const input = document.querySelector<HTMLInputElement>('input[aria-label="API key for Homelab proxy"]')!;
    // The key is this provider's own, and the other provider is named
    // beside it: a pasted key is this provider's alone.
    expect(descriptionOf(input)).toContain("This provider's key is stored on this machine as “Homelab proxy API key” and is never shown again. Second proxy uses it too.");
    expect(descriptionOf(input)).toContain("Paste a key to store one for this provider in its place; the key in use now stays where it is kept.");
    expect(descriptionOf(input)).not.toContain("Paste a new key to replace it.");
    input.value = "replacement-key"; input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers;
    expect(sent.proxy.api_key).toBe("replacement-key");
    expect(sent.proxy.api_key_secret_ref).toBeNull();
    expect(sent.second.api_key_secret_ref).toBe("secret:existing");
    expect(sent.second.api_key ?? "").toBe("");
  });

  it.each(["available", "missing", "failed"] as const)("loads the newly stored credential after saving a first key: %s record", async (record) => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider());
    const reference = "secret://managed/00000000-0000-4000-8000-000000000004";
    const managedBackend = { status: "ready", detail: "", key_source: null };
    vi.mocked(settingsApi.fetchProviderSecrets)
      .mockResolvedValueOnce({ secrets: [], problems: [], managed_backend: managedBackend })
      .mockResolvedValue({ secrets: [{ id: "00000000-0000-4000-8000-000000000004", name: "Homelab proxy API key", reference, material_kind: "provider_key", owner_kind: "provider", backend_kind: "managed", scope_kind: "global", scope_id: null, metadata: { provider_id: "proxy" }, details: {}, status: "active", created_at: "2026-01-01", updated_at: "2026-01-01" }], problems: [], managed_backend: managedBackend });
    if (record === "missing") vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [], problems: [], managed_backend: managedBackend });
    if (record === "failed") vi.mocked(settingsApi.fetchProviderSecrets).mockRejectedValue(new Error("List unavailable"));
    const save = vi.mocked(settingsApi.saveSettings).getMockImplementation()!;
    vi.mocked(settingsApi.saveSettings).mockImplementation(async (payload) => {
      const response = JSON.parse(JSON.stringify(await save(payload))) as SettingsResponse;
      response.providers.proxy = { ...response.providers.proxy, api_key_secret_ref: reference, api_key_env: null, has_credential: true };
      delete response.providers.proxy.api_key;
      return response;
    });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    expect(settingsApi.fetchProviderSecrets).toHaveBeenCalledTimes(1);
    expect(document.querySelector('button[aria-label^="Provider Homelab proxy"]')?.textContent).toContain("No key");
    const input = document.querySelector<HTMLInputElement>('input[aria-label="API key for Homelab proxy"]')!;
    input.value = "first-key"; input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForSaveCall(); await flushUi();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].providers.proxy.api_key).toBe("first-key");
    if (record !== "available") {
      expect(document.querySelector('button[aria-label^="Provider Homelab proxy"]')?.textContent).toContain("Key saved");
      expect(settingsApi.fetchProviderSecrets).toHaveBeenCalledTimes(2);
      if (record === "missing") {
        // The saved keys were read and this one is not among them: a pasted
        // key takes its place.
        expect(descriptionOf(input)).toContain("The saved key this provider used cannot be found.");
        expect(input.disabled).toBe(false);
        return;
      }
      // Until the saved keys can be read, nothing says whether a pasted key
      // would replace this provider's own or be stored beside one kept elsewhere.
      expect(input.disabled).toBe(true);
      expect(document.body.textContent).toContain("Could not load saved keys, so keys in use cannot be replaced until they load.");
      flushSync(() => document.querySelector<HTMLButtonElement>('button[aria-label="Use no key for Homelab proxy"]')!.click());
      await flushUi();
      expect(input.disabled).toBe(false);
      return;
    }
    expect(document.querySelector('button[aria-label^="Provider Homelab proxy"]')?.textContent).toContain("Key stored");
    expect(settingsApi.fetchProviderSecrets).toHaveBeenCalledTimes(2);
    expect(input.value).toBe("");
    expect(descriptionOf(input)).toContain("This provider's key is stored on this machine as “Homelab proxy API key” and is never shown again.");
    expect(input.disabled).toBe(false);
    vi.mocked(settingsApi.saveSettings).mockClear();
    input.value = "replacement-key"; input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForSaveCall(); await flushUi();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].providers.proxy).toMatchObject({ api_key_secret_ref: reference, api_key: "replacement-key" });
    expect(settingsApi.fetchProviderSecrets).toHaveBeenCalledTimes(2);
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

  it("lets a failed credential listing be retried in place, which re-enables rotation", async () => {
    const settings = configuredProvider("stored");
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    vi.mocked(settingsApi.fetchProviderSecrets).mockRejectedValueOnce(new Error("Service unavailable"));
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [{ id: "existing", name: "Stored key", reference: "secret:existing", material_kind: "provider_key", owner_kind: "provider", backend_kind: "managed", scope_kind: "global", metadata: {}, details: {}, status: "active", created_at: "2026-01-01", updated_at: "2026-01-01" }], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const input = document.querySelector<HTMLInputElement>('input[type="password"]')!;
    expect(input.disabled).toBe(true);
    expect(document.body.textContent).toContain("Could not load saved keys");
    buttonNamed("Reload").click();
    await flushUi();
    expect(document.body.textContent).not.toContain("Could not load saved keys");
    expect(document.querySelector<HTMLInputElement>('input[type="password"]')!.disabled).toBe(false);
  });

  function providerHead(id: string): HTMLButtonElement {
    return document.querySelector<HTMLButtonElement>(`[data-provider-id="${id}"] button.provider-collapse`)!;
  }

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

  it("says at the key's field that the provider refused the key, beside no banner and no stored badge", async () => {
    const { ApiError } = await import("../api/error");
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("stored"));
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [{ id: "existing", name: "Homelab proxy API key", reference: "secret:existing", material_kind: "provider_key", owner_kind: "provider", backend_kind: "managed", scope_kind: "global", metadata: { provider_id: "proxy" }, details: {}, status: "active", created_at: "2026-01-01", updated_at: "2026-01-01" }], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
    vi.mocked(settingsApi.discoverModels).mockRejectedValue(new ApiError(502, "provider_refused_key", "https://proxy.example did not give its list of models: it refuses the key it was sent, or wants one and was sent none (HTTP 401 Unauthorized)"));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();

    const input = document.querySelector<HTMLInputElement>('input[aria-label="API key for Homelab proxy"]')!;
    expect(fieldError(input)?.textContent).toBe("Homelab proxy refused this key, so its models cannot be listed or used. Paste a new key here to replace it.");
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

  function nameField(key: string): HTMLInputElement {
    return document.querySelector<HTMLInputElement>(`input[aria-label="Name for ${key}"]`)!;
  }

  it("gives a model a name from its row, shows it in place of the key, and saves it as the first name the model answers to", async () => {
    const settings = configuredProvider("stored");
    settings.models["proxy:MixedCase-Model"].aliases = ["workhorse"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    type(document.querySelector<HTMLInputElement>('input[type="search"]')!, "workhorse");
    flushSync();
    openModelSettings("proxy:MixedCase-Model");

    // A name already in the configuration is shown, and can be changed.
    expect(nameField("proxy:MixedCase-Model").value).toBe("workhorse");
    type(nameField("proxy:MixedCase-Model"), "Homelab fast one ");
    flushSync();
    // The field keeps what is being typed; the model takes it without the space.
    expect(nameField("proxy:MixedCase-Model").value).toBe("Homelab fast one ");
    const row = nameField("proxy:MixedCase-Model").closest(".model-row")!;
    expect(row.querySelector(".model-name")?.textContent).toBe("Homelab fast one");
    expect(row.querySelector(".model-sub")?.textContent).toContain("MixedCase-Model");
    const choice = document.querySelector<HTMLSelectElement>("#default-model")!;
    const option = [...choice.options].find((candidate) => candidate.value === "proxy:MixedCase-Model")!;
    expect(option.textContent).toBe("Homelab fast one");
    expect(option.title).toBe("proxy:MixedCase-Model · Homelab proxy");

    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models["proxy:MixedCase-Model"].aliases).toEqual(["Homelab fast one"]);
  });

  it.each(["refresh", "save reply"])("keeps a deleted model's name in a draft through a %s", async via => {
    const initial = configuredProvider("stored");
    const id = "proxy:MixedCase-Model";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    const revision = writable(0);
    const current = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: {
      tab: "providers", get settingsRevision() { return current.current; },
    } });
    await flushUi();
    await openProvider();
    openModelSettings(id);
    const live = configuredProvider("stored");
    live.models = {};
    live.default_model = "";
    const save = vi.mocked(settingsApi.saveSettings);
    let release!: (value: SettingsResponse) => void;
    if (via === "save reply") {
      save.mockImplementationOnce(() => new Promise(resolve => { release = resolve; }));
      choose(document.querySelector<HTMLSelectElement>("#provider-proxy-api")!, "responses");
      await waitForSaveCall();
      live.providers.proxy.api = "responses";
      save.mockClear();
    }
    type(nameField(id), "My draft");
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
    if (via === "refresh") revision.set(1);
    else release(live);
    await flushUi();
    expect(document.body.textContent).toContain(`Model “${id}” was removed`);
    expect(nameField(id).value).toBe("My draft");
    expect(save).not.toHaveBeenCalled();
    buttonNamed("Restore model").click();
    await waitForSaveCall();
    expect(save.mock.calls[0][0].models[id].aliases).toEqual(["My draft"]);
  });

  it("keeps the model editor when the provider and its models disappear together", async () => {
    const id = "proxy:MixedCase-Model";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValueOnce(configuredProvider("stored")).mockResolvedValue(emptySettings());
    const revision = writable(0);
    const current = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: {
      tab: "providers", get settingsRevision() { return current.current; },
    } });
    await flushUi();
    await openProvider();
    openModelSettings(id);
    type(nameField(id), "My draft");
    revision.set(1);
    await flushUi();
    expect(nameField(id).value).toBe("My draft");
    expect(buttonNamed("Restore model").disabled).toBe(true);
    expect(document.body.textContent).toContain("Save provider “proxy” first");
    buttonNamed("Discard provider and model drafts").click();
    await flushUi();
    expect(document.body.textContent).not.toContain("was removed elsewhere");
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
  });

  async function editingAcrossReadings(tab: "generation" | "providers" | "tools", initial: SettingsResponse) {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    const revision = writable(0);
    const current = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: {
      tab, get settingsRevision() { return current.current; },
    } });
    await flushUi();
    return async (live: SettingsResponse) => {
      vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
      revision.update(n => n + 1);
      await flushUi();
    };
  }

  it.each(["provider", "model"])("removing a held %s leaves the replacement's models and both defaults intact", async group => {
    const key = "proxy:MixedCase-Model";
    const refresh = await editingAcrossReadings("providers", configuredProvider());
    await openProvider();
    if (group === "provider") {
      type(document.querySelector<HTMLInputElement>("#provider-proxy-key")!, "pending");
      await refresh(emptySettings());
    } else {
      openModelSettings(key);
      type(nameField(key), "my name");
      const gone = configuredProvider();
      gone.models = {};
      gone.default_model = "";
      await refresh(gone);
    }
    const replacement = configuredProvider();
    replacement.providers.proxy.base_url = "https://theirs.example";
    if (group === "provider") {
      replacement.models = { "proxy:theirs": { ...replacement.models[key], model_id: "theirs" } };
      replacement.default_model = "proxy:theirs";
    }
    replacement.default_model_automatic = false;
    replacement.light_model = replacement.default_model;
    await refresh(replacement);
    expect(buttonNamed("Replace saved " + group)).toBeTruthy();
    vi.useFakeTimers();
    if (group === "provider") {
      flushSync(() => buttonNamed("Remove this provider…").click());
      document.querySelector<HTMLButtonElement>('[aria-label^="Remove provider "]')!.click();
    } else {
      document.querySelector<HTMLButtonElement>(".model-settings .danger")!.click();
    }
    await vi.advanceTimersByTimeAsync(1000);
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    expect(saveState()).toBe("All changes saved");
    expect(offerSwitch(replacement.default_model)).toBeTruthy();
    expect(document.querySelector('[aria-label^="Remove provider "]')).toBeNull();
  });

  it.each(["new", "replaced"])("deleting a %s held preset keeps the other person's binding", async origin => {
    const key = "proxy:MixedCase-Model";
    const initial = configuredProvider();
    const id = origin === "new" ? "preset-1" : "fast";
    const preset = { max_tokens: 73, temperature: null, stop_sequences: [] };
    if (origin === "replaced") initial.generation_presets[id] = preset;
    const refresh = await editingAcrossReadings("generation", initial);
    if (origin === "new") flushSync(() => buttonNamed("+ New").click());
    type(document.querySelector<HTMLInputElement>('input[type="number"]')!, "512");
    if (origin === "replaced") await refresh(configuredProvider());
    const live = configuredProvider();
    live.generation_presets[id] = preset;
    live.models[key].generation_preset = id;
    await refresh(live);
    expect(buttonNamed("Replace saved preset")).toBeTruthy();
    vi.useFakeTimers();
    buttonNamed("Delete").click();
    await vi.advanceTimersByTimeAsync(1000);
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    expect(document.querySelector(".model-row .active")?.textContent).toBe(id);
    expect(saveState()).toBe("All changes saved");
  });

  it("removing a held bundle leaves the replacement and its rules alone", async () => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["shell"] };
    const refresh = await editingAcrossReadings("tools", initial);
    pick("Add to Tools in reading", "file_read");
    await refresh(emptySettings());
    const live = emptySettings();
    live.tools.bundles = { reading: ["web_search"] };
    live.tools.allow = ["reading"];
    await refresh(live);
    expect(buttonNamed("Replace saved bundle")).toBeTruthy();
    vi.useFakeTimers();
    buttonLabelled("Remove the bundle reading").click();
    await vi.advanceTimersByTimeAsync(1000);
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    expect(document.querySelector('[aria-label="Tools in reading"]')?.textContent).toContain("web_search");
    expect(saveState()).toBe("All changes saved");
  });

  it.each(["discard", "replace", "restore"])("waits for a held preset before binding a model until I %s", async action => {
    const key = "proxy:MixedCase-Model";
    const preset = { max_tokens: 5, temperature: null, stop_sequences: [] };
    const initial = configuredProvider();
    initial.generation_presets.fast = preset;
    const refresh = await editingAcrossReadings("generation", initial);
    type(document.querySelector<HTMLInputElement>('input[type="number"]')!, "512");
    const gone = configuredProvider();
    gone.generation_presets.previous = preset;
    gone.models[key].generation_preset = "previous";
    await refresh(gone);
    if (action !== "restore") {
      const replacement = structuredClone(gone);
      replacement.generation_presets.fast = { ...preset, max_tokens: 999 };
      await refresh(replacement);
    }
    vi.useFakeTimers();
    const options = () => [...document.querySelectorAll<HTMLButtonElement>(".model-row button")];
    options().find(b => b.textContent === "fast")!.click();
    await vi.advanceTimersByTimeAsync(1000);
    const save = vi.mocked(settingsApi.saveSettings);
    expect(save).not.toHaveBeenCalled();
    // An unrelated save must keep the prior binding, including in the
    // copy used to recognise edits while the answer was outstanding.
    buttonNamed("+ New").click();
    await vi.advanceTimersByTimeAsync(1000);
    expect(save.mock.calls[0][0].models[key].generation_preset).toBe("previous");
    expect(save.mock.calls[0][0].generation_presets.fast?.max_tokens).toBe(action === "restore" ? undefined : 999);
    expect(document.querySelector(".model-row .active")?.textContent).toBe("fast");
    save.mockClear();
    buttonNamed(action === "discard" ? "Discard my draft" : action === "restore" ? "Restore preset" : "Replace saved preset").click();
    await vi.advanceTimersByTimeAsync(1000);
    if (action === "discard") {
      expect(document.querySelector(".model-row .active")?.textContent).toBe("previous");
      expect(save).not.toHaveBeenCalled();
    } else {
      expect(save.mock.calls[0][0].models[key].generation_preset).toBe("fast");
      expect(save.mock.calls[0][0].generation_presets.fast.max_tokens).toBe(512);
    }
  });

  it.each(["allow", "deny"])("keeps an added %s rule with the held bundle it names", async list => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"] };
    const refresh = await editingAcrossReadings("tools", initial);
    pick("Add to Tools in reading", "web_search");
    await refresh(emptySettings());
    const other = emptySettings();
    other.tools.bundles = { reading: ["shell"] };
    await refresh(other);
    expect(buttonNamed("Replace saved bundle")).toBeTruthy();
    vi.useFakeTimers();
    pick("Add to Tool " + list + " rules", "reading");
    await vi.advanceTimersByTimeAsync(1000);
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    buttonNamed("Discard my draft").click();
    await vi.advanceTimersByTimeAsync(1000);
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    expect(document.querySelector('[aria-label="Tool ' + list + ' rules"]')?.textContent).not.toContain("reading");
  });

  it.each(["levels", "budget", "other name"])("keeps unfinished model %s when a refresh removes the row", async field => {
    const key = "proxy:MixedCase-Model";
    const initial = configuredProvider();
    initial.models[key].aliases = ["first", "other"];
    if (field === "budget") initial.providers.proxy.protocol = "google";
    const refresh = await editingAcrossReadings("providers", initial);
    await openProvider();
    openModelSettings(key);
    const alias = () => document.querySelector<HTMLInputElement>('[aria-label^="Another name for"]')!;
    const level = (name: string) => document.querySelector<HTMLInputElement>('fieldset input[value="' + name + '"]')!;
    const limits = () => document.querySelectorAll<HTMLInputElement>('.effort-control input[type="number"]');
    if (field === "other name") keyIn(alias(), "still typing");
    else {
      flushSync(() => buttonNamed("Change supported effort").click());
      choose(modelSetting(key, "Reasoning control"), field);
      await flushUi();
      if (field === "levels") {
        level("low").click();
        level("high").click();
      } else {
        type(limits()[0], "64");
        type(limits()[1], "1024");
      }
    }
    const gone = structuredClone(initial);
    gone.models = {};
    gone.default_model = "";
    await refresh(gone);
    expect(document.body.textContent).toContain('Model “' + key + '” was removed');
    expect(saveState()).toBe("Changes not saved yet");
    if (field === "other name") {
      expect(alias().value).toBe("still typing");
      alias().dispatchEvent(new Event("change", { bubbles: true }));
    } else {
      if (field === "levels") expect([level("low").checked, level("high").checked]).toEqual([true, true]);
      else expect([...limits()].map(input => input.value)).toEqual(["64", "1024"]);
      buttonNamed("Apply effort control").click();
    }
    vi.useFakeTimers();
    await vi.advanceTimersByTimeAsync(1000);
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    buttonNamed("Restore model").click();
    await vi.advanceTimersByTimeAsync(1000);
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls[0][0].models[key];
    if (field === "other name") expect(sent.aliases).toEqual(["first", "still typing"]);
    else if (field === "levels") expect(sent.capabilities?.effort).toMatchObject({ control: "levels", levels: ["low", "high"] });
    else expect(sent.capabilities?.effort).toMatchObject({ control: "budget", min_tokens: 64, max_tokens: 1024 });
  });

  it("keeps the open effort editor when a save reply removes the whole provider", async () => {
    const key = "proxy:MixedCase-Model";
    await editingAcrossReadings("providers", configuredProvider());
    await openProvider();
    openModelSettings(key);
    let answer!: (live: SettingsResponse) => void;
    vi.mocked(settingsApi.saveSettings).mockImplementationOnce(() => new Promise(resolve => { answer = resolve; }));
    choose(document.querySelector<HTMLSelectElement>("#provider-proxy-api")!, "responses");
    await waitForSaveCall();
    flushSync(() => buttonNamed("Change supported effort").click());
    choose(modelSetting(key, "Reasoning control"), "levels");
    await flushUi();
    document.querySelector<HTMLInputElement>('fieldset input[value="low"]')!.click();
    answer(emptySettings());
    await flushUi();
    expect(document.body.textContent).toContain("Provider “proxy” was removed");
    expect(buttonNamed("Restore model").disabled).toBe(true);
    expect(document.querySelector<HTMLInputElement>('fieldset input[value="low"]')?.checked).toBe(true);
    buttonNamed("Discard provider and model drafts").click();
    await flushUi();
    expect(saveState()).toBe("All changes saved");
  });

  it("keeps a manual model ID still being entered if its provider disappears", async () => {
    const refresh = await editingAcrossReadings("providers", configuredProvider());
    await openProvider();
    const input = () => document.querySelector<HTMLInputElement>("#proxy-manual-model")!;
    keyIn(input(), "my-model");
    await refresh(emptySettings());
    expect(document.body.textContent).toContain("Provider “proxy” was removed");
    expect(input().value).toBe("my-model");
    buttonNamed("Discard my draft").click();
    await flushUi();
    expect(saveState()).toBe("All changes saved");
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
  });

  it.each(["name", "tool"])("keeps a bundle %s being typed when the bundle disappears", async field => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["shell"] };
    const refresh = await editingAcrossReadings("tools", initial);
    const input = () => field === "name"
      ? document.querySelector<HTMLInputElement>('[aria-label="Name of the bundle reading"]')!
      : finder("Add to Tools in reading");
    const text = field === "name" ? "looking" : "file_read";
    keyIn(input(), text);
    await refresh(emptySettings());
    expect(document.body.textContent).toContain("Bundle “reading” was removed");
    expect(input().value).toBe(text);
    vi.useFakeTimers();
    input().dispatchEvent(new Event("change", { bubbles: true }));
    await vi.advanceTimersByTimeAsync(1000);
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    buttonNamed(field === "name" ? "Save as looking" : "Restore bundle").click();
    await vi.advanceTimersByTimeAsync(1000);
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].tools?.bundles).toEqual(
      field === "name" ? { looking: ["shell"] } : { reading: ["shell", "file_read"] });
    expect(saveState()).toBe("All changes saved");
  });

  it("keeps a bundle rename through a save reply and leaves the replacement and its rules alone", async () => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["shell"] };
    const refresh = await editingAcrossReadings("tools", initial);
    const save = vi.mocked(settingsApi.saveSettings);
    let answer!: (live: SettingsResponse) => void;
    save.mockImplementationOnce(() => new Promise(resolve => { answer = resolve; }));
    pick("Add to Tool deny rules", "browser_*");
    await waitForSaveCall();
    const name = document.querySelector<HTMLInputElement>('[aria-label="Name of the bundle reading"]')!;
    keyIn(name, "looking");
    const gone = emptySettings();
    gone.tools.deny = ["browser_*"];
    answer(gone);
    await flushUi();
    expect(document.body.textContent).toContain("Bundle “reading” was removed");
    const other = structuredClone(gone);
    other.tools.bundles = { reading: ["web_search"] };
    other.tools.allow = ["reading"];
    await refresh(other);
    save.mockClear();
    vi.useFakeTimers();
    expect(name.value).toBe("looking");
    name.dispatchEvent(new Event("change", { bubbles: true }));
    await vi.advanceTimersByTimeAsync(1000);
    expect(save).not.toHaveBeenCalled();
    buttonNamed("Save as looking").click();
    await vi.advanceTimersByTimeAsync(1000);
    expect(save.mock.calls[0][0].tools).toMatchObject({
      bundles: { reading: ["web_search"], looking: ["shell"] }, allow: ["reading"], deny: ["browser_*"],
    });
  });

  it("discards choices of a held model for default and light work", async () => {
    const initial = configuredProvider();
    const id = initial.default_model;
    const refresh = await editingAcrossReadings("providers", initial);
    await openProvider();
    openModelSettings(id);
    type(nameField(id), "my name");
    const gone = configuredProvider();
    gone.models = { other: { ...gone.models[id], model_id: "other" } };
    gone.default_model = "other";
    await refresh(gone);
    const other = structuredClone(gone);
    other.models[id] = { ...initial.models[id], aliases: ["their name"] };
    await refresh(other);
    vi.useFakeTimers();
    choose(document.querySelector<HTMLSelectElement>("#default-model")!, id);
    choose(document.querySelector<HTMLSelectElement>("#light-model")!, id);
    await vi.advanceTimersByTimeAsync(1000);
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    buttonNamed("Discard my draft").click();
    await vi.advanceTimersByTimeAsync(1000);
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    expect(document.querySelector<HTMLSelectElement>("#default-model")!.value).toBe("other");
    expect(document.querySelector<HTMLSelectElement>("#light-model")!.value).toBe("");
  });

  it("deletes only my draft when another preset has taken its name", async () => {
    const live = emptySettings();
    live.generation_presets["preset-1"] = { max_tokens: 73, temperature: null, stop_sequences: [] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValueOnce(emptySettings()).mockResolvedValue(live);
    const revision = writable(0);
    const current = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: {
      tab: "generation", get settingsRevision() { return current.current; },
    } });
    await flushUi();
    flushSync(() => buttonNamed("+ New").click());
    revision.set(1);
    await flushUi();
    expect(document.body.textContent).toContain("Preset “preset-1” was added");
    buttonNamed("Delete").click();
    await flushUi();
    expect(document.body.textContent).not.toContain("was added elsewhere");
    buttonNamed("preset-1").click();
    await flushUi();
    expect(document.querySelector<HTMLInputElement>('input[type="number"]')!.value).toBe("73");
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
  });

  it.each(["removed", "added"])("keeps a preset draft when its ID was %s elsewhere, even through a further save", async change => {
    const initial = emptySettings();
    const live = emptySettings();
    const preset = { max_tokens: 73, temperature: null, stop_sequences: [] };
    (change === "removed" ? initial : live).generation_presets["preset-1"] = preset;
    vi.mocked(settingsApi.fetchSettings).mockResolvedValueOnce(initial).mockResolvedValue(live);
    const revision = writable(0);
    const current = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: {
      tab: "generation", get settingsRevision() { return current.current; },
    } });
    await flushUi();
    if (change === "added") flushSync(() => buttonNamed("+ New").click());
    const tokens = () => document.querySelector<HTMLInputElement>('input[type="number"]')!;
    type(tokens(), "512");
    revision.set(1);
    await flushUi();
    expect(document.body.textContent).toContain(`Preset “preset-1” was ${change}`);
    expect(tokens().value).toBe("512");
    buttonNamed("+ New").click();
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls[0][0];
    expect(sent.generation_presets["preset-1"]?.max_tokens).toBe(change === "added" ? 73 : undefined);
    expect(sent.generation_presets["preset-2"]).toBeTruthy();
    await flushUi();
    buttonNamed("preset-1").click();
    await flushUi();
    expect(tokens().value).toBe("512");
    buttonNamed("Discard my draft").click();
    await flushUi();
    if (change === "added") expect(tokens().value).toBe("73");
    else expect(document.body.textContent).not.toContain("preset-1");
  });

  it("keeps a tool addition visible without recreating a bundle renamed elsewhere", async () => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["shell"] };
    const live = emptySettings();
    live.tools.bundles = { renamed: ["shell"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValueOnce(initial).mockResolvedValue(live);
    vi.mocked(settingsApi.fetchSettingsChoices).mockResolvedValue({ catalogues: [{ catalogue: "tool", choices: [
      { value: "file_read", description: "Read a file." },
    ] }] });
    const revision = writable(0);
    const current = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: {
      tab: "tools", get settingsRevision() { return current.current; },
    } });
    await flushUi();
    pick("Add to Tools in reading", "file_read");
    revision.set(1);
    await flushUi();
    expect(document.body.textContent).toContain("Bundle “reading” was removed");
    expect(document.querySelector('[aria-label="Tools in reading"]')?.textContent).toContain("file_read");
    pick("Add to Tools in renamed", "file_read");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].tools?.bundles).toEqual({ renamed: ["shell", "file_read"] });
    buttonNamed("Discard my draft").click();
    await flushUi();
    expect(document.querySelector('[aria-label="Tools in reading"]')).toBeNull();
  });

  it("keeps the effort control with the edited levels through a refresh", async () => {
    const initial = configuredProvider("stored");
    const key = "proxy:MixedCase-Model";
    initial.models[key].capabilities = { effort: { control: "levels", levels: ["high"], can_disable: false } };
    const live = configuredProvider("stored");
    live.models[key].capabilities = { effort: { control: "none" }, supports_tools: true };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValueOnce(initial).mockResolvedValue(live);
    const revision = writable(0);
    const current = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: {
      tab: "providers", get settingsRevision() { return current.current; },
    } });
    await flushUi();
    await openProvider();
    openModelSettings(key);
    buttonNamed("Change supported effort").click();
    await flushUi();
    document.querySelector<HTMLInputElement>('fieldset input[value="low"]')!.click();
    await flushUi();
    buttonNamed("Apply effort control").click();
    revision.set(1);
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].models[key].capabilities).toEqual({
      effort: { control: "levels", levels: ["low", "high"], can_disable: false }, supports_tools: true,
    });
  });

  it.each(["refresh", "save reply"])("keeps the primary name first through a %s", async (when) => {
    const id = "proxy:MixedCase-Model";
    const initial = configuredProvider("stored");
    initial.models[id].aliases = ["mixed", "mm", "quick"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    const revision = writable(0);
    const current = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: {
      tab: "providers", get settingsRevision() { return current.current; },
    } });
    await flushUi();
    await openProvider();
    openModelSettings(id);
    const live = configuredProvider("stored");
    live.models[id].aliases = ["mixed", "mm", "quicker"];
    let finish!: (response: SettingsResponse) => void;
    if (when === "save reply") {
      vi.mocked(settingsApi.saveSettings).mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
      type(nameField(id), "first edit");
      await waitForSaveCall();
      vi.mocked(settingsApi.saveSettings).mockClear();
      live.models[id].aliases[0] = "first edit";
    }
    type(nameField(id), "renamed");
    if (when === "refresh") {
      vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
      revision.set(1);
    } else finish(live);
    await flushUi();
    expect(nameField(id).value).toBe("renamed");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].models[id].aliases).toEqual(["renamed", "mm", "quick"]);
  });

  it("takes a model's name away when its field is emptied, and shows and removes the other names it answers to", async () => {
    const settings = configuredProvider("stored");
    settings.models["proxy:MixedCase-Model"].aliases = ["mixed", "mm", "quick"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    openModelSettings("proxy:MixedCase-Model");
    const others = () => [...document.querySelectorAll<HTMLInputElement>('input[aria-label="Another name for proxy:MixedCase-Model"]')].map((input) => input.value);
    expect(others()).toEqual(["mm", "quick"]);

    flushSync(() => document.querySelector<HTMLButtonElement>('button[aria-label="Remove the name mm from proxy:MixedCase-Model"]')!.click());
    expect(others()).toEqual(["quick"]);
    const other = document.querySelector<HTMLInputElement>('input[aria-label="Another name for proxy:MixedCase-Model"]')!;
    other.value = "speedy"; other.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    expect(others()).toEqual(["speedy"]);

    type(nameField("proxy:MixedCase-Model"), "");
    flushSync();
    // With no name of its own the row goes by the provider's id for the
    // model again, and the name that was second is the one shown.
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models["proxy:MixedCase-Model"].aliases).toEqual(["speedy"]);
  });

  it("keeps a model's other names where they are while its name is emptied and typed again", async () => {
    const settings = configuredProvider("stored");
    settings.models["proxy:MixedCase-Model"].aliases = ["Big one", "big", "quick"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    openModelSettings("proxy:MixedCase-Model");
    const field = () => nameField("proxy:MixedCase-Model");
    const others = () => [...document.querySelectorAll<HTMLInputElement>('input[aria-label="Another name for proxy:MixedCase-Model"]')].map((input) => input.value);
    const draft = () => vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models["proxy:MixedCase-Model"].aliases;
    const help = () => document.getElementById("proxy:MixedCase-Model-name-help")!.textContent;
    expect(help()).toContain("Leave it empty and the model is shown by the first of its other names.");

    // Emptied on the way to another name: the field stays empty, and no
    // other name moves into it or leaves the list beneath.
    type(field(), "");
    flushSync();
    expect(field().value).toBe("");
    expect(others()).toEqual(["big", "quick"]);

    // The new name goes in front of the others, none of which is lost.
    type(field(), "Bigger");
    flushSync();
    expect(field().value).toBe("Bigger");
    expect(others()).toEqual(["big", "quick"]);
    await waitForSaveCall();
    expect(draft()).toEqual(["Bigger", "big", "quick"]);

    // A name typed through one of the others takes its place only while it
    // is that name, and gives it back as the typing goes on.
    type(field(), "big");
    flushSync();
    expect(others()).toEqual(["quick"]);
    type(field(), "bigg");
    flushSync();
    expect(others()).toEqual(["big", "quick"]);

    // Left empty, the model is shown by the first of its other names, and
    // the field says so once it is left.
    type(field(), "");
    flushSync();
    field().dispatchEvent(new FocusEvent("blur"));
    flushSync();
    expect(field().value).toBe("big");
    expect(others()).toEqual(["quick"]);
    await vi.waitFor(() => expect(draft()).toEqual(["big", "quick"]));
  });

  it("refuses a name another model has as it is typed, with the reason, and saves the model as it was", async () => {
    const settings = configuredProvider("stored");
    settings.models["proxy:other"] = { provider_id: "proxy", model_id: "other", aliases: ["Workhorse"], generation_preset: null };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    openModelSettings("proxy:MixedCase-Model");

    type(nameField("proxy:MixedCase-Model"), "Workhorse");
    flushSync();
    expect(fieldError(nameField("proxy:MixedCase-Model"))?.textContent).toBe("“Workhorse” is already a name of proxy:other. Two models cannot share a name. This name is not saved: give the model another.");
    expect(nameField("proxy:MixedCase-Model").getAttribute("aria-invalid")).toBe("true");
    await new Promise((resolve) => setTimeout(resolve, 850));
    await flushUi();
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    // Leaving with the refused name in its field is leaving something unsaved.
    const event = new Event("beforeunload", { cancelable: true });
    window.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(true);

    // Another model's key is refused the same way.
    type(nameField("proxy:MixedCase-Model"), "proxy:other");
    flushSync();
    expect(fieldError(nameField("proxy:MixedCase-Model"))?.textContent).toContain("“proxy:other” is the key of another model.");

    type(nameField("proxy:MixedCase-Model"), "Workhorse two");
    flushSync();
    expect(fieldError(nameField("proxy:MixedCase-Model"))).toBeNull();
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models["proxy:MixedCase-Model"].aliases).toEqual(["Workhorse two"]);
  });

  it("refuses a name held by a model whose own new name was refused, so the save still goes through", async () => {
    const settings = configuredProvider("stored");
    settings.models["proxy:MixedCase-Model"].aliases = ["x"];
    settings.models["proxy:other"] = { provider_id: "proxy", model_id: "other", aliases: ["y"], generation_preset: null };
    settings.models["proxy:third"] = { provider_id: "proxy", model_id: "third", aliases: ["z"], generation_preset: null };
    settings.models["proxy:fourth"] = { provider_id: "proxy", model_id: "fourth", aliases: [], generation_preset: null };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();

    // The second model is given the third's name, which is refused: it is
    // saved still answering to y.
    openModelSettings("proxy:other");
    type(nameField("proxy:other"), "z");
    flushSync();
    expect(fieldError(nameField("proxy:other"))?.textContent).toContain("“z” is already a name of proxy:third.");

    // So y is not free for the first, though no field shows it any more.
    openModelSettings("proxy:MixedCase-Model");
    type(nameField("proxy:MixedCase-Model"), "y");
    flushSync();
    expect(fieldError(nameField("proxy:MixedCase-Model"))?.textContent).toBe("“y” is already a name of proxy:other. Two models cannot share a name. This name is not saved: give the model another.");

    // Another change saves, with both models as they were and no name shared.
    openModelSettings("proxy:fourth");
    type(nameField("proxy:fourth"), "four");
    flushSync();
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].models;
    expect(sent["proxy:MixedCase-Model"].aliases).toEqual(["x"]);
    expect(sent["proxy:other"].aliases).toEqual(["y"]);
    expect(sent["proxy:third"].aliases).toEqual(["z"]);
    expect(sent["proxy:fourth"].aliases).toEqual(["four"]);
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

  it("tells apart default model choices from providers sharing a name", async () => {
    const settings = configuredProvider();
    settings.providers.second = { ...settings.providers.proxy };
    settings.models["second:MixedCase-Model"] = { provider_id: "second", model_id: "MixedCase-Model", aliases: [], generation_preset: null };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    const titles = [...document.querySelectorAll<HTMLOptionElement>("#default-model option")].map((option) => option.title);
    expect(titles).toContain("proxy:MixedCase-Model · Homelab proxy (proxy)");
    expect(titles).toContain("second:MixedCase-Model · Homelab proxy (second)");
  });

  it("shows readable default labels and disables selecting the current model again", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider());
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } }); await flushUi();
    await openProvider();
    const choice = document.querySelector<HTMLSelectElement>("#default-model")!;
    expect(choice.labels[0]?.textContent).toBe("Default model");
    expect(choice.value).toBe("proxy:MixedCase-Model");
    expect(choice.selectedOptions[0].textContent).toBe("MixedCase-Model");
    expect(choice.selectedOptions[0].title).toBe("proxy:MixedCase-Model · Homelab proxy");
    // The default model's own row says it is the default and offers no
    // second pick of it.
    const row = offerSwitch("proxy:MixedCase-Model")!.closest("li")!;
    expect(row.querySelector(".tag")?.textContent).toBe("Default");
    expect([...row.querySelectorAll("button")].map((button) => button.textContent?.trim())).not.toContain("Make default");
  });

  it("says when Swage chose the default, and makes a pick of that same model the owner's", async () => {
    const settings = configuredProvider("stored");
    settings.default_model_automatic = true;
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } }); await flushUi();
    expect(document.querySelector(".automatic-default")?.textContent).toBe("Chosen automatically from available models, and replaced if it stops being offered. Select a model to keep your own choice.");

    choose(document.querySelector<HTMLSelectElement>("#default-model")!, settings.default_model);
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0];
    expect(sent.default_model).toBe(settings.default_model);
    expect(sent.default_model_automatic).toBe(false);
    expect(sent.model_baseline?.default_model_automatic).toBe(true);
  });

  it("saves a Light work model beside the default, and none clears it", async () => {
    const settings = configuredProvider();
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } }); await flushUi();
    const light = document.querySelector<HTMLSelectElement>("#light-model")!;
    expect(light.labels[0]?.textContent).toBe("Light work model");
    expect(light.value).toBe("");
    expect(light.selectedOptions[0].textContent).toBe("None (use the session's model)");

    choose(light, settings.default_model);
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0];
    expect(sent.light_model).toBe(settings.default_model);
    expect(sent.default_model).toBe(settings.default_model);
    expect(sent.model_baseline?.light_model).toBe("");
  });

  it("removing the Light work model's provider leaves light work on the conversation's model", async () => {
    const settings = configuredProvider();
    settings.light_model = settings.default_model;
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } }); await flushUi();
    await openProvider();
    const name = settings.providers[settings.models[settings.default_model].provider_id].display_name;

    flushSync(() => buttonNamed("Remove this provider…").click());
    document.querySelector<HTMLButtonElement>(`[aria-label="Remove provider ${name}"]`)!.click();
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0];
    expect(sent.light_model).toBe("");
    expect(sent.model_baseline?.light_model).toBe(settings.default_model);
  });

  it("orders provider and model choices deterministically despite input insertion order", async () => {
    const settings = configuredProvider();
    settings.providers = { zulu: { ...settings.providers.proxy, display_name: "Zulu" }, alpha: { ...settings.providers.proxy, display_name: "Alpha" } };
    settings.models = { z: { ...settings.models[settings.default_model], provider_id: "zulu", model_id: "Z" }, a: { ...settings.models[settings.default_model], provider_id: "alpha", model_id: "A" } };
    settings.default_model = "a"; settings.default_provider = "alpha";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } }); await flushUi();
    expect([...document.querySelectorAll("section[data-provider-id] h2")].map((node) => node.textContent)).toEqual(["Alpha", "Zulu"]);
    expect([...document.querySelectorAll<HTMLOptGroupElement>("#default-model optgroup")].map((group) => group.label)).toEqual(["Alpha", "Zulu"]);
    expect([...document.querySelectorAll<HTMLOptionElement>("#default-model option")].map((option) => option.title)).toEqual(["a · Alpha", "z · Zulu"]);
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

  it("labels pasted credentials as unsaved and preserves edits made during a save", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("stored"));
    let release!: (value: SettingsResponse) => void;
    vi.mocked(settingsApi.saveSettings).mockImplementationOnce(() => new Promise((resolve) => { release = resolve; }));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } }); await flushUi();
    await openProvider();
    const key = document.querySelector<HTMLInputElement>('input[type="password"]')!;
    key.value = "replacement-key"; key.dispatchEvent(new Event("input", { bubbles: true })); await flushUi();
    expect(document.body.textContent).toContain("Key not saved yet");
    await waitForSaveCall();
    const url = document.querySelector<HTMLInputElement>('.provider-section input[type="text"]')!;
    url.value = "https://Later.Example/v1"; url.dispatchEvent(new Event("input", { bubbles: true })); await flushUi();
    release(configuredProvider("stored")); await flushUi();
    expect(document.querySelector<HTMLInputElement>('.provider-section input[type="text"]')?.value).toBe("https://Later.Example/v1");
    expect(document.querySelector<HTMLInputElement>('input[type="password"]')?.value).toBe("");
  });

  it("keeps rejected credential edits visibly unsaved", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("environment"));
    vi.mocked(settingsApi.saveSettings).mockRejectedValue(new Error("Save rejected"));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } }); await flushUi();
    await openProvider();
    const input = document.querySelector<HTMLInputElement>('input[type="password"]')!;
    input.value = "edited-key"; input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForSaveCall(); await flushUi();
    expect(document.body.textContent).toContain("Key not saved yet");
    expect(document.body.textContent).toContain("Save rejected");
    expect(saveState()).toBe("Not saved");
    expect(input.value).toBe("edited-key");
    await new Promise((resolve) => setTimeout(resolve, 1600));
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(1);
    input.value = "corrected-key"; input.dispatchEvent(new Event("input", { bubbles: true }));
    await new Promise((resolve) => setTimeout(resolve, 800));
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(2);
    await new Promise((resolve) => setTimeout(resolve, 800));
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(2);
    await unmount(component); component = undefined; await flushUi();
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(2);
  });

  function offerSavedKey() {
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [{ id: "chosen", name: "Proxy credential", reference: "secret:chosen", material_kind: "provider_key", owner_kind: "provider", backend_kind: "managed", scope_kind: "global", scope_id: null, metadata: {}, details: {}, status: "active", created_at: "2026-01-01", updated_at: "2026-01-01", revoked_at: null, revealed_value: null }], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
  }

  function changeKey(source: "paste" | "selection") {
    if (source === "paste") type(document.querySelector<HTMLInputElement>("#provider-proxy-key")!, "replacement");
    else choose(document.querySelector<HTMLSelectElement>('select[aria-label^="Use another saved key"]')!, "secret:chosen");
  }

  it.each(["environment", "selected", "shared", "own", "refreshed"] as const)("restores the %s key when cancelling a paste after leaving Providers", async source => {
    const original = configuredProvider(source === "environment" || source === "refreshed" ? "environment" : "stored");
    if (source === "shared") original.providers.second = { ...original.providers.proxy, display_name: "Second proxy" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(original);
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [{
      id: "existing", name: "Saved credential", reference: "secret:existing", material_kind: "provider_key",
      owner_kind: "provider", backend_kind: "managed", scope_kind: "global",
      metadata: source === "selected" ? {} : { provider_id: "proxy" }, details: {},
      status: "active", created_at: "2026-01-01", updated_at: "2026-01-01",
    }], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
    const tab = writable<"tools" | "providers">("providers");
    const active = fromStore(tab);
    const revision = writable(0);
    const live = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: {
      get tab() { return active.current; }, get settingsRevision() { return live.current; },
    } });
    await flushUi();
    await openProvider();
    const url = () => document.querySelector<HTMLInputElement>("#provider-proxy-base-url")!;
    const key = () => document.querySelector<HTMLInputElement>("#provider-proxy-key")!;
    type(url(), "next.example");
    type(key(), "temporary");
    tab.set("tools");
    await flushUi();
    expect(key()).toBeNull();
    const current = source === "refreshed" ? configuredProvider("stored") : original;
    if (source === "refreshed") {
      vi.mocked(settingsApi.fetchSettings).mockResolvedValue(current);
      revision.set(1);
      await flushUi();
    }
    tab.set("providers");
    await flushUi();
    await openProvider();
    expect(key().value).toBe("temporary");
    type(key(), "");
    type(url(), original.providers.proxy.base_url!);
    await flushUi();
    if (source === "refreshed") buttonNamed("Use this key at this address").click();
    await openProvider();
    // Make a separate edit so the submitted credential is observable even
    // when cancelling the paste left nothing else to save.
    type(url(), "https://proxy.example/v2");
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers.proxy;
    expect(sent.api_key ?? "").toBe("");
    expect(sent.api_key_env).toBe(current.providers.proxy.api_key_env);
    expect(sent.api_key_secret_ref).toBe(current.providers.proxy.api_key_secret_ref);
  });

  it("keeps the selected key behind a paste when an unfinished address saves the new provider without a key", async () => {
    offerSavedKey();
    const store = vi.mocked(settingsApi.saveSettings).getMockImplementation()!;
    vi.mocked(settingsApi.saveSettings).mockImplementationOnce(async payload => {
      const answer = await store(payload);
      // The gateway can return null for a draft's omitted adapter.
      answer.providers.openrouter.adapter = null;
      answer.providers.openrouter.api = null;
      return answer;
    });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    buttonContaining("Add provider").click();
    await flushUi();
    buttonContaining("OpenRouter").click();
    await flushUi();
    changeKey("selection");
    const url = document.querySelector<HTMLInputElement>("#provider-openrouter-base-url")!;
    const key = document.querySelector<HTMLInputElement>("#provider-openrouter-key")!;
    type(url, "not-an-address");
    type(key, "temporary");
    await waitForSaveCall();
    await flushUi();
    const save = vi.mocked(settingsApi.saveSettings);
    expect(save).toHaveBeenCalledTimes(1);
    expect(save.mock.calls[0][0].providers.openrouter.api_key_secret_ref).toBeFalsy();
    expect(save.mock.calls[0][0].providers.openrouter.api_key).toBeFalsy();
    expect(key.value).toBe("temporary");
    type(key, "");
    await flushUi();
    expect(descriptionOf(key)).toContain("After saving, this provider will use the saved key");
    save.mockClear();
    type(url, "https://chosen.example");
    await waitForSaveCall();
    const sent = save.mock.calls[0][0].providers.openrouter;
    expect(sent.api_key_secret_ref).toBe("secret:chosen");
    expect(sent.api_key).toBeFalsy();
  });

  function providerForPaste(source: "own" | "shared" | "environment" | "none") {
    const initial = configuredProvider(source === "own" || source === "shared" ? "stored" : source);
    if (source === "shared") initial.providers.second = { ...initial.providers.proxy, display_name: "Second" };
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [
      { id: "existing", name: "Original key", reference: "secret:existing", material_kind: "provider_key",
        owner_kind: "provider", backend_kind: "managed", scope_kind: "global", metadata: { provider_id: "proxy" }, details: {},
        status: "active", created_at: "2026-01-01", updated_at: "2026-01-01" },
      { id: "theirs", name: "Other key", reference: "secret:theirs", material_kind: "provider_key",
        owner_kind: "provider", backend_kind: "managed", scope_kind: "global", metadata: { provider_id: "proxy" }, details: {},
        status: "active", created_at: "2026-01-02", updated_at: "2026-01-02" },
    ], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
    return initial;
  }

  for (const source of ["own", "shared", "environment"] as const) {
    it.each(["before removal", "after removal", "under review"])(
      `restores the ${source} key after clearing a paste made %s`, async when => {
        const initial = providerForPaste(source);
        const original = structuredClone(initial.providers.proxy);
        const refresh = await editingAcrossReadings("providers", initial);
        await openProvider("proxy");
        const key = document.querySelector<HTMLInputElement>("#provider-proxy-key")!;
        if (when === "after removal") type(document.querySelector<HTMLInputElement>("#provider-proxy-base-url")!, "https://mine.example");
        else type(key, "temporary");
        if (when === "under review") {
          const moved = configuredProvider(source === "environment" ? "environment" : "stored");
          moved.providers.proxy.base_url = "https://moved.example";
          await refresh(moved);
          expect(buttonNamed("Keep current key")).toBeTruthy();
        }
        const gone = emptySettings();
        if (source === "shared") gone.providers.second = { ...original, display_name: "Second" };
        await refresh(gone);
        if (when === "after removal") type(key, "temporary");
        type(key, "");
        await flushUi();
        expect(descriptionOf(key)).toContain(source === "environment" ? "PROXY_KEY" : "Original key");
        vi.useFakeTimers();
        buttonNamed("Restore provider").click();
        await vi.advanceTimersByTimeAsync(1000);
        const save = vi.mocked(settingsApi.saveSettings);
        if (when === "under review") {
          expect(save).not.toHaveBeenCalled();
          buttonNamed("Apply key change to this address").click();
          await vi.advanceTimersByTimeAsync(1000);
        }
        expect(save).toHaveBeenCalledTimes(1);
        const sent = save.mock.calls[0][0].providers.proxy;
        expect(sent.api_key_secret_ref).toBe(original.api_key_secret_ref);
        expect(sent.api_key_env).toBe(original.api_key_env);
        expect(sent.api_key).toBeFalsy();
        expect(sent.base_url).toBe(when === "under review" ? "https://moved.example"
          : when === "after removal" ? "https://mine.example" : original.base_url);
        if (source === "shared") expect(save.mock.calls[0][0].providers.second.api_key_secret_ref).toBe("secret:existing");
      });
  }

  it.each(["own", "shared", "environment", "none"] as const)(
    "clearing a paste keeps the %s choice separate from a provider added under the same name", async source => {
      const initial = providerForPaste(source);
      const original = structuredClone(initial.providers.proxy);
      const refresh = await editingAcrossReadings("providers", initial);
      await openProvider("proxy");
      const key = document.querySelector<HTMLInputElement>("#provider-proxy-key")!;
      type(key, "temporary");
      await refresh(emptySettings());
      const other = configuredProvider("stored");
      other.providers.proxy.base_url = "https://theirs.example";
      other.providers.proxy.api_key_secret_ref = "secret:theirs";
      await refresh(other);
      type(key, "");
      await flushUi();
      expect(document.body.textContent).toContain("The saved provider uses https://theirs.example");
      expect(descriptionOf(key)).toContain("Other key");
      expect(descriptionOf(key)).toContain(source === "environment" ? "PROXY_KEY" : source === "none" ? "will use no key" : "Original key");
      vi.useFakeTimers();
      await vi.advanceTimersByTimeAsync(1000);
      const save = vi.mocked(settingsApi.saveSettings);
      expect(save).not.toHaveBeenCalled();
      buttonNamed("Replace saved provider").click();
      await vi.advanceTimersByTimeAsync(1000);
      expect(save).toHaveBeenCalledTimes(1);
      const sent = save.mock.calls[0][0];
      expect(sent.model_baseline?.providers.proxy).toMatchObject({
        api_key_secret_ref: "secret:theirs", base_url: "https://theirs.example",
      });
      expect(sent.providers.proxy).toMatchObject({
        base_url: original.base_url, api_key_secret_ref: original.api_key_secret_ref, api_key_env: original.api_key_env,
      });
      expect(JSON.stringify(sent)).not.toContain("temporary");
      expect(JSON.stringify(sent)).not.toContain("keyBeforePaste");
    });

  it.each(["saved", "selection", "no key"])("keeps the %s choice behind a paste through a save reply that removes the provider", async source => {
    const initial = providerForPaste("environment");
    initial.providers.spare = { ...configuredProvider().providers.proxy, display_name: "Spare" };
    await editingAcrossReadings("providers", initial);
    await openProvider("proxy");
    await openProvider("spare");
    const save = vi.mocked(settingsApi.saveSettings);
    let answer!: (live: SettingsResponse) => void;
    save.mockImplementationOnce(() => new Promise(resolve => { answer = resolve; }));
    choose(document.querySelector<HTMLSelectElement>("#provider-spare-api")!, "responses");
    await waitForSaveCall();
    if (source === "selection") {
      choose(document.querySelector<HTMLSelectElement>('select[aria-label^="Use another saved key"]')!, "secret:existing");
    } else if (source === "no key") buttonLabelled("Use no key for Homelab proxy").click();
    const key = document.querySelector<HTMLInputElement>("#provider-proxy-key")!;
    type(key, "temporary");
    const gone = emptySettings();
    gone.providers.spare = { ...initial.providers.spare, api: "responses" };
    answer(gone);
    await flushUi();
    expect(key.value).toBe("temporary");
    save.mockClear();
    type(key, "");
    vi.useFakeTimers();
    buttonNamed("Restore provider").click();
    await vi.advanceTimersByTimeAsync(1000);
    expect(save).toHaveBeenCalledTimes(1);
    expect(save.mock.calls[0][0].providers.proxy).toMatchObject({
      api_key_secret_ref: source === "selection" ? "secret:existing" : null,
      api_key_env: source === "saved" ? "PROXY_KEY" : null,
    });
    expect(save.mock.calls[0][0].providers.proxy.api_key).toBeFalsy();
  });

  it("keeps the old choice if I replace the provider before clearing a paste still awaiting review", async () => {
    const initial = providerForPaste("environment");
    const moved = structuredClone(initial);
    moved.providers.proxy.base_url = "https://moved.example";
    const refresh = await editingAcrossReadings("providers", initial);
    await openProvider();
    const key = document.querySelector<HTMLInputElement>("#provider-proxy-key")!;
    type(key, "temporary");
    await refresh(moved);
    await refresh(emptySettings());
    const other = configuredProvider("stored");
    other.providers.proxy.api_key_secret_ref = "secret:theirs";
    other.providers.proxy.base_url = "https://theirs.example";
    await refresh(other);
    vi.useFakeTimers();
    buttonNamed("Replace saved provider").click();
    await vi.advanceTimersByTimeAsync(1000);
    type(key, "");
    await vi.advanceTimersByTimeAsync(1000);
    expect(descriptionOf(key)).toContain("PROXY_KEY");
    expect(document.body.textContent).toContain("https://theirs.example");
    const save = vi.mocked(settingsApi.saveSettings);
    expect(save).not.toHaveBeenCalled();
    buttonNamed("Apply key change to this address").click();
    await vi.advanceTimersByTimeAsync(1000);
    expect(save.mock.calls[0][0].providers.proxy).toMatchObject({
      api_key_env: "PROXY_KEY", api_key_secret_ref: null, base_url: "https://moved.example",
    });
  });

  it.each([
    ["paste", "changed"], ["address", "changed"], ["paste", "unknown"], ["address", "unchanged"],
  ])("checks a key under the same reference after removal (%s, %s)", async (edit, version) => {
    const initial = providerForPaste("own");
    if (version !== "unknown") initial.providers.proxy.key_updated_at = "2026-01-01T00:00:00Z";
    const other = structuredClone(initial);
    other.providers.proxy.base_url = "https://theirs.example";
    if (version === "changed") other.providers.proxy.key_updated_at = "2026-01-02T00:00:00Z";
    const refresh = await editingAcrossReadings("providers", initial);
    await openProvider();
    const key = document.querySelector<HTMLInputElement>("#provider-proxy-key")!;
    if (edit === "paste") type(key, "temporary");
    else type(document.querySelector<HTMLInputElement>("#provider-proxy-base-url")!, "https://mine.example");
    await refresh(emptySettings());
    await refresh(other);
    if (edit === "paste") type(key, "");
    vi.useFakeTimers();
    buttonNamed("Replace saved provider").click();
    await vi.advanceTimersByTimeAsync(1000);
    const save = vi.mocked(settingsApi.saveSettings);
    const destination = edit === "paste" ? "https://Proxy.Example/v1" : "https://mine.example";
    if (version !== "unchanged") {
      expect(save).not.toHaveBeenCalled();
      expect(document.body.textContent).toContain(version === "changed" ? "key changed elsewhere" : "may have changed");
      expect(document.body.textContent).toContain("https://theirs.example");
      expect(document.body.textContent).toContain(destination);
      buttonNamed("Use this key at this address").click();
      await vi.advanceTimersByTimeAsync(1000);
    }
    expect(save.mock.calls[0][0].providers.proxy).toMatchObject({ base_url: destination, api_key_secret_ref: "secret:existing" });
    expect(save.mock.calls[0][0].model_baseline?.key_updates?.proxy).toBe(other.providers.proxy.key_updated_at);
  });

  it.each(["discard", "restore", "remove after restore"])("holds a paste when a provider disappears during key review until I %s", async action => {
    const original = configuredProvider("environment");
    const changed = structuredClone(original);
    changed.providers.proxy.base_url = "https://changed.example";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValueOnce(original).mockResolvedValueOnce(changed).mockResolvedValue(emptySettings());
    const revision = writable(0);
    const current = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: {
      tab: "providers", get settingsRevision() { return current.current; },
    } });
    await flushUi();
    await openProvider();
    const key = document.querySelector<HTMLInputElement>("#provider-proxy-key")!;
    type(key, "temporary");
    revision.set(1);
    await flushUi();
    expect(buttonNamed("Keep current key")).toBeTruthy();
    revision.set(2);
    await flushUi();
    expect(document.body.textContent).toContain("Provider “proxy” was removed");
    expect(descriptionOf(key)).toContain("This provider was removed and uses no key.");
    expect(document.body.textContent).not.toContain("Keep current key");
    expect(key.value).toBe("temporary");
    expect(document.body.textContent).not.toContain("temporary");
    vi.useFakeTimers();
    await vi.advanceTimersByTimeAsync(1000);
    const save = vi.mocked(settingsApi.saveSettings);
    expect(save).not.toHaveBeenCalled();
    if (action === "discard") {
      buttonNamed("Discard my draft").click();
      await vi.advanceTimersByTimeAsync(1000);
      expect(document.querySelector("#provider-proxy-key")).toBeNull();
      expect(save).not.toHaveBeenCalled();
    } else {
      buttonNamed("Restore provider").click();
      await vi.advanceTimersByTimeAsync(1000);
      expect(save).not.toHaveBeenCalled();
      expect(document.body.textContent).toContain("https://changed.example");
      if (action === "remove after restore") {
        flushSync(() => buttonNamed("Remove this provider…").click());
        document.querySelector<HTMLButtonElement>('[aria-label^="Remove provider "]')!.click();
        await vi.advanceTimersByTimeAsync(1000);
        expect(document.querySelector("#provider-proxy-key")).toBeNull();
        expect(saveState()).toBe("All changes saved");
        expect(save).not.toHaveBeenCalled();
        return;
      }
      buttonNamed("Apply key change to this address").click();
      await vi.advanceTimersByTimeAsync(1000);
      expect(save.mock.calls[0][0].providers.proxy).toMatchObject({ api_key: "temporary", base_url: "https://changed.example" });
    }
  });

  it.each(["cancel", "save"])("keeps the first key choice on a new provider separate from a paste across tabs (%s)", async action => {
    offerSavedKey();
    const tab = writable<"tools" | "providers">("providers");
    const active = fromStore(tab);
    component = mount(SettingsPage, { target: document.body, props: { get tab() { return active.current; } } });
    await flushUi();
    buttonContaining("Add provider").click();
    await flushUi();
    buttonContaining("OpenRouter").click();
    await flushUi();
    choose(document.querySelector<HTMLSelectElement>('select[aria-label^="Use another saved key"]')!, "secret:chosen");
    const key = () => document.querySelector<HTMLInputElement>("#provider-openrouter-key")!;
    type(key(), "temporary");
    tab.set("tools");
    await flushUi();
    tab.set("providers");
    await flushUi();
    await openProvider("openrouter");
    expect(key().value).toBe("temporary");
    if (action === "cancel") type(key(), "");
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls[0][0].providers.openrouter;
    expect(sent.api_key_secret_ref).toBe(action === "cancel" ? "secret:chosen" : null);
    expect(sent.api_key ?? "").toBe(action === "cancel" ? "" : "temporary");
  });

  it.each(["selection", "paste"] as const)("distinguishes the current key from a %s waiting for a valid address", async source => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("environment"));
    offerSavedKey();
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const url = document.querySelector<HTMLInputElement>("#provider-proxy-base-url")!;
    const key = document.querySelector<HTMLInputElement>("#provider-proxy-key")!;
    type(url, "new.example");
    changeKey(source);
    await flushUi();
    expect(descriptionOf(key)).toContain("environment variable PROXY_KEY");
    expect(descriptionOf(key)).toContain(source === "selection" ? "After saving, this provider will use the saved key “Proxy credential”" : "The key you entered");
    expect(descriptionOf(key)).not.toContain("replacement");
    expect(providerHead("proxy").textContent).toContain("Key from the environment");
    expect(document.querySelector(".key-val .credential-status")?.textContent).toContain("Key not saved yet");
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    type(url, "https://new.example");
    await waitForSaveCall();
    await flushUi();
    expect(descriptionOf(key)).not.toContain("PROXY_KEY");
    if (source === "selection") expect(descriptionOf(key)).toContain("This provider uses the saved key “Proxy credential”");
  });

  it("keeps a rejected saved key selection separate from the current no-key setting", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("none"));
    vi.mocked(settingsApi.saveSettings).mockRejectedValueOnce(new Error("Save rejected"));
    offerSavedKey();
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    changeKey("selection");
    await waitForSaveCall();
    await flushUi();
    const key = document.querySelector<HTMLInputElement>("#provider-proxy-key")!;
    expect(descriptionOf(key)).toContain("This provider has no key yet.");
    expect(descriptionOf(key)).toContain("After saving, this provider will use the saved key “Proxy credential”");
    expect(providerHead("proxy").textContent).toContain("No key");
    expect(document.body.textContent).toContain("Key not saved yet");
  });

  for (const [protocol, destination] of [
    ["openai", "https://api.openai.com/v1"],
    ["openai-responses", "https://api.openai.com/v1"],
    ["anthropic", "https://api.anthropic.com"],
    ["google", "https://generativelanguage.googleapis.com"],
    ["openrouter", "https://openrouter.ai/api/v1"],
  ] as const) {
    it.each(["paste", "selection"] as const)(`shows the ${protocol} default before confirming a %s after a proxy is removed`, async source => {
      const original = configuredProvider("environment");
      original.providers.proxy.protocol = protocol;
      vi.mocked(settingsApi.fetchSettings).mockResolvedValue(original);
      offerSavedKey();
      const revision = writable(0);
      const live = fromStore(revision);
      component = mount(SettingsPage, { target: document.body, props: {
        tab: "providers", get settingsRevision() { return live.current; },
      } });
      await flushUi();
      await openProvider();
      changeKey(source);
      const updated = configuredProvider("environment");
      updated.providers.proxy.protocol = protocol;
      updated.providers.proxy.base_url = null;
      vi.mocked(settingsApi.fetchSettings).mockResolvedValue(updated);
      revision.set(1);
      await vi.waitFor(() => expect(document.body.textContent).toContain("address changed elsewhere"));
      const url = document.querySelector<HTMLInputElement>("#provider-proxy-base-url")!;
      expect(url.value).toBe("");
      const key = document.querySelector<HTMLInputElement>("#provider-proxy-key")!;
      expect(descriptionOf(key)).toContain("environment variable PROXY_KEY");
      if (source === "selection") expect(descriptionOf(key)).toContain("After saving, this provider will use the saved key “Proxy credential”");
      expect(url.placeholder).toBe(destination);
      expect(descriptionOf(url)).toContain(destination);
      expect(document.querySelector(".provider-section [role=alert]")?.textContent).toContain(destination);
      expect(settingsApi.saveSettings).not.toHaveBeenCalled();
      buttonNamed("Apply key change to this address").click();
      await waitForSaveCall();
      expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].providers.proxy).toMatchObject({
        base_url: null,
        ...(source === "paste" ? { api_key: "replacement" } : { api_key_secret_ref: "secret:chosen" }),
      });
    });
  }

  it.each([
    ["openai", "paste", "https://next.example"],
    ["anthropic", "selection", "https://next.example"],
    ["google", "paste", ""],
    ["openrouter", "selection", ""],
  ] as const)("holds the %s key (%s) until the address edit finishes", async (protocol, source, destination) => {
    const original = configuredProvider("environment");
    original.providers.proxy.protocol = protocol;
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(original);
    offerSavedKey();
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const url = document.querySelector<HTMLInputElement>("#provider-proxy-base-url")!;
    type(url, "next.example");
    changeKey(source);
    url.focus();
    type(url, "");
    await new Promise(resolve => setTimeout(resolve, 850));
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    expect(saveState()).toBe("Changes not saved yet");
    if (destination) {
      type(url, "https://next");
      await new Promise(resolve => setTimeout(resolve, 850));
      expect(settingsApi.saveSettings).not.toHaveBeenCalled();
      type(url, destination);
    }
    if (source === "paste") url.blur();
    else url.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].providers.proxy).toMatchObject({
      base_url: destination || null, api_key_env: null,
      ...(source === "paste" ? { api_key: "replacement" } : { api_key_secret_ref: "secret:chosen" }),
    });
  });

  it.each(["paste", "selection"] as const)("discards both the local address and key on Keep current key after a %s", async source => {
    const original = configuredProvider("environment");
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(original);
    offerSavedKey();
    const revision = writable(0);
    const live = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: {
      tab: "providers", get settingsRevision() { return live.current; },
    } });
    await flushUi();
    await openProvider();
    const url = document.querySelector<HTMLInputElement>("#provider-proxy-base-url")!;
    url.focus();
    type(url, "https://mine.example");
    url.blur();
    changeKey(source);
    const changed = configuredProvider("environment");
    changed.providers.proxy.base_url = "https://theirs.example";
    changed.providers.proxy.api_key_env = "THEIRS";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(changed);
    revision.set(1);
    await vi.waitFor(() => expect(document.body.textContent).toContain("address changed elsewhere"));
    expect(document.body.textContent).toContain("https://theirs.example");
    if (source === "selection") type(url, "unfinished");
    buttonNamed("Keep current key").click();
    await flushUi();
    expect(url.value).toBe("https://theirs.example");
    expect(document.body.textContent).toContain("THEIRS");
    expect(document.querySelector<HTMLInputElement>("#provider-proxy-key")!.value).toBe("");
    expect(saveState()).toBe("All changes saved");
    await new Promise(resolve => setTimeout(resolve, 850));
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    choose(document.querySelector<HTMLSelectElement>("#provider-proxy-api")!, "responses");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].providers.proxy).toMatchObject({
      base_url: "https://theirs.example", api_key_env: "THEIRS",
    });
  });

  it("holds a pasted key through an unrelated save until the address is valid", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("environment"));
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();
    const url = document.querySelector<HTMLInputElement>("#provider-proxy-base-url")!;
    const key = document.querySelector<HTMLInputElement>("#provider-proxy-key")!;
    type(url, "next.example");
    type(key, "replacement");
    await flushUi();
    expect(document.body.textContent).toContain("until you correct the Base URL");
    choose(document.querySelector<HTMLSelectElement>("#provider-proxy-api")!, "responses");
    await waitForSaveCall();
    await flushUi();
    const save = vi.mocked(settingsApi.saveSettings);
    expect(save.mock.calls[0][0].providers.proxy).toMatchObject({
      base_url: "https://Proxy.Example/v1", api_key_env: "PROXY_KEY", api: "responses",
    });
    expect(JSON.stringify(save.mock.calls)).not.toContain("replacement");
    expect(key.value).toBe("replacement");
    expect(saveState()).toBe("Changes not saved yet");
    save.mockClear();
    type(url, "https://next.example");
    await waitForSaveCall();
    expect(save.mock.calls[0][0].providers.proxy).toMatchObject({
      base_url: "https://next.example", api_key: "replacement", api_key_env: null,
    });
  });

  it.each(["focused", "blurred", "conflict", "in flight", "rotation", "environment"] as const)(
    "holds the local address when a key arrives elsewhere (%s)", async mode => {
      const { ApiError } = await import("../api/error");
      const original = configuredProvider(mode === "rotation" ? "stored" : "none");
      if (mode === "rotation") original.providers.proxy.key_updated_at = "2026-01-01T00:00:00Z";
      vi.mocked(settingsApi.fetchSettings).mockResolvedValue(original);
      offerSavedKey();
      const revision = writable(0);
      const live = fromStore(revision);
      component = mount(SettingsPage, { target: document.body, props: {
        tab: "providers", get settingsRevision() { return live.current; },
      } });
      await flushUi();
      await openProvider();
      const save = vi.mocked(settingsApi.saveSettings);
      const updated = configuredProvider(mode === "environment" ? "environment" : "stored");
      const remote = updated.providers.proxy;
      if (mode !== "environment") {
        if (mode !== "rotation") remote.api_key_secret_ref = "secret:chosen";
        remote.key_updated_at = "2026-02-01T00:00:00Z";
      }
      vi.mocked(settingsApi.fetchSettings).mockResolvedValue(updated);
      let release!: (response: SettingsResponse) => void;
      if (mode === "in flight") {
        save.mockImplementationOnce(() => new Promise(resolve => { release = resolve; }));
        choose(document.querySelector<HTMLSelectElement>("#provider-proxy-api")!, "responses");
        await waitForSaveCall();
        updated.providers.proxy.api = "responses";
      }
      const url = document.querySelector<HTMLInputElement>("#provider-proxy-base-url")!;
      url.focus();
      type(url, mode === "environment" ? "" : "https://mine.example");
      if (mode !== "focused") url.blur();
      if (mode === "conflict") {
        save.mockRejectedValueOnce(new ApiError(409, "conflict", "Check the destination"));
        await waitForSaveCall();
        expect(save.mock.calls[0][0].providers.proxy.api_key_secret_ref).toBeNull();
      } else if (mode === "in flight") release(updated);
      else revision.set(1);
      await vi.waitFor(() => expect(document.body.textContent).toContain("key changed elsewhere"));
      expect(document.body.textContent).toContain("Check address and key");
      url.blur();
      await new Promise(resolve => setTimeout(resolve, 850));
      expect(save).toHaveBeenCalledTimes(mode === "conflict" || mode === "in flight" ? 1 : 0);
      expect(saveState()).toBe("Changes not saved yet");
      save.mockClear();
      if (mode === "blurred" || mode === "environment") {
        buttonNamed("Keep current key").click();
        await flushUi();
        expect(url.value).toBe("https://Proxy.Example/v1");
        expect(saveState()).toBe("All changes saved");
        expect(save).not.toHaveBeenCalled();
        return;
      }
      buttonNamed("Use this key at this address").click();
      await waitForSaveCall();
      const request = save.mock.calls[0][0];
      expect(request.providers.proxy).toMatchObject({
        base_url: "https://mine.example", api_key_secret_ref: remote.api_key_secret_ref,
      });
      expect(request.model_baseline?.providers.proxy.base_url).toBe("https://Proxy.Example/v1");
      expect(request.model_baseline?.key_updates?.proxy).toBe(remote.key_updated_at);
      expect(request.providers.proxy).not.toHaveProperty("key_updated_at");
    },
  );

  it.each(["refresh", "conflict", "in flight"])("asks before applying a key to an address received by %s", async (mode) => {
    const { ApiError } = await import("../api/error");
    const original = configuredProvider("environment");
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(original);
    offerSavedKey();
    const revision = writable(0);
    const live = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: {
      tab: "providers", get settingsRevision() { return live.current; },
    } });
    await flushUi();
    await openProvider();
    const changed = configuredProvider("environment");
    changed.providers.proxy.base_url = "https://next.example";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(changed);
    const save = vi.mocked(settingsApi.saveSettings);
    let release!: (response: SettingsResponse) => void;
    if (mode === "in flight") {
      save.mockImplementationOnce(() => new Promise(resolve => { release = resolve; }));
      choose(document.querySelector<HTMLSelectElement>("#provider-proxy-api")!, "responses");
      await waitForSaveCall();
      changed.providers.proxy.api = "responses";
    }
    if (mode === "conflict") {
      save.mockRejectedValueOnce(new ApiError(409, "conflict", "Address changed"));
      type(document.querySelector<HTMLInputElement>("#provider-proxy-key")!, "made-up");
      await waitForSaveCall();
      expect(save.mock.calls[0][0].providers.proxy.base_url).toBe(original.providers.proxy.base_url);
    } else {
      choose(document.querySelector<HTMLSelectElement>('select[aria-label^="Use another saved key"]')!, "secret:chosen");
      if (mode === "refresh") revision.set(1);
      else release(changed);
    }
    await vi.waitFor(() => expect(document.body.textContent).toContain("address changed elsewhere"));
    expect(document.querySelector<HTMLInputElement>("#provider-proxy-base-url")!.value).toBe("https://next.example");
    await new Promise(resolve => setTimeout(resolve, 850));
    expect(save).toHaveBeenCalledTimes(mode === "refresh" ? 0 : 1);
    save.mockClear();
    if (mode === "in flight") {
      buttonNamed("Keep current key").click();
      await flushUi();
      expect(saveState()).toBe("All changes saved");
      expect(document.body.textContent).toContain("PROXY_KEY");
      return;
    }
    buttonNamed("Apply key change to this address").click();
    await waitForSaveCall();
    expect(save.mock.calls[0][0].providers.proxy).toMatchObject({
      base_url: "https://next.example", api_key_env: null,
      ...(mode === "refresh" ? { api_key_secret_ref: "secret:chosen" } : { api_key: "made-up" }),
    });
  });

  it("uses another saved key by reference without putting its value in the key's field", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("environment"));
    offerSavedKey();
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } }); await flushUi();
    await openProvider();
    const select = document.querySelector<HTMLSelectElement>('select[aria-label="Use another saved key for Homelab proxy"]');
    expect(select).not.toBeNull();
    select!.value = "secret:chosen"; select!.dispatchEvent(new Event("change", { bubbles: true }));
    await waitForSaveCall(); await flushUi();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers.proxy;
    expect(sent.api_key_secret_ref).toBe("secret:chosen"); expect(sent.api_key_env).toBeNull(); expect(sent.api_key).toBe("");
    expect(document.querySelector<HTMLInputElement>('input[type="password"]')?.value).toBe("");
  });

  it("offers owned provider secrets alongside global secrets and excludes other scopes", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(configuredProvider("environment"));
    const global = { id: "global", name: "Global key", reference: "secret://managed/00000000-0000-4000-8000-000000000001", material_kind: "provider_key", owner_kind: "provider", backend_kind: "managed", scope_kind: "global", scope_id: null, metadata: {}, details: {}, status: "active", created_at: "2026-01-01", updated_at: "2026-01-01", revoked_at: null, revealed_value: null };
    const owned = { ...global, id: "owned", name: "Owned key", reference: "secret://file/00000000-0000-4000-8000-000000000002", backend_kind: "file", scope_kind: "provider", scope_id: "proxy" };
    vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [global, owned, { ...owned, id: "other", name: "Other provider key", scope_id: "other" }, { ...owned, id: "revoked", name: "Revoked key", status: "revoked" }], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } }); await flushUi();
    await openProvider();
    const select = document.querySelector<HTMLSelectElement>('select[aria-label="Use another saved key for Homelab proxy"]')!;
    const labels = [...select.options].map((option) => option.textContent);
    expect(labels).toContain("Owned key — read from a file"); expect(labels).toContain("Global key — stored on this machine");
    expect(labels.some((label) => label?.includes("Other provider key"))).toBe(false); expect(labels.some((label) => label?.includes("Revoked key"))).toBe(false);
    select.value = owned.reference; select.dispatchEvent(new Event("change", { bubbles: true }));
    await waitForSaveCall(); await flushUi();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers.proxy;
    expect(sent.api_key_secret_ref).toBe(owned.reference); expect(sent.api_key_env).toBeNull(); expect(sent.api_key).toBe("");
  });

  it("uses the selected plaintext policy for discovery and saves it with the provider", async () => {
    const settings = configuredProvider("environment");
    settings.providers.proxy.base_url = "http://proxy.example/v1";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();

    const label = [...document.querySelectorAll("label")].find(
      (candidate) => candidate.textContent?.trim() === "Plaintext credentials",
    );
    const policy = label?.control as HTMLSelectElement;
    expect(policy.value).toBe("warn");
    policy.value = "refuse";
    policy.dispatchEvent(new Event("change", { bubbles: true }));
    await flushUi();
    buttonNamed("Refresh models").click();
    await flushUi();

    await vi.waitFor(() => expect(settingsApi.discoverModels).toHaveBeenLastCalledWith("proxy", undefined, expect.objectContaining({
      plaintext_credentials: "refuse",
    })));
    const provider = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].providers.proxy;
    expect(provider.plaintext_credentials).toBe("refuse");
    expect(provider.api_key_env).toBe("PROXY_KEY");
  });

  it("renders model choices with a font that has lower-case glyphs", () => {
    for (const source of [defaultModelSource, modelManagementSource]) {
      // Model ids are case-sensitive, so a choice shows each as it is
      // written: in the page's own text or code face, never set in capitals.
      const css = compile(source, { generate: "client", css: "external" }).css?.code ?? "";
      expect(css).not.toMatch(/text-transform:\s*(uppercase|capitalize)/);
      for (const [, family] of css.matchAll(/font-family:\s*([^;}]+)/g)) {
        expect(family.trim()).toMatch(/^var\(--font-(mono|body)\)$/);
      }
    }
  });

  it("labels the provider password input as API key", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue({
      ...emptySettings(),
      providers: { google: {
        protocol: "google", base_url: null, api_key_secret_ref: null, api_key_env: null,
        has_credential: false,
      } },
      default_provider: "google",
    });
    component = mount(SettingsPage, { target: document.body, props: { tab: "providers" } });
    await flushUi();
    await openProvider();

    const input = document.querySelector<HTMLInputElement>('.provider-section input[type="password"]');
    expect(input).not.toBeNull();
    expect(input?.labels?.[0]?.textContent).toBe("API key");
  });

  it("omits security fields from an Automation autosave holding an old snapshot", async () => {
    const old = emptySettings();
    old.sandbox.enabled = false;
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(old);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    const newer = { available_tools: [], scope: { kind: "install" as const },
      effective: { local_sockets: [], egress_hosts: [], environment_passthrough: [], sandbox_enabled: true, sandbox_network: "open" as const, access_gate: "token" as const, require_approval: ["shell"], permission_preset: "workspace" as const, questions_skipped: false },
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
      effective: { local_sockets: [], egress_hosts: [], environment_passthrough: [], permission_preset: "workspace", questions_skipped: false, sandbox_enabled: true, sandbox_network: "open" as const, access_gate: "token" as const, require_approval: [] },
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
      const sandbox = document.querySelector<HTMLSelectElement>('[aria-label="Sandbox for the install"]')!;
      sandbox.value = "off"; sandbox.dispatchEvent(new Event("change", { bubbles: true }));
      buttonNamed("Save security settings").click(); await flushUi();
      page.$set({ tab: "tools" }); await flushUi();
      expect(document.querySelector<HTMLInputElement>('[aria-label="Maximum delegation depth"]')!.value).toBe("0");
    } finally { page.$destroy(); }
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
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
      effective: { local_sockets: [], egress_hosts: [], environment_passthrough: [], permission_preset: "workspace", questions_skipped: false, sandbox_enabled: true, sandbox_network: "open" as const, access_gate: "token" as const, require_approval: [] },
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
    expect(document.querySelector('[aria-label="Sandbox for the install"]')).not.toBeNull();
    expect(document.body.textContent).not.toContain("require a gateway restart");
    const choose = (label: string, value: string) => {
      const select = document.querySelector<HTMLSelectElement>(`[aria-label="${label}"]`)!;
      select.value = value; select.dispatchEvent(new Event("change", { bubbles: true }));
    };
    choose("Sandbox for the install", "off");
    choose("Access gate for the install", "warn");
    choose("Approval prompts for the install", "own");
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
    choose("Approval prompts for the install", "own"); await flushUi();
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
      effective: { local_sockets: [], egress_hosts: [], environment_passthrough: [], permission_preset: "workspace", questions_skipped: false, sandbox_enabled: true, sandbox_network: "open" as const, access_gate: "token" as const, require_approval: [] },
      overrides: {}, relaxed: [],
    };
    vi.mocked(settingsApi.fetchInstallSecuritySettings).mockResolvedValue(reading);
    vi.mocked(settingsApi.saveInstallSecuritySettings).mockResolvedValue(reading);
    component = mount(SettingsPage, { target: document.body, props: { tab: "security" } });
    await flushUi();
    const approvals = document.querySelector<HTMLSelectElement>('[aria-label="Approval prompts for the install"]')!;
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

  it("builds a tool bundle from a name and the tools picked for it, and offers it to the allow rules", async () => {
    vi.mocked(settingsApi.fetchSettingsChoices).mockResolvedValue({ catalogues: [{ catalogue: "tool", choices: [
      { value: "file_read", description: "Read a text file.", group: "Built in" },
      { value: "url_fetch", description: "Fetch a web address.", group: "Built in" },
    ] }] });
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", topicId: null } });
    await flushUi();
    expect(document.body.textContent).toContain("No bundles yet.");
    addBundle("reading");
    // Found by what it does, by someone who does not know its name.
    pick("Add to Tools in reading", "web address");
    pick("Add to Tools in reading", "file_read");
    await waitForSaveCall();
    await flushUi();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)![0].tools?.bundles).toEqual({ reading: ["url_fetch", "file_read"] });
    const bundle = document.querySelector('[role="group"][aria-label="Tools in reading"]')!;
    expect(bundle.textContent).toContain("Fetch a web address.");

    // A second bundle of the same name is refused beside the field, and nothing is lost.
    addBundle("reading");
    expect(document.querySelector('[role="alert"]')?.textContent).toBe("There is already a bundle called reading.");

    // The bundle is offered to the allow rules, with what it stands for.
    const allow = finder("Add to Tool allow rules");
    keyIn(allow, "reading");
    flushSync();
    const offered = document.getElementById(allow.getAttribute("aria-activedescendant")!)!;
    expect(offered.textContent).toContain("Stands for url_fetch, file_read.");
  });

  it.each(["members", "destination"])("keeps the bundle as read when its %s changed during a rename", async (conflict) => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    const revision = writable(0);
    const current = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", get settingsRevision() { return current.current; } } });
    await flushUi();
    const name = document.querySelector<HTMLInputElement>('input[aria-label="Name of the bundle reading"]')!;
    name.value = "looking";
    name.dispatchEvent(new Event("change", { bubbles: true }));
    const live = emptySettings();
    live.tools.bundles = conflict === "members"
      ? { reading: ["file_read", "url_fetch"] }
      : { reading: ["file_read"], looking: ["url_fetch"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
    revision.set(1);
    await flushUi();
    await waitForSaveCall();
    const [sent] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(sent.runtime_baseline?.tools?.bundles).toEqual({ reading: ["file_read"] });
  });

  it.each(["rename", "add"])("keeps the saved name after a refused bundle rename on a second %s", async (action) => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"], writing: ["file_edit"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    vi.mocked(settingsApi.saveSettings).mockRejectedValueOnce(new Error("Change the topic deny rule for reading first."));
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    const name = (bundle: string) => document.querySelector<HTMLInputElement>(`input[aria-label="Name of the bundle ${bundle}"]`);
    renameBundle("reading", "looking");
    await waitForSaveCall();
    await flushUi();
    expect(document.body.textContent).toContain("Change the topic deny rule for reading first.");
    if (action === "rename") renameBundle("writing", "reading");
    else {
      const field = document.querySelector<HTMLInputElement>('input[aria-label="Name for a new bundle"]')!;
      keyIn(field, "reading");
      field.dispatchEvent(new Event("change", { bubbles: true }));
      flushSync();
    }
    expect(name("reading")).toBeNull();
    expect(name("writing")?.value).toBe("writing");
    expect(document.body.textContent).toContain("reading is still a saved bundle");
    expect(document.body.textContent).not.toContain("Restore saved bundle reading");
    // The original rename can be undone without reloading Settings.
    renameBundle("looking", "reading");
    await flushUi();
    expect(name("reading")?.value).toBe("reading");
    expect(document.body.textContent).toContain("All changes saved");
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(1);
  });

  it.each(["keep", "try again"])("leaves a bundle on the page when its removal is refused, then %s", async (choice) => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"], writing: ["file_edit"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    const save = vi.mocked(settingsApi.saveSettings).mockRejectedValueOnce(new Error("Name its tools in the topic's rule first."));
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    document.querySelector<HTMLButtonElement>('button[aria-label="Remove the bundle reading"]')!.click();
    flushSync();
    const row = () => document.querySelector('[role="group"][aria-label="Bundle reading"]');
    await waitForSaveCall();
    await flushUi();
    expect(document.body.textContent).toContain("Name its tools in the topic's rule first.");
    expect(row()?.textContent).toContain("file_read");
    if (choice === "keep") {
      document.querySelector<HTMLButtonElement>('button[aria-label="Keep the bundle reading"]')!.click();
      await flushUi();
      expect(document.querySelector('input[aria-label="Name of the bundle reading"]')).not.toBeNull();
      expect(document.body.textContent).toContain("All changes saved");
      expect(save).toHaveBeenCalledTimes(1);
      return;
    }
    save.mockClear();
    buttonNamed("Try again").click();
    await waitForSaveCall();
    await flushUi();
    expect(save.mock.calls[0][0].tools?.bundles).toEqual({ writing: ["file_edit"] });
    expect(row()).toBeNull();
  });

  it("says which rules took a bundle's new name", async () => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    const renamed = structuredClone(initial);
    renamed.tools.bundles = { looking: ["file_read"] };
    renamed.rules_renamed = ["topics/orchard/config.toml", "agent Joiner"];
    renamed.rules_taking_hold = ["topics/meadow/config.toml"];
    vi.mocked(settingsApi.saveSettings).mockResolvedValueOnce(renamed);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    renameBundle("reading", "looking");
    await waitForSaveCall();
    await flushUi();
    expect(document.body.textContent).toContain("topics/orchard/config.toml, agent Joiner");
    expect(document.body.textContent).toMatch(/now withholds its tools: topics\/meadow\/config.toml/);
  });

  it("releases a bundle name only after the rename saves", async () => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"], writing: ["file_edit"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    renameBundle("reading", "looking");
    renameBundle("writing", "reading");
    expect(document.body.textContent).toContain("reading is still a saved bundle");
    await waitForSaveCall();
    await flushUi();
    expect(document.body.textContent).not.toContain("reading is still a saved bundle");
    const save = vi.mocked(settingsApi.saveSettings);
    expect(save.mock.calls[0][0].tools?.bundles).toEqual({ looking: ["file_read"], writing: ["file_edit"] });
    save.mockClear();
    renameBundle("writing", "reading");
    await waitForSaveCall();
    expect(save.mock.calls[0][0].tools?.bundles).toEqual({ looking: ["file_read"], reading: ["file_edit"] });
  });

  it("restores the rules after removing a refused rename and putting the saved bundle back", async () => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"] };
    initial.tools.allow = ["reading"];
    initial.tools.deny = ["reading"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    const save = vi.mocked(settingsApi.saveSettings).mockRejectedValueOnce(new Error("Nothing was saved."));
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    renameBundle("reading", "looking");
    await waitForSaveCall();
    await flushUi();
    expect(save.mock.calls[0][0].tools?.deny).toEqual(["looking"]);
    pick("Add to Tool deny rules", "browser_*");
    renameBundle("looking", "checking");
    document.querySelector<HTMLButtonElement>('button[aria-label="Remove the bundle checking"]')!.click();
    flushSync();
    addBundle("reading");
    buttonNamed("Restore saved bundle reading").click();
    await flushUi();
    save.mockClear();
    await waitForSaveCall();
    const tools = save.mock.calls[0][0].tools;
    expect(tools?.bundles).toEqual({ reading: ["file_read"] });
    expect(tools?.deny).toEqual(["reading", "browser_*"]);
    expect(tools?.allow).toEqual(["reading"]);
  });

  it("leaves a name held by an approval rule free of a new bundle", async () => {
    const initial = emptySettings();
    initial.tools.require_approval = ["shell"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    addBundle("shell");
    expect(document.body.textContent).toContain("An approval rule already names shell");
    addBundle("reading");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].tools?.bundles).toEqual({ reading: [] });
  });

  it.each([
    { before: [], refreshes: [["reading"], ["reading", "looking"]], via: "undo", taken: true },
    { before: [], refreshes: [["reading"], ["reading", "looking"]], via: "restore", taken: true },
    { before: [], refreshes: [["reading"], ["reading", "looking"]], via: "restore" },
    { before: [], refreshes: [["looking"], ["reading", "looking"]], via: "undo", taken: true },
    { before: [], refreshes: [["reading"], ["looking"]], via: "undo", taken: true },
    { before: [], refreshes: [["reading"], [], ["reading"]], via: "undo" },
    { before: [], refreshes: [["reading"], ["reading", "looking"]], via: "undo with approval", taken: true },
    { before: ["reading"], refreshes: [["shell"]], via: "undo" },
    { before: ["reading", "looking"], refreshes: [["reading"]], via: "undo" },
    { before: ["reading"], refreshes: [["reading", "looking"], ["reading"]], via: "undo" },
    { before: ["reading", "looking"], refreshes: [["looking"]], via: "undo" },
    { before: ["reading", "looking"], refreshes: [[]], via: "undo" },
    { before: ["reading", "looking"], refreshes: [["reading", "looking"]], via: "undo" },
    { before: ["reading", "looking"], refreshes: [["reading"]], via: "restore" },
  ])("keeps allow and deny rules from $before through $refreshes and $via", async ({ before, refreshes, via, taken }) => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"] };
    initial.tools.allow = [...before];
    initial.tools.deny = [...before];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    const save = vi.mocked(settingsApi.saveSettings).mockRejectedValueOnce(new Error("Nothing was saved."));
    const revision = writable(0);
    const current = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", get settingsRevision() { return current.current; } } });
    await flushUi();
    renameBundle("reading", "looking");
    await waitForSaveCall();
    for (const [index, rules] of refreshes.entries()) {
      const live = structuredClone(initial);
      if (taken && index === refreshes.length - 1) live.tools.bundles.looking = ["shell"];
      if (via === "undo with approval") live.tools.require_approval = ["reading"];
      live.tools.allow = [...rules];
      live.tools.deny = [...rules];
      vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
      revision.set(index + 1);
      await flushUi();
    }
    if (via !== "restore") {
      renameBundle("looking", "reading");
      const restored = document.querySelector<HTMLInputElement>('[aria-label="Name of the bundle reading"]');
      expect(restored?.value).toBe("reading");
      if (via === "undo with approval") expect(restored?.readOnly).toBe(true);
    } else {
      document.querySelector<HTMLButtonElement>('button[aria-label="Remove the bundle looking"]')!.click();
      flushSync();
      addBundle("reading");
      buttonNamed("Restore saved bundle reading").click();
    }
    await flushUi();
    expect(save).toHaveBeenCalledTimes(1);
    save.mockClear();
    pick("Add to Tool deny rules", "browser_*");
    await waitForSaveCall();
    const expected = refreshes.at(-1)!;
    expect(save.mock.calls[0][0].tools).toMatchObject({
      bundles: taken ? { reading: ["file_read"], looking: ["shell"] } : initial.tools.bundles,
      allow: expected, deny: [...expected, "browser_*"],
    });
  });

  it.each(["undo", "restore"])("keeps the original bundle on %s when another window takes an intermediate name", async (via) => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"] };
    initial.tools.allow = ["reading"];
    initial.tools.deny = ["reading"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    const save = vi.mocked(settingsApi.saveSettings)
      .mockRejectedValueOnce(new Error("Nothing was saved."))
      .mockRejectedValueOnce(new Error("Nothing was saved."));
    const revision = writable(0);
    const current = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", get settingsRevision() { return current.current; } } });
    await flushUi();
    renameBundle("reading", "looking");
    await waitForSaveCall();
    save.mockClear();
    renameBundle("looking", "checking");
    await waitForSaveCall();
    const live = structuredClone(initial);
    live.tools.bundles.looking = ["shell"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
    revision.set(1);
    await flushUi();
    if (via === "undo") renameBundle("checking", "reading");
    else {
      document.querySelector<HTMLButtonElement>('button[aria-label="Remove the bundle checking"]')!.click();
      flushSync();
      addBundle("reading");
      buttonNamed("Restore saved bundle reading").click();
    }
    await flushUi();
    expect(document.querySelector('[aria-label="Tools in reading"]')?.textContent).toContain("file_read");
    expect(document.querySelector('[aria-label="Tools in looking"]')?.textContent).toContain("shell");
    save.mockClear();
    pick("Add to Tool deny rules", "browser_*");
    await waitForSaveCall();
    expect(save.mock.calls[0][0].tools).toMatchObject({
      bundles: live.tools.bundles, allow: ["reading"], deny: ["reading", "browser_*"],
    });
  });

  it("follows a new bundle through two renames while its first save is outstanding", async () => {
    const initial = emptySettings();
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    const pending = Promise.withResolvers<SettingsResponse>();
    const save = vi.mocked(settingsApi.saveSettings).mockReturnValueOnce(pending.promise)
      .mockRejectedValueOnce(new Error("Nothing was saved."));
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    addBundle("reading");
    pick("Add to Tools in reading", "file_read");
    pick("Add to Tool deny rules", "reading");
    await waitForSaveCall();
    renameBundle("reading", "looking");
    renameBundle("looking", "checking");
    const live = structuredClone(initial);
    live.tools.bundles = { reading: ["file_read"] };
    live.tools.deny = ["reading"];
    pending.resolve(live);
    await flushUi();
    expect(save.mock.calls[1][0].tools?.deny).toEqual(["checking"]);
    renameBundle("checking", "reading");
    await flushUi();
    expect(document.querySelector('[aria-label="Tools in reading"]')?.textContent).toContain("file_read");
    expect(document.querySelector('[aria-label="Tool deny rules"]')?.textContent).toContain("reading");
  });

  it("keeps separate rule edits when a save answer removes one of two overlapping names", async () => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"] };
    initial.tools.allow = ["reading", "looking"];
    initial.tools.deny = ["reading", "looking"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    const pending = Promise.withResolvers<SettingsResponse>();
    const save = vi.mocked(settingsApi.saveSettings).mockReturnValueOnce(pending.promise)
      .mockRejectedValueOnce(new Error("Nothing was saved."));
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    addBundle("writing");
    await waitForSaveCall();
    renameBundle("reading", "looking");
    pick("Add to Tool deny rules", "browser_*");
    const live = structuredClone(initial);
    live.tools.bundles.writing = [];
    live.tools.allow = ["looking"];
    live.tools.deny = ["reading"];
    pending.resolve(live);
    await flushUi();
    expect(save.mock.calls[1][0].tools?.deny).toEqual(["looking", "browser_*"]);
    renameBundle("looking", "reading");
    save.mockClear();
    await waitForSaveCall();
    expect(save.mock.calls[0][0].tools).toMatchObject({
      allow: ["looking"], deny: ["reading", "browser_*"], bundles: live.tools.bundles,
    });
  });

  it("restores after a refresh without reviving a withdrawn rule or losing separate edits", async () => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"] };
    initial.tools.deny = ["reading"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    const save = vi.mocked(settingsApi.saveSettings).mockRejectedValueOnce(new Error("Nothing was saved."));
    const revision = writable(0);
    const current = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", get settingsRevision() { return current.current; } } });
    await flushUi();
    renameBundle("reading", "looking");
    await waitForSaveCall();
    renameBundle("looking", "checking");
    pick("Add to Tool deny rules", "browser_*");
    addBundle("writing");
    const live = structuredClone(initial);
    live.tools.deny = ["shell"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
    revision.set(1);
    await flushUi();
    document.querySelector<HTMLButtonElement>('button[aria-label="Remove the bundle checking"]')!.click();
    flushSync();
    addBundle("reading");
    buttonNamed("Restore saved bundle reading").click();
    save.mockClear();
    await waitForSaveCall();
    expect(save.mock.calls[0][0].tools).toMatchObject({
      bundles: { reading: ["file_read"], writing: [] }, deny: ["shell", "browser_*"],
    });
  });

  it.each(["remove", "undo", "rename again", "add a rule and remove", "reuse the name"])("keeps the saved rules when I %s during a rename save then restore", async (action) => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"] };
    initial.tools.allow = ["shell", "reading"];
    if (action !== "add a rule and remove") initial.tools.deny = ["reading"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    const pending = Promise.withResolvers<SettingsResponse>();
    const save = vi.mocked(settingsApi.saveSettings).mockReturnValueOnce(pending.promise)
      .mockRejectedValueOnce(new Error("Nothing was saved."));
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    if (action === "add a rule and remove") pick("Add to Tool deny rules", "reading");
    renameBundle("reading", "looking");
    await waitForSaveCall();
    const remove = (name: string) => {
      document.querySelector<HTMLButtonElement>(`button[aria-label="Remove the bundle ${name}"]`)!.click();
      flushSync();
    };
    const next = action === "undo" ? "reading" : "checking";
    const removing = action === "remove" || action === "add a rule and remove";
    if (action === "reuse the name") {
      remove("looking");
      addBundle("looking");
    } else if (removing) remove("looking");
    else renameBundle("looking", next);
    const live = structuredClone(initial);
    live.tools.bundles = { looking: ["file_read"] };
    live.tools.allow = ["shell", "looking"];
    live.tools.deny = ["looking"];
    expect(save.mock.calls[0][0].tools).toMatchObject({ allow: live.tools.allow, deny: live.tools.deny });
    pending.resolve(live);
    await flushUi();
    expect(save).toHaveBeenCalledTimes(2);
    expect(document.body.textContent).toContain("Nothing was saved.");
    if (removing) {
      expect(save.mock.calls[1][0].tools?.bundles).toEqual({});
      expect(save.mock.calls[1][0].tools).toMatchObject({ allow: live.tools.allow, deny: live.tools.deny });
    }
    if (action === "reuse the name") {
      expect(save.mock.calls[1][0].tools).toMatchObject({ bundles: { looking: [] }, allow: live.tools.allow, deny: live.tools.deny });
      remove("looking");
    } else if (!removing) remove(next);
    addBundle("looking");
    buttonNamed("Restore saved bundle looking").click();
    await flushUi();
    save.mockClear();
    pick("Add to Tool deny rules", "browser_*");
    await waitForSaveCall();
    expect(save.mock.calls[0][0].tools).toMatchObject({
      bundles: live.tools.bundles, allow: live.tools.allow, deny: ["looking", "browser_*"],
    });
  });

  it("restores the original rules if a rename is refused after removal", async () => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"] };
    initial.tools.deny = ["reading"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    const pending = Promise.withResolvers<SettingsResponse>();
    const save = vi.mocked(settingsApi.saveSettings).mockReturnValueOnce(pending.promise);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    renameBundle("reading", "looking");
    await waitForSaveCall();
    document.querySelector<HTMLButtonElement>('button[aria-label="Remove the bundle looking"]')!.click();
    flushSync();
    pending.reject(new Error("Nothing was saved."));
    await flushUi();
    addBundle("reading");
    buttonNamed("Restore saved bundle reading").click();
    save.mockClear();
    pick("Add to Tool deny rules", "browser_*");
    await waitForSaveCall();
    expect(save.mock.calls[0][0].tools).toMatchObject({
      bundles: { reading: ["file_read"] }, deny: ["reading", "browser_*"],
    });
  });

  it("shows other tool changes after undoing a conflicting rename", async () => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    const revision = writable(0);
    const current = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", get settingsRevision() { return current.current; } } });
    await flushUi();
    renameBundle("reading", "looking");
    const live = emptySettings();
    live.tools.bundles = { reading: ["file_read", "url_fetch"] };
    live.tools.deny = ["browser_*"];
    live.tools.require_approval = ["looking"];
    live.tools.allow = ["looking"];
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
    revision.set(1);
    await flushUi();
    renameBundle("looking", "reading");
    await flushUi();
    expect(document.body.textContent).toContain("All changes saved");
    expect(document.querySelector('[aria-label="Tool deny rules"]')?.textContent).toContain("browser_*");
    expect(document.querySelector('[aria-label="Tools in reading"]')?.textContent).toContain("url_fetch");
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
  });

  it("restores the saved tools when undoing a pending bundle removal", async () => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    document.querySelector<HTMLButtonElement>('button[aria-label="Remove the bundle reading"]')!.click();
    flushSync();
    addBundle("reading");
    buttonNamed("Restore saved bundle reading").click();
    await flushUi();
    expect(document.querySelector('[aria-label="Tools in reading"]')?.textContent).toContain("file_read");
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
  });

  it("keeps a renamed bundle in the allow rules under its new name", async () => {
    const settings = emptySettings();
    settings.tools.allow = ["reading", "shell"];
    settings.tools.bundles = { reading: ["file_read"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", topicId: null } });
    await flushUi();
    const name = document.querySelector<HTMLInputElement>('input[aria-label="Name of the bundle reading"]')!;
    name.value = "looking";
    name.dispatchEvent(new Event("change", { bubbles: true }));
    await waitForSaveCall();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls[0][0];
    expect(sent.tools?.bundles).toEqual({ looking: ["file_read"] });
    expect(sent.tools?.allow).toEqual(["looking", "shell"]);
  });

  it("holds a tool's name once in the allow rules when a bundle is renamed to it", async () => {
    const settings = emptySettings();
    settings.tools.allow = ["research", "shell"];
    settings.tools.require_approval = [];
    settings.tools.bundles = { research: ["web_search"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", topicId: null } });
    await flushUi();
    const name = document.querySelector<HTMLInputElement>('input[aria-label="Name of the bundle research"]')!;
    name.value = "shell";
    name.dispatchEvent(new Event("change", { bubbles: true }));
    await waitForSaveCall();
    await flushUi();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls[0][0];
    expect(sent.tools?.bundles).toEqual({ shell: ["web_search"] });
    expect(sent.tools?.allow).toEqual(["shell"]);
    expect(document.querySelectorAll('[role="group"][aria-label="Tool allow rules"] li')).toHaveLength(1);
  });

  it("counts a bundle's new name as not saved while it is typed, and takes it when the page is left", async () => {
    const settings = emptySettings();
    settings.tools.allow = ["reading"];
    settings.tools.bundles = { reading: ["file_read"] };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    const tab = writable<"tools" | "generation">("tools");
    const currentTab = fromStore(tab);
    component = mount(SettingsPage, { target: document.body, props: { get tab() { return currentTab.current; }, topicId: null } });
    await flushUi();
    keyIn(document.querySelector<HTMLInputElement>('input[aria-label="Name of the bundle reading"]')!, "looking");
    await flushUi();
    expect(saveState()).toBe("Changes not saved yet");
    await new Promise((resolve) => setTimeout(resolve, 850));
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();

    tab.set("generation");
    await waitForSaveCall();
    await flushUi();
    const sent = vi.mocked(settingsApi.saveSettings).mock.calls[0][0];
    expect(sent.tools?.bundles).toEqual({ looking: ["file_read"] });
    expect(sent.tools?.allow).toEqual(["looking"]);
    expect(saveState()).toBe("All changes saved");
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

  it("lists, triggers, and downloads recovery exports", async () => {
    const createObjectUrl = vi.fn(() => "blob:swage-recovery");
    const revokeObjectUrl = vi.fn();
    Object.defineProperty(URL, "createObjectURL", {
      configurable: true,
      value: createObjectUrl,
    });
    Object.defineProperty(URL, "revokeObjectURL", {
      configurable: true,
      value: revokeObjectUrl,
    });
    vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => undefined);

    vi.mocked(workflowApi.listRecoveryExports)
      .mockResolvedValueOnce({
        exports: [
          {
            id: "export-1",
            created_at: "2026-05-26T10:00:00Z",
            size_bytes: 2048,
            topics: 1,
            workspaces: 2,
            sessions: 3,
            secrets: 1,
            channel_links: 1,
            devices: 1,
            schedules: 1,
          },
        ],
      })
      .mockResolvedValueOnce({
        exports: [
          {
            id: "export-2",
            created_at: "2026-05-26T10:05:00Z",
            size_bytes: 512,
            topics: 1,
            workspaces: 0,
            sessions: 0,
            secrets: 0,
            channel_links: 0,
            devices: 0,
            schedules: 0,
          },
        ],
      });
    vi.mocked(workflowApi.downloadRecoveryExport).mockResolvedValue({ version: 1 });

    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "recovery" },
    });
    await flushUi();

    expect(workflowApi.listRecoveryExports).toHaveBeenCalled();
    expect(document.body.textContent).toContain("lost when Swage restarts");
    expect(document.body.textContent).toContain("stored secret values in plain text");
    expect(document.body.textContent).toContain("sessions: 3");
    expect(document.body.textContent).toContain("2.0 KiB");

    buttonNamed("Export now").click();
    await flushUi();

    expect(workflowApi.captureRecoveryExport).toHaveBeenCalled();
    expect(document.body.textContent).toContain("512 B");

    buttonNamed("Download").click();
    await flushUi();

    expect(workflowApi.downloadRecoveryExport).toHaveBeenCalledWith("export-2");
    expect(createObjectUrl).toHaveBeenCalled();
    expect(revokeObjectUrl).toHaveBeenCalledWith("blob:swage-recovery");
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

  it("persists display preferences locally", async () => {
    const preferenceEvents: Event[] = [];
    const onPreferenceChange = (event: Event) => {
      preferenceEvents.push(event);
    };
    window.addEventListener("swage:display-preferences-changed", onPreferenceChange);

    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "appearance" },
    });
    await flushUi();

    buttonNamed("Comfortable").click();
    await flushUi();
    buttonNamed("Plain text").click();
    await flushUi();

    const stored = JSON.parse(window.localStorage.getItem("swage:display-preferences") ?? "{}");
    expect(stored.density).toBe("comfortable");
    expect(stored.conversation_rendering).toBe("plain");
    // Each choice applies as it is made, and shows itself chosen.
    expect(buttonNamed("Comfortable").getAttribute("aria-pressed")).toBe("true");
    expect(buttonNamed("Plain text").getAttribute("aria-pressed")).toBe("true");
    expect(buttonNamed("Formatted").getAttribute("aria-pressed")).toBe("false");
    expect(preferenceEvents).toHaveLength(2);
    window.removeEventListener("swage:display-preferences-changed", onPreferenceChange);
  });

  it("lists effective agent definitions for the selected topic", async () => {
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "agents", topicId: "selected-topic", topics: selectedTopic },
    });
    await flushUi();

    expect(agentDefinitionsApi.agentCatalogue).toHaveBeenCalledWith("selected-topic");
    const scope = document.querySelector<HTMLSelectElement>('select[aria-label="Whose settings are shown"]')!;
    expect(scope.selectedOptions[0].textContent).toBe("The topic Selected topic");
  });

  it("loads settings alongside the command catalogue so later mutable tabs are ready", async () => {
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "commands", topicId: "selected-topic", topics: selectedTopic },
    });
    await flushUi();

    expect(skillsApi.listEverySkill).toHaveBeenCalledWith("selected-topic");
    expect(settingsApi.fetchSettings).toHaveBeenCalledTimes(1);
    expect(document.body.textContent).toContain("Commands");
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

  it("edits a generation preset's metadata as JSON and holds text that does not parse", async () => {
    const settings = configuredProvider();
    settings.generation_presets = { warm: { max_tokens: 100, temperature: null, stop_sequences: [] } };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "generation" } });
    await flushUi();
    const metadata = document.querySelector<HTMLTextAreaElement>("textarea[id$='-metadata']")!;
    metadata.value = '{"tier":';
    metadata.dispatchEvent(new Event("input", { bubbles: true }));
    await new Promise((resolve) => setTimeout(resolve, 850));
    await flushUi();
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    expect(fieldError(metadata)?.textContent).toContain("Metadata must be valid JSON");
    expect(saveState()).toBe("Changes not saved yet");
    metadata.value = '{"tier": "fast"}';
    metadata.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.generation_presets.warm.metadata).toEqual({ tier: "fast" });
  });

  it("keeps the saved metadata while a number draft is invalid and another field saves", async () => {
    const settings = configuredProvider();
    settings.generation_presets = { warm: { max_tokens: 100, stop_sequences: [], metadata: { tier: "saved" } } };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "generation" } });
    await flushUi();
    const metadata = document.querySelector<HTMLTextAreaElement>("textarea[id$='-metadata']")!;
    for (const text of ["2", "2e"]) {
      metadata.value = text;
      metadata.dispatchEvent(new Event("input", { bubbles: true }));
      await flushUi();
    }
    type(document.querySelector<HTMLInputElement>('input[type="number"]')!, "200");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].generation_presets.warm)
      .toMatchObject({ max_tokens: 200, metadata: { tier: "saved" } });
    expect(metadata.value).toBe("2e");
  });

  it.each([0, 1])("keeps unreadable preset field %i through a concurrent change", async (index) => {
    const revision = writable(0);
    const live = fromStore(revision);
    const settings = configuredProvider();
    settings.generation_presets = { warm: { max_tokens: 256, temperature: 1, stop_sequences: [] } };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: {
      tab: "generation", get settingsRevision() { return live.current; },
    } });
    await flushUi();
    const input = document.querySelectorAll<HTMLInputElement>('input[type="number"]')[index];
    input.value = "";
    Object.defineProperty(input, "validity", { configurable: true, value: { badInput: true } });
    const writes = vi.spyOn(input, "value", "set");
    input.dispatchEvent(new Event("input", { bubbles: true }));
    const changed = configuredProvider();
    changed.generation_presets = { warm: { max_tokens: 512, temperature: 0.5, stop_sequences: [] } };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(changed);
    revision.set(1);
    await flushUi();
    expect(writes).not.toHaveBeenCalled();
    input.dispatchEvent(new Event("focusout", { bubbles: true }));
    await flushUi();
    expect(input.getAttribute("aria-invalid")).toBe("true");
    expect(saveState()).toBe("Changes not saved yet");
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
  });

  it("leaves a preset's token limit alone when what was typed is not a number", async () => {
    const settings = configuredProvider();
    settings.generation_presets = { warm: { max_tokens: 100, stop_sequences: [] } };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "generation" } });
    await flushUi();
    const limit = document.querySelector<HTMLInputElement>('input[type="number"]')!;
    // What a browser reports of text such as 2e: bad input, with no value to read.
    Object.defineProperty(limit, "validity", { configurable: true, value: { badInput: true } });
    limit.dispatchEvent(new Event("input", { bubbles: true }));
    limit.dispatchEvent(new Event("change", { bubbles: true }));
    await flushUi();
    expect(limit.closest(".val")?.querySelector('[role="alert"]')?.textContent).toBe("That is not a number, so the limit stays as it was.");
    await new Promise((resolve) => setTimeout(resolve, 850));
    await flushUi();
    expect(settingsApi.saveSettings, "the limit is not cleared").not.toHaveBeenCalled();
    expect(saveState()).toBe("Changes not saved yet");
    Object.defineProperty(limit, "validity", { configurable: true, value: { badInput: false } });
    limit.dispatchEvent(new Event("change", { bubbles: true }));
    await flushUi();
    expect(saveState()).toBe("All changes saved");
  });

  it("clears a deleted saved preset binding while its draft replacement is withheld", async () => {
    const settings = configuredProvider();
    settings.generation_presets = { warm: { max_tokens: 100, stop_sequences: [] } };
    settings.models["proxy:MixedCase-Model"].generation_preset = "warm";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "generation" } });
    await flushUi();
    buttonNamed("Duplicate").click();
    await flushUi();
    type(document.querySelector<HTMLInputElement>('input[type="number"]')!, "");
    document.querySelector<HTMLButtonElement>(".model-row button:last-child")!.click();
    buttonNamed("warm").click();
    await flushUi();
    buttonNamed("Delete").click();
    await waitForSaveCall();

    const payload = vi.mocked(settingsApi.saveSettings).mock.calls[0][0];
    expect(payload.generation_presets).toEqual({});
    expect(payload.models["proxy:MixedCase-Model"].generation_preset).toBeNull();
    expect(document.querySelector(".model-row button.active")?.textContent).toBe("warm-copy");
  });

  it("saves preset metadata that holds null as written", async () => {
    const settings = configuredProvider();
    settings.generation_presets = { warm: { max_tokens: 100, temperature: null, stop_sequences: [] } };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "generation" } });
    await flushUi();
    const metadata = document.querySelector<HTMLTextAreaElement>("textarea[id$='-metadata']")!;
    metadata.value = '{"tier":"fast","optional":[1,null]}';
    metadata.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.generation_presets.warm.metadata).toEqual({ tier: "fast", optional: [1, null] });
    expect(fieldError(metadata)).toBeNull();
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

  it("saves a preset's number once the person leaves its field, and nothing while it is half typed", async () => {
    const settings = emptySettings();
    settings.generation_presets = { warm: { max_tokens: 256, temperature: 0.5, stop_sequences: [] } };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "generation", topicId: null } });
    await flushUi();
    const [maxTokens, temperature] = Array.from(document.querySelectorAll<HTMLInputElement>('input[type="number"]'));
    keyIn(maxTokens, "4");
    keyIn(temperature, "1");
    await new Promise((resolve) => setTimeout(resolve, 850));
    await flushUi();
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();

    keyIn(maxTokens, "4096");
    maxTokens.dispatchEvent(new Event("change", { bubbles: true }));
    keyIn(temperature, "1.2");
    temperature.dispatchEvent(new Event("change", { bubbles: true }));
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].generation_presets.warm)
      .toEqual({ max_tokens: 4096, temperature: 1.2, stop_sequences: [] });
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
    const judge = document.querySelector<HTMLInputElement>('input[aria-label="Judge model"]')!;
    type(judge, "haiku");
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.judge).toEqual({ model: "haiku" });
    expect(payload).not.toHaveProperty("memory");
    expect(payload).not.toHaveProperty("sessions");
    expect(fieldError(delay)?.textContent)
      .toContain("Archive delay must be a whole number of days from 1 to 3650.");
  });

  // The gateway counts a preset as holding a parameter wherever one is set,
  // so a token limit of 0 or metadata of false is a saved preset, not an empty one.
  it("reads presets holding only a zero token limit or false metadata as saved", async () => {
    const settings = emptySettings();
    settings.generation_presets = {
      counted: { max_tokens: 0, temperature: null, stop_sequences: [], metadata: null },
      tagged: { max_tokens: null, temperature: null, stop_sequences: [], metadata: false },
    };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "generation", topicId: null } });
    await flushUi();
    expect(document.body.textContent).not.toContain("holds no parameter");
    expect(document.body.textContent).not.toContain("hold no parameter");
    expect(saveState()).toBe("All changes saved");
  });

  // A token limit the gateway refuses would fail every save, so the preset
  // stays as last saved and other edits still save.
  it("keeps a negative or fractional token limit out of every save", async () => {
    const settings = emptySettings();
    settings.generation_presets = { warm: { max_tokens: 256, temperature: 0.5, stop_sequences: [] } };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "generation", topicId: null } });
    await flushUi();
    const [maxTokens, temperature] = Array.from(document.querySelectorAll<HTMLInputElement>('input[type="number"]'));
    for (const value of ["-5", "2.5"]) {
      type(maxTokens, value);
      await new Promise((resolve) => setTimeout(resolve, 850));
      await flushUi();
      expect(settingsApi.saveSettings).not.toHaveBeenCalled();
      expect(document.querySelector('[role="alert"]')?.textContent)
        .toContain("Max tokens must be a whole number from 0 to 4294967295, so preset warm stays as last saved.");
      expect(saveState()).toBe("Changes not saved yet");
    }

    type(temperature, "0.7");
    await new Promise((resolve) => setTimeout(resolve, 850));
    await flushUi();
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();

    // An edit elsewhere on the page saves, with the preset as last saved.
    const added = Array.from(document.querySelectorAll<HTMLButtonElement>("button.opt")).find((button) => button.textContent === "+ New")!;
    added.click();
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.generation_presets.warm).toEqual({ max_tokens: 256, temperature: 0.5, stop_sequences: [] });
    expect(payload.generation_presets["preset-2"]).toEqual({ max_tokens: 4096, temperature: null, stop_sequences: [] });
  });

  it("says a preset cleared of its one parameter is not saved, and saves it once it holds one", async () => {
    const settings = emptySettings();
    settings.generation_presets = { warm: { max_tokens: null, temperature: 0.5, stop_sequences: [] } };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "generation", topicId: null } });
    await flushUi();
    const [maxTokens, temperature] = Array.from(document.querySelectorAll<HTMLInputElement>('input[type="number"]'));
    type(temperature, "");
    await new Promise((resolve) => setTimeout(resolve, 850));
    await flushUi();
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    expect(document.querySelector('[role="alert"]')?.textContent)
      .toContain("Preset warm holds no parameter, so it stays as last saved: give it one, or delete it.");
    expect(saveState()).toBe("Changes not saved yet");

    type(maxTokens, "512");
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.generation_presets.warm).toEqual({ max_tokens: 512, temperature: null, stop_sequences: [] });
    expect(document.body.textContent).not.toContain("holds no parameter");
    expect(saveState()).toBe("All changes saved");
  });

  it("keeps a model's saved preset while the preset it is bound to is a refused copy", async () => {
    const settings = configuredProvider();
    settings.generation_presets = { warm: { max_tokens: null, temperature: 0.5, stop_sequences: [] } };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "generation" } });
    await flushUi();
    const temperature = Array.from(document.querySelectorAll<HTMLInputElement>('input[type="number"]'))[1];
    type(temperature, "");
    await flushUi();
    buttonNamed("Duplicate").click();
    await flushUi();
    const row = Array.from(document.querySelectorAll(".model-row")).find((candidate) => candidate.textContent?.includes("proxy:MixedCase-Model"))!;
    Array.from(row.querySelectorAll("button")).find((button) => button.textContent === "warm-copy")!.click();
    await new Promise((resolve) => setTimeout(resolve, 850));
    await flushUi();

    expect(settingsApi.saveSettings, "the binding is all that changed, and it waits").not.toHaveBeenCalled();
    expect(document.querySelector('[role="alert"]')?.textContent).toBe(
      "Preset warm holds no parameter, so it stays as last saved: give it one, or delete it. "
      + "Preset warm-copy holds no parameter, so it is not saved: give it one, or delete it. "
      + "Model proxy:MixedCase-Model takes preset warm-copy once that preset saves.",
    );
    expect(saveState()).toBe("Changes not saved yet");

    const maxTokens = document.querySelector<HTMLInputElement>('input[type="number"]')!;
    type(maxTokens, "0");
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.generation_presets["warm-copy"]).toEqual({ max_tokens: 0, temperature: null, stop_sequences: [] });
    expect(payload.models["proxy:MixedCase-Model"].generation_preset).toBe("warm-copy");
  });

  it("names each duplicate of a preset apart", async () => {
    const settings = emptySettings();
    settings.generation_presets = { warm: { max_tokens: 64, temperature: null, stop_sequences: [] } };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "generation" } });
    await flushUi();
    buttonNamed("Duplicate").click();
    await flushUi();
    buttonNamed("warm").click();
    await flushUi();
    buttonNamed("Duplicate").click();
    await waitForSaveCall();
    await flushUi();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)!;
    expect(Object.keys(payload.generation_presets).sort()).toEqual(["warm", "warm-copy", "warm-copy-2"]);
  });

  it("sends back a preset the gateway already holds empty, and says Saved", async () => {
    const settings = emptySettings();
    settings.generation_presets = { hollow: { max_tokens: null, temperature: null, stop_sequences: [], metadata: null } };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    expect(saveState()).toBe("All changes saved");
    const judge = document.querySelector<HTMLInputElement>('input[aria-label="Judge model"]')!;
    type(judge, "haiku");
    await waitForSaveCall();
    await flushUi();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.generation_presets.hollow).toEqual(settings.generation_presets.hollow);
    expect(saveState()).toBe("All changes saved");
  });

  it("never rewrites a model's loaded preset binding when another setting saves", async () => {
    const settings = configuredProvider();
    settings.generation_presets = {};
    settings.models["proxy:MixedCase-Model"] = { provider_id: "proxy", model_id: "MixedCase-Model", aliases: [], generation_preset: "missing-preset" };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    const judge = document.querySelector<HTMLInputElement>('input[aria-label="Judge model"]')!;
    type(judge, "haiku");
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.models["proxy:MixedCase-Model"].generation_preset).toBe("missing-preset");
  });

  it("counts text typed for a choice as not saved, and takes it when the page is left", async () => {
    const tab = writable<"tools" | "generation">("tools");
    const currentTab = fromStore(tab);
    component = mount(SettingsPage, { target: document.body, props: { get tab() { return currentTab.current; } } });
    await flushUi();
    keyIn(finder("Judge model"), "haiku");
    await flushUi();
    // Nothing is taken, and so nothing saved, while the person is still typing.
    expect(saveState()).toBe("Changes not saved yet");
    await new Promise((resolve) => setTimeout(resolve, 850));
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();

    tab.set("generation");
    await waitForSaveCall();
    await flushUi();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].judge).toEqual({ model: "haiku" });
    expect(saveState()).toBe("All changes saved");
  });

  it("reads what the installation offers, and reads it again once a change is saved", async () => {
    const offer = (models: string[]) => ({ catalogues: [{
      catalogue: "offered_model" as const,
      choices: models.map((value) => ({ value, description: `${value} on local`, group: "local" })),
    }] });
    vi.mocked(settingsApi.fetchSettingsChoices).mockResolvedValue(offer(["local/first"]));
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    expect(settingsApi.fetchSettingsChoices).toHaveBeenCalledTimes(1);
    const judge = finder("Judge model");
    const offered = () => {
      judge.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true }));
      flushSync();
      const names = [...document.querySelectorAll('[role="option"] strong')].map((name) => name.textContent);
      judge.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
      flushSync();
      return names;
    };
    expect(offered()).toEqual(["local/first"]);

    // What a save changes can change what is offered, so the offer is read again after it.
    vi.mocked(settingsApi.fetchSettingsChoices).mockResolvedValue(offer(["local/first", "local/second"]));
    pick("Judge model", "first");
    await waitForSaveCall();
    await flushUi();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].judge).toEqual({ model: "local/first" });
    expect(settingsApi.fetchSettingsChoices).toHaveBeenCalledTimes(2);
    expect(offered()).toEqual(["local/first", "local/second"]);
    expect(descriptionOf(judge)).toContain("local/first on local");
  });

  it("says when what the installation offers could not be read, still takes a typed name, and reads it when asked", async () => {
    vi.mocked(settingsApi.fetchSettingsChoices).mockRejectedValue(new Error("The gateway is restarting."));
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    const notice = () => [...document.querySelectorAll(".notice.warning")].find((note) => note.textContent?.includes("Could not load available options"));
    expect(notice()?.textContent).toContain("option lists show nothing. You can still type a name. The gateway is restarting.");

    type(finder("Judge model"), "local/typed");
    await waitForSaveCall();
    await flushUi();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].judge).toEqual({ model: "local/typed" });
    // Nothing is said against a name while the offer it would be checked against is unread.
    expect(document.body.textContent).not.toContain("not among what is offered");

    vi.mocked(settingsApi.fetchSettingsChoices).mockResolvedValue({ catalogues: [{ catalogue: "offered_model", choices: [{ value: "local/first" }] }] });
    notice()!.querySelector("button")!.click();
    await flushUi();
    expect(notice()).toBeUndefined();
    expect(document.body.textContent).toContain("“local/typed” is not among what is offered here now.");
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

    const judge = document.querySelector<HTMLInputElement>('input[aria-label="Judge model"]')!;
    type(judge, "haiku");
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.judge?.model).toBe("haiku");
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

  it("autosaves the judge model edited on its own from Automation", async () => {
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    const field = document.querySelector<HTMLInputElement>('input[aria-label="Judge model"]');
    if (!field) throw new Error("Judge model input was not rendered");
    type(field, "haiku");
    await waitForSaveCall();
    expect(settingsApi.saveSettings).toHaveBeenCalledWith(expect.objectContaining({ judge: { model: "haiku" } }));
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

  it("saves voice edits after leaving an invalid archive draft", async () => {
    vi.useFakeTimers();
    const tab = writable<"tools" | "voice">("tools");
    const currentTab = fromStore(tab);
    component = mount(SettingsPage, {
      target: document.body,
      props: { get tab() { return currentTab.current; }, topicId: null },
    });
    await vi.advanceTimersByTimeAsync(0);

    const delay = document.querySelector<HTMLInputElement>(
      'input[aria-label="Archive sessions after days"]',
    )!;
    type(delay, "0");
    await vi.advanceTimersByTimeAsync(700);

    tab.set("voice");
    await vi.advanceTimersByTimeAsync(0);
    expect(document.querySelector('input[aria-label="Archive sessions after days"]')).toBeNull();
    const transcription = document.querySelector<HTMLInputElement>(
      'input[aria-label="Transcription model"]',
    )!;
    type(transcription, "whisper-1");
    await vi.advanceTimersByTimeAsync(700);

    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(1);
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.lastCall!;
    expect(payload.voice).toEqual({ transcription_model: "whisper-1" });
    expect(payload).not.toHaveProperty("sessions");
    expect(transcription.value).toBe("whisper-1");
    expect(document.querySelector('[role="alert"]')).toBeNull();

    tab.set("tools");
    await vi.advanceTimersByTimeAsync(0);
    const correction = document.querySelector<HTMLInputElement>(
      'input[aria-label="Archive sessions after days"]',
    )!;
    type(correction, "14");
    await vi.advanceTimersByTimeAsync(700);
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(2);
    const [corrected] = vi.mocked(settingsApi.saveSettings).mock.lastCall!;
    expect(corrected.sessions?.archive_after_days).toBe(14);
    expect(corrected).not.toHaveProperty("voice");
    expect(document.querySelector('[role="alert"]')).toBeNull();
  });

  it("saves the voice model routes from the voice tab", async () => {
    component = mount(SettingsPage, {
      target: document.body,
      props: { tab: "voice", topicId: null },
    });
    await flushUi();

    expect(document.body.textContent).toContain("OpenAI-compatible provider");
    expect(document.body.textContent).not.toContain("Non-functional");
    const transcription = document.querySelector<HTMLInputElement>(
      'input[aria-label="Transcription model"]',
    );
    const speech = document.querySelector<HTMLInputElement>('input[aria-label="Speech model"]');
    if (!transcription || !speech) throw new Error("Voice model inputs were not rendered");
    expect(transcription.value).toBe("");
    type(transcription, " whisper-1 ");
    type(speech, "tts-1");
    await waitForSaveCall();

    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.voice).toEqual({ transcription_model: "whisper-1", speech_model: "tts-1" });
  });

  it("checks the saved speech model, shows upstream failure and allows a successful retry", async () => {
    let finishSave: ((settings: SettingsResponse) => void) | undefined;
    const initial = { ...emptySettings(), voice: { speech_model: "old-model" } };
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    vi.mocked(settingsApi.saveSettings).mockImplementationOnce(() => new Promise((resolve) => { finishSave = resolve; }));
    vi.mocked(workflowApi.checkSpeechModel)
      .mockRejectedValueOnce(new Error("upstream HTTP 404: speech model not found"))
      .mockResolvedValueOnce();
    component = mount(SettingsPage, { target: document.body, props: { tab: "voice", topicId: null } });
    await flushUi();
    const check = Array.from(document.querySelectorAll("button")).find((button) => button.textContent?.trim() === "Test speech model");
    expect(check, "Voice settings must offer a speech check").toBeDefined();
    const speechDraft = document.querySelector<HTMLInputElement>('input[aria-label="Speech model"]')!;
    type(speechDraft, "bad-model");
    // Leave a dirty draft so the pending autosave must yield to the check's save.
    const saved = { ...initial, voice: { ...initial.voice, speech_model: "bad-model" } };
    check!.click();
    await flushUi();
    await new Promise((resolve) => setTimeout(resolve, 700));
    expect(workflowApi.checkSpeechModel).not.toHaveBeenCalled();
    expect(settingsApi.saveSettings).toHaveBeenCalledTimes(1);
    expect(check!.disabled).toBe(true);
    expect(settingsApi.saveSettings).toHaveBeenCalledWith(expect.objectContaining({ voice: saved.voice }));
    finishSave!(saved);
    await flushUi();
    expect(workflowApi.checkSpeechModel).toHaveBeenCalledTimes(1);
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("HTTP 404: speech model not found");
    expect(check!.disabled).toBe(false);
    check!.click();
    await flushUi();
    expect(workflowApi.checkSpeechModel).toHaveBeenCalledTimes(2);
    expect(check!.parentElement?.querySelector('[role="status"]')?.textContent).toBe("Speech model bad-model responded.");
    expect(document.querySelector('[role="alert"]')).toBeNull();
    const speech = document.querySelector<HTMLInputElement>('input[aria-label="Speech model"]')!;
    type(speech, "other-model");
    await flushUi();
    expect(document.body.textContent).not.toContain("bad-model answered");
  });

  it("does not check speech when saving the settings fails", async () => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue({ ...emptySettings(), voice: { speech_model: "tts-1" } });
    vi.mocked(settingsApi.saveSettings).mockRejectedValueOnce(new Error("settings could not be saved"));
    component = mount(SettingsPage, { target: document.body, props: { tab: "voice", topicId: null } });
    await flushUi();
    const check = Array.from(document.querySelectorAll("button")).find((button) => button.textContent?.trim() === "Test speech model");
    expect(check, "Voice settings must offer a speech check").toBeDefined();
    check!.click();
    await flushUi();
    expect(workflowApi.checkSpeechModel).not.toHaveBeenCalled();
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("settings could not be saved");
    expect(check!.disabled).toBe(false);
  });

});

it("explains that model listings automatically offer chat models", () => {
  expect(modelManagementSource).toContain("Models listed for chat");
  expect(modelManagementSource).not.toContain("Every model the provider's listing names is offered");
});
