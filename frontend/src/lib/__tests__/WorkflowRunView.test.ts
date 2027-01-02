// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { writable, fromStore } from "svelte/store";
import WorkflowRunView from "../components/WorkflowRunView.svelte";
import { readableText } from "./readable-text";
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
    expect(text).toContain("This run failed and cannot resume.");
    expect(text).not.toContain("replay");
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
    account.cancellation = { source: "agent request", actor: "reviewer", session_id: "session-1", requested_at: "2026-10-15T10:00:00Z" };
    account.workers.cut_short.push({ journal_entry_id: "cut-short", seq: 1, label: "worker", agent_definition_id: null, placement: null, worktree: null,
      redispatch_causes: [],
      termination: { termination: "cut_short", cause: "run_cancelled", detail: "WorkflowCancelledError: run cancelled" } });
    component = render(run(account));
    expect(getComputedStyle(document.querySelector(".detail")!).textTransform).toBe("none");
    const text = document.querySelector(".ending")?.textContent;
    expect(text).toContain("Cancelled by agent reviewer");
    expect(text).toContain(new Date("2026-10-15T10:00:00Z").toLocaleString());
    expect(document.querySelector(".ending time")?.getAttribute("datetime")).toBe("2026-10-15T10:00:00Z");
    expect(document.querySelector('.ending a[href="/conversations/session-1"]')?.textContent).toBe("its session");
  });

  // Each cancellation as the gateway records it: `cancel_run`, a topic's
  // deletion (`stop_workflow_runs`) and a child stopped with its parent.
  it.each([
    [{ source: "API request", actor: null, session_id: null },
      "Cancelled by a person, from the web UI or another client signed in as them at "],
    [{ source: "topic deletion", actor: null, session_id: null }, "Cancelled when a person asked to delete its topic at "],
    [{ source: "topic deletion", actor: "tidier", session_id: "session-1" },
      "Cancelled when agent tidier asked to delete its topic at "],
    [{ source: "parent run cancelled", actor: null, session_id: null },
      "Cancelled because its parent run had ended or been stopped at "],
  ])("says what asked for a cancellation and no more than its record holds: %j", (cancellation, words) => {
    const account = emptyAccount({ ending: "cancelled" });
    account.cancellation = { ...cancellation, requested_at: "2026-10-15T10:00:00Z" };
    component = render(run(account));
    const text = document.querySelector(".ending p:not(.ending-line)")?.textContent?.replace(/\s+/g, " ").trim();
    expect(text?.startsWith(words)).toBe(true);
    // The page is read while the topic stands and the parent may have finished.
    expect(text).not.toContain("was deleted");
    expect(text).not.toContain("was cancelled");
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

  it.each(["still going", "ended"])("keeps a reply that may repeat a private exchange folded until it is opened (run %s)", (standing) => {
    const reply = (id: string, output: string, private_exchange?: "reply_may_repeat") => ({
      id, seq: 1, kind: "agent_call", status: "completed", label: id, private_exchange,
      request: {}, result: { kind: "agent_call", output }, agent_call: { session_id: `session-${id}` },
    });
    const worker = (id: string) => ({ journal_entry_id: id, seq: 1, label: id, redispatch_causes: [] });
    const account: WorkflowRunTerminalAccount = {
      ...emptyAccount({ ending: "cancelled" }),
      workers: { done: [worker("writer"), worker("printer")], failed: [], cut_short: [], unsettled: [] },
      partial_results: { reason: "cancelled", results: [
        { journal_entry_id: "writer", seq: 1, label: "writer", output: "The price is a secret", private_exchange: "reply_may_repeat" },
        { journal_entry_id: "printer", seq: 1, label: "printer", output: "Plates ready" },
      ] },
    };
    component = mount(WorkflowRunView, { target: document.body, props: {
      detail: {
        ...detail(run(standing === "ended" ? account : null)),
        journal: [reply("writer", "The price is a secret", "reply_may_repeat"), reply("printer", "Plates ready")],
      } as unknown as WorkflowRunDetailResponse,
      loadState: "loaded", errorMessage: "",
    } });
    const readable = (text: string) => readableText().split(text).length - 1;
    const places = standing === "ended" ? 2 : 1;
    expect(readable("Plates ready")).toBe(places);
    expect(readable("The price is a secret")).toBe(0);
    const controls = [...document.querySelectorAll<HTMLElement>("button, summary, [role=button]")]
      .filter((control) => control.textContent?.trim() === "Show the reply");
    expect(controls).toHaveLength(places);
    controls.forEach((control, opened) => {
      flushSync(() => control.click());
      expect(readable("The price is a secret")).toBe(opened + 1);
    });
  });

  it("folds a reply it couldn't check, without saying that there were private messages", () => {
    const account: WorkflowRunTerminalAccount = {
      ...emptyAccount({ ending: "cancelled" }),
      partial_results: { reason: "cancelled", results: [
        { journal_entry_id: "writer", seq: 1, label: "writer", output: "Plates ready", private_exchange: "reply_unchecked" },
      ] },
    };
    component = mount(WorkflowRunView, { target: document.body, props: {
      detail: detail(run(account)), loadState: "loaded", errorMessage: "",
    } });
    expect(readableText()).toContain("couldn’t check");
    expect(readableText()).not.toContain("Plates ready");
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
    shared.journal = account.workers.done.map((worker, index) => ({ id: worker.journal_entry_id, result: { kind: "agent_call", output: `Worker output ${index}`, served_model: `model-${index}` } } as unknown as WorkflowRunDetailResponse["journal"][number]));
    page = mount(WorkflowRunView, { target: document.body, props: { detail: shared, loadState: "loaded", errorMessage: "" } });
    expect(document.body.textContent?.split("/Worktrees/MyRun")).toHaveLength(2);
    const placement = document.querySelector(".placement")!;
    expect(getComputedStyle(placement).textTransform).toBe("none");
    expect(placement.parentElement?.textContent).toContain("worker 0");
    expect(placement.parentElement?.textContent).toContain("Model: model-0");
    expect(placement.parentElement?.textContent).toContain("worker 1");
    expect(placement.parentElement?.textContent).toContain("Worker output 0");
    expect(placement.parentElement?.textContent).toContain("Worker output 1");
  });

  it.each(["timer", "hold", "event"])("names what a parked run waits for: %s", (kind) => {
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
    if (kind === "hold") parked.holds = [{ id: "decision", run_id: "run-1", journal_entry_id: "wait", seq: 1, content: "Ship the findings?", verdicts: ["approve", "postpone"], state: "open", raised_at: started, rejections: [] }];
    page = mount(WorkflowRunView, { target: document.body, props: { detail: parked, loadState: "loaded", errorMessage: "" } });
    if (kind === "hold") {
      // A decision is answered in its own section, so nothing is left to
      // list among the waits.
      expect(document.querySelector(".awaited")).toBeNull();
      const decision = document.querySelector(".decisions .decision")!;
      expect(decision.textContent).toContain("Ship the findings?");
      expect([...decision.querySelectorAll(".verdicts button")].map((button) => button.textContent?.trim()))
        .toEqual(["approve", "postpone"]);
      expect(decision.textContent).not.toContain("An agent answers");
      return;
    }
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

describe("a run's decisions", () => {
  let page: MountedComponent | undefined;
  afterEach(() => {
    if (page) unmount(page);
    page = undefined;
    document.body.replaceChildren();
    vi.unstubAllGlobals();
  });

  const raised = "2026-09-02T10:00:00Z";
  type Journal = WorkflowRunDetailResponse["journal"];

  function parkedOnHold(): WorkflowRunDetailResponse {
    const parked = detail({ ...run(null), state: "parked" });
    parked.holds = [{
      id: "hold-1", run_id: "run-1", journal_entry_id: "raise-1", seq: 1, content: "Ship the **findings**?",
      verdicts: ["approve", "postpone"], state: "open", raised_at: raised, rejections: [],
    }];
    return parked;
  }

  /** The script's own question, posted as an event with a nonce to echo. */
  function asked(nonce: string, options = ["land", "park"], content: unknown = "Land the change?", stage = "verify"): Journal[number] {
    return {
      id: `asked-${nonce}`, seq: 1n, kind: "event", status: "completed", request: {}, started_at: raised,
      completed_at: raised,
      result: {
        kind: "event", seq: 1n, event_kind: "decision.needed",
        payload: { stage, nonce, content, options },
        source: { surface: "script" },
      },
    } as unknown as Journal[number];
  }

  function taken(nonce: string, verdict: string, note?: string): Journal[number] {
    return {
      id: `taken-${nonce}`, seq: 2n, kind: "await_event", status: "completed", request: {}, started_at: raised,
      completed_at: "2026-09-02T10:07:00Z",
      result: {
        kind: "await_event", seq: 2n, event_kind: "decision.answer",
        payload: { nonce, verdict, ...(note === undefined ? {} : { note }) },
        source: { surface: "agent", agent_id: "lead" },
      },
    } as unknown as Journal[number];
  }

  function show(shown: WorkflowRunDetailResponse) {
    const updates = writable(shown);
    const current = fromStore(updates);
    page = mount(WorkflowRunView, { target: document.body, props: {
      get detail() { return current.current; }, loadState: "loaded", errorMessage: "",
    } });
    return updates;
  }

  function verdictButton(label: string): HTMLButtonElement {
    return [...document.querySelectorAll<HTMLButtonElement>(".verdicts button")]
      .find((button) => button.textContent?.trim() === label)!;
  }

  it("answers a hold with the verdict chosen and the note written, then shows what was answered", async () => {
    const fetch = vi.fn().mockResolvedValue(new Response("{}", { status: 200 }));
    vi.stubGlobal("fetch", fetch);
    const updates = show(parkedOnHold());

    // The question is drawn as the Markdown it is.
    expect(document.querySelector(".decision .question strong")?.textContent).toBe("findings");
    const note = document.querySelector<HTMLTextAreaElement>(".decision textarea")!;
    expect(document.querySelector(`label[for="${note.id}"]`)?.textContent).toBe("Note (optional)");
    note.value = "  after the changelog  ";
    note.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync(() => verdictButton("approve").click());

    await vi.waitFor(() => expect(fetch).toHaveBeenCalledWith("/api/workflow-runs/run-1/holds", {
      method: "POST",
      headers: { "x-swage-page-request": "1", "Content-Type": "application/json" },
      body: JSON.stringify({ hold_id: "hold-1", verdict: "approve", note: "after the changelog" }),
    }));

    const answered = parkedOnHold();
    answered.run = { ...answered.run, state: "running" };
    answered.holds = [{
      ...answered.holds[0], state: "answered", verdict: "approve", note: "after the changelog",
      answered_by: { surface: "operator" }, answered_at: "2026-09-02T10:06:00Z",
    }];
    flushSync(() => { updates.set(answered); });
    const record = document.querySelector(".decision")!;
    expect(record.querySelector(".answered")?.textContent?.replace(/\s+/g, " ")).toContain("Answered approve by a person at");
    expect(record.querySelector(".note")?.textContent).toContain("after the changelog");
    expect(record.querySelector("button, textarea")).toBeNull();
  });

  it("sends no note where none was written", async () => {
    const fetch = vi.fn().mockResolvedValue(new Response("{}", { status: 200 }));
    vi.stubGlobal("fetch", fetch);
    show(parkedOnHold());
    flushSync(() => verdictButton("postpone").click());
    await vi.waitFor(() => expect(fetch).toHaveBeenCalled());
    expect(JSON.parse(fetch.mock.calls[0][1].body)).toEqual({ hold_id: "hold-1", verdict: "postpone" });
  });

  it("says why an answer did not go through and leaves the question open", async () => {
    const refusal = { code: "conflict", message: "workflow run run-1 is already cancelled" };
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response(JSON.stringify(refusal), {
      status: 409, headers: { "Content-Type": "application/json" },
    })));
    show(parkedOnHold());
    flushSync(() => verdictButton("approve").click());
    await vi.waitFor(() => expect(document.querySelector('.decision [role="alert"]')?.textContent).toContain(refusal.message));
    expect(verdictButton("approve").disabled).toBe(false);
  });

  it.each([
    { admission: "ok", restatement: "Update the engine", approach: "Follow the dispatcher", disputes: "Scope unclear" },
    { restatement: "Update the guide", approach: "Check every example", disputes: "Missing chapter" },
    { admission: "refused", restatement: "Cover the editor", journeys: ["Open a draft", "Save changes"], disputes: "No editor" },
  ])("shows the full restatement before offering the decision for $restatement", (content) => {
    const parked = detail({ ...run(null), state: "parked" });
    parked.journal = [asked("restate-1", ["accept", "correct", "kill"], content, "restate")];
    show(parked);
    const question = document.querySelector(".decision .question")!;
    for (const [field, value] of Object.entries(content)) {
      expect(question.textContent).toContain(field);
      for (const item of [value].flat()) expect(question.textContent).toContain(item);
    }
    expect(verdictButton("accept").disabled).toBe(false);
  });

  it("renders the evidence and round history of a structured question", () => {
    const parked = detail({ ...run(null), state: "parked" });
    parked.journal = [asked("check-2", ["accept", "correct"], {
      findings: [{ finding: "Lost note", severity: "severe", evidence: "Read the record" }],
      autonomous_rounds: [{ fixed: "Restored the page", blocked: ["Storage"] }],
      examined: "Persistence", complete: false, rounds: 3,
    })];
    show(parked);
    const text = document.querySelector(".decision .question")!.textContent;
    for (const part of ["Lost note", "severe", "Read the record", "Restored the page", "Storage", "Persistence", "false", "3"]) {
      expect(text).toContain(part);
    }
  });

  function triage(rounds: string, stage = "triage") {
    const parked = detail({ ...run(null), state: "parked" });
    parked.journal = [asked("triage-2", ["land", "fix", "park"], {
      examined: "Reviewed the change", fix_rounds_used: rounds,
      findings: [
        { finding: "Missing heading", severity: "minor", evidence: "Two sections" },
        { finding: "Missing verdict", severity: "severe", evidence: "No answer" },
      ],
    }, stage)];
    return parked;
  }

  function selectAction(index: number, action: string) {
    const select = document.querySelectorAll<HTMLSelectElement>(".finding select")[index];
    select.value = action;
    flushSync(() => select.dispatchEvent(new Event("change", { bubbles: true })));
  }

  function findingNote(index: number, value: string) {
    const field = document.querySelectorAll(".finding")[index].querySelector("textarea")!;
    field.value = value;
    flushSync(() => field.dispatchEvent(new Event("input", { bubbles: true })));
  }

  it("sends unique findings by original index and keeps the notes with the chosen actions", async () => {
    const fetch = vi.fn().mockResolvedValue(new Response("{}", { status: 200 }));
    vi.stubGlobal("fetch", fetch);
    show(triage("1 of 5", "triage1"));
    expect(verdictButton("land").disabled).toBe(true);
    expect(verdictButton("fix").disabled).toBe(true);
    selectAction(1, "accept-with-note");
    findingNote(1, "   ");
    expect(verdictButton("land").disabled).toBe(true);
    findingNote(1, "  Found the answer  ");
    expect(verdictButton("land").disabled).toBe(false);
    selectAction(0, "fix");
    expect(verdictButton("land").disabled).toBe(true);
    expect(verdictButton("fix").disabled).toBe(false);
    findingNote(0, "Fix both titles");
    flushSync(() => verdictButton("fix").click());
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledOnce());
    expect(JSON.parse(fetch.mock.calls[0][1].body)).toEqual({
      kind: "decision.answer",
      payload: { nonce: "triage-2", verdict: "fix", dispositions: [
        { finding: 0, disposition: "fix", note: "Fix both titles" },
        { finding: 1, disposition: "accept-with-note", note: "Found the answer" },
      ] },
    });
  });

  it("allows parking a contract question and prevents a repair beyond the round limit", async () => {
    const fetch = vi.fn().mockResolvedValue(new Response("{}", { status: 200 }));
    vi.stubGlobal("fetch", fetch);
    show(triage("5 of 5", "triage5"));
    expect(document.querySelector<HTMLOptionElement>(".finding option[value=fix]")!.disabled).toBe(true);
    selectAction(1, "contract-question");
    expect(verdictButton("land").disabled).toBe(true);
    expect(verdictButton("fix").disabled).toBe(true);
    flushSync(() => verdictButton("park").click());
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledOnce());
    expect(JSON.parse(fetch.mock.calls[0][1].body).payload).toEqual({
      nonce: "triage-2", verdict: "park", dispositions: [{ finding: 1, disposition: "contract-question" }],
    });
  });

  it("shows a recorded agent disposition by index while a fresh decision waits", () => {
    const parked = triage("1 of 5");
    const event = taken("triage-2", "fix");
    if (event.result?.kind !== "await_event") throw new Error("missing answer");
    event.result.payload = { nonce: "triage-2", verdict: "fix",
      dispositions: [{ finding: 1, disposition: "fix", note: "Keep the verdict" }] };
    parked.journal.push(event, asked("triage-3", ["land", "fix", "park"], {
      findings: [{ finding: "Short label", severity: "moderate" }],
    }, "triage2"));
    show(parked);
    const [fresh, recorded] = document.querySelectorAll(".decision");
    expect(fresh.querySelector("select")?.value).toBe("");
    expect(verdictButton("land").disabled).toBe(false);
    expect(recorded.querySelector("select")).toBeNull();
    const findings = recorded.querySelectorAll(".finding");
    expect(findings[0].querySelector(".note")).toBeNull();
    expect(findings[1].querySelector(".note")?.textContent).toContain("Keep the verdict");
    expect(findings[1].querySelector(".answered")?.textContent).toBe("Fix");
  });

  it("shows no choice the run never received once it ends with the question open", () => {
    const parked = triage("1 of 5");
    const updates = show(parked);
    selectAction(1, "accept-with-note");
    findingNote(1, "Never sent");
    flushSync(() => { updates.set({ ...parked, run: { ...parked.run, state: "cancelled" } }); });
    const closed = document.querySelector(".decision")!;
    expect(closed.textContent).toContain("The run ended before this was answered.");
    expect(closed.querySelector("select")).toBeNull();
    expect(closed.querySelector(".question")?.textContent).not.toContain("Never sent");
    expect(closed.querySelector('[role="status"]')?.textContent).toContain("was not sent");
    expect(closed.querySelector(".finding .answered")).toBeNull();
  });

  it("answers a question a script posted as an event by echoing its nonce", async () => {
    const fetch = vi.fn().mockResolvedValue(new Response(
      JSON.stringify({ event: { seq: 2 }, wake_provisioned: true }), { status: 200 },
    ));
    vi.stubGlobal("fetch", fetch);
    const parked = detail({ ...run(null), state: "parked" });
    parked.journal = [asked("verify-1")];
    const updates = show(parked);

    const decision = document.querySelector(".decision")!;
    expect(decision.querySelector("h4")?.textContent).toBe("verify");
    expect(decision.textContent).toContain("Land the change?");
    flushSync(() => verdictButton("land").click());
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledWith("/api/workflow-runs/run-1/events", {
      method: "POST",
      headers: { "x-swage-page-request": "1", "Content-Type": "application/json" },
      body: JSON.stringify({ kind: "decision.answer", payload: { nonce: "verify-1", verdict: "land" } }),
    }));
    // Until the script reads its events the record still shows the question
    // open, so the page says the answer is on its way and asks nothing more.
    await vi.waitFor(() => expect(document.querySelector('.decision [role="status"]')?.textContent).toContain("Sent land"));
    expect(document.querySelector(".verdicts")).toBeNull();

    const read = detail({ ...run(null), state: "running" });
    read.journal = [asked("verify-1"), taken("verify-1", "land", "tests are green")];
    flushSync(() => { updates.set(read); });
    const record = document.querySelector(".decision")!;
    expect(record.querySelector(".answered")?.textContent?.replace(/\s+/g, " ")).toContain("Answered land by agent lead at");
    expect(record.querySelector(".note")?.textContent).toContain("tests are green");
  });

  function write(text: string) {
    const note = document.querySelector<HTMLTextAreaElement>(".decision textarea")!;
    note.value = text;
    flushSync(() => note.dispatchEvent(new Event("input", { bubbles: true })));
  }

  function answeredByAnAgent(): WorkflowRunDetailResponse {
    const answered = parkedOnHold();
    answered.holds = [{
      ...answered.holds[0], state: "answered", verdict: "postpone",
      answered_by: { surface: "agent", agent_id: "lead" }, answered_at: "2026-09-02T10:06:00Z",
    }];
    return answered;
  }

  function told(): string {
    return document.querySelector('.decision [role="status"]')?.textContent?.replace(/\s+/g, " ") ?? "";
  }

  it("keeps a half-written note and says it was not sent when somebody else answers first", () => {
    const updates = show(parkedOnHold());
    write("wait for the changelog");
    flushSync(() => { updates.set(answeredByAnAgent()); });

    expect(document.querySelector(".decision .answered")?.textContent).toContain("Answered postpone");
    expect(told()).toContain("was not sent");
    expect(told()).toContain("wait for the changelog");

    flushSync(() => document.querySelector<HTMLButtonElement>('.decision [role="status"] button')!.click());
    expect(told()).toBe("");
    expect(document.querySelector(".decision")?.textContent).not.toContain("wait for the changelog");
  });

  it("keeps a half-written note when the run ends without an answer", () => {
    const updates = show(parkedOnHold());
    write("wait for the changelog");
    const ended = detail({ ...run(emptyAccount({ ending: "cancelled" })), state: "cancelled" });
    ended.holds = [{ ...parkedOnHold().holds[0], state: "closed" }];
    flushSync(() => { updates.set(ended); });
    expect(told()).toContain("was not sent");
    expect(told()).toContain("wait for the changelog");
  });

  it("says nothing of the kind where nothing was written", () => {
    const updates = show(parkedOnHold());
    flushSync(() => { updates.set(answeredByAnAgent()); });
    expect(told()).toBe("");
  });

  it("tells a person whose press came too late that it did not count", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response(
      JSON.stringify({ code: "conflict", message: "This question was already answered." }),
      { status: 409, headers: { "Content-Type": "application/json" } },
    )));
    const updates = show(parkedOnHold());
    flushSync(() => verdictButton("approve").click());
    await vi.waitFor(() => expect(document.querySelector('.decision [role="alert"]')).not.toBeNull());
    flushSync(() => { updates.set(answeredByAnAgent()); });
    expect(told()).toContain("Your answer, approve, did not count");
  });

  it.each([
    { mine: 2, counted: true },
    { mine: 3, counted: false },
  ])("says whether the event it sent is the one the script took (event $mine)", async ({ mine, counted }) => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response(
      JSON.stringify({ event: { seq: mine }, wake_provisioned: true }), { status: 200 },
    )));
    const parked = detail({ ...run(null), state: "parked" });
    parked.journal = [asked("verify-1")];
    const updates = show(parked);
    flushSync(() => verdictButton("land").click());
    await vi.waitFor(() => expect(told()).toContain("Sent land"));

    const read = detail({ ...run(null), state: "running" });
    read.journal = [asked("verify-1"), taken("verify-1", "park")];
    flushSync(() => { updates.set(read); });
    if (counted) expect(told()).toBe("");
    else expect(told()).toContain("Your answer, land, did not count");
  });

  function answeredByAPerson(note?: string): WorkflowRunDetailResponse {
    const answered = parkedOnHold();
    answered.run = { ...answered.run, state: "running" };
    answered.holds = [{
      ...answered.holds[0], state: "answered", verdict: "approve", note,
      answered_by: { surface: "operator" }, answered_at: "2026-09-02T10:06:00Z",
    }];
    return answered;
  }

  function alerted(): string {
    return document.querySelector('.decision [role="alert"]')?.textContent?.replace(/\s+/g, " ") ?? "";
  }

  const gatewayFault = () => new Response(
    JSON.stringify({ code: "internal_error", message: "database is locked" }),
    { status: 500, headers: { "Content-Type": "application/json" } },
  );

  it("does not call an answer refused, or uncounted, that the gateway took before it failed", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(gatewayFault()));
    const updates = show(parkedOnHold());
    write("after the changelog");
    flushSync(() => verdictButton("approve").click());
    // The gateway said what went wrong, and the page that it cannot tell
    // from that whether the answer was taken.
    await vi.waitFor(() => expect(alerted()).toContain("database is locked"));
    expect(alerted()).not.toBe("database is locked");

    flushSync(() => { updates.set(answeredByAPerson("after the changelog")); });
    expect(document.querySelector(".decision .answered")?.textContent).toContain("Answered approve");
    expect(told()).toBe("");
  });

  it("goes on counting an answer whose reply was lost when a second press is refused as late", async () => {
    vi.stubGlobal("fetch", vi.fn()
      .mockRejectedValueOnce(new TypeError("Failed to fetch"))
      .mockResolvedValueOnce(new Response(
        JSON.stringify({ code: "conflict", message: "This question was already answered, with approve." }),
        { status: 409, headers: { "Content-Type": "application/json" } },
      )));
    const updates = show(parkedOnHold());
    flushSync(() => verdictButton("approve").click());
    await vi.waitFor(() => expect(alerted()).not.toBe(""));
    flushSync(() => verdictButton("approve").click());
    await vi.waitFor(() => expect(alerted()).toContain("already answered"));

    flushSync(() => { updates.set(answeredByAPerson()); });
    expect(told()).toBe("");
  });

  it("keeps a different second verdict visible when the first counted despite a lost reply", async () => {
    vi.stubGlobal("fetch", vi.fn().mockRejectedValue(new TypeError("Failed to fetch")));
    const updates = show(parkedOnHold());
    flushSync(() => verdictButton("approve").click());
    await vi.waitFor(() => expect(alerted()).not.toBe(""));
    flushSync(() => verdictButton("postpone").click());
    await vi.waitFor(() => expect(alerted()).not.toBe(""));

    flushSync(() => updates.set(answeredByAPerson()));
    expect(document.querySelector(".decision .answered")?.textContent).toContain("Answered approve");
    expect(told()).toContain("postpone");
    expect(told()).toContain("did not count");
  });

  it("keeps what was written after an answer whose reply was lost, when that answer is the one taken", async () => {
    vi.stubGlobal("fetch", vi.fn().mockRejectedValue(new TypeError("Failed to fetch")));
    const updates = show(parkedOnHold());
    write("first thoughts");
    flushSync(() => verdictButton("approve").click());
    await vi.waitFor(() => expect(alerted()).not.toBe(""));
    write("first thoughts, and the migration needs a second look");

    flushSync(() => { updates.set(answeredByAPerson("first thoughts")); });
    expect(told()).toContain("the migration needs a second look");
    expect(told()).not.toContain("did not count");
    flushSync(() => document.querySelector<HTMLButtonElement>('.decision [role="status"] button')!.click());
    expect(told()).toBe("");
  });

  it("keeps the finding notes of a lost answer when another person's, alike but for them, is taken", async () => {
    vi.stubGlobal("fetch", vi.fn().mockRejectedValue(new TypeError("Failed to fetch")));
    const parked = triage("1 of 5");
    const updates = show(parked);
    selectAction(1, "accept-with-note");
    findingNote(1, "The verdict is in the summary");
    flushSync(() => verdictButton("land").click());
    await vi.waitFor(() => expect(alerted()).not.toBe(""));

    const theirs = taken("triage-2", "land");
    if (theirs.result?.kind !== "await_event") throw new Error("missing answer");
    theirs.result.source = { surface: "operator" };
    theirs.result.payload = { nonce: "triage-2", verdict: "land",
      dispositions: [{ finding: 1, disposition: "accept-with-note", note: "Agreed on the call" }] };
    const read = { ...parked, run: { ...parked.run, state: "running" as const }, journal: [...parked.journal, theirs] };
    flushSync(() => { updates.set(read); });

    expect(document.querySelector(".decision .finding .note")?.textContent).toContain("Agreed on the call");
    expect(told()).toContain("The verdict is in the summary");
  });

  it("says nothing was left behind where the lost answer taken is the whole of what was written", async () => {
    vi.stubGlobal("fetch", vi.fn().mockRejectedValue(new TypeError("Failed to fetch")));
    const parked = triage("1 of 5");
    const updates = show(parked);
    selectAction(1, "accept-with-note");
    findingNote(1, "The verdict is in the summary");
    flushSync(() => verdictButton("land").click());
    await vi.waitFor(() => expect(alerted()).not.toBe(""));

    const mine = taken("triage-2", "land");
    if (mine.result?.kind !== "await_event") throw new Error("missing answer");
    mine.result.source = { surface: "operator" };
    mine.result.payload = { nonce: "triage-2", verdict: "land",
      dispositions: [{ finding: 1, disposition: "accept-with-note", note: "The verdict is in the summary" }] };
    flushSync(() => { updates.set({ ...parked, run: { ...parked.run, state: "running" }, journal: [...parked.journal, mine] }); });
    expect(told()).toBe("");
  });

  it("takes no answer for an event question once the run has ended, or from another poster", () => {
    const ended = detail({ ...run(emptyAccount({ ending: "cancelled" })), state: "cancelled" });
    const forged = asked("verify-9");
    (forged.result as unknown as { source: { surface: string } }).source.surface = "agent";
    ended.journal = [asked("verify-1"), forged];
    show(ended);
    const shown = document.querySelectorAll(".decision");
    expect(shown).toHaveLength(1);
    expect(shown[0].textContent).toContain("The run ended before this was answered.");
    expect(document.querySelector(".verdicts")).toBeNull();
  });

  it("shows an answer the decision refused beside it", () => {
    const parked = parkedOnHold();
    parked.holds[0].rejections = [{
      id: "refusal-1", attempted_verdict: "maybe", feedback: "not accepted",
      source: { surface: "agent", agent_id: "decider" }, rejected_at: "2026-09-02T10:03:00Z",
    }];
    show(parked);
    expect(document.querySelector(".decision")?.textContent?.replace(/\s+/g, " "))
      .toContain("An answer of maybe from agent decider at");
  });
});

