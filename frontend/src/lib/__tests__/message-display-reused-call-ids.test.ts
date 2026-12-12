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

async function mountReplyWithReusedCallIds() {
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

  const run = document.querySelector<HTMLButtonElement>(
    'button[aria-label="Tool calls. Ran shell twice. Show the calls"]',
  );
  if (!run) throw new Error("The folded tool run was not found");
  const panelId = run.getAttribute("aria-controls");
  if (!panelId) throw new Error("The tool run does not identify its panel");
  return { run, panelId };
}

it("shows every call of a reply whose calls share an id, each nested call once", async () => {
  const { run, panelId } = await mountReplyWithReusedCallIds();
  expect(run.getAttribute("aria-expanded")).toBe("false");
  expect(document.getElementById(panelId)).toBeNull();

  run.click();
  await tick();

  expect(run.getAttribute("aria-expanded")).toBe("true");
  expect(run.getAttribute("aria-label")).toBe("Tool calls. Ran shell twice. Hide the calls");
  const panel = document.getElementById(panelId);
  if (!panel) throw new Error("The open tool run has no panel");
  const callButtons = [...panel.querySelectorAll("button")];
  expect(callButtons.map((button) => button.textContent?.match(/command=printf (\S+)/)?.[1])).toEqual([
    "call-1", "call-2", "nested",
  ]);
  const nestedLists = panel.querySelectorAll(".sub-calls");
  expect(nestedLists).toHaveLength(1);
  expect([...nestedLists[0].querySelectorAll("button")]).toEqual([callButtons[2]]);

  run.click();
  await tick();

  expect(run.getAttribute("aria-expanded")).toBe("false");
  expect(document.getElementById(panelId)).toBeNull();
});

it("keeps the details of calls with the same id independent when the run reopens", async () => {
  const { run, panelId } = await mountReplyWithReusedCallIds();
  const callButton = (output: string) => {
    const buttons = document.getElementById(panelId)?.querySelectorAll<HTMLButtonElement>("button[aria-expanded]");
    const button = [...(buttons ?? [])].find((candidate) =>
      candidate.textContent?.includes(`command=printf ${output}`),
    );
    if (!button) throw new Error(`The call for ${output} was not found`);
    return button;
  };

  run.click();
  await tick();
  callButton("call-1").click();
  await tick();
  expect(callButton("call-1").getAttribute("aria-expanded")).toBe("true");
  expect(callButton("call-2").getAttribute("aria-expanded")).toBe("false");

  run.click();
  await tick();
  run.click();
  await tick();

  expect(callButton("call-1").getAttribute("aria-expanded")).toBe("true");
  expect(callButton("call-2").getAttribute("aria-expanded")).toBe("false");
});
