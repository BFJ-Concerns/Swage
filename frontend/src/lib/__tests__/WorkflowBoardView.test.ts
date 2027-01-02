import { IDBFactory } from "fake-indexeddb";
import { flushSync } from "svelte";
import { createClassComponent } from "svelte/legacy";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import WorkflowBoardView from "../components/WorkflowBoardView.svelte";
import { readableText } from "./readable-text";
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

const detail = (journal: WorkflowRunDetailResponse["journal"] = []) =>
  ({ journal, run: { id: "run", state: "running" } } as WorkflowRunDetailResponse);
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
const button = (name: string) =>
  all("button").find(item => (item.getAttribute("aria-label") ?? item.textContent?.trim()) === name)!;
const addressing = () => all("button").flatMap(item => /^Don’t address (.+)/.exec(item.getAttribute("aria-label") ?? "")?.[1] ?? []);
const offers = () => all('[role="option"]').map(item => /@\S+/.exec(item.textContent ?? "")?.[0]);
const tick = (name: string) => flushSync(() =>
  all("label").find(item => item.textContent?.trim() === name)!.querySelector("input")!.click());
/** Press a key in the message, and say whether the page left it to the browser. */
function press(key: string) {
  const event = new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true });
  flushSync(() => reply().dispatchEvent(event));
  return !event.defaultPrevented;
}
// Each character reaches the field as a keyboard sends it.
function type(text: string) {
  for (const data of text) {
    if (!press(data === "\n" ? "Enter" : data)) continue;
    reply().setRangeText(data, reply().selectionStart, reply().selectionEnd, "end");
    flushSync(() => reply().dispatchEvent(new InputEvent("input", { bubbles: true, data, inputType: "insertText" })));
  }
}

it("addresses the members a person chooses, and nobody in quoted text", async () => {
  const requests = await visit("proof");
  // Found by what they do. Nobody can choose a worker that has finished.
  type("Ask @press");
  expect(offers()).toEqual(["@printer"]);
  flushSync(() => all('[role="option"]')[0].click());
  await vi.waitFor(() => expect(reply().value).toBe("Ask @printer "));
  tick("Needs an answer");
  reply().setSelectionRange(reply().value.length, reply().value.length);
  type("and @writer");
  press("ArrowDown");
  press("Enter");
  await vi.waitFor(() => expect(reply().value).toBe("Ask @printer and @writer "));
  expect(addressing()).toEqual(["printer", "writer"]);
  reply().setSelectionRange(reply().value.length, reply().value.length);
  type("too");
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
  expect(offers()).toEqual(["@printer", "@writer"]);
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
  tick("I need an answer");
  send();
  await vi.waitFor(() => expect(requests).toHaveLength(1));
  expect(requests[0].destination).toEqual({ kind: "direct" });
  expect(requests[0].addressed).toEqual([{ kind: "question", member_id: "press" }]);
});

it.each(["private", "private/press"])("says before anything is written how far a private message can travel (%s)", async place => {
  await visit(place);
  const sentences = readableText().split(".");
  const told = (...parts: RegExp[]) => sentences.some(sentence => parts.every(part => part.test(sentence)));
  // Each way out, with who it reaches.
  expect(told(/\bevent\b/, /\b(every|any)(one|body)\b/, /\brun\b/)).toBe(true);
  expect(told(/\breply\b/, /\bworkflow\b/, /\bpass\b/)).toBe(true);
  expect(told(/\bagents\b/i, /\bconversations\b/)).toBe(true);
  expect(told(/\bagents\b/i, /\bread this board for you\b/)).toBe(true);
});

it("shows an asker who still owes an answer and links to the one that came", async () => {
  await visit("asked");
  const answers = all("a").filter(item => item.getAttribute("href")?.endsWith("/yes"));
  expect(answers).toHaveLength(1);
  const outcomes = all("p").map(item => item.textContent ?? "");
  expect(outcomes.find(text => text.includes("printer"))).toContain("Answered");
  expect(outcomes.find(text => text.includes("writer"))).not.toContain("Answered");
});

it("tells whoever asks a member with no way to post that no answer can come", async () => {
  const members = team.directory.members.map(member => ({ ...member, cannot_post: member.id === "copy" }));
  const mute = { ...team, directory: { ...team.directory, members } };
  const told = () => all("form").some(item => item.textContent?.includes("no way to post"));
  await visit("private/press", mute);
  tick("I need an answer");
  expect(told()).toBe(false);
  page!.$destroy();

  const sent = await visit("private/copy", mute);
  write("Is the caption right?");
  expect(told()).toBe(false);
  tick("I need an answer");
  expect(told()).toBe(true);
  // They can still be asked.
  send();
  await vi.waitFor(() => expect(sent).toHaveLength(1));
  page!.$destroy();

  await visit("asked", mute);
  const outcomes = all("p").map(item => item.textContent ?? "");
  expect(outcomes.find(text => text.includes("writer"))).toContain("Can’t answer");
  expect(outcomes.find(text => text.includes("printer"))).toContain("Answered");
});

