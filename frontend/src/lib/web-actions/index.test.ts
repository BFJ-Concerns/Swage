import { expect, it, vi } from "vitest";
import { webAction, webActionStatus, type WebActions } from "./index";

it("refuses an unavailable action before preparing input and keeps other built-ins synchronous", () => {
  const actions: WebActions = { status: "ready", modules: { heading: null } };
  const input = vi.fn((title: string) => title);
  const builtIn = vi.fn((title: string) => title);
  const result = (bytes: ArrayBuffer) => new TextDecoder().decode(bytes);
  const heading = webAction({ name: "heading", input, builtIn, result });
  const caption = webAction({ name: "caption", input, builtIn, result });

  expect(webActionStatus(actions, "heading")).toBe("unavailable");
  expect(() => heading(actions, "Title")).toThrow(/unavailable/);
  expect(input).not.toHaveBeenCalled();
  expect(builtIn).not.toHaveBeenCalled();
  expect(webActionStatus(actions, "caption")).toBe("ready");
  expect(caption(actions, "Figure")).toBe("Figure");
});
