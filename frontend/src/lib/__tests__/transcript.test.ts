import { expect, it } from "vitest";
import { transcript, transcriptText } from "../transcript";
import type { MessageView, ToolCallView } from "../types";

const timestamp = "2026-12-26T13:00:00Z";
const call: ToolCallView = {
  call_id: "read", tool: "original", arguments: "original arguments",
  admitted_as: { tool: "file_read", arguments: "masked value" },
  status: "success", result: "contents", duration_ms: 10, total_bytes: 8, truncated: false,
};
const messages: MessageView[] = [
  { role: "user", content: "Question", submitted_content: "Before editing", timestamp },
  { role: "user", origin: "schedule", content: "Scheduled brief", timestamp },
  { role: "assistant", content: "My **answer**", timestamp, parts: [
    { type: "text", text: "My " },
    { type: "reasoning", text: "Reasoning here" },
    { type: "tool_call", call },
    { type: "tool_call", call: { ...call, call_id: "helper", admitted_as: null, tool: "delegate", result: "Findings" } },
    { type: "text", text: "**answer**" },
  ] },
  { role: "user", origin: "delegation", content: "Helper finished", timestamp },
];
const defaults = { messages: true, reasoning: false, tools: false, subagents: false };

it("keeps the visible text and its Markdown, excluding other origins and hidden details", () => {
  const output = transcriptText(transcript("Main thread", messages, defaults), true);
  expect(output).toBe("# Main thread\n\n## You\n\nQuestion\n\n## Assistant\n\nMy **answer**\n");
});

it("keeps the order of reasoning and calls without pulling in subagent work or original arguments", () => {
  const output = transcriptText(transcript("Branch", messages, { ...defaults, reasoning: true, tools: true }), false);
  expect(output).toMatch(/My [^]*Reasoning here[^]*file_read[^]*masked value[^]*contents[^]*\*\*answer\*\*/);
  expect(output).not.toMatch(/Findings|Helper finished|original/);
});

it("can save subagent requests, results and notices alone", () => {
  const output = transcriptText(transcript("Branch", messages, { ...defaults, subagents: true, messages: false }), true);
  expect(output).toContain("Findings");
  expect(output).toContain("Helper finished");
  expect(output).not.toMatch(/Question|answer|Reasoning|file_read/);
});

it("marks pictures without embedding their addresses", () => {
  const image: MessageView = { role: "user", content: "", timestamp, attachments: [{ kind: "image_url", url: "private" }] };
  expect(transcriptText(transcript("Session", [image], defaults), false)).toBe("Session\n\nYou\n\n[Picture]\n");
});