it.each([
  "The note said “ask @printer first”.",
  "It said 'don't wait, ask @printer first'.",
  "He said '2 days left, ask @printer now'.",
  "He wrote:\"ask @printer first\".",
  "He said **\"ask @printer first\"**.",
  "They wrote ‘the writers’ room, ask @printer first’.",
  "Run `tell @printer now` first.",
  "> ask @printer\n> and then @writer\n",
  "The note said ask @printer first",
])("addresses nobody while a name is typed, and says so: %s", async text => {
  const requests = await visit("proof");
  type(text);
  expect(addressing()).toEqual([]);
  // The person may have meant it, and then it takes one press.
  expect(button("Address @printer")).toBeTruthy();
  send();
  await vi.waitFor(() => expect(requests).toHaveLength(1));
  expect(requests[0].body).toBe(text);
  expect(requests[0].addressed).toEqual([]);
});

it("addresses a member only named in the text once the person says so", async () => {
  const requests = await visit("proof");
  write("@writer-to-be and mail@printer are nobody here, @writer, please check");
  expect(button("Address @printer")).toBeUndefined();
  flushSync(() => button("Address @writer").click());
  expect(button("Address @writer")).toBeUndefined();
  expect(addressing()).toEqual(["writer"]);
  send();
  await vi.waitFor(() => expect(requests).toHaveLength(1));
  expect(requests[0].addressed).toEqual([{ kind: "mention", member_id: "copy" }]);
});

/** Read the board again, now that only these workers are still running. */
function leaveRunning(...running: string[]) {
  const members = team.directory.members.map(member =>
    member.role.kind === "worker" ? { ...member, available: running.includes(member.id) } : member);
  const stillOpen = fetch;
  vi.stubGlobal("fetch", async (url: string, init: RequestInit) => init.method === "GET"
    ? Response.json({ ...team, directory: { ...team.directory, members } }) : stillOpen(url, init));
  signal();
}

it.each(["Enter", "Tab"])("chooses with %s only the member a person stepped to, whoever finishes meanwhile", async key => {
  await visit("proof");
  type("Hello @");
  press("ArrowDown");
  press("ArrowDown");
  leaveRunning("copy");
  await vi.waitFor(() => expect(offers()).toEqual(["@writer"]));
  press(key);
  expect(addressing()).toEqual(["writer"]);
  page!.$destroy();
  forgetBoardDrafts();

  await visit("proof");
  type("Hello @");
  press("ArrowDown");
  leaveRunning("copy");
  await vi.waitFor(() => expect(offers()).toEqual(["@writer"]));
  press(key);
  expect(addressing()).toEqual([]);
  // The next step starts again among those who are left.
  press("ArrowDown");
  press(key);
  expect(addressing()).toEqual(["writer"]);
});

it("keeps to the member a person stepped to when moving the caret offers more of them", async () => {
  await visit("proof");
  type("Ask @w");
  press("ArrowDown");
  reply().setSelectionRange(5, 5);
  flushSync(() => reply().dispatchEvent(new KeyboardEvent("keyup", { key: "ArrowLeft", bubbles: true })));
  expect(offers()).toEqual(["@printer", "@writer"]);
  press("Enter");
  expect(addressing()).toEqual(["writer"]);
});

it.each([["press", 1], ["", 0]])("lets a person take back a member who finishes before they post (%s left)", async (left, choices) => {
  const requests = await visit("proof");
  type("@wri");
  press("ArrowDown");
  press("Enter");
  type("hello");
  leaveRunning(left);
  await vi.waitFor(() => expect(document.querySelector("form")!.textContent).toContain("has finished"));
  expect(all("button").filter(item => item.textContent?.trim() === "Address someone")).toHaveLength(choices);
  expect(reply().value).toBe("@writer hello");
  flushSync(() => button("Don’t address writer").click());
  send();
  await vi.waitFor(() => expect(requests).toHaveLength(1));
  expect(requests[0].addressed).toEqual([]);
});

const research = { id: "research", address: "research", responsibility: "Looks things up", available: true, role: { kind: "specialist" as const } };
const withResearch: WorkflowBoard = {
  ...team, directory: { ...team.directory, members: [...team.directory.members, research] },
};

