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
    { id: "me", address: "operator", responsibility: "Review", role: { kind: "operator" } },
  ] },
  ended: false, followers: [], deliveries: [],
  posts: [{
    id: "proof", run_id: "run", author_id: "me", seq: 1, source: { surface: "operator" },
    posted_at: "2026-12-30T00:00:00Z",
    post: { request_id: "first", destination: { kind: "open", title: "Proof" }, body: "Send today?", addressed: [] },
  }],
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
    ? Response.json({ post: { ...board.posts[0], id: "reply", post: pending }, goes_to: [] })
    : new Response("Try later", { status }));
  await vi.waitFor(() => expect(document.body.textContent).not.toContain("Posting…"));
  await reload();
  expect(reply().value).toBe("New printer");
});
