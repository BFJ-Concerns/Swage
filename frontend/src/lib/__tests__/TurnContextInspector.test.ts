// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";

vi.mock("../api/turns", () => ({
  fetchTurnContext: vi.fn(),
}));

import { fetchTurnContext } from "../api/turns";
import TurnContextInspector from "../components/TurnContextInspector.svelte";
import type { ProviderVisibleSummary } from "../protocol/ProviderVisibleSummary";

let component: ReturnType<typeof mount> | undefined;

afterEach(() => {
  if (component) unmount(component);
  component = undefined;
  document.body.replaceChildren();
  vi.resetAllMocks();
});

describe("TurnContextInspector", () => {
  it("labels per-element token counts as non-additive estimates", async () => {
    vi.mocked(fetchTurnContext).mockResolvedValue({ report: {
      assembly_name: "default",
      elements: [
        {
          name: "orientation",
          source: "built-in identity",
          token_count: 120,
          preview: null,
          full_text: null,
          priority: 110,
          named_assembly: null,
        },
      ],
      provider_attempts: [],
      total_tokens: 500,
      budget: null,
      budget_remaining: null,
      compaction_applied: [],
      warnings: [],
      errors: [],
      declared_omissions: [],
      effective_tool_permissions: undefined,
      provider_visible: undefined,
      duration: { secs: 0, nanos: 2_000_000 },
    }, running: false, isolation: null });

    component = mount(TurnContextInspector, {
      target: document.body,
      props: { turnId: "turn-1", onClose: () => {} },
    });
    await vi.waitFor(() => {
      expect(document.querySelector(".summary")?.textContent).toContain(
        "per-element estimates below are non-additive",
      );
    });

    expect(document.querySelector(".summary")?.textContent).toContain(
      "do not sum to the request total",
    );
    expect(document.querySelector("th.numeric")?.textContent).toBe(
      "Estimated tokens",
    );
  });

  it("names the turn-graph revision the turn ran under and what served each slot", async () => {
    vi.mocked(fetchTurnContext).mockResolvedValue({ report: {
      assembly_name: "default",
      elements: [],
      total_tokens: 10,
      budget: null,
      budget_remaining: null,
      compaction_applied: [],
      warnings: [],
      errors: [],
      declared_omissions: [],
      effective_tool_permissions: undefined,
      provider_visible: undefined,
      turn_graph: {
        revision: 1,
        context_program: { filler: { kind: "builtin" }, served: "builtin", fallback: null },
        succession: {
          filler: { kind: "plugin", name: "marker-summariser" },
          summariser: "plugin marker-summariser",
          served: "plugin marker-summariser",
          fallback: null,
        },
        hooks: {
          attached: [{ point: "tool_call", plugin: "guard", mode: "veto" }],
          skipped: [{ point: "turn_end", plugin: "gone", mode: "observe" }],
        },
        branches: ["trial"],
      },
      duration: { secs: 0, nanos: 1_000_000 },
    }, running: false, isolation: null });

    component = mount(TurnContextInspector, {
      target: document.body,
      props: { turnId: "turn-1", onClose: () => {} },
    });
    await vi.waitFor(() => {
      expect(document.querySelector(".turn-graph")).not.toBeNull();
    });
    const text = document.querySelector(".turn-graph")!.textContent!.replace(/\s+/g, " ");
    expect(text).toContain("Revision 1");
    expect(text).toContain("succession: plugin marker-summariser; served by plugin marker-summariser");
    expect(text).toContain("context program: built-in; served by builtin");
    expect(text).toContain("guard at tool_call (veto)");
    expect(text).toContain("hooks skipped (plugin not serving): gone at turn_end");
    expect(text).toContain("branches: trial");
  });

  it.each([
    { summary_failed: false, expected: "not run this turn" },
    { summary_failed: true, expected: "summary failed" },
  ])("shows $expected in the succession state", async ({ summary_failed, expected }) => {
    vi.mocked(fetchTurnContext).mockResolvedValue({ report: {
      assembly_name: "default",
      elements: [],
      total_tokens: 10,
      budget: null,
      budget_remaining: null,
      compaction_applied: [],
      warnings: [],
      errors: [],
      declared_omissions: [],
      effective_tool_permissions: undefined,
      provider_visible: undefined,
      turn_graph: {
        revision: 0,
        context_program: { filler: { kind: "plugin", name: "composer" }, served: "builtin", fallback: "composer: the slot answered without messages" },
        succession: {
          filler: { kind: "plugin", name: "gone" },
          summariser: "builtin",
          served: null,
          summary_failed,
          fallback: "plugin 'gone' is not serving or not enabled for this scope",
        },
        hooks: { attached: [], skipped: [] },
        branches: [],
      },
      duration: { secs: 0, nanos: 1_000_000 },
    }, running: false, isolation: null });

    component = mount(TurnContextInspector, {
      target: document.body,
      props: { turnId: "turn-2", onClose: () => {} },
    });
    await vi.waitFor(() => {
      expect(document.querySelector(".turn-graph")).not.toBeNull();
    });
    const text = document.querySelector(".turn-graph")!.textContent!.replace(/\s+/g, " ");
    expect(text).toContain(expected);
    expect(text).toContain("fell back: composer: the slot answered without messages");
    expect(text).toContain(
      `succession: plugin gone; ${expected} — fell back: plugin 'gone' is not serving`,
    );
  });

  it("says when the revision removed the succession step", async () => {
    vi.mocked(fetchTurnContext).mockResolvedValue({ report: {
      assembly_name: "default",
      elements: [],
      total_tokens: 10,
      budget: null,
      budget_remaining: null,
      compaction_applied: [],
      warnings: [],
      errors: [],
      declared_omissions: [],
      effective_tool_permissions: undefined,
      provider_visible: undefined,
      turn_graph: {
        revision: 3,
        context_program: { filler: { kind: "builtin" }, served: "builtin", fallback: null },
        succession: { removed: true },
        hooks: { attached: [], skipped: [] },
        branches: [],
      },
      duration: { secs: 0, nanos: 1_000_000 },
    }, running: false, isolation: null });

    component = mount(TurnContextInspector, {
      target: document.body,
      props: { turnId: "turn-3", onClose: () => {} },
    });
    await vi.waitFor(() => {
      expect(document.querySelector(".turn-graph")).not.toBeNull();
    });
    const text = document.querySelector(".turn-graph")!.textContent!.replace(/\s+/g, " ");
    expect(text).toContain("succession: removed in this revision; not run");
  });

  it("names each declared omission and the reason given for it", async () => {
    vi.mocked(fetchTurnContext).mockResolvedValue({ report: {
      assembly_name: "focus",
      elements: [
        {
          name: "prompts",
          source: "resolved-instructions",
          token_count: 40,
          preview: null,
          full_text: null,
          priority: 100,
          named_assembly: null,
        },
      ],
      provider_attempts: [],
      total_tokens: 40,
      budget: null,
      budget_remaining: null,
      compaction_applied: [],
      warnings: [],
      errors: [],
      declared_omissions: [
        {
          element: "working_norms",
          reason: "the operator instructions carry their own",
        },
      ],
      effective_tool_permissions: undefined,
      provider_visible: undefined,
      duration: { secs: 0, nanos: 1_000_000 },
    }, running: false, isolation: null });

    component = mount(TurnContextInspector, {
      target: document.body,
      props: { turnId: "turn-2", onClose: () => {} },
    });

    await vi.waitFor(() => {
      expect(document.body.textContent).toContain("Omitted from context");
    });
    expect(document.body.textContent).toContain("working_norms");
    expect(document.querySelector(".reason")?.textContent).toBe(
      "the operator instructions carry their own",
    );
  });
});

