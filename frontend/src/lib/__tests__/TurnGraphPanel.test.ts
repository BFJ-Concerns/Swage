// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import TurnGraphPanel from "../components/TurnGraphPanel.svelte";
import type { TurnGraph } from "../protocol/TurnGraph";
import type { TurnGraphResponse } from "../protocol/TurnGraphResponse";

type MountedComponent = ReturnType<typeof mount>;

const shipped: TurnGraph = {
  steps: [
    { id: "context_program", slot: "context_program", filler: { kind: "builtin" } },
    { id: "succession", slot: "succession", filler: { kind: "builtin" } },
  ],
  hooks: [],
  branches: [],
};

const serving: TurnGraph = {
  steps: [
    shipped.steps[0],
    { id: "prepare_notes", slot: "succession", position: "before", filler: { kind: "plugin", name: "notes" } },
    { id: "succession", slot: "succession", filler: { kind: "plugin", name: "summariser" } },
    { id: "finish_notes", slot: "succession", position: "after", filler: { kind: "workflow", name: "finish-notes" } },
  ],
  hooks: [
    { point: "tool_call", plugin: "guard", mode: "veto" },
    { point: "message_inbound", function: "normalise", plugin: "basic-normaliser", mode: "rewrite" },
  ],
  branches: [{ id: "trial", from: "succession", steps: [{ id: "trial-succession", slot: "succession", filler: { kind: "builtin" } }] }],
};

const response: TurnGraphResponse = {
  active: 1,
  revisions: [
    { revision: 0, graph: shipped, activation: "superseded", failure: null, created_at: "2026-10-16T20:00:00Z" },
    {
      revision: 1,
      graph: serving,
      activation: "active",
      failure: null,
      created_at: "2026-10-16T20:01:00Z",
    },
    {
      revision: 2,
      graph: { steps: [...shipped.steps, shipped.steps[1]], hooks: [], branches: [], declined_placements: ["call-guard"] },
      activation: "failed",
      failure: "step 'succession' is used twice",
      created_at: "2026-10-16T20:02:00Z",
    },
  ],
  placements: [
    {
      source: { plugin: "call-guard", revision: 3 },
      placement: { kind: "step", id: "guard_calls", slot: "tool_dispatch", position: "before" },
      outcome: { status: "placed" },
      since: "2026-10-16T20:03:00Z",
    },
    {
      source: { plugin: "turn-watch", revision: 1 },
      placement: { kind: "hook", point: "turn_start", mode: "rewrite" },
      outcome: { status: "refused", reason: "hook at 'turn_start' supports observe mode" },
      since: "2026-10-16T20:03:00Z",
    },
  ],
  composed: {
    ...serving,
    steps: [
      ...serving.steps,
      {
        id: "guard_calls",
        slot: "tool_dispatch",
        position: "before",
        filler: { kind: "plugin", name: "call-guard" },
        placed_by: { plugin: "call-guard", revision: 3 },
      },
    ],
    hooks: [
      ...(serving.hooks ?? []),
      { point: "turn_end", plugin: "turn-log", mode: "observe", placed_by: { plugin: "turn-log", revision: 2 } },
    ],
  },
};

function jsonResponse(body: unknown): Response {
  return new Response(JSON.stringify(body), { status: 200, headers: { "Content-Type": "application/json" } });
}

const switchedOn = {
  service: { state: "serving" }, enabled_for_install: true, enabled_topics: [], disabled_topics: [],
};

