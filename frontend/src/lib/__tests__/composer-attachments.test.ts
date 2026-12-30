// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { createClassComponent } from "svelte/legacy";
import MessageInput from "../components/MessageInput.svelte";
import MessageDisplay from "../components/MessageDisplay.svelte";
import { createStreamingStore, withConversationAutoCreate, type ConversationCreation } from "../stores/streaming";
import { createConversationStore } from "../stores/conversations";
import { createConnectionStore } from "../stores/connection";
import type { WebSocketClient } from "../api/websocket";
import type { WorkSurfaceChannel } from "../api/work-surface";
import { getConversationEffort } from "../api/conversations";
import type { CreateMaterialRequest, ServerEvent } from "../types";

vi.mock("../api/conversations", () => ({
  getConversation: vi.fn(async (id: string) => ({ id, agent_id: "assistant", topic_id: null, messages: [], created_at: "2026-10-15T00:00:00Z", last_activity: "2026-10-15T00:00:00Z" })),
  listBranches: vi.fn(async () => []),
  getConversationEffort: vi.fn(async () => null),
}));

const mounted: (() => void)[] = [];
afterEach(() => {
  mounted.splice(0).forEach((dispose) => dispose());
  document.body.innerHTML = "";
  vi.unstubAllGlobals();
});

// The gateway's materials routes: each session starts with none, a POST
// registers one, archive takes it off the session's active material, and
// the session's list names what is attached to it now, by id and title.
// `attachElsewhere`, `removeElsewhere` and `moveElsewhere` change a
// session's material as another client or an agent would, with no request
// from here. `failListings` has the list refused until it is turned off.
function materialServer() {
  const created: CreateMaterialRequest[] = [];
  const archived: string[] = [];
  const records: { id: string; session_id: string | null; title: string; status: string }[] = [];
  const listings: string[] = [];
  let failing = false;
  vi.stubGlobal("fetch", vi.fn(async (url: string, init?: RequestInit) => {
    if (init?.method === "POST" && url.endsWith("/api/materials")) {
      const body = JSON.parse(init.body as string) as CreateMaterialRequest;
      created.push(body);
      const record = { id: `material-${created.length}`, session_id: body.session_id!, title: body.title, status: "active" };
      records.push(record);
      return new Response(JSON.stringify({ ...body, ...record }), { status: 200 });
    }
    if (init?.method === "POST" && url.endsWith("/archive")) {
      const id = url.split("/").at(-2)!;
      archived.push(id);
      for (const record of records) if (record.id === id) record.status = "archived";
      return new Response(JSON.stringify({ status: "archived" }), { status: 200 });
    }
    const session = /\/api\/sessions\/([^/]+)\/materials\/attached$/.exec(url)?.[1];
    if (session === undefined) throw new Error(`the composer asked for ${url}`);
    listings.push(session);
    if (failing) return new Response(JSON.stringify({ error: "the store is busy" }), { status: 503 });
    const attached = records.filter((record) => record.session_id === session && record.status === "active");
    return new Response(JSON.stringify({ materials: attached.map(({ id, title }) => ({ id, title })) }), { status: 200 });
  }));
  return {
    created,
    archived,
    // The sessions whose list was asked for, in the order asked.
    listings,
    failListings(fail: boolean) { failing = fail; },
    moveElsewhere(title: string, sessionId: string | null) {
      for (const record of records) if (record.title === title) record.session_id = sessionId;
    },
    attachElsewhere(sessionId: string, title: string) {
      records.push({ id: `elsewhere-${records.length + 1}`, session_id: sessionId, title, status: "active" });
    },
    removeElsewhere(title: string) {
      for (const record of records) if (record.title === title) record.status = "archived";
    },
  };
}