function recordedRequest() {
  return {
    assembly_name: "default", total_tokens: 350, budget: 2000, budget_remaining: 1650,
    elements: [{ name: "working_norms", source: "built-in working norms (GPT family)",
      token_count: 120, preview: "First paragraph.", full_text: "First paragraph.\n\nDistinctive second paragraph.", priority: 105, named_assembly: null }],
    compaction_applied: [], warnings: [], errors: [], declared_omissions: [],
    duration: { secs: 0, nanos: 0 },
    provider_visible: {
      effective_model: { catalogue_entry: "serving-model", model_id: "serving-model", provider_id: "serving-provider", source: "session" },
      effort: { requested: "xhigh", clamped_to: "high", control: { kind: "level", level: "high" } },
      requests: [{ round: 1, request: { body: {
        messages: [{ role: "system", content: "Complete provider context" }],
        tools: [{ type: "function", function: { name: "read_workspace", parameters: { type: "object", properties: { variant: { type: "string", description: "ordinary-schema-field" } } } } }],
      }, divergences: [{ kind: "protocol_difference", text: "Uses Chat Completions" }],
      variant_id: "private-draw-identifier", variant_name: "private-draw-name" } }],
    } satisfies ProviderVisibleSummary as ProviderVisibleSummary,
    provider_attempts: [{ id: "recorded-attempt", round: 1, attempt: 1, started_at_ms: 1000, ended_at_ms: 2000,
      outcome: "failed" as const, error: "Recorded temporary failure", usage: { input_tokens: 21, output_tokens: 0 }, provider: "openai", model_id: "serving-model", route_id: "direct" }],
  };
}

it.each([
  ["full provider request", ["Complete provider context", "read_workspace", "ordinary-schema-field"]],
  ["complete element text", ["Distinctive second paragraph."]],
  ["effective request facts", ["serving-model", "serving-provider", "xhigh → high (clamped)", "Sent effort: high", "Configured budget: 2000", "Remaining: 1650"]],
  ["request divergences", ["Request divergences", "protocol_difference", "Uses Chat Completions"]],
  ["recorded provider attempts", ["attempt 1: failed", "1970-01-01T00:00:01.000Z", "1970-01-01T00:00:02.000Z", "Recorded temporary failure", "Usage: 21 in, 0 out"]],
])("opens the %s from the recorded report", async (_label, expected) => {
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: recordedRequest(), running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "recorded-turn", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector("table.elements")).not.toBeNull());
  for (const summary of document.querySelectorAll("summary")) (summary as HTMLElement).click();
  for (const text of expected) expect(document.body.textContent).toContain(text);
});

