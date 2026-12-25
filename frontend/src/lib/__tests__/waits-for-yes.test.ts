// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import WaitsForYesList from "../components/settings/WaitsForYesList.svelte";
import { ALWAYS_WAITS, waitsUnder, waitsWords } from "../waits-for-yes";

let component: ReturnType<typeof mount> | undefined;
afterEach(() => {
  if (component) unmount(component);
  component = undefined;
  document.body.replaceChildren();
});

describe("what waits for a yes, in words", () => {
  it.each([
    ["administrator", "Run commands as an administrator"],
    ["private", "Open private keys, stored logins or Swage’s own data"],
    ["login:Bank", "Use the login Bank"],
    ["unconfined", "Run something outside Swage's limits"],
    ["something:else", "something:else"],
  ])("%s", (entry, words) => expect(waitsWords(entry)).toBe(words));
});

describe("what waits in a new session", () => {
  it("is the whole list only where the session asks", () => {
    const listed = ["administrator", "login:Bank"];
    expect(waitsUnder("workspace", listed)).toEqual([ALWAYS_WAITS, ...listed.map(waitsWords)]);
    expect(waitsUnder("unrestricted_but_asks", listed)).toHaveLength(3);
    expect(waitsUnder("unrestricted", listed)).toEqual([ALWAYS_WAITS]);
    expect(waitsUnder("read_only", listed)).toEqual([ALWAYS_WAITS]);
  });
});

describe("the list in Settings", () => {
  const open = (entries: string[]) => {
    const onChange = vi.fn();
    component = mount(WaitsForYesList, { target: document.body, props: { entries, onChange } });
    flushSync();
    return onChange;
  };
  const choose = (value: string) => {
    const select = document.querySelector("select")!;
    select.value = value;
    flushSync(() => select.dispatchEvent(new Event("change", { bubbles: true })));
  };
  const button = (name: string) =>
    Array.from(document.querySelectorAll("button")).find((candidate) => candidate.textContent?.trim() === name)!;

  it("takes an entry off, and says what can never be", () => {
    const onChange = open(["administrator", "private"]);
    expect(document.querySelector("li")?.textContent).toContain("Always");
    button("Remove").click();
    expect(onChange).toHaveBeenCalledWith(["private"]);
  });

  it("adds a login by the name the person gave it", () => {
    const onChange = open(["administrator"]);
    choose("login");
    expect(button("Add").disabled).toBe(true);
    const which = document.querySelector("input")!;
    which.value = " Bank ";
    flushSync(() => which.dispatchEvent(new Event("input", { bubbles: true })));
    button("Add").click();
    expect(onChange).toHaveBeenCalledWith(["administrator", "login:Bank"]);
  });

  it("offers back what was taken off", () => {
    const onChange = open(["administrator"]);
    choose("private");
    button("Add").click();
    expect(onChange).toHaveBeenCalledWith(["administrator", "private"]);
  });
});
