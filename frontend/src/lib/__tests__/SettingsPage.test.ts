// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { fromStore, writable } from "svelte/store";
import { emptySettings } from "./fixtures/settings";
import SettingsPage from "../components/SettingsPage.svelte";
import type { SettingsResponse } from "../types";
import * as agentDefinitionsApi from "../api/agent-definitions";
import * as settingsApi from "../api/settings";
import * as operatorApi from "../api/operator";
import * as topicsApi from "../api/topics";
import * as surfaceApi from "../api/work-surface";
import * as generated from "../protocol/client";
import * as skillsApi from "../api/skills";
import * as workflowApi from "../api/workflows";
import {
  buttonNamed,
  closeInstallation,
  configuredProvider,
  descriptionOf,
  editingAcrossReadings,
  finder,
  flushUi,
  keyIn,
  openInstallation,
  openProvider,
  pick,
  saveState,
  selectedTopic,
  type,
  waitForSaveCall,
  type MountedComponent,
} from "./fixtures/settings-page";

vi.mock("../api/settings", async () => (await import("./fixtures/settings-page-mocks")).settingsApi());
vi.mock("../api/agent-definitions", async () => (await import("./fixtures/settings-page-mocks")).agentDefinitionsApi());
vi.mock("../api/skills", async () => (await import("./fixtures/settings-page-mocks")).skillsApi());
vi.mock("../api/workflows", async () => (await import("./fixtures/settings-page-mocks")).workflowsApi());
vi.mock("../api/plugins", async () => (await import("./fixtures/settings-page-mocks")).pluginsApi());

describe("SettingsPage", () => {
  let component: MountedComponent | undefined;

  beforeEach(openInstallation);

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    closeInstallation();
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

  it("defaults to Steer on an older reading and saves either choice for Send and Enter", async () => {
    const refresh = await editingAcrossReadings("messages", emptySettings());
    expect(buttonNamed("Steer").getAttribute("aria-pressed")).toBe("true");
    flushSync(() => buttonNamed("Queue").click());
    await waitForSaveCall();
    expect(settingsApi.saveSettings).toHaveBeenCalledWith(expect.objectContaining({
      busy_send: "queue", runtime_baseline: { busy_send: "steer" },
    }));
    expect(buttonNamed("Queue").getAttribute("aria-pressed")).toBe("true");

    vi.mocked(settingsApi.saveSettings).mockClear();
    await refresh({ ...emptySettings(), busy_send: "queue" });
    flushSync(() => buttonNamed("Steer").click());
    await waitForSaveCall();
    expect(settingsApi.saveSettings).toHaveBeenCalledWith(expect.objectContaining({
      busy_send: "steer", runtime_baseline: { busy_send: "queue" },
    }));
    expect(buttonNamed("Steer").getAttribute("aria-pressed")).toBe("true");
  });

  it("shows a change made by an agent without saving the previous choice back", async () => {
    const refresh = await editingAcrossReadings("messages", { ...emptySettings(), busy_send: "queue" });
    expect(buttonNamed("Queue").getAttribute("aria-pressed")).toBe("true");
    await refresh({ ...emptySettings(), busy_send: "steer" });
    expect(buttonNamed("Steer").getAttribute("aria-pressed")).toBe("true");
    expect(saveState()).toBe("All changes saved");
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();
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

  it("counts text typed for a choice as not saved, and takes it when the page is left", async () => {
    const tab = writable<"tools" | "generation">("tools");
    const currentTab = fromStore(tab);
    component = mount(SettingsPage, { target: document.body, props: { get tab() { return currentTab.current; } } });
    await flushUi();
    keyIn(finder("Context assembly"), "haiku");
    await flushUi();
    // Nothing is taken, and so nothing saved, while the person is still typing.
    expect(saveState()).toBe("Changes not saved yet");
    await new Promise((resolve) => setTimeout(resolve, 850));
    expect(settingsApi.saveSettings).not.toHaveBeenCalled();

    tab.set("generation");
    await waitForSaveCall();
    await flushUi();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].context?.assembly).toBe("haiku");
    expect(saveState()).toBe("All changes saved");
  });

  it("reads what the installation offers, and reads it again once a change is saved", async () => {
    const offer = (models: string[]) => ({ catalogues: [{
      catalogue: "context_assembly" as const,
      choices: models.map((value) => ({ value, description: `${value} on local`, group: "local" })),
    }] });
    vi.mocked(settingsApi.fetchSettingsChoices).mockResolvedValue(offer(["local/first"]));
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    expect(settingsApi.fetchSettingsChoices).toHaveBeenCalledTimes(1);
    const assembly = finder("Context assembly");
    const offered = () => {
      assembly.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true }));
      flushSync();
      const names = [...document.querySelectorAll('[role="option"] strong')].map((name) => name.textContent);
      assembly.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
      flushSync();
      return names;
    };
    expect(offered()).toEqual(["local/first"]);

    // What a save changes can change what is offered, so the offer is read again after it.
    vi.mocked(settingsApi.fetchSettingsChoices).mockResolvedValue(offer(["local/first", "local/second"]));
    pick("Context assembly", "first");
    await waitForSaveCall();
    await flushUi();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].context?.assembly).toBe("local/first");
    expect(settingsApi.fetchSettingsChoices).toHaveBeenCalledTimes(2);
    expect(offered()).toEqual(["local/first", "local/second"]);
    expect(descriptionOf(assembly)).toContain("local/first on local");
  });

  it("says when what the installation offers could not be read, still takes a typed name, and reads it when asked", async () => {
    vi.mocked(settingsApi.fetchSettingsChoices).mockRejectedValue(new Error("The gateway is restarting."));
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools" } });
    await flushUi();
    const notice = () => [...document.querySelectorAll(".notice.warning")].find((note) => note.textContent?.includes("Could not load available options"));
    expect(notice()?.textContent).toContain("option lists show nothing. You can still type a name. The gateway is restarting.");

    type(finder("Context assembly"), "local/typed");
    await waitForSaveCall();
    await flushUi();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].context?.assembly).toBe("local/typed");
    // Nothing is said against a name while the offer it would be checked against is unread.
    expect(document.body.textContent).not.toContain("not among what is offered");

    vi.mocked(settingsApi.fetchSettingsChoices).mockResolvedValue({ catalogues: [{ catalogue: "context_assembly", choices: [{ value: "local/first" }] }] });
    notice()!.querySelector("button")!.click();
    await flushUi();
    expect(notice()).toBeUndefined();
    expect(document.body.textContent).toContain("“local/typed” is not among what is offered here now.");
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
