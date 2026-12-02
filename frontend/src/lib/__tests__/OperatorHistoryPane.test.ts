// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";

vi.mock("../api/operator", () => ({
  fetchAuditEvents: vi.fn(async () => ({ events: [], next_cursor: null })),
  fetchOperatorHistory: vi.fn(),
}));
vi.mock("../api/turns", () => ({
  fetchTurnContext: vi.fn(),
}));

import { fetchAuditEvents, fetchOperatorHistory } from "../api/operator";
import { fetchTurnContext } from "../api/turns";
import OperatorHistoryPane from "../components/OperatorHistoryPane.svelte";

let component: ReturnType<typeof mount> | undefined;

afterEach(() => {
  if (component) unmount(component);
  component = undefined;
  document.body.replaceChildren();
  vi.resetAllMocks();
});

describe("OperatorHistoryPane", () => {
  it("names the whole audit record and renders configuration, tool, surface and knowledge events", async () => {
    vi.mocked(fetchOperatorHistory).mockResolvedValue({ configuration_changes: [], variant_selections: [], assembly_reports: [] });
    const kinds = ["configuration_change", "tool_call", "surface_module_written", "knowledge_recorded"];
    vi.mocked(fetchAuditEvents).mockResolvedValue({ events: kinds.map((kind, index) => ({
      id: `event-${index}`, session_id: "session-1", entity_kind: "example", entity_id: `entity-${index}`,
      event_kind: kind, summary: `Activity ${index}`, metadata: {}, created_at: "2026-10-04T10:00:00Z",
    })), next_cursor: null });
    component = mount(OperatorHistoryPane, { target: document.body });
    await vi.waitFor(() => expect(document.querySelectorAll(".audit-entry")).toHaveLength(4));
    for (const kind of kinds) expect(document.querySelector(".audit-record")?.textContent).toContain(kind);
    expect(document.querySelector(".history-pane h2")?.textContent).toBe("Audit events and saved turn context");
  });

  it("shows what a tool call and a completion returned as text", async () => {
    vi.mocked(fetchOperatorHistory).mockResolvedValue({ configuration_changes: [], variant_selections: [], assembly_reports: [] });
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
    component = mount(OperatorHistoryPane, { target: document.body });
    await vi.waitFor(() => expect(document.querySelectorAll(".audit-entry")).toHaveLength(4));
    const entries = [...document.querySelectorAll(".audit-entry")];
    const returned = entries.map((entry) => entry.querySelector(".returned pre")?.textContent ?? null);
    expect(returned).toEqual(['line one\nline "two"', "a summary that stops mid-", "the partial answer", null]);
    expect(entries[2].querySelector("p:has(strong)")?.textContent).toContain("upstream stream failure");
  });

  it("reads the audit record by the filters the operator sets and pages older events", async () => {
    vi.mocked(fetchOperatorHistory).mockResolvedValue({
      configuration_changes: [],
      variant_selections: [],
      assembly_reports: [],
    });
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

    component = mount(OperatorHistoryPane, { target: document.body });

    await vi.waitFor(() => expect(document.querySelector(".audit-entry")).not.toBeNull());
    expect(fetchAuditEvents).toHaveBeenLastCalledWith({
      sessionId: undefined,
      entityKind: undefined,
      entityId: undefined,
      eventKind: undefined,
      before: undefined,
      limit: 50,
    });
    expect(document.body.textContent).toContain("surface_module_written · surface · s-1");
    expect(document.body.textContent).toContain('"module_id": "m-1"');

    const older = Array.from(document.querySelectorAll("button")).find((button) =>
      button.textContent?.includes("Load older events"),
    );
    expect(older).toBeDefined();
    older?.click();
    await vi.waitFor(() => expect(document.querySelectorAll(".audit-entry")).toHaveLength(2));
    expect(fetchAuditEvents).toHaveBeenLastCalledWith(
      expect.objectContaining({ before: { created_at: "2026-10-04T10:02:00Z", id: "e2" }, limit: 50 }),
    );
    expect(
      Array.from(document.querySelectorAll("button")).some((button) =>
        button.textContent?.includes("Load older events"),
      ),
    ).toBe(false);

    const form = document.querySelector('form[aria-label="Audit record filters"]') as HTMLFormElement;
    const kindInput = form.querySelector('input[placeholder="configuration_change…"]') as HTMLInputElement;
    kindInput.value = "surface_annotation_created";
    kindInput.dispatchEvent(new Event("input", { bubbles: true }));
    const sessionInput = form.querySelector('input[placeholder="session id"]') as HTMLInputElement;
    sessionInput.value = " session-1 ";
    sessionInput.dispatchEvent(new Event("input", { bubbles: true }));
    form.requestSubmit();
    await vi.waitFor(() =>
      expect(fetchAuditEvents).toHaveBeenLastCalledWith(
        expect.objectContaining({ eventKind: "surface_annotation_created", sessionId: "session-1" }),
      ),
    );
    await vi.waitFor(() => expect(document.body.textContent).toContain("surface_annotation_created · surface"));
    expect(document.querySelectorAll(".audit-entry")).toHaveLength(1);
  });

  it("names each changed setting with its prior and new value and keeps the whole objects collapsed", async () => {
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
        new_state: { ...base, default_model: "sol", context: { assembly: "compact", timeout: 5 } },
        recorded_at: "2026-10-04T10:00:00Z",
      }],
      variant_selections: [],
      assembly_reports: [],
    });

    component = mount(OperatorHistoryPane, { target: document.body });

    await vi.waitFor(() => expect(document.querySelector(".configuration-entry")).not.toBeNull());
    const rows = Array.from(document.querySelectorAll(".changed-fields tbody tr")).map((row) =>
      Array.from(row.querySelectorAll("th, td")).map((cell) => cell.textContent?.trim()),
    );
    expect(rows).toEqual([
      ["Context assembly", '"default"', '"compact"'],
      ["Default model", '"sonnet"', '"sol"'],
    ]);
    const whole = document.querySelector(".configuration-entry details") as HTMLDetailsElement;
    expect(whole).not.toBeNull();
    expect(whole.open).toBe(false);
    expect(whole.querySelector("pre")?.textContent).toContain('"default_model": "sonnet"');
    expect(document.querySelector(".configuration-entry > .state-grid")).toBeNull();
    expect(document.body.textContent).toContain("[REDACTED]");
  });

  it.each([
    {
      name: "creation",
      prior: null,
      next: { memory: { curator_idle_minutes: 10 }, sessions: { archive_after_days: 7 } },
      rows: [["Memory curation", "unset", "10"], ["Session archiving", "unset", "7"]],
    },
    {
      name: "deletion",
      prior: { memory: { curator_idle_minutes: 10 }, sessions: { archive_after_days: 7 } },
      next: null,
      rows: [["Memory curation", "10", "unset"], ["Session archiving", "7", "unset"]],
    },
    {
      name: "judge model",
      prior: { judge: { model: "" } },
      next: { judge: { model: "haiku" } },
      rows: [["Judge model", '""', '"haiku"']],
    },
    {
      name: "image reference schemes",
      prior: { attachments: { accepted_schemes: ["https", "data"] } },
      next: { attachments: { accepted_schemes: ["https"] } },
      rows: [["Image reference schemes", '["https","data"]', '["https"]']],
    },
    {
      name: "array change",
      prior: { tool_permissions: { allow: ["file_read"], deny: ["shell"] } },
      next: { tool_permissions: { allow: ["file_read", "file_write"], deny: ["shell"] } },
      rows: [["Tool allow rules", '["file_read"]', '["file_read","file_write"]']],
    },
    {
      name: "single-field change",
      prior: { voice: { transcription_model: "whisper-1", speech_model: "tts-1" } },
      next: { voice: { transcription_model: "whisper-2", speech_model: "tts-1" } },
      rows: [["Transcription model", '"whisper-1"', '"whisper-2"']],
    },
    {
      name: "named provider change",
      prior: { providers: { "my.proxy": { base_url: "http://a", has_credential: true } } },
      next: { providers: { "my.proxy": { base_url: "http://b", has_credential: true } } },
      rows: [["Providers › my.proxy › Base URL", '"http://a"', '"http://b"']],
    },
    {
      name: "explicit null value",
      prior: { voice: { speech_model: null } },
      next: { voice: { speech_model: "tts-1" } },
      rows: [["Speech model", "unset", '"tts-1"']],
    },
    {
      name: "new null value",
      prior: { voice: { speech_model: "tts-1" } },
      next: { voice: { speech_model: null } },
      rows: [["Speech model", '"tts-1"', "unset"]],
    },
    {
      name: "provider credential labels",
      prior: { providers: { google: { api_key: "[REDACTED]", api_key_env: "OLD_KEY", api_key_secret_ref: "secret-old", has_credential: false, base_url: "http://a" } } },
      next: { providers: { google: { api_key: "", api_key_env: "NEW_KEY", api_key_secret_ref: "secret-new", has_credential: true, base_url: "http://b" } } },
      rows: [
        ["Providers › google › API key", '"[REDACTED]"', '""'],
        ["Providers › google › API key environment variable", '"OLD_KEY"', '"NEW_KEY"'],
        ["Providers › google › Stored credential", '"secret-old"', '"secret-new"'],
        ["Providers › google › Base URL", '"http://a"', '"http://b"'],
        ["Providers › google › Credential", "false", "true"],
      ],
    },
    ...(["set", "clear"] as const).map((action) => ({
      name: `literal unset environment variable ${action}`,
      prior: { providers: { google: { api_key_env: action === "set" ? null : "unset" } } },
      next: { providers: { google: { api_key_env: action === "set" ? "unset" : null } } },
      rows: [["Providers › google › API key environment variable", action === "set" ? "unset" : '"unset"', action === "set" ? '"unset"' : "unset"]],
    })),
    ...(["creation", "deletion"] as const).map((action) => {
      const snapshot = { providers: { google: {
        api_key: null, api_key_env: null, api_key_secret_ref: null, base_url: null,
        command: null, has_credential: false, protocol: "google",
        state_dir: null, worker_staleness_threshold_ms: null,
      } } };
      return {
        name: `null-valued provider ${action}`,
        prior: action === "creation" ? null : snapshot,
        next: action === "creation" ? snapshot : null,
        rows: [
          ["Credential", "false"], ["Protocol", '"google"'],
        ].map(([label, value]) => [
          `Providers › google › ${label}`,
          action === "creation" ? "unset" : value,
          action === "creation" ? value : "unset",
        ]),
      };
    }),
  ])("renders $name as Settings-labelled field rows", async ({ prior, next, rows }) => {
    vi.mocked(fetchOperatorHistory).mockResolvedValue({
      configuration_changes: [{
        id: "field-change", resource_kind: "settings", resource_id: "global",
        action: "save_settings", source: "operator_http", session_id: null,
        prior_state: prior, new_state: next, recorded_at: "2026-10-04T10:00:00Z",
      }],
      variant_selections: [], assembly_reports: [],
    });
    component = mount(OperatorHistoryPane, { target: document.body });
    await vi.waitFor(() => expect(document.querySelector(".configuration-entry")).not.toBeNull());
    expect(Array.from(document.querySelectorAll(".changed-fields tbody tr"), (row) =>
      Array.from(row.querySelectorAll("th, td"), (cell) => cell.textContent?.trim()),
    )).toEqual(rows);
  });

  it("shows unchanged saves without field rows even with reordered object keys", async () => {
    vi.mocked(fetchOperatorHistory).mockResolvedValue({
      configuration_changes: [{
        id: "unchanged", resource_kind: "settings", resource_id: "global",
        action: "save_settings", source: "operator_http", session_id: null,
        prior_state: { voice: { speech_model: null, transcription_model: "whisper-1" }, tool_permissions: { allow: ["file_read"] } },
        new_state: { tool_permissions: { allow: ["file_read"] }, voice: { transcription_model: "whisper-1", speech_model: null } },
        recorded_at: "2026-10-04T10:00:00Z",
      }],
      variant_selections: [], assembly_reports: [],
    });
    component = mount(OperatorHistoryPane, { target: document.body });
    await vi.waitFor(() => expect(document.querySelector(".configuration-entry")).not.toBeNull());
    expect(document.querySelectorAll(".changed-fields tbody tr")).toHaveLength(0);
    expect(document.querySelector(".configuration-entry .empty-copy")?.textContent)
      .toBe("No field differs between the recorded states.");
  });

  it("shows a loading state while the history request is pending", () => {
    vi.mocked(fetchOperatorHistory).mockReturnValue(new Promise(() => {}));

    component = mount(OperatorHistoryPane, { target: document.body });

    expect(document.body.textContent).toContain("Loading recorded history");
  });

  it("shows request failures without inventing history", async () => {
    vi.mocked(fetchOperatorHistory).mockRejectedValue(new Error("history unavailable"));

    component = mount(OperatorHistoryPane, { target: document.body });

    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')?.textContent).toContain("history unavailable"));
    expect(document.querySelector(".configuration-entry")).toBeNull();
  });

  it("renders recorded state and attribution, then opens assembly detail in the turn inspector", async () => {
    const secretValue = "actual-secret";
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
    }, running: false });

    component = mount(OperatorHistoryPane, { target: document.body });

    await vi.waitFor(() => expect(document.querySelector(".configuration-entry")).not.toBeNull());
    const text = document.body.textContent ?? "";
    expect(text).toContain("provider · openai");
    expect(text).toContain("settings_ui");
    expect(text).toContain("session-1");
    expect(text).toContain('"model": "old"');
    expect(text).toContain('"model": "new"');
    expect(text).toContain("[REDACTED]");
    expect(text).not.toContain(secretValue);
    expect(text).toContain("context_assembly · compact");
    expect(text).toContain("balanced");
    expect(text).not.toContain("request total:");

    const inspectButton = Array.from(document.querySelectorAll("button")).find(
      (button) => button.textContent?.includes("Inspect turn context"),
    );
    expect(inspectButton).toBeDefined();
    inspectButton?.click();

    await vi.waitFor(() => expect(fetchTurnContext).toHaveBeenCalledWith("turn-1"));
    expect(document.querySelector(".summary")?.textContent?.replace(/\s+/g, " ")).toContain(
      "request total: 321 tokens",
    );
    expect(document.querySelector(".summary")?.closest(".history-entry")).toBeNull();
    expect(document.body.textContent).toContain("[REDACTED]");
    expect(document.body.textContent).not.toContain(secretValue);
    (document.querySelector('button[aria-label="Close"]') as HTMLButtonElement).click();
    await vi.waitFor(() => expect(document.querySelector(".context-inspector")).toBeNull());
  });
});
