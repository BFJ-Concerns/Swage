// The boxes of a code that `element` is one of: `group`, in the page's order,
// and `inputs`, every field of the form they are in. Null where it is not one.
//
// Some pages limit each box to its character, and others move the cursor on
// instead, so boxes are known by being alike and holding no more than one.
(element, kindOf) => {
  if (element?.tagName !== "INPUT" || element.maxLength > 1) return null;
  const limited = element.maxLength === 1;
  // A password and the same again are two fields with no limit.
  if (!limited && element.type === "password") return null;
  const alike = (other) => other.type === element.type && other.maxLength === element.maxLength
    && other.inputMode === element.inputMode && [...other.value].length <= 1 && kindOf(other) === "kept";
  const inputs = Array.from((element.form ?? element.getRootNode()).querySelectorAll("input"));
  const group = inputs.filter(alike);
  return group.includes(element) && group.length >= (limited ? 2 : 3) ? { group, inputs } : null;
}
