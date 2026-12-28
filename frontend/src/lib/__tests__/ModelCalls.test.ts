// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";

vi.mock("../api/operator", () => ({
  fetchAuditEvents: vi.fn(),
  fetchModelCalls: vi.fn(),
}));

import { ApiError } from "../api/error";
import { fetchAuditEvents, fetchModelCalls } from "../api/operator";
import ModelCalls from "../components/ModelCalls.svelte";
import type { ModelCallListResponse } from "../protocol/ModelCallListResponse";
import type { ModelCallView } from "../protocol/ModelCallView";

let component: ReturnType<typeof mount> | undefined;

afterEach(() => {
  if (component) unmount(component);
  component = undefined;
  document.body.replaceChildren();
  vi.resetAllMocks();
});

const SESSION = "0b0f6c0e-1111-4222-8333-444455556666";
const DELEGATED = "0b0f6c0e-1111-4222-8333-777788889999";

function call(overrides: Partial<ModelCallView> = {}): ModelCallView {
  return {
    id: "call-1", ended_at: "2026-12-24T10:00:00Z", session_id: SESSION, turn_id: "turn-1", purpose: "reply",
    model: "serving-model", outcome: "finished", sent: true, input_tokens: 2000, output_tokens: 40,
    cache_read_tokens: 1800, cache_write_tokens: 150, cache_verdict: "served", cost_microcents: 1_230_000,
    duration_ms: 900, ...overrides,
  };
}

function page(overrides: Partial<ModelCallListResponse> = {}): ModelCallListResponse {
  return {
    calls: [call()],
    sessions: [{ id: SESSION, agent_id: "assistant", agent_display_name: "Assistant", origin: { kind: "direct" } }],
    totals: { calls: 1, input_tokens: 2000, output_tokens: 40, cache_read_tokens: 1800, cache_write_tokens: 150 },
    program_turns: [],
    next_cursor: null,
    ...overrides,
  };
}

function rows(): HTMLTableRowElement[] {
  return Array.from(document.querySelectorAll<HTMLTableRowElement>("tbody tr.call"));
}

function cells(row: HTMLTableRowElement): string[] {
  return Array.from(row.querySelectorAll("td")).map((cell) => cell.textContent?.replace(/\s+/g, " ").trim() ?? "");
}

function buttonNamed(name: string): HTMLButtonElement | undefined {
  return Array.from(document.querySelectorAll("button")).find((button) => button.textContent?.trim() === name);
}

