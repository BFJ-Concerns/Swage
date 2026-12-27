// What Swage's world of a document keeps about the document's controls, made
// the first time it is asked for. Each script that runs in that world is
// given it.
//
// `context` names the world, and with the world's mark and an element's
// number makes the element's reference. An element keeps its number for as
// long as the document lasts.
(context) => (globalThis.swageControls ??= {
  mark: Array.from(crypto.getRandomValues(new Uint8Array(8)), (byte) =>
    byte.toString(16).padStart(2, "0")).join(""),
  numbers: new WeakMap(),
  next: 1,
  // The controls a client was last shown, by number.
  shown: new Map(),
  numberOf(element) {
    if (!this.numbers.has(element)) this.numbers.set(element, this.next++);
    return this.numbers.get(element);
  },
  referenceTo(element) { return `${context}-${this.mark}-${this.numberOf(element)}`; },
  // The element that has the page's cursor, or null where it is in another
  // document. A frame has it for as long as anything in the frame does.
  withCursor() {
    let element = document.activeElement;
    while (element?.shadowRoot?.activeElement) element = element.shadowRoot.activeElement;
    return document.hasFocus() ? element : null;
  },
})
