// What is typed for the logins agents ask for, and for one being added in a
// conversation, until it is stored. It is held by the page and not by the box
// it is typed in, so that it is there again after the person has looked at
// another conversation or at Settings. It is written nowhere: a reload clears
// it.
import { draftFor, type LoginDraft } from "./logins";
import type { LoginRequest } from "./protocol/LoginRequest";

export interface KeptDraft {
  draft: LoginDraft;
  /** The request it answers; null for a login nobody asked for. */
  request: LoginRequest | null;
  /** Whether the agent has asked for something else since it was typed. */
  askedAnew: boolean;
}

/** By the request's id, or by the conversation's for a login nobody asked for. */
export const loginDrafts = $state<Record<string, KeptDraft>>({});

export function keepLoginDraft(key: string, request: LoginRequest | null, draft: LoginDraft | null): void {
  if (draft) loginDrafts[key] = { draft, request, askedAnew: loginDrafts[key]?.askedAnew ?? false };
  else delete loginDrafts[key];
}

/** The request an agent has made in place of `gone`, which it does by asking again under the same name. */
export function replacementFor<T extends LoginRequest>(gone: LoginRequest, requests: readonly T[]): T | undefined {
  const name = gone.name.trim().toLowerCase();
  return requests.find((now) => now.id !== gone.id && now.session_id === gone.session_id
    && now.agent_id === gone.agent_id && now.name.trim().toLowerCase() === name);
}

/** What was typed for one request, for the one made in its place: a field the person left alone follows the agent. */
function carriedOver(draft: LoginDraft, gone: LoginRequest, now: LoginRequest): LoginDraft {
  const before = draftFor(gone);
  const after = draftFor(now);
  const follow = (field: "kind" | "username" | "address" | "purpose") =>
    draft[field] === before[field] ? after[field] : draft[field];
  return { ...draft, kind: follow("kind"), username: follow("username"), address: follow("address"), purpose: follow("purpose") };
}

/**
 * Bring what is typed into line with `requests`, a fresh reading of those
 * waiting in `sessionId`, or in every conversation for null. What was typed
 * for a request made anew goes with it, and what was typed for one settled
 * otherwise is dropped, unless its form is among those `open`.
 */
export function followLoginRequests(requests: readonly LoginRequest[], sessionId: string | null, open: readonly string[]): void {
  for (const [id, kept] of Object.entries(loginDrafts)) {
    const gone = kept.request;
    if (!gone || (sessionId !== null && gone.session_id !== sessionId) || requests.some((request) => request.id === id)) continue;
    const now = replacementFor(gone, requests);
    if (now && !(now.id in loginDrafts)) {
      loginDrafts[now.id] = {
        draft: carriedOver(kept.draft, gone, now),
        request: now,
        askedAnew: kept.askedAnew || now.material_kind !== gone.material_kind
          || (now.username ?? null) !== (gone.username ?? null) || (now.site ?? null) !== (gone.site ?? null),
      };
    }
    if (now || !open.includes(id)) delete loginDrafts[id];
  }
}