async function setup(fresh = false) {
  const server = materialServer();
  const conversations = createConversationStore();
  if (!fresh) await conversations.selectConversation("session-one");
  const sentFrames: Array<{ sessionId: string; frame: Record<string, unknown> }> = [];
  const connection = createConnectionStore({
    wsClientFactory: () => {
      let connectedId = "";
      const ws: WebSocketClient = {
        connect: vi.fn((id: string) => { connectedId = id; }),
        disconnect: vi.fn(),
        send: vi.fn((event) => {
          const frame = JSON.parse(JSON.stringify(event)) as Record<string, unknown>;
          if (frame.type === "send_message") {
            sentFrames.push({ sessionId: connectedId, frame });
          }
          return true;
        }),
        onEvent: vi.fn(),
        onStatusChange: vi.fn(),
        hasWaitingFrames: vi.fn(() => false),
        onWaitingOver: vi.fn(),
        onMissing: vi.fn(),
        takeBackMessages: vi.fn(),
      };
      return ws;
    },
  });
  const base = createStreamingStore({ conversationStore: conversations, connectionStore: connection });
  let finishCreation: (() => void) | null = null;
  const createConversation = vi.fn(async (): Promise<ConversationCreation> => {
    // Creation completes when the test says so, as a gateway round trip would.
    await new Promise<void>((resolve) => { finishCreation = resolve; });
    await conversations.selectConversation("session-created");
    input.$set({ sessionId: "session-created" });
    flushSync();
    return { status: "created", id: "session-created" };
  });
  const stream = withConversationAutoCreate(base, {
    activeConversationId: () => conversations.activeConversation?.id ?? null,
    createConversation,
  });
  // The gateway's signals, sent by the test to the composer's listeners.
  const listeners = new Set<(event: ServerEvent) => void>();
  const openChannel = (): WorkSurfaceChannel => {
    const own: ((event: ServerEvent) => void)[] = [];
    return {
      onSignal(handler) { own.push(handler); listeners.add(handler); },
      onReconnect() {},
      close() { own.forEach((handler) => listeners.delete(handler)); },
    };
  };
  const signal = (event: ServerEvent) => listeners.forEach((handler) => handler(event));
  const input = createClassComponent({ component: MessageInput, target: document.body, props: {
    store: stream, sessionId: fresh ? null : "session-one", modelOptions: ["vision-model"], unavailableModel: null as string | null, modelCatalogueReady: false, openChannel,
  } });
  mounted.push(() => input.$destroy());
  flushSync();
  const finish = async () => {
    await vi.waitFor(() => expect(finishCreation).not.toBeNull());
    finishCreation!();
  };
  return { input, stream, conversations, sentFrames, createConversation, finish, signal, ...server };
}

function choose(files: File[], control = "Attach files") {
  const button = document.querySelector<HTMLButtonElement>(`button[aria-label="${control}"]`);
  expect(button, `the composer offers ${control}`).not.toBeNull();
  const input = document.querySelector<HTMLInputElement>(`input[type="file"][aria-label="${control === "Attach folder" ? "Attach a folder" : "Attach images or files"}"]`)!;
  const openPicker = vi.spyOn(input, "click");
  flushSync(() => button!.click());
  expect(openPicker).toHaveBeenCalledTimes(1);
  Object.defineProperty(input, "files", { configurable: true, value: files });
  flushSync(() => input.dispatchEvent(new Event("change", { bubbles: true })));
}

function inFolder(path: string, contents: BlobPart, type = ""): File {
  const file = new File([contents], path.split("/").at(-1)!, { type });
  Object.defineProperty(file, "webkitRelativePath", { value: path });
  return file;
}

function paste(file = new File(["picture"], "pasted.png", { type: "image/png" }), text = "") {
  const event = new Event("paste", { bubbles: true, cancelable: true });
  Object.defineProperty(event, "clipboardData", { value: { getData: () => text, items: [{ kind: "file", type: file.type, getAsFile: () => file }] } });
  flushSync(() => document.querySelector('textarea[aria-label="Message"]')!.dispatchEvent(event));
  return event;
}

function send(text = "") {
  const area = document.querySelector<HTMLTextAreaElement>('textarea[aria-label="Message"]')!;
  flushSync(() => {
    area.value = text;
    area.dispatchEvent(new Event("input", { bubbles: true }));
    area.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
  });
}

function previewImages() {
  // The thumbnails have empty alt text because the attachment name is beside them.
  return Array.from(document.querySelectorAll<HTMLImageElement>('ul[aria-label="Attachments"] img'));
}

async function previews(count: number): Promise<string[]> {
  await vi.waitFor(() => expect(previewImages()).toHaveLength(count));
  return previewImages().map((image) => image.src);
}

function removeButton(name: string) {
  return document.querySelector<HTMLButtonElement>(`ul[aria-label="Attachments"] button[aria-label="Remove ${name}"]`);
}

