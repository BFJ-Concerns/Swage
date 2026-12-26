// @vitest-environment jsdom
import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import CommandsPanel from "../components/CommandsPanel.svelte";
import type { SkillItem } from "../protocol/SkillItem";

type MountedComponent = ReturnType<typeof mount>;

function skill(name: string, overrides: Partial<SkillItem> = {}): SkillItem {
  return { id: null, name, display_name: null, description: "", level: "global", tools: [], always_active: false, shipped: false, switched_on: true, ...overrides };
}

describe("CommandsPanel", () => {
  let component: MountedComponent | undefined;

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
    vi.restoreAllMocks();
  });

  it("shows loading and listing errors", async () => {
    const request = Promise.withResolvers<Response>();
    vi.spyOn(globalThis, "fetch").mockReturnValue(request.promise);
    component = mount(CommandsPanel, { target: document.body, props: { topicId: "topic-1" } });
    await tick();

    expect(document.querySelector('[role="status"]')?.textContent).toBe("Loading commands…");
    request.reject(new Error("catalogue unavailable"));
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')?.textContent).toBe("catalogue unavailable"));
    expect(document.querySelector('[role="status"]')).toBeNull();
  });

  it("projects the resolved catalogue as slash commands with shipped detail and no mutation", async () => {
    const shipped = skill("research", { id: "shipped-topic-1-research", display_name: "Research", description: "Gather primary sources.", level: "topic", tools: ["web_search", "file_read"], always_active: true, shipped: true });
    const selected = skill("notes", { description: "Maintain project notes.", tools: ["file_write"] });
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(JSON.stringify({ skills: [shipped, selected] }), { status: 200 }));
    component = mount(CommandsPanel, { target: document.body, props: { topicId: "topic id/1" } });
    const listSelector = '[role="list"][aria-label="Available commands"]';
    await vi.waitFor(() => expect(document.querySelector(listSelector)).not.toBeNull());

    expect(fetchSpy).toHaveBeenCalledWith("/api/skills?topic_id=topic%20id%2F1&every_agent=true", { method: "GET" });
    const research = document.querySelector<HTMLButtonElement>(`${listSelector} button[aria-pressed="true"]`);
    const notes = document.querySelector<HTMLButtonElement>(`${listSelector} button[aria-pressed="false"]`);
    expect(research).toHaveAccessibleName(/^\/research This topic\s*· Shipped with Swage Gather primary sources\.$/);
    expect(notes).toHaveAccessibleName("/notes Every topic Maintain project notes.");
    const shippedDetail = document.querySelector('article[aria-label="/research details"]');
    expect(Array.from(shippedDetail?.querySelectorAll("dd") ?? [], (value) => value.textContent))
      .toEqual(expect.arrayContaining(["This topic", "In every turn", "Shipped with Swage"]));
    expect(Array.from(shippedDetail?.querySelectorAll("header span") ?? [], (label) => label.textContent)).toContain("Shipped");
    flushSync(() => notes?.click());
    expect(notes).toHaveAttribute("aria-pressed", "true");
    expect(research).toHaveAttribute("aria-pressed", "false");
    expect(document.querySelector('article[aria-label="/research details"]')).toBeNull();
    const detail = document.querySelector('article[aria-label="/notes details"]');
    expect(Array.from(detail?.querySelectorAll("dd") ?? [], (value) => value.textContent))
      .toEqual(expect.arrayContaining(["Maintain project notes.", "file_write", "Every topic", "When you send /notes or the agent activates it", "Added on this installation"]));
    // The one control is the skill's switch; nothing changes until it is used.
    expect(Array.from(detail?.querySelectorAll("button, input, select, textarea") ?? []))
      .toEqual([detail?.querySelector('[role="switch"]')]);
    expect(detail?.textContent).not.toContain("variant");
    expect(fetchSpy).toHaveBeenCalledTimes(1);
  });

  it.each([
    { topicId: "topic-1", generalName: undefined, message: "No commands for this topic." },
    { topicId: null, generalName: undefined, message: "No commands for General." },
    { topicId: null, generalName: "Everyday", message: "No commands for Everyday." },
  ])("shows '$message' without a selected detail", async ({ topicId, generalName, message }) => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(JSON.stringify({ skills: [] }), { status: 200 }));
    component = mount(CommandsPanel, { target: document.body, props: { topicId, ...(generalName ? { generalName } : {}) } });
    await vi.waitFor(() => expect(document.querySelector('section[aria-label="Available commands"]')?.textContent?.trim()).toBe(message));

    expect(document.querySelector("article")).toBeNull();
  });
});
