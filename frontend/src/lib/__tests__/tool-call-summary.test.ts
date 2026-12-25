import { describe, expect, it } from "vitest";
import { childLeftIncomplete, displayedTool, toolCallOutcome } from "../tool-call-outcome";
import { durationWords, summariseToolRun, timesWords, toolRunWords } from "../tool-call-summary";
import type { ToolCallView } from "../types";

function makeCall(overrides: Partial<ToolCallView> = {}): ToolCallView {
  return {
    call_id: "c1",
    tool: "read_file",
    arguments: { path: "notes.md" },
    result: "File contents",
    status: "success",
    duration_ms: null,
    truncated: false,
    total_bytes: null,
    ...overrides,
  };
}

describe("tool run summary", () => {
  it("names a single settled call and reports its duration", () => {
    const summary = summariseToolRun([makeCall({ duration_ms: 140 })], false);

    expect(summary).toEqual({
      ran: [{ tool: "read_file", count: 1 }],
      settled: 1,
      running: null,
      didNotRun: [],
      problems: [],
      stopped: 0,
      durationMs: 140,
    });
    expect(toolRunWords(summary)).toBe("Ran read_file once");
  });

  it("counts repeated calls to the same tool and adds their reported durations", () => {
    const summary = summariseToolRun([
      makeCall({ duration_ms: 140 }),
      makeCall({ call_id: "c2" }),
      makeCall({ call_id: "c3", duration_ms: 60 }),
    ], false);

    expect(summary.ran).toEqual([{ tool: "read_file", count: 3 }]);
    expect(summary.settled).toBe(3);
    expect(summary.durationMs).toBe(200);
    expect(toolRunWords(summary)).toBe("Ran read_file 3 times");
  });

  it("lists tools in first-use order and counts rewritten calls under the admitted tool", () => {
    const summary = summariseToolRun([
      makeCall({ tool: "search" }),
      makeCall({ call_id: "c2" }),
      makeCall({ call_id: "c3", admitted_as: { tool: "search", arguments: { query: "notes" } } }),
    ], false);

    expect(summary.ran).toEqual([{ tool: "search", count: 2 }, { tool: "read_file", count: 1 }]);
    expect(summary.durationMs).toBeNull();
    expect(toolRunWords(summary)).toBe("Ran search twice, read_file once");
  });

  it("names the live call alongside the settled calls and counts only settled time", () => {
    const running = makeCall({
      call_id: "c2",
      admitted_as: { tool: "search", arguments: { query: "notes" } },
      status: null,
      result: null,
    });
    const summary = summariseToolRun([makeCall({ duration_ms: 0 }), running], true);

    expect(summary).toEqual({
      ran: [{ tool: "read_file", count: 1 }],
      settled: 1,
      running,
      didNotRun: [],
      problems: [],
      stopped: 0,
      durationMs: 0,
    });
    expect(toolRunWords(summary)).toBe("Running search; Ran read_file once");
  });

  it("names the active nested tool without counting it as a separate top-level call", () => {
    const child = makeCall({ call_id: "child", tool: "search", status: null });
    const parent = makeCall({ call_id: "parent", status: null, sub_calls: [child] });
    expect(toolRunWords(summariseToolRun([parent], true))).toBe("Running search");
    child.status = "success";
    expect(toolRunWords(summariseToolRun([parent], true))).toBe("Running read_file");
  });

  it("summarises a settled call from the turn's frames while the run awaits its record", () => {
    const summary = summariseToolRun([makeCall({ execution: undefined, duration_ms: 25 })], false);

    expect(summary.settled).toBe(1);
    expect(summary.running).toBeNull();
    expect(summary.problems).toEqual([]);
    expect(summary.durationMs).toBe(25);
    expect(toolRunWords(summary)).toBe("Ran read_file once");
  });

  it("reports an unsettled call as a problem once the run is no longer live", () => {
    const call = makeCall({ status: null, result: null });
    const liveSummary = summariseToolRun([call], true);
    const endedSummary = summariseToolRun([call], false);

    expect(toolRunWords(liveSummary)).toBe("Running read_file");
    expect(endedSummary).toEqual({
      ran: [],
      settled: 0,
      stopped: 0,
      running: null,
      didNotRun: [],
      problems: ["read_file"],
      durationMs: null,
    });
    expect(toolRunWords(endedSummary)).toBe("1 went wrong: read_file");
  });

  it("counts every failed call and names each affected tool once in the line", () => {
    const summary = summariseToolRun([
      makeCall({ tool: "search", status: "error" }),
      makeCall({ call_id: "c2", tool: "search", status: "error" }),
      makeCall({ call_id: "c3" }),
      makeCall({ call_id: "c4", tool: "delegate", result: { incomplete_reason: "Time limit reached" } }),
    ], false);

    expect(summary.settled).toBe(4);
    expect(summary.problems).toEqual(["search", "search", "delegate"]);
    expect(toolRunWords(summary)).toBe("Ran search twice, read_file once, delegate once; 3 went wrong: search, delegate");
  });

  it.each(["blocked", "rejected", "expired", "refused"])("excludes %s calls from the run count", status => {
    const summary = summariseToolRun([makeCall(), makeCall({ status })], false);
    expect(toolRunWords(summary)).toBe("Ran read_file once; 1 did not run: read_file");
  });

  it("accounts for rejection after execution separately from a refusal to start", () => {
    const summary = summariseToolRun([
      makeCall({ status: "rejected", execution: { outcome: "rejected", stage: "finished", completion: "confirmed" } }),
      makeCall({ tool: "write", status: "error", execution: { outcome: "refused", stage: "not_started", completion: "not_run" } }),
    ], false);
    expect(toolRunWords(summary)).toBe("Ran read_file once; 1 did not run: write; 1 went wrong: read_file");
  });

  it("has no summary words for an empty run", () => {
    const summary = summariseToolRun([], false);

    expect(summary).toEqual({ ran: [], settled: 0, running: null, didNotRun: [], problems: [], stopped: 0, durationMs: null });
    expect(toolRunWords(summary)).toBe("");
  });
});

