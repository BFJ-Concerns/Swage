import { savedInstallSecurity } from "../../stores/install-security";
import type { ModelAnswer } from "../../protocol/ModelAnswer";
import type { ModelAnswers } from "../../protocol/ModelAnswers";
import { vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { fromStore, writable } from "svelte/store";
import { emptySettings } from "./settings";
import SettingsPage from "../../components/SettingsPage.svelte";
import type { Topic } from "../../types";
import type { SettingsPayload, SettingsResponse } from "../../types";
import * as agentDefinitionsApi from "../../api/agent-definitions";
import * as settingsApi from "../../api/settings";
import * as skillsApi from "../../api/skills";
import * as workflowApi from "../../api/workflows";
import * as pluginsApi from "../../api/plugins";
import type { PluginListResponse } from "../../protocol/PluginListResponse";
import type { PluginSummary } from "../../protocol/PluginSummary";
import type { ProviderCallPlacement } from "../../protocol/ProviderCallPlacement";

// Autosave runs on the page's own debounce, against the real clock. The wait
// below bounds a save that never comes, not how quickly one comes: a loaded
// machine can stall these tests for seconds, so the bound and the file's
// test timeout are generous.
vi.setConfig({ testTimeout: 30_000 });

export type MountedComponent = ReturnType<typeof mount>;

export const protocolDefaults = {
  accepts_supplied_reasoning: { answer: false, grounds: "the protocol's grounds for supplied reasoning" },
  drops_earlier_reasoning: { answer: true, grounds: "the protocol's grounds for earlier reasoning" },
  effort_change_costs_cache: {},
  carries_images: true,
  reads_images: { answer: true, grounds: "the protocol's grounds for images" },
  supports_tools: { answer: true, grounds: "the protocol's grounds for tools" },
  carries_effort_parameters: true,
};

// The gateway's answers for one row: the protocol's own, but for those given.
export function answersOf(given: Partial<ModelAnswers>): ModelAnswers {
  const byDefault: ModelAnswer = { answer: true, source: "protocol_default", why: "The default for its provider's protocol." };
  return {
    accepts_supplied_reasoning: byDefault, drops_earlier_reasoning: byDefault,
    reads_images: byDefault, supports_tools: byDefault, effort_change_costs_cache: byDefault, ...given,
  };
}

export async function flushUi(): Promise<void> {
  for (let attempt = 0; attempt < 12; attempt += 1) {
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

export async function waitForSaveCall(): Promise<void> {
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
export async function openProvider(id?: string): Promise<void> {
  const settings = await vi.mocked(settingsApi.fetchSettings).mock.results.at(-1)?.value as SettingsResponse;
  const wanted = id ?? (settings.default_provider || Object.keys(settings.providers).sort()[0]);
  const head = Array.from(document.querySelectorAll<HTMLElement>("[data-provider-id]"))
    .find((section) => section.dataset.providerId === wanted)
    ?.querySelector<HTMLButtonElement>("button.provider-collapse");
  if (!head) throw new Error(`No section for provider ${wanted}\n${document.body.textContent ?? ""}`);
  if (head.getAttribute("aria-expanded") !== "true") flushSync(() => head.click());
  await flushUi();
}

export function buttonNamed(name: string): HTMLButtonElement {
  const button = Array.from(document.querySelectorAll("button")).find(
    (candidate) => candidate.textContent?.trim() === name,
  );
  if (!button) throw new Error(`Button not found: ${name}\n${document.body.textContent ?? ""}`);
  return button as HTMLButtonElement;
}

// An installed plugin declaring the model provider adapters named.
export function pluginWithProviders(name: string, providers: string[], sharedLocations: string[] = []): PluginSummary {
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
export function listing(plugins: PluginSummary[], providerCalls: ProviderCallPlacement = { file: "", wrappers: [] }): PluginListResponse {
  return { plugins, provider_calls: providerCalls };
}

export function choose(select: HTMLSelectElement, value: string): void {
  select.value = value;
  select.dispatchEvent(new Event("change", { bubbles: true }));
}

// Type a value into a field. A number field, or one that finds a choice, is
// then left, as by Tab, which is when the page takes what was typed into it.
export function type(input: HTMLInputElement, value: string): void {
  keyIn(input, value);
  if (input.type === "number" || input.role === "combobox") input.dispatchEvent(new Event("change", { bubbles: true }));
}

// The field that finds a choice for the setting named.
export function finder(label: string): HTMLInputElement {
  const field = document.querySelector<HTMLInputElement>(`input[role="combobox"][aria-label="${label}"]`);
  if (!field) throw new Error(`No field finds a choice for ${label}\n${document.body.textContent ?? ""}`);
  return field;
}

// Type into a field that finds a choice and take what its list marks: the
// best match, or what was typed where nothing offered matches.
export function pick(label: string, typed: string): void {
  const field = finder(label);
  keyIn(field, typed);
  flushSync();
  field.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
  flushSync();
}

export function renameBundle(from: string, to: string): void {
  const field = document.querySelector<HTMLInputElement>(`input[aria-label="Name of the bundle ${from}"]`)!;
  field.value = to;
  field.dispatchEvent(new Event("change", { bubbles: true }));
  flushSync();
}

// Start a tool bundle under the name given.
export function addBundle(name: string): void {
  keyIn(document.querySelector<HTMLInputElement>('input[aria-label="Name for a new bundle"]')!, name);
  flushSync();
  buttonNamed("Add bundle").click();
  flushSync();
}

// Type into a field and stay in it.
export function keyIn(input: HTMLInputElement, value: string): void {
  input.value = value;
  input.dispatchEvent(new Event("input", { bubbles: true }));
}

// A model's own settings stay closed until its row's disclosure opens them.
export function openModelSettings(key: string): void {
  const disclosure = document.querySelector<HTMLButtonElement>(`button[aria-label="Settings for ${key}"]`);
  if (!disclosure) throw new Error(`No settings disclosure for ${key}\n${document.body.textContent ?? ""}`);
  if (disclosure.getAttribute("aria-expanded") !== "true") flushSync(() => disclosure.click());
}

// One of a model's settings, opened from its row.
export function modelSetting(key: string, label: string): HTMLSelectElement {
  openModelSettings(key);
  return document.querySelector<HTMLSelectElement>(`select[aria-label="${label} for ${key}"]`)!;
}

// The switch that offers a model wherever a model is chosen.
export function offerSwitch(key: string): HTMLButtonElement | null {
  return document.querySelector<HTMLButtonElement>(`button[role="switch"][aria-label="Offer ${key}"]`);
}

// A button by its full accessible name, where the words it shows are not the whole of it.
export function buttonLabelled(name: string): HTMLButtonElement {
  const button = document.querySelector<HTMLButtonElement>(`button[aria-label="${name}"]`);
  if (!button) throw new Error(`Button not found: ${name}\n${document.body.textContent ?? ""}`);
  return button;
}

// One of the two buttons that switch a provider's models together, by its full name.
export function switchTogether(name: string): HTMLButtonElement {
  return buttonLabelled(name);
}

// What the page says of whether its changes are saved.
export function saveState(): string | undefined {
  return document.querySelector('.save-dock [role="status"]')?.textContent?.trim();
}

// The refusal a control names among its descriptions, said beside it.
export function fieldError(control: Element): HTMLElement | null {
  return (control.getAttribute("aria-describedby") ?? "").split(/\s+/).filter(Boolean)
    .map((id) => document.getElementById(id))
    .find((element) => element?.getAttribute("role") === "alert") ?? null;
}

// The text a control names as its description.
export function descriptionOf(control: Element): string {
  return (control.getAttribute("aria-describedby") ?? "").split(/\s+/).filter(Boolean)
    .map((id) => document.getElementById(id)?.textContent ?? "").join(" ");
}

// The topic of the session in view, as the shell passes it to Settings.
export const selectedTopic = [{ id: "selected-topic", name: "Selected topic" }] as unknown as Topic[];

export function configuredProvider(source: "environment" | "stored" | "none" = "none"): SettingsResponse {
  const settings = emptySettings();
  settings.providers.proxy = { protocol: "openai", display_name: "Homelab proxy", base_url: "https://Proxy.Example/v1", api_key_secret_ref: source === "stored" ? "secret:existing" : null, api_key_env: source === "environment" ? "PROXY_KEY" : null, has_credential: source !== "none" };
  settings.models["proxy:MixedCase-Model"] = { provider_id: "proxy", model_id: "MixedCase-Model", aliases: [], generation_preset: null };
  settings.default_model = "proxy:MixedCase-Model";
  settings.default_provider = "proxy";
  if (source === "stored") settings.listed_model_counts = { proxy: 1 };
  return settings;
}

export const field = (label: string) => document.querySelector<HTMLInputElement>(`input[aria-label="${label}"]`)!;

export function edit(label: string, value: string) {
  type(field(label), value);
}

export function providerHead(id: string): HTMLButtonElement {
  return document.querySelector<HTMLButtonElement>(`[data-provider-id="${id}"] button.provider-collapse`)!;
}

export function nameField(key: string): HTMLInputElement {
  return document.querySelector<HTMLInputElement>(`input[aria-label="Name for ${key}"]`)!;
}

// The page a helper here opened, which closes with the installation.
let opened: MountedComponent | undefined;

export async function editingAcrossReadings(tab: "generation" | "providers" | "tools" | "messages", initial: SettingsResponse, props: { provider?: string } = {}) {
  vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
  const revision = writable(0);
  const current = fromStore(revision);
  opened = mount(SettingsPage, { target: document.body, props: {
    ...props, tab, get settingsRevision() { return current.current; },
  } });
  await flushUi();
  return async (live: SettingsResponse) => {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
    revision.update(n => n + 1);
    await flushUi();
  };
}

export function offerSavedKey() {
  vi.mocked(settingsApi.fetchProviderSecrets).mockResolvedValue({ secrets: [{ id: "chosen", name: "Proxy credential", reference: "secret:chosen", material_kind: "provider_key", owner_kind: "provider", backend_kind: "managed", scope_kind: "global", scope_id: null, metadata: {}, details: {}, status: "active", created_at: "2026-01-01", updated_at: "2026-01-01", revoked_at: null, revealed_value: null }], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
}

export function changeKey(source: "paste" | "selection") {
  if (source === "paste") type(document.querySelector<HTMLInputElement>("#provider-proxy-key")!, "replacement");
  else choose(document.querySelector<HTMLSelectElement>('select[aria-label^="Use another saved key"]')!, "secret:chosen");
}

// What the mocked gateway's save answers of each provider's saved listing.
export const gatewayAnswers: { listedCounts: Record<string, number> } = { listedCounts: {} };

// An empty installation whose saves the gateway takes as sent.
export function openInstallation(): void {
  gatewayAnswers.listedCounts = {};
  window.localStorage.clear();
  vi.mocked(pluginsApi.listPlugins).mockReset().mockResolvedValue([]);
  vi.mocked(pluginsApi.readPluginListing).mockReset().mockResolvedValue(listing([]));
  vi.mocked(settingsApi.fetchProviderSignIn).mockReset().mockResolvedValue({ status: "signed_out", account: null });
  vi.mocked(settingsApi.fetchProviderSecrets).mockReset().mockResolvedValue({ secrets: [], problems: [], managed_backend: { status: "ready", detail: "", key_source: null } });
  vi.mocked(settingsApi.fetchSettings).mockResolvedValue(emptySettings());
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
      api_key_secret_ref: provider.api_key_secret_ref ?? (api_key ? `secret://managed/${id}` : null),
      program_setup: provider.program_setup ?? false,
      has_credential: Boolean(provider.api_key_secret_ref || provider.api_key_env || api_key),
    }])),
    default_provider: payload.default_provider,
    models: payload.models,
    model_effort_choices: {},
    default_model: payload.default_model,
    default_model_automatic: payload.default_model_automatic ?? false,
    listed_model_counts: gatewayAnswers.listedCounts,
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
    busy_send: payload.busy_send ?? held.busy_send,
    sessions: payload.sessions ?? held.sessions,
    memory: payload.memory ?? held.memory,
    logins: payload.logins ?? held.logins,
    attachments: payload.attachments ?? held.attachments,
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
}

export function closeInstallation(): void {
  if (opened) unmount(opened);
  opened = undefined;
  savedInstallSecurity.set(null);
  document.body.innerHTML = "";
  vi.clearAllMocks();
  vi.useRealTimers();
}