it("starts new work only for the specialist a person chooses", async () => {
  const requests = await visit("proof", withResearch);
  // A quotation asks for nothing, and one press puts that right.
  write("She wrote “ask @research about parsers”.");
  expect(button("Address @research")).toBeUndefined();
  expect(button("Ask @research to start work")).toBeTruthy();
  send();
  await vi.waitFor(() => expect(requests).toHaveLength(1));
  expect(requests[0].addressed).toEqual([]);

  await vi.waitFor(() => expect(reply().value).toBe(""));
  type("Other parsers? @rese");
  expect(all('[role="option"]')[0].textContent).toContain("Starts new work");
  press("ArrowDown");
  press("Enter");
  await vi.waitFor(() => expect(reply().value).toBe("Other parsers? @research "));
  expect(document.querySelector("form")!.textContent).toContain("start new work");
  send();
  await vi.waitFor(() => expect(requests).toHaveLength(2));
  // The post is the request, unless the person writes one of its own.
  expect(requests[1].addressed).toEqual([
    { kind: "specialist", member_id: "research", task: "Other parsers? @research " },
  ]);

  await vi.waitFor(() => expect(reply().value).toBe(""));
  write("This held us up last time.");
  flushSync(() => button("Address someone").click());
  flushSync(() => all('[role="option"]').find(item => item.textContent?.includes("@research"))!.click());
  const task = all("label").find(item => item.textContent?.includes("What should @research do?"))!.querySelector("input")!;
  task.value = "Compare three parsers";
  flushSync(() => task.dispatchEvent(new Event("input", { bubbles: true })));
  send();
  await vi.waitFor(() => expect(requests).toHaveLength(3));
  expect(requests[2].addressed).toEqual([
    { kind: "specialist", member_id: "research", task: "Compare three parsers" },
  ]);
});

it("says whose work each task field is for", async () => {
  const printing = { ...research, id: "printing", address: "printing" };
  const requests = await visit("proof", {
    ...withResearch, directory: { ...withResearch.directory, members: [...withResearch.directory.members, printing] },
  });
  write("Two things to settle.");
  for (const address of ["@research", "@printing"]) {
    flushSync(() => button("Address someone").click());
    flushSync(() => all('[role="option"]').find(item => item.textContent?.includes(address))!.click());
  }
  for (const [address, task] of [["@printing", "Get a price"], ["@research", "Find a date"]]) {
    const field = all("label").find(item => item.textContent?.includes(address))!.querySelector("input")!;
    field.value = task;
    flushSync(() => field.dispatchEvent(new Event("input", { bubbles: true })));
  }
  send();
  await vi.waitFor(() => expect(requests).toHaveLength(1));
  expect(requests[0].addressed).toEqual([
    { kind: "specialist", member_id: "research", task: "Find a date" },
    { kind: "specialist", member_id: "printing", task: "Get a price" },
  ]);
});

it("offers no specialist to write to in private", async () => {
  await visit("private", withResearch);
  const members = all("#discussion-reader a").map(item => item.textContent ?? "");
  expect(members.some(text => text.includes("printer"))).toBe(true);
  expect(members.some(text => text.includes("research"))).toBe(false);
});

/** The person asked for three pieces of work, each at a different point. */
const asked: WorkflowBoard = {
  ...withResearch,
  ended: true,
  posts: [
    board.posts[0],
    ...["done", "going", "failed"].map((id, index) => ({
      ...board.posts[0], id, seq: index + 2,
      post: {
        request_id: id, destination: { kind: "discussion" as const, discussion_id: "proof" }, body: "Could you look?",
        addressed: [{ kind: "specialist" as const, member_id: "research", task: `Task ${id}` }],
      },
    })),
    {
      ...board.posts[0], id: "found", author_id: "research", seq: 5, source: { surface: "script" }, findings_chars: 30,
      post: { request_id: "found", destination: { kind: "discussion", discussion_id: "proof" }, body: "Two are worth a look.", addressed: [], reply_to: "done", answers: "done" },
    },
  ],
  deliveries: [
    { run_id: "run", post_id: "done", member_id: "research", reason: "specialist", delivery: { kind: "working", since: "2026-12-30T00:01:00Z" }, answer_post_id: "found" },
    { run_id: "run", post_id: "going", member_id: "research", reason: "specialist", delivery: { kind: "working", since: "2026-12-30T00:02:00Z" } },
    { run_id: "run", post_id: "failed", member_id: "research", reason: "specialist", delivery: { kind: "missed", reason: "The search site is down." } },
    { run_id: "run", post_id: "found", member_id: "me", reason: "mention", delivery: { kind: "inbox", at: "2026-12-30T00:03:00Z" } },
  ],
};

