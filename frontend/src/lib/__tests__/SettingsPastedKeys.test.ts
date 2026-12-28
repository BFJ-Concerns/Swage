// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { buttonContaining } from "./fixtures/buttons";
import { flushSync, mount, unmount } from "svelte";
import { fromStore, writable } from "svelte/store";
import { emptySettings } from "./fixtures/settings";
import SettingsPage from "../components/SettingsPage.svelte";
import type { SettingsResponse } from "../types";
import * as settingsApi from "../api/settings";
import {
  buttonLabelled,
  buttonNamed,
  changeKey,
  choose,
  closeInstallation,
  configuredProvider,
  descriptionOf,
  editingAcrossReadings,
  flushUi,
  offerSavedKey,
  openInstallation,
  openProvider,
  providerHead,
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

describe("SettingsPage: pasted provider keys", () => {
  let component: MountedComponent | undefined;

  beforeEach(openInstallation);

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    closeInstallation();
  });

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
});