function expectSessionReference(name: string) {
  return vi.waitFor(() => {
    const row = removeButton(name)?.closest("li");
    expect(row?.textContent?.trim()).toBe(`${name}· reference for this session`);
  });
}

function remove(name: string) {
  flushSync(() => removeButton(name)!.click());
}

describe("messages during a turn", () => {
  async function working() {
    const { stream, sentFrames } = await setup();
    send("First request");
    const fire = (event: ServerEvent) => flushSync(() => stream.handleServerEvent(event, "session-one"));
    const turn = { turn_id: "working", thread_id: "root" };
    fire({ type: "turn_started", ...turn, client_id: sentFrames[0].frame.client_id as string });
    const type = (text: string) => flushSync(() => {
      const field = document.querySelector("textarea")!;
      field.value = text;
      field.dispatchEvent(new Event("input", { bubbles: true }));
    });
    const button = (label: string) => Array.from(document.querySelectorAll("button"))
      .find((control) => control.textContent?.trim() === label);
    return { sentFrames, fire, turn, type, button };
  }

  it("requires this turn and thread to offer steering again on reconnect", async () => {
    const { sentFrames, fire, turn, type, button } = await working();
    type("a correction");
    expect(button("Steer")).toBeUndefined();
    expect(document.body.textContent).toContain("can’t take messages mid-turn");
    fire({ type: "steering_available", ...turn, thread_id: "branch" });
    fire({ type: "steering_available", ...turn, turn_id: "old" });
    expect(button("Steer")).toBeUndefined();
    fire({ type: "steering_available", ...turn });
    expect(button("Steer")).toBeDefined();
    fire({ type: "turn_replay_started", turn_id: turn.turn_id });
    expect(button("Steer")).toBeUndefined();
    fire({ type: "turn_started", ...turn, client_id: sentFrames[0].frame.client_id as string });
    fire({ type: "steering_available", ...turn });
    fire({ type: "turn_replay_ended", turn_id: turn.turn_id });
    send("a correction");
    expect(sentFrames[1].frame.steer_turn_id).toBe(turn.turn_id);
    fire({ type: "turn_complete", turn_id: turn.turn_id });
    fire({ type: "turn_started", ...turn, turn_id: "next" });
    send("for later");
    expect(sentFrames[2].frame.queue_only).toBe(true);
    expect(sentFrames[2].frame.steer_turn_id).toBeUndefined();
  });

  it("keeps a focused Queue action when the running turn starts accepting corrections", async () => {
    const { sentFrames, fire, turn, type, button } = await working();
    type("a separate job");
    button("Queue")!.focus();
    fire({ type: "steering_available", ...turn });
    expect(button("Steer")).toBeDefined();
    flushSync(() => (document.activeElement as HTMLElement).click());
    expect(sentFrames[1].frame).toMatchObject({ content: "a separate job", queue_only: true });
    expect(sentFrames[1].frame.steer_turn_id).toBeUndefined();
  });

  it("can interrupt a turn that cannot be steered and take back a refused message with its picture", async () => {
    const { sentFrames, fire, turn, type, button } = await working();
    expect(button("Steer")).toBeUndefined();
    paste();
    const [url] = await previews(1);
    type("allow");
    flushSync(() => button("Interrupt and send")!.click());
    expect(sentFrames[1].frame).toMatchObject({
      content: "allow", interrupt_turn_id: turn.turn_id, no_question_shown: true,
      attachments: [{ kind: "image_url", url }],
    });
    fire({ type: "turn_complete", turn_id: turn.turn_id });
    fire({ type: "turn_started", ...turn, turn_id: "another" });
    fire({ type: "message_refused", client_id: sentFrames[1].frame.client_id as string,
      code: "request_failed", message: "That turn has ended." });
    expect(await previews(1)).toEqual([url]);
    expect(document.querySelector("textarea")!.value).toBe("allow");
    flushSync(() => button("Queue")!.click());
    expect(sentFrames[2].frame).toMatchObject({
      content: "allow", queue_only: true, attachments: [{ kind: "image_url", url }],
    });
    expect(sentFrames[2].frame.interrupt_turn_id).toBeUndefined();
  });

  it("queues a skill, but can steer with code, a path and a picture", async () => {
    const { sentFrames, fire, turn, type, button } = await working();
    fire({ type: "steering_available", ...turn });
    type("Use (/notes) for this.");
    expect(button("Steer")).toBeUndefined();
    expect(document.body.textContent).toContain("skill");
    flushSync(() => button("Queue")!.click());
    expect(sentFrames[1].frame.queue_only).toBe(true);
    expect(sentFrames[1].frame.steer_turn_id).toBeUndefined();
    paste();
    const [url] = await previews(1);
    type("See `try /notes here` and /path/file");
    flushSync(() => button("Steer")!.click());
    expect(sentFrames[2].frame).toMatchObject({
      steer_turn_id: turn.turn_id, attachments: [{ kind: "image_url", url }],
    });
    expect(previewImages()).toHaveLength(0);
  });
});

