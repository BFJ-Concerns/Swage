// @vitest-environment jsdom
/**
 * Tests for ToolCallDisplay component.
 *
 * Scenarios covered:
 *   - In-progress state: tool name, args summary, pulse indicator, no result
 *   - Completed state: tool name, args summary, result, duration, success class
 *   - Error state: error class applied, error message visible
 *   - Collapsible: short results expanded, long results collapsed with preview
 *   - Toggle: clicking toggle changes expanded/collapsed state
 *   - Arguments summary: platform-supplied summary with generic fallback
 *   - Truncation notice: shown when result was truncated
 *   - Opening the call: its line opens and closes the result and arguments
 */
import { describe, it, expect, afterEach } from "vitest";
import { mount, unmount, flushSync } from "svelte";
import ToolCallDisplay, {
  TOOL_CALL_OPEN_CONTEXT,
  type ToolCallOpenState,
} from "../components/ToolCallDisplay.svelte";
import type { ToolCallView } from "../types";
import capturedSnapshot from "./fixtures/browser-nested-json.json";

type MountedComponent = ReturnType<typeof mount>;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

function makeInProgressCall(overrides: Partial<ToolCallView> = {}): ToolCallView {
  return {
    call_id: "c1",
    tool: "read_file",
    arguments: { path: "/tmp/foo.txt" },
    result: null,
    status: null,
    duration_ms: null,
    truncated: false,
    total_bytes: null,
    ...overrides,
  };
}

function makeCompletedCall(overrides: Partial<ToolCallView> = {}): ToolCallView {
  return {
    call_id: "c1",
    tool: "read_file",
    arguments: { path: "/tmp/foo.txt" },
    result: "file contents here",
    status: "success",
    duration_ms: 42,
    truncated: false,
    total_bytes: 18,
    ...overrides,
  };
}

function makeErrorCall(overrides: Partial<ToolCallView> = {}): ToolCallView {
  return {
    call_id: "c1",
    tool: "write_file",
    arguments: { path: "/tmp/no-access" },
    result: "Permission denied",
    status: "error",
    duration_ms: 3,
    truncated: false,
    total_bytes: null,
    ...overrides,
  };
}

/** The call's own line: the button naming the tool, which opens its detail. */
function callLine(tool: string): HTMLButtonElement {
  const line = [...document.querySelectorAll<HTMLButtonElement>("button[aria-expanded]")].find(
    (button) => button.querySelector(".tool-name")?.textContent === tool,
  );
  expect(line, `the line for ${tool}`).toBeDefined();
  return line!;
}

/** Open a call's result and arguments by clicking its line. */
function openCall(tool = "read_file"): void {
  const line = callLine(tool);
  expect(line.getAttribute("aria-expanded")).toBe("false");
  flushSync(() => line.click());
}

/** The button that shows or folds a long result, found by what it says. */
function resultToggle(): HTMLButtonElement | undefined {
  return [...document.querySelectorAll<HTMLButtonElement>("button")].find(
    (button) => ["Show full result", "Show more", "Show less"].includes(button.textContent?.trim() ?? ""),
  );
}

// ---------------------------------------------------------------------------
// Setup / teardown
// ---------------------------------------------------------------------------

let component: MountedComponent | undefined;

afterEach(() => {
  if (component) {
    unmount(component);
    component = undefined;
  }
  while (document.body.firstChild) {
    document.body.removeChild(document.body.firstChild);
  }
});

// ---------------------------------------------------------------------------
// In-progress state
// ---------------------------------------------------------------------------

describe("in-progress state (isLive=true, no result)", () => {
  it("renders the tool name", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeInProgressCall({ tool: "read_file" }), isLive: true },
    });

    const root = document.querySelector(".tool-call");
    expect(root).not.toBeNull();
    expect(root!.textContent).toContain("read_file");
  });

  it("shows a pulsing/spinner indicator element", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeInProgressCall(), isLive: true },
    });

    // A dedicated element signals activity — class name "pulse", "spinner",
    // or "in-progress" on the root or a child.
    const hasPulse =
      document.querySelector(".pulse") !== null ||
      document.querySelector(".spinner") !== null ||
      document.querySelector(".in-progress") !== null;
    expect(hasPulse).toBe(true);
  });

  it("does not show result content", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeInProgressCall(), isLive: true },
    });
    openCall();

    // No result block when there's nothing to show.
    const resultEl = document.querySelector(".tool-result");
    expect(resultEl).toBeNull();
  });

  it("does not show duration", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeInProgressCall(), isLive: true },
    });

    const durationEl = document.querySelector(".duration");
    expect(durationEl).toBeNull();
  });
});

