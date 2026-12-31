import { IDBFactory } from "fake-indexeddb";
import { flushSync } from "svelte";
import { createClassComponent } from "svelte/legacy";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import WorkflowBoardView from "../components/WorkflowBoardView.svelte";
import { openShelf } from "../kept-in-browser";
import type { BoardPostRequest } from "../protocol/BoardPostRequest";
import type { WorkflowBoard } from "../protocol/WorkflowBoard";
import type { WorkflowRunDetailResponse } from "../protocol/WorkflowRunDetailResponse";
import { forgetBoardDrafts, keepBoardDrafts } from "../stores/board-drafts";

const board: WorkflowBoard = {
  directory: { run_id: "run", addressed_turns: "next_turn", members: [
    { id: "me", address: "operator", responsibility: "Review", role: { kind: "operator" }, available: true },
  ] },
  ended: false, followers: [], deliveries: [],
  posts: [{
    id: "proof", run_id: "run", author_id: "me", seq: 1, source: { surface: "operator" },
    posted_at: "2026-12-30T00:00:00Z",
    post: { request_id: "first", destination: { kind: "open", title: "Proof" }, body: "Send today?", addressed: [] },
  }],
};

const worker = (id: string, address: string, responsibility: string, available = true) =>
  ({ id, address, responsibility, available, role: { kind: "worker" as const, worker_id: id } });
// The person asked both workers on the board. One answered there, and the
// other then put a question of their own to the person in private.
const team: WorkflowBoard = {
  ...board,
  directory: {
    ...board.directory,
    members: [
      ...board.directory.members,
      worker("press", "printer", "Runs the press"),
      worker("copy", "writer", "Prepares the copy"),
      worker("old", "courier", "Delivers the papers", false),
    ],
  },
  posts: [
    {
      ...board.posts[0],
      post: { ...board.posts[0].post, addressed: [
        { kind: "question", member_id: "press" }, { kind: "question", member_id: "copy" },
      ] },
    },
    {
      ...board.posts[0], id: "yes", author_id: "press", seq: 2, source: { surface: "agent" },
      post: { request_id: "second", destination: { kind: "discussion", discussion_id: "proof" }, body: "Yes, by noon.", addressed: [], answers: "proof" },
    },
    {
      ...board.posts[0], id: "aside", author_id: "copy", seq: 3, source: { surface: "agent" },
      post: { request_id: "third", destination: { kind: "direct" }, body: "May I name the source?", addressed: [{ kind: "question", member_id: "me" }], reply_to: "proof" },
    },
  ],
  deliveries: [
    { run_id: "run", post_id: "proof", member_id: "press", reason: "question", delivery: { kind: "sent", turn_id: "t1", notice_only: false }, answer_post_id: "yes" },
    { run_id: "run", post_id: "proof", member_id: "copy", reason: "question", delivery: { kind: "waiting" } },
    { run_id: "run", post_id: "yes", member_id: "me", reason: "mention", delivery: { kind: "inbox", at: "2026-12-30T00:01:00Z" } },
    { run_id: "run", post_id: "aside", member_id: "me", reason: "question", delivery: { kind: "inbox", at: "2026-12-30T00:02:00Z" } },
  ],
};

const detail = () => ({ run: { id: "run", state: "running" } } as WorkflowRunDetailResponse);
let page: ReturnType<typeof show> | undefined;
function show() {
  return createClassComponent({ component: WorkflowBoardView, target: document.body, props: { detail: detail() } });
}
function signal() {
  flushSync(() => page!.$set({ detail: detail() }));
}
const reply = () => document.querySelector("textarea")!;
function write(body: string) {
  reply().value = body;
  flushSync(() => reply().dispatchEvent(new Event("input", { bubbles: true })));
}
function send() {
  flushSync(() => document.querySelector("form")!.requestSubmit());
}
async function reload() {
  page?.$destroy();
  forgetBoardDrafts();
  const shelf = (await openShelf("reader"))!;
  keepBoardDrafts(shelf)(await shelf.entries());
  page = show();
  await vi.waitFor(() => expect(reply()).toBeTruthy());
}

beforeEach(() => {
  history.replaceState(null, "", "/workflow-runs/run#board/proof");
  HTMLElement.prototype.scrollIntoView = vi.fn();
  vi.stubGlobal("indexedDB", new IDBFactory());
  // Hold back cross-tab notifications until after the network reply.
  vi.stubGlobal("BroadcastChannel", undefined);
  localStorage.clear();
});
afterEach(() => {
  page?.$destroy();
  page = undefined;
  forgetBoardDrafts();
  document.body.replaceChildren();
  vi.unstubAllGlobals();
});

