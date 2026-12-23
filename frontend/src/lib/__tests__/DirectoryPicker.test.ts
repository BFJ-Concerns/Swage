// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";

import DirectoryPicker from "../components/DirectoryPicker.svelte";
import * as client from "../protocol/client";

vi.mock("../protocol/client", () => ({ listDirectories: vi.fn() }));

const listDirectories = vi.mocked(client.listDirectories);

async function flushUi(): Promise<void> {
  for (let attempt = 0; attempt < 5; attempt += 1) await new Promise((resolve) => setTimeout(resolve, 0));
}

function button(name: string): HTMLButtonElement {
  const found = Array.from(document.querySelectorAll("button")).find((one) => one.textContent?.trim() === name);
  if (!found) throw new Error(`Button not found: ${name}`);
  return found;
}

async function press(name: string): Promise<void> {
  button(name).focus();
  button(name).click();
  await flushUi();
}

const folderNames = () => Array.from(document.querySelectorAll('[role="group"] button')).map((one) => one.textContent);
const field = () => document.querySelector<HTMLInputElement>("#folder")!;

describe("DirectoryPicker", () => {
  let component: ReturnType<typeof mount> | undefined;

  beforeEach(() => {
    // jsdom has no modal dialogs.
    HTMLDialogElement.prototype.showModal = function () { this.open = true; };
    HTMLDialogElement.prototype.close = function () { this.open = false; };
    listDirectories.mockReset();
  });

  afterEach(async () => {
    if (component) await unmount(component);
    component = undefined;
    document.body.replaceChildren();
  });

  async function show(props: { value?: string; startAt?: string } = {}): Promise<void> {
    component = mount(DirectoryPicker, { target: document.body, props: { id: "folder", ...props } });
    await flushUi();
  }

  it("opens at home and fills the field with the folder browsed to", async () => {
    listDirectories
      .mockResolvedValueOnce({ path: "/home/kim", parent: "/home", directories: ["code"] })
      .mockResolvedValueOnce({ path: "/home/kim/code", parent: "/home/kim", directories: [] });
    await show();
    await press("Browse folders…");
    expect(listDirectories).toHaveBeenLastCalledWith(undefined, undefined);
    await press("code");
    expect(listDirectories).toHaveBeenLastCalledWith("/home/kim/code", undefined);
    expect(document.activeElement?.getAttribute("aria-label")).toBe("Folders in /home/kim/code");
    expect(field().value).toBe("");
    await press("Choose this folder");
    expect(field().value).toBe("/home/kim/code");
    expect(document.querySelector("dialog")!.open).toBe(false);
  });

  it("opens near a missing folder and says it is showing another", async () => {
    listDirectories.mockResolvedValue({ path: "/work", parent: "/", directories: ["moved"] });
    await show({ startAt: "/work/source" });
    await press("Browse folders…");
    expect(listDirectories).toHaveBeenLastCalledWith("/work/source", true);
    expect(document.querySelector('[role="alert"]')?.textContent)
      .toBe("Could not open /work/source. Showing /work instead.");
    expect(folderNames()).toEqual(["moved"]);
  });

  it("opens at the typed path before the one it was given", async () => {
    listDirectories.mockResolvedValue({ path: "/typed", parent: "/", directories: [] });
    await show({ value: "/typed", startAt: "/work/source" });
    await press("Browse folders…");
    expect(listDirectories).toHaveBeenLastCalledWith("/typed", true);
    expect(document.querySelector('[role="alert"]')).toBeNull();
  });

  it("stays on the folder it shows when one inside it cannot be opened", async () => {
    listDirectories
      .mockResolvedValueOnce({ path: "/", parent: null, directories: ["open", "root"] })
      .mockRejectedValueOnce(new Error("Could not open /root: Permission denied"))
      .mockResolvedValueOnce({ path: "/open", parent: "/", directories: [] });
    await show();
    await press("Browse folders…");
    expect(button("Up one folder").disabled).toBe(true);
    await press("root");
    expect(listDirectories).toHaveBeenLastCalledWith("/root", undefined);
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("Permission denied");
    expect(button("Choose this folder").disabled).toBe(false);
    await press("open");
    expect(document.querySelector('[role="alert"]')).toBeNull();
    expect(document.body.textContent).toContain("No subfolders.");
  });

  it("moves the keyboard to the list when going up reaches the top", async () => {
    listDirectories
      .mockResolvedValueOnce({ path: "/work", parent: "/", directories: [] })
      .mockResolvedValueOnce({ path: "/", parent: null, directories: ["work"] });
    await show();
    await press("Browse folders…");
    await press("Up one folder");
    expect(listDirectories).toHaveBeenLastCalledWith("/", undefined);
    expect(document.activeElement?.getAttribute("aria-label")).toBe("Folders in /");
  });

  it("asks for a folder whose name ends in a space as it is named", async () => {
    listDirectories.mockResolvedValue({ path: "/work/project ", parent: "/work", directories: [] });
    await show({ value: "/work/project " });
    await press("Browse folders…");
    expect(listDirectories).toHaveBeenLastCalledWith("/work/project ", true);
    expect(document.querySelector('[role="alert"]')).toBeNull();
  });

  it("leaves hidden folders out until they are asked for, and says so", async () => {
    listDirectories.mockResolvedValue({ path: "/home/kim", parent: "/home", directories: [".cache", ".config", "code"] });
    await show();
    await press("Browse folders…");
    expect(folderNames()).toEqual(["code"]);
    expect(document.querySelector('[role="status"]')?.textContent).toBe("2 hidden folders are not shown.");
    await press("Show hidden folders");
    expect(folderNames()).toEqual([".cache", ".config", "code"]);
    expect(button("Show hidden folders").getAttribute("aria-pressed")).toBe("true");
  });

  it("shows the folder asked for last when an earlier answer arrives after it", async () => {
    let answerSlow!: (listing: Awaited<ReturnType<typeof client.listDirectories>>) => void;
    listDirectories
      .mockResolvedValueOnce({ path: "/a", parent: "/", directories: ["slow", "quick"] })
      .mockReturnValueOnce(new Promise((resolve) => { answerSlow = resolve; }))
      .mockResolvedValueOnce({ path: "/a/quick", parent: "/a", directories: [] });
    await show();
    await press("Browse folders…");
    await press("slow");
    await press("quick");
    answerSlow({ path: "/a/slow", parent: "/a", directories: [] });
    await flushUi();
    await press("Choose this folder");
    expect(field().value).toBe("/a/quick");
  });
});