// ---------------------------------------------------------------------------
// Completed state
// ---------------------------------------------------------------------------

describe("completed state (status='success')", () => {
  it("renders the tool name", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeCompletedCall({ tool: "shell" }), isLive: false },
    });

    expect(document.querySelector(".tool-call")!.textContent).toContain("shell");
  });

  it("shows the result content", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeCompletedCall({ result: "file contents here" }),
        isLive: false,
      },
    });
    openCall();

    const resultEl = document.querySelector(".tool-result");
    expect(resultEl).not.toBeNull();
    expect(resultEl!.textContent).toContain("file contents here");
  });

  it("shows the duration", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeCompletedCall({ duration_ms: 42 }),
        isLive: false,
      },
    });

    const durationEl = document.querySelector(".duration");
    expect(durationEl).not.toBeNull();
    expect(durationEl!.textContent!.trim().length).toBeGreaterThan(0);
  });

  it("does not apply the error class for a successful call", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeCompletedCall(), isLive: false },
    });

    const root = document.querySelector(".tool-call");
    expect(root!.classList.contains("error")).toBe(false);
  });
});

// ---------------------------------------------------------------------------
// Error state
// ---------------------------------------------------------------------------

describe("error state (status='error')", () => {
  it("applies a visually distinct error class to the root element", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeErrorCall(), isLive: false },
    });

    const root = document.querySelector(".tool-call");
    expect(root).not.toBeNull();
    expect(root!.classList.contains("error")).toBe(true);
  });

  it.each([true, false])("shows the diagnostic before partial output (live %s)", (isLive) => {
    const diagnostic = "Command timed out after 90s.";
    const result = { output: "building\n" + "x".repeat(600), diagnostic, exit_code: null, success: false };
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeErrorCall({ tool: "shell", result: isLive ? result : JSON.stringify(result) }),
        isLive,
      },
    });
    expect(document.querySelector(".result-preview")?.textContent).toMatch(/^Command timed out after 90s\.\nbuilding/);
  });

  it.each([true, false])("shows missing output and the files kept after Stop (live %s)", (isLive) => {
    const result = {
      stopped: true, partial: true, termination: "ending", output: "installing",
      output_incomplete: "Output collection ended before both streams closed.",
      stdout_artifact_path: "update/stdout.txt", stderr_artifact_path: "update/stderr.txt",
    };
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeErrorCall({ tool: "administrator_command", status: "cancelled", result: isLive ? result : JSON.stringify(result) }),
        isLive,
      },
    });
    flushSync(() => document.querySelector<HTMLButtonElement>(".tool-header[aria-expanded=false]")?.click());
    const detail = document.querySelector(".tool-result .result-content")?.textContent;
    expect(detail).toContain("installing");
    expect(detail).toContain(result.output_incomplete);
    expect(detail).toContain(result.stdout_artifact_path);
    expect(detail).toContain(result.stderr_artifact_path);
  });

  it("shows a reason when a shell command failed silently", () => {
    const diagnostic = "Command exited with code 1. No output was captured.";
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeErrorCall({ tool: "shell", result: { output: "", diagnostic, exit_code: 1, success: false } }),
        isLive: false,
      },
    });
    expect(document.querySelector(".tool-result .result-content")?.textContent).toBe(diagnostic);
  });

  it("shows the error message in the result", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeErrorCall({ result: "Permission denied" }),
        isLive: false,
      },
    });

    const resultEl = document.querySelector(".tool-result");
    expect(resultEl).not.toBeNull();
    expect(resultEl!.textContent).toContain("Permission denied");
  });

  it("shows the tool name", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeErrorCall({ tool: "write_file" }), isLive: false },
    });

    expect(document.querySelector(".tool-call")!.textContent).toContain("write_file");
  });
});

