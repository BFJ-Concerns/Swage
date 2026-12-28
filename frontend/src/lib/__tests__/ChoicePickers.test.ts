// @vitest-environment jsdom
import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { fromStore, writable } from "svelte/store";
import ChoiceCombobox from "../components/choices/ChoiceCombobox.svelte";
import ChoiceField from "../components/choices/ChoiceField.svelte";
import ChoiceList from "../components/choices/ChoiceList.svelte";
import ToolBundles from "../components/settings/ToolBundles.svelte";
import type { SettingsChoice } from "../settings-choices";

const tools: SettingsChoice[] = [
  { value: "shell", description: "Runs a command on the machine.", group: "Built in" },
  { value: "web_search", description: "Searches the web for pages.", group: "Built in" },
  { value: "notes_search", description: "Finds a note by what it says.", group: "From the plugin notes" },
];
const models: SettingsChoice[] = [
  { value: "local/fast", label: "Quick one", description: "small on local", group: "local" },
  { value: "local/deep", description: "large on local", group: "local" },
];

let component: ReturnType<typeof mount> | undefined;
afterEach(() => {
  if (component) unmount(component);
  component = undefined;
  document.body.innerHTML = "";
});

const field = (name?: string) => document.querySelector<HTMLInputElement>(name ? `[role="combobox"][aria-label="${name}"]` : '[role="combobox"]')!;
const options = () => [...document.querySelectorAll<HTMLElement>('[role="option"]')];
const names = () => options().map((option) => option.querySelector("strong")!.textContent);
function typeInto(input: HTMLInputElement, text: string): void {
  input.value = text;
  input.dispatchEvent(new Event("input", { bubbles: true }));
  flushSync();
}
function press(input: HTMLInputElement, key: string): KeyboardEvent {
  const event = new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true });
  input.dispatchEvent(event);
  flushSync();
  return event;
}
function leave(input: HTMLInputElement): void {
  input.dispatchEvent(new Event("change", { bubbles: true }));
  input.dispatchEvent(new FocusEvent("blur"));
  flushSync();
}

