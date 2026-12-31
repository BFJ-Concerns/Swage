// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";

import { reportTimeZone } from "../person-time-zone";

let stop: (() => void) | undefined;

afterEach(() => {
  stop?.();
  vi.restoreAllMocks();
});

/** Have this browser's clock go by `zone`. */
function browserIn(zone: string): void {
  const options = new Intl.DateTimeFormat().resolvedOptions();
  vi.spyOn(Intl.DateTimeFormat.prototype, "resolvedOptions").mockReturnValue({ ...options, timeZone: zone });
}

const comeBack = () => document.dispatchEvent(new Event("visibilitychange"));

describe("the person's time zone", () => {
  it("is told to the gateway when the page opens and when they come back to it in another zone", async () => {
    vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
    const fetch = vi.spyOn(globalThis, "fetch").mockImplementation(async () => new Response(null, { status: 204 }));
    const told = () => fetch.mock.calls.map(([path, init]) => [path, init?.method, JSON.parse(String(init?.body))]);
    browserIn("Europe/London");
    stop = reportTimeZone();
    comeBack();
    await vi.waitFor(() => expect(told()).toEqual([["/api/time-zone", "PUT", { time_zone: "Europe/London" }]]));

    browserIn("Asia/Tokyo");
    comeBack();
    await vi.waitFor(() => expect(told()[1]).toEqual(["/api/time-zone", "PUT", { time_zone: "Asia/Tokyo" }]));
  });

  it("is told again on the next visit where the gateway could not be reached", async () => {
    vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
    const warned = vi.spyOn(console, "warn").mockImplementation(() => {});
    const fetch = vi.spyOn(globalThis, "fetch").mockRejectedValueOnce(new TypeError("unreachable"))
      .mockImplementation(async () => new Response(null, { status: 204 }));
    browserIn("Europe/London");
    stop = reportTimeZone();
    await vi.waitFor(() => expect(warned).toHaveBeenCalled());

    comeBack();
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledTimes(2));
  });
});