describe("rejected approval state (status='rejected')", () => {
  it("uses the same failed treatment as an error", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeErrorCall({
          result: "Tool call rejected: reviewer denied access",
          status: "rejected",
        }),
        isLive: false,
      },
    });

    const root = document.querySelector(".tool-call");
    expect(root?.classList.contains("error")).toBe(true);
    expect(root?.querySelector(".error-icon")?.textContent).toBe("✗");
    expect(root?.querySelector('[role="status"]')?.textContent).toBe("Approval denied. The call did not run.");
  });

  it("uses a recorded refusal even when the result carries an uncertainty prefix", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeErrorCall({
          execution: { outcome: "refused", stage: "not_started", completion: "not_run" },
          result: "The operation may have run; completion is unconfirmed. Blocked by a hook.",
        }),
        isLive: false,
      },
    });

    const root = document.querySelector(".tool-call");
    expect(root?.querySelector('[role="status"]')?.textContent).toBe("Call refused. It did not run.");
    expect(root?.textContent).toContain("Blocked by a hook.");
    expect(root?.textContent).not.toContain("The operation may have run");
  });
});

// ---------------------------------------------------------------------------
// Collapsible result
// ---------------------------------------------------------------------------

describe("collapsible result", () => {
  it("expands short results (<500 chars) by default", () => {
    const shortResult = "short output";
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeCompletedCall({ result: shortResult }),
        isLive: false,
      },
    });
    openCall();

    // Full content visible — not hidden behind a collapsed state.
    const resultEl = document.querySelector(".tool-result");
    expect(resultEl!.textContent).toContain(shortResult);
    // No collapsed class on the result.
    expect(resultEl!.classList.contains("collapsed")).toBe(false);
  });

  it("collapses long results (>=500 chars) by default", () => {
    const longResult = "x".repeat(500);
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeCompletedCall({ result: longResult }),
        isLive: false,
      },
    });
    openCall();

    const resultEl = document.querySelector(".tool-result");
    expect(resultEl).not.toBeNull();
    // Root result block gets the collapsed class.
    expect(resultEl!.classList.contains("collapsed")).toBe(true);
  });

  it("shows a toggle button for long results", () => {
    const longResult = "y".repeat(500);
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeCompletedCall({ result: longResult }),
        isLive: false,
      },
    });
    openCall();

    const toggleBtn = resultToggle();
    expect(toggleBtn?.textContent?.trim()).toBe("Show full result");
    expect(toggleBtn?.getAttribute("aria-expanded")).toBe("false");
  });

  it("expands a collapsed result when the toggle is clicked", () => {
    const longResult = "z".repeat(500);
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeCompletedCall({ result: longResult }),
        isLive: false,
      },
    });
    openCall();

    const toggleBtn = resultToggle()!;
    flushSync(() => toggleBtn.click());

    const resultEl = document.querySelector(".tool-result");
    expect(resultEl!.classList.contains("collapsed")).toBe(false);
    expect(resultEl!.textContent).toContain(longResult);
    expect(toggleBtn.textContent?.trim()).toBe("Show less");
    expect(toggleBtn.getAttribute("aria-expanded")).toBe("true");
  });

  it("collapses an expanded long result when the toggle is clicked again", () => {
    const longResult = "w".repeat(500);
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeCompletedCall({ result: longResult }),
        isLive: false,
      },
    });
    openCall();

    const toggleBtn = resultToggle()!;
    // Expand.
    flushSync(() => toggleBtn.click());
    // Collapse.
    flushSync(() => toggleBtn.click());

    const resultEl = document.querySelector(".tool-result");
    expect(resultEl!.classList.contains("collapsed")).toBe(true);
    expect(toggleBtn.textContent?.trim()).toBe("Show full result");
  });

  it("does not show a toggle button for short results", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeCompletedCall({ result: "short" }),
        isLive: false,
      },
    });
    openCall();

    expect(document.querySelector(".tool-result")).not.toBeNull();
    expect(resultToggle()).toBeUndefined();
  });
});

// ---------------------------------------------------------------------------
// Arguments summary
// ---------------------------------------------------------------------------

