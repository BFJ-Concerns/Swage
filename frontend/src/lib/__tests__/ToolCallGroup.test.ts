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
    expect(header).not.toHaveTextContent(/went wrong/);

    flushSync(() => vi.advanceTimersByTime(2_000));

    expect(header).toHaveTextContent(/Running search.*2s/);
  });

  it("names nested failures and refusals even under a successful parent", () => {
    const header = renderGroup([makeCall({ tool: "delegate", sub_calls: [
      makeCall({ tool: "write", status: "rejected" }),
      makeCall({ tool: "search", status: "error" }),
    ] })]);
    expect(header).toHaveTextContent("1 did not run: write");
    expect(header).toHaveTextContent("went wrong: search");
    expect(header).toHaveAccessibleName(/Ran delegate once; 1 did not run: write; 1 went wrong: search/);
  });

  it("names the failed tool while folded even though another call succeeded", () => {
    const header = renderGroup([
      makeCall(),
      makeCall({ call_id: "write-1", tool: "write_file", status: "error", result: "Permission denied" }),
    ]);

    expect(header).toHaveAttribute("aria-expanded", "false");
    expect(header).toHaveTextContent("1 went wrong: write_file");
    expect(header).toHaveAccessibleName(/1 went wrong: write_file/);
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
