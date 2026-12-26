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
//
// A frame sent before the gateway has said so waits here and is written
// once, to the socket that is admitted: never to one that may yet be
// refused or lost, so nothing is sent twice. A frame that cannot be sent is
// reported with the reason, and a message's report names the message, so
// that what the person wrote can be given back to them.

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
/**
 * `writtenMessages` names, by the client id each was sent with, the messages
 * that had waited for this connection and were written to it as it was
 * admitted.
 */
export type StatusChangeHandler = (
  status: ConnectionStatus,
  message?: string,
  writtenMessages?: string[],
) => void;

export interface WebSocketClient {
  /**
   * Open `conversationId`, or ask for it afresh. What waits to be sent to
   * the same conversation goes on waiting.
   */
  connect(conversationId: string): void;
  /**
   * Send `event`. True where it was written to the connection now; false
   * where it waits for one, or was reported unsent.
   */
  send(event: ClientEvent): boolean;
  /**
   * Give back every message still waiting for the connection, with `reason`,
   * so that none of them is sent.
   */
  takeBackMessages(reason: string): void;
  /** Close the connection, giving back first whatever waited to be sent. */
  disconnect(): void;
  onEvent(handler: ServerEventHandler): void;
  onStatusChange(handler: StatusChangeHandler): void;
  /** Whether something sent here still waits for the connection. */
  hasWaitingFrames(): boolean;
  /**
   * Hear when the last of what waited has been sent or given back, so
   * that a connection kept only for it can be let go.
   */
  onWaitingOver(handler: () => void): void;
  /**
   * Hear that the gateway no longer has the conversation, which this client
   * had been asked to open: it was deleted, and nothing dials for it again.
   * Said after whatever waited to be sent has been given back.
   */
  onMissing(handler: () => void): void;
}

