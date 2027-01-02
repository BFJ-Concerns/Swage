/** The text a person can read on the page: what stands in nothing hidden and
 *  no closed disclosure. jsdom lays nothing out, so a style is not seen. */
export function readableText(): string {
  const page = document.body.cloneNode(true) as HTMLElement;
  for (const fold of page.querySelectorAll("details:not([open])")) fold.replaceWith(fold.querySelector("summary") ?? "");
  for (const hidden of page.querySelectorAll("[hidden], [aria-hidden=true], script, style")) hidden.remove();
  return (page.textContent ?? "").replace(/\s+/g, " ");
}
