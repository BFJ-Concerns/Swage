// The list of what waits for the person's yes, in words. Each entry is a name:
// `private` for the private places together, `administrator` or `unconfined`
// (`swage-protocol`, client/resource.rs). A login's own mark says whether it
// waits.

import { capitalised, resourceWords } from "./question-words";
import type { PermissionPreset } from "./protocol/PermissionPreset";
import type { ResourceItem } from "./protocol/ResourceItem";

export const PRIVATE_PLACES = "private";

/** What always waits, listed or not. */
export const ALWAYS_WAITS = "Change how freely an agent runs, or this list";

function itemOf(entry: string): ResourceItem | null {
  return entry === "administrator" || entry === "unconfined" ? { kind: entry } : null;
}

/** What an agent does that waits for the yes `entry` asks for. */
export function waitsWords(entry: string): string {
  if (entry === PRIVATE_PLACES) return "Open private keys, stored logins or Swage’s own data";
  const item = itemOf(entry);
  return item ? capitalised(resourceWords({ item })) : entry;
}

/** What waits in a session that starts under `preset`, in words. */
export function waitsUnder(preset: PermissionPreset, entries: string[]): string[] {
  const passesTheList = preset === "unrestricted" || preset === "read_only";
  return [ALWAYS_WAITS, ...(passesTheList ? [] : entries.map(waitsWords))];
}

/** The entries that stand for one thing and need no name. */
export const FIXED_ENTRIES = ["administrator", "unconfined", PRIVATE_PLACES] as const;
