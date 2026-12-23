import type { SettingsRevision } from "./protocol/SettingsRevision";
import type { ThemeMode } from "./theme";

export type DisplayDensity = "compact" | "comfortable";
export type MessageModelDisplay = "off" | "assistant" | "all";
export type ConversationRendering = "markdown" | "plain";
/** Whether things on the page move: follow the system's reduced-motion setting, or override it. */
export type MotionPreference = "system" | "on" | "off";
export type BackgroundField = "on" | "off";
/** Follow the system's contrast setting, or override it. */
export type ContrastPreference = "system" | "standard" | "more";
export type TextSize = "smaller" | "standard" | "larger" | "largest";
export type TextSpacing = "standard" | "wider";
export type LinkUnderlines = "on-hover" | "always";

/** The root font size each text size sets, as a share of the browser's own. */
export const TEXT_SIZE_SCALE: Record<TextSize, number> = {
  smaller: 0.9,
  standard: 1,
  larger: 1.125,
  largest: 1.25,
};

export interface DisplayPreferences {
  theme: ThemeMode;
  density: DisplayDensity;
  message_model_display: MessageModelDisplay;
  conversation_rendering: ConversationRendering;
  motion: MotionPreference;
  background_field: BackgroundField;
  contrast: ContrastPreference;
  text_size: TextSize;
  text_spacing: TextSpacing;
  link_underlines: LinkUnderlines;
}

export const DISPLAY_PREFERENCES_KEY = "swage:display-preferences";
export const LEGACY_THEME_KEY = "swage:theme";
export const DISPLAY_PREFERENCES_CHANGED = "swage:display-preferences-changed";

export const DEFAULT_DISPLAY_PREFERENCES: DisplayPreferences = {
  theme: "system",
  density: "comfortable",
  message_model_display: "off",
  conversation_rendering: "markdown",
  motion: "system",
  background_field: "on",
  contrast: "system",
  text_size: "standard",
  text_spacing: "standard",
  link_underlines: "on-hover",
};

/** What this browser stores, shared by its tabs. */
export interface StoredDisplayPreferences {
  preferences: DisplayPreferences;
  /** The gateway's settings the choices were last taken from; null before any were. */
  revision: SettingsRevision | null;
}

export function readDisplayPreferences(page: Window | undefined = globalThis.window): DisplayPreferences {
  return readStoredDisplayPreferences(page).preferences;
}

export function readStoredDisplayPreferences(
  page: Window | undefined = globalThis.window,
): StoredDisplayPreferences {
  const stored = readStoredObject(page);
  return { preferences: readChoices(stored, readLegacyTheme(page)), revision: readRevision(stored?.revision) };
}

function readRevision(value: unknown): SettingsRevision | null {
  const { gateway_run, number } = (value ?? {}) as Partial<SettingsRevision>;
  return typeof gateway_run === "string" && typeof number === "number" ? { gateway_run, number } : null;
}

function readChoices(stored: Record<string, unknown> | null, legacyTheme: ThemeMode | null): DisplayPreferences {
  return {
    theme: readTheme(stored?.theme, legacyTheme),
    density: readOption(stored?.density, ["compact", "comfortable"], "comfortable"),
    message_model_display: readOption(
      stored?.message_model_display,
      ["off", "assistant", "all"],
      "off",
    ),
    conversation_rendering: readOption(
      stored?.conversation_rendering,
      ["markdown", "plain"],
      "markdown",
    ),
    motion: readOption(stored?.motion, ["system", "on", "off"], "system"),
    background_field: readOption(stored?.background_field, ["on", "off"], "on"),
    contrast: readOption(stored?.contrast, ["system", "standard", "more"], "system"),
    text_size: readOption(stored?.text_size, ["smaller", "standard", "larger", "largest"], "standard"),
    text_spacing: readOption(stored?.text_spacing, ["standard", "wider"], "standard"),
    link_underlines: readOption(stored?.link_underlines, ["on-hover", "always"], "on-hover"),
  };
}

/** Store `preferences` as a change made in this browser, and draw them here. */
export function writeDisplayPreferences(
  preferences: DisplayPreferences,
  page: Window | undefined = globalThis.window,
): void {
  storeDisplayPreferences({ preferences, revision: readStoredDisplayPreferences(page).revision }, page);
  announceDisplayPreferences(preferences, page);
}

/** Store `next` for every tab of this browser, drawing nothing here. */
export function storeDisplayPreferences(
  { preferences, revision }: StoredDisplayPreferences,
  page: Window | undefined = globalThis.window,
): void {
  page?.localStorage?.setItem(DISPLAY_PREFERENCES_KEY, JSON.stringify({ ...preferences, revision: revision ?? undefined }));
  page?.localStorage?.setItem(LEGACY_THEME_KEY, preferences.theme);
}

/** Has everything that draws this page draw `preferences`, storing nothing. */
export function announceDisplayPreferences(
  preferences: DisplayPreferences,
  page: Window | undefined = globalThis.window,
): void {
  page?.dispatchEvent(
    new CustomEvent<DisplayPreferences>(DISPLAY_PREFERENCES_CHANGED, {
      detail: preferences,
    }),
  );
}

function readStoredObject(page: Window | undefined): Record<string, unknown> | null {
  const raw = page?.localStorage?.getItem(DISPLAY_PREFERENCES_KEY);
  if (!raw) return null;
  try {
    const parsed = JSON.parse(raw);
    return typeof parsed === "object" && parsed !== null ? parsed : null;
  } catch {
    return null;
  }
}

function readLegacyTheme(page: Window | undefined): ThemeMode | null {
  return page?.localStorage ? readTheme(page.localStorage.getItem(LEGACY_THEME_KEY), null) : null;
}

function readTheme(value: unknown, fallback: ThemeMode | null): ThemeMode {
  return readOption(value, ["light", "dark", "system"], fallback ?? "system");
}

function readOption<T extends string>(
  value: unknown,
  options: readonly T[],
  fallback: T,
): T {
  return typeof value === "string" && options.includes(value as T) ? (value as T) : fallback;
}
