// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { writable, fromStore } from "svelte/store";
import WorkflowRunView from "../components/WorkflowRunView.svelte";
import type { WorkflowRun } from "../protocol/WorkflowRun";
import type { WorkflowRunDetailResponse } from "../protocol/WorkflowRunDetailResponse";
import type { WorkflowRunEnding } from "../protocol/WorkflowRunEnding";
import type { WorkflowRunHandover } from "../protocol/WorkflowRunHandover";
import type { WorkflowRunTerminalAccount } from "../protocol/WorkflowRunTerminalAccount";

type MountedComponent = ReturnType<typeof mount>;

function run(
  terminalAccount: WorkflowRunTerminalAccount | null,
  id = "run-1",
  scriptName = "nightly sweep",
): WorkflowRun {
  return {
    id,
    topic_id: "topic-1",
    script_id: null,
    script_name: scriptName,
    script_version: null,
    carrying_skill: null,
    state: terminalAccount ? "cancelled" : "running",
    final_output: null,
    handover: null,
    terminal_account: terminalAccount,
    interruptions: [],
    error_message: null,
    created_at: "2026-09-02T10:00:00Z",
    completed_at: null,
  } as unknown as WorkflowRun;
}

function detail(workflowRun: WorkflowRun): WorkflowRunDetailResponse {
  return {
    run: workflowRun,
    journal: [],
    wake_metrics: {
      gate_evaluations: 0,
      gate_wakes: 0,
      gate_suppressions: 0,
      events_posted: 0,
      events_pending: 0,
    },
    holds: [],
    hold_metrics: { holds_open: 0, holds_answered: 0, answers_rejected: 0 },
  };
}

function render(workflowRun: WorkflowRun): MountedComponent {
  return mount(WorkflowRunView, {
    target: document.body,
    props: { detail: detail(workflowRun), loadState: "loaded", errorMessage: "" },
  });
}

function emptyAccount(ending: WorkflowRunEnding): WorkflowRunTerminalAccount {
  return {
    ending,
    workers: { done: [], failed: [], cut_short: [], unsettled: [] },
    partial_results: undefined,
    settled_at: "2026-09-02T10:05:00Z",
  };
}

