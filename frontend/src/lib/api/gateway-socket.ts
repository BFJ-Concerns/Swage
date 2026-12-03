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

import { getPageToken, issueOperatorSocketTicket } from "../protocol/client";
import type { PageTokenQuery } from "../protocol/PageTokenQuery";
import { operatorProof } from "./operator-proof";

// The page's own origin as a WebSocket address: ws for http, wss for https.
function pageSocketBase(): string {
  const protocol = window.location.protocol === "https:" ? "wss:" : "ws:";
  return `${protocol}//${window.location.host}`;
}

/**
 * The address of the gateway WebSocket at `path` (`/api/…/ws`), carrying the
 * page token. `wsBaseUrl` replaces the page's own origin, for tests and for
 * a gateway reached at another address.
 */
export async function gatewaySocketUrl(path: string, wsBaseUrl?: string): Promise<string> {
  const { page_token } = await getPageToken();
  const query: PageTokenQuery = { page_token };
  return `${wsBaseUrl ?? pageSocketBase()}${path}?${new URLSearchParams(query)}`;
}


export async function gatewayConversationSocket(
  id: string,
  wsBaseUrl?: string,
): Promise<{ url: string; protocols?: string[] }> {
  const url = await gatewaySocketUrl(`/api/conversations/${id}/ws`, wsBaseUrl);
  const target = new URL(url);
  target.protocol = target.protocol === "wss:" ? "https:" : "http:";
  if (target.origin !== window.location.origin || !await operatorProof()) return { url };
  const ticket = await issueOperatorSocketTicket(id);
  return { url, protocols: ["swage", ticket.protocol] };
}
