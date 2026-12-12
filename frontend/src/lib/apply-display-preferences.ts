// Puts a person's display and accessibility preferences into effect on the
// page: the theme, contrast, density, text size and spacing as classes on
// <body> (the tokens and base styles key off them), and movement in the
// frame loop. Preferences that follow the system are resolved here.

import { TEXT_SIZE_SCALE, type DisplayPreferences } from "./display-preferences";
import { setMotionEnabled } from "./motion/motion";
import type { ResolvedTheme } from "./theme";

function systemPrefers(query: string): boolean {
  return typeof window !== "undefined" && Boolean(window.matchMedia?.(query).matches);
}

export function resolveTheme(preferences: Pick<DisplayPreferences, "theme">): ResolvedTheme {
  if (preferences.theme === "light") return "theme-light";
  if (preferences.theme === "dark") return "theme-dark";
  return systemPrefers("(prefers-color-scheme: light)") ? "theme-light" : "theme-dark";
}

/** Whether things on the page may move, once the system's setting is taken into account. */
export function resolveMotion(preferences: Pick<DisplayPreferences, "motion">): boolean {
  if (preferences.motion === "on") return true;
  if (preferences.motion === "off") return false;
  return !systemPrefers("(prefers-reduced-motion: reduce)");
}

export function resolveMoreContrast(preferences: Pick<DisplayPreferences, "contrast">): boolean {
  if (preferences.contrast === "more") return true;
  if (preferences.contrast === "standard") return false;
  return systemPrefers("(prefers-contrast: more)");
}

/** Whether the background field is drawn: asked for, and not under more contrast, where nothing sits behind text. */
export function backgroundFieldShown(preferences: DisplayPreferences): boolean {
  return preferences.background_field === "on" && !resolveMoreContrast(preferences);
}

export function applyDisplayPreferences(preferences: DisplayPreferences): void {
  const body = document.body;
  const moving = resolveMotion(preferences);
  body.classList.remove("theme-light", "theme-dark");
  body.classList.add(resolveTheme(preferences));
  body.classList.toggle("contrast-more", resolveMoreContrast(preferences));
  body.classList.toggle("density-compact", preferences.density === "compact");
  body.classList.toggle("motion-off", !moving);
  body.classList.toggle("text-spacing-wider", preferences.text_spacing === "wider");
  body.classList.toggle("links-underlined", preferences.link_underlines === "always");
  document.documentElement.style.fontSize = `${TEXT_SIZE_SCALE[preferences.text_size] * 100}%`;
  setMotionEnabled(moving);
}

/**
 * Re-applies preferences that follow the system whenever the system's
 * setting changes, then calls `onChange`, for a caller that draws something
 * from what the preferences resolve to. Returns the function that stops
 * watching.
 */
export function watchSystemPreferences(current: () => DisplayPreferences, onChange?: () => void): () => void {
  if (typeof window === "undefined" || !window.matchMedia) return () => {};
  const queries = [
    "(prefers-color-scheme: light)",
    "(prefers-reduced-motion: reduce)",
    "(prefers-contrast: more)",
  ].map((query) => window.matchMedia(query));
  const reapply = () => {
    applyDisplayPreferences(current());
    onChange?.();
  };
  for (const query of queries) query.addEventListener("change", reapply);
  return () => {
    for (const query of queries) query.removeEventListener("change", reapply);
  };
}