describe("composer attachments", () => {
  it("sends a chosen image's bytes with the message and clears it once sent", async () => {
    const { sentFrames } = await setup();
    choose([new File(["selected picture"], "chosen.png", { type: "image/png" })]);
    const [url] = await previews(1);
    expect(url).toBe(`data:image/png;base64,${btoa("selected picture")}`);
    send();
    expect(sentFrames).toHaveLength(1);
    expect(sentFrames[0]).toEqual({
      sessionId: "session-one",
      frame: expect.objectContaining({
        type: "send_message",
        content: "",
        attachments: [{ kind: "image_url", url }],
        client_id: expect.any(String),
        no_question_shown: true,
      }),
    });
    expect(sentFrames[0].frame.answering_approval_id).toBeUndefined();
    expect(previewImages()).toHaveLength(0);
  });

  it("takes a pasted image off again before sending", async () => {
    const { sentFrames } = await setup();
    paste();
    await previews(1);
    remove("pasted.png");
    send("text only");
    expect(sentFrames[0]?.frame.attachments).toBeUndefined();
  });

  it("queues an image without text using the Queue button while a turn runs", async () => {
    const { sentFrames } = await setup();
    const queueButton = () => Array.from(document.querySelectorAll("button"))
      .find((button) => button.textContent?.trim() === "Queue");
    send("first request");
    expect(queueButton()?.disabled).toBe(true);
    paste();
    const [url] = await previews(1);
    const queue = queueButton();
    expect(queue?.disabled).toBe(false);
    flushSync(() => queue!.click());
    expect(sentFrames).toHaveLength(2);
    expect(sentFrames[1]).toEqual({
      sessionId: "session-one",
      frame: expect.objectContaining({
        type: "send_message",
        content: "",
        attachments: [{ kind: "image_url", url }],
        client_id: expect.any(String),
        no_question_shown: true,
      }),
    });
    expect(sentFrames[1].frame.answering_approval_id).toBeUndefined();
    expect(previewImages()).toHaveLength(0);
    expect(queueButton()?.disabled).toBe(true);
  });

  it("leaves a paste of spreadsheet cells to the textarea when it also carries an image", async () => {
    await setup();
    const event = paste(undefined, "row 1\tcolumn 2");
    expect(event.defaultPrevented).toBe(false);
    await previews(0);
  });

  it("attaches the rest of a file selection and names each rejected file", async () => {
    const { created } = await setup();
    choose([
      new File(["first"], "first.txt"),
      new File(["\u0000"], "binary.bin"),
      new File([], "empty.txt"),
      new File(["last"], "last.txt"),
    ]);
    await expectSessionReference("last.txt");
    expect(created.map(({ title }) => title)).toEqual(["first.txt", "last.txt"]);
    const error = document.querySelector('[role="alert"]')?.textContent;
    expect(error).toContain("binary.bin");
    expect(error).toContain("empty.txt");
  });

  it("refuses an image that is not PNG or JPEG", async () => {
    const { created } = await setup();
    paste(new File(["gif"], "moving.gif", { type: "image/gif" }));
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')?.textContent).toContain("moving.gif: Choose a PNG or JPEG image."));
    expect(created).toEqual([]);
  });

  it("registers a text file as the session's material and takes it off again", async () => {
    const { created, archived, sentFrames } = await setup();
    choose([new File(["# Plan\nLaunch Tuesday"], "plan.md")]);
    await expectSessionReference("plan.md");
    expect(created).toEqual([expect.objectContaining({ scope_kind: "session", session_id: "session-one", title: "plan.md", mime_type: "text/markdown", content_text: "# Plan\nLaunch Tuesday" })]);
    remove("plan.md");
    await vi.waitFor(() => expect(document.body.textContent).not.toContain("plan.md"));
    expect(archived).toEqual(["material-1"]);
    send("What does the plan say?");
    expect(sentFrames[0]?.frame.attachments).toBeUndefined();
  });

  it("keeps a file registered for the previous session out of the next session's list", async () => {
    const { input, conversations } = await setup();
    let answer!: () => void;
    const answered = new Promise<void>((resolve) => { answer = resolve; });
    vi.stubGlobal("fetch", vi.fn(async (_url: string, init?: RequestInit) => {
      if (init?.method === "POST") {
        await answered;
        return new Response(JSON.stringify({ ...JSON.parse(init.body as string), id: "late", status: "active" }), { status: 200 });
      }
      return new Response(JSON.stringify({ materials: [] }), { status: 200 });
    }));
    choose([new File(["notes"], "late.md")]);
    await vi.waitFor(() => expect(vi.mocked(fetch).mock.calls.some(([, init]) => init?.method === "POST")).toBe(true));
    await conversations.selectConversation("session-two");
    input.$set({ sessionId: "session-two" });
    flushSync();
    answer();
    await vi.waitFor(() => expect(document.body.textContent).not.toContain("Attaching…"));
    expect(document.body.textContent).not.toContain("late.md");
  });

  it("attaches a file where the page is served over plain HTTP", async () => {
    const { created } = await setup();
    // Outside a secure context the browser offers no crypto.randomUUID.
    vi.stubGlobal("crypto", { getRandomValues: crypto.getRandomValues.bind(crypto) });
    choose([new File(["notes"], "notes.md")]);
    await expectSessionReference("notes.md");
    expect(created[0].relative_path).toMatch(/^composer\/[0-9a-f-]{36}\/notes\.md$/);
  });

  it("registers a folder's text files by their paths and skips the rest", async () => {
    const { created } = await setup();
    choose([
      inFolder("notes/plan.md", "# Plan"),
      inFolder("notes/src/main.rs", "fn main() {}"),
      inFolder("notes/logo.png", new Uint8Array([0x89, 0x50, 0x00, 0x47]), "image/png"),
      inFolder("notes/.git/HEAD", "ref: refs/heads/main"),
    ], "Attach folder");
    await vi.waitFor(() => expect(document.body.textContent).toContain("2 files attached from the folder; 2 skipped"));
    expect(created.map(({ title, mime_type }) => [title, mime_type])).toEqual([
      ["notes/plan.md", "text/markdown"],
      ["notes/src/main.rs", "text/plain"],
    ]);
    expect(created[1].relative_path).toMatch(/^composer\/[^/]+\/notes\/src\/main\.rs$/);
  });

  it("drops a reference removed by anyone else, and shows one they attached, when the gateway signals the session", async () => {
    const { signal, attachElsewhere, removeElsewhere, sentFrames, listings } = await setup();
    choose([new File(["Budget first."], "agenda.txt")]);
    await expectSessionReference("agenda.txt");
    choose([inFolder("notes/note.txt", "A note.")], "Attach folder");
    await expectSessionReference("notes/note.txt");
    await vi.waitFor(() => expect(document.body.textContent).toContain("1 file attached from the folder."));

    // An agent removes both and attaches one of its own.
    removeElsewhere("agenda.txt");
    removeElsewhere("notes/note.txt");
    attachElsewhere("session-one", "minutes.txt");
    attachElsewhere("session-two", "theirs.txt");
    // Another session's signal says nothing of this one, and neither does
    // this session's own at a turn's start and end: the list is not read.
    const read = listings.length;
    signal({ type: "session_materials_changed", session_id: "session-two" });
    signal({ type: "session_updated", session_id: "session-one" });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(removeButton("agenda.txt")).not.toBeNull();
    expect(listings).toHaveLength(read);

    signal({ type: "session_materials_changed", session_id: "session-one" });
    await expectSessionReference("minutes.txt");
    expect(removeButton("agenda.txt")).toBeNull();
    expect(removeButton("notes/note.txt")).toBeNull();
    expect(removeButton("theirs.txt")).toBeNull();
    expect(document.body.textContent).not.toContain("attached from the folder");

    // No message carries the list: the gateway reads what is attached for each turn.
    send("What is left?");
    expect(sentFrames).toHaveLength(1);
    expect(sentFrames[0]).toEqual({
      sessionId: "session-one",
      frame: expect.objectContaining({ type: "send_message", content: "What is left?" }),
    });
    expect(sentFrames[0].frame.attachments).toBeUndefined();
  });

  it("drops a reference moved to a topic or to another session, so that Remove cannot reach it there", async () => {
    const { signal, moveElsewhere, archived } = await setup();
    choose([new File(["Budget first."], "agenda.txt"), new File(["Who came."], "minutes.txt")]);
    await expectSessionReference("agenda.txt");
    await expectSessionReference("minutes.txt");

    // Moved, a material is in no list of this session, attached or removed.
    moveElsewhere("agenda.txt", null);
    moveElsewhere("minutes.txt", "session-two");
    signal({ type: "session_materials_changed", session_id: "session-one" });
    await vi.waitFor(() => expect(removeButton("agenda.txt")).toBeNull());
    expect(removeButton("minutes.txt")).toBeNull();
    expect(archived).toEqual([]);
  });

  it("keeps a file registered while the list was being read, which that list could not know of", async () => {
    const { signal, listings } = await setup();
    await vi.waitFor(() => expect(listings).toHaveLength(1));
    // The list read as the composer opened has been answered.
    await new Promise((resolve) => setTimeout(resolve, 0));
    const known = vi.mocked(fetch).getMockImplementation()!;
    let answer!: () => void;
    const held = new Promise<void>((resolve) => { answer = resolve; });
    // The list is read before the file is kept, and answers after it.
    vi.mocked(fetch).mockImplementation(async (url, init) => {
      if (init?.method === "POST") return known(url, init);
      await held;
      listings.push("session-one");
      return new Response(JSON.stringify({ materials: [] }), { status: 200 });
    });
    signal({ type: "session_materials_changed", session_id: "session-one" });
    choose([new File(["notes"], "late.md")]);
    await expectSessionReference("late.md");
    answer();
    await vi.waitFor(() => expect(listings).toHaveLength(2));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(removeButton("late.md")).not.toBeNull();
  });

  it("takes away the notice that the files could not be listed once they have been, and keeps what a folder brought in", async () => {
    const { signal, failListings } = await setup();
    choose([inFolder("notes/note.txt", "A note.")], "Attach folder");
    await vi.waitFor(() => expect(document.body.textContent).toContain("1 file attached from the folder."));

    failListings(true);
    signal({ type: "session_materials_changed", session_id: "session-one" });
    await vi.waitFor(() => expect(document.body.textContent).toContain("Could not load this session's files"));
    expect(document.body.textContent).toContain("1 file attached from the folder.");

    failListings(false);
    signal({ type: "session_materials_changed", session_id: "session-one" });
    await vi.waitFor(() => expect(document.body.textContent).not.toContain("Could not load this session's files"));
    expect(document.body.textContent).toContain("1 file attached from the folder.");
    expect(removeButton("notes/note.txt")).not.toBeNull();
  });

  it("reads nothing for a session once the composer showing it has closed", async () => {
    const { input, signal, listings } = await setup();
    await vi.waitFor(() => expect(listings).toHaveLength(1));
    const known = vi.mocked(fetch).getMockImplementation()!;
    let answer!: () => void;
    const held = new Promise<void>((resolve) => { answer = resolve; });
    vi.mocked(fetch).mockImplementation(async (url, init) => {
      if (init?.method === "POST") await held;
      return known(url, init);
    });
    // A change is signalled while a file is being attached, so the list is
    // owed once the attach ends; the composer closes before it does.
    choose([new File(["notes"], "late.md")]);
    await vi.waitFor(() => expect(vi.mocked(fetch).mock.calls.some(([, init]) => init?.method === "POST")).toBe(true));
    signal({ type: "session_materials_changed", session_id: "session-one" });
    input.$destroy();
    answer();
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(listings).toHaveLength(1);
  });

  it("answers the signals sent while it attaches a folder with one reading of the list, and reads no effort for them", async () => {
    const { signal, listings: asked } = await setup();
    const listings = () => asked.length;
    const effortReads = vi.mocked(getConversationEffort);
    await vi.waitFor(() => expect(listings()).toBe(1));
    effortReads.mockClear();
    choose([
      inFolder("notes/one.txt", "one"),
      inFolder("notes/two.txt", "two"),
      inFolder("notes/three.txt", "three"),
    ], "Attach folder");
    // The gateway signals the session's material as each file registers.
    for (let sent = 0; sent < 3; sent += 1) signal({ type: "session_materials_changed", session_id: "session-one" });
    await vi.waitFor(() => expect(document.body.textContent).toContain("3 files attached from the folder."));
    await vi.waitFor(() => expect(listings()).toBe(2));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(listings()).toBe(2);
    expect(effortReads).not.toHaveBeenCalled();
    await expectSessionReference("notes/three.txt");
    expect(document.body.textContent).toContain("3 files attached from the folder.");
  });

  it("keeps a second unsent image across the creation of the session the first one starts", async () => {
    const { sentFrames, createConversation, finish } = await setup(true);
    paste(new File(["first"], "first.png", { type: "image/png" }));
    const [first] = await previews(1);
    send("the first");
    paste(new File(["second"], "second.png", { type: "image/png" }));
    const [, second] = await previews(2);
    await finish();
    await vi.waitFor(() =>
      expect(sentFrames).toEqual([
        {
          sessionId: "session-created",
          frame: expect.objectContaining({
            type: "send_message",
            content: "the first",
            attachments: [{ kind: "image_url", url: first }],
            client_id: expect.any(String),
            no_question_shown: true,
          }),
        },
      ]),
    );
    expect(sentFrames[0].frame.answering_approval_id).toBeUndefined();
    expect(await previews(1)).toEqual([second]);
    expect(createConversation).toHaveBeenCalledTimes(1);
  });

  it("creates a session for a file chosen before the first message and keeps a pending image", async () => {
    const { created, finish, sentFrames } = await setup(true);
    paste();
    const [url] = await previews(1);
    choose([new File(["hello"], "note.txt", { type: "text/plain" })]);
    await finish();
    await expectSessionReference("note.txt");
    expect(created[0].session_id).toBe("session-created");
    send("read both");
    expect(sentFrames[0]).toEqual({
      sessionId: "session-created",
      frame: expect.objectContaining({
        type: "send_message",
        content: "read both",
        attachments: [{ kind: "image_url", url }],
        no_question_shown: true,
      }),
    });
  });

  it("drops the draft when another session is chosen while the composer creates one", async () => {
    const { input, conversations, createConversation, sentFrames } = await setup(true);
    let settle!: (result: ConversationCreation) => void;
    createConversation.mockImplementationOnce(() => new Promise<ConversationCreation>((resolve) => { settle = resolve; }));
    paste();
    await previews(1);
    choose([new File(["note"], "note.txt", { type: "text/plain" })]);
    await vi.waitFor(() => expect(createConversation).toHaveBeenCalledTimes(1));
    // The person opens an existing session before creation settles.
    await conversations.selectConversation("session-two");
    input.$set({ sessionId: "session-two" });
    flushSync();
    settle({ status: "superseded" });
    await vi.waitFor(() => expect(document.body.textContent).not.toContain("Attaching…"));
    expect(previewImages()).toHaveLength(0);
    send("for session two");
    expect(sentFrames[0]?.sessionId).toBe("session-two");
    expect(sentFrames[0]?.frame.attachments).toBeUndefined();
  });

  it("clears pending images when the composer moves to another session", async () => {
    const { input, sentFrames, conversations } = await setup();
    paste();
    await previews(1);
    await conversations.selectConversation("session-two");
    input.$set({ sessionId: "session-two" });
    flushSync();
    send("another session");
    expect(sentFrames[0]?.sessionId).toBe("session-two");
    expect(sentFrames[0]?.frame.attachments).toBeUndefined();
  });
});