describe("arguments summary", () => {
  it("renders the platform-supplied summary when the call carries one", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeCompletedCall({
          tool: "shell",
          arguments: { command: "echo hello", cwd: "/tmp" },
          summary: "echo hello",
        }),
        isLive: false,
      },
    });

    const summary = document.querySelector(".args-summary");
    expect(summary!.textContent).toBe("echo hello");
  });

  it("does not branch on the tool name — an unknown tool with a summary renders it", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeCompletedCall({
          tool: "brand_new_tool",
          arguments: { anything: "else" },
          summary: "the hinted headline",
        }),
        isLive: false,
      },
    });

    const summary = document.querySelector(".args-summary");
    expect(summary!.textContent).toBe("the hinted headline");
  });

  it("falls back to the generic first key=value pair without a summary", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeCompletedCall({
          tool: "custom_tool",
          arguments: { target: "some-value", other: "ignored" },
        }),
        isLive: false,
      },
    });

    const summary = document.querySelector(".args-summary");
    expect(summary!.textContent).toBe("target=some-value");
  });

  it("renders no summary span for empty arguments and no summary", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeCompletedCall({ tool: "custom_tool", arguments: {} }),
        isLive: false,
      },
    });

    expect(document.querySelector(".args-summary")).toBeNull();
  });
});

// ---------------------------------------------------------------------------
// Truncation notice
// ---------------------------------------------------------------------------

describe("truncation notice", () => {
  it("shows a truncation notice when result was truncated", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeCompletedCall({ truncated: true, total_bytes: 4096 }),
        isLive: false,
      },
    });
    openCall();

    const notice = document.querySelector(".truncated-notice");
    expect(notice?.textContent?.replace(/\s+/g, " ").trim()).toBe("Output truncated (4.0 KB total)");
  });

  it("does not offer the full result of one that was cut short", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeCompletedCall({ result: "y".repeat(500), truncated: true, total_bytes: 4096 }),
        isLive: false,
      },
    });
    openCall();

    const toggle = resultToggle()!;
    expect(toggle.textContent?.trim()).toBe("Show more");
    flushSync(() => toggle.click());
    expect(toggle.textContent?.trim()).toBe("Show less");
    expect(document.querySelector(".truncated-notice")?.textContent).toContain("Output truncated");
    expect(document.body.textContent).not.toContain("full result");
  });

  it("does not show a truncation notice when result was not truncated", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeCompletedCall({ truncated: false }),
        isLive: false,
      },
    });
    openCall();
    expect(document.querySelector(".tool-result")).not.toBeNull();

    const notice = document.querySelector(".truncated-notice");
    expect(notice).toBeNull();
  });
});


describe("operation outcome indicators", () => {
  for (const isLive of [true, false]) {
    it(`shows failure and never success for an error record (${isLive ? "live" : "history"})`, () => {
      component = mount(ToolCallDisplay, {
        target: document.body,
        props: { toolCall: makeErrorCall(), isLive },
      });
      const root = document.querySelector(".tool-call");
      expect(root?.querySelector(".error-icon")?.textContent).toBe("✗");
      expect(root?.querySelector(".success")).toBeNull();
    });
    it(`shows success and never failure for a successful record (${isLive ? "live" : "history"})`, () => {
      component = mount(ToolCallDisplay, {
        target: document.body,
        props: { toolCall: makeCompletedCall(), isLive },
      });
      const root = document.querySelector(".tool-call");
      expect(root?.querySelector(".success")?.textContent).toBe("✓");
      expect(root?.querySelector(".error-icon")).toBeNull();
    });
  }
});


describe("expired approval result", () => {
  it("shows expiry as a failed call with a recovery action", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: makeErrorCall({
          status: "expired",
          result: "Tool call rejected: approval timed out",
        }),
        isLive: false,
      },
    });
    const root = document.querySelector(".tool-call");
    expect(root?.classList.contains("error")).toBe(true);
    expect(root?.textContent).toContain("Approval expired. The call did not run.");
    expect(root?.querySelector(".result-content")?.textContent).toBe("Tool call rejected: approval timed out");
  });
});