describe("what a run's workers found", () => {
  let page: MountedComponent | undefined;
  afterEach(() => { if (page) unmount(page); page = undefined; document.body.replaceChildren(); });

  it("draws a worker's answer as the Markdown it is", () => {
    const account = emptyAccount({ ending: "returned" });
    account.workers.done = [{ journal_entry_id: "entry-1", seq: 0, label: "reviewer", redispatch_causes: [] }];
    const returned = detail(run(account));
    returned.journal = [{
      id: "entry-1", result: { kind: "agent_call", output: "## Findings\n\n- the **first** one\n- a second" },
    } as unknown as WorkflowRunDetailResponse["journal"][number]];
    page = mount(WorkflowRunView, { target: document.body, props: { detail: returned, loadState: "loaded", errorMessage: "" } });
    const output = document.querySelector(".workers .output")!;
    expect(output.querySelector("h2")?.textContent).toBe("Findings");
    expect(output.querySelectorAll("li")).toHaveLength(2);
    expect(output.querySelector("strong")?.textContent).toBe("first");
    expect(output.textContent).not.toContain("**");
  });

  it("opens a session a worker's answer links to, as the conversation does", () => {
    const child = "0f9e6b9a-3c58-4f7e-9d7a-5a8c1c2f4b10";
    const account = emptyAccount({ ending: "returned" });
    account.workers.done = [{ journal_entry_id: "entry-1", seq: 0, label: "reviewer", redispatch_causes: [] }];
    const returned = detail(run(account));
    returned.journal = [{
      id: "entry-1", result: { kind: "agent_call", output: `The rest is with [the fixer](swage://session/${child}).` },
    } as unknown as WorkflowRunDetailResponse["journal"][number]];
    const onNavigate = vi.fn();
    page = mount(WorkflowRunView, { target: document.body, props: { detail: returned, loadState: "loaded", errorMessage: "", onNavigate } });
    flushSync();
    const link = document.querySelector<HTMLAnchorElement>(".workers .output a")!;
    expect(link.getAttribute("href")).toBe(`/conversations/${child}`);
    link.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, button: 0 }));
    expect(onNavigate).toHaveBeenCalledExactlyOnceWith(`/conversations/${child}`);
  });

  it("keeps a structured answer as the data it is", () => {
    const account = emptyAccount({ ending: "returned" });
    account.workers.done = [{ journal_entry_id: "entry-1", seq: 0, label: "reviewer", redispatch_causes: [] }];
    const returned = detail(run(account));
    returned.journal = [{
      id: "entry-1", result: { kind: "agent_call", output: { verdict: "pass" } },
    } as unknown as WorkflowRunDetailResponse["journal"][number]];
    page = mount(WorkflowRunView, { target: document.body, props: { detail: returned, loadState: "loaded", errorMessage: "" } });
    expect(document.querySelector(".workers .output")?.textContent).toBe('{"verdict":"pass"}');
  });
});

