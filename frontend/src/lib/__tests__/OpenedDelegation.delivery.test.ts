import { expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import ConversationChannel from "../components/ConversationChannel.svelte";
import { setBaseUrl, getConversation } from "../api/conversations";
import { createWebSocketClient } from "../api/websocket";
import { createConnectionStore } from "../stores/connection";
import { createConversationStore } from "../stores/conversations";
import { createStreamingStore } from "../stores/streaming";

// Launched by stopping_an_open_delegated_child_settles_its_rendered_view in
// the gateway integration suite, which owns the live server and delegation.
const gateway = import.meta.env.VITE_SWAGE_TEST_GATEWAY_URL;
// How long a delivery may take before it counts as lost. The suite around the
// gateway keeps the machine busy, so this measures nothing.
const DELIVERED = { timeout: 15_000 };
it.skipIf(!gateway)("settles an opened child from gateway cancellation delivery", async () => {
  const id = import.meta.env.VITE_SWAGE_TEST_CHILD_ID!;
  setBaseUrl(gateway!);
  const conversations = createConversationStore();
  const connection = createConnectionStore({
    wsClientFactory: () => createWebSocketClient({ wsBaseUrl: gateway!.replace("http", "ws") }),
  });
  const streaming = createStreamingStore({ conversationStore: conversations, connectionStore: connection });
  connection.onServerEvent((event, owner) => streaming.handleServerEvent(event, owner));
  await conversations.selectConversation(id);
  connection.connectTo(id);
  const component = mount(ConversationChannel, {
    target: document.body,
    props: {
      conversationStore: conversations, connectionStore: connection, streamingStore: streaming,
      selectedAgentId: "researcher", onRetry: () => {},
    },
  });
  try {
    await vi.waitFor(() => expect(connection.status).toBe("connected"), DELIVERED);
    // The running turn is replayed in frames that follow the connection's first.
    const stop = await vi.waitFor(() => {
      flushSync();
      expect(document.querySelector('.message-display [aria-live="polite"]')?.textContent).toBe("Preparing reply");
      expect(document.querySelector(".message.assistant.streaming")).not.toBeNull();
      const action = document.querySelector<HTMLButtonElement>(".action.stop");
      expect(action).not.toBeNull();
      return action!;
    }, DELIVERED);
    flushSync(() => stop.click());

    // Establish actual backend cancellation independently of the view. This
    // HTTP read never feeds the store, refreshes it or supplies a socket event.
    await vi.waitFor(async () => {
      const recorded = await getConversation(id);
      expect(recorded.messages[0].turn_state).toBe("cancelled");
    }, DELIVERED);
    await vi.waitFor(() => {
      flushSync();
      expect(document.querySelector(".action.stop"), "Stop must clear from actual gateway delivery").toBeNull();
      expect(document.querySelector(".message.assistant.streaming")).toBeNull();
      expect(document.querySelector('.message-display [aria-live="polite"]')?.textContent).not.toBe("Preparing reply");
      expect(conversations.activeConversation?.messages[0].turn_state).toBe("cancelled");
    }, DELIVERED);
  } finally {
    connection.disconnect();
    unmount(component);
    setBaseUrl("");
    document.body.innerHTML = "";
  }
}, 5 * DELIVERED.timeout);
