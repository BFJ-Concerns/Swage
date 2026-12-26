// @vitest-environment jsdom
import { describe, expect, it, vi } from "vitest";
import { InputQueue, keyInput, pagePoint } from "../browser-page-inputs";
import type { BrowserPageInput } from "../protocol/BrowserPageInput";

const press = (key: string, held: KeyboardEventInit = {}) => keyInput(new KeyboardEvent("keydown", { key, ...held }));

describe("the keyboard on a page", () => {
  it("types characters, and names the keys that type nothing", () => {
    expect(press("a")).toEqual({ kind: "text", text: "a" });
    expect(press("É", { shiftKey: true })).toEqual({ kind: "text", text: "É" });
    expect(press("Tab", { shiftKey: true })).toEqual({
      kind: "key", key: "Tab", shift: true, control: false, alt: false, meta: false,
    });
  });

  it("types what Alt Gr gives, which is reported with Control and Alt held", () => {
    expect(press("@", { ctrlKey: true, altKey: true, modifierAltGraph: true })).toEqual({ kind: "text", text: "@" });
  });

  it("takes Command for Control, and leaves the browser's own shortcuts alone", () => {
    expect(press("a", { metaKey: true })).toMatchObject({ kind: "key", key: "a", control: true, meta: false });
    for (const own of [press("t", { ctrlKey: true }), press("v", { metaKey: true }), press("F5"), press("Shift")]) {
      expect(own).toBeNull();
    }
  });

  it("leaves a character that is still being composed", () => {
    expect(press("n", { isComposing: true })).toBeNull();
  });
});

it("finds the point of the page under a point of its picture", () => {
  const picture = { width: 800, height: 600 };
  const drawn = { left: 100, top: 50, width: 400, height: 300 };
  expect(pagePoint(picture, drawn, { clientX: 300, clientY: 200 })).toEqual({ x: 400, y: 300 });
  // A drag that leaves the picture stays on the page's edge.
  expect(pagePoint(picture, drawn, { clientX: 20, clientY: 900 })).toEqual({ x: 0, y: 599 });
});

describe("what is sent to a page", () => {
  const text = (value: string): BrowserPageInput => ({ kind: "text", text: value });

  it("goes in order, and together where a request is on its way", async () => {
    const sent: BrowserPageInput[][] = [];
    let release = () => {};
    const queue = new InputQueue((inputs) => {
      sent.push(inputs);
      return new Promise<void>((resolve) => { release = resolve; });
    }, vi.fn());
    const first = queue.add(text("a"));
    await vi.waitFor(() => expect(sent).toHaveLength(1));
    void queue.add(text("b"));
    void queue.add(text("c"));
    void queue.add({ kind: "back" });
    void queue.add({ kind: "scroll", x: 1, y: 1, across: 0, down: 10 });
    void queue.add({ kind: "scroll", x: 2, y: 2, across: 0, down: 5 });
    release();
    await vi.waitFor(() => expect(sent).toHaveLength(2));
    release();
    await first;
    expect(sent).toEqual([
      [text("a")],
      [text("bc"), { kind: "back" }, { kind: "scroll", x: 2, y: 2, across: 0, down: 15 }],
    ]);
  });

  it("says when it did not get there, and drops what was to follow it", async () => {
    const send = vi.fn().mockRejectedValueOnce(new Error("no")).mockResolvedValue(undefined);
    const failed = vi.fn();
    const queue = new InputQueue(send, failed);
    expect(await queue.add(text("a"))).toBe(false);
    expect(failed).toHaveBeenCalledOnce();
    expect(await queue.add(text("b"))).toBe(true);
    expect(send).toHaveBeenLastCalledWith([text("b")]);
  });

  it("tells each whether its own inputs got there", async () => {
    const settle: ((error?: Error) => void)[] = [];
    const queue = new InputQueue(() => new Promise<void>((resolve, reject) => {
      settle.push((error) => (error ? reject(error) : resolve()));
    }), vi.fn());
    const first = queue.add(text("a"));
    await vi.waitFor(() => expect(settle).toHaveLength(1));
    const second = queue.add({ kind: "back" });
    settle[0]();
    expect(await first).toBe(true);
    await vi.waitFor(() => expect(settle).toHaveLength(2));
    const dropped = queue.add(text("c"));
    settle[1](new Error("no"));
    expect(await Promise.all([second, dropped])).toEqual([false, false]);
    expect(settle).toHaveLength(2);
  });
});
