import { changeSettings, getSettings } from "./protocol/client";
import type { DisplayConfig } from "./protocol/DisplayConfig";
import {
  announceDisplayPreferences,
  DISPLAY_PREFERENCES_KEY,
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
 * Draw `change` in this browser at once, then have the gateway hold the
 * choices it names, so that every browser the person uses follows. Only
 * those choices are sent: a tab drawing an older choice the gateway since
 * changed leaves it as it is. Rejects with the gateway's reason where it
 * could not hold them.
 */
export async function saveDisplayPreferences(change: Partial<DisplayPreferences>): Promise<void> {
  writeDisplayPreferences({ ...readDisplayPreferences(), ...change });
  await changeSettings({ change: { display: { ...change } } });
}

const SETTINGS_SIGNALS: ReadonlySet<ServerEvent["type"]> = new Set(["settings_changed", "lagged"]);

/**
 * Draw what the gateway holds now, and again whenever its settings change,
 * as when an agent the person allows changes them. Where the settings
 * cannot be read, this browser keeps drawing as it did. Tabs of one browser
 * share what it stores, so each draws the stored choices again whenever
 * another tab stores them: a tab that finds the gateway's choices already
 * stored has nothing left to store, and draws them all the same. Reads
 * can answer out of order, as the first read at start can answer after a
 * signal's; only the latest read begun is drawn. Returns the function that
 * stops following.
 */
export function followGatewayDisplayPreferences(
  watch: typeof watchGatewaySignals = watchGatewaySignals,
): () => void {
  let latestRead = 0;
  let stopped = false;
  async function follow(): Promise<void> {
    const read = ++latestRead;
    let held: DisplayConfig;
    try {
      held = (await getSettings()).display;
    } catch (error) {
      if (read !== latestRead || stopped) return;
      console.warn("The display preferences the gateway holds could not be read; this browser keeps its own.", error);
      return;
    }
    if (read !== latestRead || stopped) return;
    const own = readDisplayPreferences();
    const next = withGatewayChoices(own, held);
    if (JSON.stringify(next) === JSON.stringify(own)) announceDisplayPreferences(next);
    else writeDisplayPreferences(next);
  }
  const storedElsewhere = (event: StorageEvent) => {
    if (event.key === DISPLAY_PREFERENCES_KEY || event.key === null) {
      announceDisplayPreferences(readDisplayPreferences());
    }
  };
  window.addEventListener("storage", storedElsewhere);
  void follow();
  const stopWatching = watch(SETTINGS_SIGNALS, follow);
  return () => {
    stopped = true;
    stopWatching();
    window.removeEventListener("storage", storedElsewhere);
  };
}
