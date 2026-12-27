// @vitest-environment jsdom
/**
 * An agent's text drawn outside a conversation, on a schedule's or a
 * workflow run's page, links to other sessions as a reply in a
 * conversation does.
 */
import { flushSync, mount, unmount } from "svelte";
import { expect, it, onTestFinished, vi } from "vitest";

import RenderedMarkdown from "../components/RenderedMarkdown.svelte";

const childId = "0f9e6b9a-3c58-4f7e-9d7a-5a8c1c2f4b10";

function draw(text: string, onNavigate?: (path: string) => void): void {
  const component = mount(RenderedMarkdown, { target: document.body, props: { text, onNavigate } });
  onTestFinished(() => {
    unmount(component);
    document.body.replaceChildren();
  });
  flushSync();
}

it.each([
  `/sessions/${childId}`,
  `swage://session/${childId}`,
  `swage://session/${childId}?view=reply`,
  `${window.location.origin}/sessions/${childId}?view=reply`,
])("opens the session an agent's link names, within the page: %s", (href) => {
  const onNavigate = vi.fn();
  draw(`Handed to [the reviewer](${href}).`, onNavigate);
  const link = document.querySelector<HTMLAnchorElement>(".rendered-markdown a")!;
  const expectedPath = `/conversations/${childId}${new URL(href, window.location.origin).search}`;
  expect(link.getAttribute("href")).toBe(expectedPath);
  let intercepted: boolean | undefined;
  // Observe the handler before suppressing jsdom's unsupported navigation.
  document.addEventListener("click", (event) => {
    intercepted = event.defaultPrevented;
    event.preventDefault();
  }, { once: true });
  link.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, button: 0 }));
  expect(onNavigate).toHaveBeenCalledExactlyOnceWith(expectedPath);
  expect(intercepted).toBe(true);
});

it("leaves the link to the browser where the page gives no way to open it in place", () => {
  draw(`[the reviewer](swage://session/${childId})`);
  const link = document.querySelector<HTMLAnchorElement>(".rendered-markdown a")!;
  expect(link.getAttribute("href")).toBe(`/conversations/${childId}`);
  let intercepted: boolean | undefined;
  document.addEventListener("click", (event) => {
    intercepted = event.defaultPrevented;
    event.preventDefault();
  }, { once: true });
  link.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, button: 0 }));
  expect(intercepted).toBe(false);
});

it.each([
  "swage://settings/providers",
  "swage://session/not-a-conversation-id",
  `swage://session/${childId}/extra`,
  `swage://session/${childId}#extra`,
  "javascript:alert(1)",
])("drops an address that names no session: %s", (href) => {
  draw(`<a href="${href}">link</a>`);
  expect(document.querySelector(".rendered-markdown a")!.hasAttribute("href")).toBe(false);
});

it("follows no link to another site, and keeps one written to it", () => {
  const onNavigate = vi.fn();
  draw("[the report](https://example.org/report)", onNavigate);
  const link = document.querySelector<HTMLAnchorElement>(".rendered-markdown a")!;
  expect(link.getAttribute("href")).toBe("https://example.org/report");
  document.addEventListener("click", (event) => event.preventDefault(), { once: true });
  link.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, button: 0 }));
  expect(onNavigate).not.toHaveBeenCalled();
});