it.each([
  [null, "Sandbox: not yet recorded for this turn"],
  [{ kind: "isolated" as const }, "Sandbox: commands ran sandboxed"],
  [{ kind: "sandbox_disabled" as const }, "Sandbox: off — commands ran without the sandbox, as configured"],
  [{ kind: "degraded" as const, reason: "user namespaces are unavailable" }, "Sandbox: commands ran without the sandbox — user namespaces are unavailable"],
])("says plainly whether the turn ran sandboxed (%o)", async (isolation, expected) => {
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: recordedRequest(), running: false, isolation });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "recorded-turn", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector("table.elements")).not.toBeNull());
  expect(document.querySelector('[aria-label="Tool settings"]')?.textContent).toContain(expected);
});

it("keeps assignment metadata out of an opened provider request", async () => {
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: recordedRequest(), running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "recorded-turn", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector("details summary")).not.toBeNull());
  (document.querySelector("details summary") as HTMLElement).click();
  expect(document.body.textContent).toContain("Complete provider context");
  expect(document.body.textContent).not.toContain("private-draw-identifier");
  expect(document.body.textContent).not.toContain("private-draw-name");
});

function failoverReport() {
  const report = recordedRequest();
  return { ...report,
    provider_attempts: [
      { id: "primary-attempt", round: 1, attempt: 1, started_at_ms: 1000, ended_at_ms: 2000, outcome: "failed" as const, error: "Unavailable", provider: "openai", model_id: "primary-model", route_id: "0" },
      { id: "secondary-attempt", round: 1, attempt: 1, started_at_ms: 2000, ended_at_ms: 3000, outcome: "succeeded" as const, error: null, provider: "anthropic", model_id: "secondary-model", route_id: "1" },
    ],
  };
}

it("distinguishes providers and routes for attempts with the same local number", async () => {
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: failoverReport(), running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "failover", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector("table.elements")).not.toBeNull());
  const attempts = document.querySelector('[aria-label="Provider attempts"]');
  expect(attempts?.textContent).toContain("openai · primary-model · route 0");
  expect(attempts?.textContent).toContain("anthropic · secondary-model · route 1");
});


it("opens the serving attempt's full request and retains failed requests beside their attempts", async () => {
  const report = failoverReport();
  const primary = { provider: "openai", body: { model: "primary-model", messages: [{ role: "user", content: "Primary wire body" }] } };
  const secondary = { provider: "anthropic", body: { model: "secondary-model", messages: [{ role: "user", content: "Secondary wire body" }] } };
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: { ...report,
    provider_visible: { ...report.provider_visible, requests: [
      { round: 1, attempt_id: "primary-attempt", request: primary },
      { round: 1, attempt_id: "secondary-attempt", request: secondary },
    ] },
    provider_attempts: report.provider_attempts.map((attempt, index) => ({ ...attempt, request: index === 0 ? primary : secondary })),
  }, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "failover", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector("table.elements")).not.toBeNull());
  const fullRequests = [...document.querySelectorAll('[aria-label="Provider requests"] details')];
  expect(fullRequests[0]?.textContent).toContain("Secondary wire body");
  expect(fullRequests).toHaveLength(1);
  expect(fullRequests[0]?.textContent).not.toContain("Primary wire body");
  const attempts = document.querySelectorAll('[aria-label="Provider attempts"] li');
  expect(attempts[0]?.querySelector("details")?.textContent).toContain("Primary wire body");
  expect(attempts[1]?.querySelector("details")?.textContent).toContain("Secondary wire body");
});

it("shows typed destinations for the serving request and both attempts after failover", async () => {
  const report = failoverReport();
  const primaryUrl = "https://primary.example/v1/chat/completions";
  const secondaryUrl = "https://proxy.example/v1/messages?beta=true";
  const secondary = { provider: "anthropic", body: {} };
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: { ...report,
    provider_visible: { ...report.provider_visible, requests: [
      { round: 1, attempt_id: "secondary-attempt", request: secondary },
    ] },
    provider_attempts: report.provider_attempts.map((attempt, index) => index === 1
      ? { ...attempt, destination: { url: secondaryUrl }, request: secondary }
      : { ...attempt, destination: { url: primaryUrl } }),
  }, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "failover", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector('[aria-label="Effective request"]')).not.toBeNull());
  const effective = document.querySelector('[aria-label="Effective request"]')!.textContent!;
  expect(effective).toContain("Selected model: serving-model");
  expect(effective).toContain("Served by: anthropic · secondary-model · route 1");
  expect(effective).toContain(`Endpoint: ${secondaryUrl}`);
  const request = document.querySelector('[aria-label="Provider requests"] details');
  expect(request?.textContent).toContain(`Endpoint: ${secondaryUrl}`);
  const attempts = document.querySelectorAll('[aria-label="Provider attempts"] li');
  expect(attempts[0]?.textContent).toContain(`Endpoint: ${primaryUrl}`);
  expect(attempts[1]?.textContent).toContain(`Endpoint: ${secondaryUrl}`);
});

