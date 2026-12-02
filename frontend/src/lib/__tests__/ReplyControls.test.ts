// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import ReplyControls from "../components/ReplyControls.svelte";
import { listReplyControls, type AvailableReplyControl } from "../api/plugins";
import type { PluginSummary } from "../protocol/PluginSummary";

type MountedComponent = ReturnType<typeof mount>;

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });
}

const saveNote: AvailableReplyControl = {
  plugin: "reply-notes",
  revision: 1,
  control: { name: "save_note", label: "Save to notes", text_label: "Note (optional)" },
};
const count: AvailableReplyControl = {
  plugin: "reply-notes",
  revision: 1,
  control: { name: "count", label: "Count characters", text_label: null },
};

describe("ReplyControls", () => {
  let component: MountedComponent | undefined;

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
    vi.restoreAllMocks();
  });

  it("asks for the optional text, runs the control on the reply and shows the plugin's answer", async () => {
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(jsonResponse({ message: "Appended to kept.md" }));
    component = mount(ReplyControls, {
      target: document.body,
      props: { conversationId: "c1", messageId: "m1", controls: [saveNote, count] },
    });
    const button = Array.from(document.querySelectorAll("button")).find((b) => b.textContent === "Save to notes")!;
    button.click();
    flushSync();
    expect(fetchSpy).not.toHaveBeenCalled();
    const form = document.querySelector<HTMLFormElement>('form[aria-label="Save to notes"]')!;
    expect(form.textContent).toContain("Note (optional)");
    const textarea = form.querySelector("textarea")!;
    textarea.value = "worth keeping";
    textarea.dispatchEvent(new Event("input", { bubbles: true }));
    form.querySelector<HTMLButtonElement>('button[type="submit"]')!.click();

    await vi.waitFor(() => expect(document.querySelector('[role="status"]')?.textContent).toBe("Appended to kept.md"));
    expect(fetchSpy).toHaveBeenCalledWith(
      "/api/conversations/c1/messages/m1/reply-controls/reply-notes/save_note",
      expect.objectContaining({ method: "POST", body: JSON.stringify({ revision: 1, text: "worth keeping" }) }),
    );
    expect(document.querySelector('form[aria-label="Save to notes"]')).toBeNull();
  });

  it("runs a control without text at once and shows a failure as an alert", async () => {
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      jsonResponse({ code: "runtime_error", message: "the plugin threw" }, 422),
    );
    component = mount(ReplyControls, {
      target: document.body,
      props: { conversationId: "c1", messageId: "m1", controls: [count] },
    });
    Array.from(document.querySelectorAll("button")).find((b) => b.textContent === "Count characters")!.click();
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')?.textContent).toContain("the plugin threw"));
    expect(JSON.parse(String(fetchSpy.mock.calls[0][1]?.body))).toEqual({ revision: 1, text: null });
  });
});

describe("ReplyControls on a reply that streamed in", () => {
  let component: MountedComponent | undefined;

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
    vi.restoreAllMocks();
  });

  it("runs on the reply the gateway recorded for its turn", async () => {
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      const url = String(input);
      if (url === "/api/threads/th1") {
        return jsonResponse({
          id: "th1", session_id: "c1", agent_id: "gateway", state: "active",
          messages: [
            { id: "m-old", thread_id: "th1", turn_id: "t0", role: "assistant", content: "Earlier.", timestamp: "2026-12-01T00:00:00Z" },
            { id: "m-live", thread_id: "th1", turn_id: "t1", role: "assistant", content: "Paris.", timestamp: "2026-12-01T00:01:00Z" },
          ],
        });
      }
      return jsonResponse({ message: "12" });
    });
    component = mount(ReplyControls, {
      target: document.body,
      props: { conversationId: "c1", turnId: "t1", threadId: "th1", controls: [count] },
    });
    Array.from(document.querySelectorAll("button")).find((b) => b.textContent === "Count characters")!.click();
    await vi.waitFor(() => expect(document.querySelector('[role="status"]')?.textContent).toBe("12"));
    expect(fetchSpy.mock.calls.map(([input]) => String(input))).toEqual([
      "/api/threads/th1",
      "/api/conversations/c1/messages/m-live/reply-controls/reply-notes/count",
    ]);
  });
});

describe("ReplyControls on a new conversation's first reply", () => {
  afterEach(() => {
    document.body.replaceChildren();
    vi.restoreAllMocks();
  });

  it("reads the conversation's own thread when the view knows no thread", async () => {
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      const url = String(input);
      if (url === "/api/conversations/c1") {
        return jsonResponse({
          id: "c1", root_thread_id: "th1",
          messages: [{ id: "m-live", thread_id: "th1", turn_id: "t1", role: "assistant", content: "Paris.", timestamp: "2026-12-01T00:01:00Z" }],
        });
      }
      return jsonResponse({ message: "6" });
    });
    const component = mount(ReplyControls, {
      target: document.body,
      props: { conversationId: "c1", turnId: "t1", threadId: null, controls: [count] },
    });
    Array.from(document.querySelectorAll("button")).find((b) => b.textContent === "Count characters")!.click();
    await vi.waitFor(() => expect(document.querySelector('[role="status"]')?.textContent).toBe("6"));
    expect(fetchSpy.mock.calls.map(([input]) => String(input))).toEqual([
      "/api/conversations/c1",
      "/api/conversations/c1/messages/m-live/reply-controls/reply-notes/count",
    ]);
    unmount(component);
  });
});

describe("listReplyControls", () => {
  afterEach(() => vi.restoreAllMocks());

  function summary(name: string, overrides: Partial<PluginSummary>): PluginSummary {
    return {
      name,
      description: "",
      version: "1.0.0",
      revision: 4,
      provides: { tools: [], reply_controls: [{ name: "act", label: `Act with ${name}`, text_label: null }] },
      grants: [],
      secrets: [],
      variant_of: null,
      provenance: "installed",
      revisions: [],
      enabled_for_install: true,
      enabled_topics: [],
      disabled_topics: [],
      service: { state: "serving" },
      profile: "isolate",
      sessions: [],
      ...overrides,
    };
  }

  it("offers the controls of plugins that can serve and are enabled in the conversation's topic", async () => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(jsonResponse({
      plugins: [
        summary("everywhere", {}),
        summary("off-here", { disabled_topics: ["t1"] }),
        summary("only-here", { enabled_for_install: false, enabled_topics: ["t1"] }),
        summary("broken", { service: { state: "failed", reason: "bad script" } }),
        summary("restarts", { service: { state: "terminated", reason: "time_limit" } }),
      ],
    }));
    const controls = await listReplyControls("t1");
    expect(controls.map((available) => [available.plugin, available.revision, available.control.name])).toEqual([
      ["everywhere", 4, "act"],
      ["only-here", 4, "act"],
      ["restarts", 4, "act"],
    ]);
  });
});
