// The links an agent writes to another session, and how a click on a link
// in an agent's text is followed, wherever that text is drawn: a reply in
// a conversation, and one quoted on a schedule's or a workflow run's page.
//
// An agent names a session it started as `swage://session/<id>`, or as
// `/sessions/<id>`, and neither is an address the page has. Both become the
// conversation's own address before the sanitiser checks the link, so the
// result is an ordinary link within the page and anything else an agent
// writes under `swage:` is still dropped.

import { on } from "svelte/events";

import { conversationPath, parseRoute } from "./router";

const SESSION_ADDRESS = /^(?:swage:\/\/session|\/sessions)\/([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})$/;

/**
 * Where a link an agent wrote to a session leads on this page; null where
 * `href`, which parses as `url`, names no session. A link with a fragment
 * is left to the browser, which scrolls to it.
 */
export function sessionLinkPath(href: string, url: URL): string | null {
  if (url.href.includes("#")) return null;
  const address = url.protocol === "swage:"
    ? href.split("?")[0]
    : url.origin === window.location.origin ? url.pathname : "";
  const id = SESSION_ADDRESS.exec(address)?.[1];
  return id ? conversationPath(id) + url.search : null;
}

/**
 * Open the page's own addresses in place when a link inside `node` is
 * clicked, through what `navigate` returns at the time. Everything else is
 * the browser's: another site, a gateway resource, a download, a link with
 * a fragment, and a click that asks for a new tab or window.
 */
export function followPageLinks(
  node: HTMLElement,
  navigate: () => ((path: string) => void) | undefined,
): { destroy: () => void } {
  return {
    destroy: on(node, "click", (event) => {
      const onNavigate = navigate();
      if (!onNavigate || event.defaultPrevented || event.button !== 0 ||
          event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
      const link = event.target instanceof Element ? event.target.closest("a[href]") : null;
      if (!(link instanceof HTMLAnchorElement) || !node.contains(link) ||
          link.hasAttribute("download") || (link.target && link.target !== "_self")) return;
      const url = new URL(link.href);
      // Fragments keep browser scrolling, including on child-session paths.
      if (url.href.includes("#")) return;
      if (url.origin !== window.location.origin) return;
      // Unknown paths are gateway resources.
      try {
        if (parseRoute(url.pathname).path !== url.pathname) return;
      } catch {
        // Malformed encoded addresses are not app routes.
        return;
      }
      const path = url.pathname + url.search;
      if (window.location.hash && path === window.location.pathname + window.location.search) return;
      event.preventDefault();
      onNavigate(path);
    }),
  };
}
