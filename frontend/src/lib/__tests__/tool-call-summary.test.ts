import { nestCalls } from "../message-parts";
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
      soleCallFailed: false,
      stopped: 0,
      stoppedCalls: [],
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
      soleCallFailed: false,
      stopped: 0,
      stoppedCalls: [],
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
      soleCallFailed: true,
      stopped: 0,
      stoppedCalls: [],
      running: null,
      didNotRun: [],
      problems: ["read_file"],
      durationMs: null,
    });
    expect(toolRunWords(endedSummary)).toBe("1 problem: read_file");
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
    expect(toolRunWords(summary)).toBe("Ran search twice, read_file once, delegate once; 3 problems: search, delegate");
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
    expect(toolRunWords(summary)).toBe("Ran read_file once; 1 did not run: write; 1 problem: read_file");
  });

  it("has no summary words for an empty run", () => {
    const summary = summariseToolRun([], false);

    expect(summary).toEqual({
      ran: [], settled: 0, running: null, didNotRun: [], problems: [], soleCallFailed: false,
      stopped: 0, stoppedCalls: [], durationMs: null,
    });
    expect(toolRunWords(summary)).toBe("");
  });
});

describe("a run whose turn was stopped", () => {
  const cutOff = { outcome: "cancelled", stage: "started", completion: "unknown" } as const;

  it("says the stopped call was stopped, and counts nothing as having gone wrong", () => {
    const call = makeCall({ tool: "python_execute", status: "cancelled", execution: cutOff, duration_ms: 14_400 });
    const summary = summariseToolRun([call], false);

    expect(summary).toMatchObject({
      ran: [], settled: 1, problems: [], soleCallFailed: false, didNotRun: [],
      stopped: 0, stoppedCalls: ["python_execute"], durationMs: 14_400,
    });
    expect(toolRunWords(summary)).toBe("Stopped python_execute");
  });

  it("keeps the calls that finished before the stop as run", () => {
    const summary = summariseToolRun([
      makeCall(),
      makeCall({ call_id: "c2", tool: "shell", status: "cancelled", execution: cutOff }),
    ], false);

    expect(summary.ran).toEqual([{ tool: "read_file", count: 1 }]);
    expect(summary.settled).toBe(2);
    expect(toolRunWords(summary)).toBe("Ran read_file once; Stopped shell");
  });

  it("says one stop once, however many calls the stopped call had made", () => {
    const inner = makeCall({ call_id: "inner", tool: "search", status: "cancelled", execution: cutOff });
    const deeper = makeCall({ call_id: "deeper", tool: "fetch", status: "cancelled", sub_calls: [inner] });
    const outer = makeCall({ tool: "python_execute", status: "cancelled", execution: cutOff, sub_calls: [deeper] });

    const summary = summariseToolRun([outer], false);

    expect(summary.stoppedCalls).toEqual(["python_execute"]);
    expect(summary.problems).toEqual([]);
  });

  it("names a call stopped before it ran as stopped, not as one that did not run", () => {
    const call = makeCall({
      tool: "write", status: "cancelled",
      execution: { outcome: "cancelled", stage: "not_started", completion: "not_run" },
    });
    const summary = summariseToolRun([call], false);

    expect(summary.didNotRun).toEqual([]);
    expect(summary.stoppedCalls).toEqual(["write"]);
  });

  it("still counts a call cut off with nobody stopping it as having gone wrong", () => {
    const summary = summariseToolRun([makeCall({ status: "interrupted" })], false);

    expect(summary.stoppedCalls).toEqual([]);
    expect(summary.problems).toEqual(["read_file"]);
  });
});