export interface WebSocketClientOptions {
  // Overrides the base URL for WebSocket connections. Defaults to same origin,
  // converting http → ws and https → wss from window.location. Pass an
  // explicit value in tests or non-standard deployments.
  wsBaseUrl?: string;
  // The open page this client connects from. The gateway names it as the
  // holder of the conversation, so that another of the person's tabs can tell
  // whether what this one sent may still be on its way.
  view?: string;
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

// The gateway refuses a view only once the holder has answered it, and a
// holder that has just gone can have an answer still on its way. So one
// refusal does not yet say that another view is there: the view asks again
// soon, and takes a second refusal running as the fact. From then it dials
// at the longer interval until the holder goes. It dials only while its
// page is in sight: the holder's own redial after a dropped connection is
// then not raced by a page nobody is looking at, which would take the
// conversation from the one in use.
const REFUSED_FIRST_REDIAL_MS = 1_000;
const REFUSED_REDIAL_MS = 5_000;
const REFUSALS_THAT_SHOW_A_HOLDER = 2;

// How long a frame waits for the connection before it is reported unsent.
// Long enough for the gateway to let go of a holder whose connection died
// without closing (ten seconds by default) and for a gateway that is
// restarting to come back, at the fourth redial.
const SEND_WAIT_MS = 20_000;

const HELD_ELSEWHERE = "This conversation is open in another tab. It opens here once that tab closes.";
const NOT_SENT_HELD_ELSEWHERE =
  "Your message was not sent, because this conversation is open in another tab. Send it from that tab, or close that tab and send it again here.";
const NOT_SENT_NO_CONNECTION =
  "Your message was not sent, because this page could not connect to the gateway. Send it again once the page has reconnected.";
const NOT_SENT_NOT_OPEN = "Your message was not sent, because this conversation is not open here.";

// The channels the conversation surface draws inline: tools for call cards,
// retry for provider retry chips.
const VIEW_CHANNELS = { channels: "tools,retry" } satisfies ConversationSocketQuery;

// ---------------------------------------------------------------------------
// Factory
// ---------------------------------------------------------------------------

export function createWebSocketClient(
  options?: WebSocketClientOptions,
): WebSocketClient {
  const query: Record<string, string> = options?.view
    ? { ...VIEW_CHANNELS, view: options.view } satisfies ConversationSocketQuery
    : VIEW_CHANNELS;
  let ws: WebSocket | null = null;
  let conversationId: string | null = null;

  const eventHandlers: ServerEventHandler[] = [];
  const statusHandlers: StatusChangeHandler[] = [];
  const waitingOverHandlers: (() => void)[] = [];
  const missingHandlers: (() => void)[] = [];

  let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  let reconnectDelay = BACKOFF_BASE_MS;
  // Refusals in a row since the view last held, or first asked for, the
  // conversation.
  let refusals = 0;
  // Why the conversation cannot be opened at all, once the gateway has
  // said so: nothing dials again until connect().
  let cannotOpen: string | null = null;
  // Ends the wait of a refused view for its page to come into sight.
  let stopSightWatch: (() => void) | null = null;

  // The watch on the attached socket's silence: when it last carried a
  // frame, and the timer that asks whether that is too long ago.
  let lastHeardAt = 0;
  let silenceTimer: ReturnType<typeof setTimeout> | null = null;

  // Frames waiting for the gateway to admit a socket, each with the timer
  // that ends its wait. None has been written to any socket.
  // connect()/disconnect() drop them so they cannot cross conversations.
  let waitingFrames: { frame: ClientEvent; giveUp: ReturnType<typeof setTimeout> }[] = [];
  let ownershipConfirmed = false;
  // Each attempt reads the socket's address (with the page token) before it
  // dials. An attempt a later connect() or disconnect() has replaced drops
  // the address it read.
  let attempt = 0;

  // ---- Helpers ----------------------------------------------------------------

  function emitStatus(status: ConnectionStatus, message?: string, writtenMessages?: string[]): void {
    for (const handler of statusHandlers) handler(status, message, writtenMessages);
  }

  // Reports a frame that was never sent. A message's report is the one the
  // gateway makes of a message it would not take, so the page treats both
  // alike: the person gets back what they wrote, with the reason.
  function reportUnsent(frame: ClientEvent, messageReason: string): void {
    const report: ServerEvent = frame.type === "send_message"
      ? { type: "message_refused", client_id: frame.client_id ?? null, code: "not_connected", message: messageReason }
      : { type: "error", code: "frame_not_sent", message: "Not connected to the conversation — the action was not sent." };
    for (const handler of eventHandlers) handler(report);
  }

  // Every frame that waits ends in one of two ways: it is written once to
  // an admitted socket, or it is reported unsent. Whoever takes the frames
  // owes each of them one or the other.
  function takeWaitingFrames(): ClientEvent[] {
    const waiting = waitingFrames;
    waitingFrames = [];
    return waiting.map(({ frame, giveUp }) => {
      clearTimeout(giveUp);
      return frame;
    });
  }

  function giveBackWaitingFrames(messageReason: string): void {
    for (const frame of takeWaitingFrames()) reportUnsent(frame, messageReason);
  }

  function waitingOver(): void {
    if (waitingFrames.length > 0) return;
    for (const handler of waitingOverHandlers) handler();
  }

  function waitForConnection(frame: ClientEvent): void {
    const waiting = {
      frame,
      giveUp: setTimeout(() => {
        waitingFrames = waitingFrames.filter((entry) => entry !== waiting);
        reportUnsent(frame, NOT_SENT_NO_CONNECTION);
        waitingOver();
      }, SEND_WAIT_MS),
    };
    waitingFrames.push(waiting);
  }

  // Says the conversation cannot be had on this connection, giving back
  // first what waited for it. The page so hears of an unsent message while
  // it still knows it as a message, and not, the status having come first,
  // as a turn whose ending it must look for in the record. Says nothing
  // once a handler has connected or disconnected.
  function giveUpWaiting(statusMessage: string, messageReason: string): void {
    const standing = attempt;
    const waited = waitingFrames.length > 0;
    giveBackWaitingFrames(messageReason);
    if (attempt === standing) emitStatus("error", statusMessage);
    if (waited && attempt === standing) waitingOver();
  }

  function shownHeldElsewhere(): boolean {
    return refusals >= REFUSALS_THAT_SHOW_A_HOLDER;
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
    gatewaySocketUrl(`/api/conversations/${openingConversationId}/ws`, options?.wsBaseUrl, query).then(
      (url) => {
        if (thisAttempt !== attempt) return;
        openSocket(url, openingConversationId);
      },
      () => {
        // No address to dial — the gateway is down or this page is not
        // paired: the same as a socket that failed to open.
        if (thisAttempt !== attempt) return;
        emitStatus("reconnecting");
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
    };

    socket.onmessage = (event: MessageEvent) => {
      if (ws !== socket) return;
      lastHeardAt = Date.now();
      try {
        const parsed = parseServerEventFrame(JSON.parse(event.data as string));
        if (parsed.type === "error" && parsed.code === "already_connected") {
          refusals += 1;
          const refused = attempt;
          ws = null;
          socket.close(1000, "connection refused");
          if (shownHeldElsewhere()) {
            giveUpWaiting(HELD_ELSEWHERE, NOT_SENT_HELD_ELSEWHERE);
          } else {
            emitStatus("reconnecting");
          }
          // Ownership refusal describes this connection, not the running
          // turn. The holder may go at any time: keep asking, unless what
          // was just told of the refusal has connected or disconnected.
          if (attempt !== refused) return;
          dialAfter(shownHeldElsewhere() ? REFUSED_REDIAL_MS : REFUSED_FIRST_REDIAL_MS, dialOnceInSight);
          return;
        }
        if (parsed.type === "heartbeat") {
          socket.send(JSON.stringify({ type: "heartbeat" } satisfies ClientEvent));
          return;
        }
        if (parsed.type === "attached") watchSilence(socket, parsed.silence_limit_ms);
        if (!ownershipConfirmed) {
          // A refused connection sends only already_connected and closes.
          // Any other frame comes from an admitted one, whose first is
          // `attached`.
          ownershipConfirmed = true;
          refusals = 0;
          // What waited for the connection goes now, once, on the socket
          // the gateway has admitted.
          const frames = takeWaitingFrames();
          for (const frame of frames) socket.send(JSON.stringify(frame));
          emitStatus("connected", undefined, frames.flatMap((frame) =>
            frame.type === "send_message" && frame.client_id ? [frame.client_id] : []));
          if (ws !== socket) return;
          if (frames.length > 0) waitingOver();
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
      // What was waiting for this socket to be admitted was never written
      // to it, and goes on waiting for the next.
      emitStatus("reconnecting");
      if (!opened) {
        // Browsers hide the HTTP upgrade response. Ask the detail endpoint
        // whether this conversation can still be opened; network/server
        // failures remain retryable, while a missing or invalid id does not.
        try {
          await getConversation(openingConversationId);
        } catch (error) {
          if (ws !== socket) return;
          if (error instanceof ApiError && (error.status === 404 || error.status === 422)) {
            ws = null;
            const standing = attempt;
            cannotOpen = `Could not open the conversation: ${error.message}`;
            giveUpWaiting(cannotOpen, `Your message was not sent. ${cannotOpen}`);
            // An id the gateway cannot read never named a conversation; one
            // it reads and does not have named one that has been deleted.
            if (error.status === 404 && attempt === standing) {
              for (const handler of missingHandlers) handler();
            }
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

      // Asking again for the same conversation, as Reconnect does, leaves
      // what waits for it waiting. Nothing waits across conversations.
      if (id !== conversationId) giveBackWaitingFrames(NOT_SENT_NOT_OPEN);
      conversationId = id;
      reconnectDelay = BACKOFF_BASE_MS;
      refusals = 0;
      cannotOpen = null;
      stopSilenceWatch();
      attemptConnect();
    },

    send(event: ClientEvent): boolean {
      // Callers should not need to track the connection themselves: an
      // admitted socket sends now, and while a connection is being made
      // the frame waits for it. Only where none is being made is the frame
      // reported unsent at once.
      if (ws !== null && ws.readyState === WebSocket.OPEN && ownershipConfirmed) {
        ws.send(JSON.stringify(event));
        return true;
      }
      if (conversationId === null) {
        reportUnsent(event, NOT_SENT_NOT_OPEN);
        return false;
      }
      if (cannotOpen !== null) {
        reportUnsent(event, `Your message was not sent. ${cannotOpen}`);
        return false;
      }
      waitForConnection(event);
      // The person is acting now: a dial that was waiting its turn goes at
      // once, and its outcome settles what waits.
      if (reconnectTimer !== null || stopSightWatch !== null) {
        stopWaitingToDial();
        attemptConnect();
      }
      return false;
    },

    takeBackMessages(reason: string): void {
      const messages = waitingFrames.filter(({ frame }) => frame.type === "send_message");
      if (messages.length === 0) return;
      waitingFrames = waitingFrames.filter((entry) => !messages.includes(entry));
      for (const { frame, giveUp } of messages) {
        clearTimeout(giveUp);
        reportUnsent(frame, reason);
      }
      waitingOver();
    },

    disconnect(): void {
      giveBackWaitingFrames(NOT_SENT_NOT_OPEN);
      attempt += 1;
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

    hasWaitingFrames(): boolean {
      return waitingFrames.length > 0;
    },

    onWaitingOver(handler: () => void): void {
      waitingOverHandlers.push(handler);
    },

    onMissing(handler: () => void): void {
      missingHandlers.push(handler);
    },
  };
}
