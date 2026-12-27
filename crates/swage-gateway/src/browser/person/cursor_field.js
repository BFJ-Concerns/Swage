// The field that has the cursor in this document: its `kind` as `kindOf`
// tells it, and, for one that is kept from the agent, the `value` it holds
// and the most characters it takes (`room`), where it sets a limit.
// The kind is "frame" where the cursor is in a frame of the document, and
// "elsewhere" where it is in another document.
//
// A code is often asked for in a box for each of its characters. `boxes`
// tells what each of those holds, in the page's order, and which has the
// cursor (`at`).
(kindOf) => {
  if (!document.hasFocus()) return { kind: "elsewhere" };
  let element = document.activeElement;
  while (element?.shadowRoot?.activeElement) element = element.shadowRoot.activeElement;
  if (["IFRAME", "FRAME", "OBJECT", "EMBED", "FENCEDFRAME"].includes(element?.tagName)) return { kind: "frame" };
  const kind = kindOf(element);
  if (kind !== "kept") return { kind };
  const value = element?.isContentEditable ? element.innerText : element?.value;

  // Some pages limit each box to its character, and others move the cursor on
  // instead, so boxes are known by being alike and holding no more than one.
  const boxes = () => {
    if (element?.tagName !== "INPUT" || element.maxLength > 1) return null;
    const limited = element.maxLength === 1;
    // A password and the same again are two fields with no limit.
    if (!limited && element.type === "password") return null;
    const alike = (other) => other.type === element.type && other.maxLength === element.maxLength
      && other.inputMode === element.inputMode && [...other.value].length <= 1 && kindOf(other) === "kept";
    const inputs = Array.from((element.form ?? element.getRootNode()).querySelectorAll("input"));
    const group = inputs.filter(alike);
    const at = group.indexOf(element);
    if (at < 0 || group.length < (limited ? 2 : 3)) return null;

    // Mask the whole group, but only follow the cursor through consecutive
    // boxes already known to the person, starting with this one.
    const row = [];
    const known = globalThis.swageParts;
    for (const box of inputs.slice(inputs.indexOf(element))) {
      const number = known?.numbers.get(box);
      if (number === undefined || box !== group[at + row.length] || box.form !== element.form) break;
      row.push(known.reference(number));
    }
    return { values: group.map((box) => box.value), at, row };
  };

  return {
    kind,
    // The selection offsets and slice both count UTF-16 code units.
    around: value && element.selectionStart != null && element.selectionStart < value.length
      ? [value.slice(0, element.selectionStart), value.slice(element.selectionEnd)]
      : null,
    value: typeof value === "string" ? value : null,
    room: element?.maxLength > 0 ? element.maxLength : null,
    boxes: boxes(),
  };
}