describe("the field that finds a choice", () => {
  it("is a combobox that says what its list holds and which choice is marked", () => {
    component = mount(ChoiceCombobox, { target: document.body, props: { id: "tool", label: "Tool", choices: tools, onpick: vi.fn() } });
    flushSync();
    expect(field()).toHaveAccessibleName("Tool");
    expect(field()).toHaveAttribute("aria-autocomplete", "list");
    expect(field()).toHaveAttribute("aria-expanded", "false");
    expect(document.querySelector('[role="listbox"]')).toBeNull();

    press(field(), "ArrowDown");
    const list = document.querySelector('[role="listbox"]')!;
    expect(field()).toHaveAttribute("aria-expanded", "true");
    expect(field()).toHaveAttribute("aria-controls", list.id);
    expect(list).toHaveAccessibleName("Tool");
    expect([...list.querySelectorAll('[role="group"]')].map((group) => group.getAttribute("aria-label")))
      .toEqual(["Built in", "From the plugin notes"]);
    expect(names()).toEqual(["shell", "web_search", "notes_search"]);
    expect(options()[0]).toHaveTextContent("Runs a command on the machine.");
    expect(field()).toHaveAttribute("aria-activedescendant", options()[0].id);
    expect(options().map((option) => option.getAttribute("aria-selected"))).toEqual(["true", "false", "false"]);
    expect(document.querySelector('[role="status"]')).toHaveTextContent("3 choices");
  });

  it("finds a tool by what it does and takes the one marked on Enter", () => {
    const onpick = vi.fn();
    component = mount(ChoiceCombobox, { target: document.body, props: { id: "tool", label: "Tool", choices: tools, onpick } });
    flushSync();
    typeInto(field(), "note");
    expect(names()).toEqual(["notes_search"]);
    expect(document.querySelector('[role="status"]')).toHaveTextContent("1 choice");
    expect(onpick).not.toHaveBeenCalled();

    const enter = press(field(), "Enter");
    expect(enter.defaultPrevented).toBe(true);
    expect(onpick).toHaveBeenCalledExactlyOnceWith("notes_search");
    expect(document.querySelector('[role="listbox"]')).toBeNull();
    expect(field().value).toBe("");
  });

  it("moves the mark with the arrow keys, round the ends of the list", () => {
    const onpick = vi.fn();
    component = mount(ChoiceCombobox, { target: document.body, props: { id: "tool", label: "Tool", choices: tools, onpick } });
    flushSync();
    press(field(), "ArrowDown");
    press(field(), "ArrowUp");
    expect(field()).toHaveAttribute("aria-activedescendant", options()[2].id);
    press(field(), "ArrowDown");
    press(field(), "ArrowDown");
    expect(field()).toHaveAttribute("aria-activedescendant", options()[1].id);
    press(field(), "Enter");
    expect(onpick).toHaveBeenCalledExactlyOnceWith("web_search");
  });

  it("takes the match of what was typed before the installation's offer was read, and what was typed where nothing matches", () => {
    for (const [words, taken] of [["on the machine", "shell"], ["browser_*", "browser_*"]]) {
      const offer = writable<SettingsChoice[] | null>(null);
      const source = fromStore(offer);
      const onchange = vi.fn();
      component = mount(ChoiceList, { target: document.body, props: {
        id: "deny", label: "Deny", values: [], emptyWords: "None.", allowOther: true, onchange,
        get choices() { return source.current ?? []; }, get known() { return source.current !== null; },
      } });
      flushSync();
      typeInto(field(), words);
      offer.set(tools);
      flushSync();
      press(field(), "Enter");
      expect(onchange).toHaveBeenLastCalledWith([taken]);
      unmount(component);
      component = undefined;
    }
  });

  it.each(["opened", "moved", "typed"] as const)("does not redirect Enter when a choice disappears (%s)", mode => {
    const list = writable(tools);
    const source = fromStore(list);
    const onpick = vi.fn();
    component = mount(ChoiceCombobox, { target: document.body, props: {
      id: "tool", label: "Tool", get choices() { return source.current; }, onpick, allowOther: true,
    } });
    flushSync();
    press(field(), "ArrowDown");
    if (mode === "moved") press(field(), "ArrowDown");
    if (mode === "typed") {
      typeInto(field(), "search");
      press(field(), "ArrowUp");
      list.set([...tools, { value: "search" }]);
    } else list.set([tools[2]]);
    flushSync();
    expect(field()).not.toHaveAttribute("aria-activedescendant");
    expect(press(field(), "Enter").defaultPrevented).toBe(true);
    expect(onpick).not.toHaveBeenCalled();
    press(field(), "ArrowDown");
    press(field(), "Enter");
    expect(onpick).toHaveBeenCalledTimes(1);
  });

  it("opens on the saved voice when two voices share a label", () => {
    const onchange = vi.fn();
    component = mount(ChoiceField, { target: document.body, props: {
      id: "voice", label: "Voice", value: "second", onchange,
      choices: ["first", "second"].map(value => ({ value, label: "Narrator" })),
    } });
    flushSync();
    press(field(), "ArrowDown");
    expect(field()).toHaveAttribute("aria-activedescendant", options()[1].id);
    press(field(), "Enter");
    expect(onchange).toHaveBeenCalledExactlyOnceWith("second");
  });

  it("opens on the choice it shows, and takes a choice that is clicked", () => {
    const onpick = vi.fn();
    component = mount(ChoiceCombobox, { target: document.body, props: { id: "tool", label: "Tool", choices: tools, text: "web_search", onpick } });
    flushSync();
    expect(field().value).toBe("web_search");
    field().click();
    flushSync();
    expect(field()).toHaveAttribute("aria-activedescendant", options()[1].id);
    options()[0].click();
    flushSync();
    expect(onpick).toHaveBeenCalledExactlyOnceWith("shell");
  });

  it("closes on Escape without taking anything, then puts back what it showed", () => {
    const onpick = vi.fn();
    component = mount(ChoiceCombobox, { target: document.body, props: { id: "tool", label: "Tool", choices: tools, text: "shell", onpick } });
    flushSync();
    typeInto(field(), "web");
    expect(press(field(), "Escape").defaultPrevented).toBe(true);
    expect(document.querySelector('[role="listbox"]')).toBeNull();
    expect(field().value).toBe("web");
    press(field(), "Escape");
    expect(field().value).toBe("shell");
    expect(onpick).not.toHaveBeenCalled();
    // With nothing typed and the list shut, Escape is left to whatever holds the field.
    expect(press(field(), "Escape").defaultPrevented).toBe(false);
  });

  it("takes what was typed as it stands only where the setting takes more than the list holds", () => {
    const onpick = vi.fn();
    component = mount(ChoiceCombobox, {
      target: document.body,
      props: { id: "tool", label: "Tool", choices: tools, allowOther: true, otherVerb: "Add", onpick },
    });
    flushSync();
    typeInto(field(), "browser_*");
    expect(names()).toEqual(["Add “browser_*”"]);
    press(field(), "Enter");
    expect(onpick).toHaveBeenCalledExactlyOnceWith("browser_*");

    // A name the list holds is offered as itself, not as something outside it.
    typeInto(field(), "shell");
    expect(names()).toEqual(["shell"]);
    unmount(component);
    document.body.innerHTML = "";

    component = mount(ChoiceCombobox, { target: document.body, props: { id: "tool", label: "Tool", choices: tools, text: "shell", onpick } });
    flushSync();
    onpick.mockClear();
    typeInto(field(), "browser_*");
    expect(options()).toEqual([]);
    expect(document.body).toHaveTextContent("Nothing offered here matches.");
    press(field(), "Enter");
    expect(onpick).not.toHaveBeenCalled();
    expect(field().value).toBe("shell");
  });

  it("says so when the installation offers nothing", () => {
    component = mount(ChoiceCombobox, { target: document.body, props: { id: "tool", label: "Tool", choices: [], onpick: vi.fn() } });
    flushSync();
    press(field(), "ArrowDown");
    expect(document.body).toHaveTextContent("Nothing is offered here.");
  });
});

