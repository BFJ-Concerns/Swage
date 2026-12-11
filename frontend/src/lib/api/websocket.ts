// WebSocket client for real-time conversation streaming.
//
// Manages the WebSocket lifecycle for a single conversation: connect,
// send client events, dispatch server events to callbacks, and handle
// reconnection with exponential backoff.
//
// The client is a view of the conversation socket's contract
// (`swage-protocol`, `client/websocket.rs`). It is connected once the gateway
// says it holds the conversation (`attached`), not when the socket opens: a
// refused socket opens too. It names its channels in the socket's address,
// so a turn already running is replayed with them. It answers each
// `heartbeat` at once, and takes a socket that has carried nothing for the
// silence limit `attached` declared as dead, dialling again. A view refused
// because another holds the conversation goes on dialling until it is
// admitted.

import {
  isKnownServerEventType,
  type ClientEvent,
  type ConnectionStatus,
  type KnownServerEvent,
  type ServerEvent,
} from "../types";

import type { ConversationSocketQuery } from "../protocol/ConversationSocketQuery";

import { getConversation } from "./conversations";
import { gatewaySocketUrl } from "./gateway-socket";
import { ApiError } from "./error";

export type ServerEventHandler = (event: ServerEvent) => void;
export type StatusChangeHandler = (
  status: ConnectionStatus,
  message?: string,
  sentPendingMessages?: boolean,
) => void;

export interface WebSocketClient {
  connect(conversationId: string): void;
  send(event: ClientEvent): void;
  disconnect(): void;
  onEvent(handler: ServerEventHandler): void;
  onStatusChange(handler: StatusChangeHandler): void;
}

export interface WebSocketClientOptions {
  // Overrides the base URL for WebSocket connections. Defaults to same origin,
  // converting http → ws and https → wss from window.location. Pass an
  // explicit value in tests or non-standard deployments.
  wsBaseUrl?: string;
}

function isObjectRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function parseServerEventFrame(raw: unknown): ServerEvent {
  if (!isObjectRecord(raw) || typeof raw.type !== "string") {
    throw new Error("missing event type");
  }

  if (isKnownServerEventType(raw.type)) {
    return raw as KnownServerEvent;
  }

  return {
    type: "unknown",
    event_type: raw.type,
    payload: raw,
  };
}

// ---------------------------------------------------------------------------
// Reconnection backoff constants
// ---------------------------------------------------------------------------

// Initial delay before the first reconnect attempt (ms).
const BACKOFF_BASE_MS = 1_000;

// Ceiling: delay will never exceed this value regardless of attempt count.
const BACKOFF_MAX_MS = 30_000;

// Each failed reconnect multiplies the delay by this factor.
const BACKOFF_FACTOR = 2;

// A connection that stayed open this long was not one drop of a flapping
// connection: the next drop is retried from the base delay.
const STEADY_CONNECTION_MS = BACKOFF_MAX_MS;

// A view refused because another holds the conversation dials again soon,
// for a holder that was already closing (the page this one replaced on a
// refresh), and then at this interval until the holder goes. It dials only
// while its page is in sight: the holder's own redial after a dropped
// connection is then not raced by a page nobody is looking at, which would
// take the conversation from the one in use.
const REFUSED_FIRST_REDIAL_MS = 1_000;
const REFUSED_REDIAL_MS = 5_000;

// The channels the conversation surface draws inline: tools for call cards,
// retry for provider retry chips.
const VIEW_CHANNELS = { channels: "tools,retry" } satisfies ConversationSocketQuery;

// ---------------------------------------------------------------------------
// Factory
// ---------------------------------------------------------------------------

