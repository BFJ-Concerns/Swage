// The list of what waits for the person's yes, in words. Each entry is a name:
// `private` for the private places together, or one thing by its kind and which
// one, such as `login:Bank` (`swage-protocol`, client/resource.rs).

import { capitalised, resourceWords } from "./question-words";
import type { ResourceItem } from "./protocol/ResourceItem";

export const PRIVATE_PLACES = "private";

/** What always waits, listed or not. */
export const ALWAYS_WAITS = "Change how freely an agent runs, or this list";

function itemOf(name: string): ResourceItem | null {
  if (name === "administrator" || name === "unconfined") return { kind: name };
  const colon = name.indexOf(":");
  const which = name.slice(colon + 1);
  if (colon < 1 || !which.trim()) return null;
  switch (name.slice(0, colon)) {
    case "folder":
      return { kind: "folder", path: which, access: "write" };
    case "folder.read":
      return { kind: "folder", path: which, access: "read" };
    case "login":
      return { kind: "login", name: which };
    case "setting":
      return { kind: "setting", name: which };
    case "site":
      return { kind: "site", host: which };
    case "service":
      return { kind: "local_service", path: which };
    default:
      return null;
  }
}

/** What an agent does that waits for the yes `entry` asks for. */
export function waitsWords(entry: string): string {
  if (entry === PRIVATE_PLACES) return "Open private keys, stored logins or Swage’s own data";
  // A path may hold `::` itself, but only after the colon of its kind.
  const machine = /^([^:]+)::(.+)$/su.exec(entry);
  const item = itemOf(machine ? machine[2] : entry);
  return item ? capitalised(resourceWords({ machine: machine?.[1] ?? null, item })) : entry;
}

/** The entries that name one thing the person writes in. */
export const NAMED_KINDS = [
  { kind: "login", label: "A login", placeholder: "Its name, such as Bank" },
  { kind: "folder", label: "A folder", placeholder: "/home/me/accounts" },
  { kind: "site", label: "A website", placeholder: "example.org" },
  { kind: "service", label: "A service on this machine", placeholder: "/run/example.sock" },
] as const;

/** The entries that stand for one thing and need no name. */
export const FIXED_ENTRIES = ["administrator", "unconfined", PRIVATE_PLACES] as const;
