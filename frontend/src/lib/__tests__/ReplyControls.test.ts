// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import ReplyControls from "../components/ReplyControls.svelte";
import { listReplyControls, type AvailableReplyControl } from "../api/plugins";

type MountedComponent = ReturnType<typeof mount>;

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });
}

const saveNote: AvailableReplyControl = {
  function: "reply_controls.save_note",
  binding: "note-binding",
  control: { name: "save_note", label: "Save to notes", text_label: "Note (optional)" },
};
const count: AvailableReplyControl = {
  function: "reply-notes/count",
  binding: "count-binding",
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
      "/api/conversations/c1/messages/m1/reply-controls/reply_controls.save_note",
      expect.objectContaining({ method: "POST", body: JSON.stringify({ binding: "note-binding", text: "worth keeping" }) }),
    );
    expect(document.querySelector('form[aria-label="Save to notes"]')).toBeNull();
  });

  it("hands the branch of a fresh reply the control started to the view", async () => {
    const branch = {
      child_thread_id: "t2",
      parent_thread_id: "t1",
      branched_from_message_id: "m0",
      state: "processing",
      created_at: "2026-12-08T00:00:00Z",
    };
    vi.spyOn(globalThis, "fetch").mockResolvedValue(
      jsonResponse({ message: "Asking again.", started_reply: { branch, turn_id: "turn-2" } }),
    );
    const started = vi.fn();
    component = mount(ReplyControls, {
      target: document.body,
      props: { conversationId: "c1", messageId: "m1", controls: [count], onReplyStarted: started },
    });
    Array.from(document.querySelectorAll("button")).find((b) => b.textContent === "Count characters")!.click();
    await vi.waitFor(() => expect(started).toHaveBeenCalledWith("c1", { branch, turn_id: "turn-2" }));
    expect(document.querySelector('[role="status"]')?.textContent).toBe("Asking again.");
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
    expect(JSON.parse(String(fetchSpy.mock.calls[0][1]?.body))).toEqual({ binding: "count-binding", text: null });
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
      "/api/conversations/c1/messages/m-live/reply-controls/reply-notes%2Fcount",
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
      "/api/conversations/c1/messages/m-live/reply-controls/reply-notes%2Fcount",
    ]);
    unmount(component);
  });
});

describe("listReplyControls", () => {
  afterEach(() => vi.restoreAllMocks());

  it("loads the offers for the conversation", async () => {
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(jsonResponse({ controls: [saveNote, count] }));
    expect(await listReplyControls("c1")).toEqual([saveNote, count]);
    expect(fetchSpy).toHaveBeenCalledWith("/api/conversations/c1/reply-controls", expect.anything());
  });
});
