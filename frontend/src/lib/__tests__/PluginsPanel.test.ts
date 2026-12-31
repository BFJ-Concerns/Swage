// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import { fromStore, writable } from "svelte/store";
import type { SettingsChoicesResponse } from "../settings-choices";
import PluginsPanel from "../components/PluginsPanel.svelte";
import type { GraphPlacement } from "../protocol/GraphPlacement";
import type { PluginControlPreview } from "../protocol/PluginControlPreview";
import type { PluginSummary } from "../protocol/PluginSummary";
import * as client from "../protocol/client";

type MountedComponent = ReturnType<typeof mount>;

function plugin(name: string, overrides: Partial<PluginSummary> = {}): PluginSummary {
  return {
    name,
    description: `The ${name} plugin.`,
    version: "1.0.0",
    revision: 1,
    provides: { tools: [{ name: `${name}_tool`, description: `Run ${name}.` }], slots: [], hooks: [] },
    placements: [],
    grants: ["tools"],
    secrets: [],
    variant_of: [],
    provenance: "installed",
    revisions: [{ revision: 1, version: "1.0.0", installed_from: "/src/plugin", provenance: "installed", installed_at: "2026-10-16T17:00:00Z", active: true }],
    enabled_for_install: false,
    enabled_topics: [],
    disabled_topics: [],
    service: { state: "serving" },
    profile: "isolate",
    sessions: [],
    ...overrides,
  };
}

function jsonResponse(body: unknown): Response {
  return new Response(JSON.stringify(body), { status: 200, headers: { "Content-Type": "application/json" } });
}

function installForm() {
  return document.querySelector<HTMLFormElement>('form[aria-label="Install a plugin"]')!;
}

async function waitForPreview() {
  await vi.waitFor(() => expect(installForm().querySelector<HTMLButtonElement>('button[type="submit"]')!.disabled).toBe(false));
}

function packageDirectory() {
  const control = Array.from(installForm().querySelectorAll("label"))
    .find((label) => label.textContent?.trim() === "Package directory")?.control;
  if (!(control instanceof HTMLInputElement)) throw new Error("Missing Package directory input");
  return control;
}

/** The preview of a package that touches no control of the page. */
const NOTHING_SHOWN: PluginControlPreview = {
  name: "package", version: "1", package_digest: "build", enable: { scope: "install" },
  enabled_for_install: true, enabled_topics: [], disabled_topics: [], provider_wrappers: [], grants: [],
  web_actions: [], reply_controls: [], removed_web_actions: [], removed_reply_controls: [],
};

