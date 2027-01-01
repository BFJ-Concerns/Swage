// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { createClassComponent } from "svelte/legacy";
import { compile } from "svelte/compiler";
import messageInputSource from "../components/MessageInput.svelte?raw";

import MessageInput from "../components/MessageInput.svelte";
import { forgetSessionEffort } from "../stores/session-effort";
import { IDBFactory, IDBObjectStore } from "fake-indexeddb";
import { saveInline } from "./fixtures/inline-picture";
import { openShelf } from "../kept-in-browser";
import { get } from "svelte/store";
import {
  addDraftPictures, appendToDraft, draftOf, drafts, forgetDraftsForTest,
  keepDrafts, UNSTARTED_SESSION, writeDraftText,
} from "../stores/drafts";
import { createStreamingStore, withConversationAutoCreate } from "../stores/streaming";
import { createConversationStore } from "../stores/conversations";
import { ApiError } from "../api/error";
import { listSkills } from "../api/skills";
import * as conversationsApi from "../api/conversations";
import type { ConversationDetail } from "../types";
import type { KeptSend } from "../stores/kept-sends";
import type { StreamingStore, StreamingStoreOptions } from "../stores/streaming";
import type { Effort } from "../protocol/Effort";
import type { EffortChoices } from "../protocol/EffortChoices";
import type { WorkSurfaceChannel } from "../api/work-surface";
import type { ServerEvent } from "../protocol/ServerEvent";

vi.mock("../api/conversations");
vi.mock("../api/skills");
vi.mock("../api/materials", () => ({ listAttachedMaterials: vi.fn(async () => []) }));

type MountedComponent = ReturnType<typeof mount>;

function makeStreamingStore(isStreaming = false): StreamingStore {
  return {
    get isStreaming() {
      return isStreaming;
    },
    get activeTurnGeneration() {
      return 0;
    },
    get parts() {
      return [];
    },
    get streamedContent() {
      return "";
    },
    get turnError() {
      return null;
    },
    get turnStartedAt() {
      return null;
    },
    get activeToolCalls() {
      return [];
    },
    get providerRetry() {
      return null;
    },
    get pendingApproval() {
      return null;
    },
    get turnAwaitingAnswer() {
      return false;
    },
    handleServerEvent: vi.fn(),
    startTurn: vi.fn<StreamingStore["startTurn"]>((_prompt, _model, _agent, _effort, _pictures, source) => {
      if (typeof source === "function") source()();
    }),
    cancelTurn: vi.fn(async () => {}),
    clearConnectionError: () => {},
    awaitQuestionReplay: () => {},
    reconcileAfterReconnect: vi.fn(),
  };
}

