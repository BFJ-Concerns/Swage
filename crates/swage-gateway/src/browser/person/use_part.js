// Act on a control `read_parts.js` gave a reference to, in the same world.
// The answer says what is left for the browser to do:
//
// - "gone": the control is no longer on the page;
// - "done": nothing;
// - "type": the control has the cursor and what was in it is selected, so
//   typing puts the new text in its place;
// - "elsewhere": the cursor is not in the control, which was asked about and
//   not acted on;
// - "Enter" or " ": the control has the cursor and that key uses it, as it
//   would from a keyboard. A page can tell such a press from one a script
//   made, and some take only the first.
(mark, number, act, value) => {
  const known = globalThis.swageParts;
  const element = known?.mark === mark ? known.elements.get(number)?.deref() : undefined;
  if (!element?.isConnected) return "gone";
  const changed = () => {
    element.dispatchEvent(new Event("input", { bubbles: true, composed: true }));
    element.dispatchEvent(new Event("change", { bubbles: true }));
  };
  const hasCursor = () => element.getRootNode().activeElement === element;

  if (act === "ask") return document.hasFocus() && hasCursor() ? "type" : "elsewhere";

  element.scrollIntoView({ block: "center", inline: "nearest" });
  element.focus();

  if (act === "choose") {
    if (!element.options?.[value]) return "gone";
    element.selectedIndex = value;
    changed();
    return "done";
  }

  if (act === "enter") return hasCursor() ? "type" : "gone";

  if (act === "fill") {
    const SET_WHOLE = ["date", "time", "datetime-local", "month", "week", "color", "range"];
    if (element.tagName === "INPUT" && SET_WHOLE.includes(element.type)) {
      element.value = value;
      changed();
      return "done";
    }
    if (!hasCursor()) return "gone";
    if (element.isContentEditable) getSelection().selectAllChildren(element);
    else element.select();
    return "type";
  }

  if (hasCursor()) {
    if (element.tagName === "BUTTON" || element.tagName === "SUMMARY") return "Enter";
    if (element.tagName === "A" && element.hasAttribute("href")) return "Enter";
    if (element.isContentEditable) return "Enter";
    if (element.tagName === "INPUT") {
      return element.type === "checkbox" || element.type === "radio" ? " " : "Enter";
    }
  }
  element.click();
  return "done";
}
