// @vitest-environment jsdom
import "@testing-library/jest-dom/vitest";
import { flushSync, mount, unmount } from "svelte";
import { afterEach, describe, expect, it, vi } from "vitest";
import ToolCallGroup, { TOOL_GROUP_OPEN_CONTEXT } from "../components/ToolCallGroup.svelte";
import type { ToolCallView } from "../types";

function makeCall(overrides: Partial<ToolCallView> = {}): ToolCallView {
  return {
    call_id: "read-1",
    tool: "read_file",
    arguments: { path: "notes.md" },
    result: "File contents",
    status: "success",
    duration_ms: 40,
    truncated: false,
    total_bytes: null,
    ...overrides,
  };
}

let component: ReturnType<typeof mount> | undefined;

function renderGroup(
  calls: ToolCallView[],
  { live = false, context }: { live?: boolean; context?: Map<symbol, unknown> } = {},
): HTMLButtonElement {
  if (component) void unmount(component);
  const entries = calls.map((call) => ({ type: "tool_call" as const, call }));
  component = mount(ToolCallGroup, { target: document.body, props: { entries, live }, context });
  const header = document.querySelector<HTMLButtonElement>("button[aria-expanded][aria-controls]");
  if (!header) throw new Error("Tool call group header is missing");
  return header;
}

function controlledPanel(header: HTMLButtonElement): HTMLElement | null {
  return document.getElementById(header.getAttribute("aria-controls")!);
}

afterEach(async () => {
  if (component) {
    await unmount(component);
    component = undefined;
  }
  document.body.replaceChildren();
  vi.useRealTimers();
});

