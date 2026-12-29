// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";
import RememberedAnswers from "../components/settings/RememberedAnswers.svelte";
import * as generated from "../protocol/client";
import * as topics from "../api/topics";

vi.mock("../protocol/client", () => ({
  listRememberedAnswers: vi.fn(), listTopicRememberedAnswers: vi.fn(), forgetRememberedAnswer: vi.fn(),
  getConversation: vi.fn(),
}));
vi.mock("../api/topics", () => ({ listTopics: vi.fn() }));

let component: ReturnType<typeof mount>;
afterEach(() => { unmount(component); document.body.innerHTML = ""; vi.resetAllMocks(); });
async function settle() {
  for (let i = 0; i < 12; i++) await new Promise(resolve => setTimeout(resolve, 0));
}
const lines = () => Array.from(document.querySelectorAll("li span")).map((line) => line.textContent?.replace(/\s+/g, " ").trim());

it("lists what is allowed without asking, where, and forgets one", async () => {
  vi.mocked(generated.listRememberedAnswers).mockResolvedValue({ answers: [
    { id: "a", subject: { kind: "tool_call", tool: "shell" }, remembered_for: { scope: "everywhere" }, remembered_at: "2026-11-29T10:00:00Z" },
    { id: "b", subject: { kind: "location", path: "/srv/notes", access: "read" }, remembered_for: { scope: "topic", topic_id: "t1" }, remembered_at: "2026-11-29T10:01:00Z" },
  ] });
  vi.mocked(topics.listTopics).mockResolvedValue([{ id: "t1", name: "Research" } as never]);
  vi.mocked(generated.forgetRememberedAnswer).mockResolvedValue();
  component = mount(RememberedAnswers, { target: document.body, props: {} });
  await settle();
  expect(lines()).toEqual(["Run shell everywhere", "Read /srv/notes in the topic Research"]);

  (document.querySelector("li button") as HTMLButtonElement).click();
  await settle();
  expect(generated.forgetRememberedAnswer).toHaveBeenCalledWith("a");
  expect(lines()).toEqual(["Read /srv/notes in the topic Research"]);
});

it("distinguishes an unchanged local script from any command with a remote login", async () => {
  vi.mocked(generated.listRememberedAnswers).mockResolvedValue({ answers: [
    { id: "a", subject: { kind: "resource", resource: { item: {
      kind: "administrator_command", command: [], script: "/opt/update", digest: "abcd",
    } } }, remembered_for: { scope: "everywhere" }, remembered_at: "2026-12-29T10:00:00Z" },
    { id: "b", subject: { kind: "resource", resource: { item: {
      kind: "administrator_command", command: [], destination: "sam@nas", login: "Storage", login_id: "internal-id",
    } } }, remembered_for: { scope: "everywhere" }, remembered_at: "2026-12-29T10:01:00Z" },
  ] });
  component = mount(RememberedAnswers, { target: document.body });
  await settle();
  const [script, commands] = lines();
  expect(script).toMatch(/script .*\/opt\/update.*abcd.*this computer.*without a stored login.*unchanged/);
  expect(commands).toMatch(/any administrator command.*sam@nas.*Storage/);
  expect(commands).not.toContain("internal-id");
});

it("shows arguments and the approved version of an executable script", async () => {
  vi.mocked(generated.listRememberedAnswers).mockResolvedValue({ answers: [
    { id: "c", subject: { kind: "resource", resource: { item: {
      kind: "administrator_command", command: ["/usr/sbin/service", "my daemon", "restart"],
      digest: "123456789abcde", destination: "desk",
    } } }, remembered_for: { scope: "everywhere" }, remembered_at: "2026-12-29T10:00:00Z" },
  ] });
  component = mount(RememberedAnswers, { target: document.body });
  await settle();
  const [command] = lines();
  expect(command).toMatch(/\/usr\/sbin\/service "my daemon" restart.*123456789abc.*desk.*unchanged/);
});

