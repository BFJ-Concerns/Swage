import type {
  GenerationPresetConfig,
  ModelDiscoveryResponse,
  ProviderDiscoveryDraft,
  RestartStatusResponse,
  SettingsPayload,
  SettingsResponse,
} from "../types";
import type { ProviderCapabilitiesRequest } from "../protocol/ProviderCapabilitiesRequest";
import type { ProviderCapabilitiesResponse } from "../protocol/ProviderCapabilitiesResponse";
import type { ModelCheckResponse } from "../protocol/ModelCheckResponse";
import type { ProviderSignInState } from "../protocol/ProviderSignInState";
import type { SignInMethod } from "../protocol/SignInMethod";
import type { StartProviderSignInResponse } from "../protocol/StartProviderSignInResponse";
import type { SaveProviderSettings } from "../protocol/SaveProviderSettings";
import type { SaveSecuritySettingsRequest } from "../protocol/SaveSecuritySettingsRequest";
import type { SecuritySettingsResponse } from "../protocol/SecuritySettingsResponse";
import type { ProviderWrapperChoice } from "../protocol/ProviderWrapperChoice";
import type { ProviderWrapperSettings } from "../protocol/ProviderWrapperSettings";
import type { SettingsChoicesResponse } from "../protocol/SettingsChoicesResponse";
import * as generated from "../protocol/client";
import { savedInstallSecurity, securityRequestOrder, topicSecuritySaves } from "../stores/install-security";

export async function fetchSettings(): Promise<SettingsResponse> {
  return generated.getSettings();
}

// What the installation offers for each setting that names one of its own
// things: its tools, models, context assemblies and the rest.
export async function fetchSettingsChoices(): Promise<SettingsChoicesResponse> {
  return generated.getSettingsChoices();
}

export async function saveSettings(payload: SettingsPayload): Promise<SettingsResponse> {
  const baseline = payload.model_baseline;
  if (!baseline) return generated.saveSettings(payload);

  // Only rows present on one side are additions or removals. Leave an
  // unchanged row out of both, and leave gateway findings off both copies.
  const before: SettingsPayload["models"] = Object.create(null);
  const after: SettingsPayload["models"] = Object.create(null);
  for (const key of new Set([...Object.keys(baseline.models), ...Object.keys(payload.models)])) {
    const original = Object.hasOwn(baseline.models, key) ? editableModel(baseline.models[key]) : undefined;
    const edited = Object.hasOwn(payload.models, key) ? editableModel(payload.models[key]) : undefined;
    if (JSON.stringify(original) === JSON.stringify(edited)) continue;
    if (original) before[key] = original;
    if (edited) after[key] = edited;
  }
  return generated.saveSettings({ ...payload, models: after, model_baseline: { ...baseline, models: before } });
}

function editableModel(row: SettingsPayload["models"][string]) {
  const { answers, found, listed, checked, missing_from_listing, from_listing, ...editable } = row;
  return editable;
}

// Name a service address as the person's own: one an agent set is called
// only where it leads to a public address until the person names it. The
// yes holds for the address named, which is the one the person was shown:
// where the gateway holds another by now, it changes nothing and says so.
export async function trustServiceAddress(address: Record<string, unknown>): Promise<SettingsResponse> {
  return generated.changeSettings({ change: address, expecting: address });
}

export async function discoverModels(
  providerId: string,
  q = "",
  provider?: ProviderDiscoveryDraft,
): Promise<ModelDiscoveryResponse> {
  return provider
    ? generated.discoverDraftProviderModels(
      providerId,
      provider as unknown as SaveProviderSettings,
      q || undefined,
    )
    : generated.discoverProviderModels(providerId, q || undefined);
}

// What a turn on a provider does with its model rows, saved or not: the
// effort levels each is served at and whether earlier reasoning goes back.
export async function describeProviderCapabilities(
  request: ProviderCapabilitiesRequest,
): Promise<ProviderCapabilitiesResponse> {
  return generated.describeProviderCapabilities(request);
}