describe("ToolCallGroup", () => {
  it.each([
    ["ended", /administrator command ended/i],
    ["ending", /administrator command was still ending/i],
    ["unconfirmed", /administrator command may still be running/i],
  ] as const)("reports an administrator stop as %s folded and open", (termination, words) => {
    const result = { stopped: true, partial: true, termination, output: "installing" };
    const header = renderGroup([makeCall({
      tool: "administrator_command", status: "cancelled",
      result: termination === "ending" ? JSON.stringify(result) : result,
    })]);
    expect(header).toHaveTextContent(words);
    expect(header).toHaveAccessibleName(words);
    expect(header).not.toHaveTextContent(/Stopped administrator_command/);
    flushSync(() => header.click());
    expect(controlledPanel(header)).toHaveTextContent(words);
  });

  it.each([
    ["error", "ending", /time limit.*still ending/i],
    ["error", "unconfirmed", /time limit.*may still be running/i],
    ["interrupted", "ended", /administrator command ended.*42/i],
    ["interrupted", "ending", /administrator command was still ending/i],
  ] as const)("keeps administrator evidence on %s when %s", (status, termination, words) => {
    const confirmed = termination === "ended";
    const header = renderGroup([makeCall({
      tool: "administrator_command", status,
      result: { timed_out: status === "error", termination, exit_code: confirmed ? 42 : null },
      execution: { outcome: "failed", stage: confirmed ? "finished" : "started", completion: confirmed ? "confirmed" : "unknown" },
    })]);
    expect(header).toHaveAccessibleName(words);
    flushSync(() => header.click());
    expect(controlledPanel(header)).toHaveTextContent(words);
    if (confirmed) expect(document.body).not.toHaveTextContent(/completion unconfirmed/i);
  });

  it.each([
    ["not_started", "not_run", "cancelled", /stopped before the administrator command ran/i],
    ["unknown", "unknown", "error", /could not confirm whether the administrator command started/i],
  ] as const)("does not count an administrator command as run when its start is %s", (stage, completion, status, words) => {
    const header = renderGroup([makeCall({
      tool: "administrator_command", status, result: null,
      execution: { stage, completion, outcome: status === "error" ? "failed" : "cancelled" },
    })]);
    expect(header).toHaveAccessibleName(words);
    expect(header).not.toHaveAccessibleName(/Ran administrator_command/i);
    flushSync(() => header.click());
    expect(controlledPanel(header)).toHaveTextContent(words);
  });

  it("says what a running call has done so far, folded and open", () => {
    const header = renderGroup([
      makeCall({ status: null, result: null, duration_ms: null, progress: "Read 20 of 40 pages" }),
    ], { live: true });
    expect(header).toHaveTextContent("Read 20 of 40 pages");
    expect(header).toHaveAccessibleName(/Running read_file: Read 20 of 40 pages/);

    header.click();
    flushSync();
    expect(controlledPanel(header)).toHaveTextContent("Read 20 of 40 pages");
  });

  it("starts folded with one named summary of the tools and their total time", () => {
    const header = renderGroup([
      makeCall(),
      makeCall({ call_id: "read-2", duration_ms: 60 }),
      makeCall({ call_id: "search-1", tool: "search", duration_ms: 150 }),
    ]);

    expect(document.querySelectorAll("button")).toHaveLength(1);
    expect(header).toHaveTextContent(/Ran read_file twice, search once.*250ms/);
    expect(header).toHaveAccessibleName(/Tool calls.*Ran read_file twice, search once.*Show the calls/);
    expect(header).toHaveAttribute("aria-expanded", "false");
    expect(controlledPanel(header)).toBeNull();
  });

  it("opens the calls in order, lets each row show its details, and folds them again", () => {
    const header = renderGroup([
      makeCall(),
      makeCall({
        call_id: "search-1",
        tool: "search",
        arguments: { query: "meeting" },
        result: "One match",
      }),
    ]);

    flushSync(() => header.click());

    expect(header).toHaveAttribute("aria-expanded", "true");
    expect(header).toHaveAccessibleName(/Hide the calls/);
    const panel = controlledPanel(header)!;
    expect(panel).toBeInTheDocument();
    const rows = panel.querySelectorAll<HTMLButtonElement>("button");
    expect(rows).toHaveLength(2);
    expect(rows[0]).toHaveAccessibleName(/read_file.*path=notes\.md/);
    expect(rows[1]).toHaveAccessibleName(/search.*query=meeting/);
    expect(panel).not.toHaveTextContent("One match");

    flushSync(() => rows[1].click());

    expect(rows[1]).toHaveAttribute("aria-expanded", "true");
    expect(rows[0]).toHaveAttribute("aria-expanded", "false");
    expect(panel).toHaveTextContent("One match");
    expect(panel.querySelector("summary")).toHaveAccessibleName("Arguments");

    flushSync(() => header.click());

    expect(header).toHaveAttribute("aria-expanded", "false");
    expect(header).toHaveAccessibleName(/Show the calls/);
    expect(panel).not.toBeInTheDocument();
  });

  it("counts extra tools on the folded line and names them when opened", () => {
    const header = renderGroup([
      makeCall(),
      makeCall({ call_id: "search-1", tool: "search" }),
      makeCall({ call_id: "list-1", tool: "list_files" }),
      makeCall({ call_id: "write-1", tool: "write_file" }),
    ]);

    expect(header).toHaveTextContent("and 1 more tool");
    expect(header).not.toHaveTextContent("write_file");
    expect(header).toHaveAccessibleName(/write_file once/);

    flushSync(() => header.click());

    const rows = controlledPanel(header)!.querySelectorAll("button");
    expect(rows).toHaveLength(4);
    expect(rows[3]).toHaveAccessibleName(/write_file/);
  });

  it("names the running call alongside settled calls and counts its elapsed time", () => {
    vi.useFakeTimers();
    const header = renderGroup([
      makeCall(),
      makeCall({ call_id: "search-1", tool: "search", status: null, result: null, duration_ms: null }),
    ], { live: true });
    flushSync();

    expect(header).toHaveTextContent(/Running search.*Ran read_file.*0s/);
    expect(header).toHaveAccessibleName(/Running search/);
    expect(header).not.toHaveTextContent(/problem/);

    flushSync(() => vi.advanceTimersByTime(2_000));

    expect(header).toHaveTextContent(/Running search.*2s/);
  });

  it("names nested failures and refusals even under a successful parent", () => {
    const header = renderGroup([makeCall({ tool: "delegate", sub_calls: [
      makeCall({ tool: "write", status: "rejected" }),
      makeCall({ tool: "search", status: "error" }),
    ] })]);
    expect(header).toHaveTextContent("1 did not run: write");
    expect(header).toHaveTextContent("1 problem: search");
    expect(header).toHaveAccessibleName(/Ran delegate once; 1 did not run: write; 1 problem: search/);
  });

  it("names the failed tool while folded even though another call succeeded", () => {
    const header = renderGroup([
      makeCall(),
      makeCall({ call_id: "write-1", tool: "write_file", status: "error", result: "Permission denied" }),
    ]);

    expect(header).toHaveAttribute("aria-expanded", "false");
    expect(header).toHaveTextContent("1 problem: write_file");
    expect(header).toHaveAccessibleName(/1 problem: write_file/);
    expect(header).not.toHaveTextContent(/running/i);
    expect(document.body).not.toHaveTextContent("Permission denied");

    flushSync(() => header.click());

    expect(controlledPanel(header)).toHaveTextContent("Call failed.");
    expect(controlledPanel(header)).toHaveTextContent("Permission denied");
  });

  it("remembers opening and closing across redraws by the first call's ID", () => {
    const openGroups = new Map<string, boolean>();
    const context = new Map<symbol, unknown>([[TOOL_GROUP_OPEN_CONTEXT, openGroups]]);
    const liveHeader = renderGroup([
      makeCall({ status: null, result: null, duration_ms: null }),
    ], { context, live: true });
    flushSync(() => liveHeader.click());

    const recordedCalls = [makeCall(), makeCall({ call_id: "search-1", tool: "search" })];
    const recordedHeader = renderGroup(recordedCalls, { context });
    expect(recordedHeader).toHaveAttribute("aria-expanded", "true");
    expect(controlledPanel(recordedHeader)).toBeInTheDocument();

    const otherHeader = renderGroup([recordedCalls[1], recordedCalls[0]], { context });
    expect(otherHeader).toHaveAttribute("aria-expanded", "false");

    const reopenedHeader = renderGroup(recordedCalls, { context });
    expect(reopenedHeader).toHaveAttribute("aria-expanded", "true");
    flushSync(() => reopenedHeader.click());
    expect(openGroups.get("read-1")).toBe(false);

    const foldedHeader = renderGroup(recordedCalls, { context });
    expect(foldedHeader).toHaveAttribute("aria-expanded", "false");
    expect(controlledPanel(foldedHeader)).toBeNull();
  });
});

