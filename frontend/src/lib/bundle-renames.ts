import { choiceValues, type SettingsChoicesResponse } from "./settings-choices";
import type { SettingsResponse } from "./types";

type Tools = SettingsResponse["tools"];

// Each draft points to the name it actually had when saved. A new
// bundle has no saved name yet, even if another window takes a name
// it tried. Its identity also follows edits made during its first save.
export type BundleOrigins = Map<string, string | symbol>;

// An unavailable plugin still owns its tool name in existing rules.
export function bundleToolNames(choices: SettingsChoicesResponse | null) {
  return new Set([...(choiceValues(choices, "tool") ?? []), ...(choices?.unavailable_tool_names ?? [])]);
}

export function keepsOwnRule(name: string, toolNames: ReadonlySet<string>): boolean {
  return /[*?[]/.test(name) || toolNames.has(name);
}

export function renamedRules(rules: string[], from: string, to: string, keep: boolean): string[] {
  return [...new Set(rules.flatMap((entry) => entry !== from ? [entry] : keep ? [from, to] : [to]))];
}

// Compare both readings under the names the draft uses. A single
// displayed entry may stand for the moved rule, a separate rule on
// the destination, or both. It survives while either rule survives.
// Keep the actual readings intact for the gateway and for undo.
export function rulesUnderDraftNames(bundleNames: BundleOrigins, toolNames: ReadonlySet<string>, reading: Tools) {
  const rules = { allow: reading.allow, deny: reading.deny };
  for (const [name, source] of bundleNames) {
    if (typeof source !== "string") continue;
    for (const list of ["allow", "deny"] as const) {
      // A rule may have arrived after the rename. Apply the same
      // name change to each reading, regardless of the other list.
      rules[list] = renamedRules(rules[list], source, name, keepsOwnRule(source, toolNames));
    }
  }
  return rules;
}

// A successful save changes which name a later undo or removal
// belongs to. The person may already have taken either action while
// the request was outstanding, so use the names as sent as well.
export function acceptBundleRenames(
  bundleNames: BundleOrigins, sentNames: BundleOrigins, sent: Tools, draft: Tools,
): void {
  for (const [name, from] of sentNames) {
    // The same name can already belong to a replacement bundle.
    // Only the original rename still carries its earlier name.
    if (bundleNames.get(name) === from) continue;
    const current = typeof from === "string" && Object.hasOwn(draft.bundles, from) ? from
      : [...bundleNames].find(([, origin]) => origin === from)?.[0];
    if (current) {
      // A reverse or further rename now starts at the accepted name.
      bundleNames.set(current, name);
      continue;
    }
    if (typeof from !== "string") continue;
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
