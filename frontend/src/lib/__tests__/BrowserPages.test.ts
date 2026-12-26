// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import BrowserPages from "../components/BrowserPages.svelte";
import { ApiError } from "../api/error";
import { takeSessionPage } from "../browser-page";
import * as generated from "../protocol/client";

vi.mock("../protocol/client", () => ({ listBrowserPages: vi.fn(), openBrowserPage: vi.fn() }));

const page = { id: "page-1", session_id: null, site: "https://example.org", opened_at: "2026-12-24T10:00:00Z" };
const onNavigate = vi.fn();
let component: ReturnType<typeof mount> | undefined;
afterEach(() => {
  if (component) unmount(component);
  component = undefined;
  document.body.replaceChildren();
  vi.resetAllMocks();
});

it("opens a website, for the session it was asked from", async () => {
  vi.mocked(generated.listBrowserPages).mockResolvedValue({ pages: [] });
  vi.mocked(generated.openBrowserPage).mockResolvedValue({ ...page, session_id: "session-1" });
  component = mount(BrowserPages, {
    target: document.body, props: { sessionId: "session-1", website: "https://example.org", onNavigate },
  });
  flushSync();
  expect(document.querySelector<HTMLInputElement>("#browser-website")!.value).toBe("https://example.org");
  document.querySelector<HTMLButtonElement>("button[type=submit]")!.click();
  await vi.waitFor(() => expect(onNavigate).toHaveBeenCalledWith("/browser/page-1"));
  expect(generated.openBrowserPage).toHaveBeenCalledWith({ session_id: "session-1", address: "https://example.org" });
});

it("says why a website did not open and keeps what was typed", async () => {
  vi.mocked(generated.listBrowserPages).mockResolvedValue({ pages: [] });
  vi.mocked(generated.openBrowserPage).mockRejectedValue(
    new ApiError(422, "validation_error", "Enter the address of a website, such as https://example.org."),
  );
  component = mount(BrowserPages, { target: document.body, props: { website: "two words", onNavigate } });
  flushSync();
  document.querySelector<HTMLButtonElement>("button[type=submit]")!.click();
  await vi.waitFor(() => expect(document.querySelector("[role=alert]")?.textContent).toContain("such as https://example.org"));
  expect(document.querySelector<HTMLInputElement>("#browser-website")!.value).toBe("two words");
  expect(onNavigate).not.toHaveBeenCalled();
});

it("leads back to the pages already open", async () => {
  vi.mocked(generated.listBrowserPages).mockResolvedValue({ pages: [page] });
  component = mount(BrowserPages, { target: document.body, props: { onNavigate } });
  await vi.waitFor(() => expect(document.querySelector("li a")?.textContent).toBe("https://example.org"));
  document.querySelector<HTMLAnchorElement>("li a")!.click();
  expect(onNavigate).toHaveBeenCalledWith("/browser/page-1");
});

it("takes a session's page, or offers to open one where its agent has none", async () => {
  vi.mocked(generated.openBrowserPage).mockResolvedValueOnce(page);
  expect(await takeSessionPage("session-1")).toBe("/browser/page-1");
  vi.mocked(generated.openBrowserPage).mockRejectedValueOnce(new ApiError(422, "validation_error", "No page."));
  expect(await takeSessionPage("session-1", "https://example.org"))
    .toBe("/browser?session=session-1&website=https%3A%2F%2Fexample.org");
  vi.mocked(generated.openBrowserPage).mockRejectedValueOnce(new ApiError(409, "conflict", "The agent is busy."));
  await expect(takeSessionPage("session-1")).rejects.toThrow("The agent is busy.");
});