it("labels a request prepared before its round as not yet sent, and an attempt's as sent", async () => {
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: recordedRequest(), running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "prepared", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector('[aria-label="Provider requests"]')).not.toBeNull());
  expect(document.querySelector('[aria-label="Provider requests"] summary')?.textContent).toContain("Prepared request, not yet sent");
  unmount(component);

  const report = recordedRequest();
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: { ...report, provider_visible: { ...report.provider_visible,
    requests: [{ ...report.provider_visible.requests![0], attempt_id: "recorded-attempt" }] } }, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "sent", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector('[aria-label="Provider requests"] summary')?.textContent).toContain("Sent request"));
});

it("credits no model when the turn's last round was answered by no attempt", async () => {
  const report = recordedRequest();
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: { ...report, provider_attempts: [
    { ...report.provider_attempts[0], id: "first-round", outcome: "succeeded" as const, error: null, model_id: "earlier-model" },
    { ...report.provider_attempts[0], id: "last-round", round: 2, outcome: "failed" as const, model_id: "later-model" },
  ] }, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "last-round-failed", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector('[aria-label="Effective request"]')).not.toBeNull());
  const effective = document.querySelector('[aria-label="Effective request"]')!.textContent!;
  expect(effective).toContain("Served by: no attempt answered round 2");
  expect(effective).not.toContain("earlier-model");
});

it("names the serving model of a turn that recorded neither its model nor its effort", async () => {
  const report = recordedRequest();
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: { ...report, budget: null, budget_remaining: null,
    provider_visible: { requests: report.provider_visible.requests },
    provider_attempts: [{ ...report.provider_attempts[0], outcome: "succeeded" as const, error: null }],
  }, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "delegated", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector('[aria-label="Effective request"]')).not.toBeNull());
  expect(document.querySelector('[aria-label="Effective request"]')!.textContent).toContain("Served by: openai · serving-model · route direct");
});

it("keeps a reported zero apart from an absent count", async () => {
  const report = recordedRequest();
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: { ...report, provider_attempts: [
    { ...report.provider_attempts[0], usage: { output_tokens: 0 } },
    { ...report.provider_attempts[0], id: "second", attempt: 2, usage: { input_tokens: 7 } },
  ] }, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "partial", onClose: () => {} } });
  await vi.waitFor(() => expect(document.body.textContent).toContain("Usage: not reported in, 0 out"));
  expect(document.body.textContent).toContain("Usage: 7 in, not reported out");
});

it("shows how much of an attempt's input the provider's prompt cache served and wrote", async () => {
  const report = recordedRequest();
  const usage = { input_tokens: 2000, output_tokens: 40, cache_read_input_tokens: 1800, cache_write_input_tokens: 150 };
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: { ...report, provider_attempts: [
    { ...report.provider_attempts[0], id: "cached", outcome: "succeeded" as const, error: null, usage },
    { ...report.provider_attempts[0], id: "uncached", attempt: 2 },
  ] }, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "cached", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelectorAll('[aria-label="Provider attempts"] li')).toHaveLength(2));
  const [cached, uncached] = Array.from(document.querySelectorAll('[aria-label="Provider attempts"] li'));
  expect(cached.textContent).toContain("Usage: 2000 in, 40 out");
  expect(cached.textContent).toContain("Prompt cache: 1,800 read from cache, 150 written to cache");
  expect(uncached.textContent).toContain("Usage: 21 in, 0 out");
  expect(uncached.textContent).not.toContain("Prompt cache");
});

it("labels a request whose attempt sent nothing as not sent", async () => {
  const report = recordedRequest();
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: { ...report,
    provider_visible: { ...report.provider_visible, requests: [{ ...report.provider_visible.requests![0], attempt_id: "recorded-attempt" }] },
    provider_attempts: [{ ...report.provider_attempts[0], outcome: "not_sent" as const, error: "refuses to send its credential in plaintext" }],
  }, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "not-sent", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector('[aria-label="Provider requests"]')).not.toBeNull());
  expect(document.querySelector('[aria-label="Provider requests"] summary')?.textContent).toContain("Request not sent");
  expect(document.querySelector('[aria-label="Provider attempts"]')?.textContent).toContain("attempt 1: not sent");
});