describe("timesWords", () => {
  it.each([
    [0, "0 times"],
    [1, "once"],
    [2, "twice"],
    [5, "5 times"],
  ])("renders %i calls as %s", (count, words) => {
    expect(timesWords(count)).toBe(words);
  });
});

describe("durationWords", () => {
  it.each([
    [0, "0ms"],
    [139.6, "140ms"],
    [999, "999ms"],
    [1_000, "1.0s"],
    [3_240, "3.2s"],
    [59_900, "59.9s"],
    [60_000, "1m 00s"],
    [125_900, "2m 05s"],
  ])("renders %i milliseconds as %s", (ms, words) => {
    expect(durationWords(ms)).toBe(words);
  });
});

describe("displayedTool", () => {
  it("uses the requested name when the call has no replacement", () => {
    expect(displayedTool(makeCall())).toBe("read_file");
    expect(displayedTool(makeCall({ admitted_as: null }))).toBe("read_file");
  });

  it("uses the admitted name when a hook rewrote the call", () => {
    expect(displayedTool(makeCall({
      admitted_as: { tool: "search", arguments: { query: "notes" } },
    }))).toBe("search");
  });
});

describe("toolCallOutcome", () => {
  it("reports no problem for a confirmed success", () => {
    const call = makeCall({ execution: { outcome: "succeeded", stage: "finished", completion: "confirmed" } });

    expect(toolCallOutcome(call)).toEqual({ didNotRun: false, cutShort: false, problem: null });
  });

  it("reports a finished failure even when its result is empty", () => {
    const call = makeCall({
      status: "error",
      result: null,
      execution: { outcome: "failed", stage: "finished", completion: "confirmed" },
    });

    expect(toolCallOutcome(call)).toEqual({ didNotRun: false, cutShort: false, problem: "Call failed." });
  });

  it.each([
    ["refused", "Call refused. It did not run."],
    ["blocked", "Call refused. It did not run."],
    ["rejected", "Approval denied. The call did not run."],
    ["expired", "Approval expired. The call did not run."],
  ])("explains a %s call when only its status is available", (status, problem) => {
    expect(toolCallOutcome(makeCall({ status }))).toEqual({ didNotRun: true, cutShort: false, problem });
  });

  it("reports a dispatcher refusal even when the status only indicates an error", () => {
    const call = makeCall({
      status: "error",
      execution: { outcome: "refused", stage: "not_started", completion: "not_run" },
    });

    expect(toolCallOutcome(call)).toEqual({
      didNotRun: true,
      cutShort: false,
      problem: "Call refused. It did not run.",
    });
  });

  it("distinguishes a rejected result after execution from a denied approval", () => {
    const call = makeCall({
      status: "rejected",
      execution: { outcome: "rejected", stage: "finished", completion: "confirmed" },
    });

    expect(toolCallOutcome(call)).toEqual({
      didNotRun: false,
      cutShort: false,
      problem: "The call ran and its result was rejected.",
    });
  });

  it.each([
    { status: "cancelled", problem: "Cancelled before the call ran." },
    { status: "interrupted", problem: "Interrupted before the call ran." },
  ])("explains a call $status before it started", ({ status, problem }) => {
    const call = makeCall({
      status,
      execution: { outcome: "cancelled", stage: "not_started", completion: "not_run" },
    });

    expect(toolCallOutcome(call)).toEqual({ didNotRun: true, cutShort: true, problem });
  });

  it.each([
    ["cancelled", "Call cancelled. Completion unconfirmed."],
    ["interrupted", "Call interrupted. Completion unconfirmed."],
  ])("keeps completion unconfirmed for a %s call with only a status", (status, problem) => {
    expect(toolCallOutcome(makeCall({ status }))).toEqual({ didNotRun: false, cutShort: true, problem });
  });

  it("reports cancellation from the dispatcher when the status only indicates an error", () => {
    const call = makeCall({
      status: "error",
      execution: { outcome: "cancelled", stage: "started", completion: "unknown" },
    });

    expect(toolCallOutcome(call)).toEqual({
      didNotRun: false,
      cutShort: true,
      problem: "Call cancelled. Completion unconfirmed.",
    });
  });

  it("distinguishes an unconfirmed completion from a confirmed failure", () => {
    const call = makeCall({
      status: "error",
      execution: { outcome: "failed", stage: "unknown", completion: "unknown" },
    });

    expect(toolCallOutcome(call)).toEqual({
      didNotRun: false,
      cutShort: false,
      problem: "Call completion unconfirmed.",
    });
  });

  it("reports no problem yet for a call still in progress", () => {
    expect(toolCallOutcome(makeCall({ status: null, result: null }))).toEqual({
      didNotRun: false,
      cutShort: false,
      problem: null,
    });
  });
});

