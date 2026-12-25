// The field that has the cursor in this document: its `kind` as `kindOf`
// tells it, and, for one that is kept from the agent, the `value` it holds
// and the most characters it takes (`room`), where it sets a limit.
// The kind is "frame" where the cursor is in a frame of the document, and
// "elsewhere" where it is in another document.
(kindOf) => {
  if (!document.hasFocus()) return { kind: "elsewhere" };
  let element = document.activeElement;
  while (element?.shadowRoot?.activeElement) element = element.shadowRoot.activeElement;
  if (["IFRAME", "FRAME", "OBJECT", "EMBED", "FENCEDFRAME"].includes(element?.tagName)) return { kind: "frame" };
  const kind = kindOf(element);
  if (kind !== "kept") return { kind };
  const value = element?.isContentEditable ? element.innerText : element?.value;
  return {
    kind,
    value: typeof value === "string" ? value : null,
    room: element?.maxLength > 0 ? element.maxLength : null,
  };
}