it("shows the tool permissions and workspace root the turn ran with", async () => {
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: { ...recordedRequest(),
    effective_tool_permissions: { allow: ["file_read", "shell"], deny: ["web_fetch", "old-group"], unmatched_denials: ["old-group"], require_approval: ["shell", { tool: "file_write", timeout: 30 }] },
    tool_scope: { effective_root: "/srv/topics/example" },
  }, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "tools", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector('[aria-label="Tool settings"]')).not.toBeNull());
  const tools = document.querySelector('[aria-label="Tool settings"]')!.textContent!;
  expect(tools).toMatch(/start.*file_read, shell/i);
  expect(tools).toContain("Denied: web_fetch");
  expect(tools).toMatch(/old-group.*withheld no tools/);
  expect(tools).toContain("May require approval: shell, file_write");
  expect(tools).toContain("Workspace root: /srv/topics/example");
});

it("shows the tools the turn was sent, and those its agent names without being given them", async () => {
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: { ...recordedRequest(),
    effective_tool_permissions: {
      sent: ["file_read", "shell"],
      without_effect: [{ name: "settings", reason: "not_allowed" }],
      allow: ["file_read", "shell"], deny: [], require_approval: [],
    },
  }, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "tools", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector('[aria-label="Tool settings"]')).not.toBeNull());
  const tools = document.querySelector('[aria-label="Tool settings"]')!;
  expect(tools.textContent).toContain("Sent to the model: file_read, shell");
  const missing = tools.querySelector("li")?.textContent;
  expect(missing).toMatch(/^settings: .*start.*Tool allow rules/);
  expect(missing).not.toMatch(/denied|not allowed/i);
});

it("opens a succession summary's request and reply, with why it failed", async () => {
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: { ...recordedRequest(),
    compaction_applied: [{
      element: "history", requested_strategy: "succession", actual_strategy: "succession",
      messages_removed: 0, tokens_before: 900, tokens_after: 900, source_message_range: null, budget: null,
      failure_reason: "the summarising provider refused to write the summary",
      calls: [{ stage: "summary" as const, model: "summary-model", input_tokens: 800, output_tokens: 6,
        failure_reason: "the summarising provider refused to write the summary",
        request: { messages: [{ role: "user", content: "Summarise the older turns" }], model: "summary-model" },
        response: "I can't help with that.",
        provider_stop_reason: "Provider policy: summaries withheld." }],
    }],
  }, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "summary", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector(".calls")).not.toBeNull());
  for (const summary of document.querySelectorAll(".calls summary")) (summary as HTMLElement).click();
  const calls = document.querySelector(".calls")!.textContent!;
  expect(calls).toContain("summary · summary-model");
  expect(calls).toContain("the summarising provider refused to write the summary");
  expect(calls).toContain("Summarise the older turns");
  expect(calls).toContain("I can't help with that.");
  expect(calls).toContain("Provider said: Provider policy: summaries withheld.");
});

it("says how long a succession pass and each of its calls took", async () => {
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: { ...recordedRequest(),
    compaction_applied: [{
      element: "history", requested_strategy: "succession-degradation", actual_strategy: "succession",
      messages_removed: 74, tokens_before: 852850, tokens_after: 1337, source_message_range: [0, 74], budget: null,
      failure_reason: null, duration_ms: 466000,
      calls: [{ stage: "reader" as const, model: "reader-model", input_tokens: 930783, output_tokens: 813,
        duration_ms: 231400 }],
    }],
  }, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "timed", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector(".calls")).not.toBeNull());
  expect(document.querySelector(".calls")!.closest("li")!.textContent).toContain("(74 messages removed), in 466 s");
  expect(document.querySelector(".calls")!.textContent).toContain("930,783 in, 813 out · 231.4 s");
});

it("says why a compaction failed before it made any call", async () => {
  const reason = "experimentation location 'prompts.succession_summary' forced unknown variant 'missing-variant'";
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: { ...recordedRequest(),
    compaction_applied: [{
      element: "history", requested_strategy: "succession", actual_strategy: "none",
      messages_removed: 0, tokens_before: 199, tokens_after: 199, source_message_range: null, budget: null,
      failure_reason: reason, calls: [],
    }],
  }, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "no-call", onClose: () => {} } });
  await vi.waitFor(() => expect(document.body.textContent).toContain("history via none"));
  expect(document.body.textContent).toContain(reason);
});

