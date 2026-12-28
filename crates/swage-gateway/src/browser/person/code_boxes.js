// The boxes of a code that `element` is one of: `group`, in the page's order,
// and `inputs`, every field of the form they are in. Null where it is not one.
//
// Some pages limit each box to its character, and others move the cursor on
// instead, so boxes are known by being alike and holding no more than one.
// The first may be another: some pages give it room for the whole code, for a
// phone to fill in.
(element, kindOf) => {
  if (element?.tagName !== "INPUT") return null;
  const inputs = Array.from((element.form ?? element.getRootNode()).querySelectorAll("input"));
  const holdsOne = (field) => [...field.value].length <= 1 && kindOf(field) === "kept";
  const boxesLike = (box) => {
    if (!box || box.maxLength > 1) return null;
    const limited = box.maxLength === 1;
    // A password and the same again are two fields with no limit.
    if (!limited && box.type === "password") return null;
    const boxes = inputs.filter((other) => other.type === box.type && other.maxLength === box.maxLength
      && other.inputMode === box.inputMode && holdsOne(other));
    if (!boxes.includes(box) || boxes.length < (limited ? 2 : 3)) return null;
    const before = inputs[inputs.indexOf(boxes[0]) - 1];
    return before?.maxLength === boxes.length + 1 && holdsOne(before) ? [before, ...boxes] : boxes;
  };
  const group = boxesLike(element) ?? boxesLike(inputs[inputs.indexOf(element) + 1]);
  return group?.includes(element) ? { group, inputs } : null;
}