describe("what the folded line says of a fault", () => {
  it("says the run's only call failed when the fault is that call's own", () => {
    const header = renderGroup([makeCall({ status: "error", result: "Permission denied" })]);

    expect(header.querySelector(".problems")).toHaveTextContent(/^Problem: read_file$/);
    expect(header.closest(".tool-run")).toHaveAttribute("data-state", "failed");
  });

  it("lays a fault inside a call that succeeded on the call that failed", () => {
    const header = renderGroup([makeCall({ tool: "delegate", sub_calls: [
      makeCall({ call_id: "search-1", tool: "search", status: "error" }),
    ] })]);

    // "Failed: search" beside "Ran delegate" would read as the outer call's failure.
    expect(header.querySelector(".problems")).toHaveTextContent(/^1 problem: search$/);
    expect(header).toHaveTextContent(/Ran delegate/);
  });
});

describe("a run whose turn was stopped", () => {
  const stopped = makeCall({
    call_id: "py-1",
    tool: "python_execute",
    status: "cancelled",
    result: "tool call was cancelled when its turn was stopped",
    duration_ms: 14_400,
    execution: { outcome: "cancelled", stage: "started", completion: "unknown" },
  });

  it("says the call was stopped, and draws nothing of it as a fault", () => {
    const header = renderGroup([stopped]);

    expect(header).toHaveTextContent(/Stopped\s+python_execute.*14\.4s/);
    expect(header).not.toHaveTextContent(/failed|went wrong|did not run/i);
    expect(header.querySelector(".problems")).toBeNull();
    expect(header.closest(".tool-run")).toHaveAttribute("data-state", "done");
    expect(header).toHaveAccessibleName(/Tool calls\. Stopped python_execute\./);
  });

  it("names the calls that finished before the stop as run", () => {
    const header = renderGroup([makeCall(), stopped]);

    expect(header).toHaveTextContent(/Ran\s+read_file.*Stopped\s+python_execute/);
    expect(header).toHaveAccessibleName(/Ran read_file once; Stopped python_execute/);
  });

  it("shows the stopped call, when opened, as stopped and not as failed", () => {
    const header = renderGroup([stopped]);
    flushSync(() => header.click());

    const call = controlledPanel(header)!.querySelector(".tool-call")!;
    expect(call).toHaveTextContent("Stopped part-way. It may not have finished.");
    expect(call).not.toHaveClass("error");
  });
});

