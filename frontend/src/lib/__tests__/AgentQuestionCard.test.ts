// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import AgentQuestionCard from "../components/AgentQuestionCard.svelte";
import type { AgentQuestion } from "../protocol/AgentQuestion";
import { writeDraftText, forgetDraftsForTest } from "../stores/drafts";
import { forgetAnswers } from "../stores/question-drafts";

const original: AgentQuestion = {
  id: "destination", agent_id: "travel", thread_id: "thread", turn_id: "turn",
  session_id: "session", asked_at: "2026-12-12T10:00:00Z", revision: 1,
  waiting: true, drafting: false, timed_out: false, progress: { status: "open" },
  wording: { question: "Where would you like to go?", multiple: true, suggestions: [
    { label: "Bath", explanation: "Closest" }, { label: "York", explanation: "Direct train" },
  ] },
};
let card: ReturnType<typeof mount> | undefined;
function show(question = original) {
  if (card) unmount(card);
  card = mount(AgentQuestionCard, { target: document.body, props: { question, refresh: vi.fn(), besideComposer: true } });
  flushSync();
}
function requests() {
  const fetch = vi.fn(async (_path: string, _init: RequestInit) => new Response(JSON.stringify(original)));
  vi.stubGlobal("fetch", fetch);
  show();
  return () => fetch.mock.calls.map(([path, init]) => [path, JSON.parse(String(init.body))]);
}
afterEach(() => {
  if (card) unmount(card);
  card = undefined;
  forgetAnswers();
  forgetDraftsForTest();
  document.body.replaceChildren();
  vi.unstubAllGlobals();
});

it("waits for a selection and sends several choices together only on submission", async () => {
  const sent = requests();
  const submit = document.querySelector<HTMLButtonElement>("button[type=submit]")!;
  expect(submit.disabled).toBe(true);
  for (const choice of document.querySelectorAll<HTMLInputElement>("input[type=checkbox]")) {
    expect(choice.checked).toBe(false);
    choice.click();
    flushSync();
  }
  expect(submit.disabled).toBe(false);
  submit.click();
  await vi.waitFor(() => expect(sent()).toEqual([
    ["/api/agent-questions/destination", { action: "begin", revision: 1 }],
    ["/api/agent-questions/destination", { action: "send", revision: 1, answer: { kind: "choices", indices: [0, 1] } }],
  ]));
});

it("keeps a written answer across a revision, drops changed choices and targets a keyboard yes", async () => {
  const sent = requests();
  document.querySelector<HTMLInputElement>("input")!.click();
  flushSync();
  const input = document.querySelector("textarea")!;
  input.value = "yes";
  input.dispatchEvent(new Event("input", { bubbles: true }));
  flushSync();
  show({ ...original, revision: 2, drafting: true, wording: {
    ...original.wording, question: "Would York be too far?", suggestions: original.wording.suggestions.slice(1),
  } });
  expect(document.querySelector<HTMLInputElement>("input")!.checked).toBe(false);
  const revised = document.querySelector("textarea")!;
  expect(revised.value).toBe("yes");
  revised.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", ctrlKey: true, bubbles: true }));
  await vi.waitFor(() => expect(sent().at(-1)).toEqual([
    "/api/agent-questions/destination", { action: "send", revision: 2, answer: { kind: "text", text: "yes" } },
  ]));
});

it("can direct a message to one question without losing a later edit", async () => {
  const sent = requests();
  const useMessage = () => Array.from(document.querySelectorAll("button"))
    .find(b => b.textContent?.includes("my message"));
  flushSync(() => writeDraftText(original.session_id, "yes"));
  useMessage()!.click();
  flushSync(() => writeDraftText(original.session_id, "another thought"));
  await vi.waitFor(() => expect(sent()).toEqual([
    ["/api/agent-questions/destination", {action: "send", revision: 1, answer: {kind: "text", text: "yes"}}],
  ]));
  await vi.waitFor(() => expect(useMessage()?.disabled).toBe(false));
  useMessage()!.click();
  await vi.waitFor(() => expect(sent()[1]?.[1].answer.text).toBe("another thought"));
});
