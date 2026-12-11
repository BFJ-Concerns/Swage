// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import CommandsPanel from "../components/CommandsPanel.svelte";
import type { SkillItem } from "../protocol/SkillItem";

type MountedComponent = ReturnType<typeof mount>;

function skill(name: string, overrides: Partial<SkillItem> = {}): SkillItem {
  return { id: null, name, display_name: null, description: "", level: "global", tools: [], always_active: false, shipped: false, ...overrides };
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
    let rejectRequest: ((reason: Error) => void) | undefined;
    vi.spyOn(globalThis, "fetch").mockImplementation(() => new Promise((_, reject) => { rejectRequest = reject; }));
    component = mount(CommandsPanel, { target: document.body, props: { topicId: "topic-1" } });
    await tick();

    expect(document.body.textContent).toContain("Loading commands");
    rejectRequest?.(new Error("catalogue unavailable"));
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')).not.toBeNull());
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("catalogue unavailable");
  });

  it("projects the resolved catalogue as slash commands with shipped detail and no mutation", async () => {
    const shipped = skill("research", { id: "shipped-topic-1-research", display_name: "Research", description: "Gather primary sources.", level: "topic", tools: ["web_search", "file_read"], always_active: true, shipped: true });
    const selected = skill("notes", { description: "Maintain project notes.", tools: ["file_write"] });
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(JSON.stringify({ skills: [shipped, selected] }), { status: 200 }));
    component = mount(CommandsPanel, { target: document.body, props: { topicId: "topic id/1" } });
    await vi.waitFor(() => expect(document.body.textContent).toContain("/research"));

    expect(fetchSpy).toHaveBeenCalledWith("/api/skills?topic_id=topic%20id%2F1", { method: "GET" });
    const research = Array.from(document.querySelectorAll("button")).find((button) => button.textContent?.includes("/research"));
    const notes = Array.from(document.querySelectorAll("button")).find((button) => button.textContent?.includes("/notes"));
    expect(research?.querySelector(".shipped")?.textContent).toBe("Shipped");
    expect(notes?.querySelector(".shipped")).toBeNull();
    flushSync(() => research?.click());
    const shippedDetail = document.querySelector('[aria-label="/research details"]');
    expect(Array.from(shippedDetail?.querySelectorAll("dd") ?? [], (value) => value.textContent))
      .toEqual(expect.arrayContaining(["This topic", "Always active"]));
    expect(shippedDetail?.textContent).toContain("Shipped with Swage");
    expect(shippedDetail?.querySelector(".shipped")?.textContent).toBe("Shipped");
    flushSync(() => notes?.click());
    const detail = document.querySelector('[aria-label="/notes details"]');
    expect(detail?.textContent).toContain("Maintain project notes.");
    expect(detail?.textContent).toContain("file_write");
    expect(Array.from(detail?.querySelectorAll("dd") ?? [], (value) => value.textContent))
      .toEqual(expect.arrayContaining(["Global", "Available on invocation"]));
    expect(detail?.textContent).toContain("Operator-defined");
    expect(detail?.querySelector("button, input, select, textarea")).toBeNull();
    expect(detail?.textContent).not.toContain("variant");
  });

  it("shows an empty result without a selected detail", async () => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(JSON.stringify({ skills: [] }), { status: 200 }));
    component = mount(CommandsPanel, { target: document.body, props: { topicId: "topic-1" } });
    await vi.waitFor(() => expect(document.body.textContent).toContain("No commands are available"));

    expect(document.querySelector("article")).toBeNull();
  });
});