describe("images in the conversation", () => {
  const image = { kind: "image_url" as const, url: "data:image/png;base64,cGljdHVyZQ==" };

  it("shows an image sent while a turn runs on its queued message", async () => {
    const { conversations, stream } = await setup();
    // The running turn's request is already in the conversation.
    conversations.replaceActiveConversationIfCurrent!({ ...conversations.activeConversation!, messages: [{ role: "user", origin: "user", content: "look at this", timestamp: "2026-10-15T00:00:00Z", turn_id: "turn" }] });
    const display = mount(MessageDisplay, { target: document.body, props: { store: conversations, streamingStore: stream } });
    mounted.push(() => { void unmount(display); });
    flushSync(() => stream.handleServerEvent({ type: "message_queued", session_id: "session-one", queued: { id: "held", origin: "user", content: "and this", attachments: [image], thread_id: "root-1", queued_at: "2026-10-15T00:00:00Z" } }, "session-one"));
    const queued = document.querySelector('[aria-label="Queued message"]');
    expect(queued?.querySelector<HTMLImageElement>("img")?.src).toBe(image.url);
  });

  it("shows a sent image on the person's message", async () => {
    const { conversations, stream } = await setup();
    const display = mount(MessageDisplay, { target: document.body, props: { store: conversations, streamingStore: stream } });
    mounted.push(() => { void unmount(display); });
    paste();
    await previews(1);
    send();
    flushSync();
    expect(document.querySelector('[aria-label="Your message"] img')).not.toBeNull();
  });

  it("resends a failed request's images on Try again", async () => {
    const { conversations, stream, sentFrames } = await setup();
    conversations.replaceActiveConversationIfCurrent!({ ...conversations.activeConversation!, messages: [{ role: "user", origin: "user", content: "", attachments: [image], timestamp: "2026-10-15T00:00:00Z", turn_id: "turn", turn_state: "failed" }] });
    const display = mount(MessageDisplay, { target: document.body, props: { store: conversations, streamingStore: stream } });
    mounted.push(() => { void unmount(display); });
    flushSync();
    const retry = Array.from(document.querySelectorAll<HTMLButtonElement>("button")).find((button) => button.textContent?.trim() === "Try again");
    expect(retry?.disabled).toBe(false);
    flushSync(() => retry!.click());
    expect(sentFrames.at(-1)?.frame.attachments).toEqual([image]);
  });
});