it("links each journal check to what was outstanding then, even after an answer", async () => {
  await visit("asked", asked);
  const updated = detail([["done", "going"], ["going"], []].map((ids, index) => ({
    kind: "board", id: String(index), seq: BigInt(index), status: "completed", request: {},
    started_at: "2026-12-30T00:01:00Z",
    result: { kind: "board", run_id: "run", requests: ids.map(post_id => ({ post_id, member_id: "research" })) },
  })));
  flushSync(() => page!.$set({ detail: updated }));
  document.querySelector<HTMLElement>("details summary")!.click();
  await vi.waitFor(() => expect(all("details a").map(link => link.getAttribute("href"))).toEqual([
    "/workflow-runs/run#board/proof/done",
    "/workflow-runs/run#board/proof/going",
    "/workflow-runs/run#board/proof/going",
  ]));
  expect(document.querySelector("details")?.textContent).toContain("No outstanding requests");
});

it("shows how each piece of work stands and links to the answer", async () => {
  await visit("asked", asked);
  const outcomes = all("p").map(item => item.textContent ?? "").filter(text => text.includes("research"));
  expect(outcomes).toHaveLength(3);
  expect(outcomes.some(text => text.includes("Answered"))).toBe(true);
  expect(outcomes.some(text => text.includes("Working since"))).toBe(true);
  expect(outcomes.some(text => text.includes("The search site is down."))).toBe(true);
  expect(all("a").filter(item => item.getAttribute("href")?.endsWith("/found"))).toHaveLength(1);
});

it("leads from an answer to the work that gave it, and claims no more than is known", async () => {
  const call = (seq: number, label: string) => ({
    id: `call-${seq}`, seq: BigInt(seq), kind: "agent_call", status: "completed", label, request: {},
    result: { kind: "agent_call", output: "", usage: {}, session_id: "reader", turn_id: `turn-${seq}` },
    started_at: "2026-12-30T00:01:00Z", completed_at: `2026-12-30T00:0${seq}:00Z`,
  });
  const work = async (source: WorkflowBoard["posts"][number]["source"]) => {
    await visit("proof/found", { ...asked, posts: asked.posts.map(post => post.id === "found" ? { ...post, source } : post) });
    flushSync(() => page!.$set({ detail: detail([call(2, "first look"), call(3, "price check")] as never) }));
    const links = [...document.querySelectorAll("article.linked a")]
      .filter(item => item.getAttribute("href")?.startsWith("/conversations/"));
    const told = links.map(item => [item.textContent, item.getAttribute("href")]);
    page!.$destroy();
    page = undefined;
    return told;
  };
  const agent = { surface: "agent", agent_id: "librarian", session_id: "reader" };
  expect(await work({ ...agent, turn_id: "turn-3" })).toEqual([["price check", "/conversations/reader"]]);
  expect(await work(agent)).toEqual([["agent librarian", "/conversations/reader"]]);
  expect(await work({ surface: "script" })).toEqual([]);
});

it("opens the findings under the answer once the run is over, after a failed try", async () => {
  await visit("proof/found", asked);
  const link = all("a").find(item => item.textContent === "Read the findings")!;
  expect(link.getAttribute("href")).toBe("/workflow-runs/run#board/proof/found/findings");
  const reads: string[] = [];
  let boards = 0;
  vi.stubGlobal("fetch", async (url: string) => {
    if (!url.endsWith("/findings")) {
      boards++;
      return Response.json({ ...asked, posts: [...asked.posts, { ...board.posts[0], id: "later", seq: 9, post: {
        request_id: "later", destination: { kind: "discussion", discussion_id: "proof" }, body: "Thank you.", addressed: [],
      } }] });
    }
    reads.push(url);
    if (reads.length === 1) throw new Error("Offline");
    return Response.json({ run_id: "run", post_id: "found", body: "# Sources\n\n<img src=x onerror=alert(1)>All three." });
  });
  history.replaceState(null, "", link.getAttribute("href"));
  flushSync(() => window.dispatchEvent(new HashChangeEvent("hashchange")));
  await vi.waitFor(() => expect(document.querySelector("article.linked")?.textContent).toContain("Offline"));
  flushSync(() => button("Retry").click());
  await vi.waitFor(() => expect(document.querySelector("article.linked h1")?.textContent).toBe("Sources"));
  expect(reads[1]).toContain("/api/workflow-runs/run/board/posts/found/findings");
  expect(document.querySelector("article [onerror]")).toBeNull();
  // Reading the board again does not close it or fetch it a third time.
  signal();
  await vi.waitFor(() => expect(document.body.textContent).toContain("Thank you."));
  expect(boards).toBe(1);
  expect(document.querySelector("article.linked")?.textContent).toContain("All three.");
  expect(reads).toHaveLength(2);
});
