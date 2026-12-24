// @vitest-environment jsdom
import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";

// The gateway holds each choice; these tests are about how the page draws it.
vi.mock("../protocol/client", () => ({
  changeSettings: vi.fn(async ({ change }) => ({ display: change.display, revision: { gateway_run: "run", number: 1 } })),
}));
import * as client from "../protocol/client";
import AccessibilitySettingsPanel from "../components/settings/AccessibilitySettingsPanel.svelte";
import {
  applyDisplayPreferences,
  backgroundFieldShown,
  resolveMoreContrast,
  resolveMotion,
  resolveTheme,
  watchSystemPreferences,
} from "../apply-display-preferences";
import {
  DEFAULT_DISPLAY_PREFERENCES,
  DISPLAY_PREFERENCES_KEY,
  readDisplayPreferences,
  type DisplayPreferences,
} from "../display-preferences";
import { motionEnabled, setMotionEnabled } from "../motion/motion";

const colourScheme = "(prefers-color-scheme: light)";
const reducedMotion = "(prefers-reduced-motion: reduce)";
const moreContrast = "(prefers-contrast: more)";

const choices = [
  { group: "Movement", key: "motion", options: [["Off", "off"], ["On", "on"], ["Match the system", "system"]] },
  { group: "Background pattern", key: "background_field", options: [["Hidden", "off"], ["Shown", "on"]] },
  { group: "Contrast", key: "contrast", options: [["More", "more"], ["Standard", "standard"], ["Match the system", "system"]] },
  { group: "Links", key: "link_underlines", options: [["Always underlined", "always"], ["Underlined under the pointer", "on-hover"]] },
  { group: "Text size", key: "text_size", options: [["Larger", "larger"], ["Largest", "largest"], ["Smaller", "smaller"], ["Standard", "standard"]] },
  { group: "Text spacing", key: "text_spacing", options: [["Wider", "wider"], ["Standard", "standard"]] },
] as const satisfies readonly {
  [K in keyof DisplayPreferences]: { group: string; key: K; options: readonly (readonly [string, DisplayPreferences[K]])[] };
}[keyof DisplayPreferences][];

let component: ReturnType<typeof mount> | undefined;
let stopWatching: (() => void) | undefined;

afterEach(async () => {
  // A save still being answered would store its choice into the next test.
  await new Promise((resolve) => setTimeout(resolve, 0));
  stopWatching?.();
  stopWatching = undefined;
  vi.unstubAllGlobals();
  if (component) await unmount(component);
  component = undefined;
  document.body.innerHTML = "";
  document.body.removeAttribute("class");
  document.documentElement.style.removeProperty("font-size");
  window.localStorage.clear();
  setMotionEnabled(true);
});

function mockSystemPreferences(initialMatches: readonly string[] = []) {
  const queries = new Map([colourScheme, reducedMotion, moreContrast].map((media) =>
    [media, Object.assign(new EventTarget(), { media, matches: initialMatches.includes(media) })] as const,
  ));
  vi.stubGlobal("matchMedia", (query: string) => queries.get(query));
  return (query: string, matches: boolean) => {
    const result = queries.get(query)!;
    result.matches = matches;
    result.dispatchEvent(Object.assign(new Event("change"), { matches, media: query }));
    flushSync();
  };
}

function showPanel(preferences?: Partial<DisplayPreferences>): void {
  if (preferences) window.localStorage.setItem(DISPLAY_PREFERENCES_KEY, JSON.stringify(preferences));
  component = mount(AccessibilitySettingsPanel, { target: document.body });
  flushSync();
}

function storedPreferences(): DisplayPreferences {
  return JSON.parse(window.localStorage.getItem(DISPLAY_PREFERENCES_KEY) ?? "{}");
}

function groupNamed(name: string): HTMLElement {
  const group = [...document.querySelectorAll<HTMLElement>('[role="group"]')].find((candidate) => {
    const label = document.getElementById(candidate.getAttribute("aria-labelledby") ?? "");
    return label?.textContent?.trim().startsWith(name);
  });
  expect(group, `Choice group for ${name}`).toBeDefined();
  return group!;
}

function buttonNamed(name: string, within: ParentNode = document.body): HTMLButtonElement {
  const button = [...within.querySelectorAll("button")].find((candidate) => candidate.textContent?.trim() === name);
  expect(button, `Button named ${name}`).toBeDefined();
  return button!;
}

function choose(group: string, option: string): void {
  buttonNamed(option, groupNamed(group)).click();
  flushSync();
}

function expectSelected(group: string, selected: string): void {
  const controls = groupNamed(group);
  const selectedButton = buttonNamed(selected, controls);
  for (const button of controls.querySelectorAll("button")) {
    expect(button).toHaveAttribute("aria-pressed", button === selectedButton ? "true" : "false");
  }
}

