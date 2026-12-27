import { changeSettings, getSettings } from "./protocol/client";
import type { DisplayConfig } from "./protocol/DisplayConfig";
import type { SettingsResponse } from "./protocol/SettingsResponse";
import type { SettingsRevision } from "./protocol/SettingsRevision";
import {
  announceDisplayPreferences,
  DISPLAY_PREFERENCES_KEY,
  parseStoredDisplayPreferences,
  readStoredDisplayPreferences,
  storeDisplayPreferences,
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

/** The choices made on each page that the gateway has not answered yet, oldest first. */
const unansweredByPage = new WeakMap<Window, Set<Partial<DisplayPreferences>>>();

/** `preferences` with the choices made on this page and still on their way to the gateway. */
function withUnanswered(preferences: DisplayPreferences, page: Window): DisplayPreferences {
  return Object.assign({ ...preferences }, ...(unansweredByPage.get(page) ?? []));
}

/**
 * The latest choices each page has taken or seen stored. Another tab can
 * overwrite the store at any moment, so a page knows what it took apart from
 * what is stored.
 */
const heldByPage = new WeakMap<Window, StoredDisplayPreferences>();

function hold(next: StoredDisplayPreferences, page: Window): void {
  // Held before it is stored: an overlapping write is then seen as the earlier.
  heldByPage.set(page, next);
  storeDisplayPreferences(next, page);
}

/**
 * Settle on the latest of what this page holds, what is stored, and what
 * another tab was `heard` to store, which a write of this page's may have
 * replaced since. Stores it again where the store has something earlier.
 */
function settleHeld(page: Window, heard?: StoredDisplayPreferences): StoredDisplayPreferences {
  const stored = readStoredDisplayPreferences(page);
  let latest = stored;
  for (const other of [heard, heldByPage.get(page)]) {
    if (other && (revisionsApart(other.revision, latest.revision) ?? 0) > 0) latest = other;
  }
  if (latest === stored) heldByPage.set(page, stored);
  else hold(latest, page);
  return latest;
}

// A pending choice can hide a newer answer. Keep the answer underneath
// it until the save settles, without retaining the whole settings document.
const behindPending = new WeakMap<Window, Pick<SettingsResponse, "display" | "revision">>();

/**
 * Hold and draw the choices in `answer` unless this page holds later ones,
 * which are drawn instead. `asked` is the revision the page held as the
 * request was sent. An answer from another run of a gateway than the held
 * choices is the later where they were already held at that time. Where
 * they were taken since, either may be the later: nothing is drawn, and the
 * answer is false.
 */
function takeAnswer(answer: Pick<SettingsResponse, "display" | "revision">, asked: SettingsRevision | null, page: Window): boolean {
  const held = settleHeld(page);
  const apart = revisionsApart(answer.revision, held.revision);
  if (apart === null && revisionsApart(held.revision, asked) !== 0) return false;
  const own = held.own ?? held.preferences;
  const pending = behindPending.get(page);
  const latest = apart === null || apart >= 0 ? answer
    : pending && revisionsApart(pending.revision, held.revision) === 0 ? pending : null;
  let drawn = withUnanswered(held.preferences, page);
  if (latest) {
    if (unansweredByPage.get(page)?.size) {
      behindPending.set(page, { display: latest.display, revision: latest.revision });
    } else {
      behindPending.delete(page);
    }
    drawn = withUnanswered(withGatewayChoices(own, latest.display), page);
    // Storing what is stored already would have every other tab draw again.
    if (revisionsApart(latest.revision, held.revision) !== 0 || JSON.stringify(drawn) !== JSON.stringify(held.preferences)) {
      hold({ preferences: drawn, own, revision: latest.revision }, page);
    }
  }
  announceDisplayPreferences(drawn, page);
  return true;
}

/**
 * Read what the gateway holds until an answer can be placed against what
 * this page holds, and draw the later. `wanted` says whether an answer is
 * still of use once it comes. Where the settings cannot be read, the page
 * keeps drawing as it did.
 */
async function readGatewayChoices(
  page: Window,
  wanted: (answer: SettingsResponse) => boolean,
): Promise<void> {
  for (;;) {
    const asked = settleHeld(page).revision;
    let answer: SettingsResponse;
    try {
      answer = await getSettings();
    } catch (error) {
      console.warn("The display preferences the gateway holds could not be read; this browser keeps its own.", error);
      return;
    }
    if (!wanted(answer) || takeAnswer(answer, asked, page)) return;
  }
}

/** Each page's last save, settled once the gateway has answered it. */
const lastSaveByPage = new WeakMap<Window, Promise<void>>();

/**
 * Draw `change` in this browser at once, then have the gateway hold the
 * choices it names, so that every browser the person uses follows. Only
 * those choices are sent: a tab drawing an older choice the gateway since
 * changed leaves it as it is. A page sends one save at a time, in the order
 * they were made, so the gateway ends on the last. Rejects with the
 * gateway's reason where it could not hold them.
 */
export async function saveDisplayPreferences(
  change: Partial<DisplayPreferences>,
  page: Window = window,
): Promise<void> {
  const { preferences, own = preferences, revision } = settleHeld(page);
  const choice = { ...change };
  const unanswered = unansweredByPage.get(page) ?? new Set();
  unansweredByPage.set(page, unanswered.add(choice));
  const drawn = withUnanswered(preferences, page);
  hold({ preferences: drawn, own: { ...own, ...choice }, revision }, page);
  announceDisplayPreferences(drawn, page);

  const before = lastSaveByPage.get(page);
  const save = before ? before.then(() => sendChoice(choice, page)) : sendChoice(choice, page);
  const settled = save.catch(() => {});
  lastSaveByPage.set(page, settled);
  try {
    await save;
  } finally {
    if (lastSaveByPage.get(page) === settled) lastSaveByPage.delete(page);
  }
}

async function sendChoice(choice: Partial<DisplayPreferences>, page: Window): Promise<void> {
  const asked = settleHeld(page).revision;
  let answer: SettingsResponse;
  try {
    answer = await changeSettings({ change: { display: { ...choice } } });
  } catch (error) {
    // A save can fail after the gateway took the change, or lose its answer.
    // Reveal a newer answer hidden by this choice, even if the recovery
    // read also fails. With no change since sending, keep the local choice.
    unansweredByPage.get(page)?.delete(choice);
    const pending = behindPending.get(page);
    if (pending && revisionsApart(pending.revision, asked) !== 0) takeAnswer(pending, asked, page);
    else if (!unansweredByPage.get(page)?.size) behindPending.delete(page);
    void readGatewayChoices(page, (read) => revisionsApart(read.revision, asked) !== 0);
    throw error;
  }
  unansweredByPage.get(page)?.delete(choice);
  // Taking the answer keeps a read sent before the change from undoing it.
  if (!takeAnswer(answer, asked, page)) await readGatewayChoices(page, () => true);
}

const SETTINGS_SIGNALS: ReadonlySet<ServerEvent["type"]> = new Set(["settings_changed", "lagged"]);

/**
 * Draw what the gateway holds now, and again whenever its settings change,
 * as when an agent the person allows changes them.
 *
 * Tabs of one browser share what it stores, and each draws what another
 * stores. Their reads can answer in any order, so the choices are stored
 * with the revision of the settings they came from, and an answer earlier
 * than that is not taken. Two tabs can still store at the same moment, each
 * before it sees the other's: whichever tab holds or hears of the later
 * choices stores them again. Returns the function that stops following.
 */
export function followGatewayDisplayPreferences(
  watch: typeof watchGatewaySignals = watchGatewaySignals,
  page: Window = window,
): () => void {
  let stopped = false;
  const follow = () => readGatewayChoices(page, () => !stopped);

  const storedElsewhere = (event: StorageEvent) => {
    if (event.key !== DISPLAY_PREFERENCES_KEY && event.key !== null) return;
    const before = heldByPage.get(page)?.revision ?? null;
    const heard = event.newValue ? parseStoredDisplayPreferences(event.newValue, page) : undefined;
    const held = settleHeld(page, heard);
    announceDisplayPreferences(withUnanswered(held.preferences, page), page);
    // Which of two runs' choices is later only the gateway can say.
    const unplaced = [before, heard?.revision ?? null]
      .some((revision) => revision !== null && revisionsApart(revision, held.revision) === null);
    if (unplaced) void follow();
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
