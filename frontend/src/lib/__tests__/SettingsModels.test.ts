// @vitest-environment jsdom
import type { ModelCheckResponse } from "../protocol/ModelCheckResponse";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import modelManagementSource from "../components/settings/ProviderModelManagement.svelte?raw";
import { fromStore, writable } from "svelte/store";
import SettingsPage from "../components/SettingsPage.svelte";
import type { SettingsResponse } from "../types";
import * as settingsApi from "../api/settings";
import * as pluginsApi from "../api/plugins";
import {
  answersOf,
  buttonLabelled,
  buttonNamed,
  choose,
  closeInstallation,
  configuredProvider,
  descriptionOf,
  fieldError,
  flushUi,
  listing,
  modelSetting,
  nameField,
  offerSwitch,
  openInstallation,
  openModelSettings,
  openProvider,
  pluginWithProviders,
  protocolDefaults,
  switchTogether,
  type,
  waitForSaveCall,
  type MountedComponent,
} from "./fixtures/settings-page";

vi.mock("../api/settings", async () => (await import("./fixtures/settings-page-mocks")).settingsApi());
vi.mock("../api/agent-definitions", async () => (await import("./fixtures/settings-page-mocks")).agentDefinitionsApi());
vi.mock("../api/skills", async () => (await import("./fixtures/settings-page-mocks")).skillsApi());
vi.mock("../api/workflows", async () => (await import("./fixtures/settings-page-mocks")).workflowsApi());
vi.mock("../api/plugins", async () => (await import("./fixtures/settings-page-mocks")).pluginsApi());

describe("SettingsPage: models", () => {
  let component: MountedComponent | undefined;

  beforeEach(openInstallation);

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    closeInstallation();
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
    expect(document.body.textContent).not.toContain("failed:");

    vi.mocked(settingsApi.checkProviderModel).mockResolvedValueOnce({ requests: 7, failures: ["the provider answered HTTP 400: Could not process image"] });
    again().click();
    await vi.waitFor(() => expect(document.body.textContent).toContain("Checked. 7 requests sent. 1 failed: the provider answered HTTP 400: Could not process image."));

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
});

it("explains that model listings automatically offer chat models", () => {
  expect(modelManagementSource).toContain("Models listed for chat");
  expect(modelManagementSource).not.toContain("Every model the provider's listing names is offered");
});