describe("a setting that holds one choice", () => {
  it("shows the chosen model by its own name and says what it is", () => {
    component = mount(ChoiceField, { target: document.body, props: { id: "judge", label: "Judge model", value: "local/fast", choices: models, onchange: vi.fn() } });
    flushSync();
    expect(field().value).toBe("Quick one");
    expect(field()).toHaveAccessibleDescription("small on local");
    press(field(), "ArrowDown");
    expect(options()[0]).toHaveTextContent("Quick one");
    expect(options()[0].querySelector(".held")).toHaveTextContent("local/fast");
  });

  it("takes a typed name, a typed own name, or other text when the field is left", () => {
    const onchange = vi.fn();
    component = mount(ChoiceField, {
      target: document.body,
      props: { id: "judge", label: "Judge model", value: "", choices: models, allowOther: true, emptyWords: "No judge", onchange },
    });
    flushSync();
    expect(field().placeholder).toBe("No judge");
    typeInto(field(), "quick one");
    expect(onchange).not.toHaveBeenCalled();
    leave(field());
    expect(onchange).toHaveBeenLastCalledWith("local/fast");
    typeInto(field(), "elsewhere/unlisted");
    leave(field());
    expect(onchange).toHaveBeenLastCalledWith("elsewhere/unlisted");
    expect(onchange).toHaveBeenCalledTimes(2);
  });

  it("says a saved value the list does not hold stays until another is chosen", () => {
    component = mount(ChoiceField, {
      target: document.body,
      props: { id: "judge", label: "Judge model", value: "elsewhere/unlisted", choices: models, allowOther: true, emptyWords: "No judge", onchange: vi.fn() },
    });
    flushSync();
    expect(field().value).toBe("elsewhere/unlisted");
    expect(field()).toHaveAccessibleDescription("“elsewhere/unlisted” is not among what is offered here now. It stays as it is until you choose another.");
  });

  it("says a saved choice is no longer offered, and lets it be replaced or cleared", () => {
    const onchange = vi.fn();
    component = mount(ChoiceField, {
      target: document.body,
      props: { id: "writer", label: "Writer model", value: "local/gone", choices: models, emptyWords: "Conversation model", onchange },
    });
    flushSync();
    expect(field()).toHaveAccessibleDescription("“local/gone” is no longer offered here. Choose another, or clear it.");
    typeInto(field(), "deep");
    press(field(), "Enter");
    expect(onchange).toHaveBeenLastCalledWith("local/deep");
    document.querySelector<HTMLButtonElement>('button[aria-label="Clear Writer model"]')!.click();
    expect(onchange).toHaveBeenLastCalledWith("");
    // Text that names nothing offered is not taken, and emptying the field clears it.
    typeInto(field(), "local/unheard-of");
    leave(field());
    expect(onchange).toHaveBeenCalledTimes(2);
    typeInto(field(), "");
    leave(field());
    expect(onchange).toHaveBeenCalledTimes(3);
    expect(onchange).toHaveBeenLastCalledWith("");
  });

  it("says nothing against a saved choice before the installation's offer is read", () => {
    component = mount(ChoiceField, {
      target: document.body,
      props: { id: "writer", label: "Writer model", value: "local/gone", choices: [], known: false, onchange: vi.fn() },
    });
    flushSync();
    expect(document.body).not.toHaveTextContent("offered");
    expect(document.querySelector('button[aria-label="Clear Writer model"]')).toBeNull();
  });

  it("goes back to what it held when a setting that always holds a choice is emptied", () => {
    const onchange = vi.fn();
    component = mount(ChoiceField, {
      target: document.body,
      props: { id: "assembly", label: "Context assembly", value: "default", choices: [{ value: "default" }], allowOther: true, onchange },
    });
    flushSync();
    typeInto(field(), " ");
    leave(field());
    expect(onchange).not.toHaveBeenCalled();
    expect(field().value).toBe("default");
  });
});