// Ask one of a saved provider's models what it does. What it finds arrives
// with the settings, which the gateway announces as changed.
export async function checkProviderModel(providerId: string, modelId: string): Promise<ModelCheckResponse> {
  return generated.checkProviderModel(providerId, { model_id: modelId });
}

export async function fetchRestartStatus(): Promise<RestartStatusResponse> {
  return generated.getRestartStatus();
}

export async function restartGateway(): Promise<RestartStatusResponse> {
  return generated.restartGateway();
}

// The wrappers saved to stand around every provider call, which the gateway
// takes up when it starts, and those the installed plugins offer.
export async function fetchProviderWrappers(): Promise<ProviderWrapperSettings> {
  return generated.getProviderWrappers();
}

// Saves `wrappers` in place of `replaces`, the list as it was read here, and
// is refused where another has been saved since.
export async function saveProviderWrappers(
  wrappers: ProviderWrapperChoice[],
  replaces: ProviderWrapperChoice[],
  replace_unreadable?: string,
): Promise<ProviderWrapperSettings> {
  return generated.saveProviderWrappers({ wrappers, replaces, replace_unreadable });
}

// Security checks per scope (C69): what sessions in the install or in one
// topic run under, the scope's own overrides, and each check standing
// relaxed with the scope that relaxed it.
export async function fetchInstallSecuritySettings(): Promise<SecuritySettingsResponse> {
  return generated.getInstallSecuritySettings();
}

// Install saves answered so far, and how many are on their way now.
let installSavesAnswered = 0;
let installSavesInFlight = 0;

// A save's answer is the install's state once the save applied, so it takes
// its place in the page's order when it arrives: newer than any reading
// sent before then, which the gateway may have answered first. Where
// another save was on its way at the same time, which of the two the
// gateway applied last is unknown, so the install is read again once both
// have answered and that reading is published after them.
export async function saveInstallSecuritySettings(
  overrides: SaveSecuritySettingsRequest,
): Promise<SecuritySettingsResponse> {
  const answeredBefore = installSavesAnswered;
  installSavesInFlight += 1;
  let saved: SecuritySettingsResponse;
  try {
    saved = await generated.saveInstallSecuritySettings(overrides);
  } finally {
    installSavesInFlight -= 1;
  }
  installSavesAnswered += 1;
  savedInstallSecurity.set({ asked: securityRequestOrder(), value: saved });
  const overlapped = installSavesInFlight > 0 || installSavesAnswered - answeredBefore > 1;
  if (overlapped && installSavesInFlight === 0) {
    const asked = securityRequestOrder();
    try {
      savedInstallSecurity.set({ asked, value: await generated.getInstallSecuritySettings() });
    } catch {
      // The saves themselves succeeded; a view's next reading settles it.
    }
  }
  return saved;
}

export async function fetchTopicSecuritySettings(topicId: string): Promise<SecuritySettingsResponse> {
  return generated.getTopicSecuritySettings(topicId);
}

export async function saveTopicSecuritySettings(
  topicId: string,
  overrides: SaveSecuritySettingsRequest,
): Promise<SecuritySettingsResponse> {
  const saved = await generated.saveTopicSecuritySettings(topicId, overrides);
  topicSecuritySaves.update((count) => count + 1);
  return saved;
}

export async function fetchProviderSignIn(providerId: string): Promise<ProviderSignInState> {
  return generated.getProviderSignInState(providerId);
}

export async function startProviderSignIn(
  providerId: string,
  method: SignInMethod = "browser",
): Promise<StartProviderSignInResponse> {
  return generated.startProviderSignIn(providerId, { method });
}

export async function signOutProvider(providerId: string): Promise<ProviderSignInState> {
  return generated.signOutProvider(providerId);
}

export function emptyPreset(): GenerationPresetConfig {
  return { stop_sequences: [] };
}

export const fetchProviderSecrets = generated.listSecrets;
