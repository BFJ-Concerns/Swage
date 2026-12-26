// @vitest-environment jsdom
import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import SkillsPanel from "../components/SkillsPanel.svelte";
import type { SkillItem } from "../protocol/SkillItem";

type MountedComponent = ReturnType<typeof mount>;

function skill(name: string, overrides: Partial<SkillItem> = {}): SkillItem {
  return { id: null, name, display_name: null, description: "", level: "global", tools: [], always_active: false, shipped: false, switched_on: true, ...overrides };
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
    await vi.waitFor(() => expect(catalogue?.querySelectorAll('[role="list"] button')).toHaveLength(2));

    expect(fetchSpy).toHaveBeenCalledWith("/api/skills?topic_id=topic%20id%2F1&every_agent=true", { method: "GET" });
    const [research, notes] = catalogue?.querySelectorAll<HTMLButtonElement>('[role="list"] button') ?? [];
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
      ["Where it comes from", "Added on this installation"],
    ]));
    // The one control is the skill's switch; nothing changes until it is used.
    expect(Array.from(detail?.querySelectorAll("button, input, select, textarea") ?? []))
      .toEqual([detail?.querySelector('[role="switch"]')]);
    expect(detail?.textContent).not.toContain("variant");
    expect(fetchSpy).toHaveBeenCalledTimes(1);
  });

  it.each([
    { topicId: "topic-1", generalName: undefined, message: "No skills for this topic." },
    { topicId: null, generalName: undefined, message: "No skills for General." },
    { topicId: null, generalName: "Everyday", message: "No skills for Everyday." },
  ])("shows an empty result without a selected detail ($message)", async ({ topicId, generalName, message }) => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(JSON.stringify({ skills: [] }), { status: 200 }));
    component = mount(SkillsPanel, { target: document.body, props: { topicId, ...(generalName ? { generalName } : {}) } });
    const catalogue = document.querySelector('section[aria-label="Resolved skills"]');
    await vi.waitFor(() => expect(catalogue?.textContent?.trim()).toBe(message));

    expect(document.querySelector("article")).toBeNull();
  });

  it("lists a skill only an agent's own directory holds, names the agent and switches it off", async () => {
    const scouting = skill("scouting", { description: "Scout ahead.", level: "agent", always_active: true, agents: ["scout"] });
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input) =>
      String(input).endsWith("/switch")
        ? new Response(JSON.stringify({ name: "scouting", switched_on: false }), { status: 200 })
        : new Response(JSON.stringify({ skills: [scouting, skill("notes")] }), { status: 200 }));
    component = mount(SkillsPanel, { target: document.body, props: { topicId: null } });
    const detail = await vi.waitFor(() => {
      const found = document.querySelector<HTMLElement>('article[aria-label="scouting details"]');
      expect(found).not.toBeNull();
      return found!;
    });
    expect(detailFacts(detail)).toEqual(expect.arrayContaining([
      ["Applies to", "Agent scout"],
      ["When it loads", "In every turn"],
    ]));

    const toggle = detail.querySelector<HTMLButtonElement>('[role="switch"]');
    toggle?.click();
    await vi.waitFor(() => expect(toggle).toHaveAttribute("aria-checked", "false"));
  });

  it("switches a skill off for every topic and says so", async () => {
    const research = skill("research", { display_name: "Research", shipped: true });
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (input) =>
      String(input).endsWith("/switch")
        ? new Response(JSON.stringify({ name: "research", switched_on: false }), { status: 200 })
        : new Response(JSON.stringify({ skills: [research] }), { status: 200 }));
    component = mount(SkillsPanel, { target: document.body, props: { topicId: null } });
    const detail = await vi.waitFor(() => {
      const found = document.querySelector<HTMLElement>('article[aria-label="Research details"]');
      expect(found).not.toBeNull();
      return found!;
    });
    const toggle = detail.querySelector<HTMLButtonElement>('[role="switch"]');
    expect(toggle).toHaveAttribute("aria-checked", "true");

    toggle?.click();

    await vi.waitFor(() => expect(toggle).toHaveAttribute("aria-checked", "false"));
    const [path, init] = fetchSpy.mock.calls[1];
    expect(String(path)).toBe("/api/skills/research/switch");
    expect(init?.method).toBe("PUT");
    expect(JSON.parse(String(init?.body))).toEqual({ switched_on: false });
    expect(detailFacts(detail)).toEqual(expect.arrayContaining([["When it loads", "Off"]]));
    expect(document.querySelector('section[aria-label="Resolved skills"] button')?.textContent).toContain("Switched off");
  });
});
