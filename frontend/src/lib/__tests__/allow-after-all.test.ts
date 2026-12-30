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
  asked_in_turn: "t1",
} as ApprovalSummary;

let refused: RefusedQuestions;
function show(toolCall: ToolCallView, turnId = "t1"): void {
  refused = new RefusedQuestions(() => "s1");
  component = mount(ToolCallDisplay, {
    target: document.body,
    props: { toolCall, turnId, isLive: false },
    context: new Map([[REFUSED_QUESTIONS_CONTEXT, refused]]),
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
  expect(operator.approvePendingAction).toHaveBeenCalledWith("q1", "approval card", "once", true);
  expect(document.body.textContent).toContain("The agent has been told");
});

it("matches a refused call by tool_call_id even when arguments were rewritten, and distinguishes identical calls", async () => {
  const firstQuestion = {
    ...question,
    id: "q-first",
    tool_call_id: "c-first",
    tool_arguments: { command: "rewritten-by-hook" },
    prompt: "First refused call prompt",
  } as ApprovalSummary;
  const secondQuestion = {
    ...question,
    id: "q-second",
    tool_call_id: "c-second",
    prompt: "Second refused call prompt",
  } as ApprovalSummary;
  vi.mocked(generated.listPendingQuestions).mockResolvedValue({
    approvals: [firstQuestion, secondQuestion],
  });

  show({ ...call, call_id: "c-first" });
  await settle();
  button("Allow after all")!.click();
  await settle();
  expect(document.body.textContent).toContain("First refused call prompt");
  expect(document.body.textContent).not.toContain("Second refused call prompt");

  unmount(component!);
  component = undefined;
  document.body.replaceChildren();

  show({ ...call, call_id: "c-second" });
  await settle();
  button("Allow after all")!.click();
  await settle();
  expect(document.body.textContent).toContain("Second refused call prompt");
  expect(document.body.textContent).not.toContain("First refused call prompt");
});

it("tells the person a schedule refusal was allowed for later runs rather than resuming an agent", async () => {
  const scheduleQuestion = {
    ...question,
    id: "q-sched",
    schedule_id: "sched-1",
    offered: ["schedule"],
    prompt: "Allow schedule to run?",
  } as ApprovalSummary;
  vi.mocked(generated.listPendingQuestions).mockResolvedValue({ approvals: [scheduleQuestion] });
  vi.mocked(operator.approvePendingAction).mockResolvedValue();
  show(call);
  await settle();

  button("Allow after all")!.click();
  await settle();
  button("Allow")!.click();
  await settle();
  expect(operator.approvePendingAction).toHaveBeenCalledWith(
    "q-sched",
    "approval card",
    "schedule",
    true,
  );
  expect(document.body.textContent).toContain("Allowed for later runs of this schedule.");
  expect(document.body.textContent).not.toContain("The agent has been told");
});

it("shows that a call left waiting was allowed afterwards without marking it as failed", async () => {
  show({
    ...call,
    status: "approved",
    execution: { outcome: "refused", stage: "not_started", completion: "not_run" },
  });
  await settle();
  expect(document.body.textContent).toContain("Allowed afterwards. The call did not run.");
  expect(button("Allow after all")).toBeUndefined();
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

it("offers nothing for the same call refused in another turn", async () => {
  vi.mocked(generated.listPendingQuestions).mockResolvedValue({ approvals: [question] });
  show(call, "t0");
  await settle();
  expect(button("Allow after all")).toBeUndefined();
});

it("says that a waiting call was refused once its question is", async () => {
  vi.mocked(generated.listPendingQuestions).mockResolvedValue({ approvals: [] });
  show({ ...call, status: "waiting" });
  await settle();
  expect(document.body.textContent).toContain("Left with you to answer.");

  vi.mocked(generated.listPendingQuestions).mockResolvedValue({ approvals: [question] });
  refused.readAgain();
  await settle();
  expect(document.body.textContent).not.toContain("Left with you");
  expect(document.body.textContent).toContain("Not allowed. The call did not run.");
  expect(button("Allow after all")).toBeDefined();
});

it("keeps a one-time folder approval for a schedule's resumed turn out of later runs", async () => {
  const args = { command: "touch /srv/notes/today" };
  const folder: ApprovalSummary = {
    ...question,
    subject: { kind: "location", path: "/srv/notes", access: "write" },
    offered: ["schedule", "once"],
    once_duration: "resumed_turn",
    schedule_id: "sched-1",
    tool_arguments: args,
    prompt: "Allow writing in /srv/notes?",
  };
  vi.mocked(generated.listPendingQuestions).mockResolvedValue({ approvals: [folder] });
  vi.mocked(operator.approvePendingAction).mockResolvedValue();
  show({ ...call, arguments: args });
  await settle();
  button("Allow after all")!.click();
  await settle();
  const choice = document.querySelector("select")!;
  choice.value = "once";
  choice.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  button("Allow")!.click();
  await settle();
  expect(operator.approvePendingAction).toHaveBeenCalledWith("q1", "approval card", "once", true);
  expect(document.body.textContent).not.toContain("later runs");
  expect(document.body.textContent).toMatch(/Allowed.*turn/i);
});

it("keeps a call-bound folder approval with its call even when a turn asked", async () => {
  const folder: ApprovalSummary = {
    ...question,
    subject: { kind: "location", path: "/srv/notes", access: "write" },
    prompt: "Allow writing in /srv/notes?",
  };
  vi.mocked(generated.listPendingQuestions).mockResolvedValue({ approvals: [folder] });
  vi.mocked(operator.approvePendingAction).mockResolvedValue();
  show(call);
  await settle();
  button("Allow after all")!.click();
  await settle();
  expect(document.querySelector("option")?.textContent).toBe("just this once");
  button("Allow")!.click();
  await settle();
  expect(document.body.textContent).toContain("Allowed just this once.");
  expect(document.body.textContent).not.toContain("turn your answer starts");
});
