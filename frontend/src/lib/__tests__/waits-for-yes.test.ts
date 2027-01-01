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
    ["private", "Open protected files on disk (private keys, login store files, or Swage’s own data)"],
    ["unconfined", "Run something outside Swage's limits"],
    ["folder:/srv/a::b", "Read and write /srv/a::b"],
    ["something:else", "something:else"],
  ])("%s", (entry, words) => expect(waitsWords(entry)).toBe(words));
});

describe("what waits in a new session", () => {
  it("is the whole list only where the session asks", () => {
    const listed = ["administrator", "unconfined"];
    expect(waitsUnder("workspace", listed)).toEqual([ALWAYS_WAITS, ...listed.map(waitsWords)]);
    expect(waitsUnder("unrestricted_but_asks", listed)).toHaveLength(3);
    expect(waitsUnder("unrestricted", listed)).toEqual([]);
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
    const first = document.querySelector("li")!;
    expect(first.textContent).toContain("Always on this list");
    expect(first.querySelector("button")).toBeNull();
    button("Remove").click();
    expect(onChange).toHaveBeenCalledWith(["private"]);
  });

  it("offers back what was taken off", () => {
    const onChange = open(["administrator"]);
    choose("private");
    button("Add").click();
    expect(onChange).toHaveBeenCalledWith(["administrator", "private"]);
  });

  it.each([
    ["folder", "A folder: which one", "/home/me/accounts"],
    ["site", "A website: which one", "example.org"],
    ["service", "A service on this machine: which one", "/run/example.sock"],
  ])("adds a %s by which one it is", (kind, label, which) => {
    const onChange = open([]);
    choose(kind);
    expect(button("Add").disabled).toBe(true);
    const input = document.querySelector<HTMLInputElement>(`input[aria-label="${label}"]`)!;
    input.value = ` ${which} `;
    flushSync(() => input.dispatchEvent(new Event("input", { bubbles: true })));
    button("Add").click();
    expect(onChange).toHaveBeenCalledWith([`${kind}:${which}`]);
  });
});
