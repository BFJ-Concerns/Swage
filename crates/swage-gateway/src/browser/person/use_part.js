// Act on a control `read_parts.js` gave a reference to, in the same world.
// The answer says what is left for the browser to do:
//
// - "gone": the control is no longer on the page;
// - "done": nothing;
// - "ready": the control was given the cursor, where it takes one, and has
//   yet to be used;
// - "ready whole": the same, for a field whose value is set in one go and not
//   typed;
// - "type": the control has the cursor, and typing goes in it. To fill it,
//   what was in it is selected, so that the new text takes its place;
// - "elsewhere": the cursor is not in the control, which was asked about and
//   not acted on;
// - "Enter" or " ": the control has the cursor and that key uses it, as it
//   would from a keyboard. A page can tell such a press from one a script
//   made, and some take only the first.
//
// A control is made ready and used by a call for each. A page may answer the
// first with a message, and only the second is a use of the control.
(mark, number, act, value) => {
  const controls = globalThis.swageControls;
  if (controls?.mark !== mark) return "gone";

  if (act === "ask" || act === "ask to replace") {
    const element = controls.withCursor();
    if (!element || controls.numbers.get(element) !== number) return "elsewhere";
    if (act === "ask to replace") element.select?.();
    return "type";
  }

  const element = controls.shown.get(number)?.deref();
  if (!element?.isConnected) return "gone";
  const changed = () => {
    element.dispatchEvent(new Event("input", { bubbles: true, composed: true }));
    element.dispatchEvent(new Event("change", { bubbles: true }));
  };
  const hasCursor = () => element.getRootNode().activeElement === element;
  const SET_WHOLE = ["date", "time", "datetime-local", "month", "week", "color", "range"];
  const setWhole = element.tagName === "INPUT" && SET_WHOLE.includes(element.type);

  if (act === "ready" || act === "enter") {
    element.scrollIntoView({ block: "center", inline: "nearest" });
    element.focus();
    if (act === "enter") return hasCursor() ? "type" : "gone";
    return setWhole ? "ready whole" : "ready";
  }

  if (act === "choose") {
    if (!element.options?.[value]) return "gone";
    element.selectedIndex = value;
    changed();
    return "done";
  }

  if (act === "fill") {
    if (setWhole) {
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