describe("Accessibility settings", () => {
  it.each(choices)("shows the stored $group choice and saves each change immediately", ({ group, key, options }) => {
    const [first, ...otherOptions] = options;
    const [storedLabel, storedValue] = first;
    showPanel({ [key]: storedValue, theme: "light" });
    expectSelected(group, storedLabel);

    for (const [label, value] of [...otherOptions, first]) {
      choose(group, label);
      expectSelected(group, label);
      expect(storedPreferences()).toMatchObject({ [key]: value, theme: "light" });
    }
  });

  it.each([
    ["empty storage", null],
    ["unreadable stored preferences", "{"],
  ])("shows the defaults with %s", (_description, stored) => {
    if (stored !== null) window.localStorage.setItem(DISPLAY_PREFERENCES_KEY, stored);
    showPanel();

    for (const { group, key, options } of choices) {
      const selected = options.find(([, value]) => value === DEFAULT_DISPLAY_PREFERENCES[key]);
      expectSelected(group, selected![0]);
    }
    expect(buttonNamed("Reset accessibility settings")).toBeDisabled();
  });

  it("resets every accessibility choice while retaining other display settings", () => {
    const otherPreferences = {
      theme: "light",
      density: "compact",
      message_model_display: "assistant",
      conversation_rendering: "plain",
    } as const;
    showPanel({
      ...otherPreferences,
      motion: "off",
      background_field: "off",
      contrast: "more",
      text_size: "largest",
      text_spacing: "wider",
      link_underlines: "always",
    });

    const reset = buttonNamed("Reset accessibility settings");
    expect(reset).toBeEnabled();
    reset.click();
    flushSync();

    expect(readDisplayPreferences()).toEqual({ ...DEFAULT_DISPLAY_PREFERENCES, ...otherPreferences });
    // The gateway is sent the accessibility choices alone.
    const sent = vi.mocked(client.changeSettings).mock.lastCall![0].change.display;
    expect(Object.keys(sent!).sort()).toEqual(
      ["background_field", "contrast", "link_underlines", "motion", "text_size", "text_spacing"],
    );
    for (const { group, key, options } of choices) {
      const selected = options.find(([, value]) => value === DEFAULT_DISPLAY_PREFERENCES[key]);
      expectSelected(group, selected![0]);
    }
    expect(reset).toBeDisabled();
  });

  it("gives each choice, the reset button and the sample link an accessible name", () => {
    showPanel();

    for (const { group, options } of choices) {
      const controls = groupNamed(group);
      expect(controls).toHaveAccessibleName(expect.stringMatching(new RegExp(`^${group}\\b`)));
      for (const [label] of options) expect(buttonNamed(label, controls)).toHaveAccessibleName(label);
    }
    expect(buttonNamed("Reset accessibility settings")).toHaveAccessibleName("Reset accessibility settings");
    for (const control of document.querySelectorAll("button, a[href], input, select, textarea, [tabindex]")) {
      expect(control).toHaveAccessibleName();
    }
    const sampleLink = document.querySelector("a");
    expect(sampleLink).toHaveAccessibleName("A link looks like this");
    expect(sampleLink?.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true }))).toBe(false);
  });

  it("explains live system changes and the effect of overriding them on the background pattern", () => {
    const setSystemPreference = mockSystemPreferences();
    showPanel();
    expect(document.body).toHaveTextContent("movement is on");
    expect(document.body).toHaveTextContent("does not ask for more contrast");

    setSystemPreference(reducedMotion, true);
    expect(document.body).toHaveTextContent("asks for reduced motion, so movement is off");
    expect(document.body).toHaveTextContent("With movement off the pattern stays still");

    setSystemPreference(moreContrast, true);
    expect(document.body).toHaveTextContent("Your system asks for more contrast");
    expect(document.body).toHaveTextContent("More contrast is on, which hides the pattern");

    choose("Contrast", "Standard");
    expect(document.body).toHaveTextContent("With movement off the pattern stays still");
    choose("Movement", "On");
    expect(document.body).toHaveTextContent("Movement is on, whatever the system asks for");
    expect(document.body).not.toHaveTextContent("the pattern stays still");

    choose("Background pattern", "Hidden");
    choose("Contrast", "More");
    expect(document.body).not.toHaveTextContent("More contrast is on, which hides the pattern");
  });
});

