import type { DisplayConfig } from "./protocol/DisplayConfig";
import type { SettingsRevision } from "./protocol/SettingsRevision";
import type { ThemeChoice } from "./protocol/ThemeChoice";

/** One choice made for everything a gateway's display settings can leave unset. */
export type DisplayPreferences = {
  [Setting in keyof DisplayConfig]-?: NonNullable<DisplayConfig[Setting]>;
};

/** Every choice each setting takes. */
const DISPLAY_CHOICES: {
  [Setting in keyof DisplayPreferences]: Record<DisplayPreferences[Setting], true>;
} = {
  theme: { system: true, light: true, dark: true },
  density: { compact: true, comfortable: true },
  message_model_display: { off: true, assistant: true, all: true },
  conversation_rendering: { markdown: true, plain: true },
  motion: { system: true, on: true, off: true },
  background_field: { on: true, off: true },
  contrast: { system: true, standard: true, more: true },
  text_size: { smaller: true, standard: true, larger: true, largest: true },
  text_spacing: { standard: true, wider: true },
  link_underlines: { "on-hover": true, always: true },
};

/** The root font size each text size sets, as a share of the browser's own. */
export const TEXT_SIZE_SCALE: Record<DisplayPreferences["text_size"], number> = {
  smaller: 0.9,
  standard: 1,
  larger: 1.125,
  largest: 1.25,
};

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
  /** What is drawn: the gateway's choices, and this browser's own where it holds none. */
  preferences: DisplayPreferences;
  /** The choices made in this browser. Left out, they are the ones drawn. */
  own?: DisplayPreferences;
  /** The gateway's settings the choices were last taken from; null before any were. */
  revision: SettingsRevision | null;
}

export function readDisplayPreferences(page: Window | undefined = globalThis.window): DisplayPreferences {
  return readStoredDisplayPreferences(page).preferences;
}

export function readStoredDisplayPreferences(
  page: Window | undefined = globalThis.window,
): StoredDisplayPreferences {
  return parseStoredDisplayPreferences(page?.localStorage?.getItem(DISPLAY_PREFERENCES_KEY) ?? null, page);
}

/** What `raw`, a value of `DISPLAY_PREFERENCES_KEY`, stores. */
export function parseStoredDisplayPreferences(
  raw: string | null,
  page: Window | undefined = globalThis.window,
): StoredDisplayPreferences {
  const stored = parseObject(raw);
  const preferences = readChoices(stored, { ...DEFAULT_DISPLAY_PREFERENCES, ...readLegacyTheme(page) });
  const own = readChoices(asObject(stored?.own), preferences);
  return { preferences, own, revision: readRevision(stored?.revision) };
}

function readRevision(value: unknown): SettingsRevision | null {
  const { gateway_run, number } = (value ?? {}) as Partial<SettingsRevision>;
  return typeof gateway_run === "string" && typeof number === "number" ? { gateway_run, number } : null;
}

/** Each choice `stored` makes, and the fallback's where it makes none that can be drawn. */
function readChoices(stored: Record<string, unknown> | null, fallback: DisplayPreferences): DisplayPreferences {
  const choices = { ...fallback };
  for (const setting of Object.keys(DISPLAY_CHOICES) as (keyof DisplayPreferences)[]) {
    const choice = stored?.[setting];
    if (typeof choice === "string" && Object.hasOwn(DISPLAY_CHOICES[setting], choice)) {
      (choices[setting] as string) = choice;
    }
  }
  return choices;
}

/** Store these choices for every tab of this browser, drawing nothing here. */
export function storeDisplayPreferences(
  { preferences, own = preferences, revision }: StoredDisplayPreferences,
  page: Window | undefined = globalThis.window,
): void {
  page?.localStorage?.setItem(DISPLAY_PREFERENCES_KEY, JSON.stringify({ ...preferences, own, revision: revision ?? undefined }));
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

function parseObject(raw: string | null): Record<string, unknown> | null {
  if (!raw) return null;
  try {
    return asObject(JSON.parse(raw));
  } catch {
    return null;
  }
}

function asObject(value: unknown): Record<string, unknown> | null {
  return typeof value === "object" && value !== null ? value as Record<string, unknown> : null;
}

function readLegacyTheme(page: Window | undefined): { theme?: ThemeChoice } {
  const theme = page?.localStorage?.getItem(LEGACY_THEME_KEY);
  return theme && Object.hasOwn(DISPLAY_CHOICES.theme, theme) ? { theme: theme as ThemeChoice } : {};
}