describe("a delegated agent somebody stopped", () => {
  const stopped = { error: "the delegated agent was stopped", stopped: true };

  it("is said to have been stopped and is not counted among what went wrong", () => {
    const call = makeCall({ tool: "delegate", status: "cancelled", result: stopped });
    const summary = summariseToolRun([call], false);

    expect(toolCallOutcome(call).problem).toBeNull();
    expect(summary.problems).toEqual([]);
    expect(toolRunWords(summary)).toBe("Ran delegate once; The agent was stopped");
    expect(toolRunWords(summariseToolRun([call, { ...call, call_id: "c2" }], false)))
      .toBe("Ran delegate twice; 2 agents were stopped");
  });

  it("is told apart from one that failed or was ended by something else", () => {
    const call = makeCall({ tool: "delegate", status: "error", result: { error: "the delegated agent was ended before it finished" } });

    expect(summariseToolRun([call], false)).toMatchObject({ problems: ["delegate"], stopped: 0 });
  });
});

describe("childLeftIncomplete", () => {
  it("recognises an incomplete answer from a successful delegation, including a rewritten call", () => {
    const result = { incomplete_reason: "Time limit reached" };

    expect(childLeftIncomplete(makeCall({ tool: "delegate", result }))).toBe(true);
    expect(childLeftIncomplete(makeCall({ admitted_as: { tool: "delegate", arguments: {} }, result }))).toBe(true);
  });

  it.each([null, "answer", { answer: "Complete" }, { incomplete_reason: 123 }])(
    "does not mark a successful delegation incomplete for result %j",
    (result) => {
      expect(childLeftIncomplete(makeCall({ tool: "delegate", result }))).toBe(false);
    },
  );

  it("requires a successful call that actually ran as delegate", () => {
    const result = { incomplete_reason: "Time limit reached" };

    expect(childLeftIncomplete(makeCall({ tool: "delegate", status: "error", result }))).toBe(false);
    expect(childLeftIncomplete(makeCall({ result }))).toBe(false);
  });
});
