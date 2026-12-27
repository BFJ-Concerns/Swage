import type { SettingsResponse } from "./types";

type Tools = SettingsResponse["tools"];
type Names = Map<string, string[]>;

export function renamedRules(rules: string[], from: string, to: string, keep: boolean): string[] {
  return [...new Set(rules.flatMap((entry) => entry !== from ? [entry] : keep ? [from, to] : [to]))];
}

// Compare both readings under the names the draft uses. A single
// displayed entry may stand for the moved rule, a separate rule on
// the destination, or both. It survives while either rule survives.
// Keep the actual readings intact for the gateway and for undo.
export function rulesUnderDraftNames(bundleNames: Names, draft: Tools, read: Tools, reading: Tools) {
  const rules = { allow: reading.allow, deny: reading.deny };
  for (const [name, history] of bundleNames) {
    const source = history.findLast(key => Object.hasOwn(read.bundles, key));
    if (!source || source === name) continue;
    for (const list of ["allow", "deny"] as const) {
      if (!read[list].includes(source)) continue;
      // A tool can share the original name and keep its own rule.
      rules[list] = renamedRules(rules[list], source, name, draft[list].includes(source));
    }
  }
  return rules;
}

// A successful save changes which name a later undo or removal
// belongs to. The person may already have taken either action while
// the request was outstanding, so use the names as sent as well.
export function acceptBundleRenames(
  bundleNames: Names, sentNames: Names, before: Tools, sent: Tools, draft: Tools,
): void {
  for (const [name, history] of sentNames) {
    const from = history.findLast(key => Object.hasOwn(before.bundles, key));
    // The same name can already belong to a replacement bundle.
    // Only the original rename still carries its earlier name.
    if (!from || bundleNames.get(name)?.includes(from)) continue;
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