describe("readable result payloads", () => {
  it.each([
    [{ output: '# Title\n\n## 1\n"quoted"' }, '# Title\n\n## 1\n"quoted"'],
    [{ output: JSON.stringify({ output: "first\nsecond", full_snapshot: true }) }, JSON.stringify({ output: "first\nsecond", full_snapshot: true }, null, 2)],
  ])("unwraps text output and keeps its envelope disclosed: %j", (result, expected) => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeCompletedCall({ result }), isLive: false },
    });
    openCall();
    expect(document.querySelector(".tool-result .result-content")!.textContent).toBe(expected);
    const disclosure = document.querySelector("details");
    expect(disclosure).not.toBeNull();
    expect(disclosure!.open).toBe(false);
    flushSync(() => disclosure!.querySelector("summary")!.click());
    expect(disclosure!.open).toBe(true);
    expect(disclosure!.querySelector("pre")!.textContent).toBe(JSON.stringify(result, null, 2));
  });

  it.each([
    { output: '{"output":"hello","version":1}' },
    JSON.stringify({ output: '{"output":"hello","version":1}' }),
  ])("keeps every key in JSON file content after decoding the recorded envelope: %j", (result) => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeCompletedCall({ tool: "file_read", result }), isLive: false },
    });
    openCall("file_read");
    const displayed = document.querySelector(".tool-result .result-content")!.textContent!;
    expect(displayed).toContain('"output"');
    expect(displayed).toContain('"version"');
    expect(JSON.parse(displayed)).toEqual({ output: "hello", version: 1 });
    expect(document.querySelector("details pre")!.textContent).toBe(JSON.stringify(result, null, 2));
  });

  it("shows ordinary envelope text without its wrapper", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeCompletedCall({ result: { output: "plain text" } }), isLive: false },
    });
    openCall();
    expect(document.querySelector(".tool-result .result-content")!.textContent).toBe("plain text");
  });

  it("formats a JSON-encoded structured result", () => {
    const value = { rows: [1, 2], complete: true };
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeCompletedCall({ result: JSON.stringify(value) }), isLive: false },
    });
    openCall();
    expect(document.querySelector(".tool-result .result-content")!.textContent).toBe(JSON.stringify(value, null, 2));
  });
});

describe("non-scalar argument headlines", () => {
  it.each([
    [{ options: { mode: "fast", count: 2 } }, "options={mode, count}"],
    [{ items: [{ path: "a" }, { path: "b" }] }, "items=[2 items]"],
  ])("summarises an unknown tool without a hint: %j", (args, expected) => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeCompletedCall({ tool: "unknown", arguments: args }), isLive: false },
    });
    expect(document.querySelector(".args-summary")!.textContent).toBe(expected);
  });
});

describe("arguments and results that are not objects", () => {
  it.each([
    [[1, 2], "[2 items]"],
    ["plain text", '"plain text"'],
    [7, "7"],
  ])("summarises arguments %j without reading them as an object", (args, expected) => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeCompletedCall({ tool: "unknown", arguments: args }), isLive: false },
    });
    expect(document.querySelector(".args-summary")!.textContent).toBe(expected);
  });

  it.each([
    [42, "42"],
    [[1, 2], JSON.stringify([1, 2], null, 2)],
    [true, "true"],
  ])("shows a %j result", (result, expected) => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeCompletedCall({ result }), isLive: false },
    });
    openCall();
    expect(document.querySelector(".tool-result .result-content")!.textContent).toBe(expected);
  });
});

describe("JSON embedded in result text", () => {
  it("renders the captured nested browser JSON without snapshot quote escaping", () => {
    // Captured from the running browser tool; origin and trace id anonymised.
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeCompletedCall({ result: capturedSnapshot }), isLive: false },
    });
    openCall();
    const toggle = resultToggle()!;
    flushSync(() => toggle.click());
    const text = document.querySelector(".tool-result .result-content")!.textContent!;
    expect(text).toContain('- StaticText {\n  "args": {');
    expect(text).toContain('"payload": {\n      "heading": "Booking"');
    expect(text).not.toContain('\\"args\\"');
    expect(text).not.toContain('"payload": "{');
    expect(text).toContain('checkbox "Pretty print" [checked=false, invalid=false] ref=s2e1');
    const disclosure = document.querySelector("details")!;
    flushSync(() => disclosure.querySelector("summary")!.click());
    expect(disclosure.open).toBe(true);
    expect(disclosure.querySelector("pre")!.textContent).toBe(JSON.stringify(capturedSnapshot, null, 2));
  });

  it("formats quoted JSON arrays in arbitrary text without changing surrounding text", () => {
    const output = `Before ${JSON.stringify('[{"path":"a"}]')} after.`;
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeCompletedCall({ tool: "unknown", result: { output } }), isLive: false },
    });
    openCall("unknown");
    expect(document.querySelector(".tool-result .result-content")!.textContent).toBe(
      'Before [\n  {\n    "path": "a"\n  }\n] after.',
    );
  });

  it.each([
    'Read "{not JSON}" and keep C:\\notes\\next.txt unchanged.',
    'The guest said "hello".\nSecond line.',
  ])("preserves ordinary and malformed quoted text: %s", (output) => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeCompletedCall({ result: { output } }), isLive: false },
    });
    openCall();
    expect(document.querySelector(".tool-result .result-content")!.textContent).toBe(output);
  });
});

