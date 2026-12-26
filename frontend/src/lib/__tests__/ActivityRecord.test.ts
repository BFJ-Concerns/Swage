// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";

vi.mock("../api/operator", () => ({
  fetchAuditEvents: vi.fn(async () => ({ events: [], next_cursor: null })),
  fetchModelCalls: vi.fn(),
  fetchOperatorHistory: vi.fn(),
}));
vi.mock("../api/turns", () => ({
  fetchTurnContext: vi.fn(),
}));

import { fetchAuditEvents, fetchModelCalls, fetchOperatorHistory } from "../api/operator";
import { fetchTurnContext } from "../api/turns";
import ActivityRecord from "../components/ActivityRecord.svelte";

let component: ReturnType<typeof mount> | undefined;

afterEach(() => {
  if (component) unmount(component);
  component = undefined;
  document.body.replaceChildren();
  vi.resetAllMocks();
});

const emptyHistory = () => ({ configuration_changes: [], variant_selections: [], assembly_reports: [] });

function buttonNamed(name: string): HTMLButtonElement | undefined {
  return Array.from(document.querySelectorAll("button")).find((button) => button.textContent?.trim() === name);
}

function showView(name: string): void {
  const button = document.querySelector<HTMLButtonElement>(`[role="group"][aria-label="Which record"] button:nth-child(${
    ["Events", "Model calls", "Setting changes", "Variants chosen", "Turn context"].indexOf(name) + 1
  })`);
  expect(button?.textContent?.trim()).toBe(name);
  button!.click();
  flushSync();
}

function inputLabelled(form: HTMLFormElement, label: string): HTMLInputElement {
  const found = Array.from(form.querySelectorAll("label")).find((entry) => entry.querySelector("span")?.textContent === label);
  const input = found?.querySelector("input");
  expect(input, `input labelled ${label}`).toBeTruthy();
  return input as HTMLInputElement;
}

