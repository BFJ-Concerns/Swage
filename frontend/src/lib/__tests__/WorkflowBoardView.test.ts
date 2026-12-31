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
    { run_id: "run", post_id: "proof", member_id: "press", reason: "question", delivery: { kind: "sent", turn_state: "completed", turn_id: "t1", notice_only: false }, answer_post_id: "yes" },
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
  [{ kind: "sent", turn_id: "t", turn_state: "completed", notice_only: false, joined: true }, "Full post sent"],
  [{ kind: "unconfirmed", turn_id: "t", turn_state: "completed", via: "adapter" }, "wasn’t confirmed"],
] as const)("keeps the receipt when a worker closes without answering (%j)", async (delivery, receipt) => {
  const shown = { ...team, directory: { ...team.directory },
    deliveries: team.deliveries.map(record => record.member_id === "copy" ? { ...record, delivery } : record) };
  await visit("asked", shown);
  const outcome = (address: string) => all("p.meta").find(p => p.textContent?.includes(address))?.textContent;
  expect(outcome("writer")).toContain("No answer yet");
  shown.directory.members = team.directory.members.map(member => ({ ...member, available: member.id === "me" }));
  signal();
  await vi.waitFor(() => expect(outcome("writer")).toContain("Worker closed without answering"));
  expect(outcome("writer")).toContain(receipt);
  expect(outcome("writer")).not.toContain("No answer yet");
  expect(outcome("printer")).toContain("Answered");
  expect(outcome("printer")).not.toContain("without answering");
  shown.ended = true;
  signal();
  await vi.waitFor(() => expect(outcome("writer")).toContain("Run ended without an answer"));
  expect(outcome("printer")).toContain("Answered");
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

// A post can still change what somebody at work is doing. Once they stop,
// only the workflow can give them another turn for it.
it("tells a worker at work from one that waits for another turn, and says which way a post arrived", async () => {
  const working = (atWork: boolean, copy: WorkflowBoard["deliveries"][number]["delivery"]): WorkflowBoard => ({
    ...team,
    directory: {
      ...team.directory,
      members: team.directory.members.map(member => member.id === "copy" ? { ...member, at_work: atWork } : member),
    },
    deliveries: team.deliveries.map(record => record.member_id === "copy" ? { ...record, delivery: copy } : record),
  });
  let served = working(true, { kind: "waiting" });
  vi.stubGlobal("fetch", async () => Response.json(served));
  const status = () => [...document.querySelectorAll("article .meta")]
    .find(line => line.textContent?.includes("writer"))?.textContent;
  page = show();
  await vi.waitFor(() => expect(status()).toContain("Waiting for their next step"));
  served = working(false, { kind: "waiting" });
  signal();
  await vi.waitFor(() => expect(status()).toContain("Waiting for the next turn"));
  served = working(true, { kind: "sent", turn_state: "processing", turn_id: "t2", notice_only: false, joined: true });
  signal();
  await vi.waitFor(() => expect(status()).toContain("Full post sent while they worked"));
  served = working(false, { kind: "sent", turn_state: "completed", turn_id: "t2", notice_only: true });
  signal();
  await vi.waitFor(() => expect(status()).toContain("Notice sent in a turn"));
});

it.each(["sent", "unconfirmed"] as const)("keeps the unanswered question’s turn progress current (%s)", async kind => {
  const question = team.deliveries.find(record => record.member_id === "copy")!;
  const receipt = () => all("p.meta").find(item => item.textContent?.includes("writer"))!;
  const shown = { ...team, deliveries: [{ ...question }] };
  await visit("asked", shown);
  for (const [turn_state, progress] of [
    ["pending", "Waiting to start"],
    ["processing", "Still working"],
    ["awaiting_approval", "Waiting for approval"],
    ["delegating", "Waiting for a helper"],
    ["completed", "Turn finished"],
  ] as const) {
    shown.deliveries[0].delivery = kind === "sent"
      ? { kind, turn_id: "t", turn_state, notice_only: false, joined: true }
      : { kind, turn_id: "t", turn_state, via: "adapter" };
    signal();
    await vi.waitFor(() => expect(receipt().textContent).toContain(progress));
    expect(receipt().textContent).toContain("No answer yet");
    expect(receipt().textContent).toContain(kind === "sent" ? "Full post sent" : "wasn’t confirmed");
    expect(receipt().classList.contains("missed")).toBe(kind === "unconfirmed");
  }
});

it.each([
  [{kind: "sent", turn_id: "t", turn_state: "refused", notice_only: false}, "refused"],
  [{kind: "sent", turn_id: "t", turn_state: "incomplete", notice_only: true}, "cut short"],
  [{kind: "sent", turn_id: "t", turn_state: "failed", notice_only: false}, "failed"],
  [{kind: "sent", turn_id: "t", turn_state: "cancelled", notice_only: false}, "stopped"],
  [{kind: "unconfirmed", turn_id: "t", turn_state: "interrupted", via: "adapter"}, "interrupted"],
] as const)("shows how far the recipient got for %j", async (delivery, ending) => {
  await visit("asked", { ...team, deliveries: team.deliveries.map(record =>
    record.member_id === "copy" ? { ...record, delivery } : record) });
  expect(all("p.missed").find(item => item.textContent?.includes("writer"))?.textContent).toContain(ending);
});