describe("WorkflowRunView", () => {
  let component: MountedComponent | undefined;

  it.each(["running", "parked"] as const)("keeps a %s run’s cancellation pending until its live update", async (state) => {
    const fetch = vi.fn().mockResolvedValueOnce(new Response("{}", { status: 200 }));
    vi.stubGlobal("fetch", fetch);
    try {
      const updates = writable(detail({ ...run(null), state }));
      const current = fromStore(updates);
      component = mount(WorkflowRunView, { target: document.body, props: {
        get detail() { return current.current; }, loadState: "loaded", errorMessage: "",
      } });
      flushSync(() => document.querySelector<HTMLButtonElement>("header button")!.click());
      await vi.waitFor(() => expect(fetch).toHaveBeenCalledWith("/api/workflow-runs/run-1/cancel", { method: "POST", headers: { "x-swage-page-request": "1" } }));
      await vi.waitFor(() => expect(document.querySelector<HTMLButtonElement>("header button")?.disabled).toBe(true));
      expect(document.querySelector("header button")?.textContent).toBe("Cancelling…");
      flushSync(() => { updates.set(detail(run(emptyAccount({ ending: "cancelled" })))); });
      expect(document.querySelector(".ending-line")?.textContent).toContain("Cancelled");
      expect(document.querySelector("header button")).toBeNull();
    } finally { vi.unstubAllGlobals(); }
  });

  it("renders run, interruption and cancellation times locally with exact stamps", () => {
    const start = "2026-10-01T19:28:49.393288230Z";
    const end = "2026-10-01T19:30:49.393288230Z";
    const account = emptyAccount({ ending: "cancelled" });
    account.cancellation = { source: "API request", requested_at: end };
    component = render({ ...run(account), created_at: start, completed_at: end,
      interruptions: [{ detected_at: start, run_state: "running" }] });
    for (const [selector, stamp] of [
      [".run header time:nth-of-type(1)", start],
      [".run header time:nth-of-type(2)", end],
      [".interruptions time", start],
      [".ending time", end],
    ]) {
      const time = document.querySelector<HTMLTimeElement>(selector)!;
      expect(time, selector).not.toBeNull();
      expect(time.getAttribute("datetime"), selector).toBe(stamp);
      expect(time.title, selector).toBe(stamp);
      expect(time.textContent).toBe(new Date(stamp).toLocaleString());
      expect(time.textContent).not.toBe(stamp);
    }
  });

  it("run accounts preserve the author defect and hide empty partial results", () => {
    const account = emptyAccount({ ending: "author_error", error: "UnknownAgentOptionError: unknown option bogusOption" });
    account.partial_results = { reason: "no result", results: [] };
    component = render(run(account));
    expect(document.querySelector(".ending-line")?.textContent).toBe("Author error — UnknownAgentOptionError: unknown option bogusOption");
    expect(document.body.textContent).not.toContain("Partial results");
  });

  it("a failed run shows the call it failed in, its worker's conversation and the waiting events", () => {
    const failed: WorkflowRun = {
      ...run(emptyAccount({ ending: "threw", error: "Error: no plan" })),
      state: "failed",
      handover: {
        classification: "interrupted",
        failure: "Error: no plan",
        failed_call: { journal_entry_id: "entry-3", seq: 3, kind: "agent_call", label: "planner", error: "the worker timed out" },
        last_journal_seq: 4,
        events_delivered_to_failed_call: 1,
        events_pending: 1,
        events: [
          { id: "event-1", seq: 1, kind: "worker.escalation", journal_entry_id: "entry-1", delivery: "delivered_to_failed_call" },
          { id: "event-2", seq: 2, kind: "decision.answer", journal_entry_id: "entry-2", delivery: "pending" },
        ],
      },
    };
    const onNavigate = vi.fn();
    component = mount(WorkflowRunView, { target: document.body, props: {
      detail: { ...detail(failed), journal: [{ id: "entry-3", agent_call: { session_id: "session-9" } }] } as unknown as WorkflowRunDetailResponse,
      loadState: "loaded", errorMessage: "", onNavigate,
    } });

    const section = document.querySelector('[aria-label="Handover"]')!;
    const text = section.textContent!.replace(/\s+/g, " ");
    expect(text).toContain("Error: no plan");
    expect(text).toContain("Failed in planner agent call, journal entry 3");
    expect(text).toContain("the worker timed out");
    expect(text).toContain("A replay would repeat the journal up to entry 4.");
    expect([...section.querySelectorAll("li")].map((item) => item.textContent!.replace(/\s+/g, " ").trim())).toEqual([
      "worker.escalation delivered to the failed call",
      "decision.answer pending",
    ]);
    const link = section.querySelector<HTMLAnchorElement>("a")!;
    link.click();
    expect(onNavigate).toHaveBeenCalledWith(link.getAttribute("href"));
    expect(link.getAttribute("href")).toContain("session-9");
  });

  it.each([
    [{ classification: "author_error", failure: "UnknownAgentOptionError: bogus" }, ["UnknownAgentOptionError: bogus"]],
    [{ classification: "interrupted_unattributed", failure: "no call was open", terminal_error: "TypeError: x" }, ["no call was open", "TypeError: x"]],
    [{ classification: "reconstruction_failed", failure: "the journal could not be read", failed_call: { journal_entry_id: "entry-5", seq: 5 }, terminal_error: null }, ["the journal could not be read", "call 5"]],
  ] as [WorkflowRunHandover, string[]][])("a handover of another classification shows what it holds: %o", (handover, shown) => {
    component = render({ ...run(emptyAccount({ ending: "threw", error: "Error" })), state: "failed", handover });
    const text = document.querySelector('[aria-label="Handover"]')!.textContent;
    for (const part of shown) expect(text).toContain(part);
  });

  it("a run with no handover shows no handover section", () => {
    component = render(run(emptyAccount({ ending: "cancelled" })));
    expect(document.querySelector('[aria-label="Handover"]')).toBeNull();
  });

  it("run accounts render cancellation provenance", () => {
    const account = emptyAccount({ ending: "cancelled" });
    account.cancellation = { source: "API request", actor: "operator", session_id: "session-1", requested_at: "2026-10-15T10:00:00Z" };
    account.workers.cut_short.push({ journal_entry_id: "cut-short", seq: 1, label: "worker", agent_definition_id: null, placement: null, worktree: null,
      redispatch_causes: [],
      termination: { termination: "cut_short", cause: "run_cancelled", detail: "WorkflowCancelledError: run cancelled" } });
    component = render(run(account));
    expect(getComputedStyle(document.querySelector(".detail")!).textTransform).toBe("none");
    const text = document.querySelector(".ending")?.textContent;
    expect(text).toContain("Cancelled by operator");
    expect(text).toContain(new Date("2026-10-15T10:00:00Z").toLocaleString());
    expect(document.querySelector(".ending time")?.getAttribute("datetime")).toBe("2026-10-15T10:00:00Z");
    expect(document.querySelector('.ending a[href="/conversations/session-1"]')?.textContent).toBe("its session");
  });

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
  });

  it("reads the ending, every worker's standing, and the recoverable work", async () => {
    const account: WorkflowRunTerminalAccount = {
      ending: { ending: "cancelled" },
      workers: {
        done: [
          {
            journal_entry_id: "entry-1",
            seq: 0,
            label: "finishing",
            agent_definition_id: null,
            placement: "/worktrees/run-1/finishing",
            worktree: null,
            termination: null,
            redispatch_causes: [],
          },
        ],
        failed: [
          {
            journal_entry_id: "entry-3",
            seq: 1,
            label: "broken",
            agent_definition_id: null,
            placement: "/worktrees/run-1/broken",
            worktree: null,
            termination: {
              termination: "failed",
              message: "the worker exhausted its attempts",
            },
            redispatch_causes: [],
          },
        ],
        cut_short: [
          {
            journal_entry_id: "entry-2",
            seq: 2,
            label: "hanging",
            agent_definition_id: null,
            placement: "/worktrees/run-1/hanging",
            worktree: null,
            termination: {
              termination: "cut_short",
              cause: "run_cancelled",
              detail: "the run was cancelled",
            },
            redispatch_causes: [],
          },
        ],
        unsettled: [
          {
            journal_entry_id: "entry-4",
            seq: 3,
            label: null,
            agent_definition_id: null,
            placement: null,
            worktree: null,
            termination: { termination: "unsettled" },
            redispatch_causes: [],
          },
        ],
      },
      partial_results: {
        reason: "the run was cancelled before returning",
        results: [
          {
            journal_entry_id: "entry-1",
            seq: 0,
            label: "finishing",
            output: "the survey text",
            placement: "/worktrees/run-1/finishing",
          },
        ],
      },
      settled_at: "2026-09-02T10:05:00Z",
    };
    component = render(run(account));
    const text = document.body.textContent ?? "";
    // The partition is legible as a partition: the cancelled run's in-flight
    // worker reads as cut short rather than failed, and says so where it ran.
    expect(text).toContain("Done (1)");
    expect(text).toContain("Failed (1)");
    expect(text).toContain("Cut short (1)");
    expect(text).toContain("Unsettled (1)");
    expect(text).toContain("hanging");
    expect(text).toContain("the run was cancelled");
    expect(text).toContain("/worktrees/run-1/hanging");
    // Each standing renders its own workers with its own cause, so a bucket
    // dropped from the view takes an observable line with it.
    expect(text).toContain("broken");
    expect(text).toContain("the worker exhausted its attempts");
    // A worker with no label is still named by the seq the run gave it.
    expect(text).toContain("worker 3");
    expect(text).toContain("never settled");
    // The completed worker's output survives the run that never returned.
    expect(text).toContain("the run was cancelled before returning");
    expect(text).toContain("the survey text");
  });

  it("shows each interruption the run lived through and marks workers redispatched after one", async () => {
    const account: WorkflowRunTerminalAccount = {
      ...emptyAccount({ ending: "returned" }),
      workers: {
        done: [
          {
            journal_entry_id: "entry-1",
            seq: 0,
            label: "appender",
            agent_definition_id: null,
            placement: null,
            worktree: null,
            termination: null,
            redispatch_causes: [{ cause: "after_interruption" }],
          },
          {
            journal_entry_id: "provider-replay",
            seq: 2,
            label: "retried worker",
            redispatch_causes: [{ cause: "after_provider_failure", failure: "provider unavailable" }],
          },
          {
            journal_entry_id: "entry-2",
            seq: 1,
            label: "clean",
            agent_definition_id: null,
            placement: null,
            worktree: null,
            termination: null,
            redispatch_causes: [],
          },
        ],
        failed: [],
        cut_short: [],
        unsettled: [],
      },
    };
    const interrupted = {
      ...run(account),
      interruptions: [
        { detected_at: "2026-09-02T10:02:00Z", run_state: "parked" },
        { detected_at: "2026-09-02T10:04:00Z", run_state: "running" },
      ],
    } as unknown as WorkflowRun;
    component = render(interrupted);
    const text = document.body.textContent ?? "";
    expect(text).toContain("Interruptions");
    expect(text).toContain("the gateway stopped while this run was parked");
    expect(text).toContain("the gateway stopped while this run was executing; the calls it had in flight were cut off");
    expect(text).toContain("Workers dispatched again during replay may have repeated their effects.");
    const done = Array.from(document.querySelectorAll(".standing li"));
    const appender = done.find((item) => item.textContent?.includes("appender"))!;
    expect(appender.textContent).toContain("Dispatched again after a gateway interruption");
    expect(appender.textContent).toContain("Earlier tool calls may have been applied twice");
    const retried = done.find((item) => item.textContent?.includes("retried worker"))!;
    expect(retried.textContent).toContain("Dispatched again after a provider failure (provider unavailable)");
    expect(retried.textContent).toContain("Earlier tool calls may have been applied twice");
    const clean = done.find((item) => item.textContent?.includes("clean"))!;
    expect(clean.textContent).not.toContain("Dispatched again");
  });

  it("says a run that has not ended has no account yet", async () => {
    component = render(run(null));

    expect(document.body.textContent).not.toContain("Cut short");
  });

  it.each([
    [{ ending: "returned" } satisfies WorkflowRunEnding, "Returned"],
    [
      { ending: "threw", error: "the script rejected its input" } satisfies WorkflowRunEnding,
      "Threw — the script rejected its input",
    ],
    [
      { ending: "wound_down", error: "the closing reserve was exhausted" } satisfies WorkflowRunEnding,
      "Wound down — the closing reserve was exhausted",
    ],
    [
      {
        ending: "interrupted_without_resume",
        reason: "the workflow source was unavailable",
      } satisfies WorkflowRunEnding,
      "Interrupted without resume — the workflow source was unavailable",
    ],
  ])("describes the %s ending", async (ending, expected) => {
    component = render(run(emptyAccount(ending)));
    expect(document.body.textContent).toContain(expected);
  });

  it("surfaces a failed shared-record read rather than an empty run", () => {
    component = mount(WorkflowRunView, {
      target: document.body,
      props: { detail: null, loadState: "error", errorMessage: "read failed" },
    });

    expect(document.querySelector('[role="alert"]')?.textContent).toContain("read failed");
  });
});

