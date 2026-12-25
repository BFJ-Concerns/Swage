// Connection store — owns the WebSocket lifecycle and connection status.
//
// Coordinates between the WebSocket client and other stores. Exposes
// connection status for the UI indicator and manages connect/disconnect
// as the active conversation changes.

import { fromStore, writable } from "svelte/store";

import type { ConnectionStatus, ServerEvent, TurnPrompt } from "../types";
import type { MessageAttachment } from "../protocol/MessageAttachment";
import { createWebSocketClient } from "../api/websocket";
import type { WebSocketClient } from "../api/websocket";

export interface ConnectionStore {
  readonly status: ConnectionStatus;
  readonly errorMessage: string | null;
  connectTo(conversationId: string): void;
  /** Whether this tab is following a live turn through this conversation's client. */
  hasLocalStream(conversationId: string): boolean;
  /** Mark whether a conversation needs its client retained off-screen. */
  setStreamActive?(conversationId: string, active: boolean): void;
  /** Follow incomplete arguments only while the reader has the preview open. */
  watchToolArguments?(conversationId: string, active: boolean): void;
  /** Release the selected client if it is not retained by an active stream. */
  deselect?(): void;
  disconnect(): void;
  /**
   * Send a message on the conversation's socket. `threadId` names the thread
   * the turn runs on; absent, the gateway runs it on the root thread.
   */
  sendMessage(
    conversationId: string,
    prompt: TurnPrompt,
    selectedModelId?: string | null,
    attachments?: MessageAttachment[],
    threadId?: string | null,
    clientId?: string,
  ): void;
  /** Give back, with `reason`, each message still waiting for its connection. */
  takeBackMessages?(conversationId: string, reason: string): void;
  onServerEvent(handler: (event: ServerEvent, conversationId: string) => void): void;
}

export interface ConnectionStoreOptions {
  // Injectable factory for testing — defaults to createWebSocketClient().
  wsClientFactory?: () => WebSocketClient;
  // Called when a dropped or refused connection successfully reconnects. The owner is
  // carried through so an off-screen conversation is reconciled rather than
  // whichever conversation happens to be selected at that moment.
  onReconnect?: (conversationId: string, sentPendingMessages: boolean) => void;
  // Called whenever a connection to a conversation opens, first or again,
  // before any event of that connection is relayed.
  onConnected?: (conversationId: string) => void;
  // Called when a conversation's connection cannot be held here: another
  // view holds it, or it cannot be opened. Whatever was being followed on
  // it goes on unseen until a connection opens.
  onUnavailable?: (conversationId: string) => void;
  // Called when the gateway no longer has a conversation connected to from
  // here: it was deleted.
  onDeleted?: (conversationId: string) => void;
}

