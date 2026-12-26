// A stored login as the page shows it and as a person enters one, wherever
// that is: on the Logins page of Settings, and in the box a conversation
// shows.
import { createSeparateLogin, fetchScheduleRuns, listSchedules } from "./api/operator";
import { runUnsettled } from "./one-shot-runs";
import { listLoginRequests } from "./protocol/client";
import type { ChangeSecretRequest } from "./protocol/ChangeSecretRequest";
import type { CreateSecretRequest } from "./protocol/CreateSecretRequest";
import type { KeptUntil } from "./protocol/KeptUntil";
import type { LoginDetails } from "./protocol/LoginDetails";
import type { LoginRequest } from "./protocol/LoginRequest";
import type { Schedule } from "./protocol/Schedule";
import type { SecretRemovalResponse } from "./protocol/SecretRemovalResponse";
import type { SecretResponse } from "./protocol/SecretResponse";
import type { StoreRequestedLoginRequest } from "./protocol/StoreRequestedLoginRequest";
import { websiteOf } from "./website-address";

/** The kinds of login a person can enter, as each is called, with what its value is. */
export const LOGIN_KINDS: Readonly<Record<string, { label: string; value: string; hint?: string }>> = {
  password: { label: "Password", value: "Password" },
  token: { label: "Token or API key", value: "Token or key" },
  totp_secret: {
    label: "One-time codes",
    value: "Setup key",
    hint: "The key the site shows beside the square code you would scan. Swage works out each code from it.",
  },
  ssh_key: { label: "SSH key", value: "Private key" },
};

export function kindWords(kind: string): string {
  return LOGIN_KINDS[kind]?.label ?? kind;
}

/** An agent a login can be given to. */
export interface LoginAgent {
  id: string;
  display_name: string;
}

/** How long a login is kept, as the form offers it. */
export type LoginEnd = "removed" | "date" | KeptUntil["kind"];

/** A login as somebody is entering or changing it. */
export interface LoginDraft {
  name: string;
  kind: string;
  value: string;
  username: string;
  purpose: string;
  /** The address of the one website it is typed on; empty for a login programs may fetch too. */
  address: string;
  anyAgent: boolean;
  agents: string[];
  waitsForYes: boolean;
  end: LoginEnd;
  /** The last day it is kept, as a date input writes one. */
  lastDay: string;
  /** The moment it ends as stored, which stands until another day is chosen. */
  endsAt: string | null;
  sessionId: string | null;
  scheduleId: string;
}

export function emptyDraft(over: Partial<LoginDraft> = {}): LoginDraft {
  return {
    name: "", kind: "password", value: "", username: "", purpose: "", address: "",
    anyAgent: true, agents: [], waitsForYes: false,
    end: "removed", lastDay: "", endsAt: null, sessionId: null, scheduleId: "",
    ...over,
  };
}

/** What an agent asked for, with the login given to that agent alone until the person says otherwise. */
export function draftFor(request: LoginRequest): LoginDraft {
  return emptyDraft({
    name: request.name,
    kind: request.material_kind,
    username: request.username ?? "",
    purpose: request.purpose,
    address: request.site ?? "",
    anyAgent: false,
    agents: [request.agent_id],
    sessionId: request.session_id,
  });
}

/** The same, where the person has another login of the name asked for, so that this one is given its own. */
export function draftBeside(request: LoginRequest): LoginDraft {
  return { ...draftFor(request), name: "" };
}

/** A stored login's details, to be changed. Its value is never among them. */
export function draftOf(login: SecretResponse): LoginDraft {
  const { details } = login;
  const until = details.kept_until;
  return emptyDraft({
    name: login.name,
    kind: login.material_kind,
    username: details.username ?? "",
    purpose: details.purpose ?? "",
    address: login.scope_kind === "site" ? login.scope_id ?? "" : "",
    anyAgent: details.agents == null,
    agents: details.agents ?? [],
    waitsForYes: details.waits_for_yes ?? false,
    end: until?.kind ?? "removed",
    lastDay: until?.kind === "date" ? dayOf(new Date(until.at)) : "",
    endsAt: until?.kind === "date" ? until.at : null,
    sessionId: until?.kind === "conversation" ? until.session_id : null,
    scheduleId: until?.kind === "schedule" ? until.schedule_id : "",
  });
}

