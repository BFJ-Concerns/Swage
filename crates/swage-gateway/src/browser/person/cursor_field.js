// The kind of the field that has the cursor in this document, as `kindOf`
// tells it; "frame" where the cursor is in a frame of the document, and
// "elsewhere" where it is in another document.
(kindOf) => {
  if (!document.hasFocus()) return "elsewhere";
  let element = document.activeElement;
  while (element?.shadowRoot?.activeElement) element = element.shadowRoot.activeElement;
  return ["IFRAME", "FRAME"].includes(element?.tagName) ? "frame" : kindOf(element);
}