describe("TurnGraphPanel", () => {
  let component: MountedComponent | undefined;

  it("says where a plugin is switched off, and lets it be chosen only where it would serve", async () => {
    const able = { ...switchedOn, provides: { tools: [], slots: ["context_program"] } };
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => String(input).includes("/api/plugins")
      ? jsonResponse({ plugins: [
          { ...able, name: "everywhere" },
          { ...able, name: "nowhere", enabled_for_install: false },
          { ...able, name: "one-topic", enabled_for_install: false, enabled_topics: ["a"] },
          { ...able, name: "most-topics", disabled_topics: ["a", "b"] },
          { ...able, name: "broken", service: { state: "failed", reason: "does not load" } },
        ] })
      : jsonResponse({
          active: 0, placements: [], composed: shipped,
          revisions: [{ ...response.revisions[0], activation: "active" }],
        }));
    component = mount(TurnGraphPanel, { target: document.body });
    const section = await vi.waitFor(() => {
      const found = document.querySelector('[aria-label="Who does each step"]');
      expect(found?.querySelector("select")).not.toBeNull();
      return found!;
    });

    expect([...section.querySelectorAll("option")].map((option) => [option.textContent, option.disabled])).toEqual([
      ["Swage", false],
      ["plugin everywhere", false],
      ["plugin nowhere (switched off)", true],
      ["plugin one-topic (on in 1 topic only)", false],
      ["plugin most-topics (off in 2 topics)", false],
      ["plugin broken (not running)", true],
    ]);
    expect(section.textContent).toContain("can be chosen once it is enabled under Plugins");
  });

  it("can give requests to a judge plugin and return them to the person's rules", async () => {
    const held = gateway();
    held.serve({ ...shipped, steps: [shipped.steps[0], { id: "judge", slot: "judge", filler: { kind: "builtin" } }] });
    const { selects, choose } = await stepChoices();
    for (const value of ["plugin:mine", "builtin"]) {
      flushSync(() => choose(1, value));
      await vi.waitFor(() => {
        expect(selects()[1].disabled).toBe(false);
        expect(held.revisions[held.active()].graph.steps[1].filler).toEqual(
          value === "builtin" ? { kind: "builtin" } : { kind: "plugin", name: "mine" },
        );
      });
    }
  });

  it("hands a step to an installed plugin as a new revision of what serves now", async () => {
    const start: TurnGraphResponse = {
      active: 0, placements: [], composed: shipped,
      revisions: [{ ...response.revisions[0], activation: "active" }],
    };
    const proposals: { graph: TurnGraph }[] = [];
    let refuse = false;
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const url = String(input);
      if (url.includes("/api/plugins")) {
        return jsonResponse({ plugins: [
          { ...switchedOn, name: "house-note", provides: { tools: [], slots: ["context_program"] } },
          { ...switchedOn, name: "other", provides: { tools: [], slots: ["prepare_notes"] } },
        ] });
      }
      if (init?.method === "POST") {
        const proposal = JSON.parse(String(init.body)) as { graph: TurnGraph };
        proposals.push(proposal);
        return jsonResponse({
          revision: 1, graph: proposal.graph, created_at: "2026-10-16T20:01:00Z",
          activation: refuse ? "failed" : "active", failure: refuse ? "plugin 'house-note' is disabled" : null,
        });
      }
      return jsonResponse(start);
    });
    component = mount(TurnGraphPanel, { target: document.body });
    await vi.waitFor(() => expect(document.querySelector('[aria-label="Who does each step"] select')).not.toBeNull());

    const section = document.querySelector('[aria-label="Who does each step"]')!;
    expect(section.querySelectorAll("select")).toHaveLength(1);
    const choose = () => {
      const select = section.querySelector("select")!;
      expect([...select.options].map((option) => option.textContent)).toEqual(["Swage", "plugin house-note"]);
      select.value = "plugin:house-note";
      select.dispatchEvent(new Event("change", { bubbles: true }));
    };
    choose();
    await vi.waitFor(() => expect(section.querySelector('[role="status"]')?.textContent).toContain("Saved as revision 1"));
    expect(proposals[0].graph.steps).toEqual([
      { ...shipped.steps[0], filler: { kind: "plugin", name: "house-note" } }, shipped.steps[1],
    ]);

    refuse = true;
    choose();
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')?.textContent)
      .toContain("Nothing was changed: plugin 'house-note' is disabled"));
    expect(section.querySelector('[role="status"]')).toBeNull();
    await vi.waitFor(() => expect(section.querySelector("select")!.value).toBe("builtin"));
  });

  // A gateway that keeps revisions and refuses a change made from another
  // than the one serving, as the real one does.
  function gateway() {
    const held = {
      revisions: [{ ...response.revisions[0], activation: "active" }] as TurnGraphResponse["revisions"],
      unreadable: false,
      serve(graph: TurnGraph) {
        const revision = held.revisions.length;
        for (const earlier of held.revisions) earlier.activation = "superseded";
        held.revisions.push({ revision, graph, activation: "active", failure: null, created_at: "2026-10-16T20:01:00Z" });
        return held.revisions[revision];
      },
      active: () => held.revisions.find((revision) => revision.activation === "active")!.revision,
    };
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const url = String(input);
      if (url.includes("/api/plugins")) {
        return jsonResponse({ plugins: ["mine", "theirs"].map((name) => (
          { ...switchedOn, name, provides: { tools: [], slots: ["context_program", "succession", "judge"] } })) });
      }
      if (init?.method === "POST") {
        const body = JSON.parse(String(init.body)) as { graph?: TurnGraph; replaces?: number };
        if (body.replaces !== held.active()) {
          return new Response(JSON.stringify({ code: "conflict", message: "another revision serves" }),
            { status: 409, headers: { "Content-Type": "application/json" } });
        }
        if (body.graph) return jsonResponse(held.serve(body.graph));
        const again = held.revisions[Number(/revisions\/(\d+)\/activate/.exec(url)![1])];
        for (const other of held.revisions) other.activation = "superseded";
        again.activation = "active";
        return jsonResponse(again);
      }
      if (held.unreadable) return new Response("down", { status: 503 });
      if (url.includes("/diff/")) {
        return jsonResponse({ from: 0, to: 1, steps_added: [], steps_removed: [], steps_reordered: [], steps_refilled: [], hooks_attached: [], hooks_detached: [], hooks_reordered: false, branches_added: [], branches_removed: [], placements_declined: [], placements_readmitted: [] });
      }
      return jsonResponse({ active: held.active(), revisions: held.revisions, placements: [], composed: held.revisions[held.active()].graph });
    });
    return held;
  }
  const filledBy = (graph: TurnGraph, index: number, name: string): TurnGraph =>
    ({ ...graph, steps: graph.steps.map((step, at) => at === index ? { ...step, filler: { kind: "plugin", name } } : step) });
  async function stepChoices() {
    component = mount(TurnGraphPanel, { target: document.body });
    await vi.waitFor(() => expect(document.querySelectorAll('[aria-label="Who does each step"] select')).toHaveLength(2));
    const section = document.querySelector('[aria-label="Who does each step"]')!;
    const selects = () => [...section.querySelectorAll("select")];
    return {
      section, selects,
      choose(index: number, value: string) {
        selects()[index].value = value;
        selects()[index].dispatchEvent(new Event("change", { bubbles: true }));
      },
      press(name: string) {
        [...document.querySelectorAll("button")].find((button) => button.textContent?.trim() === name)!.click();
      },
    };
  }

  it("keeps a choice to look at where somebody else changed the steps meanwhile", async () => {
    const held = gateway();
    const { section, selects, choose, press } = await stepChoices();
    held.serve(filledBy(held.revisions[0].graph, 1, "theirs"));

    choose(0, "plugin:mine");
    await vi.waitFor(() => expect(section.querySelector('[role="alert"]')?.textContent)
      .toMatch(/not saved.*You chose plugin mine here, and Swage does it now/));
    // Nothing of theirs was undone, and the page shows it.
    expect(held.revisions).toHaveLength(2);
    expect(selects().map((select) => select.value)).toEqual(["builtin", "plugin:theirs"]);

    await vi.waitFor(() => expect(selects()[0].disabled).toBe(false));
    press("Use plugin mine");
    await vi.waitFor(() => expect(section.querySelector('[role="status"]')?.textContent).toContain("Saved as revision 2"));
    expect(section.querySelector('[role="alert"]')).toBeNull();
    expect(held.revisions[2].graph.steps.map((step) => step.filler)).toEqual([
      { kind: "plugin", name: "mine" }, { kind: "plugin", name: "theirs" },
    ]);
  });

  it("shows a saved choice though the page cannot be read again after it", async () => {
    const held = gateway();
    const { section, selects, choose } = await stepChoices();
    held.unreadable = true;
    choose(0, "plugin:mine");
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')?.textContent).toContain("The change was made"));
    expect(section.querySelector('[role="status"]')?.textContent).toContain("Saved as revision 1");
    await vi.waitFor(() => expect(selects()[0].disabled).toBe(false));
    expect(selects()[0].value).toBe("plugin:mine");
  });

  it("says which revision serves after going back to another, and refuses to undo one it has not shown", async () => {
    const held = gateway();
    const { section, choose, press } = await stepChoices();
    choose(0, "plugin:mine");
    await vi.waitFor(() => expect(section.querySelector('[role="status"]')?.textContent).toContain("Saved as revision 1"));
    const pick = (revision: number) => {
      flushSync(() => [...document.querySelectorAll<HTMLButtonElement>('[aria-label="Turn graph revisions"] button')][revision].click());
      press("Use this revision");
    };
    await vi.waitFor(() => expect(section.querySelector("select")!.disabled).toBe(false));
    pick(0);
    await vi.waitFor(() => expect(section.querySelector('[role="status"]')?.textContent).toContain("Revision 0 serves from the next turn"));
    expect(section.textContent).not.toContain("Saved as revision 1");

    held.serve(filledBy(held.revisions[0].graph, 1, "theirs"));
    pick(1);
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')?.textContent)
      .toMatch(/Nothing was changed.*revision 2 serves now/));
    expect(held.active()).toBe(2);
    expect(section.querySelector('[role="status"]')).toBeNull();
  });

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
    vi.restoreAllMocks();
  });

  it("lists every revision with how it ended and what it changed, and lets an earlier one serve", async () => {
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const url = String(input);
      if (url.includes("/api/plugins")) return jsonResponse({ plugins: [] });
      if (url.endsWith("/api/turn-graph")) return jsonResponse(response);
      if (url.includes("/diff/0/1")) {
        return jsonResponse({
          from: 0, to: 1, steps_added: [response.revisions[1].graph.steps[1], response.revisions[1].graph.steps[3]], steps_removed: [], steps_reordered: [],
          steps_refilled: [{ id: "succession", before: { kind: "builtin" }, after: { kind: "plugin", name: "summariser" } }],
          hooks_attached: response.revisions[1].graph.hooks, hooks_detached: [], hooks_reordered: false,
          branches_added: [{ id: "trial", from: "succession", steps: [] }], branches_removed: [],
          placements_declined: [], placements_readmitted: [],
        });
      }
      if (url.includes("/diff/1/2")) {
        return jsonResponse({ from: 1, to: 2, steps_added: [], steps_removed: [], steps_reordered: [], steps_refilled: [], hooks_attached: [], hooks_detached: [], hooks_reordered: false, branches_added: [], branches_removed: [], placements_declined: ["call-guard"], placements_readmitted: [] });
      }
      if (init?.method === "POST" && url.endsWith("/revisions/0/activate")) {
        return jsonResponse({ ...response.revisions[0], activation: "active" });
      }
      return jsonResponse(response);
    });
    component = mount(TurnGraphPanel, { target: document.body });
    await vi.waitFor(() => expect(document.body.textContent).toContain("Revision 2"));

    const placed = document.querySelector('[aria-label="Placed by plugins"]')!;
    expect(placed.textContent).toContain("call-guard revision 3: step guard_calls before tool_dispatch");
    expect(placed.textContent).toContain("Placed · since 2026-10-16T20:03:00Z");
    expect(placed.textContent).toContain("Refused: hook at 'turn_start' supports observe mode");

    const list = document.querySelector('[aria-label="Turn graph revisions"]')!;
    expect(list.textContent).toContain("Active");
    expect(list.textContent).toContain("Failed: step 'succession' is used twice");
    await vi.waitFor(() => expect(list.textContent).toContain("succession: built in → plugin summariser"));
    expect(list.textContent).toContain("hook guard at tool_call (veto)");
    expect(list.textContent).toContain("hook normalise (default basic-normaliser) at message_inbound (rewrite)");
    expect(list.textContent).toContain("branch trial from succession");

    const detail = document.querySelector('[aria-label="Revision 1 details"]')!;
    expect(detail.textContent).toContain("prepare_notes — before succession: plugin notes");
    expect(detail.textContent).toContain("succession: plugin summariser");
    expect(detail.textContent).toContain("finish_notes — after succession: workflow finish-notes");
    // The serving revision shows the graph a turn runs, placements and all.
    expect(detail.textContent).toContain("guard_calls — before tool_dispatch: plugin call-guard · placed by plugin call-guard");
    expect(detail.textContent).toContain("guard at tool_call — veto");
    expect(detail.textContent).toContain("normalise (default basic-normaliser) at message_inbound — rewrite");
    expect(detail.textContent).toContain("turn-log at turn_end — observe · placed by plugin turn-log");
    expect(detail.textContent).toContain("recorded only, not returned");
    expect(detail.querySelector("button.btn")).toBeNull();

    // A failed revision shows what it declared, duplicate step id and all.
    const two = Array.from(list.querySelectorAll("button")).find((button) => button.textContent?.includes("Revision 2"))!;
    flushSync(() => two.click());
    const twoDetail = document.querySelector('[aria-label="Revision 2 details"]')!;
    expect(twoDetail.querySelectorAll("ol.plain li")).toHaveLength(3);
    expect(twoDetail.textContent).toContain("Declines placements from");
    expect(list.textContent).toContain("declines call-guard's placements");

    const zero = Array.from(list.querySelectorAll("button")).find((button) => button.textContent?.includes("Revision 0"))!;
    flushSync(() => zero.click());
    const zeroDetail = document.querySelector('[aria-label="Revision 0 details"]')!;
    const serve = zeroDetail.querySelector<HTMLButtonElement>("button.btn")!;
    expect(serve.textContent).toContain("Use this revision");
    flushSync(() => serve.click());
    await vi.waitFor(() => {
      const activated = fetchSpy.mock.calls.find(([, init]) => init?.method === "POST");
      expect(activated?.[0]).toContain("/api/turn-graph/revisions/0/activate");
    });
  });
});
