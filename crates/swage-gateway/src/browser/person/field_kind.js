// What kind of field `element` is, as far as what is typed in it goes:
//
// - "open": an ordinary one, such as a name or an email address, which the
//   agent reads as it reads the rest of the page;
// - "kept": one for a password or a code, or one that does not tell. What is
//   typed there is kept from the agent.
(element) => {
  const tag = element?.tagName;
  if (tag === "SELECT") return "open";
  const input = tag === "INPUT";
  if (!input && tag !== "TEXTAREA" && !element?.isContentEditable) return "kept";

  // A page that shows the password on request makes it a field for text.
  const hidden = (globalThis.swageHidden ??= new WeakSet());
  if (input && element.type === "password") hidden.add(element);
  if (hidden.has(element)) return "kept";
  if ((getComputedStyle(element).webkitTextSecurity || "none") !== "none") return "kept";

  const purposes = (element.getAttribute("autocomplete") ?? "").toLowerCase().split(/\s+/)
    .filter((purpose) => !["", "on", "off"].includes(purpose));
  const SECRET = ["one-time-code", "current-password", "new-password"];
  if (purposes.some((purpose) => SECRET.includes(purpose))) return "kept";
  if (!input || purposes.length > 0) return "open";

  // Digits, or a single character, wanted for a purpose the page does not
  // give, are how many pages ask for a code.
  const digits = ["number", "tel"].includes(element.type)
    || ["numeric", "decimal", "tel"].includes(element.inputMode);
  return digits || element.maxLength === 1 ? "kept" : "open";
}
