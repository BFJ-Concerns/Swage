// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { fromStore, writable } from "svelte/store";
import { emptySettings } from "./fixtures/settings";
import SettingsPage from "../components/SettingsPage.svelte";
import * as settingsApi from "../api/settings";
import {
  buttonNamed,
  closeInstallation,
  configuredProvider,
  fieldError,
  flushUi,
  keyIn,
  openInstallation,
  openProvider,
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

describe("SettingsPage: generation presets", () => {
  let component: MountedComponent | undefined;

  beforeEach(openInstallation);

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    closeInstallation();
  });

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
    const limit = document.querySelector<HTMLInputElement>('input[aria-label="Shell command time limit in seconds"]')!;
    type(limit, "45");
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
    const limit = document.querySelector<HTMLInputElement>('input[aria-label="Shell command time limit in seconds"]')!;
    type(limit, "45");
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.models["proxy:MixedCase-Model"].generation_preset).toBe("missing-preset");
  });

  it("gives a model a preset only once the preset can save as it is shown", async () => {
    const settings = configuredProvider();
    const key = settings.default_model;
    settings.generation_presets = {
      fast: { max_tokens: 5, temperature: null, stop_sequences: [] },
      slow: { max_tokens: 9, temperature: null, stop_sequences: [] },
    };
    settings.models[key].generation_preset = "slow";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "generation" } });
    await flushUi();
    vi.useFakeTimers();
    flushSync(() => buttonNamed("fast").click());
    const tokens = () => document.querySelector<HTMLInputElement>('input[type="number"]')!;
    type(tokens(), "-1");
    flushSync();
    [...document.querySelectorAll<HTMLButtonElement>(".model-row button")].find((button) => button.textContent === "fast")!.click();
    await vi.advanceTimersByTimeAsync(1000);
    // The saved preset called fast holds other numbers than those shown.
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    expect(document.body.textContent).toContain(`Model ${key} takes preset fast once that preset saves.`);
    type(tokens(), "512");
    await vi.advanceTimersByTimeAsync(1000);
    const [request] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(request.generation_presets.fast.max_tokens).toBe(512);
    expect(request.models[key].generation_preset).toBe("fast");
  });

  it.each(["left", "still being typed in"])("gives a model no preset whose number cannot be read, with the field %s", async (when) => {
    const settings = configuredProvider();
    const key = settings.default_model;
    settings.generation_presets = {
      fast: { max_tokens: 5, temperature: null, stop_sequences: [] },
      slow: { max_tokens: 9, temperature: null, stop_sequences: [] },
    };
    settings.models[key].generation_preset = "slow";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(settings);
    component = mount(SettingsPage, { target: document.body, props: { tab: "generation" } });
    await flushUi();
    vi.useFakeTimers();
    flushSync(() => buttonNamed("fast").click());
    const tokens = document.querySelector<HTMLInputElement>('input[type="number"]')!;
    let badInput = true;
    Object.defineProperty(tokens, "validity", { configurable: true, get: () => ({ badInput }) });
    tokens.dispatchEvent(new Event("input", { bubbles: true }));
    if (when === "left") tokens.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    [...document.querySelectorAll<HTMLButtonElement>(".model-row button")].find((button) => button.textContent === "fast")!.click();
    await vi.advanceTimersByTimeAsync(1000);
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    expect(document.body.textContent).toContain(`Model ${key} takes preset fast once that preset saves.`);
    badInput = false;
    type(tokens, "512");
    await vi.advanceTimersByTimeAsync(1000);
    const [request] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(request.generation_presets.fast.max_tokens).toBe(512);
    expect(request.models[key].generation_preset).toBe("fast");
  });
});