describe("recorded result navigation", () => {
  it.each([false, true])("links a run result in live and persisted form (string=%s)", (asString) => {
    const result = { id: "run-linked", view_url: "/workflow-runs/run-linked" };
    component = mount(ToolCallDisplay, { target: document.body, props: { toolCall: makeCompletedCall({ result: asString ? JSON.stringify(result) : result }), isLive: !asString } });
    openCall();
    expect(document.querySelector("a.result-link")?.textContent).toBe("Open result");
    expect(document.querySelector("a.result-link")?.getAttribute("href")).toBe("/workflow-runs/run-linked");
  });
  it.each(["//elsewhere.invalid", "/\n/elsewhere.invalid", "/\t\\elsewhere.invalid"])("rejects off-origin result addresses (%j)", (view_url) => {
    component = mount(ToolCallDisplay, { target: document.body, props: { toolCall: makeCompletedCall({ result: { view_url } }), isLive: false } });
    openCall();
    expect(document.querySelector(".tool-result")).not.toBeNull();
    expect(document.querySelector("a.result-link")).toBeNull();
  });

});

describe("readable edit arguments", () => {
  it("lets a person inspect the submitted replacement text", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeCompletedCall({ tool: "file_edit", summary: "notes.txt", arguments: {
        changes: [{ path: "notes.txt", edits: [{ type: "replace", old_text: "Before the edit", new_text: "After the edit" }] }],
      } }), isLive: false },
    });
    openCall("file_edit");
    expect(document.body.textContent).toContain("Before the edit");
    expect(document.body.textContent).toContain("After the edit");
    const details = document.querySelector("details.tool-arguments") as HTMLDetailsElement;
    flushSync(() => details.querySelector("summary")!.click());
    expect(details.open).toBe(true);
    expect(details.textContent).toContain("Before the edit");
    expect(details.textContent).toContain("After the edit");
    expect(details.textContent).not.toContain("[object Object]");
  });
});

describe("model replay evidence", () => {
  it.each([true, false])("shows what later turns receive (preview=%s)", (preview) => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeCompletedCall({ model_replay_truncated: preview, truncated: false }), isLive: false },
    });
    openCall();
    expect(document.querySelector(".model-delivery")?.textContent).toBe(
      preview ? "Later turns are given a preview of this result." : "Later turns are given this result in full.",
    );
  });

  const account = "tool call was cancelled when its turn was stopped. What it had done by then: "
    + "clicked link \"Scotland\" on https://en.wikipedia.org/wiki/United_Kingdom";
  const cutShort = (status: string) => makeCompletedCall({
    status,
    result: account,
    model_replay_truncated: false,
    truncated: false,
    execution: { outcome: "cancelled", stage: "unknown", completion: "unknown" },
  });

  it("does not offer an interrupted call's account as its full result", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: cutShort("interrupted"), isLive: false },
    });
    expect(callLine("read_file").getAttribute("aria-expanded")).toBe("true");
    expect(document.querySelector(".model-delivery")).toBeNull();
    expect(document.querySelector("[role=status]")?.textContent).toContain("Completion unconfirmed.");
    expect(document.body.textContent).toContain('clicked link "Scotland"');
  });

  it("does not offer a stopped call's account as its full result", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: cutShort("cancelled"), isLive: false },
    });
    openCall();
    expect(document.querySelector(".model-delivery")).toBeNull();
    expect(document.body.textContent).toContain('clicked link "Scotland"');
  });
});

