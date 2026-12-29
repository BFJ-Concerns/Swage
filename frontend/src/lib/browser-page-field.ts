import type { BrowserPagePart } from "./protocol/BrowserPagePart";

export type BrowserPageField = Extract<BrowserPagePart, { kind: "field" }>;

/** What to call a field of a page: the page's name for it, or else its place among those without one. */
export function fieldName({ label, place }: BrowserPageField): string {
  if (label) return label;
  return place ? `Unnamed field ${place.number} of ${place.of}` : "Unnamed field";
}
