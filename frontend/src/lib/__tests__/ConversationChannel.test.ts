// @vitest-environment jsdom
/**
 * The conversation channel's thread controls: the switcher that lists the
 * root thread and every branch, the abandon control on an active branch,
 * and the composer giving way to a notice on an abandoned one, where a
 * waiting question is still shown; and a turn
 * blocked on an approval showing its card pinned in view.
 */
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";

import ConversationChannel from "../components/ConversationChannel.svelte";
import type { ConnectionStore } from "../stores/connection";
import type { ConversationStore } from "../stores/conversations";
import { createStreamingStore, type StreamingStore } from "../stores/streaming";
import type { ConversationBranch } from "../types";
import { makeConversationDetail, makeConversationSummary } from "./fixtures/conversations";
import { makeAgentDefinition } from "./fixtures/agent-definitions";

type MountedComponent = ReturnType<typeof mount>;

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
): MountedComponent {
  const component = mount(ConversationChannel, {
    target: document.body,
    props: {
      conversationStore,
      connectionStore: makeConnectionStore(),
      streamingStore,
      onRetry: () => {},
      selectedAgentId: "",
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

  it("shows no thread switcher while the conversation has no branch", () => {
    component = mountChannel(makeConversationStore([], null));

    expect(document.querySelector('select[aria-label="Active thread"]')).toBeNull();
  });

  it("lists the main thread first and names each branch by the message it came from", () => {
    component = mountChannel(
      makeConversationStore(
        [makeBranch(), makeBranch({ child_thread_id: "branch-2", branched_from_preview: null, state: "abandoned" })],
        null,
      ),
    );

    const switcher = document.querySelector<HTMLSelectElement>('select[aria-label="Active thread"]');
    expect(switcher).not.toBeNull();
    expect(switcher!.value).toBe("");
    const labels = Array.from(switcher!.options, (option) => option.textContent);
    expect(labels[0]).toBe("Main thread");
    expect(labels[1]).toContain("Branch from “What about the other approach?”");
    expect(labels[2]).toContain("Branch");
    expect(labels[2]).toContain("abandoned");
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
    store.selectThread.mockRejectedValueOnce(new Error("conversation is gone"));
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    component = mountChannel(store);

    const switcher = document.querySelector<HTMLSelectElement>('select[aria-label="Active thread"]')!;
    switcher.value = "branch-1";
    switcher.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    expect(store.selectThread).toHaveBeenCalledWith("branch-1");
    await vi.waitFor(() => expect(consoleError).toHaveBeenCalled());
    flushSync();
    expect(switcher.value).toBe("");
    consoleError.mockRestore();
  });

  it("offers to reread the selected thread when history could not be recovered and no rows are visible", () => {
    const store = Object.assign(makeConversationStore([makeBranch()], "branch-1"), {
      historyRecoveryIncomplete: true,
    });
    component = mountChannel(store);

    expect(document.body.textContent).toContain("Could not recover the complete conversation");
    expect(document.body.textContent).not.toContain("No messages");
    const retry = Array.from(document.querySelectorAll("button"))
      .find((button) => button.textContent?.trim() === "Retry reading thread");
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
    expect(document.querySelector("textarea")).not.toBeNull();
  });

  it("withholds the abandon control while a turn is running on the branch", () => {
    const store = makeConversationStore([makeBranch()], "branch-1");
    const streamingStore = createStreamingStore({ conversationStore: store });
    component = mount(ConversationChannel, {
      target: document.body,
      props: {
        conversationStore: store,
        connectionStore: makeConnectionStore(),
        streamingStore,
        onRetry: () => {},
        selectedAgentId: "",
      },
    });
    flushSync();
    expect(document.querySelector('button[aria-label="Abandon branch"]')).not.toBeNull();

    streamingStore.startTurn("still thinking");
    flushSync();
    expect(document.querySelector('button[aria-label="Abandon branch"]')).toBeNull();
  });

  it("lets a person clear a waiting send on an abandoned branch without offering to resend it", () => {
    const store = makeConversationStore([makeBranch({ state: "abandoned" })], "branch-1");
    const sendMessage = vi.fn();
    const streaming = createStreamingStore({ conversationStore: store, connectionStore: { sendMessage } });
    streaming.startTurn("first send");
    streaming.startTurn("left waiting on the branch");
    streaming.handleServerEvent({
      type: "error", code: "not_connected", message: "The send could not be confirmed.",
      deliveryClientId: sendMessage.mock.lastCall![5],
    }, store.activeConversation!.id);
    component = mountChannel(store, streaming);
    const row = document.querySelector('[aria-label="Waiting message"]');
    const actions = Array.from(row?.querySelectorAll("button") ?? []);
    expect(row?.textContent).toContain("left waiting on the branch");
    expect(actions.map((action) => action.textContent)).toEqual(["Clear"]);
    flushSync(() => actions[0].click());
    expect(document.querySelector('[aria-label="Waiting message"]')).toBeNull();
    expect(sendMessage).toHaveBeenCalledTimes(2);
  });

  it("replaces the composer with a notice on an abandoned branch", () => {
    component = mountChannel(makeConversationStore([makeBranch({ state: "abandoned" })], "branch-1"));

    expect(document.querySelector('button[aria-label="Abandon branch"]')).toBeNull();
    expect(document.querySelector("textarea")).toBeNull();
    expect(document.querySelector('[role="status"]')?.textContent).toContain("abandoned");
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

    expect(document.querySelector('[role="dialog"][aria-label="Approval required"]')?.textContent)
      .toContain("Plugin reply-notes asks to run tool: file_write");
    expect(document.querySelector("textarea")).toBeNull();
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
    streamingStore.startTurn("Write the file in the sandbox");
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
    blockTurnOnApproval(streamingStore);
    component = mountChannel(conversationStore, streamingStore);

    const conversationId = conversationStore.activeConversation!.id;
    expect(streamingStore.streamFor?.(conversationId)?.isStreaming).toBe(true);
    expect(document.querySelector(".message.assistant.streaming")).toBeNull();
    expect(document.querySelector(".cursor")).toBeNull();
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
  ])("shows the opening message as a plain selector label: %s", (source, expected) => {
    const store = makeConversationStore([], null);
    const summary = makeConversationSummary({ id: store.activeConversation!.id, opening_message: source });
    component = mountChannel({ ...store, conversations: [summary] });
    expect(document.querySelector('select[aria-label="Active conversation"] option')?.textContent).toBe(expected);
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
    component = mount(ConversationChannel, {
      target: document.body,
      props: {
        conversationStore: {
          ...store,
          activeConversation: makeConversationDetail({ agent_id: agentId, agent_display_name: expected }),
        },
        connectionStore: makeConnectionStore(),
        streamingStore: createStreamingStore(),
        onRetry: () => {},
        selectedAgentId: "",
        agentDefinitions: [
          makeAgentDefinition("gateway", "built_in", { display_name: "Swage default", is_builtin: true }),
          makeAgentDefinition("fixture-reader", "global", { display_name: "Fixture reader" }),
          makeAgentDefinition("same-id", "topic", { display_name: "First topic reader" }),
        ],
      },
    });
    flushSync();

    const indicator = document.querySelector<HTMLElement>('.session-bar [aria-label="Session agent"], .session-bar select[aria-label="Agent"]');
    expect(indicator).not.toBeNull();
    const displayed = indicator instanceof HTMLSelectElement
      ? indicator.selectedOptions[0]?.textContent
      : indicator?.textContent;
    expect(displayed).toBe(expected);
  });
});