describe("Applying display preferences", () => {
  it.each([false, true])("resolves explicit and system choices when the media queries match=%s", (matches) => {
    mockSystemPreferences(matches ? [colourScheme, reducedMotion, moreContrast] : []);

    expect(resolveTheme({ theme: "light" })).toBe("theme-light");
    expect(resolveTheme({ theme: "dark" })).toBe("theme-dark");
    expect(resolveTheme({ theme: "system" })).toBe(matches ? "theme-light" : "theme-dark");

    expect(resolveMotion({ motion: "on" })).toBe(true);
    expect(resolveMotion({ motion: "off" })).toBe(false);
    expect(resolveMotion({ motion: "system" })).toBe(!matches);

    expect(resolveMoreContrast({ contrast: "more" })).toBe(true);
    expect(resolveMoreContrast({ contrast: "standard" })).toBe(false);
    expect(resolveMoreContrast({ contrast: "system" })).toBe(matches);
  });

  it.each(["matchMedia", "window"])("uses the default system values without %s", (missing) => {
    vi.stubGlobal(missing, undefined);
    const current = vi.fn(() => DEFAULT_DISPLAY_PREFERENCES);

    expect(resolveTheme({ theme: "system" })).toBe("theme-dark");
    expect(resolveMotion({ motion: "system" })).toBe(true);
    expect(resolveMoreContrast({ contrast: "system" })).toBe(false);
    watchSystemPreferences(current)();
    expect(current).not.toHaveBeenCalled();
  });

  it("shows the background pattern only when requested and contrast permits it", () => {
    const setSystemPreference = mockSystemPreferences();
    const preferences = { ...DEFAULT_DISPLAY_PREFERENCES, background_field: "on" } as const;
    expect(backgroundFieldShown(preferences)).toBe(true);
    expect(backgroundFieldShown({ ...preferences, background_field: "off" })).toBe(false);
    expect(backgroundFieldShown({ ...preferences, contrast: "more" })).toBe(false);

    setSystemPreference(moreContrast, true);
    expect(backgroundFieldShown(preferences)).toBe(false);
    expect(backgroundFieldShown({ ...preferences, contrast: "standard" })).toBe(true);
  });

  it("sets and clears body classes and applies the selected text scale and movement", () => {
    mockSystemPreferences([reducedMotion, moreContrast]);
    const body = document.body;
    body.classList.add("unrelated");

    applyDisplayPreferences({
      ...DEFAULT_DISPLAY_PREFERENCES,
      theme: "light",
      density: "compact",
      motion: "off",
      contrast: "more",
      text_size: "larger",
      text_spacing: "wider",
      link_underlines: "always",
    });
    expect(body).toHaveClass("theme-light", "density-compact", "motion-off", "contrast-more", "text-spacing-wider", "links-underlined");
    expect(body).not.toHaveClass("theme-dark");
    expect(document.documentElement.style.fontSize).toBe("112.5%");
    expect(motionEnabled()).toBe(false);

    applyDisplayPreferences({ ...DEFAULT_DISPLAY_PREFERENCES, theme: "dark", motion: "on", contrast: "standard" });
    expect(body).toHaveClass("theme-dark", "unrelated");
    for (const className of ["theme-light", "density-compact", "motion-off", "contrast-more", "text-spacing-wider", "links-underlined"]) {
      expect(body).not.toHaveClass(className);
    }
    expect(document.documentElement.style.fontSize).toBe("100%");
    expect(motionEnabled()).toBe(true);
  });

  it.each([
    ["smaller", "90%"],
    ["largest", "125%"],
  ] as const)("scales the root font for %s text", (text_size, fontSize) => {
    applyDisplayPreferences({ ...DEFAULT_DISPLAY_PREFERENCES, text_size });
    expect(document.documentElement.style.fontSize).toBe(fontSize);
  });

  it("reapplies the current choices for each system change until watching stops", () => {
    const setSystemPreference = mockSystemPreferences();
    let preferences = { ...DEFAULT_DISPLAY_PREFERENCES };
    applyDisplayPreferences(preferences);
    const changed = vi.fn();
    stopWatching = watchSystemPreferences(() => preferences, changed);
    expect(document.body.className).toBe("theme-dark");

    setSystemPreference(colourScheme, true);
    expect(document.body.className).toBe("theme-light");
    // The caller is told after the page reflects the change.
    expect(changed).toHaveBeenCalledTimes(1);
    setSystemPreference(reducedMotion, true);
    expect(document.body).toHaveClass("motion-off");
    setSystemPreference(reducedMotion, false);
    expect(document.body).not.toHaveClass("motion-off");
    setSystemPreference(moreContrast, true);
    expect(document.body).toHaveClass("contrast-more");
    setSystemPreference(moreContrast, false);
    expect(document.body).not.toHaveClass("contrast-more");

    preferences = { ...preferences, motion: "on", contrast: "standard", theme: "light" };
    setSystemPreference(reducedMotion, true);
    setSystemPreference(moreContrast, true);
    setSystemPreference(colourScheme, false);
    expect(document.body.className).toBe("theme-light");

    stopWatching();
    stopWatching = undefined;
    preferences = { ...DEFAULT_DISPLAY_PREFERENCES };
    setSystemPreference(colourScheme, true);
    setSystemPreference(colourScheme, false);
    setSystemPreference(reducedMotion, false);
    setSystemPreference(reducedMotion, true);
    setSystemPreference(moreContrast, false);
    setSystemPreference(moreContrast, true);
    expect(document.body.className).toBe("theme-light");
  });
});