describe("ModelCalls", () => {
  it("lists a session's calls and those of the work it set going, each with what it was for", async () => {
    vi.mocked(fetchModelCalls).mockResolvedValue(page({
      calls: [
        call({ id: "call-3", session_id: DELEGATED, purpose: "conversation_summary", cost_microcents: null,
          cache_read_tokens: null, cache_write_tokens: null, cache_verdict: null }),
        call({ id: "call-2", purpose: null, input_tokens: null, output_tokens: null, outcome: "failed" }),
        call(),
      ],
      sessions: [
        { id: SESSION, agent_id: "assistant", agent_display_name: "Assistant", origin: { kind: "direct" } },
        { id: DELEGATED, agent_id: "researcher", agent_display_name: "Researcher", origin: { kind: "delegation", parent_session_id: SESSION } },
      ],
      totals: { calls: 3, input_tokens: 4000, output_tokens: 80, cache_read_tokens: 1800, cache_write_tokens: 150 },
    }));
    component = mount(ModelCalls, { target: document.body, props: { sessionId: SESSION } });
    await vi.waitFor(() => expect(rows()).toHaveLength(3));

    expect(fetchModelCalls).toHaveBeenCalledExactlyOnceWith({ sessionId: SESSION, limit: 100 });
    const [delegated, unnamed, own] = rows().map(cells);
    expect(delegated[1]).toBe("Delegated · Researcher");
    expect(rows()[0].querySelector("a")?.getAttribute("href")).toBe(`/conversations/${DELEGATED}`);
    expect(delegated[2]).toBe("Summary of earlier conversation");
    expect(delegated[5]).toBe("Not reported");
    expect(delegated[6]).toBe("No price");
    expect(unnamed[1]).toBe("This session");
    expect(unnamed[2]).toBe("Not recorded");
    expect(unnamed[4]).toBe("Not reported");
    expect(unnamed[7]).toBe("failed");
    expect(own.slice(1, 5)).toEqual(["This session", "Agent's turn", "serving-model", "2,000 in, 40 out"]);
    expect(own[5]).toContain("Served from cache");
    expect(own[5]).toContain("1,800 read from cache, 150 written to cache");
    expect(own.slice(6, 8)).toEqual(["$0.0123", "finished"]);
    const totals = document.querySelector('[aria-label="Call totals"]')?.textContent?.replace(/\s+/g, " ");
    expect(totals).toContain("3 calls");
    expect(totals).toContain("4,000 tokens in");
    expect(totals).toContain("1,800 read from cache, 150 written to cache");
    expect(document.body.textContent).toContain(`Caused by session ${SESSION}`);
  });

  it("lists the calls that belong to no session when none is named", async () => {
    vi.mocked(fetchModelCalls).mockResolvedValue(page({
      calls: [call({ session_id: null, turn_id: null, purpose: "schedule_check" })], sessions: [],
    }));
    component = mount(ModelCalls, { target: document.body });
    await vi.waitFor(() => expect(rows()).toHaveLength(1));

    expect(fetchModelCalls).toHaveBeenCalledExactlyOnceWith({ sessionId: undefined, limit: 100 });
    expect(cells(rows()[0]).slice(1, 3)).toEqual(["No session", "Schedule's check before a run"]);
    expect(document.body.textContent).toContain("Calls outside any session");
  });

  it("says which turns' calls it cannot list, and what their program reported of them", async () => {
    vi.mocked(fetchModelCalls).mockResolvedValue(page({
      program_turns: [{
        program: "Codex", provider_id: "codex", turns: 2, reported_calls: 7, input_tokens: 52000, output_tokens: 900,
        output_turns: 2, cache_read_tokens: 48000, cache_write_tokens: null,
      }],
    }));
    component = mount(ModelCalls, { target: document.body, props: { sessionId: SESSION } });
    await vi.waitFor(() => expect(rows()).toHaveLength(1));

    const note = document.querySelector('[role="note"][aria-label="Model calls this list cannot show"]');
    const said = note?.textContent?.replace(/\s+/g, " ").trim();
    expect(said).toContain("2 turns here ran in Codex");
    expect(said).toContain("not in this list or its totals");
    expect(said).toContain("Codex reported 7 calls of its own: 52,000 tokens in, 900 out, 48,000 read from cache.");
  });

  it("does not say a session caused no model call where its turns ran in an installed program", async () => {
    vi.mocked(fetchModelCalls).mockResolvedValue(page({
      calls: [],
      totals: { calls: 0, input_tokens: 0, output_tokens: 0, cache_read_tokens: 0, cache_write_tokens: 0 },
      program_turns: [{
        program: "Claude Code", provider_id: "claude-plan", turns: 1, reported_calls: 0, input_tokens: null,
        output_tokens: null, output_turns: 0, cache_read_tokens: null, cache_write_tokens: null,
      }],
    }));
    component = mount(ModelCalls, { target: document.body, props: { sessionId: SESSION } });
    await vi.waitFor(() => expect(document.querySelector('[role="note"]')).not.toBeNull());

    const said = document.body.textContent?.replace(/\s+/g, " ") ?? "";
    expect(said).toContain("1 turn here ran in Claude Code");
    expect(said).toContain("Claude Code reported none of the calls it made.");
    expect(said).toContain("Swage made no direct model calls for this session.");
    expect(said).not.toContain("No model calls for this session.");
    expect(document.querySelector("table")).toBeNull();
  });

  it("reads older calls from where the page ended", async () => {
    const cursor = { ended_at: "2026-12-24T10:00:00Z", id: "call-1" };
    vi.mocked(fetchModelCalls)
      .mockResolvedValueOnce(page({ next_cursor: cursor }))
      .mockResolvedValueOnce(page({ calls: [call({ id: "call-0" })] }));
    component = mount(ModelCalls, { target: document.body, props: { sessionId: SESSION } });
    await vi.waitFor(() => expect(rows()).toHaveLength(1));

    buttonNamed("Show older calls")!.click();
    await vi.waitFor(() => expect(rows()).toHaveLength(2));

    expect(fetchModelCalls).toHaveBeenLastCalledWith({ sessionId: SESSION, before: cursor, limit: 100 });
    expect(buttonNamed("Show older calls")).toBeUndefined();
  });

  it("names the session an older call is recorded under, which no newer call was", async () => {
    const cursor = { ended_at: "2026-12-24T10:00:00Z", id: "call-1" };
    const [asked] = page().sessions;
    vi.mocked(fetchModelCalls)
      .mockResolvedValueOnce(page({ next_cursor: cursor }))
      .mockResolvedValueOnce(page({
        calls: [call({ id: "call-0", session_id: DELEGATED })],
        sessions: [asked, { id: DELEGATED, agent_id: "researcher", agent_display_name: "Researcher", origin: { kind: "direct" } }],
      }));
    component = mount(ModelCalls, { target: document.body, props: { sessionId: SESSION } });
    await vi.waitFor(() => expect(rows()).toHaveLength(1));

    buttonNamed("Show older calls")!.click();
    await vi.waitFor(() => expect(rows()).toHaveLength(2));
    expect(cells(rows()[1])[1]).toContain("Researcher");
  });

  it("tells the workers of two runs of one workflow apart, by their work and what each run was given", async () => {
    const worker = (id: string, given: string, label: string | null) => ({
      id, agent_id: "__workflow_ephemeral__", agent_display_name: "Workflow worker",
      origin: { kind: "workflow_worker" as const, run_id: `run-${id}` },
      workflow_worker: { run_id: `run-${id}`, run_name: "survey", run_given: given, label },
    });
    const [asked] = page().sessions;
    vi.mocked(fetchModelCalls).mockResolvedValue(page({
      calls: [call({ id: "call-a", session_id: "worker-a" }), call({ id: "call-b", session_id: "worker-b" })],
      sessions: [asked, worker("worker-a", "Bath", "Read the sources"), worker("worker-b", "Wells", null)],
    }));
    component = mount(ModelCalls, { target: document.body, props: { sessionId: SESSION } });
    await vi.waitFor(() => expect(rows()).toHaveLength(2));

    const [first, second] = rows().map((row) => cells(row)[1]);
    expect(first).toContain("Read the sources");
    expect(first).toContain("survey: Bath");
    expect(second).toContain("survey: Wells");
    expect(document.body.textContent).not.toContain("__workflow_ephemeral__");
  });

  it("says a call was not sent rather than that it was free", async () => {
    vi.mocked(fetchModelCalls).mockResolvedValue(page({
      calls: [call({ sent: false, outcome: "failed", input_tokens: null, output_tokens: null, cost_microcents: 0 })],
    }));
    component = mount(ModelCalls, { target: document.body, props: { sessionId: SESSION } });
    await vi.waitFor(() => expect(rows()).toHaveLength(1));
    expect(cells(rows()[0])[4]).toBe("None used");
    expect(cells(rows()[0])[6]).toBe("Not sent");
  });

  it.each(["interrupted", "failed"])("says a call that was %s cost at least what was reported", async (outcome) => {
    vi.mocked(fetchModelCalls).mockResolvedValue(page({ calls: [call({ outcome, cost_microcents: 1_239_999 })] }));
    component = mount(ModelCalls, { target: document.body, props: { sessionId: SESSION } });
    await vi.waitFor(() => expect(rows()).toHaveLength(1));
    expect(cells(rows()[0])[6]).toBe("at least $0.0123");
  });

  it("reads a page of older calls once, however often it is asked for meanwhile", async () => {
    const cursor = { ended_at: "2026-12-24T10:00:00Z", id: "call-1" };
    let answer: (older: ReturnType<typeof page>) => void = () => {};
    vi.mocked(fetchModelCalls)
      .mockResolvedValueOnce(page({ next_cursor: cursor }))
      .mockImplementation(() => new Promise((resolve) => { answer = resolve; }));
    component = mount(ModelCalls, { target: document.body, props: { sessionId: SESSION } });
    await vi.waitFor(() => expect(rows()).toHaveLength(1));

    const older = buttonNamed("Show older calls")!;
    older.click();
    flushSync();
    expect(older.disabled).toBe(true);
    older.click();
    // A press that reaches the page anyway, as one made before it redrew does.
    older.disabled = false;
    older.click();
    answer(page({ calls: [call({ id: "call-0" })] }));
    await vi.waitFor(() => expect(rows()).toHaveLength(2));

    expect(fetchModelCalls).toHaveBeenCalledTimes(2);
  });

  it("opens everything recorded for a call, and closes it again", async () => {
    vi.mocked(fetchModelCalls).mockResolvedValue(page());
    vi.mocked(fetchAuditEvents).mockResolvedValue({ events: [{
      id: "call-1", session_id: SESSION, entity_kind: "completion", entity_id: "call-1", event_kind: "completion",
      summary: "completion serving-model finished", metadata: { messages: [{ role: "user", content: "What was sent" }] },
      created_at: "2026-12-24T10:00:00Z",
    }], next_cursor: null });
    component = mount(ModelCalls, { target: document.body, props: { sessionId: SESSION } });
    await vi.waitFor(() => expect(rows()).toHaveLength(1));

    buttonNamed("View record")!.click();
    await vi.waitFor(() => expect(document.querySelector("tr.recorded pre")?.textContent).toContain("What was sent"));
    expect(fetchAuditEvents).toHaveBeenCalledExactlyOnceWith({
      entityKind: "completion", entityId: "call-1", eventKind: "completion", limit: 1,
    });

    buttonNamed("Close")!.click();
    flushSync();
    expect(document.querySelector("tr.recorded")).toBeNull();
  });

  it("says so when no session has the id asked for", async () => {
    vi.mocked(fetchModelCalls).mockRejectedValue(new ApiError(404, null, "HTTP 404 from GET /api/operator/model-calls"));
    component = mount(ModelCalls, { target: document.body, props: { sessionId: SESSION } });
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')?.textContent).toBe("No session has that id."));
    expect(document.querySelector("table")).toBeNull();
  });

  it("shows another session's calls when asked, and puts it in the address", async () => {
    vi.mocked(fetchModelCalls).mockResolvedValue(page({ calls: [], totals: {
      calls: 0, input_tokens: null, output_tokens: null, cache_read_tokens: null, cache_write_tokens: null,
    } }));
    const navigate = vi.fn();
    component = mount(ModelCalls, { target: document.body, props: { onNavigate: navigate } });
    await vi.waitFor(() => expect(document.body.textContent).toContain("No model calls outside a session."));

    const input = document.querySelector<HTMLInputElement>('form[aria-label="Filter model calls by session"] input')!;
    input.value = ` ${SESSION} `;
    input.dispatchEvent(new Event("input", { bubbles: true }));
    document.querySelector<HTMLFormElement>('form[aria-label="Filter model calls by session"]')!
      .dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));

    await vi.waitFor(() => expect(document.body.textContent).toContain("No model calls for this session."));
    expect(fetchModelCalls).toHaveBeenLastCalledWith({ sessionId: SESSION, limit: 100 });
    expect(navigate).toHaveBeenCalledExactlyOnceWith(`/activity?calls=${SESSION}`);
  });

  it("says not reported rather than 0 when providers reported no tokens or cache use", async () => {
    vi.mocked(fetchModelCalls).mockResolvedValue(page({
      calls: [
        call({
          id: "call-unreported",
          input_tokens: null,
          output_tokens: null,
          cache_read_tokens: null,
          cache_write_tokens: null,
          cache_verdict: null,
        }),
        call({
          id: "call-input-only",
          input_tokens: 120,
          output_tokens: null,
          cache_read_tokens: null,
          cache_write_tokens: null,
          cache_verdict: null,
        }),
      ],
      totals: {
        calls: 2,
        input_tokens: null,
        output_tokens: null,
        cache_read_tokens: null,
        cache_write_tokens: null,
      },
    }));
    component = mount(ModelCalls, { target: document.body, props: { sessionId: SESSION } });
    await vi.waitFor(() => expect(rows()).toHaveLength(2));

    const totals = document.querySelector('[aria-label="Call totals"]')?.textContent?.replace(/\s+/g, " ");
    expect(totals).toContain("2 calls");
    expect(totals).toContain("Tokens not reported");
    expect(totals).toContain("Cache not reported");
    expect(totals).not.toContain("0 tokens in");
    expect(totals).not.toContain("0 read from cache");
    expect(cells(rows()[1])[4]).toBe("120 in, out not reported");
  });
});
