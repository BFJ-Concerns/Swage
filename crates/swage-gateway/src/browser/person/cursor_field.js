// The field that has the cursor in this document: its `kind` as `kindOf`
// tells it, and, for one that is kept from the agent, the `value` it holds.
// The kind is "frame" where the cursor is in a frame of the document, and
// "elsewhere" where it is in another document.
(kindOf) => {
  if (!document.hasFocus()) return { kind: "elsewhere" };
  let element = document.activeElement;
  while (element?.shadowRoot?.activeElement) element = element.shadowRoot.activeElement;
  if (["IFRAME", "FRAME"].includes(element?.tagName)) return { kind: "frame" };
  const kind = kindOf(element);
  const value = element?.isContentEditable ? element.innerText : element?.value;
  return kind === "kept" && typeof value === "string" ? { kind, value } : { kind };
}
