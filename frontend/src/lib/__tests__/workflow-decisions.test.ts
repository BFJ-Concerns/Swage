import { describe, expect, it } from "vitest";
import type { WorkflowRun } from "../protocol/WorkflowRun";
import type { WorkflowRunDetailResponse } from "../protocol/WorkflowRunDetailResponse";
import type { WorkflowRunState } from "../protocol/WorkflowRunState";
import { describeAnswerer, runDecisions, runStanding, runTakesAnswers } from "../workflow-decisions";

type Journal = WorkflowRunDetailResponse["journal"];

function detail(state: WorkflowRunState, journal: unknown[] = [], holds: unknown[] = []): WorkflowRunDetailResponse {
  return {
    run: { id: "run-1", state },
    journal: journal as Journal,
    holds,
  } as unknown as WorkflowRunDetailResponse;
}

function hold(state: "open" | "answered" | "closed", more: Record<string, unknown> = {}) {
  return {
    id: "hold-1", run_id: "run-1", journal_entry_id: "raise-1", seq: 1, content: "Ship?", verdicts: ["ship", "hold"], state,
    raised_at: "2026-09-02T10:00:00Z", rejections: [], ...more,
  };
}

function asked(nonce: string, payload: Record<string, unknown> = {}, surface = "script") {
  return {
    id: `asked-${nonce}`, kind: "event", status: "completed",
    result: {
      kind: "event", event_kind: "decision.needed",
      payload: { stage: "verify", nonce, content: "Land it?", options: ["land", "park"], ...payload },
      source: { surface },
    },
  };
}

function taken(nonce: string, payload: Record<string, unknown>) {
  return {
    id: `taken-${nonce}-${JSON.stringify(payload)}`, kind: "await_event", status: "completed",
    completed_at: "2026-09-02T10:07:00Z",
    result: {
      kind: "await_event", event_kind: "decision.answer", payload: { nonce, ...payload },
      source: { surface: "operator" },
    },
  };
}

describe("runDecisions", () => {
  it("reads a hold with its answer, its note and what it refused", () => {
    const [decision] = runDecisions(detail("running", [], [hold("answered", {
      verdict: "ship", note: "after lunch", answered_by: { surface: "agent", agent_id: "decider" },
      answered_at: "2026-09-02T10:05:00Z",
      rejections: [{ id: "r1", attempted_verdict: "maybe", feedback: "no", source: { surface: "operator" }, rejected_at: "2026-09-02T10:01:00Z" }],
    })]));
    expect(decision).toMatchObject({
      key: "hold:hold-1", holdId: "hold-1", nonce: null, state: "answered", verdict: "ship", note: "after lunch",
      answeredAt: "2026-09-02T10:05:00Z",
      refused: [{ id: "r1", verdict: "maybe", at: "2026-09-02T10:01:00Z" }],
    });
  });

  it("reads a hold still open on an ended run as closed", () => {
    expect(runDecisions(detail("cancelled", [], [hold("open")]))[0].state).toBe("closed");
    expect(runDecisions(detail("parked", [], [hold("open")]))[0].state).toBe("open");
  });

  it("reads a question posted as an event, open until the script takes an answer to it", () => {
    const open = runDecisions(detail("parked", [asked("verify-1")]));
    expect(open).toEqual([expect.objectContaining({
      key: "event:verify-1", holdId: null, nonce: "verify-1", stage: "verify", content: "Land it?",
      verdicts: ["land", "park"], state: "open", verdict: null,
    })]);

    const answered = runDecisions(detail("running", [asked("verify-1"), taken("verify-1", { verdict: "park", note: "not yet" })]));
    expect(answered[0]).toMatchObject({
      state: "answered", verdict: "park", note: "not yet", answeredAt: "2026-09-02T10:07:00Z",
      answeredBy: { surface: "operator" },
    });
  });

  it("does not count an answer the script went on waiting past", () => {
    const journal = [
      taken("verify-2", { verdict: "land" }), // consumed before this question
      asked("verify-2"),
      taken("verify-1", { verdict: "land" }),
      taken("verify-2", { verdict: "ship" }),
      taken("verify-2", { verdict: "land", note: 7 }),
      taken("verify-2", { verdict: "land", note: false }),
      taken("verify-2", { verdict: "land", note: [] }),
      taken("verify-2", { verdict: "land", note: {} }),
    ];
    expect(runDecisions(detail("parked", journal))[0].state).toBe("open");
    for (const payload of [{ verdict: "park" }, { verdict: "park", note: "" }, { verdict: "park", note: null }]) {
      expect(runDecisions(detail("parked", [...journal, taken("verify-2", payload)]))[0])
        .toMatchObject({ state: "answered", verdict: "park", note: null });
    }
  });

  it("reads a finding choice whose note is null as one without a note", () => {
    const dispositions = [{ finding: 0, disposition: "fix", note: null }];
    const [decision] = runDecisions(detail("running", [asked("verify-1"), taken("verify-1", { verdict: "park", dispositions })]));
    expect(decision.dispositions).toEqual(dispositions);
    const [none] = runDecisions(detail("running", [asked("verify-1"), taken("verify-1", { verdict: "park", dispositions: null })]));
    expect(none).toMatchObject({ state: "answered", dispositions: [] });
  });

  it("leaves out a question that names no nonce or no answers, and one the script did not post", () => {
    const journal = [
      asked("", {}),
      asked("verify-3", { options: [] }),
      asked("verify-4", { options: "land" }),
      asked("verify-5", {}, "agent"),
    ];
    expect(runDecisions(detail("parked", journal))).toEqual([]);
  });

  it("shows questions in the order asked across events and holds", () => {
    const journal = [asked("first"), { id: "raise-1", kind: "hold" }, asked("last")];
    const keys = runDecisions(detail("parked", journal, [hold("open")])).map((decision) => decision.key);
    expect(keys).toEqual(["event:first", "hold:hold-1", "event:last"]);
  });
});

