// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { mount, tick, unmount } from "svelte";
import MessageDisplay from "../components/MessageDisplay.svelte";
import { createConversationStore } from "../stores/conversations";
import { createConnectionStore } from "../stores/connection";
import { createStreamingStore } from "../stores/streaming";
import { createWebSocketClient } from "../api/websocket";
import { getConversation, listBranches } from "../api/conversations";
import { installMockWebSocket, latestWs } from "./fixtures/websocket";

vi.mock("../api/gateway-socket", () => import("./fixtures/gateway-socket"));

vi.mock("../api/conversations", () => ({ getConversation: vi.fn(), listBranches: vi.fn() }));
vi.mock("../api/turns", () => ({ fetchTurnContext: vi.fn() }));
vi.mock("../api/plugins", async (importOriginal) => ({
  ...await importOriginal<typeof import("../api/plugins")>(),
  listReplyControls: vi.fn(async () => []),
}));

let component: ReturnType<typeof mount> | undefined;
let connection: ReturnType<typeof createConnectionStore> | undefined;
afterEach(async () => {
  connection?.disconnect();
  if (component) await unmount(component);
  document.body.replaceChildren();
  vi.unstubAllGlobals();
  vi.resetAllMocks();
});

it("shows a live socket refusal and lets the user resend the original request without refetching", async () => {
  const getResendButton = () => Array.from(document.querySelectorAll("button"))
    .find((button) => button.textContent?.trim() === "Send again");
  installMockWebSocket();
  vi.mocked(getConversation).mockResolvedValue({
    id: "conv-1", agent_id: "gateway",
    agent_display_name: "Swage default", topic_id: "topic-1", root_thread_id: "root-1",
    created_at: "2026-10-04T20:00:00Z", last_activity: "2026-10-04T20:00:00Z",
    messages: [{ role: "user", origin: "user", content: "Read a harmless file.",
      timestamp: "2026-10-04T20:00:00Z", turn_id: "turn-1", thread_id: "root-1" }],
  });
  vi.mocked(listBranches).mockResolvedValue([]);
  const conversations = createConversationStore();
  await conversations.selectConversation("conv-1");
  connection = createConnectionStore({ wsClientFactory: () => createWebSocketClient({ wsBaseUrl: "ws://fixture" }) });
  const streaming = createStreamingStore({ conversationStore: conversations, connectionStore: connection });
  connection.onServerEvent((event, owner) => streaming.handleServerEvent(event, owner));
  connection.connectTo("conv-1");
  const socket = latestWs();
  socket.simulateOpen();
  component = mount(MessageDisplay, { target: document.body, props: { store: conversations, streamingStore: streaming } });
  await tick();
  expect(document.body.textContent).not.toContain("The model refused this request.");
  expect(getResendButton()).toBeUndefined();

  socket.simulateMessage({
    type: "message_appended", session_id: "conv-1",
    message: { id: "notice-1", thread_id: "root-1", turn_id: "turn-1", role: "user",
      origin: "platform", content: "The model refused this request. You can amend your request or retry it.",
      timestamp: "2026-10-04T20:00:01Z", turn_state: "refused", parts: [{ type: "text", text: "The model refused this request. You can amend your request or retry it." }] },
  });
  await tick();
  expect(document.body.textContent, "the carried account must appear in the already open view").toContain("The model refused this request.");
  const retry = getResendButton();
  expect(retry, "the live account offers to resend the request before any reload").toBeDefined();
  expect(retry!.disabled).toBe(false);
  retry!.click();
  expect(socket.sentMessages.map((frame) => JSON.parse(frame))).toContainEqual({
    type: "send_message", client_id: expect.any(String), content: "Read a harmless file.", no_question_shown: true,
  });
  expect(getConversation).toHaveBeenCalledTimes(1);
});
