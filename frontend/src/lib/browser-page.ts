// Pages of the gateway's browser that the person uses themselves: where each
// is in the address bar, and how a session's page is taken.
import { ApiError } from "./api/error";
import * as generated from "./protocol/client";

/** The address of a page the person has open. */
export function browserPagePath(pageId: string): string {
  return `/browser/${encodeURIComponent(pageId)}`;
}

/** The address of the form that opens a page: for a session, and with the website filled in, where they are given. */
export function newBrowserPagePath(sessionId?: string | null, website?: string | null): string {
  const query = new URLSearchParams();
  if (sessionId) query.set("session", sessionId);
  if (website) query.set("website", website);
  return query.size === 0 ? "/browser" : `/browser?${query}`;
}

/**
 * Take the page a session's agent has open, and give the address it is at.
 * Where the agent has none, that is the address of the form that opens one.
 */
export async function takeSessionPage(sessionId: string, website?: string | null): Promise<string> {
  try {
    return browserPagePath((await generated.openBrowserPage({ session_id: sessionId })).id);
  } catch (error) {
    if (error instanceof ApiError && error.is("validation_error")) return newBrowserPagePath(sessionId, website);
    throw error;
  }
}
