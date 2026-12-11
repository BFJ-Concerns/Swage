// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { mount, tick, unmount } from "svelte";
import MessageDisplay from "../components/MessageDisplay.svelte";
import { createConversationStore } from "../stores/conversations";
import { createStreamingStore } from "../stores/streaming";
import { getConversation, listBranches } from "../api/conversations";
import { listReplyControls } from "../api/plugins";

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

const call = (output: string, parent: string | null = null, call_id = "reused") => ({
  call_id, tool: "shell", arguments: { command: `printf ${output}` }, result: output,
  status: "success", duration_ms: 1, truncated: false, total_bytes: null,
  parent_call_id: parent, summary: null,
});

it("shows every call of a reply whose calls share an id, each nested call once", async () => {
  vi.mocked(listReplyControls).mockResolvedValue([]);
  vi.mocked(listBranches).mockResolvedValue([]);
  vi.mocked(getConversation).mockResolvedValue({
    id: "conversation", agent_id: "gateway", agent_display_name: "Swage default",
    topic_id: "topic-1", root_thread_id: "thread-1",
    created_at: "2026-12-10T05:00:00Z", last_activity: "2026-12-10T05:00:00Z",
    messages: [{
      id: "reply-1", position: 0, thread_id: "thread-1", turn_id: "turn-1",
      role: "assistant", origin: "assistant", content: "Done",
      timestamp: "2026-12-10T05:00:01Z", turn_state: "completed",
      parts: [
        ...[call("call-1"), call("call-2"), call("nested", "reused", "inner")].map((made) => ({ type: "tool_call", call: made })),
        { type: "text", text: "Done" },
      ],
      step_failure_notices: [],
    }],
  } as never);
  const conversations = createConversationStore();
  await conversations.selectConversation("conversation");
  const streaming = createStreamingStore({ conversationStore: conversations });
  component = mount(MessageDisplay, {
    target: document.body, props: { store: conversations, streamingStore: streaming },
  });
  await tick();
  const text = document.querySelector(".tool-calls-history")?.textContent ?? "";
  expect(text).toContain("printf call-1");
  expect(text).toContain("printf call-2");
  const count = (needle: string) => text.split(needle).length - 1;
  expect(count("printf nested")).toBe(count("printf call-1"));
  expect(document.querySelectorAll(".sub-calls")).toHaveLength(1);
});
