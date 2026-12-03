// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import PluginsPanel from "../components/PluginsPanel.svelte";
import type { PluginSummary } from "../protocol/PluginSummary";

type MountedComponent = ReturnType<typeof mount>;

function plugin(name: string, overrides: Partial<PluginSummary> = {}): PluginSummary {
  return {
    name,
    description: `The ${name} plugin.`,
    version: "1.0.0",
    revision: 1,
    provides: { tools: [{ name: `${name}_tool`, description: `Run ${name}.` }], slots: [], hooks: [] },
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

describe("PluginsPanel", () => {
  let component: MountedComponent | undefined;

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
    vi.restoreAllMocks();
  });

  it("shows loading and listing errors", async () => {
    let rejectRequest: ((reason: Error) => void) | undefined;
    vi.spyOn(globalThis, "fetch").mockImplementation(() => new Promise((_, reject) => { rejectRequest = reject; }));
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    await tick();

    expect(document.body.textContent).toContain("Loading plugins");
    rejectRequest?.(new Error("gateway unavailable"));
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')).not.toBeNull());
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("gateway unavailable");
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
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(jsonResponse({ plugins: [echo, quiet, shipped] }));
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    await vi.waitFor(() => expect(document.body.textContent).toContain("echo"));

    expect(fetchSpy).toHaveBeenCalledWith("/api/plugins", { method: "GET" });
    const detail = document.querySelector('[aria-label="echo details"]');
    expect(detail?.textContent).toContain("echo_tool");
    expect(detail?.textContent).toContain("tools");
    expect(detail?.textContent).toContain("api_key");
    expect(detail?.textContent).toContain("tools.echo_tool");
    expect(detail?.textContent).toContain("Terminated: heap_limit");
    expect(detail?.textContent).toContain("A script in its own isolate");
    expect(detail?.textContent).toContain("revision 1");
    const installToggle = detail?.querySelector<HTMLInputElement>('input[type="checkbox"]');
    expect(installToggle?.checked).toBe(true);
    expect(detail?.textContent).not.toContain("Enabled in this topic");

    const quietButton = Array.from(document.querySelectorAll("button")).find((button) => button.textContent?.includes("quiet"));
    expect(quietButton?.textContent).toContain("Failed to load: SyntaxError: bad");
    flushSync(() => quietButton?.click());
    expect(document.querySelector('[aria-label="quiet details"]')?.textContent).toContain("Grants");
    expect(document.querySelector('[aria-label="quiet details"]')?.textContent).toContain("serving 2 sessions");

    // A shipped part sits in the same list with the same controls; only its
    // provenance tells it apart.
    const shippedButton = Array.from(document.querySelectorAll("button")).find((button) => button.textContent?.includes("succession-summariser"))!;
    expect(shippedButton.textContent).toContain("Shipped with the gateway");
    flushSync(() => shippedButton.click());
    const shippedDetail = document.querySelector('[aria-label="succession-summariser details"]')!;
    expect(shippedDetail.textContent).toContain("Shipped with the gateway");
    expect(shippedDetail.textContent).toContain("shipped with the gateway");
    expect(shippedDetail.querySelector<HTMLInputElement>('input[type="checkbox"]')?.checked).toBe(true);
    // The turn steps and hooks a plugin provides are listed beside its tools.
    const shippedText = shippedDetail.textContent!.replace(/\s+/g, " ");
    expect(shippedText).toContain("Turn steps succession");
    expect(shippedText).toContain("Hooks turn_end — observe");
  });

  it("enables a plugin for the selected topic through the enablement route", async () => {
    const echo = plugin("echo");
    const enabled = plugin("echo", { enabled_topics: ["topic-1"] });
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (_input, init) => {
      if (init?.method === "PUT") return jsonResponse(enabled);
      return jsonResponse({ plugins: Array.of(echo) });
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: "topic-1" } });
    await vi.waitFor(() => expect(document.querySelector('[aria-label="echo details"]')).not.toBeNull());

    const toggles = document.querySelectorAll<HTMLInputElement>('[aria-label="echo details"] input[type="checkbox"]');
    expect(toggles).toHaveLength(2);
    expect(toggles[1].checked).toBe(false);
    expect(document.body.textContent).toContain("not enabled");
    toggles[1].checked = true;
    toggles[1].dispatchEvent(new Event("change", { bubbles: true }));
    await vi.waitFor(() => expect(document.body.textContent).toContain("enabled by this topic"));

    const put = fetchSpy.mock.calls.find(([, init]) => init?.method === "PUT");
    expect(put?.[0]).toBe("/api/plugins/echo/enablement");
    expect(JSON.parse(String(put?.[1]?.body))).toEqual({ topic_id: "topic-1", enabled: true });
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
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (_input, init) => {
      if (init?.method === "POST") return jsonResponse(installed);
      return jsonResponse({ plugins: [] });
    });
    component = mount(PluginsPanel, { target: document.body, props: { topicId: null } });
    await vi.waitFor(() => expect(document.body.textContent).toContain("No plugins are installed"));

    const input = document.querySelector<HTMLInputElement>('input[type="text"]')!;
    input.value = "/home/ben/plugins/fresh";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await tick();
    const submit = document.querySelector<HTMLButtonElement>('button[type="submit"]')!;
    expect(submit.disabled).toBe(false);
    flushSync(() => submit.click());
    await vi.waitFor(() => expect(document.querySelector('[aria-label="fresh details"]')).not.toBeNull());

    const post = fetchSpy.mock.calls.find(([, init]) => init?.method === "POST");
    expect(post?.[0]).toBe("/api/plugins");
    expect(JSON.parse(String(post?.[1]?.body))).toEqual({ source_path: "/home/ben/plugins/fresh" });
    expect(document.querySelector('[aria-label="fresh details"]')?.textContent).toContain("revision 2");
  });

  it("edits a declared settings section and saves it whole against the revision shown", async () => {
    const notes = plugin("reply-notes", {
      revision: 2,
      provides: {
        tools: [],
        reply_controls: [{ name: "save_note", label: "Save to notes", text_label: "Note (optional)" }],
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
      values: { destination: "journal.md", heading: true, limit: 25 },
    });

    limit.value = "0";
    limit.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    form.querySelector<HTMLButtonElement>('button[type="submit"]')?.click();
    await vi.waitFor(() => expect(form.querySelector('[role="alert"]')?.textContent).toContain("now at revision 3"));
    expect(destination.value).toBe("journal.md");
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
});