/** A date as a date input writes it, by the clock on this device. */
export function dayOf(date: Date): string {
  const part = (value: number) => String(value).padStart(2, "0");
  return `${date.getFullYear()}-${part(date.getMonth() + 1)}-${part(date.getDate())}`;
}

/** What stops a draft from being saved, in words; null when nothing does. */
export function draftProblem(draft: LoginDraft, valueWanted: boolean): string | null {
  if (!draft.name.trim() && !websiteOf(draft.address)) return "Give the login a name.";
  if (valueWanted && draft.address.trim() && !websiteOf(draft.address)) {
    return "Enter the website's address, such as example.org.";
  }
  if (valueWanted && !draft.value) return `Enter the ${(LOGIN_KINDS[draft.kind]?.value ?? "value").toLowerCase()}.`;
  if (draft.end === "date" && !draft.lastDay) return "Choose the last day to keep it.";
  if (draft.end === "schedule" && !draft.scheduleId) return "Choose the schedule it is kept for.";
  return null;
}

/** What the login is called: the name given, or else the website's own. */
export function draftName(draft: LoginDraft): string {
  const site = websiteOf(draft.address);
  return draft.name.trim() || (site ? new URL(site).host : "");
}

function keptUntil(draft: LoginDraft): KeptUntil | null {
  switch (draft.end) {
    case "removed":
      return null;
    case "date": {
      if (draft.endsAt && dayOf(new Date(draft.endsAt)) === draft.lastDay) return { kind: "date", at: draft.endsAt };
      // Through the whole of the last day, by the clock on this device.
      const [year, month, day] = draft.lastDay.split("-").map(Number);
      return { kind: "date", at: new Date(year, month - 1, day, 23, 59, 59).toISOString() };
    }
    case "conversation":
      return draft.sessionId ? { kind: "conversation", session_id: draft.sessionId } : null;
    case "schedule":
      return { kind: "schedule", schedule_id: draft.scheduleId };
  }
}

export function draftDetails(draft: LoginDraft): LoginDetails {
  return {
    purpose: draft.purpose.trim() || null,
    username: draft.username.trim() || null,
    agents: draft.anyAgent ? null : [...draft.agents],
    waits_for_yes: draft.waitsForYes,
    kept_until: keptUntil(draft),
  };
}

/** Apply only the person's edits to the latest reading. A grant list and a
 * retention choice each count as one field, however many controls set it. */
export function loginChange(start: LoginDraft, draft: LoginDraft, current: SecretResponse): ChangeSecretRequest {
  const before = draftDetails(start);
  const edited = draftDetails(draft);
  const now = draftDetails(draftOf(current));

  function choose<T>(field: string, initial: T, entered: T, latest: T): T {
    // draftDetails always writes a retention choice in the same order.
    // The order of the agents is immaterial.
    const key = (value: T) => JSON.stringify(Array.isArray(value) ? value.toSorted() : value);
    if (key(entered) === key(initial) || key(entered) === key(latest)) return latest;
    if (key(initial) === key(latest)) return entered;
    throw new Error(`Someone else changed ${field} while this form was open. Your changes are not saved. Cancel and open Change again to see the latest details.`);
  }

  return {
    name: choose("the name", start.name, draftName(draft), current.name),
    details: {
      purpose: choose("what the login is for", before.purpose, edited.purpose, now.purpose),
      username: choose("the user name", before.username, edited.username, now.username),
      agents: choose("who may use the login", before.agents, edited.agents, now.agents),
      waits_for_yes: choose("when to ask you", before.waits_for_yes, edited.waits_for_yes, now.waits_for_yes),
      kept_until: choose("how long to keep the login", before.kept_until, edited.kept_until, now.kept_until),
    },
  };
}

/** A schedule is marked completed when it fires for the last time. A login
 * can still be kept for that run while it is pending or under way. */