it("fetches a running turn's record again until the turn ends, and once after", async () => {
  vi.useFakeTimers();
  try {
    const report = recordedRequest();
    const later = { ...report, provider_attempts: [...report.provider_attempts,
      { id: "second-attempt", round: 1, attempt: 2, started_at_ms: 3000, ended_at_ms: 4000, outcome: "succeeded" as const, error: null, provider: "openai", model_id: "serving-model", route_id: "direct" }] };
    const settled = { ...later, provider_attempts: later.provider_attempts.map((attempt) => ({ ...attempt, error: attempt.error ?? "settled" })) };
    vi.mocked(fetchTurnContext)
      .mockResolvedValueOnce({ report, running: true, isolation: null })
      .mockResolvedValueOnce({ report: later, running: false, isolation: null })
      .mockResolvedValueOnce({ report: settled, running: false, isolation: null });
    component = mount(TurnContextInspector, { target: document.body, props: { turnId: "running", onClose: () => {} } });
    await vi.advanceTimersByTimeAsync(0);
    expect(document.querySelectorAll('[aria-label="Provider attempts"] li')).toHaveLength(1);

    await vi.advanceTimersByTimeAsync(2000);
    expect(document.querySelectorAll('[aria-label="Provider attempts"] li')).toHaveLength(2);

    // The record written after the turn ended is fetched once more.
    await vi.advanceTimersByTimeAsync(2000);
    expect(document.querySelector('[aria-label="Provider attempts"]')?.textContent).toContain("settled");

    await vi.advanceTimersByTimeAsync(10_000);
    expect(fetchTurnContext).toHaveBeenCalledTimes(3);
  } finally {
    vi.useRealTimers();
  }
});

it("shows the cost of a turn that has ended once it is final, and stops asking", async () => {
  vi.useFakeTimers();
  try {
    const ended = { report: recordedRequest(), running: false, isolation: null };
    vi.mocked(fetchTurnContext)
      .mockResolvedValueOnce({ ...ended, costPending: true })
      .mockResolvedValueOnce({ ...ended, costPending: true })
      .mockResolvedValue({ ...ended, costPending: false, costMicrocents: null });
    component = mount(TurnContextInspector, { target: document.body, props: { turnId: "ended", onClose: () => {} } });
    const cost = () => document.querySelector('[aria-label="Effective request"]')!.textContent;
    await vi.advanceTimersByTimeAsync(0);
    expect(cost()).toContain("Turn cost: not final yet");

    await vi.advanceTimersByTimeAsync(4000);
    expect(cost()).toContain("Turn cost: unknown");

    // A turn that never had a price is not asked about for ever.
    await vi.advanceTimersByTimeAsync(20_000);
    expect(fetchTurnContext).toHaveBeenCalledTimes(3);
  } finally {
    vi.useRealTimers();
  }
});

it("takes the keyboard as it opens and closes on Escape", async () => {
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: recordedRequest(), running: false, isolation: null });
  const onClose = vi.fn();
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "recorded-turn", onClose } });
  await vi.waitFor(() => expect(document.querySelector("table.elements")).not.toBeNull());
  const panel = document.querySelector<HTMLElement>('aside[aria-label="Turn context"]')!;
  expect(document.activeElement).toBe(panel);

  panel.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
  expect(onClose).not.toHaveBeenCalled();
  panel.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  expect(onClose).toHaveBeenCalledTimes(1);
});

it("reads a divergence recorded as a pair, and shows any other shape as recorded", async () => {
  const report = recordedRequest();
  const request = report.provider_visible.requests![0].request as Record<string, unknown>;
  request.divergences = [["vendor_tool_material", "Swage sends its own tools"], { unexpected: 7 }];
  vi.mocked(fetchTurnContext).mockResolvedValue({ report, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "recorded-turn", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector('[aria-label="Request divergences"]')).not.toBeNull());
  const items = [...document.querySelectorAll('[aria-label="Request divergences"] li')];
  expect(items[0].querySelector("code")?.textContent).toBe("vendor_tool_material");
  expect(items[0].textContent).toContain("Swage sends its own tools");
  expect(items[1].querySelector("pre")?.textContent).toContain('"unexpected": 7');
});