describe("ActivityRecord", () => {
  it("opens the model calls of the session its address asks for without reading audit history", async () => {
    vi.mocked(fetchOperatorHistory).mockResolvedValue(emptyHistory());
    vi.mocked(fetchModelCalls).mockResolvedValue({
      calls: [], sessions: [{ id: "session-1", agent_id: "assistant", origin: { kind: "direct" } }],
      totals: { calls: 0, input_tokens: null, output_tokens: null, cache_read_tokens: null, cache_write_tokens: null },
      program_turns: [],
      next_cursor: null,
    });
    component = mount(ActivityRecord, { target: document.body, props: { modelCalls: { sessionId: "session-1" } } });
    await vi.waitFor(() => expect(document.querySelector('section[aria-label="Model calls"]')).not.toBeNull());
    expect(buttonNamed("Model calls")?.getAttribute("aria-pressed")).toBe("true");
    await vi.waitFor(() => expect(fetchModelCalls).toHaveBeenCalledExactlyOnceWith({ sessionId: "session-1", limit: 100 }));
    await vi.waitFor(() => expect(document.body.textContent).toContain("This session has caused no model call."));
    expect(fetchAuditEvents).not.toHaveBeenCalled();
    expect(fetchOperatorHistory).not.toHaveBeenCalled();
  });

  it("names the whole record and renders configuration, tool, surface and knowledge events", async () => {
    vi.mocked(fetchOperatorHistory).mockResolvedValue(emptyHistory());
    const kinds = ["configuration_change", "tool_call", "surface_module_written", "knowledge_recorded"];
    vi.mocked(fetchAuditEvents).mockResolvedValue({ events: kinds.map((kind, index) => ({
      id: `event-${index}`, session_id: "session-1", entity_kind: "example", entity_id: `entity-${index}`,
      event_kind: kind, summary: `Activity ${index}`, metadata: {}, created_at: "2026-10-04T10:00:00Z",
    })), next_cursor: null });
    component = mount(ActivityRecord, { target: document.body });
    await vi.waitFor(() => expect(document.querySelectorAll(".audit-entry")).toHaveLength(4));
    const record = document.querySelector('section[aria-label="Record"]');
    expect(record).not.toBeNull();
    const shown = Array.from(record!.querySelectorAll(".audit-entry .kind")).map((kind) => kind.textContent);
    expect(shown).toEqual(kinds);
    expect(buttonNamed("Events")?.getAttribute("aria-pressed")).toBe("true");
  });

  it("shows what a tool call and a completion returned as text", async () => {
    vi.mocked(fetchOperatorHistory).mockResolvedValue(emptyHistory());
    const recorded = (id: string, kind: string, metadata: Record<string, unknown>) => ({
      id, session_id: "session-1", entity_kind: kind, entity_id: id, event_kind: kind,
      summary: kind, metadata, created_at: "2026-11-26T10:00:00Z",
    });
    vi.mocked(fetchAuditEvents).mockResolvedValue({ events: [
      recorded("call", "tool_call", { tool: "shell", status: "success", result: "line one\nline \"two\"" }),
      recorded("cut", "completion", { finish_reason: "length", content: "a summary that stops mid-", tool_calls: [] }),
      recorded("failed", "completion", { content: "the partial answer", error: "upstream stream failure" }),
      recorded("gap", "turn_record_degraded", { error: "context snapshot could not be written" }),
    ], next_cursor: null });
    component = mount(ActivityRecord, { target: document.body });
    await vi.waitFor(() => expect(document.querySelectorAll(".audit-entry")).toHaveLength(4));
    const entries = [...document.querySelectorAll(".audit-entry")];
    const returned = entries.map((entry) => entry.querySelector(".returned pre")?.textContent ?? null);
    expect(returned).toEqual(['line one\nline "two"', "a summary that stops mid-", "the partial answer", null]);
    expect(entries[2].querySelector(".entry-error")?.textContent).toContain("upstream stream failure");
    expect(entries.filter((entry) => entry.querySelector(".entry-error"))).toHaveLength(1);
  });

  it("reads the audit record by the filters the person sets and pages older events", async () => {
    vi.mocked(fetchOperatorHistory).mockResolvedValue(emptyHistory());
    const event = (id: string, kind: string, createdAt: string) => ({
      id,
      session_id: "session-1",
      entity_kind: "surface",
      entity_id: "s-1",
      event_kind: kind,
      summary: `${kind} on surface s-1`,
      metadata: { module_id: "m-1" },
      created_at: createdAt,
    });
    vi.mocked(fetchAuditEvents)
      .mockResolvedValueOnce({
        events: [event("e2", "surface_module_written", "2026-10-04T10:02:00Z")],
        next_cursor: { created_at: "2026-10-04T10:02:00Z", id: "e2" },
      })
      .mockResolvedValueOnce({
        events: [event("e1", "surface_created", "2026-10-04T10:01:00Z")],
        next_cursor: null,
      })
      .mockResolvedValueOnce({
        events: [event("e3", "surface_annotation_created", "2026-10-04T10:03:00Z")],
        next_cursor: null,
      });

    component = mount(ActivityRecord, { target: document.body });

    await vi.waitFor(() => expect(document.querySelector(".audit-entry")).not.toBeNull());
    expect(fetchAuditEvents).toHaveBeenLastCalledWith({
      sessionId: undefined,
      entityKind: undefined,
      entityId: undefined,
      eventKind: undefined,
      before: undefined,
      limit: 50,
    });
    const first = document.querySelector(".audit-entry")!;
    expect(first.querySelector(".kind")?.textContent).toBe("surface_module_written");
    expect(first.querySelector(".entry-meta")?.textContent).toContain("surface s-1");
    expect(first.textContent).toContain('"module_id": "m-1"');

    const older = buttonNamed("Show older events");
    expect(older).toBeDefined();
    older?.click();
    await vi.waitFor(() => expect(document.querySelectorAll(".audit-entry")).toHaveLength(2));
    expect(fetchAuditEvents).toHaveBeenLastCalledWith(
      expect.objectContaining({ before: { created_at: "2026-10-04T10:02:00Z", id: "e2" }, limit: 50 }),
    );
    expect(buttonNamed("Show older events")).toBeUndefined();

    const form = document.querySelector('form[aria-label="Narrow the events"]') as HTMLFormElement;
    const kindInput = inputLabelled(form, "Kind of event");
    kindInput.value = "surface_annotation_created";
    kindInput.dispatchEvent(new Event("input", { bubbles: true }));
    const sessionInput = inputLabelled(form, "Session id");
    sessionInput.value = " session-1 ";
    sessionInput.dispatchEvent(new Event("input", { bubbles: true }));
    form.requestSubmit();
    await vi.waitFor(() =>
      expect(fetchAuditEvents).toHaveBeenLastCalledWith(
        expect.objectContaining({ eventKind: "surface_annotation_created", sessionId: "session-1" }),
      ),
    );
    await vi.waitFor(() =>
      expect(document.querySelector(".audit-entry .kind")?.textContent).toBe("surface_annotation_created"),
    );
    expect(document.querySelectorAll(".audit-entry")).toHaveLength(1);
  });

  it("says when no event matches", async () => {
    vi.mocked(fetchOperatorHistory).mockResolvedValue(emptyHistory());
    vi.mocked(fetchAuditEvents).mockResolvedValue({ events: [], next_cursor: null });
    component = mount(ActivityRecord, { target: document.body });
    await vi.waitFor(() => expect(document.body.textContent).toContain("No event matches."));
    expect(document.querySelector(".audit-entry")).toBeNull();
  });

  it("shows an events request failure as an alert", async () => {
    vi.mocked(fetchOperatorHistory).mockResolvedValue(emptyHistory());
    vi.mocked(fetchAuditEvents).mockRejectedValue(new Error("audit unavailable"));
    component = mount(ActivityRecord, { target: document.body });
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')?.textContent).toContain("audit unavailable"));
    expect(document.querySelector(".audit-entry")).toBeNull();
  });

  it("opens an event's session in place through the navigation it is given", async () => {
    vi.mocked(fetchOperatorHistory).mockResolvedValue(emptyHistory());
    vi.mocked(fetchAuditEvents).mockResolvedValue({ events: [{
      id: "e1", session_id: "session 1", entity_kind: "turn", entity_id: "t-1",
      event_kind: "completion", summary: "done", metadata: {}, created_at: "2026-10-04T10:00:00Z",
    }], next_cursor: null });
    const onNavigate = vi.fn();
    component = mount(ActivityRecord, { target: document.body, props: { onNavigate } });
    await vi.waitFor(() => expect(document.querySelector(".audit-entry")).not.toBeNull());
    const link = Array.from(document.querySelectorAll("a")).find((anchor) => anchor.textContent === "Open the session");
    expect(link?.getAttribute("href")).toBe("/conversations/session%201");
    link!.click();
    expect(onNavigate).toHaveBeenCalledWith("/conversations/session%201");
  });

  it("shows each setting the record names with its prior and new value and keeps the whole objects collapsed", async () => {
    vi.mocked(fetchAuditEvents).mockResolvedValue({ events: [], next_cursor: null });
    const base = {
      default_provider: "proxy-anthropic",
      context: { assembly: "default", timeout: 5 },
      providers: { "proxy-anthropic": { api_key: "[REDACTED]", base_url: "http://a" } },
      models: { sonnet: { model_id: "claude-sonnet-5-5" } },
    };
    vi.mocked(fetchOperatorHistory).mockResolvedValue({
      configuration_changes: [{
        id: "change-1",
        resource_kind: "settings",
        resource_id: "global",
        action: "save_settings",
        source: "operator_http",
        session_id: null,
        prior_state: { ...base, default_model: "sonnet" },
        new_state: { ...base, default_model: "sol", context: { assembly: "compact", timeout: 5 }, judge: { model: "unset" } },
        changes: [
          { path: ["context", "assembly"], label: "Context assembly", prior: "default", new: "compact" },
          { path: ["default_model"], label: "Default model", prior: "sonnet", new: "sol" },
          { path: ["default_model_automatic"], label: "Default model", prior: true, new: false },
          { path: ["judge", "model"], label: "Judge model", prior: null, new: "unset" },
        ],
        recorded_at: "2026-10-04T10:00:00Z",
      }],
      variant_selections: [],
      assembly_reports: [],
    });

    component = mount(ActivityRecord, { target: document.body });
    showView("Setting changes");

    await vi.waitFor(() => expect(document.querySelector(".configuration-entry")).not.toBeNull());
    const headers = Array.from(document.querySelectorAll(".changed-fields thead th")).map((cell) => cell.textContent);
    expect(headers).toEqual(["Setting", "Before", "After"]);
    const rows = Array.from(document.querySelectorAll(".changed-fields tbody tr")).map((row) =>
      Array.from(row.querySelectorAll("th, td")).map((cell) => cell.textContent?.trim()),
    );
    expect(rows).toEqual([
      ["Context assembly", '"default"', '"compact"'],
      ["Default model", '"sonnet"', '"sol"'],
      ["Default model", "Chosen by Swage", "Chosen by you"],
      // A setting recorded as null reads unset; the word as a value stays quoted.
      ["Judge model", "unset", '"unset"'],
    ]);
    const whole = document.querySelector(".configuration-entry details") as HTMLDetailsElement;
    expect(whole).not.toBeNull();
    expect(whole.open).toBe(false);
    expect(whole.querySelector("pre")?.textContent).toContain('"default_model": "sonnet"');
    expect(document.querySelector(".configuration-entry > .state-grid")).toBeNull();
    expect(document.body.textContent).toContain("[REDACTED]");
    // A change made outside any session offers no session to open.
    expect(document.querySelector(".configuration-entry a")).toBeNull();
  });

  it("shows a record that names no setting without field rows", async () => {
    vi.mocked(fetchAuditEvents).mockResolvedValue({ events: [], next_cursor: null });
    vi.mocked(fetchOperatorHistory).mockResolvedValue({
      configuration_changes: [{
        id: "unchanged", resource_kind: "settings", resource_id: "global",
        action: "save_settings", source: "operator_http", session_id: null,
        prior_state: { voice: { speech_model: null, transcription_model: "whisper-1" }, tools: { allow: ["file_read"] } },
        new_state: { tools: { allow: ["file_read"] }, voice: { transcription_model: "whisper-1", speech_model: null } },
        changes: [],
        recorded_at: "2026-10-04T10:00:00Z",
      }],
      variant_selections: [], assembly_reports: [],
    });
    component = mount(ActivityRecord, { target: document.body });
    showView("Setting changes");
    await vi.waitFor(() => expect(document.querySelector(".configuration-entry")).not.toBeNull());
    expect(document.querySelectorAll(".changed-fields tbody tr")).toHaveLength(0);
    expect(document.querySelector(".configuration-entry .quiet")?.textContent)
      .toBe("Nothing differs between the two recorded states.");
  });

  it("shows a loading state while the history request is pending", () => {
    vi.mocked(fetchAuditEvents).mockReturnValue(new Promise(() => {}));
    vi.mocked(fetchOperatorHistory).mockReturnValue(new Promise(() => {}));

    component = mount(ActivityRecord, { target: document.body });
    expect(document.body.textContent).toContain("Reading the events…");

    showView("Setting changes");
    expect(document.body.textContent).toContain("Reading the record…");
  });

  it("shows request failures without inventing history", async () => {
    vi.mocked(fetchAuditEvents).mockResolvedValue({ events: [], next_cursor: null });
    vi.mocked(fetchOperatorHistory).mockRejectedValue(new Error("history unavailable"));

    component = mount(ActivityRecord, { target: document.body });

    for (const view of ["Setting changes", "Variants chosen", "Turn context"]) {
      showView(view);
      await vi.waitFor(() => expect(document.querySelector('[role="alert"]')?.textContent).toContain("history unavailable"));
      expect(document.querySelector(".configuration-entry, .variant-entry, .assembly-entry")).toBeNull();
    }
  });

  it("renders recorded state and attribution, then opens assembly detail in the turn inspector", async () => {
    const secretValue = "actual-secret";
    vi.mocked(fetchAuditEvents).mockResolvedValue({ events: [], next_cursor: null });
    vi.mocked(fetchOperatorHistory).mockResolvedValue({
      configuration_changes: [{
        id: "change-1",
        resource_kind: "provider",
        resource_id: "openai",
        action: "updated",
        source: "settings_ui",
        session_id: "session-1",
        prior_state: { model: "old", api_key: "[REDACTED]" },
        new_state: { model: "new", api_key: "[REDACTED]" },
        changes: [{ path: ["model"], label: "Model", prior: "old", new: "new" }],
        recorded_at: "2026-08-23T10:00:00Z",
      }],
      variant_selections: [{
        id: "variant-1",
        location_id: "context_assembly",
        variant: "compact",
        reason: "drawn",
        turn_id: "turn-1",
        session_id: "session-1",
        recorded_at: "2026-08-23T10:01:00Z",
      }],
      assembly_reports: [{
        turn_id: "turn-1",
        session_id: "session-1",
        topic_id: "topic-1",
        recorded_at: "2026-08-23T10:02:00Z",
        assembly_name: "balanced",
      }],
    });
    vi.mocked(fetchTurnContext).mockResolvedValue({ report: {
      assembly_name: "balanced",
      elements: [{
        name: "provider request",
        source: "recorded context",
        token_count: 20,
        preview: "[REDACTED]",
        priority: 100,
        named_assembly: null,
      }],
      total_tokens: 321,
      budget: null,
      budget_remaining: null,
      compaction_applied: [],
      warnings: [],
      errors: [],
      declared_omissions: [],
      effective_tool_permissions: undefined,
      // A recorded value neither the history entry nor the inspector shows.
      provider_visible: { reasoning: [{ round: 1, content: "", details: { api_key: secretValue } }] },
      duration: { secs: 0, nanos: 1 },
    }, running: false, isolation: null });

    component = mount(ActivityRecord, { target: document.body });

    showView("Setting changes");
    await vi.waitFor(() => expect(document.querySelector(".configuration-entry")).not.toBeNull());
    const change = document.querySelector(".configuration-entry")!;
    expect(change.querySelector(".kind")?.textContent).toBe("updated");
    expect(change.querySelector(".what")?.textContent).toBe("provider openai");
    expect(change.textContent).toContain("Changed through settings_ui");
    expect(change.querySelector("a")?.getAttribute("href")).toBe("/conversations/session-1");
    expect(change.textContent).toContain('"model": "old"');
    expect(change.textContent).toContain('"model": "new"');
    expect(change.textContent).toContain("[REDACTED]");
    expect(document.body.textContent).not.toContain(secretValue);

    showView("Variants chosen");
    await vi.waitFor(() => expect(document.querySelector(".variant-entry")).not.toBeNull());
    const variant = document.querySelector(".variant-entry")!;
    expect(variant.querySelector(".kind")?.textContent).toBe("compact");
    expect(variant.querySelector(".what")?.textContent).toBe("context_assembly");
    expect(variant.textContent).toContain("drawn");
    expect(variant.textContent).toContain("turn turn-1");
    expect(variant.querySelector("a")?.getAttribute("href")).toBe("/conversations/session-1");

    showView("Turn context");
    await vi.waitFor(() => expect(document.querySelector(".assembly-entry")).not.toBeNull());
    const assembly = document.querySelector(".assembly-entry")!;
    expect(assembly.querySelector(".kind")?.textContent).toBe("balanced");
    expect(assembly.textContent).toContain("turn turn-1");
    expect(document.body.textContent).not.toContain("request total:");

    const inspectButton = buttonNamed("Read the turn context");
    expect(inspectButton).toBeDefined();
    inspectButton?.click();

    await vi.waitFor(() => expect(fetchTurnContext).toHaveBeenCalledWith("turn-1"));
    await vi.waitFor(() => expect(document.querySelector(".summary")).not.toBeNull());
    expect(document.querySelector(".summary")?.textContent?.replace(/\s+/g, " ")).toContain(
      "request total: 321 tokens",
    );
    // The inspector opens beside the list, not inside the entry that opened it.
    expect(document.querySelector(".summary")?.closest(".entry")).toBeNull();
    expect(document.body.textContent).toContain("[REDACTED]");
    expect(document.body.textContent).not.toContain(secretValue);
    (document.querySelector('button[aria-label="Close"]') as HTMLButtonElement).click();
    await vi.waitFor(() => expect(document.querySelector(".context-inspector")).toBeNull());
  });
});
