// @vitest-environment jsdom
import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import { createClassComponent } from "svelte/legacy";
import AgentDefinitionsPanel from "../components/AgentDefinitionsPanel.svelte";
import { makeAgentDefinition } from "./fixtures/agent-definitions";

type MountedComponent = ReturnType<typeof mount>;

function configurationFacts(detail: HTMLElement) {
  return Array.from(detail.querySelectorAll("dt"), (term) => [
    term.textContent,
    term.nextElementSibling?.textContent?.trim(),
  ]);
}

describe("AgentDefinitionsPanel", () => {
  let component: MountedComponent | undefined;
  let destroyLegacyComponent: (() => void) | undefined;

  afterEach(() => {
    destroyLegacyComponent?.();
    destroyLegacyComponent = undefined;
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
    vi.restoreAllMocks();
  });

  it("shows loading and request errors", async () => {
    let rejectRequest: ((reason: Error) => void) | undefined;
    vi.spyOn(globalThis, "fetch").mockImplementation(() => new Promise((_, reject) => {
      rejectRequest = reject;
    }));
    component = mount(AgentDefinitionsPanel, { target: document.body, props: { topicId: "topic-1" } });
    await tick();

    expect(document.querySelector('[role="status"]')?.textContent).toBe("Loading agents…");
    rejectRequest?.(new Error("registry unavailable"));
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')).not.toBeNull());

    expect(document.querySelector('[role="alert"]')?.textContent).toBe("registry unavailable");
    expect(document.querySelector('[role="status"]')).toBeNull();
  });

  it("says which tools a definition names that the agent does not get, and why", async () => {
    const definitions = [makeAgentDefinition("steward", "global", {
      display_name: "Steward",
      unmatched_denials: ["former-group", "old-group"],
      tool_permissions: { allow: ["*", "settings", "shell", "topic", "scheduling"] },
      tools_without_effect: [
        { name: "scheduling", reason: "installation_bundle" },
        { name: "settings", reason: "not_allowed" },
        { name: "settings", reason: "denied" },
        { name: "shell", reason: "denied" },
        { name: "topic", reason: "withheld_by_file" },
      ],
    })];
    vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ definitions }), { status: 200 }),
    );
    component = mount(AgentDefinitionsPanel, { target: document.body, props: { topicId: "topic-1" } });
    await vi.waitFor(() => expect(document.querySelector("article li")).not.toBeNull());

    expect(document.querySelector("article")?.textContent).toMatch(/former-group, old-group.*withhold no tools/);
    const said = Array.from(document.querySelectorAll("article li"), (item) => item.textContent);
    expect(said).toEqual([
      "scheduling: one of the Tool bundles under Settings → Tools, which an agent cannot be allowed by bundle name — list its tools individually.",
      "settings: not allowed on this installation. Add it to Tool allow rules under Settings → Tools. Also denied by Tool deny rules under Settings → Tools.",
      "shell: denied by Tool deny rules under Settings → Tools.",
      "topic: blocked by the tool rules in this topic or agent's configuration file.",
    ]);
  });

  it("lists effective definitions with source labels and opens complete details", async () => {
    const topicWinner = makeAgentDefinition("shared", "topic", {
      display_name: "Primary researcher",
      description: "Researches historical claims.",
      instructions: "Use primary sources.",
      model_id: "research/model",
      tool_permissions: { allow: ["web_search"] },
      skills: ["citations", "analysis"],
      output_schema: { type: "object", required: ["answer"] },
      output_max_retries: 4,
      light_work: true,
    });
    const definitions = [
      makeAgentDefinition("gateway", "built_in", { display_name: "Standard assistant" }),
      topicWinner,
      makeAgentDefinition("global-only", "global", { display_name: "Shared helper" }),
      makeAgentDefinition("deleted", "topic", { selectable: false, display_name: "Deleted agent" }),
    ];
    vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ definitions }), { status: 200 }),
    );
    component = mount(AgentDefinitionsPanel, { target: document.body, props: { topicId: "topic-1" } });
    await vi.waitFor(() => expect(document.body.textContent).toContain("Standard assistant"));

    const buttons = document.querySelectorAll<HTMLButtonElement>(
      '[role="list"][aria-label="Effective agent definitions"] button',
    );
    expect(buttons).toHaveLength(3);
    expect(document.body.textContent).not.toContain("Deleted agent");
    const [standardAssistant, topicResearcher, sharedHelper] = buttons;
    expect(standardAssistant).toHaveAccessibleName("Standard assistant Built in");
    expect(topicResearcher).toHaveAccessibleName("Primary researcher This topic Researches historical claims.");
    expect(sharedHelper).toHaveAccessibleName("Shared helper Every topic");
    expect(standardAssistant).toHaveAttribute("aria-pressed", "true");
    expect(topicResearcher).toHaveAttribute("aria-pressed", "false");
    expect(document.querySelector('article[aria-label="Standard assistant configuration"]')).not.toBeNull();

    flushSync(() => topicResearcher?.click());

    expect(standardAssistant).toHaveAttribute("aria-pressed", "false");
    expect(topicResearcher).toHaveAttribute("aria-pressed", "true");
    expect(document.querySelector('article[aria-label="Standard assistant configuration"]')).toBeNull();
    const detail = document.querySelector<HTMLElement>('article[aria-label="Primary researcher configuration"]');
    if (!detail) throw new Error("Expected the selected agent's configuration");
    expect(configurationFacts(detail)).toEqual([
      ["What it is for", "Researches historical claims."],
      ["Instructions", "Use primary sources."],
      ["Model", "research/model"],
      ["Work", "Light work (overridden by its own model)"],
      ["Tool permissions", JSON.stringify({ allow: ["web_search"] }, null, 2)],
      ["Skills", "citations, analysis"],
      ["Output schema", JSON.stringify({ type: "object", required: ["answer"] }, null, 2)],
      ["Output retries", "4"],
    ]);
    expect(detail.querySelector("button, input, select, textarea")).toBeNull();
    expect(detail.textContent).not.toContain("variant");
  });

  it("renders absent optional configuration explicitly", async () => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(JSON.stringify({
      definitions: [makeAgentDefinition("minimal", "global", { display_name: "Minimal" })],
    }), { status: 200 }));
    component = mount(AgentDefinitionsPanel, { target: document.body, props: { topicId: "topic-1" } });
    await vi.waitFor(() => expect(document.body.textContent).toContain("Minimal"));

    const detail = document.querySelector<HTMLElement>('article[aria-label="Minimal configuration"]');
    if (!detail) throw new Error("Expected the first agent's configuration");
    expect(configurationFacts(detail)).toEqual([
      ["Instructions", "None"],
      ["Model", "Default model (or the parent session's model when delegated)"],
      ["Tool permissions", "None set by this agent"],
      ["Skills", "None"],
      ["Output schema", "None"],
      ["Output retries", "Default"],
    ]);
  });

  it.each([
    { topicId: "topic-1", scope: "this topic" },
    { topicId: null, scope: "this installation" },
  ])("explains an empty agent inventory for $scope", async ({ topicId, scope }) => {
    vi.spyOn(globalThis, "fetch").mockImplementation(async () => Response.json({ definitions: [] }));
    component = mount(AgentDefinitionsPanel, { target: document.body, props: { topicId } });
    await tick();

    const region = document.querySelector('section[aria-label="Agent definitions"]');
    await vi.waitFor(() => expect(region?.textContent?.trim()).toBe(`No agents defined for ${scope}.`));
    expect(region?.querySelector("button, article, [role='status'], [role='alert']")).toBeNull();
  });

  it("offers global defaults while listing the definitions that General runs", async () => {
    const general = [
      makeAgentDefinition("shared", "topic", { display_name: "General researcher" }),
      makeAgentDefinition("local", "topic", { display_name: "General helper" }),
    ];
    const global = [makeAgentDefinition("shared", "global", { display_name: "Global researcher" })];
    vi.spyOn(globalThis, "fetch").mockImplementation(async (url) => {
      if (url === "/api/agent-definitions") return Response.json({ definitions: general, default_agent: "shared" });
      if (url === "/api/operator/agent-definitions") return Response.json({ definitions: global });
      throw new Error(`Unexpected URL ${url}`);
    });
    component = mount(AgentDefinitionsPanel, { target: document.body, props: { topicId: null } });

    await vi.waitFor(() => expect(document.querySelector("select")).not.toBeNull());
    const picker = document.querySelector("select")!;
    expect(Array.from(picker.options, (option) => option.text)).toEqual(["Assistant (built in)", "Global researcher"]);
    expect(picker.value).toBe("shared");
    expect(document.querySelector('[role="list"]')).toHaveTextContent("General researcher");
    expect(document.querySelector('[role="list"]')).toHaveTextContent("General helper");
  });

  it("requests and renders the inventory for a newly selected topic", async () => {
    const fetchSpy = vi.spyOn(globalThis, "fetch")
      .mockResolvedValueOnce(new Response(JSON.stringify({
        definitions: [makeAgentDefinition("first", "topic", { display_name: "First topic agent" })],
      }), { status: 200 }))
      .mockResolvedValueOnce(new Response(JSON.stringify({
        definitions: [makeAgentDefinition("second", "topic", { display_name: "Second topic agent" })],
      }), { status: 200 }));
    const panel = createClassComponent({
      component: AgentDefinitionsPanel,
      target: document.body,
      props: { topicId: "topic-1" },
    });
    destroyLegacyComponent = () => panel.$destroy();
    await vi.waitFor(() => expect(document.body.textContent).toContain("First topic agent"));

    panel.$set({ topicId: "topic-2" });
    await vi.waitFor(() => expect(document.body.textContent).toContain("Second topic agent"));

    expect(fetchSpy).toHaveBeenNthCalledWith(1, "/api/topics/topic-1/agent-definitions", { method: "GET" });
    expect(fetchSpy).toHaveBeenNthCalledWith(2, "/api/topics/topic-2/agent-definitions", { method: "GET" });
    expect(document.body.textContent).not.toContain("First topic agent");
  });
});
