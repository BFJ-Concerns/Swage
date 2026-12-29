// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { fromStore, writable } from "svelte/store";
import { emptySettings } from "./fixtures/settings";
import SettingsPage from "../components/SettingsPage.svelte";
import type { SettingsResponse } from "../types";
import * as settingsApi from "../api/settings";
import {
  buttonLabelled,
  buttonNamed,
  choose,
  closeInstallation,
  configuredProvider,
  edit,
  editingAcrossReadings,
  field,
  finder,
  flushUi,
  keyIn,
  modelSetting,
  nameField,
  offerSwitch,
  openInstallation,
  openModelSettings,
  openProvider,
  providerHead,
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

describe("SettingsPage: drafts held over changes made elsewhere", () => {
  let component: MountedComponent | undefined;

  beforeEach(openInstallation);

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    closeInstallation();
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

  /** A Tools page open while an agent sets the archive delay to 30 days and the context assembly. */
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
    live.context.assembly = "agent-choice";
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
    return { announce: async () => { revision.set(1); await flushUi(); } };
  }

  it("shows a runtime setting an agent changed and never sends the old value back", async () => {
    const agent = await openWhileAnAgentChanges();
    await agent.announce();
    expect(field("Archive sessions after days").value).toBe("30");
    expect(field("Context assembly").value).toBe("agent-choice");
    expect(saveState()).not.toBe("Changes not saved yet");

    // Another setting of the section the agent changed goes with its new value.
    edit("Maximum delegation depth", "6");
    await waitForSaveCall();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.sessions).toEqual({ archive_after_days: 30, max_delegation_depth: 6 });
    expect(payload).not.toHaveProperty("context");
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
    const agent = await openWhileAnAgentChanges(() => edit("Context assembly", "my-choice"));
    await agent.announce();
    expect(field("Context assembly").value).toBe("my-choice");
    expect(field("Archive sessions after days").value).toBe("30");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].context?.assembly).toBe("my-choice");
  });

  it("leaves an agent's change alone when a save goes before the page hears of it", async () => {
    await openWhileAnAgentChanges();
    vi.mocked(settingsApi.saveSettings).mockImplementationOnce(async (payload) => ({
      ...emptySettings(), context: { ...emptySettings().context, assembly: "agent-choice" }, sessions: { ...emptySettings().sessions, archive_after_days: 30 },
      memory: payload.memory!,
    }));
    edit("Curate memory after idle minutes", "27");
    await waitForSaveCall();
    await flushUi();
    const [payload] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(payload.memory?.curator_idle_minutes).toBe(27);
    expect(payload).not.toHaveProperty("sessions");
    expect(payload).not.toHaveProperty("context");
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
    // The other provider starts closed. The model was replaced in an open one.
    if (group === "provider") flushSync(() => providerHead("proxy").click());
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

  // A page whose provider was removed elsewhere while its key was being
  // typed, so its draft waits for a decision.
  async function heldProvider() {
    const refresh = await editingAcrossReadings("providers", configuredProvider());
    await openProvider();
    type(document.querySelector<HTMLInputElement>("#provider-proxy-key")!, "pending");
    await refresh(emptySettings());
    expect(buttonNamed("Restore provider")).toBeTruthy();
    return refresh;
  }

  function replacementProvider(): SettingsResponse {
    const live = configuredProvider();
    live.providers.proxy.base_url = "https://theirs.example";
    live.models = { "proxy:theirs": { ...live.models["proxy:MixedCase-Model"], model_id: "theirs" } };
    live.default_model = "proxy:theirs";
    live.light_model = "proxy:theirs";
    return live;
  }

  function removeModelRow(key: string): void {
    openModelSettings(key);
    flushSync(() => document.getElementById(document.querySelector(`button[aria-label="Settings for ${key}"]`)!.getAttribute("aria-controls")!)!
      .querySelector<HTMLButtonElement>(".danger")!.click());
  }

  it("keeps the saved model choices while the provider that holds them waits for a decision", async () => {
    const refresh = await heldProvider();
    await refresh(replacementProvider());
    vi.useFakeTimers();
    removeModelRow("proxy:theirs");
    choose(document.querySelector<HTMLSelectElement>("#default-model")!, "proxy:theirs");
    await vi.advanceTimersByTimeAsync(1000);
    for (const [request] of vi.mocked(settingsApi.saveSettings).mock.calls) {
      expect(request).toMatchObject({ light_model: "proxy:theirs", default_model: "proxy:theirs" });
      expect(request.models["proxy:theirs"]).toBeDefined();
    }
    buttonNamed("Discard my draft").click();
    await vi.advanceTimersByTimeAsync(1000);
    flushSync(() => providerHead("proxy").click());
    expect(offerSwitch("proxy:theirs")).toBeTruthy();
    expect(document.querySelector<HTMLSelectElement>("#light-model")!.value).toBe("proxy:theirs");
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
  });

  it("removes a provider with the model whose draft is held", async () => {
    const key = "proxy:MixedCase-Model";
    const refresh = await editingAcrossReadings("providers", configuredProvider());
    await openProvider();
    openModelSettings(key);
    type(nameField(key), "my name");
    const gone = configuredProvider();
    gone.models = {};
    gone.default_model = "";
    await refresh(gone);
    const back = configuredProvider();
    back.models[key].aliases = ["their name"];
    await refresh(back);
    expect(buttonNamed("Replace saved model")).toBeTruthy();
    vi.useFakeTimers();
    flushSync(() => buttonNamed("Remove this provider…").click());
    document.querySelector<HTMLButtonElement>('[aria-label^="Remove provider "]')!.click();
    await vi.advanceTimersByTimeAsync(1000);
    const [request] = vi.mocked(settingsApi.saveSettings).mock.calls.at(-1)!;
    expect(request.providers).toEqual({});
    expect(request.models).toEqual({});
  });

  it("says which address a replacement overwrites and whose models it takes", async () => {
    const refresh = await heldProvider();
    await refresh(replacementProvider());
    const notice = document.querySelector(".draft-conflict")!.textContent!;
    expect(notice).toContain("https://theirs.example");
    expect(notice).toContain("https://Proxy.Example/v1");
    expect(notice).toContain("proxy:theirs");
  });

  it("restores a provider with the models that went with it, and says which", async () => {
    const key = "proxy:MixedCase-Model";
    const initial = configuredProvider();
    initial.models["proxy:listed"] = { ...initial.models[key], model_id: "listed", from_listing: true };
    const refresh = await editingAcrossReadings("providers", initial);
    await openProvider();
    type(document.querySelector<HTMLInputElement>("#provider-proxy-key")!, "pending");
    await refresh(emptySettings());
    const notice = document.querySelector(".draft-conflict")!.textContent!;
    expect(notice).toContain(key);
    expect(notice).not.toContain("proxy:listed");
    expect(notice).toContain("listing");
    vi.useFakeTimers();
    await vi.advanceTimersByTimeAsync(1000);
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
    buttonNamed("Restore provider").click();
    await vi.advanceTimersByTimeAsync(1000);
    const [request] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(request.providers.proxy.base_url).toBe("https://Proxy.Example/v1");
    expect(Object.keys(request.models)).toEqual([key]);
  });

  it("asks a later provider of a discarded one's name for nothing until it is opened", async () => {
    const refresh = await heldProvider();
    buttonNamed("Discard my draft").click();
    await flushUi();
    vi.mocked(settingsApi.discoverModels).mockClear();
    await refresh(replacementProvider());
    expect(providerHead("proxy").getAttribute("aria-expanded")).toBe("false");
    expect(settingsApi.discoverModels).not.toHaveBeenCalled();
    await openProvider("proxy");
    expect(settingsApi.discoverModels).toHaveBeenCalled();
  });

  it("closes a replacement that arrived before the draft was discarded, and asks it for nothing", async () => {
    const refresh = await heldProvider();
    await refresh(replacementProvider());
    vi.mocked(settingsApi.discoverModels).mockClear();
    buttonNamed("Discard my draft").click();
    await flushUi();
    expect(providerHead("proxy").getAttribute("aria-expanded")).toBe("false");
    expect(settingsApi.discoverModels).not.toHaveBeenCalled();
    await openProvider("proxy");
    expect(settingsApi.discoverModels).toHaveBeenCalled();
  });

  // Codex as another window can leave it: gone, or another account's.
  function codex(stateDir?: string): SettingsResponse {
    const settings = emptySettings();
    settings.providers.codex = { protocol: "codex", display_name: "Codex", has_credential: false, state_dir: stateDir ?? null };
    settings.default_provider = "codex";
    settings.models["codex:mine"] = { provider_id: "codex", model_id: "mine", aliases: [], generation_preset: null };
    return settings;
  }
  const deviceCode = () => document.querySelector<HTMLInputElement>(".device-code");

  it("leaves a sign-in with the provider it was for when another takes its name", async () => {
    const begun = Promise.withResolvers<Awaited<ReturnType<typeof settingsApi.startProviderSignIn>>>();
    vi.mocked(settingsApi.startProviderSignIn).mockReturnValue(begun.promise);
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    const refresh = await editingAcrossReadings("providers", codex());
    await openProvider();
    flushSync(() => buttonNamed("Use device code").click());
    await refresh(emptySettings());
    await refresh(codex("/srv/theirs"));
    expect(providerHead("codex").getAttribute("aria-expanded")).toBe("false");
    begun.resolve({ method: "device_code", verification_url: "https://auth.example/device", user_code: "CODE-1234", login_id: "device" });
    await flushUi();
    expect(providerHead("codex").textContent).not.toContain("Sign-in pending");
    await openProvider("codex");
    expect(deviceCode()).toBeNull();
    open.mockRestore();
  });

  it("takes a sign-in away while its provider waits for a decision, and from the one that replaces it", async () => {
    vi.mocked(settingsApi.startProviderSignIn).mockResolvedValue({ method: "device_code", verification_url: "https://auth.example/device", user_code: "CODE-1234", login_id: "device" });
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    const refresh = await editingAcrossReadings("providers", codex());
    await openProvider();
    flushSync(() => buttonNamed("Use device code").click());
    await flushUi();
    expect(deviceCode()).not.toBeNull();
    // An edited model holds its provider too when both go.
    vi.mocked(settingsApi.saveSettings).mockReturnValue(new Promise(() => {}));
    openModelSettings("codex:mine");
    keyIn(nameField("codex:mine"), "my name");
    await refresh(emptySettings());
    expect(buttonNamed("Restore provider")).toBeTruthy();
    expect(deviceCode()).toBeNull();

    vi.mocked(settingsApi.fetchProviderSignIn).mockClear();
    vi.mocked(settingsApi.fetchProviderSignIn).mockResolvedValue({ status: "signed_in", account: { kind: "subscription", email: "them@example.com", plan: null } });
    await refresh(codex("/srv/theirs"));
    expect(settingsApi.fetchProviderSignIn).not.toHaveBeenCalled();
    expect(document.body.textContent).not.toContain("them@example.com");

    vi.mocked(settingsApi.discoverModels).mockClear();
    [...document.querySelectorAll("button")].find((button) => button.textContent?.startsWith("Discard"))!.click();
    await flushUi();
    expect(providerHead("codex").getAttribute("aria-expanded")).toBe("false");
    expect(deviceCode()).toBeNull();
    expect(settingsApi.discoverModels).not.toHaveBeenCalled();
    // Its own sign-in is asked for, as any saved provider's is.
    expect(settingsApi.fetchProviderSignIn).toHaveBeenCalledTimes(1);
    open.mockRestore();
  });

  it("restores a provider's model without a preset that another has taken the name of", async () => {
    const key = "proxy:MixedCase-Model";
    const initial = configuredProvider();
    initial.generation_presets["preset-1"] = { max_tokens: 5, temperature: null, stop_sequences: [] };
    initial.models[key].generation_preset = "preset-1";
    const refresh = await editingAcrossReadings("providers", initial);
    await openProvider();
    type(document.querySelector<HTMLInputElement>("#provider-proxy-key")!, "pending");
    await refresh(emptySettings());
    const replaced = emptySettings();
    replaced.generation_presets["preset-1"] = { max_tokens: 9000, temperature: 2, stop_sequences: [] };
    await refresh(replaced);
    expect(document.querySelector(".draft-conflict")!.textContent).toMatch(/without .*preset-1/);
    vi.useFakeTimers();
    buttonNamed("Restore provider").click();
    await vi.advanceTimersByTimeAsync(1000);
    const [request] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(request.models[key]).toBeDefined();
    expect(request.models[key].generation_preset ?? null).toBeNull();
    expect(request.generation_presets["preset-1"].max_tokens).toBe(9000);
  });
});