export function createWebSocketClient(
  options?: WebSocketClientOptions,
): WebSocketClient {
  let ws: WebSocket | null = null;
  let conversationId: string | null = null;

  const eventHandlers: ServerEventHandler[] = [];
  const statusHandlers: StatusChangeHandler[] = [];

  let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  let reconnectDelay = BACKOFF_BASE_MS;
  let refusedRedialDelay = REFUSED_FIRST_REDIAL_MS;
  // Ends the wait of a refused view for its page to come into sight.
  let stopSightWatch: (() => void) | null = null;

  // The watch on the attached socket's silence: when it last carried a
  // frame, and the timer that asks whether that is too long ago.
  let lastHeardAt = 0;
  let silenceTimer: ReturnType<typeof setTimeout> | null = null;

  // Frames queued during opening are sent on upgrade, then retained until a
  // server event confirms admission. A refused socket upgrades too, but never
  // reads client frames. Retention lets refusal report their delivery failure.
  // connect()/disconnect() clear them so they cannot cross conversations.
  let pendingFrames: ClientEvent[] = [];
  let ownershipConfirmed = false;
  // Each attempt reads the socket's address (with the page token) before it
  // dials. An attempt a later connect() or disconnect() has replaced drops
  // the address it read, and a send() while the address is read queues as
  // for a connecting socket.
  let attempt = 0;
  let readingAddress = false;

  // ---- Helpers ----------------------------------------------------------------

  function emitStatus(status: ConnectionStatus, message?: string, sentPendingMessages?: boolean): void {
    for (const handler of statusHandlers) handler(status, message, sentPendingMessages);
  }

  function emitDeliveryFailure(frame: ClientEvent): void {
    const deliveryError: ServerEvent = {
      type: "error",
      code: frame.type === "send_message" ? "not_connected" : "frame_not_sent",
      message: frame.type === "send_message"
        ? "Not connected to the conversation — the message was not sent."
        : "Not connected to the conversation — the action was not sent.",
      ...(frame.type === "send_message" && frame.client_id ? { deliveryClientId: frame.client_id } : {}),
    };
    for (const handler of eventHandlers) handler(deliveryError);
  }

  function takePendingFrames(): ClientEvent[] {
    const frames = pendingFrames;
    pendingFrames = [];
    return frames;
  }

  function stopWaitingToDial(): void {
    if (reconnectTimer !== null) clearTimeout(reconnectTimer);
    reconnectTimer = null;
    stopSightWatch?.();
    stopSightWatch = null;
  }

  function dialAfter(delay: number, dial: () => void = attemptConnect): void {
    stopWaitingToDial();
    reconnectTimer = setTimeout(() => {
      reconnectTimer = null;
      dial();
    }, delay);
  }

  function pageInSight(): boolean {
    return typeof document === "undefined" || document.visibilityState === "visible";
  }

  // The dial of a refused view: now where its page is in sight, else as
  // soon as it comes into sight.
  function dialOnceInSight(): void {
    if (pageInSight()) {
      attemptConnect();
      return;
    }
    const onChange = (): void => {
      if (!pageInSight()) return;
      stopWaitingToDial();
      attemptConnect();
    };
    document.addEventListener("visibilitychange", onChange);
    stopSightWatch = () => document.removeEventListener("visibilitychange", onChange);
  }

  function scheduleReconnect(): void {
    dialAfter(reconnectDelay);
    // Grow delay for the next attempt, capped at the ceiling.
    reconnectDelay = Math.min(reconnectDelay * BACKOFF_FACTOR, BACKOFF_MAX_MS);
  }

  function stopSilenceWatch(): void {
    if (silenceTimer !== null) clearTimeout(silenceTimer);
    silenceTimer = null;
  }

  // Takes `socket` for dead once it has carried nothing for `limit`: the
  // gateway sends a heartbeat well inside that, so a socket this quiet is
  // open in name only and will never say so itself.
  function watchSilence(socket: WebSocket, limit: number): void {
    stopSilenceWatch();
    const check = (): void => {
      silenceTimer = null;
      if (ws !== socket) return;
      const quiet = Date.now() - lastHeardAt;
      if (quiet < limit) {
        silenceTimer = setTimeout(check, limit - quiet);
        return;
      }
      // The gateway has already let this view's hold go, so a new socket is
      // admitted at once. The dead one is closed without waiting to hear it.
      ws = null;
      socket.close(1000, "gateway silent");
      emitStatus("reconnecting");
      attemptConnect();
    };
    silenceTimer = setTimeout(check, limit);
  }

  function attemptConnect(): void {
    if (!conversationId) return;

    ownershipConfirmed = false;
    const thisAttempt = ++attempt;
    const openingConversationId = conversationId;
    readingAddress = true;
    gatewaySocketUrl(`/api/conversations/${openingConversationId}/ws`, options?.wsBaseUrl, VIEW_CHANNELS).then(
      (url) => {
        if (thisAttempt !== attempt) return;
        readingAddress = false;
        openSocket(url, openingConversationId);
      },
      () => {
        // No address to dial — the gateway is down or this page is not
        // paired: the same as a socket that failed to open.
        if (thisAttempt !== attempt) return;
        readingAddress = false;
        const frames = takePendingFrames();
        emitStatus("reconnecting");
        frames.forEach(emitDeliveryFailure);
        if (thisAttempt === attempt) scheduleReconnect();
      },
    );
  }

  function openSocket(url: string, openingConversationId: string): void {
    const socket = new WebSocket(url);
    let opened = false;
    let openedAt = 0;
    ws = socket;

    socket.onopen = () => {
      if (ws !== socket) return;
      opened = true;
      // The delay is not reset here: a connection that opens and drops again
      // (a flapping connection) backs off progressively and does not return
      // to the base rate at every recovery. It resets when this connection
      // closes after holding steady, or on an explicit connect().
      openedAt = Date.now();
      // Deliver anything queued while the handshake was in flight. The
      // gateway reads it only if it admits this socket.
      for (const frame of pendingFrames) socket.send(JSON.stringify(frame));
    };

    socket.onmessage = (event: MessageEvent) => {
      if (ws !== socket) return;
      lastHeardAt = Date.now();
      try {
        const parsed = parseServerEventFrame(JSON.parse(event.data as string));
        if (parsed.type === "error" && parsed.code === "already_connected") {
          const frames = takePendingFrames();
          const refused = attempt;
          ws = null;
          socket.close(1000, "connection refused");
          emitStatus("error", "This conversation is open in another tab. It opens here once that tab closes.");
          frames.forEach(emitDeliveryFailure);
          // Ownership refusal describes this connection, not the running
          // turn. The holder may go at any time: keep asking, unless what
          // was just told of the refusal has connected or disconnected.
          if (attempt !== refused) return;
          dialAfter(refusedRedialDelay, dialOnceInSight);
          refusedRedialDelay = REFUSED_REDIAL_MS;
          return;
        }
        if (parsed.type === "heartbeat") {
          socket.send(JSON.stringify({ type: "heartbeat" } satisfies ClientEvent));
          return;
        }
        if (!ownershipConfirmed) {
          // A refused connection sends only already_connected and closes.
          // Any other frame comes from an admitted one, whose first is
          // `attached`.
          ownershipConfirmed = true;
          refusedRedialDelay = REFUSED_FIRST_REDIAL_MS;
          const sentMessages = takePendingFrames().some((frame) => frame.type === "send_message");
          if (parsed.type === "attached") watchSilence(socket, parsed.silence_limit_ms);
          emitStatus("connected", undefined, sentMessages);
          if (ws !== socket) return;
        }
        for (const handler of eventHandlers)
          handler(parsed);
      } catch {
        const frameError: ServerEvent = {
          type: "error",
          code: "invalid_frame",
          message: "Received a malformed WebSocket frame from the gateway.",
        };
        for (const handler of eventHandlers) handler(frameError);
      }
    };

    socket.onerror = () => {
      // The browser always follows onerror with onclose. Status update
      // happens there so we don't double-emit.
    };

    socket.onclose = async () => {
      // A replaced socket can close after its successor has opened. It no
      // longer owns this client's status or reconnect timer.
      if (ws !== socket) return;
      stopSilenceWatch();
      // After the upgrade the gateway may already have read these frames.
      // Reconnect to recover their state without reporting failure or resending.
      const frames = takePendingFrames();
      emitStatus("reconnecting");
      if (!opened) {
        frames.forEach(emitDeliveryFailure);
        if (ws !== socket) return;
        // Browsers hide the HTTP upgrade response. Ask the detail endpoint
        // whether this conversation can still be opened; network/server
        // failures remain retryable, while a missing or invalid id does not.
        try {
          await getConversation(openingConversationId);
        } catch (error) {
          if (ws !== socket) return;
          if (error instanceof ApiError && (error.status === 404 || error.status === 422)) {
            ws = null;
            emitStatus("error", `Could not open the conversation: ${error.message}`);
            return;
          }
        }
        if (ws !== socket) return;
      } else if (Date.now() - openedAt >= STEADY_CONNECTION_MS) {
        reconnectDelay = BACKOFF_BASE_MS;
      }
      scheduleReconnect();
    };
  }

  // ---- Public interface -------------------------------------------------------

  return {
    connect(id: string): void {
      // Cancel any pending reconnect so we don't create a spurious socket
      // after the explicit connect.
      stopWaitingToDial();

      // Close any existing socket without triggering the reconnect path.
      if (ws !== null) {
        const previous = ws;
        ws = null;
        previous.close(1000, "switching conversation");
      }

      conversationId = id;
      reconnectDelay = BACKOFF_BASE_MS;
      refusedRedialDelay = REFUSED_FIRST_REDIAL_MS;
      pendingFrames = [];
      stopSilenceWatch();
      attemptConnect();
    },

    send(event: ClientEvent): void {
      // Callers should not need to track readyState themselves: an open
      // socket sends now, a connecting one queues for the open flush, and
      // anything else reports which send failed.
      if (ws !== null && ws.readyState === WebSocket.OPEN) {
        if (!ownershipConfirmed) pendingFrames.push(event);
        ws.send(JSON.stringify(event));
        return;
      }
      if (readingAddress || (ws !== null && ws.readyState === WebSocket.CONNECTING)) {
        pendingFrames.push(event);
        return;
      }
      emitDeliveryFailure(event);
    },

    disconnect(): void {
      pendingFrames = [];
      attempt += 1;
      readingAddress = false;
      stopSilenceWatch();
      stopWaitingToDial();

      if (ws !== null) {
        const previous = ws;
        ws = null;
        previous.close(1000, "client disconnect");
      }

      conversationId = null;
      emitStatus("disconnected");
    },

    onEvent(handler: ServerEventHandler): void {
      eventHandlers.push(handler);
    },

    onStatusChange(handler: StatusChangeHandler): void {
      statusHandlers.push(handler);
    },
  };
}