describe("a setting that holds several choices", () => {
  function list(values: string[], onchange = vi.fn(), more: Record<string, unknown> = {}) {
    component = mount(ChoiceList, {
      target: document.body,
      props: { id: "deny", label: "Tool deny rules", values, choices: tools, allowOther: true, emptyWords: "No tool is withheld.", onchange, ...more },
    });
    flushSync();
    return onchange;
  }
  const entries = () => [...document.querySelectorAll("li .what")].map((entry) => entry.textContent!.replace(/\s+/g, " ").trim());

  it("lists each entry with what it does, what a pattern means, and which the installation lacks", () => {
    list(["shell", "browser_*", "gone_tool"], vi.fn(), {
      describeOther: (value: string) => value.includes("*") ? "A pattern." : null,
    });
    expect(document.querySelector('[role="group"]')).toHaveAccessibleName("Tool deny rules");
    expect(entries()).toEqual([
      "shell Runs a command on the machine.",
      "browser_* A pattern.",
      "gone_tool Not among what is offered here now.",
    ]);
    expect(field()).toHaveAccessibleName("Add to Tool deny rules");
  });

  it("adds a tool found in the list, offers only what is not yet in it, and takes an entry off", () => {
    const onchange = list(["shell"]);
    press(field(), "ArrowDown");
    expect(names()).toEqual(["web_search", "notes_search"]);
    typeInto(field(), "pages");
    press(field(), "Enter");
    expect(onchange).toHaveBeenLastCalledWith(["shell", "web_search"]);
    expect(field().value).toBe("");

    typeInto(field(), "browser_*");
    press(field(), "Enter");
    expect(onchange).toHaveBeenLastCalledWith(["shell", "browser_*"]);

    // An entry already in the list is not added twice.
    typeInto(field(), "shell");
    press(field(), "Enter");
    expect(onchange).toHaveBeenCalledTimes(2);

    document.querySelector<HTMLButtonElement>('button[aria-label="Remove shell from Tool deny rules"]')!.click();
    expect(onchange).toHaveBeenLastCalledWith([]);
  });

  it("lists an entry the saved list holds twice once, and leaves it once after a change", () => {
    const onchange = list(["shell", "browser_*", "shell", "browser_*"]);
    expect(entries()).toEqual(["shell Runs a command on the machine.", "browser_* Not among what is offered here now."]);
    press(field(), "ArrowDown");
    expect(names()).toEqual(["web_search", "notes_search"]);
    typeInto(field(), "pages");
    press(field(), "Enter");
    expect(onchange).toHaveBeenLastCalledWith(["shell", "browser_*", "web_search"]);
    document.querySelector<HTMLButtonElement>('button[aria-label="Remove shell from Tool deny rules"]')!.click();
    expect(onchange).toHaveBeenLastCalledWith(["browser_*"]);
  });

  it("takes a deny entry when the field is left", () => {
    const onchange = list([]);
    typeInto(field(), "browser_*");
    leave(field());
    expect(onchange).toHaveBeenCalledExactlyOnceWith(["browser_*"]);
  });

  it("says what an empty list means", () => {
    list([]);
    expect(document.body).toHaveTextContent("No tool is withheld.");
    expect(document.querySelector("li")).toBeNull();
  });
});

