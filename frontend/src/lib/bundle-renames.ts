import type { SettingsResponse } from "./types";

type Tools = SettingsResponse["tools"];
type Names = Map<string, string[]>;

export function renamedRules(rules: string[], from: string, to: string, keep: boolean): string[] {
  return [...new Set(rules.flatMap((entry) => entry !== from ? [entry] : keep ? [from, to] : [to]))];
}

// The list merger sees a moved rule as an independent addition.
// Drop its draft copy when the saved rule it came from is withdrawn.
export function withdrawMovedRules(bundleNames: Names, draft: Tools, read: Tools, live: Tools): void {
  for (const [name, history] of bundleNames) {
    const source = history.findLast(key => Object.hasOwn(read.bundles, key));
    if (!source || source === name) continue;
    for (const list of ["allow", "deny"] as const) {
      const before = read[list];
      if (before.includes(source) && !before.includes(name) && !live[list].includes(source)) {
        draft[list] = draft[list].filter(entry => entry !== name);
      }
    }
  }
}

// A successful save changes which name a later undo or removal
// belongs to. The person may already have taken either action while
// the request was outstanding, so use the names as sent as well.
export function acceptBundleRenames(
  bundleNames: Names, sentNames: Names, before: Tools, sent: Tools, draft: Tools,
): void {
  for (const [name, history] of sentNames) {
    const from = history.findLast(key => Object.hasOwn(before.bundles, key));
    if (!from || Object.hasOwn(draft.bundles, name)) continue;
    const current = Object.hasOwn(draft.bundles, from) ? from
      : [...bundleNames].find(([, path]) => path.includes(from))?.[0];
    if (current) {
      // A reverse or further rename now starts at the accepted name.
      bundleNames.set(current, [name]);
      continue;
    }
    // Removal undid the draft rule moves. Put them under the name
    // that saved, keeping any separate edits to the lists.
    for (const list of ["allow", "deny"] as const) {
      if (sent[list].includes(name)) {
        draft[list] = renamedRules(draft[list], from, name, sent[list].includes(from));
      }
    }
  }
  for (const name of bundleNames.keys()) {
    if (Object.hasOwn(sent.bundles, name)) bundleNames.delete(name);
  }
}
