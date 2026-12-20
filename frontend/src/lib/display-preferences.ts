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

export function readDisplayPreferences(): DisplayPreferences {
  const stored = readStoredObject();
  const legacyTheme = readLegacyTheme();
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

export function writeDisplayPreferences(preferences: DisplayPreferences): void {
  if (typeof localStorage !== "undefined") {
    localStorage.setItem(DISPLAY_PREFERENCES_KEY, JSON.stringify(preferences));
    localStorage.setItem(LEGACY_THEME_KEY, preferences.theme);
  }
  announceDisplayPreferences(preferences);
}

/** Has everything that draws this page draw `preferences`, storing nothing. */
export function announceDisplayPreferences(preferences: DisplayPreferences): void {
  if (typeof window !== "undefined") {
    window.dispatchEvent(
      new CustomEvent<DisplayPreferences>(DISPLAY_PREFERENCES_CHANGED, {
        detail: preferences,
      }),
    );
  }
}

function readStoredObject(): Partial<DisplayPreferences> | null {
  if (typeof localStorage === "undefined") return null;
  const raw = localStorage.getItem(DISPLAY_PREFERENCES_KEY);
  if (!raw) return null;
  try {
    const parsed = JSON.parse(raw);
    return typeof parsed === "object" && parsed !== null ? parsed : null;
  } catch {
    return null;
  }
}

function readLegacyTheme(): ThemeMode | null {
  if (typeof localStorage === "undefined") return null;
  return readTheme(localStorage.getItem(LEGACY_THEME_KEY), null);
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