describe("the named sets of tools", () => {
  function editor(bundles: Record<string, string[]>, waitingForYes: string[] = []) {
    const onchange = vi.fn();
    document.body.innerHTML = '<span id="bundles-label">Tool bundles</span>';
    component = mount(ToolBundles, { target: document.body, props: { id: "bundles", labelledBy: "bundles-label", bundles, savedBundles: bundles, savedName: name => name, tools, toolNames: new Set(tools.map((tool) => tool.value)), known: true, waitingForYes, onchange } });
    flushSync();
    return onchange;
  }
  const named = (label: string) => document.querySelector<HTMLInputElement>(`input[aria-label="${label}"]`)!;
  function rename(input: HTMLInputElement, name: string): void {
    input.value = name;
    input.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
  }

  it("takes the name of a new bundle when the field is left", () => {
    const onchange = editor({});
    const input = named("Name for a new bundle");
    typeInto(input, "reading");
    leave(input);
    expect(onchange).toHaveBeenCalledExactlyOnceWith({ reading: [] });
  });

  it("starts a bundle from a name, and refuses a blank name or one already taken", () => {
    const onchange = editor({ research: ["web_search"] });
    const add = [...document.querySelectorAll("button")].find((button) => button.textContent === "Add bundle")!;
    expect(add).toBeDisabled();
    typeInto(named("Name for a new bundle"), "research");
    add.click();
    flushSync();
    expect(document.querySelector('[role="alert"]')).toHaveTextContent("There is already a bundle called research.");
    expect(named("Name for a new bundle")).toHaveAttribute("aria-invalid", "true");
    expect(onchange).not.toHaveBeenCalled();

    typeInto(named("Name for a new bundle"), " reading ");
    add.click();
    flushSync();
    expect(onchange).toHaveBeenCalledExactlyOnceWith({ research: ["web_search"], reading: [] });
    expect(document.querySelector('[role="alert"]')).toBeNull();
    expect(named("Name for a new bundle").value).toBe("");
  });

  it("picks a bundle's tools from the installation's, each with what it does", () => {
    const onchange = editor({ research: ["web_search"] });
    expect(document.querySelector('[role="group"][aria-label="Bundle research"] li')).toHaveTextContent("Searches the web for pages.");
    const adder = field("Add to Tools in research");
    typeInto(adder, "command");
    press(adder, "Enter");
    expect(onchange).toHaveBeenCalledExactlyOnceWith({ research: ["web_search", "shell"] });
  });

  it("renames a bundle and says which name it had, and keeps the name when the new one is taken", () => {
    const onchange = editor({ research: ["web_search"], reading: [] });
    rename(named("Name of the bundle research"), "looking-up");
    expect(onchange).toHaveBeenCalledExactlyOnceWith({ "looking-up": ["web_search"], reading: [] }, { from: "research", to: "looking-up" });

    rename(named("Name of the bundle research"), "reading");
    expect(onchange).toHaveBeenCalledTimes(1);
    expect(named("Name of the bundle research").value).toBe("research");
    expect(document.querySelector('[role="alert"]')).toHaveTextContent("There is already a bundle called reading.");

    rename(named("Name of the bundle research"), " ");
    expect(document.querySelector('[role="alert"]')).toHaveTextContent("A bundle needs a name.");
    expect(onchange).toHaveBeenCalledTimes(1);
  });

  it("keeps the name of a bundle whose tools wait for a yes, and keeps the bundle", () => {
    const onchange = editor({ risky: ["shell"], reading: [] }, ["risky"]);
    const name = named("Name of the bundle risky");
    const remove = document.querySelector<HTMLButtonElement>('button[aria-label="Remove the bundle risky"]')!;
    expect(name.readOnly).toBe(true);
    expect(remove).toBeDisabled();
    for (const control of [name, remove]) {
      expect(control).toHaveAccessibleDescription(
        "An approval rule in Settings → Security names this bundle. To go on being asked about its tools, first name each of them in that rule in place of the bundle. You can then rename or remove it here.",
      );
    }
    // A new name that reaches the field some other way is not taken either.
    rename(name, "harmless");
    expect(onchange).not.toHaveBeenCalled();
    expect(name.value).toBe("risky");

    // Its tools can still be changed, and a bundle no rule names is as free as before.
    const adder = field("Add to Tools in risky");
    typeInto(adder, "pages");
    press(adder, "Enter");
    expect(onchange).toHaveBeenLastCalledWith({ risky: ["shell", "web_search"], reading: [] });
    expect(named("Name of the bundle reading").readOnly).toBe(false);
    expect(document.querySelector('button[aria-label="Remove the bundle reading"]')).toBeEnabled();
  });

  it("removes a bundle, and says when there are none", () => {
    const onchange = editor({ research: ["web_search"] });
    document.querySelector<HTMLButtonElement>('button[aria-label="Remove the bundle research"]')!.click();
    expect(onchange).toHaveBeenCalledExactlyOnceWith({});
    unmount(component!);
    editor({});
    expect(document.body).toHaveTextContent("No bundles yet.");
    expect(document.querySelector('[role="group"]')).toHaveAccessibleName("Tool bundles");
  });
});
