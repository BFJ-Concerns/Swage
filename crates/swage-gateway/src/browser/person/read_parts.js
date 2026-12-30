// Read one document of a page into the parts a person's client builds its own
// controls from (`BrowserPagePart`). Runs in a world of its own, which shares
// the document with the page and none of its scripts' objects.
//
// `controls` gives each control its reference. That lasts as long as the
// document, so a control a client is showing goes on meaning the same one
// while the page changes around it.
//
// `kindOf` tells a field's kind, and remembers one it has seen hide what is
// typed in it.
//
// `boxesOf` gives the fields a code is spread over, where one is among them.
(controls, limit, kindOf, boxesOf) => {
  const LONGEST_TEXT = 2000;
  const MOST_OPTIONS = 400;
  // A page with more fields without names than this is asking for no code.
  const MOST_BOXES = 40;

  controls.shown = new Map();

  const parts = [];
  let missing = false;
  let frames = 0;
  let text = "";

  const tidy = (value) => (value ?? "").replace(/\s+/g, " ").trim().slice(0, LONGEST_TEXT);

  const add = (part) => {
    if (parts.length < limit) parts.push(part);
    else missing = true;
  };

  const endText = () => {
    const said = tidy(text);
    text = "";
    if (said) add({ kind: "text", text: said });
  };

  const referenceTo = (element) => {
    controls.shown.set(controls.numberOf(element), new WeakRef(element));
    return controls.referenceTo(element);
  };

  const textOfIds = (element, attribute) => {
    const ids = element.getAttribute(attribute);
    if (!ids) return "";
    const root = element.getRootNode();
    return tidy(ids.split(/\s+/).map((id) => {
      const named = root.getElementById?.(id);
      return named ? named.innerText || named.textContent : "";
    }).join(" "));
  };

  const pictureNames = (element) =>
    Array.from(element.querySelectorAll?.("img[alt], svg[aria-label], svg title") ?? [], (picture) =>
      picture.getAttribute("alt") ?? picture.getAttribute("aria-label") ?? picture.textContent).join(" ");

  // The words of a control's label, without the control's own where the label
  // is around it: a list's choices are no part of what the list is called.
  const wordsOf = (label, element) => {
    if (!label.contains(element) || element.childNodes.length === 0) return label.innerText;
    const words = [];
    const texts = document.createTreeWalker(label, NodeFilter.SHOW_TEXT);
    while (texts.nextNode()) {
      const text = texts.currentNode;
      if (!element.contains(text) && text.parentElement.checkVisibility()) words.push(text.data);
    }
    return words.join(" ");
  };

  // What a person would call a control: the page's own names for it first.
  const nameOf = (element, ownText) =>
    textOfIds(element, "aria-labelledby")
    || tidy(element.getAttribute("aria-label"))
    || tidy(Array.from(element.labels ?? [], (label) => wordsOf(label, element)).join(" "))
    || (ownText ? tidy(element.innerText) || tidy(pictureNames(element)) : "")
    || tidy(element.getAttribute("alt"))
    || tidy(element.getAttribute("title"))
    || tidy(element.getAttribute("placeholder"))
    || tidy(element.getAttribute("aria-placeholder"));

  const isDisabled = (element) =>
    element.matches(":disabled") || element.getAttribute("aria-disabled") === "true";

  const focused = controls.withCursor();

  const button = (element, name) =>
    add({ kind: "button", reference: referenceTo(element), text: name, disabled: isDisabled(element) });

  const check = (element, checked, single) =>
    add({
      kind: "check",
      reference: referenceTo(element),
      label: nameOf(element, element.tagName !== "INPUT"),
      checked,
      single,
      disabled: isDisabled(element),
    });

  // The part of each field, for those with no name to be told apart by.
  const fields = new Map();

  const field = (element, value, type, multiline) => {
    // Hidden as it is typed, by the field's kind or by how the page draws it.
    const secret = type === "password" || (getComputedStyle(element).webkitTextSecurity || "none") !== "none";
    kindOf(element);
    const part = {
      kind: "field",
      reference: referenceTo(element),
      label: nameOf(element, false),
      hint: textOfIds(element, "aria-describedby") || null,
      // All of it, however long: what the person types replaces the whole.
      value: secret ? null : value,
      filled: value !== "",
      secret,
      input_type: type,
      autocomplete: tidy(element.getAttribute("autocomplete")) || null,
      input_mode: tidy(element.getAttribute("inputmode")) || null,
      multiline,
      required: element.required === true || element.getAttribute("aria-required") === "true",
      disabled: isDisabled(element) || element.readOnly === true,
      invalid: element.getAttribute("aria-invalid") === "true",
      focused: element === focused,
      place: null,
    };
    fields.set(element, part);
    add(part);
  };

  // Give each field without a name its place among the boxes of its code, or
  // else among the fields without names that are asked for with it.
  const placeUnnamed = () => {
    const unnamed = Array.from(fields.keys()).filter((element) => !fields.get(element).label);
    const number = (element, group) => {
      if (group.length < 2) return;
      fields.get(element).place = { number: group.indexOf(element) + 1, of: group.length };
    };
    const ordinary = [];
    for (const element of unnamed) {
      const code = unnamed.length <= MOST_BOXES ? boxesOf(element, kindOf) : null;
      if (code) number(element, code.group.filter((box) => fields.has(box)));
      else ordinary.push(element);
    }
    const together = Map.groupBy(ordinary, (element) => element.form ?? element.getRootNode());
    for (const group of together.values()) {
      for (const element of group) number(element, group);
    }
  };

  const BUTTON_ROLES = new Set(["button", "tab", "menuitem", "option"]);
  const CHECK_ROLES = new Set(["checkbox", "radio", "switch", "menuitemcheckbox", "menuitemradio"]);

  // Add the part a control makes. False for anything that is not one.
  const control = (element) => {
    const tag = element.tagName;
    const role = element.getAttribute("role") ?? "";
    if (tag === "INPUT") {
      const type = element.type;
      if (type === "hidden") return true;
      if (type === "checkbox" || type === "radio") {
        check(element, element.checked, type === "radio");
      } else if (type === "submit" || type === "button" || type === "reset" || type === "image") {
        const fallback = { submit: "Submit", reset: "Reset" }[type] ?? "";
        button(element, nameOf(element, false) || tidy(element.value) || fallback);
      } else if (type === "file") {
        missing = true;
      } else {
        field(element, element.value, type, false);
      }
      return true;
    }
    if (tag === "TEXTAREA") {
      field(element, element.value, "text", true);
      return true;
    }
    if (tag === "SELECT") {
      const options = Array.from(element.options);
      if (options.length > MOST_OPTIONS) missing = true;
      add({
        kind: "choice",
        reference: referenceTo(element),
        label: nameOf(element, false),
        options: options.slice(0, MOST_OPTIONS).map((option) => ({
          text: tidy(option.label || option.text),
          chosen: option.selected,
          disabled: option.disabled || option.parentElement?.disabled === true,
        })),
        disabled: isDisabled(element),
      });
      return true;
    }
    if (element.isContentEditable && !element.parentElement?.isContentEditable) {
      field(element, element.innerText, "text", element.getAttribute("aria-multiline") === "true");
      return true;
    }
    if (CHECK_ROLES.has(role)) {
      check(element, element.getAttribute("aria-checked") === "true", role.endsWith("radio"));
      return true;
    }
    if (tag === "BUTTON" || tag === "SUMMARY" || BUTTON_ROLES.has(role)) {
      button(element, nameOf(element, true));
      return true;
    }
    if ((tag === "A" && element.hasAttribute("href")) || role === "link") {
      add({ kind: "link", reference: referenceTo(element), text: nameOf(element, true) });
      return true;
    }
    // Something a page made to be used without saying what it is.
    if (!role && element.tabIndex >= 0 && element.hasAttribute("tabindex")
        && !element.querySelector("a, button, input, select, textarea, [tabindex]")
        && nameOf(element, true)) {
      button(element, nameOf(element, true));
      return true;
    }
    return false;
  };

  const SKIPPED = new Set(["SCRIPT", "STYLE", "NOSCRIPT", "TEMPLATE", "HEAD", "OBJECT", "EMBED"]);
  const FRAMES = new Set(["IFRAME", "FRAME"]);

  const childrenOf = (element) => {
    if (element.shadowRoot) return element.shadowRoot.childNodes;
    if (element.tagName === "SLOT") {
      const assigned = element.assignedNodes();
      if (assigned.length > 0) return assigned;
    }
    return element.childNodes;
  };

  // `said` is whether the text here has been given already, as part of a
  // heading or as a control's name.
  const walk = (node, said) => {
    if (node.nodeType === Node.TEXT_NODE) {
      if (!said) text += node.data;
      return;
    }
    if (node.nodeType !== Node.ELEMENT_NODE || SKIPPED.has(node.tagName)) return;
    if (node.getAttribute("aria-hidden") === "true") return;
    const style = getComputedStyle(node);
    // An element with no box of its own, as a slot is, still shows its
    // children, though `checkVisibility` says it does not.
    if (style.display !== "contents" && !node.checkVisibility()) return;
    const shown = style.visibility === "visible";
    if (FRAMES.has(node.tagName)) {
      const box = node.getBoundingClientRect();
      if (shown && box.width > 1 && box.height > 1) frames += 1;
      return;
    }
    if (node instanceof SVGElement) {
      if (shown && !said) text += ` ${node.getAttribute("aria-label") ?? ""} `;
      return;
    }
    if (shown) {
      const partsBefore = parts.length;
      if (control(node)) {
        // Text that ran up to the control comes before it.
        const made = parts.splice(partsBefore);
        endText();
        for (const part of made) add(part);
        return;
      }
      if (node.tagName === "IMG") {
        if (!said) text += ` ${node.getAttribute("alt") ?? ""} `;
        return;
      }
      if (node.tagName === "BR") {
        text += " ";
        return;
      }
      const role = node.getAttribute("role") ?? "";
      const level = /^H([1-6])$/.exec(node.tagName)?.[1]
        ?? (role === "heading" ? node.getAttribute("aria-level") ?? "2" : null);
      const announced = role === "alert" || node.getAttribute("aria-live") === "assertive";
      if (!said && (level || announced)) {
        endText();
        const words = tidy(node.innerText);
        if (words) {
          add(level
            ? { kind: "heading", level: Math.min(Math.max(Number(level) || 2, 1), 6), text: words }
            : { kind: "alert", text: words });
        }
        for (const child of childrenOf(node)) walk(child, true);
        return;
      }
    }
    // A label's words are the name of the control it is for.
    const names = node.tagName === "LABEL" && node.control != null;
    const block = !style.display.startsWith("inline") && style.display !== "contents";
    if (block) endText();
    for (const child of childrenOf(node)) walk(child, said || names || !shown);
    if (block) endText();
    else text += " ";
  };

  if (document.body) walk(document.body, false);
  endText();
  placeUnnamed();
  return {
    parts,
    missing,
    frames,
    shown: innerWidth > 1 && innerHeight > 1,
    title: document.title,
  };
}
