// @vitest-environment jsdom
import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, expectTypeOf, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import type { ComponentProps } from "svelte";

import SettingsIndex from "../components/SettingsIndex.svelte";
import { parseRoute, type SettingsTab } from "../router";
import { SETTINGS_GROUPS, SETTINGS_PAGES, settingsPage } from "../settings-pages";
import type { Topic } from "../types";

const routerTabs = [
  "providers", "generation", "voice", "agents", "messages", "skills", "commands", "memory",
  "plugins", "turn-graph", "tools", "security", "logins", "recovery", "channels", "devices",
  "appearance", "accessibility",
] as const satisfies readonly SettingsTab[];

describe("settings pages", () => {
  it("lists exactly one entry for every tab in the router", () => {
    expectTypeOf<(typeof routerTabs)[number]>().toEqualTypeOf<SettingsTab>();

    expect(SETTINGS_PAGES).toEqual(SETTINGS_GROUPS.flatMap((group) => group.pages));
    expect(SETTINGS_PAGES.map((page) => page.tab).sort()).toEqual([...routerTabs].sort());
    for (const tab of routerTabs) {
      expect(parseRoute(`/settings/${tab}`).settingsTab).toBe(tab);
    }
  });

  it("looks up each tab's title and summary from the grouped listing", () => {
    for (const tab of routerTabs) {
      const entry = settingsPage(tab);
      expect(entry).toEqual(SETTINGS_PAGES.find((page) => page.tab === tab));
      expect(entry.tab).toBe(tab);
      expect(entry.title.trim()).not.toBe("");
      expect(entry.summary.trim()).not.toBe("");
    }
  });
});

const research: Topic = {
  id: "topic-1",
  name: "Research",
  slug: "research",
  description: "",
  created_at: "2026-05-26T10:00:00Z",
};
const fieldNotes: Topic = { ...research, id: "topic-2", name: "Field notes", slug: "field notes/été" };
const researchPath = "/settings/topic/research/overview";
const fieldNotesPath = "/settings/topic/field%20notes%2F%C3%A9t%C3%A9/overview";

