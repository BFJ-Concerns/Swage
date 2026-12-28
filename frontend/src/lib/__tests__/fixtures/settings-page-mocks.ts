// The API modules a Settings page test stands in for. This file imports none
// of them, so a test file can load it while they are being mocked.
import { vi } from "vitest";

export const settingsApi = () => ({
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
});

export const agentDefinitionsApi = () => ({
  agentCatalogue: vi.fn(),
  listEffectiveAgentDefinitions: vi.fn(async () => []),
  globalAgentDefinitions: vi.fn(),
});

export const skillsApi = () => ({
  listEverySkill: vi.fn(),
});

export const workflowsApi = () => ({
  checkSpeechModel: vi.fn(),
  downloadRecoveryExport: vi.fn(),
  captureRecoveryExport: vi.fn(),
  listRecoveryExports: vi.fn(),
});

export const pluginsApi = () => ({
  listPlugins: vi.fn(async () => []),
  readPluginListing: vi.fn(async () => ({ plugins: [], provider_calls: { file: "", wrappers: [] } })),
  getPluginSettingsSection: vi.fn(async () => ({ revision: 1, values: { mode: "normal" }, overridden: false })),
});