it("registers a Markdown reference on a conversation whose model has gone", async () => {
  const { input, created, createConversation } = await setup();
  input.$set({ unavailableModel: "withdrawn", modelCatalogueReady: true });
  flushSync();
  choose([new File(["# Notes"], "notes.md", { type: "text/markdown" })]);
  await vi.waitFor(() => expect(created).toEqual([
    expect.objectContaining({ session_id: "session-one", mime_type: "text/markdown", content_text: "# Notes" }),
  ]));
  expect(createConversation).not.toHaveBeenCalled();
});

it("restores images from a refused send without overwriting a newer draft", async () => {
  const { stream, sentFrames } = await setup();
  paste();
  await vi.waitFor(() => expect(document.querySelector(".attached-image")).not.toBeNull());
  send("The first draft");
  const last = sentFrames.at(-1)!;
  const session = last.sessionId;
  const attachments = last.frame.attachments as Array<{ kind: string; url: string }>;
  const clientId = last.frame.client_id as string;
  const textarea = document.querySelector("textarea")!;
  function type(text: string) {
    flushSync(() => {
      textarea.value = text;
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });
  }
  type("My newer draft");
  flushSync(() => stream.handleServerEvent({
    type: "message_refused", client_id: clientId, code: "request_failed", message: "Image refused by the gateway.",
  }, session));
  expect(textarea.value).toBe("My newer draft");
  expect(document.body.textContent).toContain("Image refused by the gateway.");
  const writeText = vi.fn().mockResolvedValue(undefined);
  vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
  const copy = () => [...document.querySelectorAll("button")].find(button => button.textContent === "Copy message");
  copy()!.click();
  expect(writeText.mock.calls).toEqual([["The first draft"]]);
  await vi.waitFor(() => expect(document.body.textContent).toContain("Copied"));
  expect(textarea.value).toBe("My newer draft");
  expect(previewImages()).toHaveLength(0);
  const restore = [...document.querySelectorAll("button")].find((button) => button.textContent === "Add to draft")!;
  flushSync(() => restore.click());
  expect(copy()).toBeUndefined();
  expect(textarea.value).toBe("My newer draft\n\nThe first draft");
  expect(document.querySelector(".attached-image img")?.getAttribute("src")).toBe(attachments[0].url);
  send(textarea.value);
  expect(sentFrames.at(-1)?.frame.attachments).toEqual(attachments);
});
