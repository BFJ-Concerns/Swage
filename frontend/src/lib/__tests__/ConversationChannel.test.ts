// @vitest-environment jsdom
/**
 * The session header, draft topic controls, and thread controls, including
 * what the channel shows while a message or approval is waiting.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount, type ComponentProps } from "svelte";
import { fromStore, get, writable } from "svelte/store";

import ConversationChannel from "../components/ConversationChannel.svelte";
import { listRememberedAnswers } from "../protocol/client";
import { ApiError } from "../api/error";
import type { PermissionPreset } from "../protocol/PermissionPreset";
import { conversationPath, modelCallsPath } from "../router";
import type { ConnectionStore } from "../stores/connection";
import type { ConversationStore } from "../stores/conversations";
import { addDraftPictures, writeDraftText } from "../stores/drafts";
import { createStreamingStore, type StreamingStore } from "../stores/streaming";
import type { ConversationBranch, Topic } from "../types";
import { makeConversationDetail, makeConversationSummary } from "./fixtures/conversations";
import { makeAgentDefinition } from "./fixtures/agent-definitions";
import { makeSchedule } from "./fixtures/schedules";
import { selectWebActions } from "../protocol/client";
import * as conversations from "../api/conversations";
import { listSchedules } from "../api/operator";

type MountedComponent = ReturnType<typeof mount>;
type ChannelOptions = Partial<Omit<
  ComponentProps<typeof ConversationChannel>,
  "conversationStore" | "streamingStore"
>>;

vi.mock("../protocol/client", async (importOriginal) => ({
  ...await importOriginal<typeof import("../protocol/client")>(),
  selectWebActions: vi.fn(async () => ({ modules: {} })),
  getPermissionPreset: async () => ({ status: "current", preset: "workspace", ask_before_changes: false }),
  listReplyControls: async () => ({ controls: [] }),
  listRememberedAnswers: vi.fn(async () => ({ answers: [] })),
  hostSandbox: async () => ({ sandbox_enabled: true, allow_degraded_execution: false }),
  listLoginRequests: async () => ({ requests: [] }),
  openBrowserPage: async ({ session_id }: { session_id: string }) => ({ id: `page-of-${session_id}` }),
}));

// The delete question reads the schedules to name those that run in the
// session; none does unless a test says so.
vi.mock("../api/operator", async (importOriginal) => ({
  ...await importOriginal<typeof import("../api/operator")>(),
  listSchedules: vi.fn(),
}));

beforeEach(() => {
  vi.mocked(listSchedules).mockReset().mockResolvedValue({ schedules: [] });
  // The approval overlay measures its height via a Svelte dimension binding.
  vi.stubGlobal("ResizeObserver", class {
    observe() {}
    unobserve() {}
    disconnect() {}
  });
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

function buttonWithText(label: string): HTMLButtonElement | undefined {
  return Array.from(document.querySelectorAll("button"))
    .find((button) => button.textContent?.trim() === label);
}

function makeBranch(overrides: Partial<ConversationBranch> = {}): ConversationBranch {
  return {
    child_thread_id: "branch-1",
    parent_thread_id: "root-1",
    branched_from_message_id: "msg-1",
    branched_from_preview: "What about the other approach?",
    state: "idle",
    created_at: new Date().toISOString(),
    ...overrides,
  };
}

function makeConversationStore(
  branches: ConversationBranch[],
  activeThreadId: string | null,
): ConversationStore & { selectThread: ReturnType<typeof vi.fn>; abandonActiveBranch: ReturnType<typeof vi.fn> } {
  const detail = makeConversationDetail({ root_thread_id: "root-1" });
  return {
    get conversations() {
      return [];
    },
    get activeConversation() {
      return detail;
    },
    get isLoading() {
      return false;
    },
    get branches() {
      return branches;
    },
    get activeThreadId() {
      return activeThreadId;
    },
    loadConversations: async () => {},
    selectConversation: async () => {},
    createConversation: async () => {},
    deleteConversation: async () => {},
    clearActiveConversation: () => {},
    appendOptimisticUserMessage: () => {},
    appendAssistantMessage: () => {},
    appendRecordedMessage: () => {},
    appendQueuedMessage: () => {},
    clearQueuedMessages: () => {},
    refreshActiveConversation: async () => {},
    selectThread: vi.fn(async () => {}),
    branchFrom: vi.fn(async () => null),
    abandonActiveBranch: vi.fn(async () => {}),
  };
}

function makeConnectionStore(): ConnectionStore {
  return {
    get status() {
      return "connected" as const;
    },
    get errorMessage() {
      return null;
    },
    hasLocalStream: () => false,
    connectTo: () => {},
    disconnect: () => {},
    sendMessage: () => {},
    onServerEvent: () => {},
  };
}

function mountChannel(
  conversationStore: ConversationStore,
  streamingStore: StreamingStore = createStreamingStore(),
  options: ChannelOptions = {},
): MountedComponent {
  const component = mount(ConversationChannel, {
    target: document.body,
    props: {
      conversationStore,
      connectionStore: makeConnectionStore(),
      streamingStore,
      onRetry: () => {},
      selectedAgentId: "",
      ...options,
    },
  });
  // The switcher's selection follows the store through an effect; settle
  // it so the mounted DOM reads as the store says.
  flushSync();
  return component;
}

describe("ConversationChannel thread controls", () => {
  let component: MountedComponent | undefined;

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
  });

  function captureDownload() {
    HTMLDialogElement.prototype.showModal = function () { this.open = true; };
    HTMLDialogElement.prototype.close = function () { this.open = false; };
    const save = vi.fn();
    vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(function (this: HTMLAnchorElement) {
      save(this.download);
    });
    const create = vi.fn((_blob: Blob) => "blob:test");
    vi.stubGlobal("URL", class extends URL { static createObjectURL = create; });
    return { save, create };
  }

  it.each([null, "branch-1"])("downloads the whole saved thread from Session actions (%s)", async (thread) => {
    const messages = Array.from({ length: 501 }, (_, i) => ({
      role: "assistant" as const, content: "Reply " + i, timestamp: "2026-12-26T12:00:00Z",
    }));
    const main = vi.spyOn(conversations, "getConversation").mockResolvedValue(makeConversationDetail({ messages }));
    const branch = vi.spyOn(conversations, "getThread").mockResolvedValue({
      id: "branch-1", session_id: "conv-1", agent_id: "gateway", state: "idle", messages,
    });
    const { save, create } = captureDownload();
    component = mountChannel(makeConversationStore([makeBranch()], thread));
    await Promise.resolve();
    flushSync(() => document.querySelector<HTMLButtonElement>('button[aria-label="Session actions"]')!.click());
    flushSync(() => buttonWithText("Download transcript…")!.click());
    const boxes = [...document.querySelectorAll<HTMLInputElement>('dialog input[type="checkbox"]')];
    expect(boxes.map(box => box.checked)).toEqual([true, false, false, false]);
    buttonWithText("Download")!.click();
    await vi.waitFor(() => expect(save).toHaveBeenCalledWith("session-" + (thread ?? "conv-1") + ".md"));
    expect(main).toHaveBeenCalledTimes(thread ? 0 : 1);
    expect(branch).toHaveBeenCalledTimes(thread ? 1 : 0);
    const text = await create.mock.calls[0][0].text();
    expect(text).toContain(thread ? "Branch 1" : "Main thread");
    expect(text).toContain("Reply 0\n");
    expect(text).toContain("Reply 500\n");
  });

  it.each(["copy_message", "download_transcript"])("replaces %s alone with just the selected content", async name => {
    const selection = Promise.withResolvers<Awaited<ReturnType<typeof selectWebActions>>>();
    vi.mocked(selectWebActions).mockReturnValueOnce(selection.promise);
    const store = makeConversationStore([], null);
    const saved = store.activeConversation!;
    saved.messages = [{
      id: "q", role: "user", content: "My question", submitted_content: "Original submission", timestamp: saved.created_at,
    }, {
      id: "a", role: "assistant", content: "My answer", timestamp: saved.last_activity,
      parts: [{ type: "reasoning", text: "Excluded" }, { type: "text", text: "My answer" }],
    }];
    vi.spyOn(conversations, "getConversation").mockResolvedValue(saved);
    const { create } = captureDownload();
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
    const calls: string[][] = [];
    vi.stubGlobal("Worker", class {
      onmessage!: (event: { data: ArrayBuffer }) => void;
      postMessage(input: string[]) {
        calls.push(input);
        this.onmessage({ data: new Uint8Array(new TextEncoder().encode("Custom output")).buffer });
      }
      terminate() {}
    });

    const streaming = createStreamingStore({ conversationStore: store });
    writeDraftText(saved.id, "Private newer draft");
    const kept = { conversation_id: saved.id, thread_id: null, timestamp: saved.created_at };
    streaming.takeUpKeptSends([
      { ...kept, client_id: "returned", content: "Refused before reload", state: "returned", reason: "Not sent" },
      { ...kept, client_id: "waiting", content: "Still on the page", state: "waiting" },
      { ...kept, client_id: "picture", content: "", state: "returned", attachments: [{ kind: "image_url", url: "data:image/png;base64,YQ==" }] },
    ]);
    component = mountChannel(store, streaming);
    flushSync(() => document.querySelector<HTMLButtonElement>('button[aria-label="Session actions"]')!.click());
    const download = buttonWithText("Download transcript…")!;
    expect(download.disabled).toBe(true);
    download.click();
    expect(document.querySelector("dialog")).toBeNull();
    const buttons = [...document.querySelectorAll("button")].filter(b => b.textContent === "Copy message");
    for (const button of buttons) {
      expect(button.disabled).toBe(true);
      button.click();
    }
    expect(writeText).not.toHaveBeenCalled();
    expect(calls).toHaveLength(0);
    selection.resolve({ modules: { [name]: "selected" } });
    await selection.promise;
    flushSync();
    expect(download.disabled).toBe(false);
    for (const button of buttons) button.click();
    const texts = ["My question", "My answer", "Refused before reload", "Still on the page"];
    await vi.waitFor(() => expect(writeText).toHaveBeenCalledTimes(texts.length));
    expect(document.querySelector("textarea")?.value).toBe("Private newer draft");
    flushSync(() => download.click());
    buttonWithText("Download")!.click();
    await vi.waitFor(() => expect(create).toHaveBeenCalledOnce());
    const file = await create.mock.calls[0][0].text();
    if (name === "copy_message") {
      expect(calls).toEqual(texts.map(text => ["selected", text]));
      expect(writeText.mock.calls).toEqual(texts.map(() => ["Custom output"]));
      expect(file).toContain("## Assistant\n\nMy answer");
      expect(file).not.toMatch(/Private newer draft|Refused before reload|Still on the page/);
    } else {
      expect(writeText.mock.calls).toEqual(texts.map(text => [text]));
      expect(calls).toHaveLength(1);
      expect(calls[0][0]).toBe("selected");
      expect(JSON.parse(calls[0][1])).toEqual({
        format: "md", title: "Session transcript · Main thread",
        entries: [
          { author: "You", passages: [{ text: "My question" }] },
          { author: "Assistant", passages: [{ text: "My answer" }] },
        ],
      });
      expect(file).toBe("Custom output");
    }
    streaming.forgetSends(saved.id);
    writeDraftText(saved.id, "");
  });

  it.each(["copy_message", "download_transcript"])("says a failed %s was the plugin's and offers Swage's own", async name => {
    vi.mocked(selectWebActions).mockResolvedValueOnce({ modules: { [name]: "selected" }, plugins: { [name]: "quote-text" } });
    const store = makeConversationStore([], null);
    const saved = store.activeConversation!;
    saved.messages = [{ role: "user", content: "My question", timestamp: saved.created_at }];
    vi.spyOn(conversations, "getConversation").mockResolvedValue(saved);
    const { save, create } = captureDownload();
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
    // The plugin's module traps on every press.
    const presses = vi.fn();
    vi.stubGlobal("Worker", class {
      onerror!: () => void;
      postMessage() {
        presses();
        this.onerror();
      }
      terminate() {}
    });
    const own = () => Array.from(document.querySelectorAll("button"))
      .find((button) => button.textContent?.includes("Swage’s own"));

    component = mountChannel(store);
    await Promise.resolve();
    flushSync();
    if (name === "copy_message") {
      buttonWithText("Copy message")!.click();
    } else {
      flushSync(() => document.querySelector<HTMLButtonElement>('button[aria-label="Session actions"]')!.click());
      flushSync(() => buttonWithText("Download transcript…")!.click());
      buttonWithText("Download")!.click();
    }

    // The person is told whose the failure was, and nothing ran in its place.
    await vi.waitFor(() => expect(own()).toBeDefined());
    expect(document.body.textContent).toContain("quote-text");
    expect(presses).toHaveBeenCalledOnce();
    expect(writeText).not.toHaveBeenCalled();
    expect(save).not.toHaveBeenCalled();

    // Swage's own does the work once they ask for it.
    own()!.click();
    if (name === "copy_message") {
      await vi.waitFor(() => expect(writeText).toHaveBeenCalledWith("My question"));
    } else {
      await vi.waitFor(() => expect(save).toHaveBeenCalledOnce());
      expect(await create.mock.calls[0][0].text()).toContain("My question");
    }
    expect(presses).toHaveBeenCalledOnce();
  });

  it.each(["copy_message", "download_transcript"])("disables only the unavailable %s action", async name => {
    vi.mocked(selectWebActions).mockResolvedValueOnce({ modules: { [name]: null } });
    const store = makeConversationStore([], null);
    const saved = store.activeConversation!;
    saved.messages = [{ role: "user", content: "My question", timestamp: saved.created_at }];
    const read = vi.spyOn(conversations, "getConversation").mockResolvedValue(saved);
    const { save } = captureDownload();
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });

    component = mountChannel(store);
    await Promise.resolve();
    flushSync();
    const copy = buttonWithText("Copy message")!;
    expect(copy.disabled).toBe(name === "copy_message");
    copy.click();
    flushSync(() => document.querySelector<HTMLButtonElement>('button[aria-label="Session actions"]')!.click());
    const download = buttonWithText("Download transcript…")!;
    expect(download.disabled).toBe(name === "download_transcript");
    flushSync(() => download.click());

    if (name === "copy_message") {
      expect(document.body.textContent).toContain("Select the text to copy it.");
      expect(writeText).not.toHaveBeenCalled();
      buttonWithText("Download")!.click();
      await vi.waitFor(() => expect(save).toHaveBeenCalledOnce());
    } else {
      expect(document.body.textContent).toContain("Transcript downloads are unavailable for this session.");
      expect(document.querySelector("dialog")).toBeNull();
      expect(read).not.toHaveBeenCalled();
      expect(writeText).toHaveBeenCalledWith("My question");
    }
  });

  it("keeps copying and downloads unavailable when the session choices fail to load", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.mocked(selectWebActions).mockRejectedValueOnce(new Error("offline"));
    const store = makeConversationStore([], null);
    store.activeConversation!.messages = [{ role: "user", content: "My question", timestamp: store.activeConversation!.created_at }];
    component = mountChannel(store);
    await Promise.resolve();
    flushSync(() => document.querySelector<HTMLButtonElement>('button[aria-label="Session actions"]')!.click());
    expect(buttonWithText("Download transcript…")?.disabled).toBe(true);
    expect(buttonWithText("Copy message")?.disabled).toBe(true);
    expect(document.body.textContent).toContain("Reopen this session to try again.");
  });

  it("shows no thread switcher while the conversation has no branch", () => {
    component = mountChannel(makeConversationStore([], null));

    expect(document.querySelector('select[aria-label="Active thread"]')).toBeNull();
  });

  it("lists the main thread first and names each branch by the message it came from", () => {
    component = mountChannel(
      makeConversationStore(
        [
          makeBranch(),
          makeBranch({ child_thread_id: "branch-2" }),
          makeBranch({ child_thread_id: "branch-3", branched_from_preview: null, state: "abandoned" }),
        ],
        null,
      ),
    );

    const switcher = document.querySelector<HTMLSelectElement>('select[aria-label="Active thread"]');
    expect(switcher).not.toBeNull();
    expect(switcher!.value).toBe("");
    const labels = Array.from(switcher!.options, (option) => option.textContent);
    expect(labels[0]).toBe("Main thread");
    expect(labels[1]).toContain("Branch 1 from “What about the other approach?”");
    expect(labels[2]).toContain("Branch 2 from “What about the other approach?”");
    expect(labels[3]).toContain("Branch 3");
    expect(labels[3]).toContain("abandoned");
    expect(document.querySelector('button[aria-label="Abandon branch"]')).toBeNull();
  });

  it("switching the selector selects that thread, and back to the main thread selects null", () => {
    const store = makeConversationStore([makeBranch()], null);
    component = mountChannel(store);

    const switcher = document.querySelector<HTMLSelectElement>('select[aria-label="Active thread"]')!;
    switcher.value = "branch-1";
    switcher.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    expect(store.selectThread).toHaveBeenCalledWith("branch-1");

    const onBranch = makeConversationStore([makeBranch()], "branch-1");
    unmount(component);
    document.body.replaceChildren();
    component = mountChannel(onBranch);
    const back = document.querySelector<HTMLSelectElement>('select[aria-label="Active thread"]')!;
    expect(back.value).toBe("branch-1");
    back.value = "";
    back.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    expect(onBranch.selectThread).toHaveBeenCalledWith(null);
  });

  it("returns the switcher to the thread in view when switching fails", async () => {
    const store = makeConversationStore([makeBranch()], null);
    const error = new Error("conversation is gone");
    store.selectThread.mockRejectedValueOnce(error);
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    component = mountChannel(store);

    const switcher = document.querySelector<HTMLSelectElement>('select[aria-label="Active thread"]')!;
    switcher.value = "branch-1";
    switcher.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    expect(store.selectThread).toHaveBeenCalledWith("branch-1");
    await vi.waitFor(() => expect(consoleError).toHaveBeenCalledWith("Failed to switch thread:", error));
    flushSync();
    expect(switcher.value).toBe("");
  });

  it("offers to reread the selected thread when history could not be recovered and no rows are visible", () => {
    const store = Object.assign(makeConversationStore([makeBranch()], "branch-1"), {
      historyRecoveryIncomplete: true,
    });
    component = mountChannel(store);

    const transcript = document.querySelector('[role="region"][aria-label="Conversation messages"]')!;
    expect(transcript.querySelector('[role="status"] > span')?.textContent).toBe(
      "Some messages in this session could not be loaded, so the history or queue may be incomplete.",
    );
    expect(transcript.textContent).not.toContain("No messages yet");
    const retry = buttonWithText("Reload");
    expect(retry).toBeDefined();
    retry!.click();
    expect(store.selectThread).toHaveBeenCalledWith("branch-1");
  });

  it("offers to abandon the active branch and calls the store when asked", () => {
    const store = makeConversationStore([makeBranch()], "branch-1");
    component = mountChannel(store);

    const abandon = document.querySelector<HTMLButtonElement>('button[aria-label="Abandon branch"]');
    expect(abandon).not.toBeNull();
    abandon!.click();
    expect(store.abandonActiveBranch).toHaveBeenCalledOnce();
    expect(document.querySelector('textarea[aria-label="Message"]')).not.toBeNull();
  });

  it("withholds the abandon control while a turn is running on the branch", () => {
    const store = makeConversationStore([makeBranch()], "branch-1");
    const streamingStore = createStreamingStore({ conversationStore: store });
    component = mountChannel(store, streamingStore);
    expect(document.querySelector('button[aria-label="Abandon branch"]')).not.toBeNull();

    streamingStore.startTurn("still thinking");
    flushSync();
    expect(document.querySelector('button[aria-label="Abandon branch"]')).toBeNull();
  });

  it("lets a person clear a waiting send on an abandoned branch without offering to resend it", async () => {
    const store = makeConversationStore([makeBranch({ state: "abandoned" })], "branch-1");
    const sendMessage = vi.fn();
    const streaming = createStreamingStore({ conversationStore: store, connectionStore: { sendMessage } });
    streaming.startTurn("first send");
    streaming.startTurn("left waiting on the branch");
    // The record read after reconnecting holds no trace of the send.
    streaming.reconcileWaitingSends(
      store.activeConversation!.id, "branch-1", [], [], new Set([sendMessage.mock.lastCall![5]]),
    );
    component = mountChannel(store, streaming);
    await Promise.resolve();
    flushSync();
    const row = document.querySelector('[aria-label="Waiting message"]');
    const actions = Array.from(row?.querySelectorAll("button") ?? []);
    expect(row?.textContent).toContain("left waiting on the branch");
    expect(actions.map((action) => action.textContent)).toEqual(["Copy message", "Clear"]);
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
    actions[0].click();
    expect(writeText).toHaveBeenCalledWith("left waiting on the branch");
    flushSync(() => actions[1].click());
    expect(document.querySelector('[aria-label="Waiting message"]')).toBeNull();
    expect(sendMessage).toHaveBeenCalledTimes(2);
  });

  it("replaces the composer with a notice on an abandoned branch", () => {
    component = mountChannel(makeConversationStore([makeBranch({ state: "abandoned" })], "branch-1"));

    expect(document.querySelector('button[aria-label="Abandon branch"]')).toBeNull();
    expect(document.querySelector('textarea[aria-label="Message"]')).toBeNull();
    expect(document.querySelector('[role="status"]')?.textContent).toContain("closed to new messages");
  });

  it("keeps what was being written when the branch in view is set aside, and sends nothing from there", () => {
    const store = makeConversationStore([makeBranch({ state: "abandoned" })], "branch-1");
    writeDraftText(store.activeConversation!.id, "written before the branch was set aside");
    addDraftPictures(store.activeConversation!.id, [{ name: "chart.png", url: "data:image/png;base64,Y2hhcnQ=" }]);
    component = mountChannel(store);

    const field = document.querySelector<HTMLTextAreaElement>('textarea[aria-label="Message"]');
    expect(field?.value).toBe("written before the branch was set aside");
    expect(document.querySelector('[aria-label="Attachments"]')?.textContent).toContain("chart.png");
    expect(document.querySelector('[role="status"]')?.textContent).toContain("Your draft is kept and moves with you.");
    expect(buttonWithText("Send")?.disabled).toBe(true);

    // Clearing the field does not take it from under the person.
    flushSync(() => {
      field!.value = "";
      field!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    flushSync(() => document.querySelector<HTMLButtonElement>('button[aria-label="Remove chart.png"]')!.click());
    expect(document.querySelector('textarea[aria-label="Message"]')).not.toBeNull();
  });

  it("shows a message an abandoned branch would not take, so that it can be taken elsewhere", async () => {
    const store = makeConversationStore([makeBranch({ state: "abandoned" })], "branch-1");
    const sendMessage = vi.fn();
    const streaming = createStreamingStore({ conversationStore: store, connectionStore: { sendMessage } });
    streaming.startTurn("first send");
    streaming.startTurn("sent as the branch was set aside");
    streaming.handleServerEvent({
      type: "message_refused", client_id: sendMessage.mock.lastCall![5],
      code: "request_failed", message: "This branch takes no more messages.",
    }, store.activeConversation!.id);
    component = mountChannel(store, streaming);
    await Promise.resolve();
    flushSync();

    expect(document.querySelector<HTMLTextAreaElement>('textarea[aria-label="Message"]')?.value)
      .toBe("sent as the branch was set aside");
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("This branch takes no more messages.");
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
    buttonWithText("Copy message")!.click();
    expect(writeText).toHaveBeenCalledWith("sent as the branch was set aside");
    flushSync(() => writeDraftText(store.activeConversation!.id, "Edited draft"));
    expect(buttonWithText("Copy message")).toBeUndefined();
    writeDraftText(store.activeConversation!.id, "");
  });

  it("shows a reply control's waiting question on an abandoned branch", () => {
    const conversationStore = makeConversationStore([makeBranch({ state: "abandoned" })], "branch-1");
    const streamingStore = createStreamingStore({ conversationStore });
    streamingStore.handleServerEvent({
      type: "approval_required",
      approval_id: "approval-1",
      reply_action: { invocation_id: "action-1", message_id: "reply-1" },
      agent_id: "agent-1",
      subject: { kind: "tool_call", tool: "file_write" },
      offered: ["once"],
      tool_name: "file_write",
      prompt: "Plugin reply-notes asks to run tool: file_write",
      timeout_policy: "reject",
    });
    component = mountChannel(conversationStore, streamingStore);

    expect(document.querySelector('[role="dialog"][aria-label="Your answer is needed"]')?.textContent)
      .toContain("Plugin reply-notes asks to run tool: file_write");
    expect(document.querySelector('textarea[aria-label="Message"]')).toBeNull();
  });
});

describe("ConversationChannel pending approval", () => {
  let component: MountedComponent | undefined;

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
  });

  function blockTurnOnApproval(streamingStore: StreamingStore): void {
    streamingStore.handleServerEvent({
      type: "approval_required",
      approval_id: "approval-1",
      turn_id: "turn-1",
      agent_id: "agent-1",
      subject: { kind: "tool_call", tool: "file_write" },
      offered: ["once", "session", "everywhere"],
      tool_name: "file_write",
      prompt: "Allow file_write?",
      timeout_at: new Date(Date.now() + 60_000).toISOString(),
      timeout_policy: "deny",
    });
  }

  it("shows no empty generating bubble while the turn waits on the approval", () => {
    const conversationStore = makeConversationStore([], null);
    const streamingStore = createStreamingStore({ conversationStore });
    component = mountChannel(conversationStore, streamingStore);

    flushSync(() => streamingStore.startTurn("Write the file in the sandbox"));
    expect(document.querySelector('article[aria-label="Assistant message"] .preparation')?.textContent)
      .toContain("Preparing reply");
    expect(document.querySelector(".message.streaming .assistant-content")).toBeNull();
    flushSync(() => blockTurnOnApproval(streamingStore));

    const conversationId = conversationStore.activeConversation!.id;
    expect(streamingStore.streamFor?.(conversationId)?.isStreaming).toBe(true);
    expect(document.querySelector('[role="dialog"][aria-label="Your answer is needed"]')?.textContent)
      .toContain("Allow file_write?");
    expect(document.querySelector('[aria-label="Conversation messages"] [aria-live="polite"]')?.textContent)
      .toBe("Waiting for your answer");
    expect(document.querySelector('article[aria-label="Assistant message"]')).toBeNull();
    expect(document.querySelector(".cursor")).toBeNull();
  });
});

describe("ConversationChannel session header controls", () => {
  const topic: Topic = {
    id: "topic-1",
    name: "Research",
    slug: "research",
    description: "",
    created_at: "2026-04-07T12:00:00Z",
  };
  let component: MountedComponent | undefined;

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
  });

  it("chooses a topic or the general scope before the first message", () => {
    const onChooseDraftTopic = vi.fn();
    const store = { ...makeConversationStore([], null), activeConversation: null };
    component = mountChannel(store, undefined, { topics: [topic], onChooseDraftTopic });

    expect(document.querySelector("h1")?.textContent).toBe("New session");
    const label = Array.from(document.querySelectorAll("label")).find((label) => label.textContent === "Topic");
    const select = label?.control;
    expect(select).toBeInstanceOf(HTMLSelectElement);
    const picker = select as HTMLSelectElement;
    expect(picker.selectedOptions[0]?.textContent).toBe("General (default)");
    expect(Array.from(picker.options, (option) => option.textContent)).toEqual(["General (default)", "Research"]);

    picker.value = topic.id;
    flushSync(() => picker.dispatchEvent(new Event("change", { bubbles: true })));
    picker.value = "";
    flushSync(() => picker.dispatchEvent(new Event("change", { bubbles: true })));
    expect(onChooseDraftTopic.mock.calls).toEqual([[topic.id], [null]]);
  });

  it("keeps the draft topic name available after a failed creation and closes the form on retry", async () => {
    const onCreateTopic = vi.fn<NonNullable<ChannelOptions["onCreateTopic"]>>()
      .mockRejectedValueOnce(new Error("That topic name is taken."))
      .mockResolvedValueOnce(undefined);
    const store = { ...makeConversationStore([], null), activeConversation: null };
    component = mountChannel(store, undefined, { currentTopic: topic, topics: [topic], onCreateTopic });

    const newTopic = Array.from(document.querySelectorAll("option"))
      .find((option) => option.textContent === "New topic…")!;
    const picker = newTopic.closest("select")!;
    picker.value = newTopic.value;
    flushSync(() => picker.dispatchEvent(new Event("change", { bubbles: true })));
    expect(picker.value).toBe(topic.id);

    const label = Array.from(document.querySelectorAll("label"))
      .find((label) => label.textContent === "Name the new topic");
    const name = label?.control as HTMLInputElement;
    expect(buttonWithText("Create topic")?.disabled).toBe(true);
    name.value = "  Archive  ";
    flushSync(() => name.dispatchEvent(new Event("input", { bubbles: true })));
    flushSync(() => buttonWithText("Create topic")!.click());

    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')?.textContent)
      .toBe("That topic name is taken."));
    expect(name.value).toBe("  Archive  ");
    flushSync(() => buttonWithText("Create topic")!.click());

    await vi.waitFor(() => expect(name.isConnected).toBe(false));
    expect(onCreateTopic.mock.calls).toEqual([["Archive"], ["Archive"]]);
  });

  it("opens settings for the session’s topic from the header and the session actions", () => {
    const onOpenTopicSettings = vi.fn();
    component = mountChannel(makeConversationStore([], null), undefined, {
      currentTopic: topic,
      onOpenTopicSettings,
    });
    const actions = document.querySelector<HTMLButtonElement>('button[aria-label="Session actions"]')!;
    flushSync(() => buttonWithText(topic.name)!.click());
    expect(onOpenTopicSettings).toHaveBeenCalledTimes(1);

    flushSync(() => actions.click());
    expect(actions.getAttribute("aria-expanded")).toBe("true");
    flushSync(() => buttonWithText("Topic settings")!.click());
    expect(onOpenTopicSettings).toHaveBeenCalledTimes(2);
    expect(actions.getAttribute("aria-expanded")).toBe("false");
  });

  it("opens the box a login is entered in from the session actions", () => {
    component = mountChannel(makeConversationStore([], null));
    flushSync(() => document.querySelector<HTMLButtonElement>('button[aria-label="Session actions"]')!.click());
    flushSync(() => buttonWithText("Add a login…")!.click());
    expect(document.querySelector('[role="dialog"][aria-label="Add a login"]')).not.toBeNull();
    expect(document.querySelector('textarea[aria-label="Message"]')).not.toBeNull();
  });

  it("leads to the session's browser page from its actions", async () => {
    const onNavigate = vi.fn();
    const store = makeConversationStore([], null);
    component = mountChannel(store, undefined, { onNavigate });
    flushSync(() => document.querySelector<HTMLButtonElement>('button[aria-label="Session actions"]')!.click());
    flushSync(() => buttonWithText("Open its browser")!.click());
    await vi.waitFor(() => expect(onNavigate).toHaveBeenCalledWith(`/browser/page-of-${store.activeConversation!.id}`));
  });

  it("opens the record of the session's model calls from the session actions", () => {
    const navigate = vi.fn();
    const store = makeConversationStore([], null);
    component = mountChannel(store, undefined, { onNavigate: navigate });
    const actions = document.querySelector<HTMLButtonElement>('button[aria-label="Session actions"]')!;

    flushSync(() => actions.click());
    flushSync(() => buttonWithText("Model calls")!.click());

    expect(navigate).toHaveBeenCalledExactlyOnceWith(modelCallsPath(store.activeConversation!.id));
    expect(actions.getAttribute("aria-expanded")).toBe("false");
  });

  it("lets a person keep the session or confirm deletion after seeing the warning", async () => {
    const deleteConversation = vi.fn(async (_id: string) => {});
    const store = { ...makeConversationStore([], null), deleteConversation };
    component = mountChannel(store);
    const actions = document.querySelector<HTMLButtonElement>('button[aria-label="Session actions"]')!;
    const openConfirmation = () => {
      flushSync(() => actions.click());
      flushSync(() => buttonWithText("Delete session…")!.click());
    };

    openConfirmation();
    const question = document.querySelector(".menu-question")!;
    // What a yes deletes, what it may leave, and what it never touches.
    expect(question.textContent).toContain("Delete this session and its messages?");
    expect(question.textContent).toContain("Its workspace folder is deleted too unless something else uses it.");
    expect(question.textContent).toContain("Attached folders are not touched.");
    expect(question.textContent).toContain("This cannot be undone.");
    // Nothing runs in it and no schedule does, so neither is spoken of.
    expect(question.textContent).not.toContain("stopped");
    expect(question.textContent).not.toContain("schedule");
    expect(deleteConversation).not.toHaveBeenCalled();
    flushSync(() => buttonWithText("Cancel")!.click());
    expect(deleteConversation).not.toHaveBeenCalled();
    expect(buttonWithText("Delete session")).toBeUndefined();

    openConfirmation();
    await vi.waitFor(() => expect(buttonWithText("Delete session")!.disabled).toBe(false));
    flushSync(() => buttonWithText("Delete session")!.click());
    expect(deleteConversation).toHaveBeenCalledExactlyOnceWith(store.activeConversation!.id);
    await vi.waitFor(() => expect(actions.getAttribute("aria-expanded")).toBe("false"));
  });

  it("says in the delete question that work running in the session will be stopped", () => {
    const streaming = createStreamingStore();
    const store = makeConversationStore([], null);
    streaming.handleServerEvent({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1" }, store.activeConversation!.id);
    component = mountChannel(store, streaming);

    flushSync(() => document.querySelector<HTMLButtonElement>('button[aria-label="Session actions"]')!.click());
    flushSync(() => buttonWithText("Delete session…")!.click());

    expect(document.querySelector(".menu-question")!.textContent).toContain("The work running in it now will be stopped.");
  });

  it("keeps the delete question open while a reply running in the session adds to it", async () => {
    const detail = writable(makeConversationDetail({ root_thread_id: "root-1" }));
    const inView = fromStore(detail);
    const store = {
      ...makeConversationStore([], null),
      get activeConversation() {
        return inView.current;
      },
    };
    const streaming = createStreamingStore();
    streaming.handleServerEvent({ type: "turn_started", turn_id: "turn-1", thread_id: "root-1" }, get(detail).id);
    component = mountChannel(store, streaming);

    flushSync(() => document.querySelector<HTMLButtonElement>('button[aria-label="Session actions"]')!.click());
    flushSync(() => buttonWithText("Delete session…")!.click());
    await vi.waitFor(() => expect(buttonWithText("Delete session")!.disabled).toBe(false));

    // The reply goes on: a step of it is recorded in the session being asked about.
    flushSync(() => detail.update((session) => ({
      ...session,
      last_activity: "2026-04-07T12:00:02Z",
      messages: [...session.messages, {
        id: "step-1",
        role: "assistant" as const,
        content: "Reading the file.",
        timestamp: "2026-04-07T12:00:02Z",
      }],
    })));

    expect(document.querySelector(".menu-question")?.textContent).toContain("Delete this session and its messages?");
    expect(buttonWithText("Delete session")!.disabled).toBe(false);

    // Another session coming into view is not the one the question was about.
    flushSync(() => detail.set(makeConversationDetail({ id: "another-session", root_thread_id: "root-2" })));
    expect(document.querySelector(".menu-question")).toBeNull();
  });

  it("names in the delete question the schedules that run in the session, and asks for no yes before it knows them", async () => {
    const read = Promise.withResolvers<{ schedules: ReturnType<typeof makeSchedule>[] }>();
    vi.mocked(listSchedules).mockReturnValue(read.promise);
    const deleteConversation = vi.fn(async (_id: string) => {});
    const store = { ...makeConversationStore([], null), deleteConversation };
    const here = store.activeConversation!.id;
    component = mountChannel(store);

    flushSync(() => document.querySelector<HTMLButtonElement>('button[aria-label="Session actions"]')!.click());
    flushSync(() => buttonWithText("Delete session…")!.click());
    expect(buttonWithText("Delete session")!.disabled).toBe(true);

    read.resolve({ schedules: [
      makeSchedule({ id: "here", message: "Read the **inbox** each morning", session: { policy: "continuation", session_id: here } }),
      // A schedule that continues another session, and one that starts its own, stay.
      makeSchedule({ id: "elsewhere", message: "Water the plants", session: { policy: "continuation", session_id: "another-session" } }),
      makeSchedule({ id: "fresh", message: "Review the queue." }),
    ] });
    await vi.waitFor(() => expect(buttonWithText("Delete session")!.disabled).toBe(false));

    const question = document.querySelector(".menu-question")!.textContent;
    expect(question).toContain("The schedule “Read the inbox each morning” runs in this session and will be deleted with it.");
    expect(question).not.toContain("Water the plants");
    expect(question).not.toContain("Review the queue.");
  });

  it("still asks where the schedules could not be read", async () => {
    vi.mocked(listSchedules).mockRejectedValue(new Error("the gateway did not answer"));
    const deleteConversation = vi.fn(async (_id: string) => {});
    component = mountChannel({ ...makeConversationStore([], null), deleteConversation });

    flushSync(() => document.querySelector<HTMLButtonElement>('button[aria-label="Session actions"]')!.click());
    flushSync(() => buttonWithText("Delete session…")!.click());
    await vi.waitFor(() => expect(buttonWithText("Delete session")!.disabled).toBe(false));
    flushSync(() => buttonWithText("Delete session")!.click());

    expect(deleteConversation).toHaveBeenCalledOnce();
  });

  it.each([
    { deleted: true, behaviour: "keeps the next session chosen by the deletion callback" },
    { deleted: false, behaviour: "stays in the current session when the app reports a deletion failure" },
  ])("$behaviour", async ({ deleted }) => {
    const navigate = vi.fn();
    const nextSession = conversationPath("conv-next");
    const store = {
      ...makeConversationStore([], null),
      // App.svelte's deletion callback navigates on success and reports a
      // failure globally before returning without throwing.
      deleteConversation: async () => {
        if (deleted) navigate(nextSession);
      },
    };
    component = mountChannel(store, undefined, { onNavigate: navigate });

    const actions = document.querySelector<HTMLButtonElement>('button[aria-label="Session actions"]')!;
    flushSync(() => actions.click());
    flushSync(() => buttonWithText("Delete session…")!.click());
    await vi.waitFor(() => expect(buttonWithText("Delete session")!.disabled).toBe(false));
    flushSync(() => buttonWithText("Delete session")!.click());
    await vi.waitFor(() => expect(actions.getAttribute("aria-expanded")).toBe("false"));

    expect(navigate.mock.calls).toEqual(deleted ? [[nextSession]] : []);
  });

  it.each([false, true])("requests a surfaces toggle when the panel is open = %s", (surfacesOpen) => {
    const onSetSurfacesOpen = vi.fn();
    component = mountChannel(makeConversationStore([], null), undefined, { surfacesOpen, onSetSurfacesOpen });

    const surfaces = buttonWithText("Surfaces");
    expect(surfaces?.getAttribute("aria-pressed")).toBe(String(surfacesOpen));
    surfaces!.click();
    expect(onSetSurfacesOpen).toHaveBeenCalledExactlyOnceWith(!surfacesOpen);
  });
});

describe("ConversationChannel session previews", () => {
  let component: MountedComponent | undefined;

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
  });

  it.each([
    ["**Amber Cabinet** - **Size:** `120 × 60 cm`", "Amber Cabinet - Size: 120 × 60 cm"],
    ["## Ingredients\n\n| Name | ID |\n| --- | --- |\n| Lentils | 42 |", "Ingredients Name ID Lentils 42"],
    ["[Open child](swage://session/child-id)", "Open child"],
  ])("shows the opening message as a plain session heading: %s", (source, expected) => {
    const store = makeConversationStore([], null);
    const summary = makeConversationSummary({ id: store.activeConversation!.id, opening_message: source });
    component = mountChannel({ ...store, conversations: [summary] });
    const heading = document.querySelector('section[aria-label="Session"] h1');
    expect(heading?.textContent).toBe(expected);
    expect(heading?.getAttribute("title")).toBe(expected);
  });

  it("uses the first person-authored message for an unlisted session’s heading", () => {
    const store = makeConversationStore([], null);
    const timestamp = "2026-04-07T12:00:00Z";
    component = mountChannel({
      ...store,
      activeConversation: makeConversationDetail({
        messages: [
          { id: "msg-1", role: "assistant", content: "Ready for a request.", timestamp },
          { id: "msg-2", role: "user", content: "Check the **inventory**", timestamp },
          { id: "msg-3", role: "user", content: "Then update the list", timestamp },
        ],
      }),
    });
    expect(document.querySelector('section[aria-label="Session"] h1')?.textContent).toBe("Check the inventory");
  });
});

describe("ConversationChannel session agent identity", () => {
  let component: MountedComponent | undefined;

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
  });

  it.each([
    ["fixture-reader", "Fixture reader"],
    ["same-id", "Second topic reader"],
    ["unlisted-definition", "Unavailable agent"],
    ["platform-worker", "Workflow worker"],
  ])("shows the loaded session identity for %s instead of the creation default", (agentId, expected) => {
    const store = makeConversationStore([], null);
    component = mountChannel(
      { ...store, activeConversation: makeConversationDetail({ agent_id: agentId, agent_display_name: expected }) },
      undefined,
      {
        agentDefinitions: [
          makeAgentDefinition("gateway", "built_in", { display_name: "Swage default", is_builtin: true }),
          makeAgentDefinition("fixture-reader", "global", { display_name: "Fixture reader" }),
          makeAgentDefinition("same-id", "topic", { display_name: "First topic reader" }),
        ],
      },
    );

    expect(document.querySelector('[aria-label="Session agent"]')?.textContent).toBe(expected);
  });
});

describe("ConversationChannel draft permissions", () => {
  let component: MountedComponent | undefined;

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
  });

  function mountDraft(given: PermissionPreset, options: ChannelOptions = {}) {
    const onChooseDraftPermissions = vi.fn();
    const store = makeConversationStore([], null);
    Object.defineProperty(store, "activeConversation", { get: () => null });
    component = mountChannel(store, undefined, {
      agentDefinitions: [makeAgentDefinition("assistant", "built_in", {
        is_default: true,
        session_start: { permission_preset: given, ask_before_changes: false, sandbox_enabled: true },
      })],
      onChooseDraftPermissions,
      ...options,
    });
    return onChooseDraftPermissions;
  }

  const menu = () => document.querySelector<HTMLSelectElement>('select[aria-label="Permissions"]')!;
  const confirmation = () => document.querySelector('[role="alertdialog"]');
  function choose(preset: PermissionPreset): void {
    menu().value = preset;
    flushSync(() => menu().dispatchEvent(new Event("change", { bubbles: true })));
  }

  it("shows what the topic gives, and then what the person chose", () => {
    mountDraft("takes_what_it_needs");
    expect(menu().value).toBe("takes_what_it_needs");
    unmount(component!);
    mountDraft("takes_what_it_needs", { draftPermissions: { preset: "workspace", ask_before_changes: false, confirmed: false } });
    expect(menu().value).toBe("workspace");
  });

  it("hands on a way that needs no confirming at once", async () => {
    const chosen = mountDraft("workspace");
    choose("unrestricted_but_asks");
    await vi.waitFor(() => expect(chosen).toHaveBeenCalledExactlyOnceWith({ preset: "unrestricted_but_asks", ask_before_changes: false, confirmed: false }));
    expect(confirmation()).toBeNull();
  });

  it("confirms no limits before the session takes it", async () => {
    const chosen = mountDraft("workspace");
    choose("unrestricted");
    await vi.waitFor(() => expect(confirmation()).not.toBeNull());
    expect(chosen).not.toHaveBeenCalled();
    expect(menu().value).toBe("workspace");

    flushSync(() => buttonWithText("Cancel")!.click());
    expect(confirmation()).toBeNull();
    expect(chosen).not.toHaveBeenCalled();
    // Someone at a keyboard goes on from the menu they chose in.
    expect(document.activeElement).toBe(menu());

    choose("unrestricted");
    await vi.waitFor(() => expect(confirmation()).not.toBeNull());
    flushSync(() => buttonWithText("Start with no limits")!.click());
    expect(chosen).toHaveBeenCalledExactlyOnceWith({ preset: "unrestricted", ask_before_changes: false, confirmed: true });
  });

  it("does not confirm no limits again once told never to ask, and leaves the gateway to agree", async () => {
    vi.mocked(listRememberedAnswers).mockResolvedValueOnce({ answers: [{
      id: "a1", subject: { kind: "unrestricted" }, remembered_for: { scope: "everywhere" }, remembered_at: "2026-01-01T00:00:00Z",
    }] });
    const chosen = mountDraft("workspace");
    choose("unrestricted");
    await vi.waitFor(() => expect(chosen).toHaveBeenCalledExactlyOnceWith({ preset: "unrestricted", ask_before_changes: false, confirmed: false }));
    expect(confirmation()).toBeNull();
  });
});

describe("ConversationChannel active helpers", () => {
  let component: MountedComponent | undefined;

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
    vi.restoreAllMocks();
  });

  function storeWithHelpers() {
    const store = makeConversationStore([], null);
    store.activeConversation!.active_helpers = [
      {
        delegate_message_id: "del-1",
        child_session_id: "child-session-1",
        child_thread_id: "child-thread-1",
        child_turn_id: "child-turn-1",
        target_agent_id: "researcher",
        target_agent_display_name: "Researcher",
        child_name: "scout",
        task_preview: "Compare API designs",
        started_at: "2026-12-30T17:00:00Z",
      },
      {
        delegate_message_id: "del-2",
        child_session_id: "child-session-2",
        child_thread_id: "child-thread-2",
        child_turn_id: "child-turn-2",
        target_agent_id: "reviewer",
        target_agent_display_name: "Reviewer",
        child_name: null,
        task_preview: "Check edge cases",
        started_at: "2026-12-30T17:00:05Z",
      },
    ];
    return store;
  }

  it("shows running helpers with links to inspect them and a control to stop each", async () => {
    const onNavigate = vi.fn();
    const stopSpy = vi.spyOn(conversations, "stopConversationTurn").mockResolvedValue();
    const store = storeWithHelpers();
    component = mountChannel(store, undefined, { onNavigate });

    const strip = document.querySelector('[aria-label="Running helpers"]');
    expect(strip?.textContent).toContain("2 helpers running");
    expect(strip?.textContent).toContain("scout (Researcher)");
    expect(strip?.textContent).toContain("Compare API designs");
    expect(strip?.textContent).toContain("Reviewer");

    const link = strip?.querySelector<HTMLAnchorElement>('a[href="/conversations/child-session-1"]');
    expect(link).not.toBeNull();
    flushSync(() => link!.click());
    expect(onNavigate).toHaveBeenCalledWith("/conversations/child-session-1");

    const stopOne = strip?.querySelector<HTMLButtonElement>('button[aria-label="Stop scout (Researcher)"]');
    expect(stopOne).not.toBeNull();
    flushSync(() => stopOne!.click());
    await vi.waitFor(() => expect(stopSpy).toHaveBeenCalledExactlyOnceWith("child-session-1", "child-turn-1"));
  });

  it("stops every helper and leaves the agent's own reply going", async () => {
    const stopSpy = vi.spyOn(conversations, "stopConversationTurn").mockResolvedValue();
    const store = storeWithHelpers();
    const streaming = createStreamingStore({ conversationStore: store });
    void streaming.startTurn("How do they compare?");
    component = mountChannel(store, streaming);

    flushSync(() => buttonWithText("Stop all")!.click());
    await vi.waitFor(() => expect(stopSpy.mock.calls).toEqual([["child-session-1", "child-turn-1"], ["child-session-2", "child-turn-2"]]));
  });

  it("stops the conversation's work as one where no reply is running", async () => {
    const stopSpy = vi.spyOn(conversations, "stopConversationTurn").mockResolvedValue();
    const store = storeWithHelpers();
    component = mountChannel(store);

    flushSync(() => buttonWithText("Stop all")!.click());
    await vi.waitFor(() => expect(buttonWithText("Stop all")).toBeDefined());
    expect(stopSpy).toHaveBeenCalledExactlyOnceWith(store.activeConversation!.id);
  });

  it("says that a stop failed, but not for a helper that finished first", async () => {
    vi.spyOn(conversations, "stopConversationTurn").mockImplementation(async (id) => {
      if (id === "child-session-1") throw new ApiError(409, "conflict", "Nothing is running.");
      throw new Error("Swage could not be reached.");
    });
    const store = storeWithHelpers();
    const streaming = createStreamingStore({ conversationStore: store });
    void streaming.startTurn("How do they compare?");
    component = mountChannel(store, streaming);

    flushSync(() => buttonWithText("Stop all")!.click());
    const alert = await vi.waitFor(() => {
      const found = document.querySelector('[aria-label="Running helpers"] [role="alert"]');
      expect(found).not.toBeNull();
      return found!;
    });
    expect(alert.textContent).toBe("Swage could not be reached.");
    expect(buttonWithText("Stop all")!.disabled).toBe(false);
  });
});
