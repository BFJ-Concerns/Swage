// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";
import ToolCallDisplay from "../components/ToolCallDisplay.svelte";
import { REFUSED_QUESTIONS_CONTEXT, RefusedQuestions } from "../refused-questions.svelte";
import * as generated from "../protocol/client";
import * as operator from "../api/operator";
import type { ApprovalSummary } from "../protocol/ApprovalSummary";
import type { ToolCallView } from "../types";

vi.mock("../protocol/client", () => ({ listPendingQuestions: vi.fn() }));
vi.mock("../api/operator", () => ({ approvePendingAction: vi.fn(), rejectPendingAction: vi.fn() }));

let component: ReturnType<typeof mount> | undefined;
afterEach(() => {
  if (component) unmount(component);
  component = undefined;
  document.body.replaceChildren();
  vi.resetAllMocks();
});

const call: ToolCallView = {
  call_id: "c1", tool: "shell", arguments: { command: "sudo reboot", timeout: 5 }, result: "Refused",
  status: "rejected", duration_ms: 1, truncated: false, total_bytes: null,
};
const question = {
  id: "q1", session_id: "s1", agent_id: "gateway",
  subject: { kind: "resource", resource: { item: { kind: "administrator" } } },
  offered: ["once", "session"], tool_name: "shell",
  // The record keeps an object's keys in its own order.
  tool_arguments: { timeout: 5, command: "sudo reboot" },
  prompt: "May the agent restart this machine?",
} as ApprovalSummary;

function show(toolCall: ToolCallView): void {
  component = mount(ToolCallDisplay, {
    target: document.body,
    props: { toolCall, isLive: false },
    context: new Map([[REFUSED_QUESTIONS_CONTEXT, new RefusedQuestions(() => "s1")]]),
  });
}
async function settle(): Promise<void> {
  for (let i = 0; i < 6; i++) await new Promise((resolve) => setTimeout(resolve, 0));
}
const button = (name: string) =>
  Array.from(document.querySelectorAll("button")).find((candidate) => candidate.textContent?.trim() === name);

it("puts a refused question again on the call it stopped, and says once it is allowed", async () => {
  vi.mocked(generated.listPendingQuestions).mockResolvedValue({ approvals: [question] });
  vi.mocked(operator.approvePendingAction).mockResolvedValue();
  show(call);
  await settle();
  expect(generated.listPendingQuestions).toHaveBeenCalledWith(null, "s1");

  button("Allow after all")!.click();
  await settle();
  expect(document.body.textContent).toContain("May the agent restart this machine?");
  button("Allow")!.click();
  await settle();
  expect(operator.approvePendingAction).toHaveBeenCalledWith("q1", "approval card", "once");
  expect(document.body.textContent).toContain("Allowed. The agent has been told");
});

it("offers nothing on a call that met no question", async () => {
  vi.mocked(generated.listPendingQuestions).mockResolvedValue({ approvals: [question] });
  show({ ...call, arguments: { command: "ls" } });
  await settle();
  expect(button("Allow after all")).toBeUndefined();
});

it("asks for nothing where every call went well", async () => {
  show({ ...call, status: "success" });
  await settle();
  expect(generated.listPendingQuestions).not.toHaveBeenCalled();
});