describe("each fault in a run, counted once", () => {
  it("lays a fault inside a call that succeeded on the call that failed", () => {
    const summary = summariseToolRun([makeCall({ tool: "delegate", sub_calls: [
      makeCall({ call_id: "inner", tool: "search", status: "error" }),
    ] })], false);

    expect(summary.problems).toEqual(["search"]);
    // The one call of the run is not the call that failed.
    expect(summary.soleCallFailed).toBe(false);
  });

  it("says a run's only call failed when the fault is its own", () => {
    expect(summariseToolRun([makeCall({ status: "error" })], false).soleCallFailed).toBe(true);
    expect(summariseToolRun([makeCall({ status: "error" }), makeCall({ call_id: "c2" })], false).soleCallFailed)
      .toBe(false);
  });

  it("counts a recorded call that never settled once, with the calls it had made", () => {
    const child = makeCall({ call_id: "child", tool: "search", status: null, result: null });
    const grandchild = makeCall({ call_id: "grandchild", tool: "fetch", status: null, result: null });
    const parent = makeCall({ status: null, result: null, sub_calls: [{ ...child, sub_calls: [grandchild] }] });

    expect(summariseToolRun([parent], false).problems).toEqual(["read_file"]);
  });

  it("counts a failed call once where a call it made never settled", () => {
    const child = makeCall({ call_id: "child", tool: "search", status: null, result: null });
    const parent = makeCall({ tool: "python_execute", status: "error", sub_calls: [child] });

    expect(summariseToolRun([parent], false).problems).toEqual(["python_execute"]);
  });

  it.each(["interrupted", "expired", "error"] as const)(
    "counts one %s parent and the interrupted calls below it once",
    (status) => {
      const calls = nestCalls([
        makeCall({ call_id: "p", tool: "python_execute", status,
          execution: status === "error" ? undefined : { outcome: "cancelled", stage: "started", completion: "unknown" } }),
        makeCall({ call_id: "c", parent_call_id: "p", tool: "shell", status: "interrupted" }),
        makeCall({ call_id: "g", parent_call_id: "c", tool: "search", status: "interrupted" }),
      ]);
      for (const live of [true, false]) {
        const summary = summariseToolRun(calls, live);
        expect(summary.problems).toEqual(["python_execute"]);
        expect(toolRunWords(summary)).toBe("Ran python_execute once; 1 problem: python_execute");
      }
    },
  );

  it("keeps independent errors and sibling interruptions under a successful call", () => {
    const interrupted = makeCall({ tool: "shell", status: "interrupted" });
    const failed = makeCall({ tool: "search", status: "error" });
    const calls = [makeCall({ sub_calls: [
      { ...interrupted, sub_calls: [interrupted, failed] }, interrupted,
    ] })];
    expect(summariseToolRun(calls, false).problems).toEqual(["shell", "search", "shell"]);
  });

  it("keeps interrupted descendants out of a stop and an expiry before execution", () => {
    const sub_calls = [makeCall({ tool: "shell", status: "interrupted" })];
    const stopped = summariseToolRun([makeCall({ status: "cancelled", sub_calls })], false);
    expect(stopped.problems).toEqual([]);
    expect(stopped.stoppedCalls).toEqual(["read_file"]);
    const expired = summariseToolRun([makeCall({ status: "expired", sub_calls })], false);
    expect(expired.problems).toEqual([]);
    expect(expired.didNotRun).toEqual(["read_file"]);
  });

  it("counts two calls that each failed as two", () => {
    const child = makeCall({ call_id: "child", tool: "search", status: "error" });
    const parent = makeCall({ tool: "python_execute", status: "error", sub_calls: [child] });

    expect(summariseToolRun([parent], false).problems).toEqual(["python_execute", "search"]);
  });

  it("counts a call that never settled inside one that succeeded", () => {
    const child = makeCall({ call_id: "child", tool: "search", status: null, result: null });

    expect(summariseToolRun([makeCall({ tool: "delegate", sub_calls: [child] })], false).problems)
      .toEqual(["search"]);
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

    expect(toolCallOutcome(call)).toEqual({ didNotRun: false, cutShort: false, problem: null, stopped: null });
  });

  it("reports a finished failure even when its result is empty", () => {
    const call = makeCall({
      status: "error",
      result: null,
      execution: { outcome: "failed", stage: "finished", completion: "confirmed" },
    });

    expect(toolCallOutcome(call)).toEqual({ didNotRun: false, cutShort: false, problem: "Call failed.", stopped: null });
  });

  it.each([
    ["refused", "Call refused. It did not run."],
    ["blocked", "Call refused. It did not run."],
    ["rejected", "Approval denied. The call did not run."],
    ["expired", "Approval expired. The call did not run."],
  ])("explains a %s call when only its status is available", (status, problem) => {
    expect(toolCallOutcome(makeCall({ status }))).toEqual({ didNotRun: true, cutShort: false, problem, stopped: null });
  });

  it.each([
    { outcome: "failed", stage: "unknown", completion: "unknown" },
    { outcome: "failed", stage: "finished", completion: "confirmed" },
  ] as const)("says the person's no ended a call that had begun ($completion)", (execution) => {
    const { didNotRun, problem } = toolCallOutcome(makeCall({ status: "rejected", execution }));
    expect(didNotRun).toBe(false);
    expect(problem).toMatch(/^Approval denied\./);
    expect(problem).not.toContain("did not run");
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
      stopped: null,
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
      stopped: null,
    });
  });

  it("says a call its turn's stop reached before it started was stopped, and names no problem", () => {
    const call = makeCall({
      status: "cancelled",
      execution: { outcome: "cancelled", stage: "not_started", completion: "not_run" },
    });

    expect(toolCallOutcome(call)).toEqual({
      didNotRun: true, cutShort: true, problem: null, stopped: "Stopped before it ran.",
    });
  });

  it("keeps a call cut off with nobody stopping it, before it started, as a problem", () => {
    const call = makeCall({
      status: "interrupted",
      execution: { outcome: "cancelled", stage: "not_started", completion: "not_run" },
    });

    expect(toolCallOutcome(call)).toEqual({
      didNotRun: true, cutShort: true, problem: "Interrupted before the call ran.", stopped: null,
    });
  });

  it("says a call stopped part-way was stopped and may not have finished, from its status alone", () => {
    expect(toolCallOutcome(makeCall({ status: "cancelled" }))).toEqual({
      didNotRun: false, cutShort: true, problem: null, stopped: "Stopped part-way. It may not have finished.",
    });
  });

  it("keeps completion unconfirmed for an interrupted call with only a status", () => {
    expect(toolCallOutcome(makeCall({ status: "interrupted" }))).toEqual({
      didNotRun: false, cutShort: true, problem: "Call interrupted. Completion unconfirmed.", stopped: null,
    });
  });

  it("reads a stop from the dispatcher when the status only indicates an error", () => {
    const call = makeCall({
      status: "error",
      execution: { outcome: "cancelled", stage: "started", completion: "unknown" },
    });

    expect(toolCallOutcome(call)).toEqual({
      didNotRun: false,
      cutShort: true,
      problem: null,
      stopped: "Stopped part-way. It may not have finished.",
    });
  });

  it.each(["expired", "rejected"])("leaves a question nobody allowed, %s, to say so itself", (status) => {
    const call = makeCall({
      status,
      execution: { outcome: "cancelled", stage: "not_started", completion: "not_run" },
    });

    expect(toolCallOutcome(call).stopped).toBeNull();
    expect(toolCallOutcome(call).problem).toMatch(/^Approval (expired|denied)\. The call did not run\.$/);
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
      stopped: null,
    });
  });

  it("reports no problem yet for a call still in progress", () => {
    expect(toolCallOutcome(makeCall({ status: null, result: null }))).toEqual({
      didNotRun: false,
      cutShort: false,
      problem: null,
      stopped: null,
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

describe("concurrent running calls", () => {
  it("names all running tools in the summary and spoken label", () => {
    const calls = [
      makeCall({ call_id: "c1", tool: "knowledge_search", status: null, result: null, duration_ms: null }),
      makeCall({ call_id: "c2", tool: "url_fetch", status: null, result: null, duration_ms: null }),
    ];
    const summary = summariseToolRun(calls, true);
    expect(summary.runningCalls).toHaveLength(2);
    expect(toolRunWords(summary)).toBe("Running knowledge_search, url_fetch");

    const repeated = [
      ...calls,
      makeCall({ call_id: "c3", tool: "knowledge_search", status: null, result: null, duration_ms: null }),
    ];
    expect(toolRunWords(summariseToolRun(repeated, true))).toBe("Running 2 knowledge_search, url_fetch");
  });
});
