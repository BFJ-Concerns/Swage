// Shared gateway signals for work surfaces, the library and session lists.
//
// Separate from the conversation socket by necessity: that socket needs a
// conversation id and admits one connection per conversation, while a surface
// changes whenever anyone writes to it and the person watching it may have no
// conversation selected at all. This channel takes no identity, is listen-only,
// and carries signals rather than content — the surface answers a signal by
// reading through the authoritative HTTP path.

import { isKnownServerEventType } from "../types";
import { gatewaySocketUrl } from "./gateway-socket";
import type { ServerEvent } from "../types";

export interface WorkSurfaceChannel {
  onSignal(handler: (event: ServerEvent) => void): void;
  onReconnect(handler: () => void): void;
  close(): void;
}

export interface WorkSurfaceChannelOptions {
  // Overrides the base URL. Defaults to same origin, converting http → ws.
  wsBaseUrl?: string;
  // Refresh the initial snapshot after the server has subscribed.
  notifyOnFirstOpen?: boolean;
}

// Reconnection backoff, matching the conversation socket's shape: a dropped
// signal channel costs the surface its liveness, so it retries indefinitely.
const BACKOFF_BASE_MS = 1_000;
const BACKOFF_MAX_MS = 30_000;
const BACKOFF_FACTOR = 2;

export function createWorkSurfaceChannel(options?: WorkSurfaceChannelOptions) {
  const handlers = new Set<(event: ServerEvent) => void>();
  const reconnectHandlers = new Set<() => void>();

  let ws: WebSocket | null = null;
  let closed = false;
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  let reconnectDelay = BACKOFF_BASE_MS;
  let hasConnected = false;

  function scheduleReconnect(): void {
    if (closed || reconnectTimer !== null) return;
    reconnectTimer = setTimeout(() => {
      reconnectTimer = null;
      connect();
    }, reconnectDelay);
    reconnectDelay = Math.min(reconnectDelay * BACKOFF_FACTOR, BACKOFF_MAX_MS);
  }

  // Each attempt reads the socket's address (with the page token) first; one
  // that close() overtook while it read dials nothing.
  function connect(): void {
    if (closed) return;
    gatewaySocketUrl("/api/work-surface/ws", options?.wsBaseUrl).then(
      (url) => {
        if (!closed) dial(url);
      },
      () => scheduleReconnect(),
    );
  }

  function dial(url: string): void {
    try {
      ws = new WebSocket(url);
    } catch {
      scheduleReconnect();
      return;
    }

    ws.onopen = () => {
      reconnectDelay = BACKOFF_BASE_MS;
      if (hasConnected || options?.notifyOnFirstOpen) {
        for (const handler of reconnectHandlers) handler();
      }
      hasConnected = true;
    };

    ws.onmessage = (event: MessageEvent) => {
      let parsed: unknown;
      try {
        parsed = JSON.parse(event.data as string);
      } catch {
        // A malformed frame is not actionable here: the channel carries only
        // signals, so the next one recovers the surface.
        return;
      }
      if (
        typeof parsed !== "object" ||
        parsed === null ||
        typeof (parsed as { type?: unknown }).type !== "string"
      ) {
        return;
      }
      const type = (parsed as { type: string }).type;
      if (!isKnownServerEventType(type)) return;
      for (const handler of handlers) handler(parsed as ServerEvent);
    };

    ws.onclose = () => {
      ws = null;
      scheduleReconnect();
    };

    ws.onerror = () => {
      // The browser always follows onerror with onclose, which retries.
    };
  }

  connect();

  return {
    onSignal(handler: (event: ServerEvent) => void): () => void {
      handlers.add(handler);
      return () => { handlers.delete(handler); };
    },

    onReconnect(handler: () => void): () => void {
      reconnectHandlers.add(handler);
      return () => { reconnectHandlers.delete(handler); };
    },

    close(): void {
      closed = true;
      if (reconnectTimer !== null) {
        clearTimeout(reconnectTimer);
        reconnectTimer = null;
      }
      ws?.close();
      ws = null;
    },
  };
}

let sharedChannel: ReturnType<typeof createWorkSurfaceChannel> | undefined;
let subscribers = 0;

/** Use the page's signal socket until this consumer closes its subscription. */
export function openSharedWorkSurfaceChannel(): WorkSurfaceChannel {
  const channel = sharedChannel ??= createWorkSurfaceChannel({ notifyOnFirstOpen: true });
  subscribers++;
  const unsubscribe: (() => void)[] = [];
  let closed = false;
  return {
    onSignal(handler) {
      if (!closed) unsubscribe.push(channel.onSignal((event) => handler(event)));
    },
    onReconnect(handler) {
      if (!closed) unsubscribe.push(channel.onReconnect(() => handler()));
    },
    close() {
      if (closed) return;
      closed = true;
      for (const stop of unsubscribe) stop();
      unsubscribe.length = 0;
      if (--subscribers === 0) {
        channel.close();
        sharedChannel = undefined;
      }
    },
  };
}