describe("PluginsPanel", () => {
  let component: MountedComponent | undefined;

  beforeEach(() => {
    vi.spyOn(client, "previewPluginControls").mockResolvedValue(NOTHING_SHOWN);
  });

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
    vi.restoreAllMocks();
  });

  it("shows the controls before installing or enabling and discards a late package preview", async () => {
    const actions = [
      { name: "copy_message", label: "Copy message", installation_choice: "plugin writer" },
      { name: "download_transcript", label: "Download transcript", installation_choice: "Swage’s built-in control" },
    ];
    const installed = plugin("writer", { provides: { tools: [], web_actions: actions } });
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(jsonResponse({ plugins: [installed] }));
    let finish!: () => void;
    vi.mocked(client.previewPluginControls)
      .mockImplementationOnce(() => new Promise(resolve => {
        finish = () => resolve({ ...NOTHING_SHOWN, name: "earlier" });
      }))
      .mockResolvedValueOnce({ ...NOTHING_SHOWN, name: "writer", web_actions: actions });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    await vi.waitFor(() => expect(document.querySelector("article")?.textContent).toContain("Copy message"));
    const input = packageDirectory();
    input.value = "/earlier";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await vi.waitFor(() => expect(client.previewPluginControls).toHaveBeenCalledWith({ source_path: "/earlier", enable: { scope: "install" }, shown_topic_id: null }));
    expect(installForm().querySelector<HTMLButtonElement>('button[type="submit"]')!.disabled).toBe(true);
    input.value = "/writer";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForPreview();
    finish();
    await tick();
    for (const area of [document.querySelector("article"), installForm()]) {
      expect(area?.textContent).toContain("Copy message — installation setting: plugin writer");
      expect(area?.textContent).toContain("Download transcript — installation setting: Swage’s built-in control");
    }
    expect(fetchSpy).toHaveBeenCalledOnce();
  });

  it("shows both switch settings and previews the chosen install scope again when it changes", async () => {
    const actions = [
      { name: "copy_message", label: "Copy message", installation_choice: "Swage’s built-in control", topic_choice: "plugin writer" },
      { name: "download_transcript", label: "Download transcript", installation_choice: "plugin writer", topic_choice: "Swage’s built-in control" },
    ];
    const installed = plugin("writer", { provides: { tools: [], web_actions: actions } });
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async () => jsonResponse({ plugins: [installed] }));
    vi.mocked(client.previewPluginControls).mockResolvedValue({ ...NOTHING_SHOWN, name: "writer", web_actions: actions });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: "garden" } });
    await vi.waitFor(() => expect(document.querySelector("article")?.textContent).toContain("This topic: plugin writer"));
    expect(fetchSpy).toHaveBeenCalledWith("/api/plugins?topic_id=garden", { method: "GET" });
    const input = packageDirectory();
    input.value = "/writer";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForPreview();
    // The topic chosen on the page is answered for whatever the install enables.
    expect(client.previewPluginControls).toHaveBeenLastCalledWith({ source_path: "/writer", enable: { scope: "install" }, shown_topic_id: "garden" });
    expect(installForm().textContent).toContain("This topic: plugin writer");
    const scope = installForm().querySelector<HTMLSelectElement>("select")!;
    scope.value = "topic";
    scope.dispatchEvent(new Event("change", { bubbles: true }));
    await tick();
    expect(installForm().querySelector<HTMLButtonElement>('button[type="submit"]')!.disabled).toBe(true);
    await waitForPreview();
    expect(client.previewPluginControls).toHaveBeenLastCalledWith({ source_path: "/writer", enable: { scope: "topic", topic_id: "garden" }, shown_topic_id: "garden" });
    for (const area of [document.querySelector("article")!, installForm()]) {
      const items = Array.from(area.querySelectorAll("li"), item => item.textContent);
      expect(items.find(text => text?.includes("Copy message"))).toContain("This topic: plugin writer");
      expect(items.find(text => text?.includes("Download transcript"))).toContain("This topic: Swage’s built-in control");
    }
  });

  it("drops the previous topic’s choices when the new topic cannot be read", async () => {
    const topic = writable("garden");
    const showing = fromStore(topic);
    const writer = plugin("writer", { provides: { tools: [], web_actions: [
      { name: "copy_message", label: "Copy message", installation_choice: "Swage’s built-in control", topic_choice: "plugin writer" },
    ] } });
    vi.spyOn(globalThis, "fetch")
      .mockResolvedValueOnce(jsonResponse({ plugins: [writer] }))
      .mockRejectedValueOnce(new Error("Could not load this topic"));
    component = mount(PluginsPanel, { target: document.body, props: { get topicId() { return showing.current; } } });
    await vi.waitFor(() => expect(document.body.textContent).toContain("This topic: plugin writer"));
    topic.set("orchard");
    await vi.waitFor(() => expect(document.body.textContent).toContain("Could not load this topic"));
    expect(document.body.textContent).not.toContain("This topic: plugin writer");
  });

  it("keeps installation edits through a topic switch and a failed topic read", async () => {
    const topic = writable("garden");
    const showing = fromStore(topic);
    const notes = plugin("notes", { provides: { tools: [], settings_sections: [{
      name: "notes", label: "Notes", fields: { file: { label: "File", default: "notes.md" } },
    }] } });
    const next = Promise.withResolvers<Response>();
    vi.spyOn(globalThis, "fetch")
      .mockResolvedValueOnce(jsonResponse({ plugins: [notes] }))
      .mockResolvedValueOnce(jsonResponse({ revision: 1, values: { file: "notes.md" } }))
      .mockReturnValueOnce(next.promise)
      .mockRejectedValueOnce(new Error("Could not load this topic"));
    component = mount(PluginsPanel, { target: document.body, props: { get topicId() { return showing.current; } } });
    const file = () => document.querySelector<HTMLInputElement>('form[aria-label="Notes"] input');
    await vi.waitFor(() => expect(file()?.value).toBe("notes.md"));
    file()!.value = "still typing.md";
    file()!.dispatchEvent(new Event("input", { bubbles: true }));
    topic.set("orchard");
    await tick();
    expect(file()?.value).toBe("still typing.md");
    next.resolve(jsonResponse({ plugins: [{ ...notes, enabled_topics: ["orchard"] }] }));
    await vi.waitFor(() => expect(document.body.textContent).toContain("enabled by this topic"));
    expect(file()?.value).toBe("still typing.md");
    topic.set("forest");
    await vi.waitFor(() => expect(document.body.textContent).toContain("Could not load this topic"));
    expect(file()?.value).toBe("still typing.md");
  });

  it("lets the person retry a failed preview without choosing the directory again", async () => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(jsonResponse({ plugins: [] }));
    vi.mocked(client.previewPluginControls).mockRejectedValueOnce(new Error("Missing plugin.toml"));
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    const input = packageDirectory();
    input.value = "/writer";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await vi.waitFor(() => expect(installForm().textContent).toContain("Missing plugin.toml"));
    expect(installForm().querySelector<HTMLButtonElement>('button[type="submit"]')!.disabled).toBe(true);
    installForm().querySelector<HTMLButtonElement>('[role="status"] button')!.click();
    await waitForPreview();
    expect(input.value).toBe("/writer");
    expect(installForm().textContent).not.toContain("Missing plugin.toml");
  });

  it("shows loading and listing errors", async () => {
    let rejectRequest: ((reason: Error) => void) | undefined;
    vi.spyOn(globalThis, "fetch").mockImplementation(() => new Promise((_, reject) => { rejectRequest = reject; }));
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    await tick();

    expect(document.querySelector('[role="status"]')?.textContent).toBe("Loading plugins…");
    rejectRequest?.(new Error("gateway unavailable"));
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')).not.toBeNull());
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("gateway unavailable");
  });

  it("shows inactive history and applies enablement to the reinstalled package", async () => {
    const initial = plugin("echo");
    const inactive = plugin("echo", {
      service: { state: "inactive" },
      profile: null,
      provides: { tools: [] },
      grants: [],
      revisions: initial.revisions.map((revision) => ({ ...revision, active: false })),
    });
    const installed = plugin("echo", {
      version: "2.0.0",
      revision: 2,
      revisions: [...inactive.revisions, { ...initial.revisions[0], revision: 2, version: "2.0.0" }],
    });

    // The panel reads the list again after each change, so the list follows the gateway's answers.
    let current = inactive;
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (url, options) => {
      if (url === "/api/plugins" && options?.method === "POST") {
        current = installed;
      } else if (url === "/api/plugins/echo/enablement") {
        current = { ...installed, enabled_for_install: true, description: "Enabled by the gateway." };
      } else {
        return jsonResponse({ plugins: [current] });
      }
      return jsonResponse(current);
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    const detail = () => document.querySelector('[aria-label="echo details"]');
    const activeRevisions = () => Array.from(detail()!.querySelectorAll("li span"))
      .filter((label) => label.textContent?.trim() === "Active")
      .map((label) => label.closest("li")!.textContent?.trim());
    await vi.waitFor(() => expect(detail()?.textContent).toContain("No active revision"));
    expect(detail()?.textContent).toContain("last saved revision 1");
    expect(detail()?.textContent).toContain("from /src/plugin");
    expect(activeRevisions()).toEqual([]);
    expect(detail()?.textContent).not.toContain("Runs as");

    const input = packageDirectory();
    input.value = "/src/updated-plugin";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForPreview();
    installForm().querySelector<HTMLButtonElement>('button[type="submit"]')!.click();
    await vi.waitFor(() => expect(detail()?.textContent).toContain("v2.0.0 · revision 2"));
    expect(activeRevisions()).toEqual([expect.stringContaining("revision 2 · v2.0.0")]);
    detail()?.querySelector<HTMLInputElement>('input[type="checkbox"]')?.click();
    await vi.waitFor(() => expect(fetchSpy).toHaveBeenCalledWith(
      "/api/plugins/echo/enablement",
      expect.objectContaining({ method: "PUT" }),
    ));
    const enablementCall = fetchSpy.mock.calls.find(([url]) => url === "/api/plugins/echo/enablement")!;
    expect(JSON.parse(String(enablementCall[1]?.body))).toMatchObject({ enabled: true });
    await vi.waitFor(() => expect(detail()?.textContent).toContain("Enabled by the gateway."));
    expect(detail()?.querySelector<HTMLInputElement>('input[type="checkbox"]')?.checked).toBe(true);
  });

  it("lists plugins with what each provides and where it is enabled", async () => {
    const echo = plugin("echo", {
      secrets: [{ name: "api_key", description: "The upstream key." }],
      variant_of: ["tools.echo_tool"],
      enabled_for_install: true,
      service: { state: "terminated", reason: "heap_limit" },
    });
    const quiet = plugin("quiet", { grants: [], service: { state: "failed", reason: "SyntaxError: bad" }, profile: "process", sessions: ["s1", "s2"] });
    const shipped = plugin("succession-summariser", {
      provides: { tools: [], slots: ["succession"], hooks: [{ point: "turn_end", mode: "observe" }] },
      grants: ["model"],
      provenance: "shipped",
      enabled_for_install: true,
      revisions: [{ revision: 1, version: "1.0.0", installed_from: "/data/generated/shipped-plugins/succession-summariser", provenance: "shipped", installed_at: "2026-10-16T17:00:00Z", active: true }],
    });
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (url) =>
      jsonResponse(url === "/api/secrets" ? { secrets: [] } : { plugins: [echo, quiet, shipped] })
    );
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    await vi.waitFor(() => expect(document.body.textContent).toContain("echo"));

    expect(fetchSpy).toHaveBeenCalledWith("/api/plugins", { method: "GET" });
    const detail = document.querySelector('[aria-label="echo details"]');
    expect(detail?.textContent).toContain("echo_tool");
    expect(detail?.textContent).toContain("tools");
    expect(detail?.textContent).toContain("api_key");
    expect(detail?.textContent).toContain("tools.echo_tool");
    expect(detail?.textContent).toContain("Terminated: heap_limit");
    expect(detail?.textContent).toContain("Isolated script");
    expect(detail?.textContent).toContain("revision 1");
    const installToggle = detail?.querySelector<HTMLInputElement>('input[type="checkbox"]');
    expect(installToggle?.checked).toBe(true);
    expect(detail?.textContent).not.toContain("Enabled in this topic");

    const quietButton = Array.from(document.querySelectorAll("button")).find((button) => button.textContent?.includes("quiet"));
    expect(quietButton?.textContent).toContain("Failed to load: SyntaxError: bad");
    flushSync(() => quietButton?.click());
    expect(document.querySelector('[aria-label="quiet details"]')?.textContent).toContain("Grants");
    expect(document.querySelector('[aria-label="quiet details"]')?.textContent).toContain("2 active sessions");

    // A shipped part sits in the same list with the same controls; only its
    // provenance tells it apart.
    const shippedButton = Array.from(document.querySelectorAll("button")).find((button) => button.textContent?.includes("succession-summariser"))!;
    expect(shippedButton.textContent).toContain("Shipped with Swage");
    flushSync(() => shippedButton.click());
    const shippedDetail = document.querySelector('[aria-label="succession-summariser details"]')!;
    expect(shippedDetail.textContent).toContain("Shipped with Swage");
    expect(shippedDetail.textContent).toContain("shipped with Swage");
    expect(shippedDetail.querySelector<HTMLInputElement>('input[type="checkbox"]')?.checked).toBe(true);
    // The turn steps and hooks a plugin provides are listed beside its tools.
    const shippedText = shippedDetail.textContent!.replace(/\s+/g, " ");
    expect(shippedText).toContain("Turn steps succession");
    expect(shippedText).toContain("Hooks turn_end — observe");
  });

  it("grants and revokes a held secret against the revision on screen", async () => {
    const secret = { name: "catalogue", description: "Catalogue credential." };
    let current = plugin("echo", { secrets: [secret] });
    const held = { id: "held", name: "Held key", status: "active", scope_kind: "plugin", scope_id: "echo" };
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (url, init) => {
      if (url === "/api/plugins") return jsonResponse({ plugins: [current] });
      if (url === "/api/secrets") {
        return jsonResponse({ secrets: [
          held,
          { ...held, id: "global", name: "Global key", scope_kind: "global" },
          { ...held, id: "other", name: "Other key", scope_id: "other" },
          { ...held, id: "revoked", name: "Revoked key", status: "revoked" },
        ] });
      }
      if (url === "/api/plugins/echo/secret-bindings") {
        const binding = JSON.parse(String(init?.body));
        current = { ...current, secrets: [{ ...secret, secret_id: binding.secret_id ?? null }] };
        return jsonResponse(current);
      }
      throw new Error(`Unexpected request to ${url}`);
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    const select = () => document.querySelector<HTMLSelectElement>('[aria-label="Held secret for catalogue"]')!;
    await vi.waitFor(() => expect(select()).toBeTruthy());
    expect(Array.from(select().options, (option) => option.textContent)).toEqual([
      "Choose a secret", "Held key", "Global key",
    ]);
    const grantStatus = () => select().closest("li")?.querySelector('[role="status"]')?.textContent;
    expect(grantStatus()).toBe("Not granted");

    flushSync(() => {
      select().value = "held";
      select().dispatchEvent(new Event("change"));
    });
    document.querySelector<HTMLButtonElement>('[aria-label="Grant catalogue"]')!.click();
    await vi.waitFor(() => expect(grantStatus()).toBe("Granted Held key"));
    expect(fetchSpy).toHaveBeenCalledWith("/api/plugins/echo/secret-bindings", expect.objectContaining({
      method: "PUT", body: JSON.stringify({ action: "grant", name: "catalogue", revision: 1, secret_id: "held" }),
    }));

    document.querySelector<HTMLButtonElement>('[aria-label="Revoke catalogue"]')!.click();
    await vi.waitFor(() => expect(grantStatus()).toBe("Not granted"));
    expect(fetchSpy).toHaveBeenCalledWith("/api/plugins/echo/secret-bindings", expect.objectContaining({
      method: "PUT", body: JSON.stringify({ action: "revoke", name: "catalogue", revision: 1 }),
    }));
  });

  it("reloads the current declaration after a stale grant", async () => {
    const old = plugin("echo", { secrets: [{ name: "catalogue", description: "Old declaration." }] });
    const current = plugin("echo", {
      revision: 2, secrets: [{ name: "replacement", description: "Current declaration." }],
    });
    let stale = false;
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (url) => {
      if (url === "/api/plugins") return jsonResponse({ plugins: [stale ? current : old] });
      if (url === "/api/secrets") {
        return jsonResponse({ secrets: [{ id: "held", name: "Held key", status: "active", scope_kind: "global" }] });
      }
      stale = true;
      return new Response(JSON.stringify({ code: "conflict", message: "The plugin revision has changed." }), {
        status: 409, headers: { "Content-Type": "application/json" },
      });
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    const select = () => document.querySelector<HTMLSelectElement>('[aria-label="Held secret for catalogue"]')!;
    await vi.waitFor(() => expect(select()).toBeTruthy());
    flushSync(() => {
      select().value = "held";
      select().dispatchEvent(new Event("change"));
    });
    document.querySelector<HTMLButtonElement>('[aria-label="Grant catalogue"]')!.click();

    await vi.waitFor(() => expect(document.body.textContent).toContain("Current declaration."));
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("The plugin revision has changed.");
    expect(document.querySelector('[aria-label="Held secret for replacement"]')).toBeTruthy();
    expect(fetchSpy.mock.calls.filter(([url]) => url === "/api/plugins/echo/secret-bindings")).toHaveLength(1);
  });

  it("enables a plugin for the selected topic through the enablement route", async () => {
    const echo = plugin("echo");
    const enabled = plugin("echo", { enabled_topics: ["topic-1"] });
    let current = echo;
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (_input, init) => {
      if (init?.method === "PUT") {
        current = enabled;
        return jsonResponse(enabled);
      }
      return jsonResponse({ plugins: [current] });
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: "topic-1" } });
    await vi.waitFor(() => expect(document.querySelector('[aria-label="echo details"]')).not.toBeNull());

    const toggles = document.querySelectorAll<HTMLInputElement>('[aria-label="echo details"] input[type="checkbox"]');
    expect(toggles).toHaveLength(2);
    expect(toggles[1].checked).toBe(false);
    expect(document.body.textContent).toContain("Turn functions off in this topic");
    expect(toggles[1].labels?.[0]?.textContent?.trim()).toBe("Enabled in this topic (not enabled)");
    toggles[1].checked = true;
    toggles[1].dispatchEvent(new Event("change", { bubbles: true }));
    await vi.waitFor(() => expect(toggles[1].labels?.[0]?.textContent?.trim()).toBe("Enabled in this topic (enabled by this topic)"));

    expect(document.body.textContent).toContain("Turn functions on in this topic");
    const put = fetchSpy.mock.calls.find(([, init]) => init?.method === "PUT");
    expect(put?.[0]).toBe("/api/plugins/echo/enablement");
    expect(JSON.parse(String(put?.[1]?.body))).toEqual({ topic_id: "topic-1", enabled: true });
  });

  it("shows a shipped plugin switched off even when its revision is ready for calls", async () => {
    let current = plugin("echo", {
      provenance: "shipped", enabled_for_install: true, enabled_topics: ["topic-1"],
    });
    vi.spyOn(globalThis, "fetch").mockImplementation(async (_input, init) => {
      if (init?.method === "PUT") {
        current = { ...current, enabled_for_install: false };
        return jsonResponse(current);
      }
      return jsonResponse({ plugins: [current] });
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    const detail = () => document.querySelector('[aria-label="echo details"]');
    await vi.waitFor(() => expect(detail()?.textContent).toContain("Turn functions on for the install"));
    detail()!.querySelector<HTMLInputElement>('input[type="checkbox"]')!.click();
    const status = "Turn functions off for the install, on in 1 topic";
    await vi.waitFor(() => expect(detail()?.textContent).toContain(status));
    expect(document.querySelector(".catalogue-list")?.textContent).toContain(status);
    expect(detail()?.textContent).toContain("Ready for calls");
    expect(detail()?.textContent).not.toContain("Enabled for the install");
  });

  it("tells the person where to choose a topic when none is selected", async () => {
    vi.spyOn(globalThis, "fetch").mockImplementation(async () => jsonResponse({ plugins: [plugin("echo")] }));
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });

    const enablement = () => document.querySelector('[aria-label="echo details"] [aria-label="Where the plugin is enabled"]');
    await vi.waitFor(() => expect(enablement()?.querySelector("p")?.textContent).toBe(
      "To override this per topic, select a topic under “Showing” above.",
    ));
    const labels = Array.from(enablement()!.querySelectorAll("label"), (label) => label.textContent?.trim());
    expect(labels).toEqual(["Enable for this installation"]);
  });

  it("puts the box back when the gateway refuses the change", async () => {
    const echo = plugin("echo");
    vi.spyOn(globalThis, "fetch").mockImplementation(async (_input, init) => {
      if (init?.method === "PUT") {
        return new Response(JSON.stringify({ error: "enablement is read-only here" }), { status: 409, headers: { "Content-Type": "application/json" } });
      }
      return jsonResponse({ plugins: Array.of(echo) });
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    await vi.waitFor(() => expect(document.querySelector('[aria-label="echo details"]')).not.toBeNull());

    const toggle = document.querySelector<HTMLInputElement>('[aria-label="echo details"] input[type="checkbox"]')!;
    expect(toggle.checked).toBe(false);
    toggle.checked = true;
    toggle.dispatchEvent(new Event("change", { bubbles: true }));
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')).not.toBeNull());
    expect(toggle.checked).toBe(false);
  });

  it("installs a package from a path and selects the new plugin", async () => {
    const installed = plugin("fresh", { revision: 2 });
    let listed: PluginSummary[] = [];
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (_input, init) => {
      if (init?.method === "POST") {
        listed = [installed];
        return jsonResponse(installed);
      }
      return jsonResponse({ plugins: listed });
    });
    const readChoices = vi.fn();
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null, readChoices } });
    await vi.waitFor(() => expect(Array.from(document.querySelectorAll("p"), (p) => p.textContent)).toContain("No plugins installed."));

    const input = packageDirectory();
    input.value = "/home/ben/plugins/fresh";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForPreview();
    const submit = installForm().querySelector<HTMLButtonElement>('button[type="submit"]')!;
    expect(submit.disabled).toBe(false);
    flushSync(() => submit.click());
    await vi.waitFor(() => expect(document.querySelector('[aria-label="fresh details"]')).not.toBeNull());

    const post = fetchSpy.mock.calls.find(([, init]) => init?.method === "POST");
    expect(post?.[0]).toBe("/api/plugins");
    expect(readChoices).toHaveBeenCalledOnce();
    expect(JSON.parse(String(post?.[1]?.body))).toEqual({ source_path: "/home/ben/plugins/fresh", enable: { scope: "install" }, shown_topic_id: null, shown: NOTHING_SHOWN });
    expect(document.querySelector('[aria-label="fresh details"]')?.textContent).toContain("revision 2");
  });

  it("withdraws the previous offer when installing an invalid package fails", async () => {
    const copy = { name: "copy_message", label: "Copy message" };
    vi.mocked(client.previewPluginControls)
      .mockResolvedValueOnce({ ...NOTHING_SHOWN, web_actions: [copy] })
      .mockRejectedValueOnce(new Error("Incomplete package"));
    vi.spyOn(globalThis, "fetch").mockImplementation(async (_, init) => init?.method === "POST"
      ? new Response(JSON.stringify({ code: "validation_error", message: "Invalid manifest" }), {
        status: 422, headers: { "Content-Type": "application/json" },
      })
      : jsonResponse({ plugins: [] }));
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    const input = packageDirectory();
    input.value = "/writer";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForPreview();
    expect(installForm().textContent).toContain("Copy message");
    const submit = installForm().querySelector<HTMLButtonElement>('button[type="submit"]')!;
    flushSync(() => submit.click());
    await vi.waitFor(() => expect(installForm().textContent).toContain("Incomplete package"));
    expect(installForm().textContent).not.toContain("Copy message");
    expect(submit.disabled).toBe(true);
  });

  it("shows the scope of a wrapper and who takes over dropped controls", async () => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(jsonResponse({ plugins: [] }));
    const preview = {
      ...NOTHING_SHOWN, provider_wrappers: ["guarded"], enable: { scope: "unchanged" as const },
      removed_web_actions: [{ name: "copy_message", label: "Copy message", installation_choice: "Swage’s built-in control" }],
      removed_reply_controls: [{ name: "clip", label: "Clip", shared: true, installation_choice: "plugin alpha" }],
    };
    vi.mocked(client.previewPluginControls).mockResolvedValue(preview);
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    const input = packageDirectory();
    input.value = "/writer";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForPreview();
    const form = installForm();
    expect(form.textContent).toMatch(/guarded.*unchanged/i);
    expect(form.textContent).toMatch(/Copy message.*built-in control/);
    expect(form.textContent).toMatch(/Clip.*shared.*plugin alpha/);
    expect(form.querySelector("select")).toBeNull();
  });

  it("shows what a changed package now offers before it is installed", async () => {
    const copy = { name: "copy_message", label: "Copy message", installation_choice: "plugin fresh" };
    const download = { name: "download_transcript", label: "Download transcript", installation_choice: "plugin fresh" };
    // The directory gains a control after the person has looked at it.
    let offers = [copy];
    vi.mocked(client.previewPluginControls).mockImplementation(async () => ({ ...NOTHING_SHOWN, name: "fresh", web_actions: offers }));
    const installed = plugin("fresh", { provides: { tools: [], web_actions: [copy, download] } });
    let listed: PluginSummary[] = [];
    const sent: string[][] = [];
    vi.spyOn(globalThis, "fetch").mockImplementation(async (_input, init) => {
      if (init?.method !== "POST") return jsonResponse({ plugins: listed });
      const preview: PluginControlPreview = JSON.parse(String(init.body)).shown;
      const shown = preview.web_actions.map((action) => action.name);
      sent.push(shown);
      if (shown.join() !== offers.map((action) => action.name).join()) {
        return new Response(JSON.stringify({ code: "conflict", message: "The package changed after its controls were shown." }), {
          status: 409, headers: { "Content-Type": "application/json" },
        });
      }
      listed = [installed];
      return jsonResponse(installed);
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    await vi.waitFor(() => expect(Array.from(document.querySelectorAll("p"), (p) => p.textContent)).toContain("No plugins installed."));
    const input = packageDirectory();
    input.value = "/plugins/fresh";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForPreview();
    expect(installForm().textContent).toContain("Copy message");
    expect(installForm().textContent).not.toContain("Download transcript");

    offers = [copy, download];
    const submit = () => installForm().querySelector<HTMLButtonElement>('button[type="submit"]')!;
    flushSync(() => submit().click());

    // Nothing was installed, and the form now lists the control it had not shown.
    await vi.waitFor(() => expect(installForm().textContent).toContain("Download transcript"));
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("The package changed");
    expect(document.querySelector('[aria-label="fresh details"]')).toBeNull();
    expect(packageDirectory().value).toBe("/plugins/fresh");

    // A second press agrees to what is listed now.
    await waitForPreview();
    flushSync(() => submit().click());
    await vi.waitFor(() => expect(document.querySelector('[aria-label="fresh details"]')).not.toBeNull());
    expect(sent).toEqual([["copy_message"], ["copy_message", "download_transcript"]]);
  });

  it("says who serves a button under a reply, before an install and after, where plugins compete for it", async () => {
    const draw = "a draw for each conversation between plugin alpha, plugin beta";
    const clip = (topic_choice: string) => ({ name: "clip", label: "Clip", shared: true, installation_choice: draw, topic_choice });
    const alpha = plugin("alpha", { provides: { tools: [], reply_controls: [clip("plugin beta")] } });
    vi.spyOn(globalThis, "fetch").mockImplementation(async () => jsonResponse({ plugins: [alpha] }));
    vi.mocked(client.previewPluginControls).mockResolvedValue({
      ...NOTHING_SHOWN, name: "beta", reply_controls: [clip("plugin beta")],
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: "garden" } });
    const account = (area: Element) => Array.from(area.querySelectorAll(".controls li"), item => item.textContent?.replace(/\s+/g, " ").trim());
    await vi.waitFor(() => expect(account(document.querySelector("article")!)).toEqual([
      `Clip (shared) — installation setting: ${draw} This topic: plugin beta`,
    ]));
    const input = packageDirectory();
    input.value = "/plugins/beta";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForPreview();
    expect(account(installForm())).toEqual([`Clip (shared) — installation setting: ${draw} This topic: plugin beta`]);
    expect(installForm().textContent).toContain("beta puts these buttons under a reply");
  });

  it("installs into the selected topic, or without enabling, when the person chooses", async () => {
    const installed = plugin("fresh", { enabled_topics: ["topic-1"] });
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (_input, init) => {
      if (init?.method === "POST") return jsonResponse(installed);
      return jsonResponse({ plugins: [] });
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: "topic-1" } });
    await vi.waitFor(() => expect(document.body.textContent).toContain("No plugins installed"));

    const input = packageDirectory();
    const scope = installForm().querySelector<HTMLSelectElement>("select")!;
    expect(scope.value).toBe("install");
    expect(Array.from(scope.options, (option) => option.textContent)).toEqual([
      "This installation", "This topic", "Do not change",
    ]);
    const submit = installForm().querySelector<HTMLButtonElement>('button[type="submit"]')!;
    const installWith = async (choice: string) => {
      input.value = "/plugins/fresh";
      input.dispatchEvent(new Event("input", { bubbles: true }));
      scope.value = choice;
      scope.dispatchEvent(new Event("change", { bubbles: true }));
      await waitForPreview();
      const before = fetchSpy.mock.calls.length;
      flushSync(() => submit.click());
      await vi.waitFor(() => expect(fetchSpy.mock.calls.length).toBeGreaterThan(before));
      const post = fetchSpy.mock.calls.slice(before).find(([, init]) => init?.method === "POST");
      await vi.waitFor(() => expect(input.value).toBe(""));
      return JSON.parse(String(post?.[1]?.body));
    };

    expect(await installWith("topic")).toEqual({ source_path: "/plugins/fresh", enable: { scope: "topic", topic_id: "topic-1" }, shown_topic_id: "topic-1", shown: NOTHING_SHOWN });
    expect(await installWith("unchanged")).toEqual({ source_path: "/plugins/fresh", enable: { scope: "unchanged" }, shown_topic_id: "topic-1", shown: NOTHING_SHOWN });
  });

  it("shows where a plugin places itself in the turn and what became of each placement", async () => {
    const placing = plugin("placing", {
      enabled_for_install: true,
      placements: [
        { placement: { kind: "step", id: "greeting", slot: "context_program", position: "after" }, outcome: { status: "placed" } },
        { placement: { kind: "hook", point: "turn_end", mode: "observe" }, outcome: { status: "refused", reason: "the hook clashes" } },
      ],
    });
    const idle = plugin("idle", {
      placements: [{ placement: { kind: "step", id: "idle_step", slot: "context_program", position: "before" }, outcome: null }],
    });
    vi.spyOn(globalThis, "fetch").mockImplementation(async () => jsonResponse({ plugins: [placing, idle] }));
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    await vi.waitFor(() => expect(document.querySelector('[aria-label="placing details"]')).not.toBeNull());

    const placements = document.querySelector('[aria-label="Placements in the turn"]')!.textContent!.replace(/\s+/g, " ");
    expect(placements).toContain("step greeting after context_program Placed");
    expect(placements).toContain("hook at turn_end — observe Refused: the hook clashes");

    const idleButton = Array.from(document.querySelectorAll("button")).find((button) => button.textContent?.includes("idle"))!;
    flushSync(() => idleButton.click());
    expect(document.querySelector('[aria-label="idle details"]')?.textContent).toContain("Inactive: the plugin is enabled nowhere");
  });

  it("lists the provider call wrappers a plugin provides, and only for a plugin that provides one", async () => {
    const sealing = plugin("sealing", { grants: [], provides: { tools: [], provider_wrappers: ["sealed"] } });
    const plain = plugin("plain");
    vi.spyOn(globalThis, "fetch").mockImplementation(async () => jsonResponse({ plugins: [sealing, plain] }));
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    await vi.waitFor(() => expect(document.querySelector('[aria-label="sealing details"]')).not.toBeNull());
    expect(document.querySelector('[aria-label="Provider call wrappers"]')?.textContent).toContain("sealed");
    expect(document.querySelector('[aria-label="sealing details"]')?.textContent).toContain("Provider call wrappers on the Providers page");
    expect(document.querySelector('[aria-label="sealing details"] [aria-label="Where the plugin is enabled"]')).toBeNull();

    const plainButton = Array.from(document.querySelectorAll("button")).find((button) => button.textContent?.includes("plain"))!;
    flushSync(() => plainButton.click());
    expect(document.querySelector('[aria-label="Provider call wrappers"]')).toBeNull();
  });

  it("says a placement is inactive because its plugin does not load", async () => {
    const broken = plugin("broken", {
      enabled_for_install: true,
      service: { state: "failed", reason: "the script threw" },
      placements: [{ placement: { kind: "step", id: "broken_step", slot: "context_program", position: "before" }, outcome: null }],
    });
    vi.spyOn(globalThis, "fetch").mockImplementation(async () => jsonResponse({ plugins: [broken] }));
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    await vi.waitFor(() => expect(document.querySelector('[aria-label="broken details"]')).not.toBeNull());
    expect(document.querySelector('[aria-label="Placements in the turn"]')?.textContent).toContain("Inactive: the plugin does not load");
  });

  it("shows another plugin's placement change after an enablement alters the turn", async () => {
    const step: GraphPlacement = { kind: "step", id: "greeting", slot: "context_program", position: "after" };
    const holder = (status: "placed" | "refused") =>
      plugin("holder", {
        enabled_for_install: true,
        placements: [{ placement: step, outcome: status === "placed" ? { status } : { status, reason: "the step clashes" } }],
      });
    const rival = plugin("rival", { placements: [{ placement: step, outcome: null }] });
    const enabledRival = plugin("rival", { enabled_for_install: true, placements: [{ placement: step, outcome: { status: "placed" } }] });
    // The list read after the change is newer than the change's own answer.
    const listedRival = { ...enabledRival, revision: 2 };
    let enabled = false;
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      if (String(input) === "/api/plugins/rival/enablement" && init?.method === "PUT") {
        enabled = true;
        return jsonResponse(enabledRival);
      }
      return jsonResponse({ plugins: enabled ? [holder("refused"), listedRival] : [holder("placed"), rival] });
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    await vi.waitFor(() => expect(document.querySelector('[aria-label="holder details"]')).not.toBeNull());
    const select = (name: string) =>
      flushSync(() => Array.from(document.querySelectorAll("button")).find((button) => button.textContent?.includes(name))!.click());

    select("rival");
    document.querySelector<HTMLInputElement>('[aria-label="rival details"] input[type="checkbox"]')!.click();
    await vi.waitFor(() => expect(enabled).toBe(true));
    await vi.waitFor(() => expect(document.querySelector('[aria-label="rival details"]')?.textContent).toContain("revision 2"));
    expect(document.querySelector('[aria-label="rival details"]')?.textContent).toContain("Placed");
    select("holder");
    expect(document.querySelector('[aria-label="holder details"]')?.textContent).toContain("Refused: the step clashes");
  });

  it("shows another plugin's placement change after an install alters the turn", async () => {
    const step: GraphPlacement = { kind: "step", id: "greeting", slot: "context_program", position: "after" };
    const holder = (outcome: PluginSummary["placements"][number]["outcome"]) =>
      plugin("holder", { enabled_for_install: true, placements: [{ placement: step, outcome }] });
    const rival = plugin("rival", { enabled_for_install: true, placements: [{ placement: step, outcome: { status: "placed" } }] });
    let listed = [holder({ status: "placed" })];
    vi.spyOn(globalThis, "fetch").mockImplementation(async (_input, init) => {
      if (init?.method === "POST") {
        // The list read after the install is newer than the install's own answer.
        listed = [holder({ status: "refused", reason: "the step clashes" }), { ...rival, revision: 2 }];
        return jsonResponse(rival);
      }
      return jsonResponse({ plugins: listed });
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    await vi.waitFor(() => expect(document.querySelector('[aria-label="holder details"]')?.textContent).toContain("Placed"));

    const input = packageDirectory();
    input.value = "/plugins/rival";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForPreview();
    flushSync(() => installForm().querySelector<HTMLButtonElement>('button[type="submit"]')!.click());
    await vi.waitFor(() => expect(document.querySelector('[aria-label="rival details"]')?.textContent).toContain("revision 2"));
    flushSync(() => Array.from(document.querySelectorAll("button")).find((button) => button.textContent?.includes("holder"))!.click());
    expect(document.querySelector('[aria-label="holder details"]')?.textContent).toContain("Refused: the step clashes");
  });

  it("shows both the error and the installed revision when enabling a fresh install fails", async () => {
    const installed = plugin("fresh", { revision: 2 });
    let listed: PluginSummary[] = [];
    vi.spyOn(globalThis, "fetch").mockImplementation(async (_input, init) => {
      if (init?.method === "POST") {
        listed = [installed];
        return new Response(JSON.stringify({ error: "plugin 'fresh' revision 2 is installed, but enabling it failed" }), {
          status: 500,
          headers: { "Content-Type": "application/json" },
        });
      }
      return jsonResponse({ plugins: listed });
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    await vi.waitFor(() => expect(document.body.textContent).toContain("No plugins installed"));

    const input = packageDirectory();
    input.value = "/plugins/fresh";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForPreview();
    flushSync(() => installForm().querySelector<HTMLButtonElement>('button[type="submit"]')!.click());
    await vi.waitFor(() => expect(document.querySelector('[aria-label="fresh details"]')?.textContent).toContain("revision 2"));
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("enabling it failed");
  });

  it("says the list is out of date when it cannot be read again after a change", async () => {
    const echo = plugin("echo");
    const enabled = plugin("echo", { enabled_for_install: true, revision: 2 });
    let changed = false;
    vi.spyOn(globalThis, "fetch").mockImplementation(async (_input, init) => {
      if (init?.method === "PUT") {
        changed = true;
        return jsonResponse(enabled);
      }
      if (changed) throw new Error("gateway unavailable");
      return jsonResponse({ plugins: [echo] });
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    await vi.waitFor(() => expect(document.querySelector('[aria-label="echo details"]')).not.toBeNull());

    const toggle = document.querySelector<HTMLInputElement>('[aria-label="echo details"] input[type="checkbox"]')!;
    toggle.checked = true;
    toggle.dispatchEvent(new Event("change", { bubbles: true }));
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')?.textContent).toContain("stale status"));
    // Only the change's own answer carries revision 2.
    expect(document.querySelector('[aria-label="echo details"]')?.textContent).toContain("revision 2");
  });

  it("keeps the list read after an install over a first load that answers late", async () => {
    const installed = plugin("fresh");
    let answerFirstLoad: ((response: Response) => void) | undefined;
    let calls = 0;
    vi.spyOn(globalThis, "fetch").mockImplementation((_input, init) => {
      if (init?.method === "POST") return Promise.resolve(jsonResponse(installed));
      calls += 1;
      if (calls === 1) return new Promise((resolve) => { answerFirstLoad = resolve; });
      return Promise.resolve(jsonResponse({ plugins: [{ ...installed, revision: 2 }] }));
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    await tick();

    const input = packageDirectory();
    input.value = "/plugins/fresh";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await waitForPreview();
    flushSync(() => installForm().querySelector<HTMLButtonElement>('button[type="submit"]')!.click());
    await vi.waitFor(() => expect(document.querySelector('[aria-label="fresh details"]')).not.toBeNull());
    await vi.waitFor(() => expect(document.querySelector('[aria-label="fresh details"]')?.textContent).toContain("revision 2"));
    answerFirstLoad?.(jsonResponse({ plugins: [] }));
    await tick();
    await tick();
    expect(document.querySelector('[aria-label="fresh details"]')?.textContent).toContain("revision 2");
  });

  it("edits a declared settings section and saves it whole against the revision shown", async () => {
    const notes = plugin("reply-notes", {
      revision: 2,
      provides: {
        tools: [],
        reply_controls: [{ name: "save_note", label: "Save to notes", shared: false, text_label: "Note (optional)" }],
        settings_sections: [{
          name: "notes",
          label: "Reply notes",
          fields: {
            destination: { label: "Notes file", default: "reply-notes.md" },
            heading: { label: "Add a heading", default: false },
            limit: { label: "Most entries", default: 10 },
          },
        }],
      },
    });
    const requests: { url: string; init?: RequestInit }[] = [];
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const url = String(input);
      requests.push({ url, init });
      if (url === "/api/plugins") return jsonResponse({ plugins: [notes] });
      if (url === "/api/plugins/reply-notes/settings/notes" && init?.method === "GET") {
        return jsonResponse({ revision: 2, values: { destination: "kept.md", heading: false, limit: 10 } });
      }
      if (url === "/api/plugins/reply-notes/settings/notes" && init?.method === "PUT") {
        const body = JSON.parse(String(init.body));
        if (body.values.limit === 0) {
          return new Response(JSON.stringify({ code: "conflict", message: "plugin 'reply-notes' is now at revision 3" }), {
            status: 409,
            headers: { "Content-Type": "application/json" },
          });
        }
        return jsonResponse(body);
      }
      throw new Error(`unexpected request ${url}`);
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    const form = await vi.waitFor(() => {
      const found = document.querySelector<HTMLFormElement>('form[aria-label="Reply notes"]');
      expect(found?.querySelector("input")).toBeInstanceOf(HTMLInputElement);
      return found!;
    });
    expect(document.querySelector('[aria-label="reply-notes details"]')?.textContent).toContain("Save to notes");

    const [destination, heading, limit] = Array.from(form.querySelectorAll("input"));
    expect(destination.type).toBe("text");
    expect(destination.value).toBe("kept.md");
    expect(heading.type).toBe("checkbox");
    expect(limit.type).toBe("number");

    destination.value = "journal.md";
    destination.dispatchEvent(new Event("input", { bubbles: true }));
    heading.click();
    limit.value = "2.5";
    limit.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    expect(form.textContent).toContain("Most entries must be a whole number");
    expect(form.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled).toBe(true);

    limit.value = "25";
    limit.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    form.querySelector<HTMLButtonElement>('button[type="submit"]')?.click();
    await vi.waitFor(() => expect(form.querySelector('[role="status"]')?.textContent).toContain("Saved for revision 2"));
    const saved = requests.find((request) => request.init?.method === "PUT");
    expect(JSON.parse(String(saved?.init?.body))).toEqual({
      revision: 2,
      baseline: { revision: 2, values: { destination: "kept.md", heading: false, limit: 10 } },
      values: { destination: "journal.md", heading: true, limit: 25 },
    });

    heading.click();
    heading.click();
    destination.value = "temporary";
    destination.dispatchEvent(new Event("input", { bubbles: true }));
    destination.value = "journal.md";
    destination.dispatchEvent(new Event("input", { bubbles: true }));
    limit.value = "0";
    limit.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    form.querySelector<HTMLButtonElement>('button[type="submit"]')?.click();
    await vi.waitFor(() => expect(form.querySelector('[role="alert"]')?.textContent).toContain("now at revision 3"));
    expect(destination.value).toBe("journal.md");
    expect(JSON.parse(String(requests.at(-1)?.init?.body)).values).toEqual({ limit: 0 });
  });

  it("keeps a return to the old plugin value made after submitting a change", async () => {
    const notes = plugin("notes", { provides: { tools: [], settings_sections: [{
      name: "notes", label: "Notes", fields: { file: { label: "File", default: "a" } },
    }] } });
    let finish!: () => void;
    const writes: unknown[] = [];
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      if (input === "/api/plugins") return jsonResponse({ plugins: [notes] });
      if (init?.method !== "PUT") return jsonResponse({ revision: 1, values: { file: "a" } });
      const { values } = JSON.parse(String(init.body));
      writes.push(values);
      if (writes.length === 1) await new Promise<void>(resolve => { finish = resolve; });
      return jsonResponse({ revision: 1, values });
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    const form = () => document.querySelector<HTMLFormElement>('form[aria-label="Notes"]')!;
    await vi.waitFor(() => expect(form()?.querySelector("input")?.value).toBe("a"));
    const field = form().querySelector("input")!;
    const change = (value: string) => {
      field.value = value;
      field.dispatchEvent(new Event("input", { bubbles: true }));
      flushSync();
    };
    const save = form().querySelector<HTMLButtonElement>('button[type="submit"]')!;
    change("b");
    save.click();
    await vi.waitFor(() => expect(writes).toEqual([{ file: "b" }]));
    change("a");
    finish();
    await vi.waitFor(() => expect(save.disabled).toBe(false));
    expect(field.value).toBe("a");
    save.click();
    await vi.waitFor(() => expect(writes).toEqual([{ file: "b" }, { file: "a" }]));
  });

  it("keeps settings edits in progress when the plugin's enablement changes", async () => {
    const notes = plugin("reply-notes", {
      provides: {
        tools: [],
        settings_sections: [{ name: "notes", label: "Reply notes", fields: { destination: { label: "Notes file", default: "reply-notes.md" } } }],
      },
    });
    let settingsReads = 0;
    let enablementAnswered = false;
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const url = String(input);
      if (url === "/api/plugins") return jsonResponse({ plugins: [notes] });
      if (url === "/api/plugins/reply-notes/settings/notes") {
        settingsReads += 1;
        return jsonResponse({ revision: 1, values: { destination: "reply-notes.md" } });
      }
      if (url === "/api/plugins/reply-notes/enablement" && init?.method === "PUT") {
        enablementAnswered = true;
        return jsonResponse({ ...notes, enabled_for_install: true });
      }
      throw new Error(`unexpected request ${url}`);
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    const input = await vi.waitFor(() => {
      const found = document.querySelector<HTMLInputElement>('form[aria-label="Reply notes"] input');
      expect(found).toBeInstanceOf(HTMLInputElement);
      return found!;
    });
    input.value = "journal.md";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    document.querySelector<HTMLInputElement>('[aria-label="Where the plugin is enabled"] input')!.click();
    await vi.waitFor(() => expect(enablementAnswered).toBe(true));
    // Let the answer replace the summary and any effect it wakes run.
    for (let i = 0; i < 5; i += 1) await new Promise((resolve) => setTimeout(resolve, 0));
    await tick();
    expect(settingsReads).toBe(1);
    expect(document.querySelector<HTMLInputElement>('form[aria-label="Reply notes"] input')?.value).toBe("journal.md");
    expect(settingsReads).toBe(1);
  });
  it("chooses a completion model from the ones offered and can return to the conversation model", async () => {
    const writer = plugin("writer", {
      grants: ["model"],
      provides: { tools: [], settings_sections: [{
        name: "writing", label: "Writing",
        fields: {
          writer: { label: "Writer model", default: "", selector: "completion_model" },
          note: { label: "Note", default: "" },
        },
      }] },
    });
    const saves: unknown[] = [];
    let values = { writer: "local/off", note: "keep" };
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      if (input === "/api/plugins") return jsonResponse({ plugins: [writer] });
      expect(input).toBe("/api/plugins/writer/settings/writing");
      if (init?.method === "PUT") {
        const body = JSON.parse(String(init.body));
        saves.push(body);
        values = { ...values, ...body.values };
      }
      return jsonResponse({ revision: 1, values });
    });
    const offer = (keys: string[]): SettingsChoicesResponse => ({
      catalogues: [{ catalogue: "completion_model", choices: keys.map(value => ({ value })) }],
    });
    const offeredModels = writable(offer(["local/other", "local/writer"]));
    const choices = fromStore(offeredModels);
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null, get choices() { return choices.current; } } });
    const form = () => document.querySelector<HTMLFormElement>('form[aria-label="Writing"]')!;
    const field = () => form()?.querySelector<HTMLInputElement>('[role="combobox"]');
    const save = async (key: string) => {
      const baseline = { revision: 1, values };
      form().querySelector<HTMLButtonElement>('button[type="submit"]')!.click();
      await vi.waitFor(() => expect(saves.at(-1)).toEqual({ revision: 1, baseline, values: { writer: key } }));
      await vi.waitFor(() => expect(form().textContent).toContain("Saved for revision"));
    };
    await vi.waitFor(() => expect(field()).toBeInstanceOf(HTMLInputElement));
    expect(field()).toBe(form().querySelector("label")!.control);
    expect(field()!.getAttribute("aria-label")).toBe("Writer model");

    // The one saved is no longer offered: the field says so, and says what to do.
    expect(field()!.value).toBe("local/off");
    await vi.waitFor(() => expect(form().textContent).toContain("“local/off” is no longer offered here. Choose another, or clear it."));

    // The list holds what the installation offers and nothing else.
    field()!.focus();
    field()!.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    await tick();
    const offered = () => [...form().querySelectorAll('[role="option"]')];
    expect(offered().map((option) => option.querySelector("strong")?.textContent)).toEqual(["local/other", "local/writer"]);

    field()!.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true }));
    offeredModels.set(offer(["local/writer", "local/new"]));
    await tick();
    expect(offered().map(option => option.querySelector("strong")?.textContent)).toEqual(["local/writer", "local/new"]);
    expect(field()!.getAttribute("aria-activedescendant")).toBe(offered()[0].id);

    // A name the installation does not offer is not taken.
    field()!.value = "local/unheard-of";
    field()!.dispatchEvent(new Event("input", { bubbles: true }));
    await tick();
    expect(offered()).toEqual([]);
    expect(form().textContent).toContain("Nothing offered here matches.");
    field()!.dispatchEvent(new Event("change", { bubbles: true }));
    await tick();
    expect(field()!.value).toBe("local/off");

    field()!.value = "writer";
    field()!.dispatchEvent(new Event("input", { bubbles: true }));
    await tick();
    (offered()[0] as HTMLElement).click();
    await tick();
    expect(field()!.value).toBe("local/writer");
    expect(form().textContent).not.toContain("no longer offered");
    await save("local/writer");
    expect(field()!.value).toBe("local/writer");

    form().querySelector<HTMLButtonElement>('button[aria-label="Clear Writer model"]')!.click();
    await tick();
    await save("");
    expect(field()!.value).toBe("");
    expect(field()!.placeholder).toBe("Conversation model");
    expect(form().querySelector('button[aria-label="Clear Writer model"]')).toBeNull();
  });

  it("keeps a saved permission visible but only offers callable tools as replacements", async () => {
    const writer = plugin("writer", {
      provides: { tools: [], settings_sections: [{
        name: "writing", label: "Writing",
        fields: { helper: { label: "Helper tool", default: "", selector: "tool" } },
      }] },
    });
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      if (input === "/api/plugins") return jsonResponse({ plugins: [writer] });
      return jsonResponse({ revision: 1, values: { helper: "workflow_save" } });
    });
    component = mount(PluginsPanel, { target: document.body, props: {
      topicId: null,
      choices: {
        catalogues: [{ catalogue: "tool", choices: [{ value: "workflow_scripts" }] }],
        tool_grants: [{ value: "workflow_save" }],
      },
    } });
    const field = () => document.querySelector<HTMLInputElement>('[aria-label="Helper tool"]')!;
    await vi.waitFor(() => expect(field()?.value).toBe("workflow_save"));
    await vi.waitFor(() => expect(document.body.textContent).toContain("no longer offered"));
    field().focus();
    field().click();
    await tick();
    const options = [...document.querySelectorAll('[role="option"] strong')];
    expect(options.map(option => option.textContent)).toEqual(["workflow_scripts"]);
  });

  it("says when what the installation offers could not be read, and reads it again when asked", async () => {
    const writer = plugin("writer", {
      provides: { tools: [], settings_sections: [{
        name: "writing", label: "Writing",
        fields: { helper: { label: "Helper tool", default: "", selector: "tool" } },
      }] },
    });
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      if (input === "/api/plugins") return jsonResponse({ plugins: [writer] });
      return jsonResponse({ revision: 1, values: { helper: "web_search" } });
    });
    const result = writable<SettingsChoicesResponse | null>(null);
    const choices = fromStore(result);
    component = mount(PluginsPanel, { target: document.body, props: {
      topicId: null,
      get choices() { return choices.current; },
      get choicesProblem() { return choices.current ? null : "The gateway is restarting."; },
      readChoices: () => result.set({ catalogues: [{ catalogue: "tool", choices: [{ value: "web_search", description: "Searches the web." }] }] }),
    } });
    const notice = () => [...document.querySelectorAll(".notice.warning")].find((note) => note.textContent?.includes("Could not load available options"));
    await vi.waitFor(() => expect(notice()).toBeDefined());
    expect(notice()!.textContent).toContain("The gateway is restarting.");
    // Until the offer is read, nothing is said against the choice already saved.
    const form = () => document.querySelector<HTMLFormElement>('form[aria-label="Writing"]')!;
    await vi.waitFor(() => expect(form()?.querySelector<HTMLInputElement>('[role="combobox"]')?.value).toBe("web_search"));
    expect(form().textContent).not.toContain("no longer offered");

    notice()!.querySelector("button")!.click();
    await vi.waitFor(() => expect(notice()).toBeUndefined());
    await vi.waitFor(() => expect(form().textContent).toContain("Searches the web."));
  });

  it("shows catalogue overrides, updates inherited values and can return a model to the default", async () => {
    const tuned = plugin("tuned", { provides: { tools: [], settings_sections: [{
      name: "editing", label: "Editing", varies_by: "model",
      fields: { mode: { label: "Mode", default: "normal" } },
    }] } });
    const overrides = new Map([["slow+route", "thorough"]]);
    let defaultMode = "normal";
    const fetch = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const url = new URL(String(input), "http://gateway.test");
      if (url.pathname === "/api/plugins") return jsonResponse({ plugins: [tuned] });
      expect(url.pathname).toBe("/api/plugins/tuned/settings/editing");
      const key = url.searchParams.get("key");
      if (init?.method === "PUT") {
        const body = JSON.parse(String(init.body));
        expect(body.revision).toBe(1);
        if (key === null) defaultMode = body.values.mode;
        else if (body.values === null) overrides.delete(key);
        else overrides.set(key, body.values.mode);
      }
      return jsonResponse({
        revision: 1, values: { mode: (key && overrides.get(key)) || defaultMode },
        ...(key === null ? {} : { overridden: overrides.has(key) }),
      });
    });
    const model = { provider_id: "local", model_id: "same-upstream", aliases: [] };
    component = mount(PluginsPanel, {
      target: document.body,
      props: { topicId: null, models: { "slow+route": model, "quick-route": model } },
    });
    const form = (label: string) => document.querySelector<HTMLFormElement>(`form[aria-label="${label}"]`)!;
    const mode = (label: string) => form(label)?.querySelector<HTMLInputElement>("input")!;
    const save = (label: string, value: string) => {
      mode(label).value = value;
      mode(label).dispatchEvent(new Event("input", { bubbles: true }));
      form(label).querySelector<HTMLButtonElement>('button[type="submit"]')!.click();
    };

    await vi.waitFor(() => expect(mode("quick-route")?.value).toBe("normal"));
    const inheritance = (label: string) => Array.from(form(label).querySelectorAll("p"), (p) => p.textContent);
    const followDefault = (label: string) => {
      const button = Array.from(form(label).querySelectorAll("button"))
        .find((button) => button.textContent?.trim() === "Use default");
      expect(button).toBeInstanceOf(HTMLButtonElement);
      button!.click();
    };
    expect(inheritance("quick-route")).toContain("Uses default");
    expect(inheritance("slow+route")).toContain("Overridden for this model");
    expect(mode("slow+route").value).toBe("thorough");

    const reads = (key: string) => fetch.mock.calls.filter(([input, init]) =>
      String(input).endsWith(`?key=${encodeURIComponent(key)}`) && init?.method !== "PUT").length;
    expect(reads("slow+route")).toBe(1);
    save("Default", "balanced");
    await vi.waitFor(() => expect(mode("quick-route").value).toBe("balanced"));
    // An override re-reads too: a field it does not hold takes the new default.
    await vi.waitFor(() => expect(reads("slow+route")).toBe(2));
    expect(mode("slow+route").value).toBe("thorough");

    save("quick-route", "concise");
    await vi.waitFor(() => expect(inheritance("quick-route")).toContain("Overridden for this model"));
    expect(mode("Default").value).toBe("balanced");

    followDefault("slow+route");
    await vi.waitFor(() => expect(inheritance("slow+route")).toContain("Uses default"));
    expect(mode("slow+route").value).toBe("balanced");
    expect(mode("quick-route").value).toBe("concise");
    const reset = fetch.mock.calls.find(([url, init]) =>
      url === "/api/plugins/tuned/settings/editing?key=slow%2Broute" && init?.method === "PUT");
    expect(JSON.parse(String(reset?.[1]?.body))).toEqual({
      revision: 1, baseline: { revision: 1, values: { mode: "thorough" }, overridden: true }, values: null,
    });

    // The default changed elsewhere; returning to it shows what the gateway resolves.
    defaultMode = "changed-elsewhere";
    followDefault("quick-route");
    await vi.waitFor(() => expect(inheritance("quick-route")).toContain("Uses default"));
    expect(mode("quick-route").value).toBe("changed-elsewhere");
  });

  it("keeps an override changed under a draft until the person sees it and resets again", async () => {
    const tuned = plugin("tuned", { provides: { tools: [], settings_sections: [{
      name: "editing", label: "Editing", varies_by: "model",
      fields: { mode: { label: "Mode", default: "normal" } },
    }] } });
    let override: string | null = "thorough";
    let refreshed = false;
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const url = new URL(String(input), "http://gateway.test");
      if (url.pathname === "/api/plugins") return jsonResponse({ plugins: [tuned] });
      if (!url.searchParams.has("key")) return jsonResponse({ revision: 1, values: { mode: "normal" } });
      if (init?.method === "PUT") {
        const { baseline, values } = JSON.parse(String(init.body));
        if (baseline.values.mode !== override) {
          return Response.json({ code: "conflict", message: "The override changed." }, { status: 409 });
        }
        if (values === null) override = null;
      } else if (override === "elsewhere") refreshed = true;
      return jsonResponse({ revision: 1, values: { mode: override ?? "normal" }, overridden: override !== null });
    });
    component = mount(PluginsPanel, { target: document.body, props: {
      topicId: null, models: { local: { provider_id: "local", model_id: "m", aliases: [] } },
    } });
    const form = () => document.querySelector<HTMLFormElement>('form[aria-label="local"]')!;
    const mode = () => form()?.querySelector<HTMLInputElement>("input")!;
    const reset = () => form().querySelector<HTMLButtonElement>('button[type="button"]')!.click();
    await vi.waitFor(() => expect(mode()?.value).toBe("thorough"));
    mode().value = "draft";
    mode().dispatchEvent(new Event("input", { bubbles: true }));
    override = "elsewhere";
    document.querySelector<HTMLButtonElement>('form[aria-label="Default"] button[type="submit"]')!.click();
    await vi.waitFor(() => expect(refreshed).toBe(true));
    expect(mode().value).toBe("draft");
    reset();
    await vi.waitFor(() => expect(form().textContent).toContain("The override changed."));
    expect(override).toBe("elsewhere");
    expect(mode().value).toBe("draft");
    form().querySelector<HTMLButtonElement>('[role="alert"] button')!.click();
    await vi.waitFor(() => expect(mode()?.value).toBe("elsewhere"));
    reset();
    await vi.waitFor(() => expect(mode().value).toBe("normal"));
    expect(override).toBeNull();
  });

  it("shows a refreshed default under a model's edits and saves it with them", async () => {
    const tuned = plugin("tuned", { provides: { tools: [], settings_sections: [{
      name: "editing", label: "Editing", varies_by: "model",
      fields: { mode: { label: "Mode", default: "normal" }, width: { label: "Width", default: "narrow" } },
    }] } });
    const defaults = { mode: "normal", width: "narrow" };
    let override: Record<string, string> = { mode: "thorough" };
    const fetch = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const url = new URL(String(input), "http://gateway.test");
      if (url.pathname === "/api/plugins") return jsonResponse({ plugins: [tuned] });
      const key = url.searchParams.get("key");
      if (init?.method === "PUT") {
        const { values } = JSON.parse(String(init.body));
        if (key === null) Object.assign(defaults, values);
        else override = { ...override, ...values };
      }
      return key === null
        ? jsonResponse({ revision: 1, values: defaults })
        : jsonResponse({ revision: 1, values: { ...defaults, ...override }, overridden: true });
    });
    component = mount(PluginsPanel, {
      target: document.body,
      props: { topicId: null, models: { "slow+route": { provider_id: "local", model_id: "m", aliases: [] } } },
    });
    const input = (label: string, field: string) => {
      const labels = [...document.querySelectorAll<HTMLLabelElement>(`form[aria-label="${label}"] label`)];
      return labels.find((each) => each.textContent?.includes(field))?.querySelector("input") ?? null;
    };
    const type = (label: string, field: string, value: string) => {
      input(label, field)!.value = value;
      input(label, field)!.dispatchEvent(new Event("input", { bubbles: true }));
    };
    const submit = (label: string) =>
      document.querySelector<HTMLButtonElement>(`form[aria-label="${label}"] button[type="submit"]`)!.click();

    await vi.waitFor(() => expect(input("slow+route", "Width")?.value).toBe("narrow"));
    expect(input("slow+route", "Mode")!.value).toBe("thorough");
    type("slow+route", "Mode", "careful");
    type("slow+route", "Width", "temporary");
    type("slow+route", "Width", "narrow");
    type("Default", "Width", "wide");
    submit("Default");
    await vi.waitFor(() => expect(input("slow+route", "Width")!.value).toBe("wide"));
    expect(input("slow+route", "Mode")!.value).toBe("careful");

    submit("slow+route");
    await vi.waitFor(() => expect(override).toEqual({ mode: "careful" }));
    expect(input("slow+route", "Width")!.value).toBe("wide");
    expect(fetch).toHaveBeenCalledWith("/api/plugins/tuned/settings/editing?key=slow%2Broute",
      expect.objectContaining({ method: "PUT" }));
  });

  it("ends a model's form on the gateway's values when a save overlaps a refresh", async () => {
    const tuned = plugin("tuned", { provides: { tools: [], settings_sections: [{
      name: "editing", label: "Editing", varies_by: "model",
      fields: { mode: { label: "Mode", default: "normal" }, width: { label: "Width", default: "narrow" } },
    }] } });
    const defaults = { mode: "normal", width: "narrow" };
    let override: Record<string, string> = { mode: "thorough" };
    let saveRefusal: string | null = null;
    let readRefusal: string | null = null;
    let holdReads = false;
    const held: Array<() => void> = [];
    const refused = (message: string, status: number) => new Response(
      JSON.stringify({ code: "refused", message }), { status, headers: { "Content-Type": "application/json" } });
    const resolved = () => jsonResponse({ revision: 1, values: { ...defaults, ...override }, overridden: true });
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const url = new URL(String(input), "http://gateway.test");
      if (url.pathname === "/api/plugins") return jsonResponse({ plugins: [tuned] });
      const key = url.searchParams.get("key");
      if (init?.method === "PUT") {
        const { values } = JSON.parse(String(init.body));
        if (key === null) Object.assign(defaults, values);
        else if (saveRefusal) return refused(saveRefusal, 422);
        else override = { ...override, ...values };
        return key === null ? jsonResponse({ revision: 1, values: defaults }) : resolved();
      }
      if (key === null) return jsonResponse({ revision: 1, values: defaults });
      // A model read answers with the values as they stood when it was made.
      const answer = readRefusal ? refused(readRefusal, 500) : resolved();
      return holdReads ? new Promise<Response>((resolve) => held.push(() => resolve(answer))) : answer;
    });
    component = mount(PluginsPanel, {
      target: document.body,
      props: { topicId: null, models: { "slow+route": { provider_id: "local", model_id: "m", aliases: [] } } },
    });
    const form = () => document.querySelector<HTMLFormElement>('form[aria-label="slow+route"]')!;
    const input = (label: string, field: string) => {
      const labels = [...document.querySelectorAll<HTMLLabelElement>(`form[aria-label="${label}"] label`)];
      return labels.find((each) => each.textContent?.includes(field))?.querySelector("input") ?? null;
    };
    const type = (label: string, field: string, value: string) => {
      input(label, field)!.value = value;
      input(label, field)!.dispatchEvent(new Event("input", { bubbles: true }));
    };
    const submit = (label: string) =>
      document.querySelector<HTMLButtonElement>(`form[aria-label="${label}"] button[type="submit"]`)!.click();
    const alerts = () => [...form().querySelectorAll('[role="alert"]')].map((each) => each.textContent);
    /** Save a new default and hold the model read it starts. */
    const holdRefresh = async (width: string) => {
      holdReads = true;
      type("Default", "Width", width);
      submit("Default");
      await vi.waitFor(() => expect(held).toHaveLength(1));
      holdReads = false;
    };
    const release = async () => {
      held.shift()!();
      await new Promise((resolve) => setTimeout(resolve, 0));
    };
    await vi.waitFor(() => expect(input("slow+route", "Mode")?.value).toBe("thorough"));

    // A read the save overtook does not replace what the save stored.
    await holdRefresh("wide");
    type("slow+route", "Mode", "careful");
    submit("slow+route");
    await vi.waitFor(() => expect(form().textContent).toContain("Saved for revision 1"));
    override = { mode: "thorough" };
    await release();
    expect(input("slow+route", "Mode")!.value).toBe("careful");

    // A refused save reads again, so an untouched field shows the new default
    // beside the edit and the reason.
    override = { mode: "careful" };
    await holdRefresh("wider");
    saveRefusal = "mode is not one of the declared choices";
    type("slow+route", "Mode", "unknown");
    submit("slow+route");
    await vi.waitFor(() => expect(input("slow+route", "Width")!.value).toBe("wider"));
    await release();
    expect(input("slow+route", "Width")!.value).toBe("wider");
    expect(input("slow+route", "Mode")!.value).toBe("unknown");
    expect(alerts()).toEqual([expect.stringContaining("mode is not one of the declared choices")]);

    // A failed read keeps its own alert beside the refusal, until a save succeeds.
    await holdRefresh("widest");
    readRefusal = "the gateway could not read the settings";
    submit("slow+route");
    await vi.waitFor(() => expect(alerts()).toEqual([
      expect.stringContaining("the gateway could not read the settings"),
      expect.stringContaining("mode is not one of the declared choices"),
    ]));
    await release();
    saveRefusal = null;
    type("slow+route", "Mode", "brief");
    submit("slow+route");
    await vi.waitFor(() => expect(form().textContent).toContain("Saved for revision 1"));
    expect(alerts()).toEqual([]);
    expect(override).toEqual({ mode: "brief" });
    expect(input("slow+route", "Width")!.value).toBe("widest");
  });

});
