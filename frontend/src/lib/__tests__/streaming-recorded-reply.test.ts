// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { mount, tick, unmount } from "svelte";
import MessageDisplay from "../components/MessageDisplay.svelte";
import { createConversationStore } from "../stores/conversations";
import { createStreamingStore } from "../stores/streaming";
import { getConversation, listBranches } from "../api/conversations";
import { invokeReplyControl, listReplyControls } from "../api/plugins";
import type { ServerEvent } from "../types";

vi.mock("../api/conversations", () => ({ getConversation: vi.fn(), listBranches: vi.fn() }));
vi.mock("../api/turns", () => ({ fetchTurnContext: vi.fn() }));
vi.mock("../api/plugins", () => ({ listReplyControls: vi.fn(), invokeReplyControl: vi.fn() }));

let component: ReturnType<typeof mount> | undefined;
const assistantArticle = 'article[aria-label="Assistant message"]';

afterEach(async () => {
  if (component) await unmount(component);
  component = undefined;
  document.body.replaceChildren();
  vi.resetAllMocks();
});

it.each(["completed", "cancelled", "incomplete"] as const)(
  "renders a recorded %s reply without reloading and keeps one copy on redelivery",
  async (ending) => {
    vi.mocked(listReplyControls).mockResolvedValue([]);
    vi.mocked(getConversation).mockResolvedValue({
      id: "child", agent_id: "gateway", agent_display_name: "Swage default",
      topic_id: "topic-1", root_thread_id: "thread-1",
      created_at: "2026-10-20T20:00:00Z", last_activity: "2026-10-20T20:00:00Z",
      messages: [],
    });
    vi.mocked(listBranches).mockResolvedValue([]);
    const conversations = createConversationStore();
    await conversations.selectConversation("child");
    const streaming = createStreamingStore({ conversationStore: conversations });
    component = mount(MessageDisplay, {
      target: document.body, props: { store: conversations, streamingStore: streaming },
    });
    await tick();
    const reply: ServerEvent = {
      type: "message_appended", session_id: "child",
      message: {
        id: "reply-1", position: 0, thread_id: "thread-1", turn_id: "turn-1",
        role: "assistant", origin: "assistant", content: "Recorded child reply",
        timestamp: "2026-10-20T20:00:01Z", turn_state: ending, parts: [{ type: "text", text: "Recorded child reply" }],
        ...(ending === "completed" ? { step_failure_notices: ["Preparation failed."] } : {}),
      },
    };
    const expectRecordedReply = () => {
      const articles = document.querySelectorAll(assistantArticle);
      expect(articles).toHaveLength(1);
      const paragraphs = Array.from(articles[0].querySelectorAll("p"), (p) => p.textContent?.trim());
      expect(paragraphs.filter((text) => text === "Recorded child reply")).toHaveLength(1);
      expect(paragraphs).toContain({
        completed: "Preparation failed.",
        cancelled: "Stopped before the reply was finished.",
        incomplete: "The reply is incomplete.",
      }[ending]);
    };
    streaming.handleServerEvent(reply, "child");
    await tick();
    expectRecordedReply();
    streaming.handleServerEvent(ending === "cancelled"
      ? { type: "cancelled", turn_id: "turn-stopped" }
      : { type: "turn_complete", turn_id: "turn-1", incomplete_reason: ending === "incomplete" ? "length" : undefined }, "child");
    await tick();
    expectRecordedReply();
    // The incomplete-turn recorder can announce the same persisted row.
    streaming.handleServerEvent(reply, "child");
    expect(conversations.activeConversation!.messages, "a recorded reply must have one visible identity").toHaveLength(1);
    await tick();
    expectRecordedReply();
    expect(getConversation).toHaveBeenCalledTimes(1);
  },
);

it.each(["replaced", "removed"])("keeps the opened reply offer after it is %s", async (change) => {
  vi.mocked(invokeReplyControl).mockRejectedValue(new Error("The offer has expired."));
  const control = {
    function: "reply_controls.note",
    binding: "offer-1",
    control: { name: "note", label: "Save note", text_label: "Note" },
  };
  let refresh!: (offers: typeof control[]) => void;
  vi.mocked(listReplyControls).mockResolvedValueOnce([control]).mockImplementation(
    () => new Promise((resolve) => { refresh = resolve; }),
  );
  vi.mocked(getConversation).mockResolvedValue({
    id: "child", agent_id: "gateway", agent_display_name: "Swage default",
    topic_id: "topic-1", root_thread_id: "thread-1",
    created_at: "2026-10-20T20:00:00Z", last_activity: "2026-10-20T20:00:00Z",
    messages: [{
      id: "reply-1", thread_id: "thread-1", turn_id: "turn-1", role: "assistant",
      origin: "assistant", content: "Earlier reply", timestamp: "2026-10-20T20:00:01Z",
    }],
  });
  vi.mocked(listBranches).mockResolvedValue([]);
  const conversations = createConversationStore();
  await conversations.selectConversation("child");
  const streaming = createStreamingStore({ conversationStore: conversations });
  component = mount(MessageDisplay, {
    target: document.body, props: { store: conversations, streamingStore: streaming },
  });
  const earlierReply = document.querySelector(assistantArticle)!;
  const buttonNamed = (within: Element, name: string) =>
    Array.from(within.querySelectorAll("button")).find((button) => button.textContent === name);
  const noteForm = () => earlierReply.querySelector<HTMLFormElement>('form[aria-label="Save note"]');
  await vi.waitFor(() => expect(buttonNamed(earlierReply, "Save note")).toBeDefined());
  buttonNamed(earlierReply, "Save note")!.click();
  await tick();
  const textarea = noteForm()!.querySelector("textarea")!;
  textarea.value = "draft about the earlier reply";
  textarea.dispatchEvent(new Event("input", { bubbles: true }));

  streaming.handleServerEvent({
    type: "message_appended", session_id: "child",
    message: {
      id: "reply-2", position: 1, thread_id: "thread-1", turn_id: "turn-2", role: "assistant",
      origin: "assistant", content: "Later reply", parts: [{ type: "text", text: "Later reply" }], timestamp: "2026-10-20T20:00:02Z",
    },
  }, "child");
  streaming.handleServerEvent({ type: "turn_complete", turn_id: "turn-2" }, "child");
  await vi.waitFor(() => expect(refresh).toBeTypeOf("function"));
  expect(noteForm()?.querySelector("textarea")?.value).toBe("draft about the earlier reply");
  const latest = { ...control, binding: "offer-2", control: { ...control.control, label: "Save updated note" } };
  refresh(change === "replaced" ? [latest] : []);
  await tick();
  const form = noteForm()!;
  expect(form?.querySelector("textarea")?.value).toBe("draft about the earlier reply");
  form.querySelector<HTMLButtonElement>('button[type="submit"]')!.click();
  await vi.waitFor(() => expect(invokeReplyControl).toHaveBeenCalledWith("child", "reply-1", control, "draft about the earlier reply"));
  expect(form.querySelector("textarea")?.value).toBe("draft about the earlier reply");
  expect(earlierReply.querySelector('[role="alert"]')?.textContent).toBe("The offer has expired.");
  buttonNamed(form, "Cancel")!.click();
  await tick();
  expect(form.isConnected).toBe(false);
  if (change === "replaced") {
    buttonNamed(earlierReply, "Save updated note")!.click();
    await tick();
    expect(earlierReply.querySelector<HTMLTextAreaElement>('form[aria-label="Save updated note"] textarea')?.value).toBe("");
  }
});
