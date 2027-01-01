// The list of what waits for the person's yes, in words. Each entry is a name:
// `private` for the private places together, or one thing by its kind and which
// one, such as `folder:/srv/accounts` (`swage-protocol`, client/resource.rs). A
// login's own mark says whether it waits.

import { capitalised, resourceWords } from "./question-words";
import type { PermissionPreset } from "./protocol/PermissionPreset";
import type { ResourceItem } from "./protocol/ResourceItem";

export const PRIVATE_PLACES = "private";

/** What waits whenever the list applies. */
export const ALWAYS_WAITS = "Change how freely an agent runs, or this list";

function itemOf(entry: string): ResourceItem | null {
  if (entry === "administrator" || entry === "unconfined") return { kind: entry };
  const colon = entry.indexOf(":");
  const which = entry.slice(colon + 1);
  switch (entry.slice(0, Math.max(colon, 0))) {
    case "folder":
      return { kind: "folder", path: which, access: "write" };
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
  if (entry === PRIVATE_PLACES) {
    return "Open protected files on disk (private keys, login store files, or Swage’s own data)";
  }
  const item = itemOf(entry);
  return item ? capitalised(resourceWords({ item })) : entry;
}

/** What waits in a session that starts under `preset`, in words. */
export function waitsUnder(preset: PermissionPreset, entries: string[]): string[] {
  return preset === "unrestricted" ? [] : [ALWAYS_WAITS, ...entries.map(waitsWords)];
}

/** The entries that name one thing the person writes in. */
export const NAMED_KINDS = [
  { kind: "folder", label: "A folder", placeholder: "/home/me/accounts" },
  { kind: "site", label: "A website", placeholder: "example.org" },
  { kind: "service", label: "A service on this machine", placeholder: "/run/example.sock" },
] as const;

/** The entries that stand for one thing and need no name. */
export const FIXED_ENTRIES = ["administrator", "unconfined", PRIVATE_PLACES] as const;
