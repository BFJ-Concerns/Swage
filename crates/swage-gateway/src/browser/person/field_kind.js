// What kind of field `element` is, as far as what is typed in it goes:
//
// - "open": an ordinary one, such as a name or an email address, which the
//   agent reads as it reads the rest of the page;
// - "kept": one for a password or a code, or one that does not tell. What is
//   typed there is kept from the agent.
//
// Runs in Swage's own world of the document, which remembers each field it
// has told is kept: a page that shows a password on request makes its field
// one for text, and it is kept all the same.
(element) => {
  const tag = element?.tagName;
  if (tag === "SELECT") return "open";
  const input = tag === "INPUT";
  if (!input && tag !== "TEXTAREA" && !element?.isContentEditable) return "kept";

  // Whether `pattern` names digits and nothing else that could be written.
  const takesDigitsOnly = (pattern) =>
    /\\d|0-9/.test(pattern) && !/[a-z.]/i.test(pattern.replace(/\\[ds]/g, ""));

  const kept = () => {
    if (input && element.type === "password") return true;
    if ((getComputedStyle(element).webkitTextSecurity || "none") !== "none") return true;

    const purposes = (element.getAttribute("autocomplete") ?? "").toLowerCase().split(/\s+/)
      .filter((purpose) => !["", "on", "off"].includes(purpose));
    const SECRET = ["one-time-code", "current-password", "new-password"];
    if (purposes.some((purpose) => SECRET.includes(purpose))) return true;
    if (purposes.length > 0) return false;

    // Digits, or a single character, wanted for a purpose the page does not
    // give, are how many pages ask for a code.
    const digits = (input && (["number", "tel"].includes(element.type) || takesDigitsOnly(element.pattern)))
      || ["numeric", "decimal", "tel"].includes(element.inputMode);
    return digits || element.maxLength === 1;
  };

  const known = (globalThis.swageKept ??= new WeakSet());
  if (!known.has(element) && kept()) known.add(element);
  return known.has(element) ? "kept" : "open";
}
