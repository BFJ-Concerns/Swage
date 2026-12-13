import type { SettingsResponse } from "../../protocol/SettingsResponse";

/** Settings keeps switched-off models so they can be offered again. */
export function offeredModelKeys(models: SettingsResponse["models"]): string[] {
  return Object.keys(models).filter((key) => models[key].offered !== false).sort();
}