describe("a running call's time", () => {
  it("is counted from when the call began, not from when the run was drawn", () => {
    vi.useFakeTimers();
    const header = renderGroup([
      makeCall({
        call_id: "shell-1", tool: "shell", status: null, result: null, duration_ms: null,
        started_at_ms: Date.now() - 30_000,
      }),
    ], { live: true });
    flushSync();

    expect(header).toHaveTextContent(/Running shell.*30s/);

    flushSync(() => vi.advanceTimersByTime(2_000));

    expect(header).toHaveTextContent(/Running shell.*32s/);
    flushSync(() => header.click());
    expect(controlledPanel(header)!.querySelector(".elapsed")).toHaveTextContent("32s");
  });
});

describe("what the reader opens inside a run that opened by itself", () => {
  const thought = (text: string) => ({ type: "reasoning" as const, text });
  const made = (call: ToolCallView) => ({ type: "tool_call" as const, call });

  function renderThinking(
    entries: ReturnType<typeof thought | typeof made>[],
    openGroups: Map<string, boolean>,
    thinking: boolean,
  ): HTMLButtonElement {
    if (component) void unmount(component);
    component = mount(ToolCallGroup, {
      target: document.body,
      props: { entries, thinking, live: thinking, foldKey: "turn-1/0" },
      context: new Map<symbol, unknown>([[TOOL_GROUP_OPEN_CONTEXT, openGroups]]),
    });
    return document.querySelector<HTMLButtonElement>("button[aria-expanded][aria-controls]")!;
  }

  const entries = [thought("First, the file."), made(makeCall()), thought("Now the answer.")];

  it("closes with the thinking that opened it while the reader has opened nothing in it", () => {
    const openGroups = new Map<string, boolean>();
    expect(renderThinking(entries, openGroups, true)).toHaveAttribute("aria-expanded", "true");

    expect(renderThinking(entries, openGroups, false)).toHaveAttribute("aria-expanded", "false");
    expect(openGroups.has("turn-1/0")).toBe(false);
  });

  it("stays open around a call whose details the reader opened", () => {
    const openGroups = new Map<string, boolean>();
    const thinkingHeader = renderThinking(entries, openGroups, true);
    const row = controlledPanel(thinkingHeader)!.querySelector<HTMLButtonElement>(".tool-header")!;

    flushSync(() => row.click());

    expect(row).toHaveAttribute("aria-expanded", "true");
    expect(openGroups.get("turn-1/0")).toBe(true);
    // Answer text arrives and the thinking is over: the run is still open.
    const settledHeader = renderThinking(entries, openGroups, false);
    expect(settledHeader).toHaveAttribute("aria-expanded", "true");
    expect(controlledPanel(settledHeader)).toHaveTextContent("read_file");
  });

  it("stays open around a reasoning passage the reader opened", () => {
    const openGroups = new Map<string, boolean>();
    const thinkingHeader = renderThinking(entries, openGroups, true);
    const earlier = controlledPanel(thinkingHeader)!.querySelector<HTMLElement>("details summary")!;

    flushSync(() => earlier.click());

    expect(openGroups.get("turn-1/0")).toBe(true);
    expect(renderThinking(entries, openGroups, false)).toHaveAttribute("aria-expanded", "true");
  });

  it("leaves a run the reader closed as closed, whatever they had opened in it", () => {
    const openGroups = new Map<string, boolean>();
    const header = renderThinking(entries, openGroups, true);
    flushSync(() => controlledPanel(header)!.querySelector<HTMLButtonElement>(".tool-header")!.click());

    flushSync(() => header.click());

    expect(header).toHaveAttribute("aria-expanded", "false");
    expect(openGroups.get("turn-1/0")).toBe(false);
  });

  it("shows all concurrent running calls in the folded line and spoken label", () => {
    const header = renderGroup([
      makeCall({ call_id: "c1", tool: "knowledge_search", status: null, result: null, duration_ms: null }),
      makeCall({ call_id: "c2", tool: "url_fetch", status: null, result: null, duration_ms: null }),
    ], { live: true });
    expect(header).toHaveTextContent(/Running knowledge_search, url_fetch/);
    expect(header).toHaveAccessibleName(/Running knowledge_search, url_fetch/);
  });
});
