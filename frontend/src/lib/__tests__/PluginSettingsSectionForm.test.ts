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

function textInput(index = 0): HTMLInputElement {
  return document.querySelectorAll<HTMLInputElement>('input[type="text"]')[index] ?? null!;
}

function type(value: string, index = 0) {
  const input = textInput(index);
  input.value = value;
  input.dispatchEvent(new Event("input", { bubbles: true }));
  flushSync();
}

function button(label: string): HTMLButtonElement | undefined {
  return Array.from(document.querySelectorAll("button")).find((found) => found.textContent?.trim() === label);
}

// A section with a second field, since one editor's change to a field is
// only at risk from a save of another.
const pair = {
  name: "notes",
  label: "Reply notes",
  varies_by: "model",
  fields: {
    destination: { label: "Notes file", default: "reply-notes.md" },
    heading: { label: "Heading", default: "Notes" },
  },
} as PluginSettingsSection;

type Values = Record<string, string>;
interface Held { values: Values; overridden?: boolean; answered: number }

/**
 * The section as a gateway holds it, answering reads and saves by the
 * settings contract: a save stores the fields it names, a reset is taken
 * only against a baseline equal to what is held, and anything else follows
 * what is held now. `beforeAnswer` decides what becomes of each save's
 * answer once the gateway has acted on it.
 */
function gatewayHolding(stored: Omit<Held, "answered">, beforeAnswer: () => Promise<void> = () => Promise.resolve()) {
  const held: Held = { ...stored, answered: 0 };
  const defaults = { ...held.values };
  vi.spyOn(globalThis, "fetch").mockImplementation(async (_url, init) => {
    const reading = () => ({ revision: 1, values: { ...held.values }, overridden: held.overridden });
    if (init?.method !== "PUT") return jsonResponse(reading());
    const request = JSON.parse(String(init.body)) as {
      values: Values | null; baseline: { values: Values; overridden?: boolean }; store_as_sent?: string[];
    };
    let answer: Response;
    if (request.values === null) {
      const read = JSON.stringify([request.baseline.values, request.baseline.overridden]);
      if (read === JSON.stringify([held.values, held.overridden])) {
        held.values = { ...defaults };
        held.overridden = false;
        answer = jsonResponse(reading());
      } else {
        answer = jsonResponse({ code: "conflict", message: "These plugin settings changed elsewhere." }, 409);
      }
    } else {
      for (const [field, value] of Object.entries(request.values)) {
        if (request.store_as_sent?.includes(field) || value !== request.baseline.values[field]) held.values[field] = value;
      }
      if (held.overridden !== undefined) held.overridden = true;
      answer = jsonResponse(reading());
    }
    try {
      await beforeAnswer();
    } finally {
      held.answered += 1;
    }
    return answer;
  });
  return held;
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

  it("keeps another editor's value when the person asks for the default without having seen it", async () => {
    let release: () => void = () => {};
    let holdAnswers = true;
    const held = gatewayHolding(
      { values: { destination: "reply-notes.md", heading: "Notes" }, overridden: false },
      () => holdAnswers ? new Promise<void>((resolve) => { release = resolve; }) : Promise.resolve(),
    );
    component = mount(PluginSettingsSectionForm, {
      target: document.body, props: { plugin: "reply-notes", section: pair, catalogueKey: "fast", heading: "fast" },
    });
    await vi.waitFor(() => expect(textInput()).not.toBeNull());

    // Another window saves a heading for this model. This form has not read it.
    held.values.heading = "Theirs";
    held.overridden = true;
    type("mine.md", 0);
    button("Save override")!.click();
    flushSync();
    // The person types in the second field while the save of the first is out.
    type("Typing", 1);
    release();
    await vi.waitFor(() => expect(button("Use default")).toBeDefined());
    expect(textInput(1).value).toBe("Typing");

    holdAnswers = false;
    button("Use default")!.click();
    await vi.waitFor(() => expect(held.answered).toBe(2));
    // The heading the other window saved was never on this screen, so the
    // override holding it stays, and so does what the person typed.
    expect(held).toMatchObject({ values: { destination: "mine.md", heading: "Theirs" }, overridden: true });
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')?.textContent).toContain("changed elsewhere"));
    expect(textInput(1).value).toBe("Typing");

    button("Discard edits and reload")!.click();
    await vi.waitFor(() => expect(textInput(1)?.value).toBe("Theirs"));
    expect(textInput(0).value).toBe("mine.md");
    expect(document.querySelector('[role="alert"]')).toBeNull();
  });

  it("stores a value the person put back after a save whose answer never arrived", async () => {
    let lose = true;
    const held = gatewayHolding(
      { values: { destination: "reply-notes.md", heading: "Notes" } },
      () => lose ? Promise.reject(new TypeError("Failed to fetch")) : Promise.resolve(),
    );
    component = mount(PluginSettingsSectionForm, { target: document.body, props: { plugin: "reply-notes", section: pair } });
    await vi.waitFor(() => expect(textInput()).not.toBeNull());

    type("withdrawn.md");
    button("Save")!.click();
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')).not.toBeNull());
    // The gateway stored the save; only its answer was lost.
    expect(held.values.destination).toBe("withdrawn.md");
    expect(textInput().value).toBe("withdrawn.md");

    lose = false;
    type("reply-notes.md");
    button("Save")!.click();
    await vi.waitFor(() => expect(held.answered).toBe(2));
    expect(held.values).toEqual({ destination: "reply-notes.md", heading: "Notes" });
    await vi.waitFor(() => expect(document.querySelector('[role="status"]')).not.toBeNull());
    expect(textInput().value).toBe("reply-notes.md");
  });
});