it("lists a topic's own answers", async () => {
  vi.mocked(generated.listTopicRememberedAnswers).mockResolvedValue({ answers: [] });
  component = mount(RememberedAnswers, { target: document.body, props: { topicId: "t1" } });
  await settle();
  expect(generated.listTopicRememberedAnswers).toHaveBeenCalledWith("t1");
  expect(document.body.textContent).toContain("No remembered answers in this topic.");
});

it("names the session an answer is kept for, in the install's list and the topic's", async () => {
  const answers = { answers: [
    { id: "a", subject: { kind: "unsandboxed" }, remembered_for: { scope: "session", session_id: "s1" }, remembered_at: "2026-11-29T10:00:00Z" },
    { id: "b", subject: { kind: "unsandboxed" }, remembered_for: { scope: "session", session_id: "s2" }, remembered_at: "2026-11-29T10:01:00Z" },
  ] };
  vi.mocked(generated.listRememberedAnswers).mockResolvedValue(answers as never);
  vi.mocked(generated.getConversation).mockImplementation(async (id: string) => {
    if (id === "s2") throw new Error("gone");
    return { messages: [{ role: "user", content: "Tidy the release notes" }] } as never;
  });
  component = mount(RememberedAnswers, { target: document.body, props: {} });
  await settle();
  expect(lines()).toEqual([
    "Run commands without the sandbox in the session “Tidy the release notes”",
    "Run commands without the sandbox in session s2",
  ]);
  unmount(component);

  vi.mocked(generated.listTopicRememberedAnswers).mockResolvedValue({ answers: [answers.answers[0]] } as never);
  component = mount(RememberedAnswers, { target: document.body, props: { topicId: "t1" } });
  await settle();
  expect(lines()).toEqual(["Run commands without the sandbox in the session “Tidy the release notes”"]);
});

it("identifies each grant before its session name loads", async () => {
  vi.mocked(generated.listTopicRememberedAnswers).mockResolvedValue({ answers: [
    { id: "a", subject: { kind: "unsandboxed" }, remembered_for: { scope: "session", session_id: "s1" }, remembered_at: "2026-11-29T10:00:00Z" },
    { id: "b", subject: { kind: "unsandboxed" }, remembered_for: { scope: "session", session_id: "s2" }, remembered_at: "2026-11-29T10:01:00Z" },
    { id: "c", subject: { kind: "unsandboxed" }, remembered_for: { scope: "topic", topic_id: "t1" }, remembered_at: "2026-11-29T10:02:00Z" },
  ] } as never);
  vi.mocked(generated.getConversation).mockImplementation(() => new Promise(() => {}));
  component = mount(RememberedAnswers, { target: document.body, props: { topicId: "t1" } });
  await settle();

  expect(lines()).toEqual([
    "Run commands without the sandbox in session s1",
    "Run commands without the sandbox in session s2",
    "Run commands without the sandbox in this topic",
  ]);
  const targets = Array.from(document.querySelectorAll("li button"), (button) =>
    button.getAttribute("aria-label"),
  );
  expect(targets).toEqual(lines().map(line => `Forget “${line}”`));
});

it("says whose work an agent's answer leaves out", async () => {
  vi.mocked(generated.listRememberedAnswers).mockResolvedValue({ answers: [
    { id: "a", subject: { kind: "tool_call", tool: "shell" }, remembered_for: { scope: "everywhere" },
      leaves_out: ["s1", "s0"], remembered_at: "2026-12-20T10:00:00Z" },
    { id: "b", subject: { kind: "tool_call", tool: "shell" }, remembered_for: { scope: "everywhere" },
      leaves_out: ["s2"], remembered_at: "2026-12-20T10:01:00Z" },
  ] } as never);
  vi.mocked(generated.getConversation).mockImplementation(async (id: string) => {
    if (id === "s2") throw new Error("gone");
    return { messages: [{ role: "user", content: "Review the queue" }] } as never;
  });
  component = mount(RememberedAnswers, { target: document.body, props: {} });
  await settle();
  expect(lines()).toEqual([
    "Run shell everywhere, except in the work of the agent that answered (the session “Review the queue” and every other session in the same work tree)",
    "Run shell everywhere, except in the work of the agent that answered (session s2 and every other session in the same work tree)",
  ]);
});