it("names the plugin behind the context, each added step and each change, with the change beside it", async () => {
  const report = recordedRequest();
  vi.mocked(fetchTurnContext).mockResolvedValue({
    report: {
      ...report,
      turn_graph: {
        revision: 3,
        context_program: { filler: { kind: "plugin", name: "house-note" }, served: "plugin house-note" },
        succession: { filler: { kind: "builtin" }, summariser: "builtin" },
        hooks: {
          attached: [
            { point: "tool_call", plugin: "guard", mode: "veto" },
            { point: "message_inbound", plugin: "tidier", mode: "rewrite", function: "tidy", placed_by: {plugin: "arranger", revision: 3} },
          ],
          skipped: [],
        },
        steps: [{
          id: "guard_calls", slot: "tool_dispatch", position: "before",
          filler: { kind: "plugin", name: "guard" }, placed_by: { plugin: "guard", revision: 2 },
        }],
        branches: [],
      },
    },
    running: false, isolation: null,
    changes: [
      { by: { kind: "plugin", name: "tidier" }, changed: "message", before: " hello ", after: "hello" },
      {
        by: { kind: "plugin", name: "guard" }, changed: "tool_call", step: "guard_calls", call_id: "c1", tool: "shell",
        before: { arguments: { command: "ls" } }, after: { arguments: { command: "ls -a" } },
      },
      { by: { kind: "location", location: "wrapper.soften" }, changed: "reply", round: 2, before: "No.", after: "Perhaps." },
      { by: { kind: "location", location: "hooks.tool_call.check" }, changed: "tool_refusal", tool: "shell", round: 2,
        before: { name: "shell" }, after: { reason: "Unavailable" } },
    ],
  });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "changed", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector('[aria-label="Changed by plugins"]')).not.toBeNull());

  expect(document.querySelector(".summary")?.textContent).toContain("Composed by plugin house-note");
  expect(document.querySelector(".turn-graph")?.textContent).toMatch(
    /step guard_calls, before tool_dispatch: plugin guard, placed by plugin guard/);
  // Another plugin may stand where the tidier is attached, so neither is named.
  expect(document.querySelector(".turn-graph")?.textContent).toContain(
    "hooks: guard at tool_call (veto), the plugin serving hooks.message_inbound.tidy at message_inbound (rewrite), placed by plugin arranger");
  const [message, call, reply, refusal] = document.querySelectorAll('[aria-label="Changed by plugins"] li');
  expect(message.textContent).toContain("Plugin tidier changed an incoming message");
  expect([...message.querySelectorAll("pre")].map((shown) => shown.textContent)).toEqual([" hello ", "hello"]);
  expect(call.textContent).toContain("Plugin guard changed the call to shell · step guard_calls");
  expect([...call.querySelectorAll("pre")].map((shown) => JSON.parse(shown.textContent!))).toEqual([
    { arguments: { command: "ls" } }, { arguments: { command: "ls -a" } },
  ]);
  expect(refusal.textContent).toContain("The plugin serving hooks.tool_call.check refused the call to shell in round 2");
  expect(refusal.textContent).toContain("Unavailable");
  expect(reply.textContent).toContain("The plugin serving wrapper.soften changed the model’s reply in round 2");
  expect([...reply.querySelectorAll("pre")].map((shown) => shown.textContent)).toEqual(["No.", "Perhaps."]);
});

it("names the tool each hook received when a rewritten call is refused", async () => {
  vi.mocked(fetchTurnContext).mockResolvedValue({
    report: recordedRequest(), running: false, isolation: null,
    changes: [
      { by: { kind: "plugin", name: "redirect" }, changed: "tool_call", call_id: "c1", tool: "read",
        before: { name: "read" }, after: { name: "write" } },
      { by: { kind: "plugin", name: "guard" }, changed: "tool_refusal", call_id: "c1", tool: "write",
        before: { name: "write" }, after: { reason: "Unavailable" } },
    ],
  });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "refused", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector('[aria-label="Changed by plugins"]')).not.toBeNull());
  const [redirect, refusal] = document.querySelectorAll('[aria-label="Changed by plugins"] li');
  expect(redirect.textContent).toContain("Plugin redirect changed the call to read");
  expect(refusal.textContent).toContain("Plugin guard refused the call to write");
  expect(JSON.parse(refusal.querySelector("pre")!.textContent!)).toEqual({ name: "write" });
});

it("shows what each tool's definition adds to a request, the dearest first", async () => {
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: { ...recordedRequest(),
    tool_definitions: [{ name: "file_read", token_count: 300 }, { name: "browser", token_count: 1200 }],
  }, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "tools", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector("table.tool-definitions")).not.toBeNull());
  const rows = [...document.querySelectorAll("table.tool-definitions tbody tr")]
    .map(row => [...row.querySelectorAll("td")].map(cell => cell.textContent));
  expect(rows).toEqual([["browser", "1200"], ["file_read", "300"]]);
  expect(document.querySelector(".summary")?.textContent).toContain("1500 more for the definitions of 2 tools");
});

it.each([
  ["this-turn", "first" as const, [], "sent fresh because there was no earlier opening to reuse"],
  ["this-turn", "model" as const, [], "resent because a different model was selected for this turn"],
  ["this-turn", "tools" as const, [], "resent because a tool was added or changed"],
  ["this-turn", "assembly" as const, [], "context assembly changed which elements were included"],
  ["this-turn", "taken_away" as const, [], "a folder or reference file they drew on is no longer available to the agent"],
  ["this-turn", "unrecoverable" as const, [], "could not be verified or updated in place"],
  ["this-turn", "secret" as const, ["The skill filing"], "Changes this turn told the model of: The skill filing"],
  ["earlier-turn", "first" as const, ["Where you are"], "Changes this turn told the model of: Where you are"],
  ["earlier-turn", "first" as const, [], "reused from an earlier turn so the provider can use its prompt cache"],
])("says whether the turn opened as %s did", async (first_sent_by, opened_for, told, expected) => {
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: { ...recordedRequest(),
    opening: { first_sent_by, opened_for, told },
  }, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "this-turn", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector('[aria-label="Opening"]')).not.toBeNull());
  expect(document.querySelector('[aria-label="Opening"]')!.textContent).toContain(expected);
});

