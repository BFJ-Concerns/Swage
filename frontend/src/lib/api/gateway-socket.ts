// The address of a WebSocket on the gateway, for the page to open.
//
// The gateway serves a WebSocket to a page it can tell is its own, and what
// tells it is the page token: a value the gateway makes anew each time it
// starts and answers only to a page of its own origin. Every socket the
// page opens goes to an address from gatewaySocketUrl, which reads the
// token and carries it in the query.
//
// The token is read afresh for each address and kept nowhere, so a page
// that outlives a gateway restart reconnects with the new run's token. A
// socket client therefore asks for the address again on every attempt,
// reconnects included. When the token cannot be read — the gateway is down,
// or this client is not paired — the promise rejects, and the client treats
// that as it treats a socket that failed to open.

import { getPageToken } from "../protocol/client";
import type { PageTokenQuery } from "../protocol/PageTokenQuery";

// The page's own origin as a WebSocket address: ws for http, wss for https.
function pageSocketBase(): string {
  const protocol = window.location.protocol === "https:" ? "wss:" : "ws:";
  return `${protocol}//${window.location.host}`;
}

/**
 * The address of the gateway WebSocket at `path` (`/api/…/ws`), carrying the
 * page token beside whatever else `query` asks of that socket. `wsBaseUrl`
 * replaces the page's own origin, for tests and for a gateway reached at
 * another address.
 */
export async function gatewaySocketUrl(
  path: string,
  wsBaseUrl?: string,
  query: Record<string, string> = {},
): Promise<string> {
  const { page_token } = await getPageToken();
  const admission: PageTokenQuery = { page_token };
  return `${wsBaseUrl ?? pageSocketBase()}${path}?${new URLSearchParams({ ...query, ...admission })}`;
}