describe("a run that is still going", () => {
  let page: MountedComponent | undefined;
  afterEach(() => { if (page) unmount(page); page = undefined; document.body.replaceChildren(); });

  type Entry = WorkflowRunDetailResponse["journal"][number];
  const worker = (id: string, label: string | null, more: Record<string, unknown>) => ({
    id, seq: 1n, kind: "agent_call", label, request: {}, started_at: "2026-09-02T10:00:00Z",
    agent_call: { session_id: `session-${id}` }, ...more,
  }) as unknown as Entry;

  function waitingOnADecision(): WorkflowRunDetailResponse {
    const parked = detail({ ...run(null), state: "parked" });
    parked.journal = [
      worker("entry-1", "reviewer", {
        status: "completed",
        result: { kind: "agent_call", output: "## Findings\n\n- the **first** one", served_model: "sonnet" },
      }),
      worker("entry-2", "fixer", { status: "started" }),
      worker("entry-3", null, { status: "failed", error_message: "The model refused." }),
    ];
    // The question names the work and leaves out what the worker wrote.
    parked.holds = [{
      id: "hold-1", run_id: "run-1", journal_entry_id: "raise-1", seq: 1, content: "Ship what the reviewer found?",
      verdicts: ["approve", "postpone"], state: "open", raised_at: "2026-09-02T10:01:00Z", rejections: [],
    }];
    return parked;
  }

  it("shows what a finished worker returned while the person decides", () => {
    page = mount(WorkflowRunView, { target: document.body, props: { detail: waitingOnADecision(), loadState: "loaded", errorMessage: "" } });
    const workers = document.querySelector(".workers")!;
    const [done, working, failed] = workers.querySelectorAll(":scope > ul > li");
    expect(done.querySelector(".worker a")?.textContent).toBe("reviewer");
    expect(done.querySelector(".worker a")?.getAttribute("href")).toBe("/conversations/session-entry-1");
    expect(done.querySelector(".output h2")?.textContent).toBe("Findings");
    expect(done.querySelector(".output strong")?.textContent).toBe("first");
    expect(done.textContent).toContain("sonnet");
    // One still at work has returned nothing, and says so.
    expect(working.textContent).toContain("fixer");
    expect(working.querySelector(".output")).toBeNull();
    expect(working.textContent).toContain("still working");
    expect(failed.textContent).toContain("The model refused.");
    // The decision stays above the work it is about.
    expect(document.querySelector(".decisions")!.compareDocumentPosition(workers) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  it("distinguishes interrupted work from a call refused before dispatch", () => {
    const interrupted = waitingOnADecision();
    interrupted.run.state = "interrupted";
    interrupted.journal.push(worker("refused", "never started", { status: "failed", agent_call: null }));
    page = mount(WorkflowRunView, { target: document.body, props: { detail: interrupted, loadState: "loaded", errorMessage: "" } });
    const workers = document.querySelector(".workers")!.textContent;
    expect(workers).toContain("interrupted");
    expect(workers).not.toContain("still working");
    expect(workers).not.toContain("never started");
  });

  it("lists no workers where the run has dispatched none", () => {
    page = mount(WorkflowRunView, { target: document.body, props: { detail: detail(run(null)), loadState: "loaded", errorMessage: "" } });
    expect(document.querySelector(".workers")).toBeNull();
  });
});

describe("a run the gateway stopped under", () => {
  let page: MountedComponent | undefined;
  afterEach(() => {
    if (page) unmount(page);
    page = undefined;
    document.body.replaceChildren();
    vi.unstubAllGlobals();
  });

  it.each(["parked", "interrupted"] as const)("offers no way to resume or cancel a %s run without its script", (state) => {
    page = render({ ...run(emptyAccount({ ending: "interrupted_without_resume", reason: "Missing script" })), state });
    expect(document.querySelector("header button")).toBeNull();
    expect(document.body.textContent).toContain("Missing script");
  });

  it("lets the person try again after a later wake fails without a gateway restart", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response("{}", { status: 200 })));
    const interrupted = detail({ ...run(null), state: "interrupted" });
    const shown = writable(interrupted);
    const current = fromStore(shown);
    page = mount(WorkflowRunView, { target: document.body, props: {
      get detail() { return current.current; }, loadState: "loaded", errorMessage: "",
    } });
    const buttons = () => Array.from(document.querySelectorAll<HTMLButtonElement>("header button"));
    flushSync(() => buttons().find((button) => button.textContent === "Resume run")!.click());
    await vi.waitFor(() => expect(buttons().every((button) => button.disabled)).toBe(true));
    flushSync(() => shown.set(detail(run(null))));
    flushSync(() => shown.set(interrupted));
    expect(buttons().filter((button) => !button.disabled)).toHaveLength(2);
  });

  it("is resumed from its page", async () => {
    const fetch = vi.fn().mockResolvedValue(new Response("{}", { status: 200 }));
    vi.stubGlobal("fetch", fetch);
    page = render({ ...run(null), state: "interrupted" });
    const resume = Array.from(document.querySelectorAll<HTMLButtonElement>("header button"))
      .find((button) => button.textContent === "Resume run")!;
    flushSync(() => resume.click());
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledWith("/api/workflow-runs/run-1/resume", {
      method: "POST", headers: { "x-swage-page-request": "1" },
    }));
    await vi.waitFor(() => expect(resume.disabled).toBe(true));
  });

  it("can be cancelled from its page, for a person who does not want it resumed", async () => {
    const fetch = vi.fn().mockResolvedValue(new Response("{}", { status: 200 }));
    vi.stubGlobal("fetch", fetch);
    page = render({ ...run(null), state: "interrupted" });
    const button = (name: string) => Array.from(document.querySelectorAll<HTMLButtonElement>("header button"))
      .find((each) => each.textContent === name);
    flushSync(() => button("Cancel run")!.click());
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledWith("/api/workflow-runs/run-1/cancel", expect.objectContaining({ method: "POST" })));
    // The two answers to one question are not both given.
    expect(button("Cancelling…")?.disabled).toBe(true);
    expect(button("Resume run")?.disabled).toBe(true);
  });

  it("can be cancelled or resumed again where the gateway stops under it a second time", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response("{}", { status: 200 })));
    const interrupted = (times: number): WorkflowRunDetailResponse => detail({
      ...run(null),
      state: "interrupted",
      interruptions: Array.from({ length: times }, () => ({ detected_at: "2026-09-02T10:00:00Z", run_state: "running" as const })),
    });
    const shown = writable(interrupted(1));
    const current = fromStore(shown);
    page = mount(WorkflowRunView, { target: document.body, props: {
      get detail() { return current.current; }, loadState: "loaded", errorMessage: "",
    } });
    const button = (name: string) => Array.from(document.querySelectorAll<HTMLButtonElement>("header button"))
      .find((each) => each.textContent === name);
    flushSync(() => button("Resume run")!.click());
    await vi.waitFor(() => expect(button("Cancel run")?.disabled).toBe(true));

    // The page was not told of the run going on in between.
    flushSync(() => shown.set(interrupted(2)));
    expect(button("Cancel run")?.disabled).toBe(false);
    expect(button("Resume run")?.disabled).toBe(false);
  });

  it("offers no resuming of a run that is going or has ended", () => {
    page = render(run(emptyAccount({ ending: "threw", error: "Error: no plan" })));
    expect(document.body.textContent).not.toContain("Resume run");
  });
});