describe("run page completeness", () => {
  let page: MountedComponent | undefined;
  afterEach(() => { if (page) unmount(page); document.body.replaceChildren(); });

  it("shows identity, timing and the launching conversation", () => {
    page = render({ ...run(emptyAccount({ ending: "returned" }), "run-own", "three-whys"),
      dispatching_session_id: "parent-session", completed_at: "2026-09-02T10:05:00Z" });
    const header = document.querySelector(".run header")!;
    expect(header.textContent).toContain("three-whys");
    expect(header.textContent).toContain("run-own");
    expect(header.textContent).toContain(new Date("2026-09-02T10:00:00Z").toLocaleString());
    expect(header.textContent).toContain(new Date("2026-09-02T10:05:00Z").toLocaleString());
    expect(header.querySelector("a")?.getAttribute("href")).toBe("/conversations/parent-session");
  });

  it("groups workers sharing a placement once and preserves its case", () => {
    const account = emptyAccount({ ending: "returned" });
    account.workers.done = [0, 1].map((seq) => ({ journal_entry_id: `worker-${seq}`, seq,
      label: `worker ${seq}`, placement: "/Worktrees/MyRun", worktree: null, termination: null,
      redispatch_causes: [] }));
    const shared = detail(run(account));
    shared.journal = account.workers.done.map((worker, index) => ({ id: worker.journal_entry_id, result: { kind: "agent_call", output: `Worker output ${index}` } } as unknown as WorkflowRunDetailResponse["journal"][number]));
    page = mount(WorkflowRunView, { target: document.body, props: { detail: shared, loadState: "loaded", errorMessage: "" } });
    expect(document.body.textContent?.split("/Worktrees/MyRun")).toHaveLength(2);
    const placement = document.querySelector(".placement")!;
    expect(getComputedStyle(placement).textTransform).toBe("none");
    expect(placement.parentElement?.textContent).toContain("worker 0");
    expect(placement.parentElement?.textContent).toContain("worker 1");
    expect(placement.parentElement?.textContent).toContain("Worker output 0");
    expect(placement.parentElement?.textContent).toContain("Worker output 1");
  });

  it.each(["timer", "hold", "event"])("names a parked %s wait read-only", (kind) => {
    const started = "2026-09-02T10:00:00.393288230Z";
    // workflow.rs parks event waits and holds at now + 36,500 days.
    const sentinel = "2126-08-09T10:00:00.393288230Z";
    const wake = kind === "timer" ? "2026-09-03T10:00:00.393288230Z" : sentinel;
    const parked = detail({ ...run(null), state: "parked", wake_at: wake });
    parked.timer_wake_at = kind === "timer" ? wake : null;
    parked.journal = [{
      id: "wait", seq: 0n, kind: kind === "event" ? "await_event" : kind === "hold" ? "hold" : "timer",
      status: "started", started_at: started,
      request: kind === "timer" ? { ms: 86400000 } : kind === "event"
        ? { action: "await", kinds: ["review.finished"] }
        : { action: "raise", content: "Ship the findings?", verdicts: ["approve", "postpone"] },
    }];
    if (kind === "event") {
      // A worker won an earlier race, leaving its abandoned timer started.
      parked.journal.unshift({
        id: "abandoned-timer", seq: 0n, kind: "timer", status: "started",
        started_at: started, request: { ms: 30000 },
      });
    }
    if (kind === "hold") parked.holds = [{ id: "decision", run_id: "run-1", seq: 1, content: "Ship the findings?", verdicts: ["approve", "postpone"], state: "open", raised_at: started, rejections: [] }];
    page = mount(WorkflowRunView, { target: document.body, props: { detail: parked, loadState: "loaded", errorMessage: "" } });
    const awaited = document.querySelector(".awaited")!;
    expect(awaited).not.toBeNull();
    if (kind === "timer") {
      expect(awaited.textContent).toContain("Timer wakes at");
      expect(awaited.querySelector("time")?.textContent).toBe(new Date(wake).toLocaleString());
      expect(awaited.querySelector("time")?.title).toBe(wake);
    } else {
      expect(awaited.textContent).not.toContain("Timer wakes at");
      expect(awaited.querySelector("time")).toBeNull();
      expect(awaited.textContent).not.toContain(sentinel);
    }
    if (kind === "hold") {
      expect(awaited.textContent).toContain("Decision hold");
      expect(awaited.textContent).toContain("Ship the findings?");
      expect(awaited.textContent).toContain("approve, postpone");
      expect(awaited.textContent).toContain("An agent answers");
    }
    if (kind === "event") expect(awaited.textContent).toContain("Awaiting review.finished");
    expect(awaited.querySelector("button, input, select")).toBeNull();
  });

  it("keeps all thrown error lines under a neutral disclosure", () => {
    const error = "Input rejected\nThe source is missing\nTry a different source";
    page = render(run(emptyAccount({ ending: "threw", error })));
    const disclosure = document.querySelector(".ending details")!;
    expect(disclosure.querySelector("summary")?.textContent).toBe("Error details");
    expect(disclosure.querySelector("pre")?.textContent).toBe(error);
  });

  it("shows recorded and failed sources from the returned result independently of workers", () => {
    const completed = run(emptyAccount({ ending: "returned" }));
    completed.final_output = { gathered: [{ url: "https://source.invalid/good", observation_id: "observation-1" }], failed_sources: [{ url: "https://source.invalid/bad", reason: "The source refused access" }], organised: { orientation_cards: 1, note: "Two subjects indexed" } };
    page = render(completed);
    const result = document.querySelector('[aria-label="Run result"]')!;
    expect(result).not.toBeNull();
    const items = result.querySelectorAll("li");
    expect(items[0].textContent).toContain("https://source.invalid/good");
    expect(items[0].textContent).toContain("observation-1");
    expect(items[1].textContent).toContain("https://source.invalid/bad");
    expect(items[1].textContent).toContain("The source refused access");
    expect(result.textContent).toContain("organised");
    expect(result.textContent).toContain("Two subjects indexed");
  });
  it("links a terminal worker to its recorded session", () => {
    const account = emptyAccount({ ending: "returned" });
    account.workers.done = [{ journal_entry_id: "entry-session", seq: 0, label: "Completed worker", redispatch_causes: [] }];
    const recorded = detail(run(account));
    recorded.journal = [{ id: "entry-session", agent_call: { session_id: "recorded-session" } } as unknown as WorkflowRunDetailResponse["journal"][number]];
    page = mount(WorkflowRunView, { target: document.body, props: { detail: recorded, loadState: "loaded", errorMessage: "" } });
    expect(document.querySelector(".workers .worker a")?.getAttribute("href")).toBe("/conversations/recorded-session");
  });

});