describe("SettingsIndex", () => {
  let component: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
  });

  function render(props: ComponentProps<typeof SettingsIndex>) {
    component = mount(SettingsIndex, { target: document.body, props });
    flushSync();
    return document.querySelector("nav")!;
  }

  function buttonNamed(name: string): HTMLButtonElement {
    const button = [...document.querySelectorAll("button")].find(
      (candidate) => candidate.textContent?.trim() === name,
    );
    if (!button) throw new Error(`Button not found: ${name}`);
    expect(button).toHaveAccessibleName(name);
    return button;
  }

  function openTopicForm(): HTMLInputElement {
    flushSync(() => buttonNamed("New topic").click());
    const input = document.querySelector("input");
    expect(input).toHaveAccessibleName("New topic name");
    return input!;
  }

  function enterTopicName(input: HTMLInputElement, name: string): void {
    flushSync(() => {
      input.value = name;
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
  }

  function clickLink(link: HTMLAnchorElement, options: MouseEventInit = {}) {
    let intercepted: boolean | undefined;
    // Observe cancellation after Svelte handles the event, then suppress jsdom's document navigation.
    document.addEventListener("click", (event) => {
      intercepted = event.defaultPrevented;
      event.preventDefault();
    }, { once: true });
    link.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, ...options }));
    return intercepted;
  }

  it("lists every settings page once under its group, followed by the topics", () => {
    const nav = render({ tab: "providers", topics: [research, fieldNotes] });
    expect(nav).toHaveAccessibleName("Settings pages");

    const headings = [...nav.querySelectorAll("h3")];
    expect(headings.map((heading) => heading.textContent)).toEqual([
      ...SETTINGS_GROUPS.map((group) => group.title), "Topics",
    ]);

    const groups = [
      ...SETTINGS_GROUPS.map((group) => group.pages.map((page) => ({
        name: page.title, path: `/settings/${page.tab}`,
      }))),
      [{ name: research.name, path: researchPath }, { name: fieldNotes.name, path: fieldNotesPath }],
    ];
    headings.forEach((heading, index) => {
      const links = [...heading.closest("section")!.querySelectorAll("a")];
      const entries = groups[index];
      expect(links.map((link) => link.getAttribute("href"))).toEqual(entries.map((entry) => entry.path));
      links.forEach((link, entryIndex) => expect(link).toHaveAccessibleName(entries[entryIndex].name));
    });
    expect(nav.querySelectorAll("a")).toHaveLength(SETTINGS_PAGES.length + 2);
    expect(nav).not.toHaveTextContent("No topics yet");
  });

  it.each([
    { tab: "devices", topicSlug: null, currentPath: "/settings/devices" },
    { tab: null, topicSlug: fieldNotes.slug, currentPath: fieldNotesPath },
    { tab: null, topicSlug: "missing", currentPath: null },
  ] as const)("marks only the current link at $currentPath", ({ tab, topicSlug, currentPath }) => {
    const nav = render({ tab, topicSlug, topics: [research, fieldNotes] });
    expect([...nav.querySelectorAll("[aria-current]")].map((link) => [
      link.getAttribute("href"), link.getAttribute("aria-current"),
    ])).toEqual(currentPath ? [[currentPath, "page"]] : []);
  });

  it.each(["/settings/tools", researchPath])("handles a plain click on %s through onNavigate", (path) => {
    const onNavigate = vi.fn();
    const nav = render({ tab: "providers", topics: [research], onNavigate });
    expect(clickLink(nav.querySelector(`a[href="${path}"]`)!)).toBe(true);
    expect(onNavigate).toHaveBeenCalledExactlyOnceWith(path);
  });

  it.each(["/settings/tools", researchPath])("leaves modified and non-primary clicks on %s to the browser", (path) => {
    const onNavigate = vi.fn();
    const nav = render({ tab: "providers", topics: [research], onNavigate });
    const link = nav.querySelector<HTMLAnchorElement>(`a[href="${path}"]`)!;
    for (const options of [{ ctrlKey: true }, { metaKey: true }, { shiftKey: true }, { altKey: true }, { button: 1 }]) {
      expect(clickLink(link, options), JSON.stringify(options)).toBe(false);
    }
    expect(onNavigate).not.toHaveBeenCalled();
  });

  it("leaves both kinds of link usable without onNavigate", () => {
    const nav = render({ tab: "providers", topics: [research] });
    for (const path of ["/settings/tools", researchPath]) {
      const link = nav.querySelector<HTMLAnchorElement>(`a[href="${path}"]`)!;
      expect.soft(clickLink(link), path).toBe(false);
    }
  });

  it("shows an empty state and offers no creation controls without onCreateTopic", () => {
    const nav = render({ tab: "providers" });
    expect(nav).toHaveTextContent("No topics yet");
    expect(nav.querySelector("button, input, form")).toBeNull();
  });

  it("requires a name, trims it, and closes and clears the form after creation", async () => {
    const onCreateTopic = vi.fn(async (_name: string) => {});
    const nav = render({ tab: "providers", onCreateTopic });
    expect(nav).toHaveTextContent("No topics yet");
    const input = openTopicForm();
    expect(nav).not.toHaveTextContent("No topics yet");

    const submit = buttonNamed("Create topic");
    expect(submit).toBeDisabled();
    enterTopicName(input, "   ");
    expect(submit).toBeDisabled();
    submit.click();
    expect(onCreateTopic).not.toHaveBeenCalled();

    enterTopicName(input, "  Field notes  ");
    expect(submit).toBeEnabled();
    submit.click();
    await vi.waitFor(() => expect(nav.querySelector("form")).toBeNull());
    expect(onCreateTopic).toHaveBeenCalledExactlyOnceWith("Field notes");
    expect(openTopicForm()).toHaveValue("");
  });

  it("shows that creation is pending and disables repeat submission", async () => {
    const request = Promise.withResolvers<void>();
    const onCreateTopic = vi.fn(() => request.promise);
    const nav = render({ tab: "providers", onCreateTopic });
    enterTopicName(openTopicForm(), "Field notes");
    flushSync(() => buttonNamed("Create topic").click());

    const pending = buttonNamed("Creating…");
    expect(pending).toBeDisabled();
    pending.click();
    expect(onCreateTopic).toHaveBeenCalledExactlyOnceWith("Field notes");

    request.resolve();
    await vi.waitFor(() => expect(nav.querySelector("form")).toBeNull());
    expect(buttonNamed("New topic")).toBeEnabled();
  });

  it.each([
    { rejection: new Error("Topic already exists"), message: "Topic already exists" },
    { rejection: "Unexpected response", message: "Could not create the topic." },
  ])("shows $message and lets the person retry", async ({ rejection, message }) => {
    const onCreateTopic = vi.fn<(name: string) => Promise<void>>()
      .mockRejectedValueOnce(rejection)
      .mockResolvedValueOnce(undefined);
    const nav = render({ tab: "providers", onCreateTopic });
    const input = openTopicForm();
    enterTopicName(input, "Field notes");
    buttonNamed("Create topic").click();

    await vi.waitFor(() => expect(nav.querySelector('[role="alert"]')).toHaveTextContent(message));
    expect(input).toHaveValue("Field notes");
    const retry = buttonNamed("Create topic");
    expect(retry).toBeEnabled();
    retry.click();
    await vi.waitFor(() => expect(nav.querySelector("form")).toBeNull());
    expect(onCreateTopic.mock.calls).toEqual([["Field notes"], ["Field notes"]]);
    expect(nav.querySelector('[role="alert"]')).toBeNull();
  });

  it.each(["Cancel", "Escape"])("discards the draft and its error using %s", async (action) => {
    const onCreateTopic = vi.fn(async () => { throw new Error("Topic already exists"); });
    const nav = render({ tab: "providers", onCreateTopic });
    const input = openTopicForm();
    enterTopicName(input, "Field notes");
    buttonNamed("Create topic").click();
    await vi.waitFor(() => expect(nav.querySelector('[role="alert"]')).toBeInTheDocument());

    flushSync(() => {
      if (action === "Cancel") buttonNamed("Cancel").click();
      else input.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(onCreateTopic).toHaveBeenCalledTimes(1);
    expect(nav.querySelector("form")).toBeNull();
    expect(nav).toHaveTextContent("No topics yet");
    expect(openTopicForm()).toHaveValue("");
    expect(nav.querySelector('[role="alert"]')).toBeNull();
  });
});
