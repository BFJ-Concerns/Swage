import { changeSettings, getSettings } from "./protocol/client";
import type { DisplayConfig } from "./protocol/DisplayConfig";
import type { SettingsResponse } from "./protocol/SettingsResponse";
import type { SettingsRevision } from "./protocol/SettingsRevision";
import {
  announceDisplayPreferences,
  DISPLAY_PREFERENCES_KEY,
  readDisplayPreferences,
  readStoredDisplayPreferences,
  storeDisplayPreferences,
  writeDisplayPreferences,
  type DisplayPreferences,
  type StoredDisplayPreferences,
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
 * How much later `a` is than `b`: negative where it is the earlier, and null
 * where the two came from different runs of a gateway and nothing in them
 * says which is later.
 */
function revisionsApart(a: SettingsRevision | null, b: SettingsRevision | null): number | null {
  if (a === null && b === null) return 0;
  if (a === null || b === null || a.gateway_run !== b.gateway_run) return null;
  return a.number - b.number;
}

/**
 * Store and draw the choices in `answer` unless this browser has since
 * stored later ones, which are drawn instead. `asked` is the revision the
 * browser stored as the request was sent. An answer from another run of a
 * gateway than the stored choices is the later where they were already
 * stored at that time. Where a tab stored them since, either may be the
 * later: nothing is drawn, and the answer is false.
 */
function takeAnswer(answer: SettingsResponse, asked: SettingsRevision | null, page: Window): boolean {
  const stored = readStoredDisplayPreferences(page);
  const apart = revisionsApart(answer.revision, stored.revision);
  if (apart === null && revisionsApart(stored.revision, asked) !== 0) return false;
  let drawn = stored.preferences;
  if (apart === null || apart >= 0) {
    drawn = withGatewayChoices(stored.preferences, answer.display);
    const next: StoredDisplayPreferences = { preferences: drawn, revision: answer.revision };
    // Storing what is stored already would have every other tab draw again.
    if (apart !== 0 || JSON.stringify(drawn) !== JSON.stringify(stored.preferences)) {
      storeDisplayPreferences(next, page);
    }
  }
  announceDisplayPreferences(drawn, page);
  return true;
}

/**
 * Draw `change` in this browser at once, then have the gateway hold the
 * choices it names, so that every browser the person uses follows. Only
 * those choices are sent: a tab drawing an older choice the gateway since
 * changed leaves it as it is. Rejects with the gateway's reason where it
 * could not hold them.
 */
export async function saveDisplayPreferences(
  change: Partial<DisplayPreferences>,
  page: Window = window,
): Promise<void> {
  writeDisplayPreferences({ ...readDisplayPreferences(page), ...change }, page);
  const asked = readStoredDisplayPreferences(page).revision;
  // Taking the answer keeps a read sent before the change from undoing it.
  takeAnswer(await changeSettings({ change: { display: { ...change } } }), asked, page);
}

const SETTINGS_SIGNALS: ReadonlySet<ServerEvent["type"]> = new Set(["settings_changed", "lagged"]);

/**
 * Draw what the gateway holds now, and again whenever its settings change,
 * as when an agent the person allows changes them. Where the settings
 * cannot be read, this browser keeps drawing as it did.
 *
 * Tabs of one browser share what it stores, and each draws what another
 * stores. Their reads can answer in any order, so the choices are stored
 * with the revision of the settings they came from, and an answer earlier
 * than that is not taken. Two tabs can still store at the same moment, each
 * before it sees the other's: the tab holding the later choices stores them
 * again. Returns the function that stops following.
 */
export function followGatewayDisplayPreferences(
  watch: typeof watchGatewaySignals = watchGatewaySignals,
  page: Window = window,
): () => void {
  let latest = readStoredDisplayPreferences(page);
  let stopped = false;

  /** Keep the later of what is stored and the latest this tab has seen stored. */
  function settleStored(): StoredDisplayPreferences {
    const stored = readStoredDisplayPreferences(page);
    const apart = revisionsApart(stored.revision, latest.revision);
    if (apart !== null && apart < 0) storeDisplayPreferences(latest, page);
    else latest = stored;
    return latest;
  }

  async function follow(): Promise<void> {
    let taken = false;
    while (!taken) {
      const asked = settleStored().revision;
      let answer: SettingsResponse;
      try {
        answer = await getSettings();
      } catch (error) {
        if (stopped) return;
        console.warn("The display preferences the gateway holds could not be read; this browser keeps its own.", error);
        return;
      }
      if (stopped) return;
      settleStored();
      taken = takeAnswer(answer, asked, page);
    }
    settleStored();
  }

  const storedElsewhere = (event: StorageEvent) => {
    if (event.key !== DISPLAY_PREFERENCES_KEY && event.key !== null) return;
    const seen = latest.revision;
    const stored = settleStored();
    announceDisplayPreferences(stored.preferences, page);
    // Which of the two is later only the gateway can say.
    if (seen !== null && revisionsApart(stored.revision, seen) === null) void follow();
  };
  page.addEventListener("storage", storedElsewhere);
  void follow();
  const stopWatching = watch(SETTINGS_SIGNALS, follow);
  return () => {
    stopped = true;
    stopWatching();
    page.removeEventListener("storage", storedElsewhere);
  };
}