it.each([
  [{ costMicrocents: 1_230_000, knownCostMicrocents: 1_230_000 }, "$0.0123"],
  [{ costMicrocents: 0, knownCostMicrocents: 0 }, "$0.0000"],
  [{ costMicrocents: null, knownCostMicrocents: 1_230_000 }, "at least $0.0123; the cost of some model calls is unknown"],
  // A minimum is never shown as more than it is.
  [{ costMicrocents: null, knownCostMicrocents: 1_239_999 }, "at least $0.0123; the cost of some model calls is unknown"],
  [{ costMicrocents: null, knownCostMicrocents: 99_999_999 }, "at least $0.9999; the cost of some model calls is unknown"],
  [{ costMicrocents: null, knownCostMicrocents: 129_999_999 }, "at least $1.29; the cost of some model calls is unknown"],
  [{ costMicrocents: null, knownCostMicrocents: 0 }, "unknown"],
  [{ costMicrocents: null }, "unknown"],
] as const)("shows a turn cost of %o", async (cost, expected) => {
  vi.mocked(fetchTurnContext).mockResolvedValue({
    report: recordedRequest(),
    running: false,
    isolation: null,
    ...cost,
  });
  component = mount(TurnContextInspector, {
    target: document.body,
    props: { turnId: "priced-turn", onClose: () => {} },
  });
  await vi.waitFor(() => expect(document.querySelector('[aria-label="Effective request"]')).not.toBeNull());
  expect(document.querySelector('[aria-label="Effective request"]')!.textContent).toContain(`Turn cost: ${expected}`);
});

it.each([
  ["not_sent attempt, first", [{ ...recordedRequest().provider_attempts[0], outcome: "not_sent" as const }], "this-turn", "first" as const, [], "prepared fresh because there was no earlier opening to reuse"],
  ["no attempts, model", [], "this-turn", "model" as const, ["The skill filing"], "prepared fresh because a different model was selected for this turn"],
  ["not_sent attempt, reused", [{ ...recordedRequest().provider_attempts[0], outcome: "not_sent" as const }], "earlier-turn", "first" as const, ["Where you are"], "prepared from an earlier turn so the provider can use its prompt cache"],
])("distinguishes prepared from sent openings when no request was sent (%s)", async (_label, provider_attempts, first_sent_by, opened_for, told, expected) => {
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: { ...recordedRequest(),
    provider_attempts,
    opening: { first_sent_by, opened_for, told },
  }, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "this-turn", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector('[aria-label="Opening"]')).not.toBeNull());
  const text = document.querySelector('[aria-label="Opening"]')!.textContent!;
  expect(text).toContain(expected);
  expect(text).not.toContain("sent fresh");
  expect(text).not.toContain("resent");
  expect(text).not.toContain("answered");
  if (told.length) expect(text).toContain(`Changes prepared for the model: ${told.join(", ")}`);
});

it.each([
  ["not_sent attempt", [{ ...recordedRequest().provider_attempts[0], outcome: "not_sent" as const }], "recorded-attempt", { kind: "level" as const, level: "high" as const }, "Prepared effort: high", "Request not sent"],
  ["no attempts and omitted effort", [], undefined, { kind: "omitted" as const }, "Prepared effort: No effort control prepared", "Prepared request, not yet sent"],
])("never claims anything was sent anywhere in the inspector when no request left the gateway (%s)", async (_label, provider_attempts, attempt_id, control, effortLine, requestHeading) => {
  const base = recordedRequest();
  vi.mocked(fetchTurnContext).mockResolvedValue({ report: { ...base,
    provider_attempts,
    tool_definitions: [{ name: "file_read", token_count: 300 }],
    opening: { first_sent_by: "this-turn", opened_for: "model", told: ["The skill filing"] },
    provider_visible: {
      ...base.provider_visible,
      effort: { requested: "xhigh", clamped_to: "high", control },
      requests: [{ ...base.provider_visible.requests![0], ...(attempt_id ? { attempt_id } : {}) }],
    },
    effective_tool_permissions: { sent: ["file_read"], allow: ["*"], deny: [], require_approval: [] },
  }, running: false, isolation: null });
  component = mount(TurnContextInspector, { target: document.body, props: { turnId: "this-turn", onClose: () => {} } });
  await vi.waitFor(() => expect(document.querySelector('[aria-label="Tool settings"]')).not.toBeNull());
  const whole = document.querySelector('[aria-label="Turn context"]')!.textContent!;
  expect(whole).toContain("1 tool prepared for each request");
  expect(whole).toContain("prepared fresh because a different model was selected for this turn");
  expect(whole).toContain("Changes prepared for the model: The skill filing");
  expect(whole).toContain(effortLine);
  expect(whole).toContain(requestHeading);
  expect(whole).toContain("Prepared for the model: file_read");
  expect(whole).not.toContain("sent with each request");
  expect(whole).not.toContain("Sent effort");
  expect(whole).not.toContain("No effort control sent");
  expect(whole).not.toContain("Sent to the model");
  expect(whole).not.toContain("Sent request");
  expect(whole).not.toContain("sent fresh");
  expect(whole).not.toContain("resent");
  expect(whole).not.toContain("Changes this turn told the model of");
});
