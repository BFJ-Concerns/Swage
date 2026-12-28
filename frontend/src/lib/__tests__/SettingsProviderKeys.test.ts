// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { compile } from "svelte/compiler";
import defaultModelSource from "../components/settings/ProviderDefaultModel.svelte?raw";
import modelManagementSource from "../components/settings/ProviderModelManagement.svelte?raw";
import { fromStore, writable } from "svelte/store";
import { emptySettings } from "./fixtures/settings";
import SettingsPage from "../components/SettingsPage.svelte";
import type { SettingsResponse } from "../types";
import * as settingsApi from "../api/settings";
import {
  buttonNamed,
  changeKey,
  choose,
  closeInstallation,
  configuredProvider,
  descriptionOf,
  flushUi,
  offerSavedKey,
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

describe("SettingsPage: provider keys", () => {
  let component: MountedComponent | undefined;

  beforeEach(openInstallation);

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    closeInstallation();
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
});