it("shows each read during a burst and keeps a later decision to follow", async () => {
  const first = Promise.withResolvers<Response>();
  const older = Promise.withResolvers<Response>();
  const following = { ...board, followers: [{ member_id: "me", discussion_id: "proof" }] };
  let reads = 0;
  vi.stubGlobal("fetch", async (_url: string, init: RequestInit) => {
    if (init.method === "POST") return Response.json(following);
    if (++reads === 1) return first.promise;
    if (reads === 2) return older.promise;
    throw new Error("Offline");
  });
  page = show();
  flushSync();
  signal();
  first.resolve(Response.json(board));
  await vi.waitFor(() => expect(document.body.textContent).toContain("Send today?"));
  await vi.waitFor(() => expect(reads).toBeGreaterThan(1));
  document.querySelector("button")!.click();
  await vi.waitFor(() => expect(document.body.textContent).toContain("Leave"));
  older.resolve(Response.json(board));
  await vi.waitFor(() => expect(document.body.textContent).toContain("Offline"));
  expect(document.body.textContent).toContain("Leave");
});

it.each([200, 429])("a late response (%i) leaves a newer draft from another tab intact", async status => {
  const response = Promise.withResolvers<Response>();
  let pending!: BoardPostRequest;
  vi.stubGlobal("fetch", async (_url: string, init: RequestInit) => {
    if (init.method === "GET") return Response.json(board);
    pending = JSON.parse(String(init.body));
    return response.promise;
  });
  await reload();
  write("Tomorrow");
  send();
  const other = (await openShelf("reader"))!;
  const [key] = [...(await other.entries()).keys()];
  other.put(key, { title: "", body: "New printer" });
  response.resolve(status === 200
    ? Response.json({ post: { ...board.posts[0], id: "reply", post: pending }, goes_to: [], deliveries: [] })
    : new Response("Try later", { status }));
  await vi.waitFor(() => expect(document.body.textContent).not.toContain("Posting…"));
  await reload();
  expect(reply().value).toBe("New printer");
});

// Open the page at a place on the team's board, and keep what it sends.
async function visit(place: string, shown = team) {
  const requests: BoardPostRequest[] = [];
  vi.stubGlobal("fetch", async (_url: string, init: RequestInit) => {
    if (init.method === "GET") return Response.json(shown);
    const post: BoardPostRequest = JSON.parse(String(init.body));
    requests.push(post);
    return Response.json({
      post: { ...board.posts[0], id: `sent-${requests.length}`, seq: 3 + requests.length, post },
      already_sent: false, goes_to: [], following: false, addressed_turns: "next_turn", deliveries: [],
    });
  });
  history.replaceState(null, "", `/workflow-runs/run#board/${place}`);
  page = show();
  await vi.waitFor(() => expect(document.querySelector("nav")).toBeTruthy());
  return requests;
}
const all = (selector: string) => [...document.querySelectorAll<HTMLElement>(selector)];
const button = (name: string) => all("button").find(item => item.textContent?.trim() === name)!;
// Each character reaches the field as a keyboard sends it.
function type(text: string) {
  for (const data of text) {
    reply().setRangeText(data, reply().selectionStart, reply().selectionEnd, "end");
    flushSync(() => reply().dispatchEvent(new InputEvent("input", { bubbles: true, data, inputType: "insertText" })));
  }
}

it("addresses the members a person chooses, and nobody in quoted text", async () => {
  const requests = await visit("proof");
  // Found by what they do. Nobody can choose a worker that has finished.
  type("Ask @press");
  expect(all('[role="option"]').map(item => item.id)).toEqual(["board-member-press"]);
  flushSync(() => all('[role="option"]')[0].click());
  await vi.waitFor(() => expect(reply().value).toBe("Ask @printer "));
  flushSync(() => all('form input[type="checkbox"]')[0].click());
  reply().setSelectionRange(reply().value.length, reply().value.length);
  type("and @writer too");
  send();
  await vi.waitFor(() => expect(requests).toHaveLength(1));
  expect(requests[0].body).toBe("Ask @printer and @writer too");
  expect(requests[0].addressed).toEqual([
    { kind: "question", member_id: "press" }, { kind: "mention", member_id: "copy" },
  ]);
  expect(requests[0].destination).toEqual({ kind: "discussion", discussion_id: "proof" });

  await vi.waitFor(() => expect(reply().value).toBe(""));
  write("The note said “ask @printer first”.");
  send();
  await vi.waitFor(() => expect(requests).toHaveLength(2));
  expect(requests[1].addressed).toEqual([]);
});

it("offers no worker that has finished", async () => {
  await visit("proof");
  flushSync(() => button("Address someone").click());
  expect(all('[role="option"]').map(item => item.id)).toEqual(["board-member-press", "board-member-copy"]);
});

it("takes a private question from the inbox to an answer that settles it", async () => {
  const requests = await visit("inbox");
  const question = all("a").find(item => item.textContent?.includes("May I name the source?"))!;
  expect(question.getAttribute("href")).toBe("/workflow-runs/run#board/private/copy/aside");
  history.replaceState(null, "", question.getAttribute("href"));
  flushSync(() => window.dispatchEvent(new HashChangeEvent("hashchange")));
  expect(document.querySelectorAll("article")).toHaveLength(1);
  flushSync(() => button("Answer").click());
  write("Not yet.");
  send();
  await vi.waitFor(() => expect(requests).toHaveLength(1));
  expect(requests[0]).toMatchObject({
    destination: { kind: "direct" }, body: "Not yet.", answers: "aside",
    addressed: [{ kind: "mention", member_id: "copy" }],
  });
});