describe("MessageInput", () => {
  let component: MountedComponent | undefined;

  afterEach(() => {
    if (component) {
      unmount(component);
      component = undefined;
    }
    document.body.innerHTML = "";
  });

  function mountComponent(
    store?: StreamingStore,
    props: {
      modelOptions?: string[];
      topicId?: string;
      skillAgentId?: string;
      modelNames?: Record<string, string>;
      unavailableModel?: string | null;
      selectedModelId?: string | null;
      sessionId?: string | null;
      threadId?: string | null;
      modelCatalogueReady?: boolean;
      canSelectAgent?: boolean;
      onNavigate?: (path: string) => void;
      effortChoices?: Record<string, EffortChoices>;
      sessionEffort?: Effort | null;
      followDefault?: boolean;
      openChannel?: () => WorkSurfaceChannel;
      closed?: string | null;
      helpersAtWork?: boolean;
    } = {},
  ): StreamingStore {
    const resolvedStore = store ?? makeStreamingStore();
    component = mount(MessageInput, {
      target: document.body,
      props: { store: resolvedStore, ...props },
    });
    return resolvedStore;
  }

  function textarea(): HTMLTextAreaElement {
    return document.querySelector<HTMLTextAreaElement>('textarea[aria-label="Message"]')!;
  }

  function button(name: string): HTMLButtonElement | undefined {
    return Array.from(document.querySelectorAll("button")).find(
      (control) => (control.getAttribute("aria-label") ?? control.textContent?.trim()) === name,
    );
  }

  function setTextareaValue(value: string): void {
    const input = textarea();
    flushSync(() => {
      input.value = value;
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
  }

  it("has what was written in a conversation when the composer comes back to it", () => {
    mountComponent(undefined, { sessionId: "first" });
    setTextareaValue("not sent yet");

    // The composer goes whenever the person looks at another page.
    unmount(component!);
    mountComponent(undefined, { sessionId: "second" });
    expect(textarea().value).toBe("");
    setTextareaValue("for the second conversation");

    unmount(component!);
    mountComponent(undefined, { sessionId: "first" });
    expect(textarea().value).toBe("not sent yet");
  });

  it("keeps what is written for a session that has not started apart from a conversation's", () => {
    mountComponent(undefined, { sessionId: null, modelOptions: ["model-a"], modelCatalogueReady: true });
    setTextareaValue("for a new session");

    unmount(component!);
    mountComponent(undefined, { sessionId: "first" });
    expect(textarea().value).toBe("");

    unmount(component!);
    mountComponent(undefined, { sessionId: null, modelOptions: ["model-a"], modelCatalogueReady: true });
    expect(textarea().value).toBe("for a new session");
  });

  it("holds what is written and sends nothing where the composer is closed", () => {
    const store = mountComponent(undefined, { sessionId: "first", closed: "This branch is closed to new messages." });
    setTextareaValue("written before the branch was set aside");

    flushSync(() => {
      textarea().dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    });

    expect(button("Send")?.disabled).toBe(true);
    expect(store.startTurn).not.toHaveBeenCalled();
    expect(textarea().value).toBe("written before the branch was set aside");
  });

  it("offers the scope’s commands and completes a choice without sending", async () => {
    // A switched-off skill has no command, so "assembly" is never offered.
    vi.mocked(listSkills).mockResolvedValue(["notes", "check", "assembly"].map((name) => ({
      name, description: "About " + name, level: "topic", tools: [], always_active: false, shipped: false,
      switched_on: name !== "assembly",
    })));
    const store = mountComponent(undefined, { topicId: "work", skillAgentId: "writer" });
    const key = (key: string) => flushSync(() => {
      textarea().dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true }));
    });
    const options = () => document.querySelectorAll<HTMLButtonElement>('[role="option"]');
    setTextareaValue("/");
    await vi.waitFor(() => expect(options()).toHaveLength(2));
    expect(listSkills).toHaveBeenCalledWith("work", "writer");
    key("ArrowUp");
    expect(textarea().getAttribute("aria-activedescendant")).toBe(options()[1].id);
    key("ArrowDown");
    key("Tab");
    expect(textarea().value).toBe("/check ");
    expect(options()).toHaveLength(0);
    setTextareaValue("/n");
    await vi.waitFor(() => expect(options()).toHaveLength(1));
    key("Escape");
    expect(textarea().value).toBe("/n");
    expect(options()).toHaveLength(0);
    setTextareaValue("/notes/file");
    expect(document.querySelector('[role="listbox"]')).toBeNull();
    setTextareaValue("/no");
    await vi.waitFor(() => expect(options()).toHaveLength(1));
    flushSync(() => options()[0].click());
    expect(textarea().value).toBe("/notes ");
    expect(store.startTurn).not.toHaveBeenCalled();
  });

  it("reads the skills again as the person types on after a failed reading", async () => {
    vi.mocked(listSkills).mockRejectedValueOnce(new Error("Failed to fetch")).mockResolvedValue([{
      name: "notes", description: "Notes", level: "topic", tools: [], always_active: false, shipped: false, switched_on: true,
    }]);
    const readings = () => vi.mocked(listSkills).mock.calls.length;
    const before = readings();
    mountComponent();
    setTextareaValue("/");
    await vi.waitFor(() => expect(document.querySelector(".suggestions .notice")?.textContent?.trim())
      .toBe("Could not load skills. Keep typing to try again, or send as text."));
    expect(readings() - before).toBe(1);
    // What the notice asks for keeps the list open and reads it again.
    setTextareaValue("/n");
    await vi.waitFor(() => expect(document.querySelectorAll('[role="option"]')).toHaveLength(1));
    expect(readings() - before).toBe(2);
    // A list that was read is not read again for each letter.
    setTextareaValue("/no");
    await vi.waitFor(() => expect(document.querySelectorAll('[role="option"]')).toHaveLength(1));
    expect(readings() - before).toBe(2);
  });

  it("keeps a partial inline name in the draft while suggestions load", () => {
    vi.mocked(listSkills).mockReturnValueOnce(new Promise(() => {}));
    const store = mountComponent();
    setTextareaValue("Try /no");
    flushSync(() => textarea().dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true })));
    expect(store.startTurn).not.toHaveBeenCalled();
    expect(textarea().value).toBe("Try /no");
  });

  it("completes the slash name at the caret and preserves the surrounding text", async () => {
    vi.mocked(listSkills).mockResolvedValue([{
      name: "notes", description: "Notes", level: "topic", tools: [], always_active: false, shipped: false, switched_on: true,
    }]);
    const store = mountComponent();
    for (const text of ["https://example.org/no", "Open /notes/file", "A/B", "Try `use /no`"]) {
      setTextareaValue(text);
      expect(document.querySelector('[role="listbox"]')).toBeNull();
    }
    setTextareaValue("Use /no here.");
    flushSync(() => {
      textarea().setSelectionRange(7, 7);
      textarea().dispatchEvent(new Event("selectionchange"));
    });
    const option = () => document.querySelector<HTMLButtonElement>('[role="option"]');
    await vi.waitFor(() => expect(option()).not.toBeNull());
    flushSync(() => option()!.click());
    expect(textarea().value).toBe("Use /notes here.");
    expect(textarea().selectionStart).toBe("Use /notes ".length);
    expect(store.startTurn).not.toHaveBeenCalled();
  });

  it("replaces the rest of the chosen name after the caret and keeps any other word", async () => {
    vi.mocked(listSkills).mockResolvedValue([{
      name: "notes", description: "Notes", level: "topic", tools: [], always_active: false, shipped: false, switched_on: true,
    }]);
    mountComponent();
    const option = () => document.querySelector<HTMLButtonElement>('[role="option"]');
    const edit = (value: string, caret: number, typed: string | null = null) => flushSync(() => {
      textarea().value = value;
      textarea().setSelectionRange(caret, caret);
      textarea().dispatchEvent(new InputEvent("input", { data: typed, bubbles: true }));
    });
    const select = (start: number, end: number) => flushSync(() => {
      textarea().setSelectionRange(start, end);
      textarea().dispatchEvent(new Event("selectionchange"));
    });
    const moveCaret = (caret: number) => select(caret, caret);
    edit("Use /note here.", "Use /note here.".length);
    moveCaret("Use /no".length);
    await vi.waitFor(() => expect(option()).not.toBeNull());
    flushSync(() => option()!.click());
    expect(textarea().value).toBe("Use /notes here.");
    edit("Use for now", "Use ".length);
    edit("Use /for now", "Use /".length, "/");
    edit("Use /nofor now", "Use /no".length, "o");
    await vi.waitFor(() => expect(option()).not.toBeNull());
    flushSync(() => option()!.click());
    expect(textarea().value).toBe("Use /notes for now");
    // A pasted slash carries no typed data.
    edit("Paste here", "Paste ".length);
    edit("Paste /here", "Paste /".length);
    await vi.waitFor(() => expect(option()).not.toBeNull());
    flushSync(() => option()!.click());
    expect(textarea().value).toBe("Paste /notes here");
    // Deleting the space between a slash and the next word joins them.
    edit("Join / now", "Join /".length);
    edit("Join /now", "Join /".length);
    await vi.waitFor(() => expect(option()).not.toBeNull());
    flushSync(() => option()!.click());
    expect(textarea().value).toBe("Join /notes now");
    // Leaving the typed name and coming back keeps the word's boundary.
    edit("Use for now", "Use ".length);
    edit("Use /for now", "Use /".length, "/");
    edit("Use /nfor now", "Use /n".length, "n");
    edit("Use /nofor now", "Use /no".length, "o");
    moveCaret(0);
    moveCaret("Use /no".length);
    await vi.waitFor(() => expect(option()).not.toBeNull());
    flushSync(() => option()!.click());
    expect(textarea().value).toBe("Use /notes for now");
    // Deleting a letter inside a name leaves the rest of it the name's.
    edit("Use /noxte here", "Use /noxte here".length);
    moveCaret("Use /no".length);
    edit("Use /note here", "Use /no".length);
    await vi.waitFor(() => expect(option()).not.toBeNull());
    flushSync(() => option()!.click());
    expect(textarea().value).toBe("Use /notes here");
    // A typed slash and name, selected and typed over.
    edit("Use /nfor now", "Use /nfor now".length);
    select("Use ".length, "Use /n".length);
    edit("Use /nofor now", "Use /no".length);
    await vi.waitFor(() => expect(option()).not.toBeNull());
    flushSync(() => option()!.click());
    expect(textarea().value).toBe("Use /notes for now");
    // The word after the name corrected, then the caret back after the name.
    edit("Use /nbor now", "Use /nbor now".length);
    select("Use /n".length, "Use /nb".length);
    edit("Use /nfor now", "Use /nf".length, "f");
    moveCaret("Use /n".length);
    await vi.waitFor(() => expect(option()).not.toBeNull());
    flushSync(() => option()!.click());
    expect(textarea().value).toBe("Use /notes for now");
    // A space put in before a slash that was typed inside a word.
    edit("Use/nfor now", "Use/nfor now".length);
    moveCaret("Use".length);
    edit("Use /nfor now", "Use ".length, " ");
    moveCaret("Use /n".length);
    await vi.waitFor(() => expect(option()).not.toBeNull());
    flushSync(() => option()!.click());
    expect(textarea().value).toBe("Use /notes for now");
    // A typed name that shares its first letter with the word.
    edit("Use now", "Use now".length);
    moveCaret("Use ".length);
    edit("Use /now", "Use /".length, "/");
    edit("Use /nnow", "Use /n".length, "n");
    await vi.waitFor(() => expect(option()).not.toBeNull());
    flushSync(() => option()!.click());
    expect(textarea().value).toBe("Use /notes now");
    // A selected letter inside a name, typed over.
    edit("Use /nxt here", "Use /nxt here".length);
    select("Use /n".length, "Use /nx".length);
    edit("Use /not here", "Use /no".length, "o");
    await vi.waitFor(() => expect(option()).not.toBeNull());
    flushSync(() => option()!.click());
    expect(textarea().value).toBe("Use /notes here");
    // Two names typed before two words; completing the first keeps both.
    edit("Use for and then", "Use for and then".length);
    moveCaret("Use ".length);
    edit("Use /for and then", "Use /".length, "/");
    edit("Use /nfor and then", "Use /n".length, "n");
    moveCaret("Use /nfor and ".length);
    edit("Use /nfor and /then", "Use /nfor and /".length, "/");
    moveCaret("Use /n".length);
    await vi.waitFor(() => expect(option()).not.toBeNull());
    flushSync(() => option()!.click());
    expect(textarea().value).toBe("Use /notes for and /then");
    moveCaret("Use /notes for and /".length);
    edit("Use /notes for and /nthen", "Use /notes for and /n".length, "n");
    await vi.waitFor(() => expect(option()).not.toBeNull());
    flushSync(() => option()!.click());
    expect(textarea().value).toBe("Use /notes for and /notes then");
  });

  it("completes a name typed into a restored refused message and keeps the word after it", async () => {
    vi.mocked(listSkills).mockResolvedValue([{
      name: "notes", description: "Notes", level: "topic", tools: [], always_active: false, shipped: false, switched_on: true,
    }]);
    const refused = { client_id: "refused", content: "Use for now", reason: "Refused.", thread_id: null, attachments: [] };
    const store = {
      ...makeStreamingStore(),
      streamFor: () => ({ refusedSends: [refused], isStreaming: false }),
      takeRefusedSend: vi.fn((_session, _id, receive) => { receive()(); return true; }),
    } as unknown as StreamingStore;
    mountComponent(store, { sessionId: "session" });
    flushSync();
    expect(textarea().value).toBe("Use for now");
    flushSync(() => {
      textarea().value = "Use /nfor now";
      textarea().setSelectionRange("Use /n".length, "Use /n".length);
      textarea().dispatchEvent(new InputEvent("input", { data: "n", bubbles: true }));
    });
    const option = () => document.querySelector<HTMLButtonElement>('[role="option"]');
    await vi.waitFor(() => expect(option()).not.toBeNull());
    flushSync(() => option()!.click());
    expect(textarea().value).toBe("Use /notes for now");
  });

  it("offers names outside code and none inside it", async () => {
    vi.mocked(listSkills).mockResolvedValue([{
      name: "notes", description: "Notes", level: "topic", tools: [], always_active: false, shipped: false, switched_on: true,
    }]);
    mountComponent();
    for (const text of ["Try ``a ` b /no``", "````\n```\n/no", "~~~\n/no", "> ~~~\n> /no", "Example:\n\n    /no"]) {
      setTextareaValue(text);
      expect(document.querySelector('[role="listbox"]')).toBeNull();
    }
    setTextareaValue("Try ``a ` b`` /no");
    await vi.waitFor(() => expect(document.querySelector('[role="option"]')).not.toBeNull());
  });

  it.each(["delegation", "schedule"])("offers Stop for an opened processing %s turn and settles its cancellation", async (origin) => {
    vi.mocked(conversationsApi.getConversation).mockResolvedValue({
      id: "external", topic_id: null, created_at: "2026-10-20T00:00:00Z", last_activity: "2026-10-20T00:00:00Z",
      messages: [{ role: "user", origin, content: "Work in progress", timestamp: "2026-10-20T00:00:00Z", turn_state: "processing", turn_id: "turn-stopped" }],
    } as ConversationDetail);
    const conversations = createConversationStore();
    await conversations.selectConversation("external");
    const stopTurn = vi.fn(async () => {});
    const store = createStreamingStore({ conversationStore: conversations, connectionStore: { sendMessage: vi.fn() }, stopTurn });
    component = mount(MessageInput, { target: document.body, props: { store, sessionId: "external" } });
    flushSync();
    const stop = button("Stop");
    expect(stop?.textContent?.trim()).toBe("Stop");
    flushSync(() => stop!.click());
    expect(stopTurn).toHaveBeenCalledWith("external");
    flushSync(() => store.handleServerEvent({ type: "cancelled", turn_id: "turn-stopped" }, "external"));
    expect(conversations.activeConversation?.messages[0].turn_state).toBe("cancelled");
    expect(button("Stop")).toBeUndefined();
    expect(button("Send")).toBeDefined();
  });

  it("does not send whitespace-only input", () => {
    const store = mountComponent();

    setTextareaValue("   \n  ");

    flushSync(() => {
      button("Send")!.click();
    });

    expect(store.startTurn).not.toHaveBeenCalled();
  });

  it("sends on Enter without Shift", () => {
    const store = mountComponent();

    setTextareaValue("Send via keyboard");

    flushSync(() => {
      textarea().dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "Enter",
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    expect(store.startTurn).toHaveBeenCalledWith("Send via keyboard", null, null, null, undefined, expect.any(Function));
  });

  it("sends a message as typed, its indentation and line breaks included", () => {
    const store = mountComponent();
    setTextareaValue("    /notes example\n");
    flushSync(() => {
      textarea().dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    });
    expect(store.startTurn).toHaveBeenCalledWith("    /notes example\n", null, null, null, undefined, expect.any(Function));
  });

  it("does not send on Shift+Enter", () => {
    const store = mountComponent();

    setTextareaValue("Keep newline");

    flushSync(() => {
      textarea().dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "Enter",
          shiftKey: true,
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    expect(store.startTurn).not.toHaveBeenCalled();
  });

  it("guides a user with a settled empty catalogue to provider settings", () => {
    const onNavigate = vi.fn();
    mountComponent(undefined, {
      modelOptions: [],
      modelCatalogueReady: true,
      onNavigate,
    });

    const settingsLink = button("Configure a provider in Settings")!;
    expect(settingsLink.closest("p")?.textContent?.trim()).toBe(
      "No models are enabled. Configure a provider in Settings.",
    );

    flushSync(() => settingsLink.click());

    expect(onNavigate).toHaveBeenCalledWith("/settings/providers");
  });

  it("prevents button and Enter submission when the settled catalogue is empty", () => {
    const store = mountComponent(undefined, {
      modelOptions: [],
      modelCatalogueReady: true,
    });
    setTextareaValue("Cannot send this");

    const sendButton = button("Send")!;
    expect(sendButton.disabled).toBe(true);

    flushSync(() => {
      sendButton.click();
      textarea().dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "Enter",
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    expect(store.startTurn).not.toHaveBeenCalled();
  });

  it("keeps the model picker and dispatch behaviour for a populated catalogue", () => {
    const store = mountComponent(undefined, {
      modelOptions: ["provider/model-a", "provider/model-b"],
      modelCatalogueReady: true,
    });
    setTextareaValue("Use the selected model");

    const picker = document.querySelector('[aria-label="Model"]') as HTMLSelectElement;
    expect(button("Add a provider in Settings")).toBeUndefined();
    expect(document.querySelector('[role="alert"]')).toBeNull();
    expect(Array.from(picker.options, (option) => option.value)).toEqual([
      "provider/model-a",
      "provider/model-b",
    ]);

    flushSync(() => {
      picker.value = "provider/model-b";
      picker.dispatchEvent(new Event("change", { bubbles: true }));
      button("Send")!.click();
    });

    expect(store.startTurn).toHaveBeenCalledWith(
      "Use the selected model",
      "provider/model-b",
      null,
      null,
      undefined,
      expect.any(Function),
    );
  });

  it("names each model as its listing does and sends its catalogue key", () => {
    const store = mountComponent(undefined, {
      modelOptions: ["local/coder", "other/coder", "remote/plain"],
      modelNames: { "local/coder": "Local Coder", "other/coder": "Local Coder" },
      modelCatalogueReady: true,
    });
    const picker = document.querySelector('[aria-label="Model"]') as HTMLSelectElement;
    expect(Array.from(picker.options, (option) => [option.value, option.textContent])).toEqual([
      ["local/coder", "Local Coder (local/coder)"],
      ["other/coder", "Local Coder (other/coder)"],
      ["remote/plain", "remote/plain"],
    ]);

    setTextareaValue("Use the named model");
    flushSync(() => {
      picker.value = "other/coder";
      picker.dispatchEvent(new Event("change", { bubbles: true }));
      button("Send")!.click();
    });
    expect(store.startTurn).toHaveBeenCalledWith("Use the named model", "other/coder", null, null, undefined, expect.any(Function));
  });

  it("keeps an explicit choice of the displayed default after the default changes", () => {
    const store = makeStreamingStore();
    const input = createClassComponent({
      component: MessageInput, target: document.body, props: {
        store, modelOptions: ["default", "other"], selectedModelId: "default",
        followDefault: true, sessionId: "conversation",
      },
    });
    try {
      flushSync();
      const picker = document.querySelector<HTMLSelectElement>('[aria-label="Model"]')!;
      expect(picker.selectedOptions[0]?.textContent).toContain("Default · default");
      setTextareaValue("Use this exact model");
      flushSync(() => {
        picker.value = "default";
        picker.dispatchEvent(new Event("change", { bubbles: true }));
      });
      input.$set({ selectedModelId: "other" });
      flushSync();
      flushSync(() => document.querySelector<HTMLButtonElement>(".action.send")!.click());
      expect(store.startTurn).toHaveBeenCalledWith("Use this exact model", "default", null, null, undefined, expect.any(Function));
    } finally {
      input.$destroy();
    }
  });

  it("offers files and folders on an existing conversation whose model has gone", () => {
    mountComponent(undefined, {
      unavailableModel: "withdrawn",
      sessionId: "conversation",
      modelOptions: ["replacement"],
    });
    expect(document.querySelector<HTMLButtonElement>('button[aria-label="Attach files"]')?.disabled).toBe(false);
    expect(document.querySelector<HTMLButtonElement>('button[aria-label="Attach folder"]')?.disabled).toBe(false);
  });

  it("asks for another model when the conversation's own has gone, and sends only once one is chosen", () => {
    const store = mountComponent(undefined, {
      modelOptions: ["provider/model-a", "provider/model-b"],
      selectedModelId: "provider/model-a",
      unavailableModel: "provider/gone",
      sessionId: "conversation",
      modelCatalogueReady: true,
    });
    setTextareaValue("Carry on");
    const send = button("Send")!;
    expect(send.disabled).toBe(true);
    expect(document.querySelector('[role="alert"]')?.textContent?.trim()).toBe(
      "The model provider/gone is no longer offered. Choose another model to send your message.",
    );
    const picker = document.querySelector('[aria-label="Model"]') as HTMLSelectElement;
    expect(picker.value).toBe("");

    flushSync(() => {
      picker.value = "provider/model-b";
      picker.dispatchEvent(new Event("change", { bubbles: true }));
    });
    expect(document.querySelector('[role="alert"]')).toBeNull();
    flushSync(() => send.click());
    expect(store.startTurn).toHaveBeenCalledWith("Carry on", "provider/model-b", null, null, undefined, expect.any(Function));
  });

  it("names the effort and model menus beside each, so neither is taken for the other", () => {
    mountComponent(undefined, {
      modelOptions: ["provider/model-a"],
      modelCatalogueReady: true,
      canSelectAgent: true,
      effortChoices: { "provider/model-a": { levels: ["off", "minimal", "low", "medium", "high", "xhigh", "max"] } },
    });
    const effort = document.querySelector('[aria-label="Effort"]') as HTMLSelectElement;
    const model = document.querySelector('[aria-label="Model"]') as HTMLSelectElement;

    expect(effort.closest("label")?.querySelector("span")?.textContent).toBe("Effort");
    expect(effort.closest("label")?.textContent).not.toContain("provider/model-a");
    expect(model.closest("label")?.querySelector("span")?.textContent).toBe("Model");
    expect(effort.options[0].textContent).toBe("Model default (unknown)");
  });

  it("lets the named menus shrink and wrap within the field rather than run under Send", () => {
    const css = compile(messageInputSource, { generate: "client", css: "external" }).css!.code;
    expect(css).toMatch(/\.tools\.svelte-[\w-]+\s*\{[^}]*flex-wrap:\s*wrap;/);
    expect(css).toMatch(/\.choice\.svelte-[\w-]+\s*\{[^}]*min-width:\s*0;/);
    expect(css).toMatch(
      /\.choice\.svelte-[\w-]+ select:where\(\.svelte-[\w-]+\),[^{}]*\{[^}]*max-width:\s*min\(30vw, 13rem\);/,
    );
    expect(css).toMatch(/\.actions\.svelte-[\w-]+\s*\{[^}]*margin-left:\s*auto;/);
  });

  it("forwards the rendered effort selection when starting a conversation", () => {
    const store = mountComponent(undefined, {
      modelOptions: ["provider/model-a"],
      modelCatalogueReady: true,
      canSelectAgent: true,
      effortChoices: { "provider/model-a": { levels: ["off", "minimal", "low", "medium", "high", "xhigh", "max"] } },
    });
    setTextareaValue("Use maximum effort");

    const picker = document.querySelector('[aria-label="Effort"]') as HTMLSelectElement;
    expect(Array.from(picker.options, (option) => option.value)).toEqual([
      "",
      "off",
      "minimal",
      "low",
      "medium",
      "high",
      "xhigh",
      "max",
    ]);

    flushSync(() => {
      picker.value = "max";
      picker.dispatchEvent(new Event("change", { bubbles: true }));
      button("Send")!.click();
    });

    expect(store.startTurn).toHaveBeenCalledWith(
      "Use maximum effort",
      null,
      null,
      "max",
      undefined,
      expect.any(Function),
    );
  });

  it("returns effort to the model default at a new session boundary", () => {
    const store = makeStreamingStore();
    const input = createClassComponent({
      component: MessageInput,
      target: document.body,
      props: {
        store,
        modelOptions: ["provider/model-a"],
        modelCatalogueReady: true,
        canSelectAgent: true,
        sessionId: "session-one",
        effortChoices: { "provider/model-a": { levels: ["off", "minimal", "low", "medium", "high", "xhigh", "max"] } },
        openChannel: () => ({ onSignal() {}, onReconnect() {}, close() {} }),
      },
    });
    const effort = document.querySelector('[aria-label="Effort"]') as HTMLSelectElement;
    effort.value = "high";
    effort.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();

    input.$set({ sessionId: "session-two" });
    flushSync();

    expect((document.querySelector('[aria-label="Effort"]') as HTMLSelectElement).value).toBe("");
    setTextareaValue("Use the new session default");
    button("Send")!.click();
    // An open session runs on its own model unless another is chosen.
    expect(store.startTurn).toHaveBeenCalledWith(
      "Use the new session default",
      null,
      null,
      null,
      undefined,
      expect.any(Function),
    );
    input.$destroy();
  });

  describe("effort", () => {
    const effortMenu = () => document.querySelector<HTMLSelectElement>('[aria-label="Effort"]');
    const offered = () => Array.from(effortMenu()!.options).filter((option) => !option.disabled)
      .map((option) => [option.value, option.textContent]);
    function choose(select: HTMLSelectElement, value: string): void {
      flushSync(() => {
        select.value = value;
        select.dispatchEvent(new Event("change", { bubbles: true }));
      });
    }
    const choices: Record<string, EffortChoices> = {
      "levels": { levels: ["off", "low", "high"] },
      "most": { levels: ["low", "high", "max"] },
      "switch": { levels: ["off"], switch_on: "medium" },
      "none": { levels: [] },
      "cached": { levels: ["low", "high"], change_costs_cache: true },
    };

    afterEach(async () => {
      // Let changes and reads still settling end before the next test.
      for (let tick = 0; tick < 5; tick++) await Promise.resolve();
      vi.mocked(conversationsApi.setConversationEffort).mockReset();
      vi.mocked(conversationsApi.getConversationEffort).mockReset();
      for (const id of ["session", "other"]) forgetSessionEffort(id);
    });

    // The session's kept effort reaches the menu once mounting has settled.
    // Unless a test says otherwise, the gateway holds the effort the last
    // change to land left, or else the one the session was mounted with.
    function mountEffort(...[store, props = {}]: Parameters<typeof mountComponent>): StreamingStore {
      if (!vi.mocked(conversationsApi.getConversationEffort).getMockImplementation()) {
        vi.mocked(conversationsApi.getConversationEffort).mockImplementation(async () => {
          const landed = vi.mocked(conversationsApi.setConversationEffort).mock.settledResults
            .filter((result) => result.type === "fulfilled");
          return landed.length ? landed[landed.length - 1].value : props.sessionEffort ?? null;
        });
      }
      const mounted = mountComponent(store, {
        openChannel: () => ({ onSignal() {}, onReconnect() {}, close() {} }),
        ...props,
      });
      flushSync();
      return mounted;
    }

    it("offers only the levels the chosen model takes", () => {
      mountEffort(undefined, { modelOptions: ["levels"], modelCatalogueReady: true, canSelectAgent: true, effortChoices: choices });
      expect(offered()).toEqual([["", "Model default (unknown)"], ["off", "Reasoning off"], ["low", "Low"], ["high", "High"]]);
    });

    // A session nobody chose an effort for shows "Model's default", which
    // tells the person how hard the model will reason only if it says what
    // that default is.
    it.each([
      { served_default: "high" as const, levels: ["off", "low", "high"] as Effort[], words: "High" },
      { served_default: "off" as const, levels: ["off", "low", "high"] as Effort[], words: "Reasoning off" },
      { served_default: "low" as const, levels: ["off"] as Effort[], switch_on: "medium" as const, words: "On" },
      { served_default: "off" as const, levels: ["off"] as Effort[], switch_on: "medium" as const, words: "Reasoning off" },
      { levels: ["off"] as Effort[], switch_on: "medium" as const, words: "unknown" },
      { levels: ["low", "high"] as Effort[], words: "unknown" },
    ])("names what the model's default comes to: $words", ({ words, ...described }) => {
      mountEffort(undefined, {
        modelOptions: ["described"], selectedModelId: "described", modelCatalogueReady: true,
        sessionId: "session", sessionEffort: null, effortChoices: { described },
      });
      expect(effortMenu()!.selectedOptions[0].textContent).toBe(`Model default (${words})`);
      const says = effortMenu()!.title.includes("This model's default is unknown");
      expect(says).toBe(words === "unknown");
    });

    it("says that no effort is sent only while the menu stands on a default nothing names", () => {
      mountEffort(undefined, {
        modelOptions: ["described"], selectedModelId: "described", modelCatalogueReady: true,
        sessionId: "session", sessionEffort: "high", effortChoices: { described: { levels: ["low", "high"] } },
      });
      // The person chose High, and each turn asks for it.
      expect(effortMenu()!.selectedOptions[0].textContent).toBe("High");
      expect(effortMenu()!.title).toBe("How hard the model reasons, from the next reply on");
    });

    it("names the default of the model chosen in the composer", () => {
      mountEffort(undefined, {
        modelOptions: ["own", "next"], selectedModelId: "own", modelCatalogueReady: true,
        sessionId: "session", sessionEffort: "high",
        effortChoices: {
          own: { levels: ["low", "high"], served_default: "low" },
          next: { levels: ["low", "high"], served_default: "high" },
        },
      });
      expect(offered()[0]).toEqual(["", "Model default (Low)"]);
      choose(document.querySelector<HTMLSelectElement>('select[aria-label="Model"]')!, "next");
      expect(offered()[0]).toEqual(["", "Model default (High)"]);
    });

    it("says a model that takes no effort setting has none, beside an effort the session still keeps", () => {
      mountEffort(undefined, {
        modelOptions: ["none"], selectedModelId: "none", modelCatalogueReady: true,
        sessionId: "session", sessionEffort: "high", effortChoices: choices,
      });
      expect(offered()).toEqual([["", "Model default (no effort setting)"]]);
      expect(effortMenu()!.selectedOptions[0].textContent).toBe("High (not offered by this model)");
    });

    it("offers a reasoning switch as off and on, and shows a kept level as on", () => {
      mountEffort(undefined, {
        modelOptions: ["switch"], selectedModelId: "switch", modelCatalogueReady: true,
        sessionId: "session", sessionEffort: "high", effortChoices: choices,
      });
      expect(offered()).toEqual([["", "Model default (unknown)"], ["off", "Reasoning off"], ["medium", "On"]]);
      expect(effortMenu()!.selectedOptions[0].textContent).toBe("On");
    });

    it("offers no effort menu for a model that takes no effort setting", () => {
      mountEffort(undefined, { modelOptions: ["none"], modelCatalogueReady: true, canSelectAgent: true, effortChoices: choices });
      expect(effortMenu()).toBeNull();
    });

    it("returns a draft choice to the model's default when the chosen model does not serve it", () => {
      const store = mountEffort(undefined, {
        modelOptions: ["most", "levels"], modelCatalogueReady: true, canSelectAgent: true, effortChoices: choices,
      });
      choose(effortMenu()!, "max");
      choose(document.querySelector<HTMLSelectElement>('[aria-label="Model"]')!, "levels");
      expect(effortMenu()!.value).toBe("");
      setTextareaValue("Go");
      flushSync(() => button("Send")!.click());
      expect(store.startTurn).toHaveBeenCalledWith("Go", "levels", null, null, undefined, expect.any(Function));
    });

    it("changes the effort of a session under way at once, from the menu the session shows", async () => {
      vi.mocked(conversationsApi.setConversationEffort).mockResolvedValue("high");
      mountEffort(undefined, {
        modelOptions: ["levels"], selectedModelId: "levels", modelCatalogueReady: true,
        sessionId: "session", sessionEffort: "low", effortChoices: choices,
      });
      expect(effortMenu()!.value).toBe("low");
      choose(effortMenu()!, "high");
      expect(conversationsApi.setConversationEffort).toHaveBeenCalledWith("session", "high");
      await vi.waitFor(() => expect(effortMenu()!.value).toBe("high"));
      choose(effortMenu()!, "");
      expect(conversationsApi.setConversationEffort).toHaveBeenLastCalledWith("session", null);
    });

    it("asks before a change that costs the provider's cache, and changes nothing until confirmed", async () => {
      vi.mocked(conversationsApi.setConversationEffort).mockResolvedValue("high");
      mountEffort(undefined, {
        modelOptions: ["cached"], selectedModelId: "cached", modelCatalogueReady: true,
        sessionId: "session", sessionEffort: "low", effortChoices: choices,
      });
      choose(effortMenu()!, "high");
      expect(conversationsApi.setConversationEffort).not.toHaveBeenCalled();
      expect(effortMenu()!.value).toBe("low");
      expect(document.body.textContent).toContain("loses this model's prompt cache");
      flushSync(() => button("Keep low")!.click());
      expect(document.body.textContent).not.toContain("loses this model's prompt cache");
      expect(conversationsApi.setConversationEffort).not.toHaveBeenCalled();

      choose(effortMenu()!, "high");
      flushSync(() => button("Change effort")!.click());
      expect(conversationsApi.setConversationEffort).toHaveBeenCalledWith("session", "high");
      await vi.waitFor(() => expect(effortMenu()!.value).toBe("high"));
    });

    it("does not ask before choosing a draft's effort, which costs no cache", () => {
      mountEffort(undefined, { modelOptions: ["cached"], modelCatalogueReady: true, canSelectAgent: true, effortChoices: choices });
      choose(effortMenu()!, "high");
      expect(effortMenu()!.value).toBe("high");
      expect(document.body.textContent).not.toContain("prompt cache");
    });

    it("says so when a change is refused, and keeps the session's effort shown", async () => {
      vi.mocked(conversationsApi.setConversationEffort).mockRejectedValue(new Error("the gateway is away"));
      mountEffort(undefined, {
        modelOptions: ["levels"], selectedModelId: "levels", modelCatalogueReady: true,
        sessionId: "session", sessionEffort: "low", effortChoices: choices,
      });
      choose(effortMenu()!, "high");
      await vi.waitFor(() => expect(document.body.textContent).toContain("Could not change effort: the gateway is away"));
      expect(effortMenu()!.value).toBe("low");
    });

    it("changes nothing on choosing another model, and shows the default the next message will bring where that model does not take the effort", () => {
      mountEffort(undefined, {
        modelOptions: ["cached", "none", "levels"], selectedModelId: "cached", modelCatalogueReady: true,
        sessionId: "session", sessionEffort: "high", effortChoices: choices,
      });
      const model = () => document.querySelector<HTMLSelectElement>('[aria-label="Model"]')!;
      choose(model(), "none");
      expect(effortMenu()).toBeNull();
      choose(model(), "levels");
      expect(effortMenu()!.value).toBe("high");
      choose(model(), "cached");
      expect(effortMenu()!.value).toBe("high");
      expect(conversationsApi.setConversationEffort).not.toHaveBeenCalled();
      expect(document.body.textContent).not.toContain("prompt cache");
    });

    it("shows a kept effort the session's own model does not offer without changing it", () => {
      mountEffort(undefined, {
        modelOptions: ["levels", "most"], selectedModelId: "levels", modelCatalogueReady: true,
        sessionId: "session", sessionEffort: "max", effortChoices: choices,
      });
      expect(conversationsApi.setConversationEffort).not.toHaveBeenCalled();
      expect(effortMenu()!.selectedOptions[0].textContent).toBe("Maximum (not offered by this model)");
      choose(document.querySelector<HTMLSelectElement>('[aria-label="Model"]')!, "most");
      expect(effortMenu()!.value).toBe("max");
    });

    it("drops a waiting cache confirmation when the model changes, and applies nothing", () => {
      mountEffort(undefined, {
        modelOptions: ["cached", "none"], selectedModelId: "cached", modelCatalogueReady: true,
        sessionId: "session", sessionEffort: "low", effortChoices: choices,
      });
      choose(effortMenu()!, "high");
      expect(button("Change effort")).toBeDefined();
      const model = document.querySelector<HTMLSelectElement>('[aria-label="Model"]')!;
      choose(model, "none");
      expect(button("Change effort")).toBeUndefined();
      choose(model, "cached");
      expect(button("Change effort")).toBeUndefined();
      expect(conversationsApi.setConversationEffort).not.toHaveBeenCalled();
    });

    it("offers no levels it cannot vouch for, keeps a session's effort clearable, and asks first", () => {
      vi.mocked(conversationsApi.setConversationEffort).mockResolvedValue(null);
      mountEffort(undefined, {
        modelOptions: ["unlisted"], selectedModelId: "unlisted", modelCatalogueReady: true,
        sessionId: "session", sessionEffort: "high", effortChoices: choices,
      });
      expect(offered()).toEqual([["", "Model default (unknown)"]]);
      expect(effortMenu()!.selectedOptions[0].textContent).toBe("High (this model's levels are unknown)");
      choose(effortMenu()!, "");
      expect(conversationsApi.setConversationEffort).not.toHaveBeenCalled();
      expect(document.body.textContent).toContain("Swage cannot tell whether changing to the model's default keeps");
      flushSync(() => button("Change effort")!.click());
      expect(conversationsApi.setConversationEffort).toHaveBeenCalledWith("session", null);
    });

    it("offers no effort menu where nothing describes the model and nothing is kept", () => {
      mountEffort(undefined, { modelOptions: ["provider/model-a"], modelCatalogueReady: true, canSelectAgent: true });
      expect(effortMenu()).toBeNull();
    });

    it("follows a change made elsewhere through the gateway's session signal", async () => {
      vi.mocked(conversationsApi.getConversationEffort).mockResolvedValueOnce("low").mockResolvedValue("high");
      let signal: ((event: ServerEvent) => void) | undefined;
      mountEffort(undefined, {
        modelOptions: ["levels"], selectedModelId: "levels", modelCatalogueReady: true,
        sessionId: "session", sessionEffort: "low", effortChoices: choices,
        openChannel: () => ({ onSignal(handler) { signal = handler; }, onReconnect() {}, close() {} }),
      });
      await vi.waitFor(() => expect(conversationsApi.getConversationEffort).toHaveBeenCalledTimes(1));
      signal!({ type: "session_updated", session_id: "other" } as ServerEvent);
      await Promise.resolve();
      expect(conversationsApi.getConversationEffort).toHaveBeenCalledTimes(1);
      expect(effortMenu()!.value).toBe("low");
      signal!({ type: "session_updated", session_id: "session" } as ServerEvent);
      await vi.waitFor(() => expect(effortMenu()!.value).toBe("high"));
      expect(conversationsApi.getConversationEffort).toHaveBeenLastCalledWith("session");
    });

    it("shows the effort the gateway holds when it opens, over the one it was handed", async () => {
      vi.mocked(conversationsApi.getConversationEffort).mockResolvedValue("high");
      mountEffort(undefined, {
        modelOptions: ["levels"], selectedModelId: "levels", modelCatalogueReady: true,
        sessionId: "session", sessionEffort: "low", effortChoices: choices,
      });
      await vi.waitFor(() => expect(effortMenu()!.value).toBe("high"));
    });

    it("shows a session's own effort, not offered, when its own model is chosen again after a change made on another", async () => {
      vi.mocked(conversationsApi.setConversationEffort).mockResolvedValue("max");
      const store = mountEffort(undefined, {
        modelOptions: ["levels", "most"], selectedModelId: "levels", modelCatalogueReady: true,
        sessionId: "session", sessionEffort: "low", effortChoices: choices,
      });
      const model = () => document.querySelector<HTMLSelectElement>('[aria-label="Model"]')!;
      choose(model(), "most");
      choose(effortMenu()!, "max");
      await vi.waitFor(() => expect(effortMenu()!.value).toBe("max"));
      choose(model(), "levels");
      expect(effortMenu()!.selectedOptions[0].textContent).toBe("Maximum (not offered by this model)");
      setTextareaValue("Go");
      flushSync(() => button("Send")!.click());
      expect(store.startTurn).toHaveBeenCalledWith("Go", "levels", null, "max", undefined, expect.any(Function));

      vi.mocked(conversationsApi.setConversationEffort).mockResolvedValue(null);
      choose(effortMenu()!, "");
      expect(conversationsApi.setConversationEffort).toHaveBeenLastCalledWith("session", null);
    });

    it("shows the default where choosing a model by name makes it the session's own, for a session following the default", () => {
      mountEffort(undefined, {
        modelOptions: ["levels", "most"], selectedModelId: "most", followDefault: true, modelCatalogueReady: true,
        sessionId: "session", sessionEffort: "max", effortChoices: choices,
      });
      expect(effortMenu()!.value).toBe("max");
      choose(document.querySelector<HTMLSelectElement>('[aria-label="Model"]')!, "levels");
      expect(effortMenu()!.value).toBe("");
    });

    it("shows the effort a change left, or why it was refused, in a composer mounted while it was on its way", async () => {
      for (const outcome of ["land", "refuse"] as const) {
        const held = holdEffortChanges();
        mountEffort(undefined, sessionOnLevels);
        choose(effortMenu()!, "high");
        unmount(component!);
        component = undefined;
        mountEffort(undefined, sessionOnLevels);
        await vi.waitFor(() => expect(conversationsApi.getConversationEffort).toHaveBeenCalledTimes(2));
        expect(effortMenu()!.value).toBe("low");
        if (outcome === "land") {
          held[0].land("high");
          await vi.waitFor(() => expect(effortMenu()!.value).toBe("high"));
        } else {
          held[0].refuse(new Error("the gateway is away"));
          await vi.waitFor(() => expect(document.body.textContent).toContain("Could not change effort: the gateway is away"));
          expect(effortMenu()!.value).toBe("low");
        }
        unmount(component!);
        component = undefined;
        for (let tick = 0; tick < 5; tick++) await Promise.resolve();
        vi.mocked(conversationsApi.getConversationEffort).mockReset();
        vi.mocked(conversationsApi.setConversationEffort).mockReset();
        forgetSessionEffort("session");
      }
    });

    it("stops saying a change was refused once a later one lands", async () => {
      const held = holdEffortChanges();
      mountEffort(undefined, sessionOnLevels);
      choose(effortMenu()!, "high");
      choose(effortMenu()!, "off");
      held[0].refuse(new Error("the gateway is away"));
      await vi.waitFor(() => expect(document.body.textContent).toContain("Could not change effort: the gateway is away"));
      await vi.waitFor(() => expect(held).toHaveLength(2));
      held[1].land("off");
      await vi.waitFor(() => expect(effortMenu()!.value).toBe("off"));
      expect(document.body.textContent).not.toContain("Could not change effort");
    });

    it("asks before a change made while another model is chosen, where the session's own model loses its cache", async () => {
      vi.mocked(conversationsApi.setConversationEffort).mockResolvedValue("high");
      mountEffort(undefined, {
        modelOptions: ["cached", "levels"], selectedModelId: "cached", modelCatalogueReady: true,
        sessionId: "session", sessionEffort: "low", effortChoices: choices,
      });
      choose(document.querySelector<HTMLSelectElement>('[aria-label="Model"]')!, "levels");
      choose(effortMenu()!, "high");
      expect(conversationsApi.setConversationEffort).not.toHaveBeenCalled();
      expect(document.body.textContent).toContain("This conversation stays on cached until");
      expect(document.body.textContent).toContain("loses its prompt cache");
      flushSync(() => button("Keep low")!.click());

      choose(effortMenu()!, "");
      expect(conversationsApi.setConversationEffort).not.toHaveBeenCalled();
      expect(button("Change effort")).toBeDefined();
      flushSync(() => button("Keep low")!.click());

      choose(effortMenu()!, "high");
      flushSync(() => button("Change effort")!.click());
      expect(conversationsApi.setConversationEffort).toHaveBeenCalledWith("session", "high");
    });

    // An effort change held at the gateway until the test lets it land.
    function holdEffortChanges(): { land: (effort: Effort | null) => void; refuse: (error: Error) => void }[] {
      const held: { land: (effort: Effort | null) => void; refuse: (error: Error) => void }[] = [];
      vi.mocked(conversationsApi.setConversationEffort).mockImplementation(() =>
        new Promise((land, refuse) => { held.push({ land, refuse }); }));
      return held;
    }
    const sessionOnLevels = {
      modelOptions: ["levels"], selectedModelId: "levels", modelCatalogueReady: true,
      sessionId: "session", sessionEffort: "low" as Effort, effortChoices: choices,
    };

    it("sends nothing while a change is on its way, and sends at the chosen effort once it has landed", async () => {
      const held = holdEffortChanges();
      const store = mountEffort(undefined, sessionOnLevels);
      choose(effortMenu()!, "high");
      setTextareaValue("Go");
      expect(button("Send")!.disabled).toBe(true);
      expect(document.body.textContent).toContain("Updating effort…");
      flushSync(() => button("Send")!.click());
      expect(store.startTurn).not.toHaveBeenCalled();

      held[0].land("high");
      await vi.waitFor(() => expect(button("Send")!.disabled).toBe(false));
      expect(store.startTurn).not.toHaveBeenCalled();
      expect(effortMenu()!.value).toBe("high");
      flushSync(() => button("Send")!.click());
      expect(store.startTurn).toHaveBeenCalledWith("Go", null, null, "high", undefined, expect.any(Function));
    });

    it("keeps the draft and sends nothing when the change is refused", async () => {
      const held = holdEffortChanges();
      const store = mountEffort(undefined, sessionOnLevels);
      choose(effortMenu()!, "high");
      setTextareaValue("Go");
      flushSync(() => button("Send")!.click());
      held[0].refuse(new Error("the gateway is away"));
      await vi.waitFor(() => expect(document.body.textContent).toContain("Could not change effort: the gateway is away"));
      expect(store.startTurn).not.toHaveBeenCalled();
      expect(textarea().value).toBe("Go");
      expect(effortMenu()!.value).toBe("low");
    });

    it("holds sends the same way for a change confirmed through the cache question", async () => {
      const held = holdEffortChanges();
      const store = mountEffort(undefined, { ...sessionOnLevels, modelOptions: ["cached"], selectedModelId: "cached" });
      choose(effortMenu()!, "high");
      flushSync(() => button("Change effort")!.click());
      setTextareaValue("Go");
      expect(button("Send")!.disabled).toBe(true);
      held[0].refuse(new Error("the gateway is away"));
      await vi.waitFor(() => expect(button("Send")!.disabled).toBe(false));
      expect(store.startTurn).not.toHaveBeenCalled();
      expect(textarea().value).toBe("Go");
    });

    it("refuses a send from the conversation's next composer while a change made in the last is on its way", async () => {
      const held = holdEffortChanges();
      mountEffort(undefined, sessionOnLevels);
      choose(effortMenu()!, "high");
      unmount(component!);
      component = undefined;
      const store = mountEffort(undefined, sessionOnLevels);
      setTextareaValue("Go");
      expect(button("Send")!.disabled).toBe(true);
      flushSync(() => button("Send")!.click());
      expect(store.startTurn).not.toHaveBeenCalled();
      held[0].land("high");
      await vi.waitFor(() => expect(button("Send")!.disabled).toBe(false));
    });

    it("refuses a send prepared before a change began, as a branch's is, while the change is on its way", async () => {
      const held = holdEffortChanges();
      const store = mountEffort(undefined, sessionOnLevels);
      const composer = component as unknown as { prepareSendRequest(): (text: string) => unknown };
      const prepared = composer.prepareSendRequest();
      choose(effortMenu()!, "high");
      expect(() => prepared("Asked again")).toThrow("Still updating reasoning effort");
      expect(store.startTurn).not.toHaveBeenCalled();
      held[0].land("high");
      await vi.waitFor(() => expect(document.body.textContent).not.toContain("Updating effort…"));
      prepared("Asked again");
      expect(store.startTurn).toHaveBeenCalledTimes(1);
    });

    it("lands overlapping changes in the order they were made, so the last one stands", async () => {
      const held = holdEffortChanges();
      mountEffort(undefined, sessionOnLevels);
      choose(effortMenu()!, "high");
      choose(effortMenu()!, "off");
      await Promise.resolve();
      expect(conversationsApi.setConversationEffort).toHaveBeenCalledTimes(1);
      held[0].land("high");
      await vi.waitFor(() => expect(conversationsApi.setConversationEffort).toHaveBeenCalledTimes(2));
      expect(conversationsApi.setConversationEffort).toHaveBeenLastCalledWith("session", "off");
      held[1].land("off");
      await vi.waitFor(() => expect(button("Send")).toBeDefined());
      await vi.waitFor(() => expect(effortMenu()!.value).toBe("off"));
      expect(document.body.textContent).not.toContain("Updating effort…");
    });
  });

  it("gives an unsent model choice up when the conversation is switched to another model elsewhere", () => {
    const store = makeStreamingStore();
    const input = createClassComponent({
      component: MessageInput, target: document.body, props: {
        store, modelOptions: ["a", "b", "c"], selectedModelId: "c",
        modelCatalogueReady: true, sessionId: "conversation",
      },
    });
    try {
      flushSync();
      const picker = document.querySelector<HTMLSelectElement>('[aria-label="Model"]')!;
      flushSync(() => {
        picker.value = "a";
        picker.dispatchEvent(new Event("change", { bubbles: true }));
      });
      input.$set({ selectedModelId: "b" });
      flushSync();
      setTextareaValue("Carry on");
      flushSync(() => button("Send")!.click());
      expect(store.startTurn).toHaveBeenCalledWith("Carry on", null, null, null, undefined, expect.any(Function));
      expect(picker.value).toBe("b");
    } finally {
      input.$destroy();
    }
  });

  it("holds a draft when its explicitly chosen model leaves the catalogue", () => {
    const store = makeStreamingStore();
    const input = createClassComponent({
      component: MessageInput, target: document.body, props: {
        store, modelOptions: ["default", "picked"], selectedModelId: "default", switchedOffModels: [] as string[],
        modelCatalogueReady: true,
      },
    });
    try {
      flushSync();
      const picker = document.querySelector<HTMLSelectElement>('[aria-label="Model"]')!;
      picker.value = "picked";
      picker.dispatchEvent(new Event("change", { bubbles: true }));
      flushSync();
      input.$set({ modelOptions: ["default"], switchedOffModels: ["picked"] });
      flushSync();
      setTextareaValue("Keep this draft");
      expect(document.querySelector('[role="alert"]')?.textContent?.trim()).toBe(
        "The model picked is switched off in Settings. Choose another model to send your message.",
      );
      const send = button("Send")!;
      expect(send.disabled).toBe(true);
      expect(store.startTurn).not.toHaveBeenCalled();
      picker.value = "default";
      picker.dispatchEvent(new Event("change", { bubbles: true }));
      flushSync();
      send.click();
      expect(store.startTurn).toHaveBeenCalledWith("Keep this draft", "default", null, null, undefined, expect.any(Function));
    } finally {
      input.$destroy();
    }
  });

  it("follows a changed session default while retaining a manual choice within that session", () => {
    const store = makeStreamingStore();
    const input = createClassComponent({
      component: MessageInput, target: document.body, props: {
        store, modelOptions: ["global", "topic-a", "topic-b"], selectedModelId: "global",
        modelCatalogueReady: false, sessionId: null as string | null,
      },
    });
    try {
      flushSync();
      input.$set({ selectedModelId: "topic-a" });
      flushSync();
      const picker = document.querySelector('[aria-label="Model"]') as HTMLSelectElement;
      expect(picker.value).toBe("topic-a");
      flushSync(() => { picker.value = "topic-b"; picker.dispatchEvent(new Event("change", { bubbles: true })); });
      input.$set({ modelCatalogueReady: true });
      flushSync();
      expect(picker.value).toBe("topic-b");
      input.$set({ selectedModelId: "global", sessionId: "new-session" });
      flushSync();
      expect(picker.value).toBe("global");
      setTextareaValue("New default");
      flushSync(() => button("Send")!.click());
      expect(store.startTurn).toHaveBeenCalledWith("New default", null, null, null, undefined, expect.any(Function));
    } finally {
      input.$destroy();
    }
  });

  // A saved picture too large for localStorage and a database that
  // can still delete but refuses puts exercise both sides of a move.
  function refusePut(this: IDBObjectStore): IDBRequest {
    this.transaction.abort();
    return {} as IDBRequest;
  }

  async function savedComposer(action: string, connected: boolean, creating: boolean, content?: string) {
    localStorage.clear();
    vi.stubGlobal("indexedDB", new IDBFactory());
    // A simulated reload replaces the page and all its listeners.
    vi.stubGlobal("BroadcastChannel", undefined);
    const shelf = (await openShelf("this install"))!;
    await keepDrafts(shelf);
    const url = "data:image/png;base64," + "B".repeat(5_500_000);
    const source = creating ? UNSTARTED_SESSION : "conv-1";
    let active = creating ? null : "conv-1";
    if (content !== undefined) {
      appendToDraft(source, content, [{ name: "map.png", url }]);
      await shelf.entries();
    }
    const sendMessage = vi.fn<NonNullable<StreamingStoreOptions["connectionStore"]>["sendMessage"]>(() => connected);
    const append = vi.fn();
    const stopTurn = vi.fn(async () => {});
    const base = createStreamingStore({
      stopTurn, page: "first-tab",
      conversationStore: {
        get activeConversation() { return active ? { id: active, messages: [] } : null; },
        appendOptimisticUserMessage: append, appendAssistantMessage: vi.fn(),
      },
      connectionStore: { sendMessage },
      keptSends: {
        put: (send) => shelf.put("sent:" + send.client_id, send),
        remove: (id) => shelf.remove("sent:" + id),
      },
    });
    const store = withConversationAutoCreate(base, {
      activeConversationId: () => active,
      createConversation: async () => {
        active = "conv-1";
        input.$set({ sessionId: active });
        flushSync();
        return { status: "created", id: active };
      },
    });
    if (action === "Queue") base.handleServerEvent({ type: "turn_started", turn_id: "earlier", thread_id: "root" }, "conv-1");
    const input = createClassComponent({
      component: MessageInput, target: document.body,
      props: { store, sessionId: active, modelOptions: ["model-a"], modelCatalogueReady: true },
    });
    flushSync();
    return { input, base, source, shelf, url, sendMessage, append, stopTurn };
  }

  it.each(["idle record", "live refusal"])("keeps an inline picture when automatic restore fails (%s)", async (event) => {
    const { input, base, shelf, sendMessage } = await savedComposer("Send", true, false);
    const url = "data:image/png;base64," + "B".repeat(8_000);
    const original: KeptSend = {
      client_id: "big", conversation_id: "conv-1", thread_id: null, content: "Look at this",
      timestamp: "2026-12-26T00:00:00Z", state: "waiting", attachments: [{ kind: "image_url", url }],
    };
    await saveInline("sent:big", original);
    base.takeUpKeptSends([await shelf.get("sent:big") as KeptSend]);
    localStorage.setItem("full", "D".repeat(4_995_000));
    const warned = vi.spyOn(console, "warn").mockImplementation(() => {});
    const put = vi.spyOn(IDBObjectStore.prototype, "put").mockImplementation(refusePut);
    try {
      if (event === "idle record") {
        base.reconcileWaitingSends("conv-1", null, [], [], base.sendsLookedFor("conv-1", null));
      } else {
        base.handleServerEvent({
          type: "message_refused", client_id: "big", code: "request_failed", message: "Refused.",
        }, "conv-1");
      }
      flushSync();
      await vi.waitFor(() => expect(warned).toHaveBeenCalled());
      const reopened = (await openShelf("this install"))!;
      expect(await reopened.entries()).toEqual(new Map([["sent:big", original]]));
      expect(document.body.textContent).toContain("could not save this draft");
      expect(textarea().value).toBe("");

      put.mockRestore();
      flushSync(() => button("Add to draft")!.click());
      await vi.waitFor(() => expect(textarea().value).toBe(original.content));
      expect(await reopened.get("sent:big")).toBeUndefined();
      expect(await reopened.get("draft-pictures:conv-1")).toEqual([expect.objectContaining({ url })]);
      expect(sendMessage).not.toHaveBeenCalled();
    } finally {
      input.$destroy();
      put.mockRestore();
      warned.mockRestore();
      vi.unstubAllGlobals();
      localStorage.clear();
    }
  });

  it.each(["Send", "Queue"])("Stop takes back %s during a slow browser write", async (action) => {
    const { input, shelf, url, sendMessage, append, stopTurn } =
      await savedComposer(action, true, action === "Send", "Wait for me");
    try {
      localStorage.setItem("full", "D".repeat(4_999_990));
      // Wait for the transfer to start, including session creation,
      // then press Stop before IndexedDB completes the transaction.
      const together = shelf.together!;
      await new Promise<void>((started) => {
        vi.spyOn(shelf, "together").mockImplementationOnce((change) => {
          const result = together(change);
          started();
          return result;
        });
        flushSync(() => button(action)!.click());
      });
      flushSync();
      flushSync(() => button("Stop")!.click());
      await vi.waitFor(() => expect(document.body.textContent).toContain("because you pressed Stop"));
      expect(textarea().value).toBe("Wait for me");
      expect(draftOf(get(drafts), "conv-1").pictures[0].url === url).toBe(true);
      expect(sendMessage).not.toHaveBeenCalled();
      expect(append).not.toHaveBeenCalled();
      expect(stopTurn).toHaveBeenCalledTimes(action === "Queue" ? 1 : 0);
      const records = await shelf.entries();
      expect([...records.keys()].filter((key) => key.startsWith("sent:"))).toEqual([]);
      expect(records.get("draft-pictures:conv-1")).toHaveLength(1);
    } finally {
      input.$destroy();
      vi.unstubAllGlobals();
      localStorage.clear();
    }
  });

  it.each([
    ["Send", true, true],
    ["Queue", true, false],
    ["Send", false, true],
  ] as const)("preserves a saved picture when storage refuses %s (open session = %s, connected = %s)", async (action, open, connected) => {
    const { input, base, source, shelf, url, sendMessage } = await savedComposer(action, connected, !open, "Look at this");
    const warned = vi.spyOn(console, "warn").mockImplementation(() => {});
    const put = vi.spyOn(IDBObjectStore.prototype, "put").mockImplementation(refusePut);
    try {
      flushSync(() => button(action)!.click());
      await vi.waitFor(() => expect(sendMessage).toHaveBeenCalledOnce());
      await vi.waitFor(() => expect(warned).toHaveBeenCalled());
      const clientId = sendMessage.mock.calls[0][5]!;
      const key = "sent:" + clientId;
      const before = await shelf.get(key) as KeptSend;
      expect(before?.state).toBe(connected ? "written" : "waiting");
      expect(before?.attachments?.[0]?.url === url).toBe(true);
      if (!connected) base.messagesWritten("conv-1", [clientId]);
      base.handleServerEvent({ type: "message_queued", session_id: "conv-1", queued: {
        id: "queued", client_id: clientId, content: "Look at this", thread_id: "root",
        origin: "user", queued_at: "2026-12-26T00:00:00Z",
      } }, "conv-1");
      // A second page opens while the gateway holds the message. It must
      // never offer the sent words or picture in its message box.
      const other = (await openShelf("this install"))!;
      expect(await other.get("draft-text:" + source)).toBeUndefined();
      expect(await other.get("draft-pictures:" + source)).toBeUndefined();
      const next = { name: "second.png", url: "data:image/png;base64,AAAA" };
      writeDraftText(source, "Another message");
      addDraftPictures(source, [next]);
      forgetDraftsForTest();
      const again = (await openShelf("this install"))!;
      await keepDrafts(again);
      const draft = draftOf(get(drafts), source);
      expect(draft.text).toBe("Another message");
      expect(draft.pictures).toMatchObject([next]);
      const held = (await again.entries()).get(key) as KeptSend;
      expect(held?.state).toBe("held");
      expect(held?.attachments?.[0]?.url === url).toBe(true);
      expect(await again.get(key)).not.toHaveProperty("left_out");
    } finally {
      input.$destroy();
      put.mockRestore();
      warned.mockRestore();
      vi.unstubAllGlobals();
      localStorage.clear();
    }
  });

  it.each([
    ["Send", 607, true, false],
    ["Queue", 307, false, false],
    ["Send", 307, true, false],
    ["Send", 307, true, true],
  ] as const)("keeps the original draft until %s is safe with %i characters left (connected = %s, new session = %s)", async (action, free, connected, creating) => {
    const { input, base, source, shelf, url, sendMessage, append } = await savedComposer(action, connected, creating, "Hello");
    const warned = vi.spyOn(console, "warn").mockImplementation(() => {});
    const put = vi.spyOn(IDBObjectStore.prototype, "put").mockImplementation(refusePut);
    try {
      // A different draft's pending picture has taken almost all the quota.
      const owner = { owner: "this install", token: "other", op: "put" };
      const other = "swage-kept-pending:draft-pictures:elsewhere";
      const reference = JSON.stringify({ ...owner, value: [{ name: "other.png", id: "other", picture: "picture:elsewhere" }] });
      localStorage.setItem(other, reference);
      const key = "swage-kept-pending:picture:elsewhere";
      const pending = { ...owner, value: "" };
      const length = 5_000_000 - other.length - reference.length - key.length - JSON.stringify(pending).length - free;
      localStorage.setItem(key, JSON.stringify({ ...pending, value: "D".repeat(length) }));
      flushSync(() => button(action)!.click());
      await vi.waitFor(() => expect(warned).toHaveBeenCalled());
      expect(sendMessage).not.toHaveBeenCalled();
      expect(append).not.toHaveBeenCalled();
      expect(base.streamFor("conv-1").waitingSends).toHaveLength(0);
      expect(base.isStreaming).toBe(action === "Queue");
      expect(document.body.textContent).toContain("Message not sent");
      expect(textarea().value).toBe("Hello");
      const reopened = (await openShelf("this install"))!;
      const before = await reopened.entries();
      expect([...before.keys()].some((key) => key.startsWith("sent:"))).toBe(false);
      expect(before.get("draft-pictures:elsewhere")).toHaveLength(1);
      expect(await shelf.get("draft-text:" + source)).toBe("Hello");
      expect(await shelf.get("draft-pictures:" + source)).toHaveLength(1);
      expect(localStorage.getItem(key)?.length).toBe(length + JSON.stringify(pending).length);

      // IndexedDB recovers while localStorage is still full. Only this
      // explicit retry should dispatch, with the first picture still intact.
      put.mockRestore();
      flushSync(() => button(action)!.click());
      await vi.waitFor(() => expect(sendMessage).toHaveBeenCalledOnce());
      expect(document.body.textContent).not.toContain("Message not sent");
      const clientId = sendMessage.mock.calls[0][5]!;
      if (!connected) base.messagesWritten("conv-1", [clientId]);
      base.handleServerEvent({ type: "message_queued", session_id: "conv-1", queued: {
        id: "queued", client_id: clientId, content: "Hello", thread_id: "root",
        origin: "user", queued_at: "2026-12-26T00:00:00Z",
      } }, "conv-1");
      expect(await shelf.get("draft-text:" + source)).toBeUndefined();
      expect(await shelf.get("draft-pictures:" + source)).toBeUndefined();
      appendToDraft("conv-1", "Next", [{ name: "second.png", url: "data:image/png;base64,AAAA" }]);
      const again = (await openShelf("this install"))!;
      const records = await again.entries();
      expect(records.get("draft-text:conv-1")).toBe("Next");
      const held = records.get("sent:" + clientId) as KeptSend;
      expect(held.state).toBe("held");
      expect(held.content).toBe("Hello");
      expect(held.attachments?.[0].url === url).toBe(true);
    } finally {
      input.$destroy();
      put.mockRestore();
      warned.mockRestore();
      vi.unstubAllGlobals();
      localStorage.clear();
    }
  });

  it("retains the previous send until a retry or a refusal reaches its destination", async () => {
    const { input, base: store, shelf, url, sendMessage } = await savedComposer("Send", true, false, "Hello");
    flushSync(() => button("Send")!.click());
    const id = sendMessage.mock.calls[0][5]!;
    store.reconcileAfterReconnect(store.activeTurnGeneration, "conv-1", [], [], true);
    await shelf.entries();
    const warned = vi.spyOn(console, "warn").mockImplementation(() => {});
    const originalPut = IDBObjectStore.prototype.put;
    const put = vi.spyOn(IDBObjectStore.prototype, "put").mockImplementation(refusePut);
    try {
      const retry = () => store.startTurn("Hello", null, null, null, [{ kind: "image_url", url }], { replaces: id });
      localStorage.setItem("full", "D".repeat(4_999_990));
      await retry();
      expect(sendMessage).toHaveBeenCalledOnce();
      expect(store.hasKeptSend("conv-1", id)).toBe(true);
      // Free only the journal. A retry must reuse the original saved
      // picture without a reload or a fresh read of the old message.
      localStorage.clear();
      await retry();
      expect(sendMessage).toHaveBeenCalledTimes(2);
      const replacement = sendMessage.mock.calls[1][5]!;
      expect(await shelf.get("sent:" + id)).toBeUndefined();
      const kept = await shelf.get("sent:" + replacement) as KeptSend;
      expect(kept.attachments?.[0].url === url).toBe(true);
      put.mockImplementation(originalPut);
      const again = (await openShelf("this install"))!;
      await again.entries();

      localStorage.setItem("full", "D".repeat(4_999_990));
      put.mockImplementation(refusePut);
      store.handleServerEvent({
        type: "message_refused", client_id: replacement, code: "request_failed", message: "Refused.",
      }, "conv-1");
      await vi.waitFor(() => expect(document.body.textContent).toContain("could not save this draft"));
      expect(textarea().value).toBe("");
      expect(store.hasKeptSend("conv-1", replacement)).toBe(true);
      expect((await shelf.get("sent:" + replacement) as KeptSend).attachments?.[0].url === url).toBe(true);
      put.mockRestore();
      flushSync(() => button("Add to draft")!.click());
      await vi.waitFor(() => expect(textarea().value).toBe("Hello"));
      expect(draftOf(get(drafts), "conv-1").pictures[0].url === url).toBe(true);
      expect(await shelf.get("sent:" + replacement)).toBeUndefined();
    } finally {
      input.$destroy();
      put.mockRestore();
      warned.mockRestore();
      vi.unstubAllGlobals();
      localStorage.clear();
    }
  });

  it("clears the draft and re-focuses the textarea after send", () => {
    mountComponent();

    setTextareaValue("Refocus me");

    flushSync(() => {
      button("Send")!.click();
    });

    const input = textarea();

    expect(input.value).toBe("");
    expect(document.activeElement).toBe(input);
  });

  it("renders a stop button while streaming and cancels on click", () => {
    const store = mountComponent(makeStreamingStore(true));

    const stopButton = button("Stop")!;
    expect(stopButton).toBeDefined();

    flushSync(() => {
      stopButton.click();
    });

    expect(store.cancelTurn).toHaveBeenCalledOnce();
  });

  it("offers Stop beside Send while only helpers are at work", async () => {
    const store = mountComponent(makeStreamingStore(false), { helpersAtWork: true });
    expect(button("Send")).toBeDefined();

    // They can finish as Stop is pressed, which is no failure of it.
    vi.mocked(store.cancelTurn).mockRejectedValue(new ApiError(409, null, "Nothing is running in this conversation to stop."));
    flushSync(() => button("Stop")!.click());
    expect(store.cancelTurn).toHaveBeenCalledOnce();
    await vi.waitFor(() => expect(button("Stop")?.disabled).toBe(false));
    expect(document.querySelector('[role="alert"]')).toBeNull();
  });

  it("offers Queue alongside Stop when a running turn has a text draft", () => {
    const store = mountComponent(makeStreamingStore(true));
    flushSync();
    expect(textarea().placeholder).toBe("Write the next message (sends when this turn ends).");
    expect(button("Stop")).toBeDefined();
    expect(button("Send")).toBeUndefined();
    expect(button("Queue")?.disabled).toBe(true);

    setTextareaValue("   Follow up after this turn   ");
    flushSync(() => button("Queue")!.click());

    expect(vi.mocked(store.startTurn).mock.calls.map(([prompt]) => prompt)).toEqual([
      { content: "   Follow up after this turn   ", queue_only: true },
    ]);
    expect(store.cancelTurn).not.toHaveBeenCalled();
    expect(textarea().value).toBe("");
    expect(button("Queue")?.disabled).toBe(true);
    expect(button("Stop")).toBeDefined();
  });

  it("does not say a turn is running while the first message is still waiting for its connection", () => {
    const base = makeStreamingStore(true);
    const store = {
      ...base,
      streamFor: () => ({
        threadId: null,
        isStreaming: true,
        stopRequested: false,
        activeTurnGeneration: 1,
        parts: [],
        streamedContent: "",
        turnError: null,
        turnStartedAt: null,
        activeToolCalls: [],
        providerRetry: null,
        pendingApproval: null,
        turnAwaitingAnswer: false,
        waitingSends: [],
        refusedSends: [],
        awaitingConnection: new Set(["first-msg"]),
        unansweredRequest: "first-msg",
      }),
    };
    mountComponent(store, { sessionId: "conv-1" });
    flushSync();
    expect(textarea().placeholder).not.toContain("when this turn ends");
    expect(textarea().placeholder).toContain("connection returns");
  });

  it("preserves retry_of when a refused retry is restored into the draft and sent again", () => {
    const base = makeStreamingStore(false);
    const takeRefusedSend = vi.fn();
    const store = {
      ...base,
      takeRefusedSend: (session: string, id: string, receive?: () => () => void) => {
        takeRefusedSend(session, id);
        receive?.()();
        return true;
      },
      streamFor: () => ({
        threadId: null,
        isStreaming: false,
        stopRequested: false,
        activeTurnGeneration: 0,
        parts: [],
        streamedContent: "",
        turnError: null,
        turnStartedAt: null,
        activeToolCalls: [],
        providerRetry: null,
        pendingApproval: null,
        turnAwaitingAnswer: false,
        waitingSends: [],
        refusedSends: [{
          client_id: "retry-send-1",
          content: "Try that again",
          retry_of: "failed-turn-9",
          thread_id: null,
          timestamp: "2026-12-26T00:00:00Z",
          reason: "The gateway was restarting.",
        }],
        awaitingConnection: new Set<string>(),
        unansweredRequest: null,
      }),
    };
    mountComponent(store, { sessionId: "conv-1" });
    flushSync();

    expect(textarea().value).toBe("Try that again");
    expect(takeRefusedSend).toHaveBeenCalledWith("conv-1", "retry-send-1");

    flushSync(() => button("Send")!.click());
    expect(base.startTurn).toHaveBeenCalledWith(
      { content: "Try that again", retry_of: "failed-turn-9" },
      null,
      null,
      null,
      undefined,
      expect.any(Function),
    );
  });

  it("keeps retry_of across remounts and leaving the conversation, and only applies it on its own thread", () => {
    const base = makeStreamingStore(false);
    const takeRefusedSend = vi.fn();
    let refused: import("../stores/streaming").RefusedSend[] = [{
      client_id: "retry-send-2",
      content: "Retry after leaving",
      retry_of: "failed-turn-12",
      thread_id: "branch-1",
      timestamp: "2026-12-26T00:00:00Z",
      reason: "The gateway was restarting.",
    }];
    const store = {
      ...base,
      takeRefusedSend: (conversationId: string, clientId: string, receive?: () => () => void) => {
        takeRefusedSend(conversationId, clientId);
        refused = refused.filter((item) => item.client_id !== clientId);
        receive?.()();
        return true;
      },
      streamFor: () => ({
        threadId: "branch-1",
        isStreaming: false,
        stopRequested: false,
        activeTurnGeneration: 0,
        parts: [],
        streamedContent: "",
        turnError: null,
        turnStartedAt: null,
        activeToolCalls: [],
        providerRetry: null,
        pendingApproval: null,
        turnAwaitingAnswer: false,
        waitingSends: [],
        refusedSends: refused,
        awaitingConnection: new Set<string>(),
        unansweredRequest: null,
      }),
    };
    mountComponent(store, { sessionId: "conv-1", threadId: "branch-1" });
    flushSync();
    expect(textarea().value).toBe("Retry after leaving");

    // Simulate leaving the conversation / reloading the component, then
    // visiting another conversation, then returning to another branch, then
    // returning to branch-1 before pressing Send.
    unmount(component!);
    component = undefined;
    mountComponent(store, { sessionId: "conv-2", threadId: null });
    flushSync();
    unmount(component!);
    component = undefined;
    mountComponent(store, { sessionId: "conv-1", threadId: null });
    flushSync();
    // On a different branch, sending would omit retry_of; returning to branch-1 keeps it.
    unmount(component!);
    component = undefined;
    mountComponent(store, { sessionId: "conv-1", threadId: "branch-1" });
    flushSync();

    expect(textarea().value).toBe("Retry after leaving");
    flushSync(() => button("Send")!.click());
    expect(base.startTurn).toHaveBeenCalledWith(
      { content: "Retry after leaving", retry_of: "failed-turn-12" },
      null,
      null,
      null,
      undefined,
      expect.any(Function),
    );
  });

  /** A composer on a conversation with no connection: what is sent waits, and Stop gives it back. */
  function composerWithoutConnection() {
    forgetDraftsForTest();
    const stopTurn = vi.fn(async () => {});
    const waiting: string[] = [];
    const base = createStreamingStore({
      stopTurn,
      conversationStore: {
        get activeConversation() { return { id: "conv-1", messages: [] }; },
        appendOptimisticUserMessage: vi.fn(), appendAssistantMessage: vi.fn(),
      },
      connectionStore: {
        sendMessage: (_conversation, _prompt, _model, _pictures, _thread, clientId) => {
          waiting.push(clientId!);
          return false;
        },
        takeBackMessages: (conversation, reason) => {
          for (const clientId of waiting.splice(0)) notSent(clientId, reason, conversation);
        },
      },
    });
    function notSent(clientId: string, reason: string, conversation = "conv-1"): void {
      base.handleServerEvent({ type: "message_refused", client_id: clientId, code: "not_connected", message: reason }, conversation);
    }
    mountComponent(base, { sessionId: "conv-1", modelOptions: ["model-a"], modelCatalogueReady: true });
    flushSync();
    return { base, stopTurn, waiting, notSent };
  }

  it("takes back on Stop a message queued after the reply was stopped, while that reply is still ending", async () => {
    const { base, stopTurn } = composerWithoutConnection();
    base.handleServerEvent({ type: "turn_started", turn_id: "earlier", thread_id: "root" }, "conv-1");
    flushSync();
    flushSync(() => button("Stop")!.click());
    // The gateway has the Stop, and the page has yet to see the reply end.
    await vi.waitFor(() => expect(base.streamFor("conv-1").stopRequested).toBe(true));
    flushSync();

    setTextareaValue("Not this after all");
    flushSync(() => button("Queue")!.click());
    expect(base.streamFor("conv-1").awaitingConnection.size).toBe(1);

    const stop = button("Stop");
    expect(stop, "a control that takes the waiting message back").toBeDefined();
    expect(stop!.disabled).toBe(false);
    flushSync(() => stop!.click());
    await vi.waitFor(() => expect(textarea().value).toBe("Not this after all"));
    expect(base.streamFor("conv-1").awaitingConnection.size).toBe(0);
    // The reply was asked to stop once, and is not asked again.
    expect(stopTurn).toHaveBeenCalledOnce();
    expect(button("Stopping…")?.disabled).toBe(true);
  });

  it("stops saying why a message came back once another tab has sent it", async () => {
    const { waiting, notSent } = composerWithoutConnection();
    const reason = "Your message was not sent, because this conversation is open in another tab.";
    setTextareaValue("Sent from the other tab in the end");
    flushSync(() => button("Send")!.click());
    notSent(waiting[0], reason);
    await vi.waitFor(() => expect(textarea().value).toBe("Sent from the other tab in the end"));
    flushSync();
    expect(document.body.textContent).toContain(reason);

    // The other tab has the same draft, and sends it: the box here empties.
    flushSync(() => writeDraftText("conv-1", ""));
    expect(textarea().value).toBe("");
    expect(document.body.textContent).not.toContain(reason);
  });

  it("goes on saying why a message came back while the person changes it", async () => {
    const { waiting, notSent } = composerWithoutConnection();
    const reason = "Your message was not sent, because this page could not connect to the gateway.";
    setTextareaValue("First wording");
    flushSync(() => button("Send")!.click());
    notSent(waiting[0], reason);
    await vi.waitFor(() => expect(textarea().value).toBe("First wording"));
    setTextareaValue("Second wording");
    expect(document.body.textContent).toContain(reason);
  });

  it("says why a refused Stop did not reach the turn and keeps Stop offered", async () => {
    const streaming = makeStreamingStore(true);
    vi.mocked(streaming.cancelTurn).mockRejectedValue(new Error("the gateway could not be reached"));
    mountComponent(streaming);

    flushSync(() => button("Stop")!.click());
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')?.textContent?.trim())
      .toBe("Stop did not reach the turn: the gateway could not be reached"));
    expect(button("Stop")).toBeDefined();
  });
});