describe("runTakesAnswers", () => {
  it.each([
    ["running", true], ["parked", true], ["interrupted", true],
    ["completed", false], ["failed", false], ["cancelled", false],
  ] as [WorkflowRunState, boolean][])("a %s run: %s", (state, takes) => {
    expect(runTakesAnswers({ state })).toBe(takes);
  });

  it("takes none for an interrupted run that cannot go on", () => {
    const terminal_account = { ending: { ending: "interrupted_without_resume" } } as unknown as WorkflowRun["terminal_account"];
    expect(runTakesAnswers({ state: "interrupted", terminal_account })).toBe(false);
    expect(runTakesAnswers({ state: "parked", terminal_account })).toBe(false);
  });
});

describe("describeAnswerer", () => {
  it("names the agent, or says a person answered", () => {
    expect(describeAnswerer({ surface: "agent", agent_id: "decider" })).toBe("agent decider");
    // By what the person knows the agent as, where the gateway says.
    expect(describeAnswerer({ surface: "agent", agent_id: "decider", agent_display_name: "Release lead" }))
      .toBe("agent Release lead");
    expect(describeAnswerer({ surface: "agent" })).toBe("an agent");
    expect(describeAnswerer({ surface: "operator" })).toBe("a person");
    expect(describeAnswerer(null)).toBe("");
  });
});

describe("runStanding", () => {
  it.each([
    ["completed", "Finished", "done", true],
    ["failed", "Failed", "trouble", true],
    ["cancelled", "Cancelled", "done", true],
    ["interrupted", "Interrupted", "trouble", false],
    ["running", "Running", "going", false],
    ["parked", "Waiting", "waiting", false],
  ] as [WorkflowRunState, string, string, boolean][])("a %s run reads %s", (state, label, tone, ended) => {
    expect(runStanding({state, open_decisions: 0})).toEqual({ label, tone, ended });
  });

  it("says a run is waiting for a decision whether or not other work in it is going", () => {
    expect(runStanding({state: "running", open_decisions: 1}).label).toBe("Waiting for a decision");
    expect(runStanding({state: "parked", open_decisions: 2}).label).toBe("Waiting for 2 decisions");
  });

  it("counts no decision already answered", () => {
    expect(runStanding({state: "parked", open_decisions: 0}).label).toBe("Waiting");
  });
});
