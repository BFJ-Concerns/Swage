// @vitest-environment jsdom
import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import SkillsPanel from "../components/SkillsPanel.svelte";
import type { SkillItem } from "../protocol/SkillItem";

type MountedComponent = ReturnType<typeof mount>;

function skill(name: string, overrides: Partial<SkillItem> = {}): SkillItem {
  return { id: null, name, display_name: null, description: "", level: "global", tools: [], always_active: false, shipped: false, ...overrides };
}

function detailFacts(detail: HTMLElement | null) {
  return Array.from(detail?.querySelectorAll("dt") ?? [], (term) => [
    term.textContent,
    term.nextElementSibling?.textContent,
  ]);
}

describe("SkillsPanel", () => {
  let component: MountedComponent | undefined;

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
    vi.restoreAllMocks();
  });

  it("shows loading and listing errors", async () => {
    let rejectRequest: ((reason: Error) => void) | undefined;
    vi.spyOn(globalThis, "fetch").mockImplementation(() => new Promise((_, reject) => { rejectRequest = reject; }));
    component = mount(SkillsPanel, { target: document.body, props: { topicId: "topic-1" } });
    await tick();

    expect(document.querySelector('[role="status"]')?.textContent).toBe("Loading skills…");
    rejectRequest?.(new Error("catalogue unavailable"));
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')?.textContent).toBe("catalogue unavailable"));
  });

  it("lists resolved skills, shows shipped detail, and performs no mutation", async () => {
    const shipped = skill("research", { id: "shipped-topic-1-research", display_name: "Research", description: "Gather primary sources.", level: "topic", tools: ["web_search", "file_read"], always_active: true, shipped: true });
    const selected = skill("notes", { display_name: "Notes", description: "Maintain project notes.", tools: ["file_write"] });
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(JSON.stringify({ skills: [shipped, selected] }), { status: 200 }));
    component = mount(SkillsPanel, { target: document.body, props: { topicId: "topic id/1" } });
    const catalogue = document.querySelector('section[aria-label="Resolved skills"]');
    await vi.waitFor(() => expect(catalogue?.querySelectorAll("button")).toHaveLength(2));

    expect(fetchSpy).toHaveBeenCalledWith("/api/skills?topic_id=topic%20id%2F1", { method: "GET" });
    const [research, notes] = catalogue?.querySelectorAll("button") ?? [];
    expect(research).toHaveAccessibleName("Research This topic· Shipped with Swage Gather primary sources.");
    expect(notes).toHaveAccessibleName("Notes Every topic Maintain project notes.");
    expect(research).toHaveAttribute("aria-pressed", "true");
    expect(notes).toHaveAttribute("aria-pressed", "false");
    const shippedDetail = document.querySelector<HTMLElement>('article[aria-label="Research details"]');
    expect(shippedDetail).toHaveAccessibleName("Research details");
    expect(Array.from(shippedDetail?.querySelector("header")?.children ?? [], (child) => child.textContent))
      .toContain("Shipped");
    expect(detailFacts(shippedDetail)).toEqual(expect.arrayContaining([
      ["Applies to", "This topic"],
      ["When it loads", "In every turn"],
      ["Where it comes from", "Shipped with Swage"],
    ]));
    flushSync(() => notes?.click());
    expect(research).toHaveAttribute("aria-pressed", "false");
    expect(notes).toHaveAttribute("aria-pressed", "true");
    const detail = document.querySelector<HTMLElement>('article[aria-label="Notes details"]');
    expect(detail).toHaveAccessibleName("Notes details");
    expect(detailFacts(detail)).toEqual(expect.arrayContaining([
      ["What it is for", "Maintain project notes."],
      ["Tools", "file_write"],
      ["Applies to", "Every topic"],
      ["When it loads", "When you send /notes or the agent activates it"],
      ["Where it comes from", "Added on this install"],
    ]));
    expect(detail?.querySelector("button, input, select, textarea")).toBeNull();
    expect(detail?.textContent).not.toContain("variant");
    expect(fetchSpy).toHaveBeenCalledTimes(1);
  });

  it.each([
    { topicId: "topic-1", message: "No skills are available for this topic." },
    { topicId: null, message: "No skills are available for the default topic." },
  ])("shows an empty result without a selected detail ($message)", async ({ topicId, message }) => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(JSON.stringify({ skills: [] }), { status: 200 }));
    component = mount(SkillsPanel, { target: document.body, props: { topicId } });
    const catalogue = document.querySelector('section[aria-label="Resolved skills"]');
    await vi.waitFor(() => expect(catalogue?.textContent?.trim()).toBe(message));

    expect(document.querySelector("article")).toBeNull();
  });
});
