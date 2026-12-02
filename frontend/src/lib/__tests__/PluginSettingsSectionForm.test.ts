// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import PluginSettingsSectionForm from "../components/PluginSettingsSectionForm.svelte";
import type { PluginSettingsSection } from "../protocol/PluginSettingsSection";

type MountedComponent = ReturnType<typeof mount>;

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });
}

const section: PluginSettingsSection = {
  name: "notes",
  label: "Reply notes",
  fields: { destination: { label: "Notes file", default: "reply-notes.md" } },
} as PluginSettingsSection;

function textInput(): HTMLInputElement {
  return document.querySelector<HTMLInputElement>('input[type="text"]')!;
}

function type(value: string) {
  const input = textInput();
  input.value = value;
  input.dispatchEvent(new Event("input", { bubbles: true }));
  flushSync();
}

describe("PluginSettingsSectionForm", () => {
  let component: MountedComponent | undefined;

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
    vi.restoreAllMocks();
  });

  it("keeps an edit made while a save is in flight instead of the values that save stored", async () => {
    let answerSave: (response: Response) => void = () => {};
    vi.spyOn(globalThis, "fetch").mockImplementation((_url, init) => {
      if (init?.method === "PUT") return new Promise<Response>((resolve) => { answerSave = resolve; });
      return Promise.resolve(jsonResponse({ revision: 1, values: { destination: "reply-notes.md" } }));
    });
    component = mount(PluginSettingsSectionForm, { target: document.body, props: { plugin: "reply-notes", section } });
    await vi.waitFor(() => expect(textInput()).not.toBeNull());

    type("first.md");
    document.querySelector<HTMLButtonElement>('button[type="submit"]')!.click();
    flushSync();
    type("second.md");
    answerSave(jsonResponse({ revision: 1, values: { destination: "first.md" } }));

    await vi.waitFor(() => expect(document.querySelector('button[type="submit"]')?.textContent?.trim()).toBe("Save"));
    expect(textInput().value).toBe("second.md");
    expect(document.querySelector('[role="status"]')).toBeNull();
  });

  it("shows the stored values and says so when nothing changed during the save", async () => {
    vi.spyOn(globalThis, "fetch").mockImplementation((_url, init) =>
      Promise.resolve(jsonResponse({
        revision: 1,
        values: { destination: init?.method === "PUT" ? "kept.md" : "reply-notes.md" },
      })),
    );
    component = mount(PluginSettingsSectionForm, { target: document.body, props: { plugin: "reply-notes", section } });
    await vi.waitFor(() => expect(textInput()).not.toBeNull());

    type("kept.md");
    document.querySelector<HTMLButtonElement>('button[type="submit"]')!.click();

    await vi.waitFor(() => expect(document.querySelector('[role="status"]')?.textContent).toBe("Saved for revision 1"));
    expect(textInput().value).toBe("kept.md");
  });
});