it("asks a member in private when the person needs an answer", async () => {
  const requests = await visit("private/press");
  write("Is the ink dry?");
  flushSync(() => all('form input[type="checkbox"]')[0].click());
  send();
  await vi.waitFor(() => expect(requests).toHaveLength(1));
  expect(requests[0].destination).toEqual({ kind: "direct" });
  expect(requests[0].addressed).toEqual([{ kind: "question", member_id: "press" }]);
});

it("shows an asker who still owes an answer and links to the one that came", async () => {
  await visit("asked");
  const answers = all(".entries a").filter(item => item.getAttribute("href")?.endsWith("/yes"));
  expect(answers).toHaveLength(1);
  const outcomes = all(".entries p.meta").map(item => item.textContent ?? "");
  expect(outcomes.find(text => text.includes("printer"))).toContain("Answered");
  expect(outcomes.find(text => text.includes("writer"))).not.toContain("Answered");
});

it("tells whoever asks a member with no way to post that no answer can come", async () => {
  const members = team.directory.members.map(member => ({ ...member, cannot_post: member.id === "copy" }));
  const mute = { ...team, directory: { ...team.directory, members } };
  const told = () => all("form").some(item => item.textContent?.includes("no way to post"));
  await visit("private/press", mute);
  flushSync(() => all('form input[type="checkbox"]')[0].click());
  expect(told()).toBe(false);
  page!.$destroy();

  const sent = await visit("private/copy", mute);
  write("Is the caption right?");
  expect(told()).toBe(false);
  flushSync(() => all('form input[type="checkbox"]')[0].click());
  expect(told()).toBe(true);
  // They can still be asked.
  send();
  await vi.waitFor(() => expect(sent).toHaveLength(1));
  page!.$destroy();

  await visit("asked", mute);
  const outcomes = all(".entries p.meta").map(item => item.textContent ?? "");
  expect(outcomes.find(text => text.includes("writer"))).toContain("Can’t answer");
  expect(outcomes.find(text => text.includes("printer"))).toContain("Answered");
});

it.each([
  "The note said “ask @printer first”. ",
  "The note said \"ask @printer first\". ",
  "It said 'don't wait, ask @printer first'. ",
  "He wrote «ask @printer first». ",
  "Run `tell @printer now` first. ",
  "> @writer please check",
  "Their words:\n```\nask @printer first\n```\n",
])("addresses nobody named in quoted text as it is typed: %s", async text => {
  const requests = await visit("proof");
  type(text);
  send();
  await vi.waitFor(() => expect(requests).toHaveLength(1));
  expect(requests[0].body).toBe(text);
  expect(requests[0].addressed).toEqual([]);
});

it("addresses nobody named in pasted text, whatever is typed after it", async () => {
  const requests = await visit("proof");
  const pasted = "They said to ask @printer";
  reply().setRangeText(pasted, 0, 0, "end");
  flushSync(() => reply().dispatchEvent(
    new InputEvent("input", { bubbles: true, data: pasted, inputType: "insertFromPaste" }),
  ));
  type(" first");
  send();
  await vi.waitFor(() => expect(requests).toHaveLength(1));
  expect(requests[0].addressed).toEqual([]);
});

it.each([
  "Don't wait for the writers' room. @writer please check",
  "They said “ask first”, so @writer please check",
  "\"Noon\" is what they said. @writer please check",
  "> Is it noon?\n@writer please check",
])("addresses a member named in the person's own words beside a quotation: %s", async text => {
  const requests = await visit("proof");
  type(text);
  send();
  await vi.waitFor(() => expect(requests).toHaveLength(1));
  expect(requests[0].addressed).toEqual([{ kind: "mention", member_id: "copy" }]);
});

it.each([["press", 1], ["", 0]])("lets a person take back a member who finishes before they post (%s left)", async (left, choices) => {
  const requests = await visit("proof");
  type("@writer hello");
  const members = team.directory.members.map(member =>
    member.role.kind === "worker" ? { ...member, available: member.id === left } : member);
  const stillOpen = fetch;
  vi.stubGlobal("fetch", async (url: string, init: RequestInit) => init.method === "GET"
    ? Response.json({ ...team, directory: { ...team.directory, members } }) : stillOpen(url, init));
  signal();
  await vi.waitFor(() => expect(document.querySelector("form")!.textContent).toContain("has finished"));
  expect(all("button").filter(item => item.textContent?.trim() === "Address someone")).toHaveLength(choices);
  expect(reply().value).toBe("@writer hello");
  flushSync(() => button("Remove").click());
  send();
  await vi.waitFor(() => expect(requests).toHaveLength(1));
  expect(requests[0].addressed).toEqual([]);
});
