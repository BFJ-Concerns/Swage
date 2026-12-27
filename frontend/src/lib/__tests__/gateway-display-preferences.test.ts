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
  storeDisplayPreferences,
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

/** What the gateway answers: `display` as its change numbered `number` left it. */
const settingsHolding = (display: SettingsResponse["display"], number = 0, gateway_run = "first-run") =>
  ({ display, revision: { gateway_run, number } }) as SettingsResponse;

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
    vi.mocked(client.changeSettings).mockResolvedValue(settingsHolding({ motion: "off" }, 1));
    storeDisplayPreferences({ preferences: { ...DEFAULT_DISPLAY_PREFERENCES, theme: "light" }, revision: null });

    await saveDisplayPreferences({ motion: "off" });

    expect(readDisplayPreferences()).toMatchObject({ theme: "light", motion: "off" });
    expect(client.changeSettings).toHaveBeenCalledWith({ change: { display: { motion: "off" } } });
  });

  it("goes back to this browser's own choice once the gateway holds none", async () => {
    storeDisplayPreferences({ preferences: { ...DEFAULT_DISPLAY_PREFERENCES, theme: "light" }, revision: null });
    vi.mocked(client.getSettings)
      .mockResolvedValueOnce(settingsHolding({ theme: "dark" }))
      .mockResolvedValueOnce(settingsHolding({ theme: null }, 1));
    let signal: (() => Promise<void>) | undefined;
    const stop = followGatewayDisplayPreferences((_, refresh) => {
      signal = refresh;
      return () => {};
    });
    await vi.waitFor(() => expect(readDisplayPreferences().theme).toBe("dark"));

    await signal!();
    expect(readDisplayPreferences().theme).toBe("light");
    stop();
  });

  it("sends choices made in quick succession in order and draws the last throughout", async () => {
    const answers: ((settings: SettingsResponse) => void)[] = [];
    vi.mocked(client.changeSettings).mockImplementation(() => new Promise((resolve) => { answers.push(resolve); }));
    const first = saveDisplayPreferences({ theme: "light" });
    const second = saveDisplayPreferences({ theme: "dark" });
    expect(readDisplayPreferences().theme).toBe("dark");
    // The second waits for the first to be answered.
    expect(client.changeSettings).toHaveBeenCalledTimes(1);

    answers[0](settingsHolding({ theme: "light" }, 1));
    await first;
    expect(readDisplayPreferences().theme).toBe("dark");
    await vi.waitFor(() => expect(answers).toHaveLength(2));
    expect(client.changeSettings).toHaveBeenLastCalledWith({ change: { display: { theme: "dark" } } });
    answers[1](settingsHolding({ theme: "dark" }, 2));
    await second;
    expect(readDisplayPreferences().theme).toBe("dark");
  });

  it("sends the next choice though the gateway refused the one before", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.mocked(client.getSettings).mockRejectedValue(new Error("offline"));
    vi.mocked(client.changeSettings)
      .mockRejectedValueOnce(new Error("refused"))
      .mockResolvedValueOnce(settingsHolding({ contrast: "more" }, 1));
    const refused = saveDisplayPreferences({ theme: "dark" });
    const kept = saveDisplayPreferences({ contrast: "more" });

    await expect(refused).rejects.toThrow("refused");
    await kept;
    expect(client.changeSettings).toHaveBeenLastCalledWith({ change: { display: { contrast: "more" } } });
    expect(readDisplayPreferences()).toMatchObject({ theme: "dark", contrast: "more" });
  });

  it("draws the latest read when the read begun at start answers after a signal's", async () => {
    type Settings = Awaited<ReturnType<typeof client.getSettings>>;
    let answerFirst!: (settings: Settings) => void;
    vi.mocked(client.getSettings)
      .mockReturnValueOnce(new Promise<Settings>((resolve) => { answerFirst = resolve; }))
      .mockResolvedValueOnce(settingsHolding({ theme: "dark", motion: "off" }, 1));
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
    storeDisplayPreferences({ preferences: { ...DEFAULT_DISPLAY_PREFERENCES, text_size: "largest" }, revision: null });
    vi.mocked(client.getSettings).mockResolvedValue(settingsHolding({ text_size: "largest" }));
    const drawn: DisplayPreferences[] = [];
    const record = (event: Event) => drawn.push((event as CustomEvent<DisplayPreferences>).detail);
    window.addEventListener(DISPLAY_PREFERENCES_CHANGED, record);
    const stop = followGatewayDisplayPreferences(() => () => {});

    // The second tab finds nothing left to store and draws the choice all the same.
    await vi.waitFor(() => expect(drawn).toHaveLength(1));
    expect(drawn[0].text_size).toBe("largest");

    // Another tab stores a choice: this one draws it.
    storeDisplayPreferences({
      preferences: { ...DEFAULT_DISPLAY_PREFERENCES, text_size: "larger" },
      revision: settingsHolding({}, 1).revision,
    });
    window.dispatchEvent(new StorageEvent("storage", { key: DISPLAY_PREFERENCES_KEY }));
    expect(drawn[1].text_size).toBe("larger");

    stop();
    window.dispatchEvent(new StorageEvent("storage", { key: DISPLAY_PREFERENCES_KEY }));
    expect(drawn).toHaveLength(2);
    window.removeEventListener(DISPLAY_PREFERENCES_CHANGED, record);
  });

  it("follows what the gateway holds at start and after each settings signal", async () => {
    storeDisplayPreferences({ preferences: { ...DEFAULT_DISPLAY_PREFERENCES, theme: "light", text_size: "larger" }, revision: null });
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
    vi.mocked(client.getSettings).mockResolvedValueOnce(settingsHolding({ theme: "dark", text_size: "largest" }, 1));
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

describe("two tabs of one browser", () => {
  type Answer = (settings: SettingsResponse) => void;

  /** A window of its own on the storage every tab shares, following the gateway. */
  function openTab(reads: Answer[]) {
    const frame = document.createElement("iframe");
    frame.src = window.location.href;
    document.body.append(frame);
    const page = frame.contentWindow!;
    const tab = { page, drawn: readDisplayPreferences(page), signal: async () => {}, close: () => {} };
    page.addEventListener(DISPLAY_PREFERENCES_CHANGED, (event) => {
      tab.drawn = (event as CustomEvent<DisplayPreferences>).detail;
    });
    vi.mocked(client.getSettings).mockImplementation(() => new Promise((resolve) => { reads.push(resolve); }));
    const stop = followGatewayDisplayPreferences((_, refresh) => {
      tab.signal = refresh;
      return () => {};
    }, page);
    tab.close = () => { stop(); frame.remove(); };
    return tab;
  }

  /** Let answers be taken, and each tab hear in turn what the other stored. */
  async function settle(): Promise<void> {
    for (let round = 0; round < 8; round += 1) await new Promise((resolve) => setTimeout(resolve, 0));
  }

  const everyOrder = (items: number[]): number[][] => items.length === 0
    ? [[]]
    : items.flatMap((item) => everyOrder(items.filter((other) => other !== item)).map((rest) => [item, ...rest]));

  const older = settingsHolding({ theme: "light", contrast: "standard" }, 1);
  const newer = settingsHolding({ theme: "dark", contrast: "more" }, 2);
  const newest: Partial<DisplayPreferences> = { theme: "dark", contrast: "more" };

  function expectBothToShow(tabs: ReturnType<typeof openTab>[], choices: Partial<DisplayPreferences>) {
    for (const tab of tabs) {
      expect(tab.drawn).toMatchObject(choices);
      expect(readDisplayPreferences(tab.page)).toMatchObject(choices);
    }
  }

  it("keeps the newer choices when a hidden tab's first read answers after a visible tab's", async () => {
    const reads: Answer[] = [];
    const hidden = openTab(reads);
    const visible = openTab(reads);
    // An agent's change is announced to the visible tab alone.
    void visible.signal();
    const [hiddenFirst, visibleFirst, visibleSecond] = reads;

    visibleSecond(newer);
    await settle();
    expectBothToShow([hidden, visible], newest);
    hiddenFirst(older);
    visibleFirst(older);
    await settle();

    expectBothToShow([hidden, visible], newest);
    hidden.close();
    visible.close();
  });

  // Each tab has a read from before the change and one from after it.
  for (const order of everyOrder([0, 1, 2, 3])) {
    it(`ends on the newest choices when two tabs' reads answer in the order ${order.join(", ")}`, async () => {
      const reads: Answer[] = [];
      const tabs = [openTab(reads), openTab(reads)];
      for (const tab of tabs) void tab.signal();
      const answers = [older, older, newer, newer];
      for (const index of order) {
        reads[index](answers[index]);
        await settle();
      }
      expect(reads).toHaveLength(4);
      expectBothToShow(tabs, newest);
      for (const tab of tabs) tab.close();
    });
  }

  it("puts the later choices back when another tab stores earlier ones over them", async () => {
    const reads: Answer[] = [];
    const tabs = [openTab(reads), openTab(reads)];
    reads[1](newer);
    await settle();
    // The other tab had not yet seen the store above when it wrote its own.
    storeDisplayPreferences(
      { preferences: { ...DEFAULT_DISPLAY_PREFERENCES, ...older.display } as DisplayPreferences, revision: older.revision },
      tabs[0].page,
    );
    await settle();

    expectBothToShow(tabs, newest);
    for (const tab of tabs) tab.close();
  });

  it("follows a restarted gateway, whose numbers begin again, past a late answer from before", async () => {
    const reads: Answer[] = [];
    const tabs = [openTab(reads), openTab(reads)];
    reads[0](newer);
    await settle();
    void tabs[0].signal();
    const restarted = settingsHolding({ theme: "light", contrast: "system" }, 0, "second-run");
    reads[2](restarted);
    await settle();
    expectBothToShow(tabs, { theme: "light", contrast: "system" });

    // Nothing in this answer says it is the earlier, so the gateway is asked again.
    reads[1](newer);
    await settle();
    for (const answer of reads.slice(3)) answer(restarted);
    await settle();

    expectBothToShow(tabs, { theme: "light", contrast: "system" });
    for (const tab of tabs) tab.close();
  });

  it("keeps a change made here when a read sent before it answers after it", async () => {
    const reads: Answer[] = [];
    const tabs = [openTab(reads), openTab(reads)];
    vi.mocked(client.changeSettings).mockResolvedValue(newer);
    await saveDisplayPreferences({ contrast: "more" }, tabs[0].page);
    reads[0](older);
    reads[1](older);
    await settle();

    expectBothToShow(tabs, newest);
    for (const tab of tabs) tab.close();
  });

  /** Have `other` store `settings` just after `tab` first draws `choices`, before `tab` does anything more. */
  function storeOverlapping(tab: ReturnType<typeof openTab>, choices: Partial<DisplayPreferences>, other: Window, settings: SettingsResponse) {
    tab.page.addEventListener(DISPLAY_PREFERENCES_CHANGED, (event) => {
      const drawn = (event as CustomEvent<DisplayPreferences>).detail;
      if (drawn.theme !== choices.theme) return;
      storeDisplayPreferences({ preferences: withGatewayChoices(drawn, settings.display), revision: settings.revision }, other);
    }, { once: true });
  }

  it.each(["read", "save"])("ends on the later choices when an earlier store overlaps a %s's", async (how) => {
    const reads: Answer[] = [];
    const tabs = [openTab(reads), openTab(reads)];
    for (const answer of reads) answer(settingsHolding({ theme: "system" }, 0));
    await settle();
    storeOverlapping(tabs[1], newest, tabs[0].page, older);
    if (how === "read") {
      void tabs[1].signal();
      reads[2](newer);
    } else {
      vi.mocked(client.changeSettings).mockResolvedValue(newer);
      await saveDisplayPreferences({ theme: "dark" }, tabs[1].page);
    }
    await settle();

    expectBothToShow(tabs, newest);
    for (const tab of tabs) tab.close();
  });

  it("takes later choices it heard stored though its own store replaced them and that tab has closed", async () => {
    const reads: Answer[] = [];
    const tabs = [openTab(reads), openTab(reads)];
    for (const answer of reads) answer(older);
    await settle();
    // The other tab's store is replaced before this one hears of it.
    const later = { ...readDisplayPreferences(tabs[1].page), ...newest };
    storeDisplayPreferences({ preferences: later, revision: newer.revision }, tabs[1].page);
    storeDisplayPreferences({ preferences: { ...later, ...older.display } as DisplayPreferences, revision: older.revision }, tabs[0].page);
    tabs[1].close();
    await settle();

    expectBothToShow([tabs[0]], newest);
    tabs[0].close();
  });

  const restarted = settingsHolding(newest as SettingsResponse["display"], 0, "second-run");

  it("asks the gateway again when stores from before and after its restart overlap", async () => {
    const reads: Answer[] = [];
    const tabs = [openTab(reads), openTab(reads)];
    storeOverlapping(tabs[1], newest, tabs[0].page, older);
    reads[1](restarted);
    await settle();
    for (let index = 2; index < reads.length; index += 1) {
      reads[index](restarted);
      await settle();
    }

    expectBothToShow(tabs, newest);
    for (const tab of tabs) tab.close();
  });

  it("restores a newer choice read while a save was awaiting its reply", async () => {
    const reads: Answer[] = [];
    const tab = openTab(reads);
    let reply!: Answer;
    vi.mocked(client.changeSettings).mockReturnValue(new Promise(resolve => { reply = resolve; }));
    const saving = saveDisplayPreferences({ theme: "light" }, tab.page);
    reads[0](newer);
    await settle();
    expect(tab.drawn.theme).toBe("light");
    reply(older);
    await saving;
    expect(tab.drawn.theme).toBe("dark");
    expect(readDisplayPreferences(tab.page).theme).toBe("dark");
    tab.close();
  });

  it("keeps a save the restarted gateway took when earlier reads answer before it", async () => {
    const reads: Answer[] = [];
    const tabs = [openTab(reads), openTab(reads)];
    let answerSave!: Answer;
    vi.mocked(client.changeSettings).mockReturnValue(new Promise((resolve) => { answerSave = resolve; }));
    const saved = saveDisplayPreferences({ theme: "dark" }, tabs[0].page);
    for (const answer of [...reads]) answer(older);
    await settle();
    answerSave(restarted);
    await settle();
    // No signal reaches a hidden tab: the save itself asks again.
    expect(reads).toHaveLength(3);
    reads[2](restarted);
    await saved;
    await settle();

    expectBothToShow(tabs, newest);
    for (const tab of tabs) tab.close();
  });

  it("draws a change the gateway took though its save failed and an earlier read undid it", async () => {
    const reads: Answer[] = [];
    const tabs = [openTab(reads), openTab(reads)];
    let failSave!: (error: Error) => void;
    vi.mocked(client.changeSettings).mockReturnValue(new Promise((_, reject) => { failSave = reject; }));
    const saved = saveDisplayPreferences({ theme: "dark" }, tabs[0].page);
    for (const answer of [...reads]) answer(older);
    await settle();
    failSave(new Error("saved, but not recorded"));
    await expect(saved).rejects.toThrow("not recorded");
    reads[2](newer);
    await settle();

    expectBothToShow(tabs, newest);
    for (const tab of tabs) tab.close();
  });

  it("reveals a newer confirmed theme under a lost reply even when the recovery read has the same revision", async () => {
    const reads: Answer[] = [];
    const tab = openTab(reads);
    reads[0](older);
    await settle();
    let rejectSave!: (reason: Error) => void;
    vi.mocked(client.changeSettings).mockReturnValue(new Promise((_, reject) => { rejectSave = reject; }));
    const saving = saveDisplayPreferences({ theme: "system" }, tab.page);
    void tab.signal();
    reads[1](newer);
    await settle();
    expect(tab.drawn.theme).toBe("system");
    rejectSave(new Error("connection lost"));
    await expect(saving).rejects.toThrow("connection lost");
    reads[2](newer);
    await settle();
    expect(tab.drawn.theme).toBe("dark");
    expect(readDisplayPreferences(tab.page).theme).toBe("dark");
    tab.close();
  });

  it("leaves a choice the gateway refused drawn in this browser", async () => {
    const reads: Answer[] = [];
    const tabs = [openTab(reads), openTab(reads)];
    for (const answer of [...reads]) answer(older);
    await settle();
    vi.mocked(client.changeSettings).mockRejectedValue(new Error("refused"));
    await expect(saveDisplayPreferences({ theme: "dark" }, tabs[0].page)).rejects.toThrow("refused");
    reads[2](older);
    await settle();

    expectBothToShow(tabs, { theme: "dark" });
    for (const tab of tabs) tab.close();
  });
});