export function createConnectionStore(
  options?: ConnectionStoreOptions,
): ConnectionStore {
  // Back the getter API with Svelte stores so connection state changes re-render
  // components that read them after mount.
  const statusStore = writable<ConnectionStatus>("disconnected");
  const errorMessageStore = writable<string | null>(null);

  const statusState = fromStore(statusStore);
  const errorMessageState = fromStore(errorMessageStore);

  const serverEventHandlers: ((event: ServerEvent, conversationId: string) => void)[] = [];
  const clients = new Map<string, WebSocketClient>();
  const statuses = new Map<string, ConnectionStatus>();
  const needsRecovery = new Set<string>();
  const argumentWatchers = new Set<string>();
  const streamingConversations = new Set<string>();
  let selectedConversationId: string | null = null;

  // A conversation keeps its client while it is the one in view, while a
  // turn sent from here runs in it, and while a message sent to it still
  // waits for its connection: that message goes, or comes back, wherever
  // the person has gone since.
  function releaseInactiveClients(): void {
    for (const [conversationId, client] of clients) {
      if (
        conversationId === selectedConversationId || streamingConversations.has(conversationId) ||
        client.hasWaitingFrames()
      ) {
        continue;
      }
      client.disconnect();
      clients.delete(conversationId);
      statuses.delete(conversationId);
      argumentWatchers.delete(conversationId);
    }
  }

  function clientFor(conversationId: string): WebSocketClient {
    const existing = clients.get(conversationId);
    if (existing) return existing;
    const client = (options?.wsClientFactory ?? createWebSocketClient)();
    clients.set(conversationId, client);
    client.onEvent((event) => {
      for (const handler of serverEventHandlers) handler(event, conversationId);
    });
    client.onWaitingOver(releaseInactiveClients);
    client.onMissing(() => {
      if (clients.get(conversationId) === client) options?.onDeleted?.(conversationId);
    });
    client.onStatusChange((newStatus, message, sentPendingMessages) => {
      if (clients.get(conversationId) !== client) return;
      if (newStatus === "reconnecting" || newStatus === "error") needsRecovery.add(conversationId);
      statuses.set(conversationId, newStatus);
      if (newStatus === "connected") {
        if (argumentWatchers.has(conversationId)) {
          client.send({ type: "subscribe", channels: ["tool_arguments"] });
        }
        options?.onConnected?.(conversationId);
      }
      if (newStatus === "connected" && needsRecovery.delete(conversationId)) {
        options?.onReconnect?.(conversationId, sentPendingMessages ?? false);
      }
      if (newStatus === "error") options?.onUnavailable?.(conversationId);
      if (conversationId !== selectedConversationId) return;
      errorMessageStore.set(
        newStatus === "error"
          ? message ?? "Could not open the conversation connection."
          : null,
      );
      statusStore.set(newStatus);
    });
    return client;
  }

  // ---- Public interface --------------------------------------------------------

  return {
    get status(): ConnectionStatus {
      return statusState.current;
    },

    get errorMessage(): string | null {
      return errorMessageState.current;
    },

    connectTo(conversationId: string): void {
      // Clear any stale error from a previous attempt before connecting.
      errorMessageStore.set(null);
      selectedConversationId = conversationId;
      const status = statuses.get(conversationId);
      const existing = clients.get(conversationId);
      if (existing && (status === "connected" || status === "reconnecting")) {
        statusStore.set(status);
        releaseInactiveClients();
        return;
      }
      if (existing && status !== "error" && status !== "disconnected") {
        releaseInactiveClients();
        return;
      }
      statusStore.set("disconnected");
      clientFor(conversationId).connect(conversationId);
      releaseInactiveClients();
    },

    hasLocalStream(conversationId: string): boolean {
      return streamingConversations.has(conversationId);
    },

    setStreamActive(conversationId: string, active: boolean): void {
      if (active) {
        streamingConversations.add(conversationId);
      } else {
        streamingConversations.delete(conversationId);
      }
      releaseInactiveClients();
    },

    watchToolArguments(conversationId: string, active: boolean): void {
      if (argumentWatchers.has(conversationId) === active) return;
      if (active) argumentWatchers.add(conversationId);
      else argumentWatchers.delete(conversationId);
      if (statuses.get(conversationId) === "connected") {
        clients.get(conversationId)?.send({
          type: active ? "subscribe" : "unsubscribe", channels: ["tool_arguments"],
        });
      }
    },

    deselect(): void {
      selectedConversationId = null;
      errorMessageStore.set(null);
      statusStore.set("disconnected");
      releaseInactiveClients();
    },

    disconnect(): void {
      for (const client of clients.values()) client.disconnect();
      clients.clear();
      statuses.clear();
      needsRecovery.clear();
      streamingConversations.clear();
      argumentWatchers.clear();
      selectedConversationId = null;
      errorMessageStore.set(null);
      statusStore.set("disconnected");
    },

    sendMessage(
      conversationId: string,
      prompt: TurnPrompt,
      selectedModelId?: string | null,
      attachments?: MessageAttachment[],
      threadId?: string | null,
      clientId?: string,
    ): void {
      clientFor(conversationId).send({
        type: "send_message",
        content: typeof prompt === "string" ? prompt : prompt.content,
        ...(typeof prompt !== "string" ? { retry_of: prompt.retry_of } : {}),
        ...(clientId ? { client_id: clientId } : {}),
        ...(attachments && attachments.length > 0 ? { attachments } : {}),
        ...(threadId ? { thread_id: threadId } : {}),
        ...(selectedModelId ? { selected_model_id: selectedModelId } : {}),
      });
    },

    takeBackMessages(conversationId: string, reason: string): void {
      clients.get(conversationId)?.takeBackMessages(reason);
    },

    onServerEvent(handler: (event: ServerEvent, conversationId: string) => void): void {
      serverEventHandlers.push(handler);
    },
  };
}