describe("a call its turn's stop ended", () => {
  const stopped = (overrides: Partial<ToolCallView> = {}) => makeCompletedCall({
    tool: "python_execute",
    status: "cancelled",
    result: "tool call was cancelled when its turn was stopped",
    execution: { outcome: "cancelled", stage: "started", completion: "unknown" },
    ...overrides,
  });

  it("is said to have been stopped, with a mark of its own, and is not drawn as a call that went wrong", () => {
    component = mount(ToolCallDisplay, { target: document.body, props: { toolCall: stopped(), isLive: false } });

    const call = document.querySelector(".tool-call")!;
    expect(call.classList.contains("stopped")).toBe(true);
    expect(call.classList.contains("error")).toBe(false);
    expect(call.querySelector(".error-icon")).toBeNull();
    expect(call.querySelector(".stop-icon")).not.toBeNull();
    const said = call.querySelector("[role=status]")!;
    expect(said.textContent).toBe("Stopped part-way. It may not have finished.");
    expect(said.classList.contains("stopped")).toBe(true);
    // Nothing went wrong, so the call does not open itself to show a reason.
    expect(callLine("python_execute").getAttribute("aria-expanded")).toBe("false");
  });

  it("says a call the stop reached before it started did not run", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: {
        toolCall: stopped({ execution: { outcome: "cancelled", stage: "not_started", completion: "not_run" } }),
        isLive: false,
      },
    });

    expect(document.querySelector("[role=status]")?.textContent).toBe("Stopped before it ran.");
    expect(document.querySelector(".tool-call")?.classList.contains("error")).toBe(false);
  });
});

describe("opening the call", () => {
  it("keeps a successful call's result and arguments closed until its line is clicked", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeCompletedCall({ result: "file contents here" }), isLive: false },
    });
    const line = callLine("read_file");
    expect(line.getAttribute("aria-expanded")).toBe("false");
    expect(document.body.textContent).not.toContain("file contents here");
    expect(document.querySelector("details.tool-arguments")).toBeNull();

    flushSync(() => line.click());
    expect(line.getAttribute("aria-expanded")).toBe("true");
    expect(document.querySelector(".tool-result")!.textContent).toContain("file contents here");
    expect(document.querySelector("details.tool-arguments summary")!.textContent).toBe("Arguments");

    flushSync(() => line.click());
    expect(line.getAttribute("aria-expanded")).toBe("false");
    expect(document.querySelector(".tool-result")).toBeNull();
  });

  it("starts a failed call open so the reason shows without a click", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeErrorCall({ result: "Permission denied" }), isLive: false },
    });
    const line = callLine("write_file");
    expect(line.getAttribute("aria-expanded")).toBe("true");
    expect(document.querySelector("[role=status]")?.textContent).toBe("Call failed.");
    expect(document.querySelector(".tool-result")!.textContent).toContain("Permission denied");

    flushSync(() => line.click());
    expect(line.getAttribute("aria-expanded")).toBe("false");
    expect(document.querySelector(".tool-result")).toBeNull();
    expect(document.querySelector("[role=status]")?.textContent).toBe("Call failed.");
  });

  it("offers nothing to open when the call has no arguments and no result", () => {
    component = mount(ToolCallDisplay, {
      target: document.body,
      props: { toolCall: makeInProgressCall({ arguments: null }), isLive: true },
    });
    const line = document.querySelector<HTMLButtonElement>(".tool-call button")!;
    expect(line.textContent).toContain("read_file");
    expect(line.disabled).toBe(true);
    expect(line.hasAttribute("aria-expanded")).toBe(false);
  });

  it("remembers the person's choice for the call across a redraw", () => {
    const openStates = new Map<string, ToolCallOpenState>();
    const context = new Map<symbol, unknown>([[TOOL_CALL_OPEN_CONTEXT, openStates]]);
    const toolCall = makeCompletedCall({ call_id: "remembered" });
    component = mount(ToolCallDisplay, { target: document.body, props: { toolCall, isLive: false }, context });
    openCall();
    expect(openStates.get("remembered")?.detail).toBe(true);

    unmount(component);
    component = mount(ToolCallDisplay, { target: document.body, props: { toolCall, isLive: false }, context });
    expect(callLine("read_file").getAttribute("aria-expanded")).toBe("true");
    expect(document.querySelector(".tool-result")).not.toBeNull();
  });
});
