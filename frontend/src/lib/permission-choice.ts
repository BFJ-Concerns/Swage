import type { PermissionPreset } from "./protocol/PermissionPreset";

/** How an agent runs, as the person chose it: a preset, and whether what it
 * would change waits for their yes first. */
export interface PermissionChoice {
  preset: PermissionPreset;
  ask_before_changes: boolean;
}

const ASKING = "+ask";

/** The choice as one value of a menu that offers both together. */
export function choiceValue({ preset, ask_before_changes }: PermissionChoice): string {
  return ask_before_changes ? preset + ASKING : preset;
}

export function choiceFrom(value: string): PermissionChoice {
  const ask_before_changes = value.endsWith(ASKING);
  return {
    preset: (ask_before_changes ? value.slice(0, -ASKING.length) : value) as PermissionPreset,
    ask_before_changes,
  };
}

/** The choices a menu offers, and `current` where it is another. */
export function choicesOffered(current: PermissionChoice | null): PermissionChoice[] {
  const offered: PermissionChoice[] = [
    { preset: "workspace", ask_before_changes: false },
    { preset: "workspace", ask_before_changes: true },
    { preset: "unrestricted", ask_before_changes: false },
  ];
  const isOffered = current === null || offered.some((choice) => choiceValue(choice) === choiceValue(current));
  return isOffered ? offered : [...offered, current];
}
