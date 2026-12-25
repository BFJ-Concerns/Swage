// @vitest-environment jsdom
/**
 * Stop pressed before a message has gone to the gateway: the message is
 * never sent, and comes back to the composer it was typed in.
 */
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { flushSync } from "svelte";
import { createClassComponent } from "svelte/legacy";

import MessageInput from "../components/MessageInput.svelte";
import * as conversationsApi from "../api/conversations";
import { createWebSocketClient } from "../api/websocket";
import { createConnectionStore } from "../stores/connection";
import { createConversationStore } from "../stores/conversations";
import { createStreamingStore, withConversationAutoCreate, type ConversationCreation } from "../stores/streaming";
import { makeConversationDetail } from "./fixtures/conversations";
import { MockWebSocket, installMockWebSocket } from "./fixtures/websocket";

vi.mock("../api/gateway-socket", () => import("./fixtures/gateway-socket"));
vi.mock("../api/materials", async (importOriginal) => ({
  ...await importOriginal<typeof import("../api/materials")>(),
  listAttachedMaterials: vi.fn(async () => []),
}));

const GIVEN_BACK = "Your message was not sent, because you pressed Stop.";

const cleanups: (() => void)[] = [];
beforeEach(() => {
  installMockWebSocket();
  vi.spyOn(conversationsApi, "getConversation").mockImplementation(async (id) => makeConversationDetail({ id, messages: [] }));
  vi.spyOn(conversationsApi, "listBranches").mockResolvedValue([]);
});
afterEach(() => {
  while (cleanups.length > 0) cleanups.pop()!();
  document.body.replaceChildren();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

async function composer(open: string | null) {
  const conversations = createConversationStore();
  const connection = createConnectionStore({ wsClientFactory: () => createWebSocketClient({ wsBaseUrl: "ws://fixture" }) });
  const stopTurn = vi.fn(async () => {});
  const base = createStreamingStore({ conversationStore: conversations, connectionStore: connection, stopTurn });
  connection.onServerEvent((event, owner) => base.handleServerEvent(event, owner));

  let finishCreation = (): void => {};
  const store = withConversationAutoCreate(base, {
    activeConversationId: () => conversations.activeConversation?.id ?? null,
    createConversation: async (): Promise<ConversationCreation> => {
      await new Promise<void>((resolve) => { finishCreation = resolve; });
      await conversations.selectConversation("conv-new");
      connection.connectTo("conv-new");
      input.$set({ sessionId: "conv-new" });
      flushSync();
      return { status: "created", id: "conv-new" };
    },
  });
  if (open) {
    await conversations.selectConversation(open);
    connection.connectTo(open);
  }
  const input = createClassComponent({
    component: MessageInput, target: document.body,
    props: { store, sessionId: open, modelOptions: ["a-model"] },
  });
  cleanups.push(() => input.$destroy(), () => connection.disconnect());
  flushSync();
  const show = async (id: string): Promise<void> => {
    await conversations.selectConversation(id);
    connection.connectTo(id);
    input.$set({ sessionId: id });
    flushSync();
  };
  return { store, stopTurn, show, finishCreation: () => finishCreation() };
}

function field(): HTMLTextAreaElement {
  return document.querySelector('textarea[aria-label="Message"]')!;
}

function send(text: string): void {
  flushSync(() => {
    field().value = text;
    field().dispatchEvent(new Event("input", { bubbles: true }));
  });
  flushSync(() => {
    field().dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
  });
}

function pressStop(): void {
  flushSync(() => document.querySelector<HTMLButtonElement>("button.stop")!.click());
}

/** The conversation's latest socket; the composer opens others of its own. */
function conversationSocket(): MockWebSocket {
  return MockWebSocket.instances.filter((socket) => socket.url.includes("/api/conversations/")).at(-1)!;
}

function sentMessages(): unknown[] {
  return MockWebSocket.instances.flatMap((socket) => socket.sentMessages)
    .map((frame) => JSON.parse(frame)).filter((frame) => frame.type === "send_message");
}

async function givenBack(text: string): Promise<void> {
  await vi.waitFor(() => {
    flushSync();
    expect(document.body.textContent).toContain(GIVEN_BACK);
  });
  expect(field().value).toBe(text);
  expect(document.body.textContent).not.toContain("Stop did not reach the turn");
}

it("takes back a message still waiting for its connection", async () => {
  const { store, stopTurn } = await composer("conv-1");
  send("Plan the beds");
  expect(field().value).toBe("");

  pressStop();
  await givenBack("Plan the beds");

  expect(store.isStreaming).toBe(false);
  expect(stopTurn).not.toHaveBeenCalled();
  conversationSocket().simulateAttached();
  expect(sentMessages()).toEqual([]);
});

it("takes back a message whose conversation is still being created", async () => {
  const { stopTurn, finishCreation } = await composer(null);
  send("Plan the beds");

  pressStop();
  finishCreation();
  await givenBack("Plan the beds");

  expect(stopTurn).not.toHaveBeenCalled();
  conversationSocket().simulateAttached();
  expect(sentMessages()).toEqual([]);
});

it("stops the running turn as well as taking back what waits behind it", async () => {
  const { stopTurn } = await composer("conv-1");
  conversationSocket().simulateAttached();
  send("Plan the beds");
  conversationSocket().simulateUnexpectedClose();
  send("And the paths");

  pressStop();
  await givenBack("And the paths");

  expect(stopTurn).toHaveBeenCalledWith("conv-1");
  expect(sentMessages()).toHaveLength(1);
});

it("stops the conversation in view while another is still being created", async () => {
  const { store, stopTurn, show } = await composer(null);
  send("Plan the beds");
  await show("conv-1");
  conversationSocket().simulateAttached();
  flushSync(() => { void store.startTurn("And the paths"); });

  pressStop();

  await vi.waitFor(() => expect(stopTurn).toHaveBeenCalledWith("conv-1"));
});
