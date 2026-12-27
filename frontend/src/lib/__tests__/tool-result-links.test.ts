import { describe, expect, it } from "vitest";
import type { DrawnPart } from "../message-parts";
import { openableByRun, openableResults, resultAddress } from "../tool-result-links";
import type { ToolCallView } from "../types";

function makeCall(result: unknown, overrides: Partial<ToolCallView> = {}): ToolCallView {
  return {
    call_id: "c1",
    tool: "example_tool",
    arguments: {},
    result,
    status: "success",
    duration_ms: 20,
    truncated: false,
    total_bytes: null,
    ...overrides,
  };
}

describe("resultAddress", () => {
  it("reads the app path from an object result", () => {
    expect(resultAddress(makeCall({ view_url: "/" }))).toBe("/");
  });

  it("reads a JSON result and keeps its query and fragment", () => {
    const href = "/conversations/c1/surfaces/notes?branch=draft#summary";
    expect(resultAddress(makeCall(JSON.stringify({ view_url: href })))).toBe(href);
  });

  it.each([
    ["an unfinished call", null],
    ["plain text", "See /activity"],
    ["a JSON string containing a path", '"/activity"'],
    ["an object without view_url", { url: "/activity" }],
    ["a nested view_url", { output: { view_url: "/activity" } }],
    ["a non-string view_url", { view_url: 42 }],
  ])("finds no address in %s", (_name, result) => {
    expect(resultAddress(makeCall(result))).toBeNull();
  });

  it.each([
    ["an empty string", ""],
    ["a relative path", "activity"],
    ["a fragment alone", "#summary"],
    ["an external URL", "https://example.test/activity"],
    ["a protocol-relative URL", "//example.test/activity"],
    ["a path with a backslash", "/\\example.test/activity"],
    ["a path with a space", "/draft notes"],
    ["a path with a control character", "/activ\nity"],
  ])("rejects %s", (_name, viewUrl) => {
    expect(resultAddress(makeCall({ view_url: viewUrl }))).toBeNull();
  });
});

describe("openableResults", () => {
  it("classifies surfaces, workflow runs and other pages", () => {
    const surface = "/conversations/c1/surfaces/draft%2Fnotes?branch=review";
    const calls = [
      makeCall({ view_url: surface }, { summary: "Drafted the notes" }),
      makeCall('{"view_url":"/workflow-runs/run-42"}', { call_id: "c2" }),
      makeCall({ view_url: "/activity" }, { call_id: "c3" }),
      makeCall({ view_url: "/exports/report.pdf" }, { call_id: "c4" }),
    ];

    expect(openableResults(calls)).toEqual([
      { href: surface, kind: "surface", surfaceId: "draft/notes", workflowRunId: null, headline: "Drafted the notes" },
      { href: "/workflow-runs/run-42", kind: "workflow_run", surfaceId: null, workflowRunId: "run-42", headline: null },
      { href: "/activity", kind: "page", surfaceId: null, workflowRunId: null, headline: null },
      { href: "/exports/report.pdf", kind: "page", surfaceId: null, workflowRunId: null, headline: null },
    ]);
  });

  it("finds the pages named by nested calls even when the parent names none", () => {
    const nested = makeCall({ view_url: "/activity" }, { call_id: "c3" });
    const child = makeCall({}, { call_id: "c2", sub_calls: [nested] });
    const parent = makeCall(null, { sub_calls: [child] });

    expect(openableResults([parent])).toEqual([
      { href: "/activity", kind: "page", surfaceId: null, workflowRunId: null, headline: null },
    ]);
  });

  it("returns no cards for an empty run or one without app addresses", () => {
    expect(openableResults([])).toEqual([]);
    expect(openableResults([
      makeCall({ message: "Done" }),
      makeCall({ view_url: "https://example.test/report" }, { call_id: "c2" }),
    ])).toEqual([]);
  });

  it("orders addresses by their last mention and keeps the latest supplied headline", () => {
    const calls = [
      makeCall({ view_url: "/activity" }, { summary: "Opened activity" }),
      makeCall({ view_url: "/activity" }, { call_id: "c2", summary: "Refreshed activity" }),
      makeCall({ view_url: "/library" }, { call_id: "c3" }),
      makeCall({ view_url: "/activity" }, { call_id: "c4", summary: null }),
    ];

    expect(openableResults(calls)).toEqual([
      { href: "/library", kind: "page", surfaceId: null, workflowRunId: null, headline: null },
      { href: "/activity", kind: "page", surfaceId: null, workflowRunId: null, headline: "Refreshed activity" },
    ]);
  });
});

describe("openableByRun", () => {
  const entry = (...args: Parameters<typeof makeCall>) => ({ type: "tool_call" as const, call: makeCall(...args) });

  it("places each card after its last run and omits runs with no cards left", () => {
    const surface = "/conversations/c1/surfaces/notes";
    const drawn: DrawnPart[] = [
      { type: "tool_calls", entries: [entry({ view_url: surface }, { summary: "Created the notes" })] },
      { type: "text", text: "The notes are ready." },
      {
        type: "tool_calls",
        entries: [
          entry({ view_url: "/activity" }, { call_id: "c2" }),
          entry({ view_url: surface }, { call_id: "c3" }),
        ],
      },
      { type: "text", text: "I added the final details." },
      {
        type: "tool_calls",
        entries: [entry({ view_url: surface }, { call_id: "c4", summary: "Finished the notes" })],
      },
    ];

    expect([...openableByRun(drawn)]).toEqual([
      [2, [{ href: "/activity", kind: "page", surfaceId: null, workflowRunId: null, headline: null }]],
      [4, [{ href: surface, kind: "surface", surfaceId: "notes", workflowRunId: null, headline: "Finished the notes" }]],
    ]);
  });

  it("keeps an earlier run's headline when the last run names the address without one", () => {
    const href = "/workflow-runs/run-42";
    const drawn: DrawnPart[] = [
      { type: "tool_calls", entries: [entry({ view_url: href }, { summary: "Started the review" })] },
      { type: "text", text: "I checked its status." },
      { type: "tool_calls", entries: [entry({ view_url: href }, { call_id: "c2" })] },
    ];

    expect([...openableByRun(drawn)]).toEqual([
      [2, [{ href, kind: "workflow_run", surfaceId: null, workflowRunId: "run-42", headline: "Started the review" }]],
    ]);
  });

  it("returns no cards for passages and runs without app addresses", () => {
    expect(openableByRun([]).size).toBe(0);
    expect(openableByRun([
      { type: "text", text: "See /activity." },
      { type: "tool_calls", entries: [entry({ view_url: "//example.test/report" })] },
    ]).size).toBe(0);
  });
});
