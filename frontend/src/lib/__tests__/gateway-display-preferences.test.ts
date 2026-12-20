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
  DISPLAY_PREFERENCES_KEY,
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

  it("draws a change here at once and has the gateway hold only the choice changed", async () => {
    vi.mocked(client.changeSettings).mockResolvedValue({} as SettingsResponse);
    writeDisplayPreferences({ ...DEFAULT_DISPLAY_PREFERENCES, theme: "light" });

    await saveDisplayPreferences({ motion: "off" });

    expect(readDisplayPreferences()).toMatchObject({ theme: "light", motion: "off" });
    expect(client.changeSettings).toHaveBeenCalledWith({ change: { display: { motion: "off" } } });
  });

  it("draws the latest read when the read begun at start answers after a signal's", async () => {
    type Settings = Awaited<ReturnType<typeof client.getSettings>>;
    let answerFirst!: (settings: Settings) => void;
    vi.mocked(client.getSettings)
      .mockReturnValueOnce(new Promise<Settings>((resolve) => { answerFirst = resolve; }))
      .mockResolvedValueOnce(settingsHolding({ theme: "dark", motion: "off" }));
    let signal: (() => Promise<void>) | undefined;
    const stop = followGatewayDisplayPreferences((_, refresh) => {
      signal = refresh;
      return () => {};
    });

    // An agent's change is announced while the first read is still out.
    await signal!();
    expect(readDisplayPreferences()).toMatchObject({ theme: "dark", motion: "off" });
    answerFirst(settingsHolding({ theme: "light", motion: "on" }));
    await new Promise((resolve) => setTimeout(resolve, 0));

    expect(readDisplayPreferences()).toMatchObject({ theme: "dark", motion: "off" });
    stop();
  });

  it("draws nothing a read answers once following has stopped", async () => {
    type Settings = Awaited<ReturnType<typeof client.getSettings>>;
    let answer!: (settings: Settings) => void;
    vi.mocked(client.getSettings).mockReturnValueOnce(new Promise<Settings>((resolve) => { answer = resolve; }));
    const stop = followGatewayDisplayPreferences(() => () => {});
    stop();
    answer(settingsHolding({ theme: "dark" }));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(readDisplayPreferences().theme).toBe(DEFAULT_DISPLAY_PREFERENCES.theme);
  });

  it("redraws a second tab of the browser once the first stores the gateway's choices", async () => {
    // Two tabs share one store; the first has already stored the agent's change.
    writeDisplayPreferences({ ...DEFAULT_DISPLAY_PREFERENCES, text_size: "largest" });
    vi.mocked(client.getSettings).mockResolvedValue(settingsHolding({ text_size: "largest" }));
    const drawn: DisplayPreferences[] = [];
    const record = (event: Event) => drawn.push((event as CustomEvent<DisplayPreferences>).detail);
    window.addEventListener(DISPLAY_PREFERENCES_CHANGED, record);
    const stop = followGatewayDisplayPreferences(() => () => {});

    // The second tab finds nothing left to store and draws the choice all the same.
    await vi.waitFor(() => expect(drawn).toHaveLength(1));
    expect(drawn[0].text_size).toBe("largest");

    // Another tab stores a choice: this one draws it.
    window.localStorage.setItem(
      DISPLAY_PREFERENCES_KEY,
      JSON.stringify({ ...DEFAULT_DISPLAY_PREFERENCES, text_size: "larger" }),
    );
    window.dispatchEvent(new StorageEvent("storage", { key: DISPLAY_PREFERENCES_KEY }));
    expect(drawn[1].text_size).toBe("larger");

    stop();
    window.dispatchEvent(new StorageEvent("storage", { key: DISPLAY_PREFERENCES_KEY }));
    expect(drawn).toHaveLength(2);
    window.removeEventListener(DISPLAY_PREFERENCES_CHANGED, record);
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
