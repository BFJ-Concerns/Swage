// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("../protocol/client", () => ({
  changeSettings: vi.fn(),
  getSettings: vi.fn(),
}));

import * as client from "../protocol/client";
import {
  DEFAULT_DISPLAY_PREFERENCES,
  DISPLAY_PREFERENCES_CHANGED,
  readDisplayPreferences,
  writeDisplayPreferences,
  type DisplayPreferences,
} from "../display-preferences";
import {
  followGatewayDisplayPreferences,
  saveDisplayPreferences,
  withGatewayChoices,
} from "../gateway-display-preferences";
import type { SettingsResponse } from "../protocol/SettingsResponse";

afterEach(() => {
  window.localStorage.clear();
  vi.mocked(client.changeSettings).mockReset();
  vi.mocked(client.getSettings).mockReset();
});

const settingsHolding = (display: SettingsResponse["display"]) =>
  ({ display }) as SettingsResponse;

describe("display preferences the gateway holds", () => {
  it("takes each choice the gateway holds and keeps this browser's own for the rest", () => {
    const own: DisplayPreferences = { ...DEFAULT_DISPLAY_PREFERENCES, theme: "light", text_size: "larger" };
    expect(withGatewayChoices(own, { theme: "dark", contrast: null })).toEqual({
      ...own,
      theme: "dark",
    });
    expect(withGatewayChoices(own, undefined)).toEqual(own);
  });

  it("draws a change here at once and has the gateway hold every choice", async () => {
    vi.mocked(client.changeSettings).mockResolvedValue({} as SettingsResponse);
    const next: DisplayPreferences = { ...DEFAULT_DISPLAY_PREFERENCES, motion: "off" };

    await saveDisplayPreferences(next);

    expect(readDisplayPreferences().motion).toBe("off");
    expect(client.changeSettings).toHaveBeenCalledWith({ change: { display: next } });
  });

  it("follows what the gateway holds at start and after each settings signal", async () => {
    writeDisplayPreferences({ ...DEFAULT_DISPLAY_PREFERENCES, theme: "light", text_size: "larger" });
    vi.mocked(client.getSettings).mockResolvedValueOnce(settingsHolding({ theme: "dark" }));
    const drawn: DisplayPreferences[] = [];
    const record = (event: Event) => drawn.push((event as CustomEvent<DisplayPreferences>).detail);
    window.addEventListener(DISPLAY_PREFERENCES_CHANGED, record);
    let signal: (() => Promise<void>) | undefined;
    const stop = followGatewayDisplayPreferences((signals, refresh) => {
      expect(signals.has("settings_changed")).toBe(true);
      signal = refresh;
      return () => {};
    });

    await vi.waitFor(() => expect(drawn).toHaveLength(1));
    expect(drawn[0]).toMatchObject({ theme: "dark", text_size: "larger" });

    // An agent the person allows changes the text size.
    vi.mocked(client.getSettings).mockResolvedValueOnce(settingsHolding({ theme: "dark", text_size: "largest" }));
    await signal!();
    expect(readDisplayPreferences()).toMatchObject({ theme: "dark", text_size: "largest" });

    // A failed read leaves the browser drawing as it did.
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.mocked(client.getSettings).mockRejectedValueOnce(new Error("offline"));
    await signal!();
    expect(readDisplayPreferences().text_size).toBe("largest");

    stop();
    window.removeEventListener(DISPLAY_PREFERENCES_CHANGED, record);
  });
});
