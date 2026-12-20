import { changeSettings, getSettings } from "./protocol/client";
import type { DisplayConfig } from "./protocol/DisplayConfig";
import {
  readDisplayPreferences,
  writeDisplayPreferences,
  type DisplayPreferences,
} from "./display-preferences";
import { watchGatewaySignals } from "./gateway-signal-updates";
import type { ServerEvent } from "./types";

/**
 * How this browser draws Swage once the gateway's choices are taken: each
 * choice the gateway holds, and this browser's own where it holds none.
 */
export function withGatewayChoices(
  own: DisplayPreferences,
  held: DisplayConfig | null | undefined,
): DisplayPreferences {
  const next = { ...own };
  for (const key of Object.keys(own) as (keyof DisplayPreferences)[]) {
    const choice = held?.[key];
    if (choice !== null && choice !== undefined) (next[key] as string) = choice;
  }
  return next;
}

/**
 * Draw `preferences` in this browser at once, then have the gateway hold
 * them, so that every browser the person uses follows. Rejects with the
 * gateway's reason where it could not hold them.
 */
export async function saveDisplayPreferences(preferences: DisplayPreferences): Promise<void> {
  writeDisplayPreferences(preferences);
  await changeSettings({ change: { display: { ...preferences } } });
}

const SETTINGS_SIGNALS: ReadonlySet<ServerEvent["type"]> = new Set(["settings_changed", "lagged"]);

/**
 * Draw what the gateway holds now, and again whenever its settings change,
 * as when an agent the person allows changes them. Where the settings
 * cannot be read, this browser keeps drawing as it did. Returns the
 * function that stops following.
 */
export function followGatewayDisplayPreferences(
  watch: typeof watchGatewaySignals = watchGatewaySignals,
): () => void {
  async function follow(): Promise<void> {
    let held: DisplayConfig;
    try {
      held = (await getSettings()).display;
    } catch (error) {
      console.warn("The display preferences the gateway holds could not be read; this browser keeps its own.", error);
      return;
    }
    const own = readDisplayPreferences();
    const next = withGatewayChoices(own, held);
    if (JSON.stringify(next) !== JSON.stringify(own)) writeDisplayPreferences(next);
  }
  void follow();
  return watch(SETTINGS_SIGNALS, follow);
}
