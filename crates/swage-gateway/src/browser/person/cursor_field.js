// The field that has the cursor in this document: its `kind` as `kindOf`
// tells it, and, for one that is kept from the agent, the `value` it holds
// and the most characters it takes (`limit`), where it sets one.
// The kind is "frame" where the cursor is in a frame of the document, and
// "elsewhere" where it is in another document.
//
// `parts` are references to the field, or the frame, and to the fields after
// it that one code goes on in, each with the characters it has `room` for,
// where that is known.
//
// A code is often asked for in a box for each of its characters. `boxes`
// tells what each of those holds, in the page's order, and which has the
// cursor (`at`).
(controls, kindOf, boxesOf) => {
  const element = controls.withCursor();
  if (!element) return { kind: "elsewhere" };
  const part = (field, room = null) => ({ reference: controls.referenceTo(field), room });
  if (["IFRAME", "FRAME", "OBJECT", "EMBED", "FENCEDFRAME"].includes(element.tagName)) {
    return { kind: "frame", parts: [part(element)] };
  }
  const kind = kindOf(element);
  const input = element.tagName === "INPUT";
  if (!input && element.tagName !== "TEXTAREA" && !element.isContentEditable) return { kind };
  if (kind !== "kept") return { kind, parts: [part(element)] };

  const value = element.isContentEditable ? element.innerText : element.value;
  // A field for a number does not tell where in it the cursor is.
  const from = element.selectionStart ?? value.length;
  const to = element.selectionEnd ?? value.length;
  const code = boxesOf(element, kindOf);

  // The fields after this one that a page moves the cursor on to as each of
  // them is full.
  const goesOnIn = () => {
    // The whole group is masked, but the cursor is followed only through
    // consecutive boxes already known to the person, starting with this one.
    const inputs = code?.inputs ?? Array.from((element.form ?? element.getRootNode()).querySelectorAll("input"));
    // The parts of one code are as long as each other: a number of another
    // length, as an account's beside a PIN, is asked for by itself.
    const limited = (field) => field.maxLength > 1 && field.type !== "password"
      && field.maxLength === element.maxLength
      && field.type === element.type && field.inputMode === element.inputMode && kindOf(field) === "kept";
    if (!code && !(input && limited(element))) return [];
    const belongs = (field) => code ? code.group.includes(field) : limited(field);
    const after = [];
    for (const field of inputs.slice(inputs.indexOf(element) + 1)) {
      if (!controls.numbers.has(field) || !belongs(field) || field.form !== element.form) break;
      after.push(part(field, code ? 1 : Math.max(field.maxLength - field.value.length, 0)));
    }
    return after;
  };
  const most = code ? 1 : element.maxLength > 0 ? element.maxLength : null;
  const room = most === null ? null : Math.max(most - (value.length - (to - from)), 0);

  return {
    kind,
    parts: [part(element, room), ...goesOnIn()],
    // The selection offsets and slice both count UTF-16 code units.
    around: value ? [value.slice(0, from), value.slice(to)] : null,
    value,
    limit: element.maxLength > 0 ? element.maxLength : null,
    boxes: code && { values: code.group.map((box) => box.value), at: code.group.indexOf(element) },
  };
}
