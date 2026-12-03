// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { mount, tick, unmount } from "svelte";
import MessageDisplay from "../components/MessageDisplay.svelte";
import { createConversationStore } from "../stores/conversations";
import { createStreamingStore } from "../stores/streaming";
import { getConversation, listBranches } from "../api/conversations";
import { listReplyControls } from "../api/plugins";
import type { ServerEvent } from "../types";

vi.mock("../api/conversations", () => ({ getConversation: vi.fn(), listBranches: vi.fn() }));
vi.mock("../api/turns", () => ({ fetchTurnContext: vi.fn() }));
vi.mock("../api/plugins", () => ({ listReplyControls: vi.fn(), invokeReplyControl: vi.fn() }));

let component: ReturnType<typeof mount> | undefined;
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
        id: "reply-1", thread_id: "thread-1", turn_id: "turn-1",
        role: "assistant", origin: "assistant", content: "Recorded child reply",
        timestamp: "2026-10-20T20:00:01Z", turn_state: ending, tool_calls: [],
      },
    };
    streaming.handleServerEvent(reply, "child");
    await tick();
    expect(document.querySelector(".assistant-content")?.textContent).toContain("Recorded child reply");
    streaming.handleServerEvent(ending === "cancelled"
      ? { type: "cancelled", turn_id: "turn-stopped" }
      : { type: "turn_complete", turn_id: "turn-1", incomplete_reason: ending === "incomplete" ? "length" : undefined }, "child");
    await tick();
    expect(document.querySelectorAll(".assistant-content")).toHaveLength(1);
    expect(document.querySelector(".assistant-content")?.textContent).toContain("Recorded child reply");
    expect(getConversation).toHaveBeenCalledTimes(1);
    await unmount(component);
    component = undefined;
    // The incomplete-turn recorder can announce the same persisted row.
    streaming.handleServerEvent(reply, "child");
    expect(conversations.activeConversation!.messages, "a recorded reply must have one visible identity").toHaveLength(1);
  },
);

it("keeps an open reply draft while a later turn refreshes its offers", async () => {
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
  const noteButton = () => Array.from(document.querySelectorAll("button")).find(
    (button) => button.textContent === "Save note",
  );
  await vi.waitFor(() => expect(noteButton()).toBeDefined());
  noteButton()!.click();
  await tick();
  const textarea = document.querySelector("textarea")!;
  textarea.value = "draft about the earlier reply";
  textarea.dispatchEvent(new Event("input", { bubbles: true }));

  streaming.handleServerEvent({
    type: "message_appended", session_id: "child",
    message: {
      id: "reply-2", thread_id: "thread-1", turn_id: "turn-2", role: "assistant",
      origin: "assistant", content: "Later reply", tool_calls: [], timestamp: "2026-10-20T20:00:02Z",
    },
  }, "child");
  streaming.handleServerEvent({ type: "turn_complete", turn_id: "turn-2" }, "child");
  await vi.waitFor(() => expect(refresh).toBeTypeOf("function"));
  expect(document.querySelector("textarea")?.value).toBe("draft about the earlier reply");
  refresh([{ ...control, binding: "offer-2" }]);
  await tick();
  expect(document.querySelector("textarea")?.value).toBe("draft about the earlier reply");
});