export async function loginSchedules(): Promise<Schedule[]> {
  const { schedules } = await listSchedules();
  const eligible = await Promise.all(schedules.map(async (schedule) => {
    if (schedule.status !== "completed") return true;
    const { runs } = await fetchScheduleRuns(schedule.id);
    return runs.some(runUnsettled);
  }));
  return schedules.filter((_, index) => eligible[index]);
}

/** A matching name can settle a waiting request even on the ordinary Add
 * route. Check across conversations, including requests made since opening. */
export async function addSeparateLogin(draft: LoginDraft): Promise<void> {
  const login = creation(draft);
  const { requests } = await listLoginRequests();
  if (requests.some((request) => request.name.trim().toLowerCase() === login.name.toLowerCase()
    && (draft.anyAgent || draft.agents.includes(request.agent_id)))) {
    throw new Error("An agent is waiting for a login with that name. Give this login a different name or answer the request.");
  }
  await createSeparateLogin(login);
}

/** The request that stores a login the person entered unasked. */
export function creation(draft: LoginDraft): CreateSecretRequest {
  const site = websiteOf(draft.address);
  return {
    name: draftName(draft),
    material_kind: draft.kind,
    owner_kind: "operator",
    backend_kind: "managed",
    scope_kind: site ? "site" : "global",
    ...(site ? { scope_id: site } : {}),
    value: draft.value,
    details: draftDetails(draft),
  };
}

/** The request that stores the login an agent asked for. */
export function answer(draft: LoginDraft): StoreRequestedLoginRequest {
  return {
    name: draftName(draft),
    value: draft.value,
    material_kind: draft.kind,
    site: websiteOf(draft.address),
    details: draftDetails(draft),
  };
}

function agentWords(id: string, agents: readonly LoginAgent[]): string {
  return agents.find((agent) => agent.id === id)?.display_name ?? id;
}

/** Who may use a login: "Any agent", "Researcher and Writer only". */
export function whoWords(details: LoginDetails, agents: readonly LoginAgent[]): string {
  const asks = details.waits_for_yes ? ", asking you first" : "";
  if (details.agents == null) return `Any agent${asks}`;
  if (details.agents.length === 0) return "No agent";
  const names = details.agents.map((id) => agentWords(id, agents));
  return `${new Intl.ListFormat("en-GB").format(names)} only${asks}`;
}

export const RESTORATION = "You or an agent allowed to use the secret tool can restore it.";

export function revocationWords(name: string): string {
  return `${name} is revoked. Nothing can use it. ${RESTORATION}`;
}

/** What came of removing a login: where its value still is, when Swage could not remove that too. */
export function removalWords({ name, value_left_in: left }: SecretRemovalResponse): string {
  return left ? `${name} is removed from Swage. Its value may still be in ${left}` : `${name} is removed.`;
}

/** How long a login is kept, or null for one kept until it is removed. */
export function endWords(until: KeptUntil | null | undefined, scheduleWords: (id: string) => string): string | null {
  switch (until?.kind) {
    case undefined:
      return null;
    case "date": {
      const end = new Date(until.at);
      const day = end.toLocaleDateString(undefined, { dateStyle: "medium" });
      if (end.getHours() === 23 && end.getMinutes() === 59) return `Kept until the end of ${day}`;
      return `Kept until ${end.toLocaleTimeString(undefined, { timeStyle: "short" })} on ${day}`;
    }
    case "conversation":
      return "Kept until the conversation it was added for is archived or deleted";
    case "schedule":
      return `Kept until ${scheduleWords(until.schedule_id)} has made its last run or is deleted`;
  }
}

/** The command a program an agent runs prints this login with; null for a login no program is given. */
export function fetchCommand(login: SecretResponse): string | null {
  if (login.scope_kind !== "global") return null;
  // `login:` before a name is how an agent is shown one, so a name that
  // begins so itself is given with it.
  const name = /^\s*login:/.test(login.name) ? `login:${login.name}` : login.name;
  const plain = /^[\w@%+=:,./-]+$/.test(name);
  const word = plain ? name : `'${name.replaceAll("'", `'\\''`)}'`;
  return `swage-login ${name.startsWith("-") ? "-- " : ""}${word}`;
}
