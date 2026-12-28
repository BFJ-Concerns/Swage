// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { fromStore, writable } from "svelte/store";
import { emptySettings } from "./fixtures/settings";
import SettingsPage from "../components/SettingsPage.svelte";
import type { SettingsResponse } from "../types";
import * as settingsApi from "../api/settings";
import {
  addBundle,
  buttonNamed,
  closeInstallation,
  finder,
  flushUi,
  keyIn,
  openInstallation,
  pick,
  renameBundle,
  saveState,
  waitForSaveCall,
  type MountedComponent,
} from "./fixtures/settings-page";

vi.mock("../api/settings", async () => (await import("./fixtures/settings-page-mocks")).settingsApi());
vi.mock("../api/agent-definitions", async () => (await import("./fixtures/settings-page-mocks")).agentDefinitionsApi());
vi.mock("../api/skills", async () => (await import("./fixtures/settings-page-mocks")).skillsApi());
vi.mock("../api/workflows", async () => (await import("./fixtures/settings-page-mocks")).workflowsApi());
vi.mock("../api/plugins", async () => (await import("./fixtures/settings-page-mocks")).pluginsApi());

describe("SettingsPage: tool bundles", () => {
  let component: MountedComponent | undefined;

  beforeEach(openInstallation);

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    closeInstallation();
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
    // A later save must not erase the explanation while it is being read.
    vi.mocked(settingsApi.saveSettings).mockClear();
    pick("Add to Tool deny rules", "browser_*");
    await waitForSaveCall();
    await flushUi();
    expect(document.body.textContent).toContain("topics/orchard/config.toml, agent Joiner");
    expect(document.body.textContent).toMatch(/now withholds its tools: topics\/meadow\/config.toml/);
    buttonNamed("Dismiss rule changes").click();
    await flushUi();
    expect(document.body.textContent).not.toContain("agent Joiner");
  });

  it.each(["replace", "discard"])("asks before accepting extra tools after a lost first reply (%s)", async choice => {
    const refresh = await openTools(emptySettings());
    const save = vi.mocked(settingsApi.saveSettings).mockRejectedValueOnce(new TypeError("Failed to fetch"));
    addBundle("reading");
    pick("Add to Tools in reading", "file_read");
    await waitForSaveCall();
    await flushUi();
    const live = emptySettings();
    live.tools.bundles = { reading: ["file_read", "shell"], writing: ["file_edit"] };
    save.mockClear();
    await refresh(live);
    const members = () => document.querySelector('[aria-label="Tools in reading"]')!.textContent;
    expect(document.body.textContent).toContain("Bundle “reading” was added elsewhere.");
    expect(members()).toContain("file_read");
    expect(members()).not.toContain("shell");
    expect(save).not.toHaveBeenCalled();
    if (choice === "discard") {
      buttonNamed("Discard my draft").click();
      await flushUi();
      expect(members()).toContain("shell");
      expect(save).not.toHaveBeenCalled();
    } else {
      buttonNamed("Replace saved bundle").click();
      await waitForSaveCall();
      expect(save.mock.calls[0][0].tools?.bundles).toEqual({ reading: ["file_read"], writing: ["file_edit"] });
    }
  });

  it("keeps one bundle when a reply is lost and another window changes Tools", async () => {
    const refresh = await openTools(emptySettings());
    const pending = Promise.withResolvers<SettingsResponse>();
    const save = vi.mocked(settingsApi.saveSettings).mockReturnValueOnce(pending.promise);
    addBundle("reading");
    pick("Add to Tools in reading", "file_read");
    pick("Add to Tool deny rules", "reading");
    await waitForSaveCall();
    renameBundle("reading", "looking");
    pending.reject(new TypeError("Failed to fetch"));
    await flushUi();
    const live = emptySettings();
    live.tools.bundles = { reading: ["file_read"], writing: ["file_edit"] };
    live.tools.deny = ["reading", "browser_*"];
    save.mockClear();
    await refresh(live);
    expect(document.querySelector('[aria-label="Tools in reading"]')).toBeNull();
    await waitForSaveCall();
    expect(save.mock.calls[0][0]).toMatchObject({
      renamed_bundles: { reading: "looking" },
      tools: { deny: ["looking", "browser_*"], bundles: { looking: ["file_read"], writing: ["file_edit"] } },
    });
    expect(save.mock.calls[0][0].tools?.bundles).not.toHaveProperty("reading");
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

  function removeBundle(name: string): void {
    document.querySelector<HTMLButtonElement>(`button[aria-label="Remove the bundle ${name}"]`)!.click();
    flushSync();
  }

  // A page whose readings the test gives, one after another.
  async function openTools(initial: SettingsResponse) {
    vi.mocked(settingsApi.fetchSettings).mockResolvedValue(initial);
    const revision = writable(0);
    const current = fromStore(revision);
    component = mount(SettingsPage, { target: document.body, props: { tab: "tools", get settingsRevision() { return current.current; } } });
    await flushUi();
    return async (live: SettingsResponse) => {
      vi.mocked(settingsApi.fetchSettings).mockResolvedValue(live);
      revision.update((count) => count + 1);
      await flushUi();
    };
  }

  it.each(["answered", "lost"])("keeps a new bundle's denial when the bundle is renamed and removed during its first save, then put back (reply %s)", async (reply) => {
    const refresh = await openTools(emptySettings());
    const pending = Promise.withResolvers<SettingsResponse>();
    const save = vi.mocked(settingsApi.saveSettings).mockReturnValueOnce(pending.promise);
    if (reply === "answered") save.mockRejectedValueOnce(new Error("Nothing was saved."));
    addBundle("reading");
    pick("Add to Tools in reading", "file_read");
    pick("Add to Tool deny rules", "reading");
    await waitForSaveCall();
    renameBundle("reading", "looking");
    removeBundle("looking");
    const live = emptySettings();
    live.tools.bundles = { reading: ["file_read"] };
    live.tools.deny = ["reading"];
    if (reply === "answered") pending.resolve(live);
    else pending.reject(new TypeError("Failed to fetch"));
    await flushUi();
    if (reply === "lost") await refresh(live);
    addBundle("reading");
    buttonNamed("Restore saved bundle reading").click();
    await flushUi();
    expect(document.querySelector('[aria-label="Tools in reading"]')?.textContent).toContain("file_read");
    save.mockClear();
    pick("Add to Tool deny rules", "browser_*");
    await waitForSaveCall();
    expect(save.mock.calls[0][0].tools).toMatchObject({ bundles: { reading: ["file_read"] }, deny: ["reading", "browser_*"] });
  });

  it("asks which of two bundles to keep when both windows start one of the same name beside a removal", async () => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"] };
    const refresh = await openTools(initial);
    vi.mocked(settingsApi.saveSettings).mockRejectedValue(new Error("Nothing was saved."));
    removeBundle("reading");
    addBundle("notes");
    pick("Add to Tools in notes", "url_fetch");
    const live = structuredClone(initial);
    live.tools.bundles.notes = ["shell"];
    await refresh(live);
    addBundle("reading");
    buttonNamed("Restore saved bundle reading").click();
    await flushUi();
    const notes = document.querySelector('[aria-label="Tools in notes"]')!;
    expect(notes.textContent).toContain("url_fetch");
    expect(notes.textContent).not.toContain("shell");
    expect(document.body.textContent).toContain("Bundle “notes” was added elsewhere.");
  });

  it("says which bundle took which name when two with the same tools are renamed in one save", async () => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"], looking: ["file_read"], notes: ["shell"] };
    initial.tools.deny = ["reading"];
    await openTools(initial);
    renameBundle("reading", "a");
    renameBundle("looking", "b");
    pick("Add to Tools in notes", "url_fetch");
    await waitForSaveCall();
    const [request] = vi.mocked(settingsApi.saveSettings).mock.calls[0];
    expect(request.renamed_bundles).toEqual({ reading: "a", looking: "b" });
    expect(request.tools?.deny).toEqual(["a"]);
    // A save of tools alone says that it renames none.
    vi.mocked(settingsApi.saveSettings).mockClear();
    await flushUi();
    pick("Add to Tools in notes", "file_edit");
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].renamed_bundles).toEqual({});
  });

  it("brings a bundle's denial back with it when the bundle removed elsewhere is restored", async () => {
    const initial = emptySettings();
    initial.tools.bundles = { reading: ["file_read"] };
    initial.tools.deny = ["reading"];
    const refresh = await openTools(initial);
    pick("Add to Tools in reading", "shell");
    await refresh(emptySettings());
    buttonNamed("Restore bundle").click();
    await waitForSaveCall();
    expect(vi.mocked(settingsApi.saveSettings).mock.calls[0][0].tools).toMatchObject({
      bundles: { reading: ["file_read", "shell"] }, deny: ["reading"],
    });
  });
});
