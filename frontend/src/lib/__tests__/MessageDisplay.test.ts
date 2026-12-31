// @vitest-environment jsdom
/**
 * Tests for the thread MessageDisplay draws: recorded and running replies,
 * how a turn ended, and the tool calls a reply made.
 *
 * Scenarios covered include:
 *   - Settled partial content renders once after streaming ends
 *   - Interrupted and failed responses have distinct user-facing notes
 *   - A run of tool calls is folded into one line (ToolCallGroup) that
 *     names what ran and what went wrong, and opens to each ToolCallDisplay
 *   - Recorded and running replies draw passages and runs in the order
 *     they happened
 *   - Live calls without a result show the pulse indicator; settled ones do not
 */
import { describe, it, expect, afterEach, onTestFinished, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
vi.mock("../api/turns", () => ({
  fetchTurnContext: vi.fn(),
}));

vi.mock("../api/plugins", async (importOriginal) => ({
  ...await importOriginal<typeof import("../api/plugins")>(),
  listReplyControls: vi.fn(async () => []),
}));

import { fetchTurnContext } from "../api/turns";
import MessageDisplay from "../components/MessageDisplay.svelte";
import { componentStyles, renderedStyles } from "./rendered-styles";
import messageDisplaySource from "../components/MessageDisplay.svelte?raw";
import { DEFAULT_DISPLAY_PREFERENCES } from "../display-preferences";
import { conversationThreadPath, parseRoute } from "../router";
import type { ConversationStore } from "../stores/conversations";
import {
  createStreamingStore,
  type ProviderRetryState,
  type StreamingStore,
} from "../stores/streaming";
import type { ConversationDetail, MessageView, ToolCallView } from "../types";
import type { MessagePart } from "../message-parts";
import { callsThenText } from "./fixtures/message-parts";

type MountedComponent = ReturnType<typeof mount>;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

function makeToolCall(overrides: Partial<ToolCallView> = {}): ToolCallView {
  return {
    call_id: "c1",
    tool: "read_file",
    arguments: { path: "/tmp/foo" },
    result: "file contents",
    status: "success",
    duration_ms: 10,
    truncated: false,
    total_bytes: 12,
    ...overrides,
  };
}

// Locally settled messages have no recorded id, so their display identity
// uses the timestamp until the next conversation read.
let _msgSeq = 0;

function makeAssistantMessage(
  content: string,
  tool_calls?: ToolCallView[],
  model?: string | null,
  turnState: MessageView["turn_state"] = "completed",
  turnId?: string,
): MessageView {
  _msgSeq += 1;
  return {
    role: "assistant",
    content,
    timestamp: `2026-03-20T10:00:${String(_msgSeq).padStart(2, "0")}Z`,
    turn_state: turnState,
    ...(tool_calls ? { parts: callsThenText(tool_calls, content) } : {}),
    ...(model !== undefined ? { model } : {}),
    ...(turnId !== undefined ? { turn_id: turnId } : {}),
  };
}

function makeConversationStore(
  messages: MessageView[],
  branchFrom?: NonNullable<ConversationStore["branchFrom"]>,
): ConversationStore {
  const detail: ConversationDetail = {
    id: "conv-1",
    agent_id: "gateway",
    agent_display_name: "Swage default",
    topic_id: "proj-1",
    created_at: "2026-03-20T10:00:00Z",
    last_activity: "2026-03-20T10:00:00Z",
    messages,
  };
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
    loadConversations: async () => {},
    selectConversation: async () => {},
    createConversation: async () => {},
    deleteConversation: async () => {},
    appendOptimisticUserMessage: () => {},
    appendAssistantMessage: (message) => {
      messages.push({ role: "assistant", ...message });
    },
    appendRecordedMessage: () => {},
    appendQueuedMessage: () => {},
    clearQueuedMessages: () => {},
    clearActiveConversation: () => {},
    refreshActiveConversation: async () => {},
    ...(branchFrom ? { branchFrom } : {}),
  };
}

// The running turn's output is `parts` where a test gives them, else the
// calls it gives and then the text.
function makeStreamingStore(
  activeToolCalls: ToolCallView[] = [],
  isStreaming = false,
  providerRetry: ProviderRetryState | null = null,
  streamedContent = "",
  parts: MessagePart[] = callsThenText(activeToolCalls, streamedContent),
): StreamingStore {
  return {
    get parts() {
      return parts;
    },
    get isStreaming() {
      return isStreaming;
    },
    get activeTurnGeneration() {
      return 0;
    },
    get streamedContent() {
      return streamedContent;
    },
    get turnError() {
      return null;
    },
    get turnStartedAt() {
      return null;
    },
    get activeToolCalls() {
      return activeToolCalls;
    },
    get providerRetry() {
      return providerRetry;
    },
    get pendingApproval() {
      return null;
    },
    get turnAwaitingAnswer() {
      return false;
    },
    handleServerEvent: () => {},
    startTurn: () => {},
    cancelTurn: async () => {},
    clearConnectionError: () => {},
    awaitQuestionReplay: () => {},
    reconcileAfterReconnect: () => {},
  };
}

/**
 * Opens every folded run of tool calls under `root`, as a person does by
 * pressing the run's line, so the calls in it are drawn.
 */
function openToolRuns(root: ParentNode = document): void {
  for (const line of root.querySelectorAll<HTMLButtonElement>('.tool-run > button[aria-expanded="false"]')) {
    line.click();
  }
  flushSync();
}

const messageDisplayStyles = componentStyles(messageDisplaySource, "MessageDisplay.svelte");

/** Apply the production stylesheets, with this component's scoped rules bound to the mounted markup. */
function applyComponentStyles(): void {
  // jsdom resolves the cascade over the rendered elements without laying them out.
  const style = renderedStyles(messageDisplayStyles(document.querySelector(".message-display")!));
  onTestFinished(() => style.remove());
}

// ---------------------------------------------------------------------------
// Setup / teardown
// ---------------------------------------------------------------------------

let component: MountedComponent | undefined;

afterEach(() => {
  if (component) {
    unmount(component);
    component = undefined;
  }
  while (document.body.firstChild) {
    document.body.removeChild(document.body.firstChild);
  }
  _msgSeq = 0;
  vi.resetAllMocks();
});

describe("conversation compaction", () => {
  it("shows each summary once beside its reply and keeps the account as it stood then", async () => {
    const store = makeConversationStore([
      { role: "user", content: "Original request", timestamp: "2026-03-20T09:00:00Z", turn_id: "turn" },
      makeAssistantMessage("Reply", undefined, undefined, "completed", "turn"),
      { role: "user", content: "Next request", timestamp: "2026-03-20T10:05:00Z", turn_id: "stopped", turn_state: "cancelled" },
    ]);
    store.activeConversation!.compactions = [
      { sequence: 1, turn_id: "turn", round: 1, reason: "The model needed room.", summary: "First decision" },
      { sequence: 2, turn_id: "turn", round: 4, reason: "The request was too long.", summary: "Second decision", account: "Both decisions" },
      { sequence: 3, turn_id: "stopped", round: 2, reason: "The model needed room.", summary: "Correction", account: "Revised plan" },
    ];
    for (let visit = 0; visit < 2; visit++) {
      component = mount(MessageDisplay, { target: document.body, props: { store } });
      flushSync();
      const summaries = [...document.querySelectorAll("details")];
      expect(summaries).toHaveLength(3);
      expect(summaries.every(summary => !summary.open)).toBe(true);
      expect(summaries[1].querySelector("summary")!.textContent).toContain("round 4");
      for (const summary of summaries) summary.querySelector("summary")!.click();
      expect(summaries.every(summary => summary.open)).toBe(true);
      expect(document.body.textContent).toMatch(/Original request.*First decision.*Second decision.*Reply.*Next request.*Correction/s);
      expect(summaries[0].textContent).toContain("First decision");
      expect(summaries[0].textContent).not.toContain("Both decisions");
      expect(summaries[1].textContent).toContain("The request was too long.");
      expect(summaries[1].textContent).toContain("Second decision");
      expect(summaries[1].textContent).toContain("Both decisions");
      expect(summaries[1].textContent).not.toContain("Revised plan");
      expect(summaries[2].textContent).toContain("Revised plan");
      await unmount(component);
      component = undefined;
    }
  });
});

describe("fenced code rendering", () => {
  it("keeps highlighted source exact across conversation remounts", async () => {
    const yaml = "- first\n- second\n";
    const xml = '<root name="example">&amp;<child /></root>\n';
    const content = `\`\`\`yaml\n${yaml}\`\`\`\n\n\`\`\`xml\n${xml}\`\`\``;
    const store = makeConversationStore([makeAssistantMessage(content)]);
    let firstMarkup: string[] | undefined;

    for (let view = 0; view < 5; view++) {
      component = mount(MessageDisplay, {
        target: document.body,
        props: { store, streamingStore: makeStreamingStore() },
      });
      flushSync();

      const blocks = [...document.querySelectorAll(".assistant-content pre code")];
      expect(blocks.map((block) => block.textContent)).toEqual([yaml, xml]);
      for (const block of blocks) {
        expect(block.textContent).not.toContain("hljs-");
        expect(block.textContent).not.toContain("&lt;");
        expect(block.querySelector('span[class^="hljs-"]')).not.toBeNull();
      }
      const markup = blocks.map((block) => block.innerHTML);
      if (firstMarkup) expect(markup).toEqual(firstMarkup);
      else firstMarkup = markup;

      await unmount(component);
      component = undefined;
    }
  });
});

describe("provider failure notice", () => {
  // The first styles jsdom works out in a file are its slowest, and slower
  // still while other work shares the machine.
  it("keeps diagnostics collapsed, names the selected route and offers recovery once", { timeout: 15_000 }, () => {
    const raw = '{"error":{"message":"Rejected at https://Proxy.Example/v1","request_id":"Req-AbC"}}';
    const request: MessageView = { role: "user", content: "Hello", timestamp: "2026-10-15T12:00:00Z", turn_id: "failed-turn" };
    const reply = { ...makeAssistantMessage("Partial answer", undefined, "MixedCase-Model", "failed", "failed-turn"), failure_message: raw };
    const streaming = makeStreamingStore();
    Object.defineProperty(streaming, "turnError", { get: () => ({ code: "provider_error", message: raw }) });
    streaming.startTurn = vi.fn();
    component = mount(MessageDisplay, { target: document.body, props: { store: makeConversationStore([request, reply]), streamingStore: streaming } });
    flushSync();
    expect(document.querySelectorAll(".turn-error")).toHaveLength(1);
    const notice = document.querySelector<HTMLElement>(".turn-error")!;
    expect(notice.querySelector("p")?.textContent).toContain("using model MixedCase-Model failed");
    expect(notice.querySelector("details")?.open).toBe(false);
    expect(notice.querySelector("pre")?.textContent).toBe(raw);
    expect(notice.querySelector("a")?.getAttribute("href")).toBe("/settings/providers");
    notice.querySelector<HTMLButtonElement>("button")!.click();
    expect(streaming.startTurn).toHaveBeenCalledWith({ content: "Hello", retry_of: "failed-turn" });
    // The diagnostic keeps its case and wraps wherever it must.
    applyComponentStyles();
    expect(getComputedStyle(notice.querySelector("p")!).textTransform).toBe("none");
    expect(getComputedStyle(notice.querySelector("pre")!).textTransform).toBe("none");
    expect(getComputedStyle(notice).overflowWrap).toBe("anywhere");
  });

  it("leaves the model unnamed when the error supplies no model", () => {
    const request: MessageView = { role: "user", content: "Hello", timestamp: "2026-10-15T12:00:00Z" };
    const store = makeConversationStore([request]);
    Object.defineProperty(store.activeConversation!, "selected_model_id", { value: "sol" });
    const raw = `provider 'cliproxy-openai' at https://Proxy.Example/v1: HTTP error 400: ${JSON.stringify({ error: { message: "Authentication rejected" } })}`;
    const sendMessage = vi.fn();
    const streaming = createStreamingStore({ conversationStore: store, connectionStore: { sendMessage } });
    streaming.startTurn("Hello", "cliproxy-openai:gpt-model-access-does-not-exist");
    streaming.handleServerEvent({ type: "error", code: "provider_error", message: raw });
    component = mount(MessageDisplay, { target: document.body, props: { store, streamingStore: streaming } });
    flushSync();
    const summary = document.querySelector(".turn-error p")!.textContent!;
    expect(summary).toContain("provider cliproxy-openai");
    expect(summary).not.toContain("using model");
    expect(document.querySelector(".turn-error pre")!.textContent).toBe(raw);
  });

  it("shows the model the gateway reports when a queued turn fails", () => {
    const store = makeConversationStore([{ role: "user", content: "Queued", timestamp: "2026-10-15T12:00:00Z" }]);
    Object.defineProperty(store.activeConversation!, "root_thread_id", { value: "main-thread" });
    const sendMessage = vi.fn();
    const streaming = createStreamingStore({ conversationStore: store, connectionStore: { sendMessage } });
    streaming.startTurn("First", "first-model");
    streaming.startTurn("Queued", "Queued-Model");
    const clientId = sendMessage.mock.calls[1][5] as string;
    streaming.handleServerEvent({ type: "message_queued", session_id: "conv-1", queued: {
      client_id: clientId, id: "q-1", origin: "user", content: "Queued", thread_id: "root-1", queued_at: "2026-10-15T12:00:00Z",
    } });
    streaming.handleServerEvent({ type: "turn_complete", turn_id: "first-turn" });
    streaming.handleServerEvent({ type: "queue_drained", thread_id: "main-thread", session_id: "conv-1", turn_id: "queued-turn", queued_ids: ["q-1"] });
    streaming.handleServerEvent({ type: "error", code: "agent_error", message: "Model Routed-Model: Request rejected" });
    component = mount(MessageDisplay, { target: document.body, props: { store, streamingStore: streaming } });
    flushSync();
    expect(document.querySelector(".turn-error p")?.textContent).toContain("using model Routed-Model failed");
  });

  it.each([
    "rate limited by provider fallback",
    "provider fallback overloaded: capacity exhausted",
  ])("names the provider that reported %s", (cause) => {
    const request: MessageView = {
      role: "user", content: "Hello", timestamp: "2026-10-15T12:00:00Z",
    };
    const streaming = makeStreamingStore();
    Object.defineProperty(streaming, "turnError", {
      get: () => ({
        code: "agent_error",
        message: `Model routed-model: provider 'primary' at https://example.test: ${cause}`,
      }),
    });
    component = mount(MessageDisplay, {
      target: document.body,
      props: { store: makeConversationStore([request]), streamingStore: streaming },
    });
    flushSync();
    expect(document.querySelector(".turn-error p")?.textContent).toContain("to provider fallback");
  });

  it("shows the gateway's model for a failed turn with no reply", () => {
    const request: MessageView = {
      role: "user", content: "Hello", timestamp: "2026-10-15T12:00:00Z",
      turn_state: "failed",
      failure_message: "Model routed-model:free: provider 'proxy' at https://example.test: connection reset",
    };
    component = mount(MessageDisplay, { target: document.body, props: { store: makeConversationStore([request]) } });
    flushSync();
    const summary = document.querySelector(".turn-error p")!.textContent!;
    expect(summary).toContain("provider proxy");
    expect(summary).toContain("using model routed-model:free failed");
  });

  it.each([
    ["gateway_shutdown", "The gateway shut down while the turn was running."],
    ["approval_timeout", "approval timed out before tool execution; turn interrupted"],
  ])("shows the cause of %s directly", (code, reason) => {
    const streaming = makeStreamingStore();
    Object.defineProperty(streaming, "turnError", { get: () => ({ code, message: reason }) });
    const request: MessageView = { role: "user", content: "Hello", timestamp: "2026-10-15T12:00:00Z" };
    component = mount(MessageDisplay, {
      target: document.body,
      props: { store: makeConversationStore([request]), streamingStore: streaming },
    });
    flushSync();
    expect(document.querySelector(".turn-error p")?.textContent).toBe(reason);
  });

  it.each([
    ["assistant", "The gateway shut down while the turn was running."],
    ["user", "approval timed out before tool execution; turn interrupted"],
  ] as const)("shows the recorded interruption on a reloaded %s message", (role, reason) => {
    const message: MessageView = {
      role,
      content: role === "assistant" ? "Partial reply" : "Write the file",
      timestamp: "2026-10-15T12:00:00Z",
      turn_state: "interrupted",
      failure_message: reason,
    };
    component = mount(MessageDisplay, {
      target: document.body,
      props: { store: makeConversationStore([message]) },
    });
    flushSync();
    expect(document.querySelector(".turn-error p")?.textContent).toBe(reason);
  });

  it("counts a wait from when what it names began", () => {
    vi.useFakeTimers({ now: Date.parse("2026-12-26T12:02:05Z") });
    try {
      let preparingTools: { index: number; tool: string; arguments: string; startedAt: string }[] = [];
      let since: { turnStartedAt: string | null; compactingSince: string | null } =
        { turnStartedAt: "2026-12-26T12:00:00Z", compactingSince: null };
      const label = () => {
        if (component) unmount(component);
        const streaming = Object.create(makeStreamingStore([], true), {
          turnStartedAt: { value: since.turnStartedAt },
          compactingSince: { value: since.compactingSince },
          preparingTools: { value: preparingTools },
        }) as StreamingStore;
        Object.defineProperty(streaming, "streamFor", { value: () => streaming });
        component = mount(MessageDisplay, { target: document.body, props: { store: makeConversationStore([{ role: "user", content: "Hello", timestamp: "2026-12-26T12:00:00Z" }]), streamingStore: streaming } });
        flushSync();
        return document.querySelector(".preparation")?.textContent?.trim();
      };
      expect(label()).toBe("Preparing reply… 2:05");
      vi.advanceTimersByTime(1_000);
      flushSync();
      expect(document.querySelector(".preparation")?.textContent?.trim()).toBe("Preparing reply… 2:06");

      since = { ...since, compactingSince: "2026-12-26T12:02:00Z" };
      expect(label()).toBe("Summarising conversation history… 0:06");
      preparingTools = [
        { index: 1, tool: "file_read", arguments: "", startedAt: "2026-12-26T12:01:58Z" },
        { index: 0, tool: "file_list", arguments: "", startedAt: "2026-12-26T12:01:56Z" },
      ];
      expect(label()).toBe("Preparing file_read, file_list… 0:10");

      preparingTools = [];
      since = { turnStartedAt: null, compactingSince: null };
      expect(label(), "a wait whose start is not known gives no figure").toBe("Preparing reply…");
      vi.advanceTimersByTime(3_000);
      flushSync();
      expect(document.querySelector(".preparation")?.textContent?.trim()).toBe("Preparing reply…");
    } finally {
      vi.useRealTimers();
    }
  });

  it("links a provider failure to that provider's settings", () => {
    const streaming = makeStreamingStore();
    Object.defineProperty(streaming, "turnError", { get: () => ({ code: "provider_error", message: "Model openai-2:m: provider 'openai-2' at http://127.0.0.1:1/v1: error sending request" }) });
    component = mount(MessageDisplay, { target: document.body, props: { store: makeConversationStore([{ role: "user", content: "Hello", timestamp: "2026-10-15T12:00:00Z" }]), streamingStore: streaming } });
    flushSync();
    expect(document.querySelector(".turn-error a")?.getAttribute("href")).toBe("/settings/providers?provider=openai-2");
  });

  it("links a failure to the provider that refused it when routing tried another first", () => {
    const streaming = makeStreamingStore();
    Object.defineProperty(streaming, "turnError", { get: () => ({ code: "provider_error", message: "Model openai-2:m: provider 'openai-2' at http://127.0.0.1:1/v1: rate limited by provider backup" }) });
    component = mount(MessageDisplay, { target: document.body, props: { store: makeConversationStore([{ role: "user", content: "Hello", timestamp: "2026-10-15T12:00:00Z" }]), streamingStore: streaming } });
    flushSync();
    expect(document.querySelector(".turn-error p")?.textContent).toContain("to provider backup");
    expect(document.querySelector(".turn-error a")?.getAttribute("href")).toBe("/settings/providers?provider=backup");
  });

  it.each([
    ["the connection to https://models.example/v1/chat/completions could not be made: its certificate is not one this machine trusts: the authority that signed it is not among those the machine knows", ""],
    ["the connection to 127.0.0.1:55709 could not be opened: nothing is listening there (Connection refused (os error 111))", "stream error: ", " for url (http://127.0.0.1:55709/v1/chat/completions)"],
    ["the connection to models.example was not made within 30 seconds", ""],
    ["provider hosted refused the key it was sent, or wants one and was sent none", ""],
    ["the call to provider hosted was stopped before sending the request: the wrapper 'check' of plugin 'peer-check' placed around provider calls said: no evidence at /report {404}", ""],
  ])("says in the notice itself what failed: %s", (cause, kind, address = "") => {
    const streaming = makeStreamingStore();
    Object.defineProperty(streaming, "turnError", { get: () => ({ code: "provider_error", message: `Model m: provider 'hosted' at https://models.example/v1: ${kind}${cause}${address}`, provider_failure: { provider_id: "hosted", model: "m", cause } }) });
    component = mount(MessageDisplay, { target: document.body, props: { store: makeConversationStore([{ role: "user", content: "Hello", timestamp: "2026-10-15T12:00:00Z" }]), streamingStore: streaming } });
    flushSync();
    expect(document.querySelector(".turn-error p")?.textContent).toBe(`Request to provider hosted using model m failed: ${cause}`);
    expect(document.querySelector(".turn-error a")?.getAttribute("href")).toBe("/settings/providers?provider=hosted");
  });

  it("keeps a feature refusal concise and links to the provider that received the rewritten request", () => {
    const cause = 'HTTP error 403: {"error":{"message":"Summaries unavailable","code":"not_enabled"}}';
    const message = `Model sent-model: provider 'west' at https://west.example: ${cause}`;
    const store = makeConversationStore([{
      role: "user", content: "Hello", timestamp: "2026-10-15T12:00:00Z", model: "selected-model",
      turn_state: "failed", failure_message: message,
      provider_failure: { provider_id: "west", model: "sent-model", cause },
    }]);
    component = mount(MessageDisplay, { target: document.body, props: { store, streamingStore: makeStreamingStore() } });
    flushSync();
    expect(document.querySelector(".turn-error p")?.textContent).toBe("Request to provider west using model sent-model failed: Summaries unavailable");
    expect(document.querySelector(".turn-error pre")?.textContent).toBe(message);
    expect(document.querySelector(".turn-error a")?.getAttribute("href")).toBe("/settings/providers?provider=west");
  });

  it.each(["live", "recorded"])("shows the %s provider cause and route independently of the diagnostic", (when) => {
    const provider_failure = { provider_id: "office: backup", model: "large: latest", cause: "The server refused this key." };
    const message = "Diagnostic with a different route: provider primary overloaded: 503";
    const store = makeConversationStore([{ role: "user", content: "Hello", timestamp: "2026-10-15T12:00:00Z",
      ...(when === "recorded" ? { turn_state: "failed" as const, failure_message: message, provider_failure } : {}) }]);
    Object.defineProperty(store.activeConversation!, "root_thread_id", { value: "main" });
    const streaming = createStreamingStore({ conversationStore: store, connectionStore: { sendMessage: vi.fn() } });
    if (when === "live") {
      streaming.startTurn("Hello");
      streaming.handleServerEvent({ type: "turn_started", turn_id: "t", thread_id: "main" });
      streaming.handleServerEvent({ type: "turn_failed", turn_id: "t", code: "agent_error", message, provider_failure });
    }
    component = mount(MessageDisplay, { target: document.body, props: { store, streamingStore: streaming } });
    flushSync();
    expect(document.querySelector(".turn-error p")?.textContent).toBe("Request to provider office: backup using model large: latest failed: The server refused this key.");
    expect(document.querySelector(".turn-error a")?.getAttribute("href")).toBe("/settings/providers?provider=office%3A%20backup");
    expect(document.querySelector(".turn-error pre")?.textContent).toBe(message);
  });

  it("keeps a page a provider failed with behind Full error", () => {
    const page = "<!DOCTYPE html>\n<html><head><title>502 Bad Gateway</title></head><body><h1>Bad Gateway</h1></body></html>";
    const cause = `network error communicating with provider upstream: HTTP 502: ${page}`;
    const store = makeConversationStore([{ role: "user", content: "Hello", timestamp: "2026-10-15T12:00:00Z",
      turn_state: "failed", failure_message: cause, provider_failure: { provider_id: "office", model: "large", cause } }]);
    component = mount(MessageDisplay, { target: document.body, props: { store, streamingStore: makeStreamingStore() } });
    flushSync();
    const said = document.querySelector(".turn-error p")?.textContent;
    expect(said).toContain("provider office using model large failed");
    expect(said).toContain("HTTP 502");
    expect(said).not.toMatch(/<|Bad Gateway/);
    expect(document.querySelector(".turn-error pre")?.textContent).toBe(cause);
  });

  it("shows an unassociated failure without offering to resend an earlier message", () => {
    const streaming = makeStreamingStore();
    Object.defineProperty(streaming, "turnError", { get: () => ({ code: "provider_error", message: "opaque diagnostic" }) });
    component = mount(MessageDisplay, { target: document.body, props: { store: makeConversationStore([{ role: "user", content: "Hello", timestamp: "2026-10-15T12:00:00Z" }]), streamingStore: streaming } });
    flushSync();
    expect(document.querySelector(".turn-error p")?.textContent).toBe("Request failed. See Full error for details.");
    expect(document.querySelector(".turn-error button")).toBeNull();
    expect(document.querySelector(".turn-error a")?.textContent).toBe("Provider settings");
    expect(document.querySelector(".turn-error a")?.getAttribute("href")).toBe("/settings/providers");
  });
});

describe("turn context inspector trigger", () => {
  it.each([true, false])("retries the person's request from an empty-response account with recorded input %s", async (recorded) => {
    const request: MessageView = { role: "user", origin: "user", content: "Summarise the document.", timestamp: "2026-10-05T12:00:00Z", ...(recorded ? { turn_id: "empty-turn" } : {}) };
    const notice: MessageView = { role: "user", origin: "platform", content: "The provider could not complete this response: empty response.", timestamp: "2026-10-05T12:00:01Z", turn_id: "empty-turn", turn_state: "failed", failure_message: "empty response" };
    const streaming = makeStreamingStore();
    streaming.startTurn = vi.fn();
    component = mount(MessageDisplay, { target: document.body, props: { store: makeConversationStore([request, notice]), streamingStore: streaming } });
    const retry = Array.from(document.querySelectorAll<HTMLButtonElement>("button")).find(button => button.textContent === "Try again");
    expect(retry).toBeDefined();
    retry!.click();
    expect(streaming.startTurn).toHaveBeenCalledExactlyOnceWith({ content: request.content, retry_of: "empty-turn" });
  });

  it("shows the refusal account and retries the person's request from recorded messages", async () => {
    const request: MessageView = { role: "user", origin: "user", content: "Read a harmless file.", timestamp: "2026-10-04T20:00:00Z", turn_id: "refused-turn" };
    const notice: MessageView = { role: "user", origin: "platform", content: "The model refused this request. You can amend your request in the message box or retry it.", timestamp: "2026-10-04T20:00:01Z", turn_id: "refused-turn", turn_state: "refused" as MessageView["turn_state"] };
    const optimisticRequest = { ...request, turn_id: undefined };
    for (const messages of [[optimisticRequest, notice], [request, notice], JSON.parse(JSON.stringify([request, notice]))]) {
      const streaming = makeStreamingStore();
      streaming.startTurn = vi.fn();
      component = mount(MessageDisplay, { target: document.body, props: { store: makeConversationStore(messages), streamingStore: streaming } });
      expect(document.body.textContent).toContain("The model refused this request");
      const retry = Array.from(document.querySelectorAll<HTMLButtonElement>("button")).find(button => button.textContent === "Send again");
      expect(retry, "a refused request has a usable retry action").toBeDefined();
      retry!.click();
      expect(streaming.startTurn).toHaveBeenCalledWith(request.content);
      await unmount(component!);
      component = undefined;
    }
  });

  it("keeps refusal and failure accounts visible without offering Retry on an abandoned branch", () => {
    const messages: MessageView[] = [
      { role: "user", origin: "user", content: "Read the document.", timestamp: "2026-10-05T12:00:00Z", turn_id: "refused-turn" },
      { role: "user", origin: "platform", content: "The model refused this request.", timestamp: "2026-10-05T12:00:01Z", turn_id: "refused-turn", turn_state: "refused" },
      { role: "user", origin: "user", content: "Summarise the document.", timestamp: "2026-10-05T12:00:02Z", turn_id: "failed-turn", turn_state: "failed", failure_message: "Provider disconnected" },
      { role: "user", origin: "user", content: "Review the document.", timestamp: "2026-10-05T12:00:03Z", turn_id: "no-reply-turn", turn_state: "failed" },
    ];
    component = mount(MessageDisplay, {
      target: document.body,
      props: { store: makeConversationStore(messages), streamingStore: makeStreamingStore(), threadAbandoned: true },
    });
    expect(document.body.textContent).toContain("The model refused this request.");
    expect(document.body.textContent).toContain("Provider disconnected");
    expect(document.body.textContent).toContain("The turn failed before a reply.");
    const buttons = Array.from(document.querySelectorAll("button"), button => button.textContent?.trim());
    expect(buttons).not.toContain("Try again");
    expect(buttons).not.toContain("Send again");
  });

  describe("Try again after another attempt", () => {
    const at = (second: number) => `2026-10-05T12:00:0${second}Z`;
    const failed = (turn: string, second: number, content = "Summarise the document."): MessageView =>
      ({ role: "user", origin: "user", content, timestamp: at(second), turn_id: turn, turn_state: "failed", failure_message: "Provider disconnected" });
    const answered = (turn: string, second: number, content = "Summarise the document."): MessageView[] => [
      { role: "user", origin: "user", content, timestamp: at(second), turn_id: turn, turn_state: "completed" },
      { role: "assistant", origin: "assistant", content: "Here it is.", timestamp: at(second + 1), turn_id: turn, turn_state: "completed" },
    ];
    function offers(messages: MessageView[]) {
      const streaming = makeStreamingStore();
      streaming.startTurn = vi.fn();
      component = mount(MessageDisplay, { target: document.body, props: { store: makeConversationStore(messages), streamingStore: streaming } });
      flushSync();
      const tryAgain = Array.from(document.querySelectorAll<HTMLButtonElement>("button")).filter((button) => button.textContent === "Try again");
      return { tryAgain, streaming };
    }

    it("is no longer offered by a failure once the same request has been answered", () => {
      expect(offers([failed("first", 0), ...answered("second", 1)]).tryAgain).toHaveLength(0);
    });

    it("is offered by the latest failure alone when the next attempt failed too", () => {
      const { tryAgain, streaming } = offers([failed("first", 0), failed("second", 1)]);
      expect(tryAgain).toHaveLength(1);
      tryAgain[0].click();
      expect(streaming.startTurn).toHaveBeenCalledExactlyOnceWith({ content: "Summarise the document.", retry_of: "second" });
    });

    it("is still offered by a failure after the person has asked for something else", () => {
      expect(offers([failed("first", 0), ...answered("second", 1, "Never mind. List the files.")]).tryAgain).toHaveLength(1);
    });

    it("is still offered by a failure whose next attempt was stopped", () => {
      const stopped: MessageView = { role: "user", origin: "user", content: "Summarise the document.", timestamp: at(1), turn_id: "second", turn_state: "cancelled" };
      expect(offers([failed("first", 0), stopped]).tryAgain).toHaveLength(1);
    });
  });

  it("retries every person input in a drained refused turn in recorded order", async () => {
    const messages: MessageView[] = [
      { role: "user", origin: "user", content: "Unrelated request", timestamp: "2026-10-04T19:00:00Z", turn_id: "older-turn" },
      { role: "user", origin: "user", content: "Inspect the files.", timestamp: "2026-10-04T20:00:00Z", turn_id: "refused-turn" },
      { role: "user", origin: "user", content: "Include their sizes.", timestamp: "2026-10-04T20:00:01Z", turn_id: "refused-turn" },
      { role: "user", origin: "platform", content: "The model refused this request.", timestamp: "2026-10-04T20:00:02Z", turn_id: "refused-turn", turn_state: "refused" },
    ];
    const streaming = makeStreamingStore();
    streaming.startTurn = vi.fn();
    component = mount(MessageDisplay, { target: document.body, props: { store: makeConversationStore(messages), streamingStore: streaming } });
    const retry = Array.from(document.querySelectorAll<HTMLButtonElement>("button")).find(button => button.textContent === "Send again");
    expect(retry).toBeDefined();
    retry!.click();
    expect(streaming.startTurn).toHaveBeenCalledExactlyOnceWith("Inspect the files.\n\nInclude their sizes.");
  });

  it("opens the record of a turn that failed before any reply from the person's message", async () => {
    vi.mocked(fetchTurnContext).mockResolvedValueOnce(null);
    const request: MessageView = { role: "user", origin: "user", content: "Hello", timestamp: "2026-11-29T22:00:00Z", turn_id: "refused-at-admission", turn_state: "failed", failure_message: "config error: agent config.toml: line 1" };
    component = mount(MessageDisplay, { target: document.body, props: { store: makeConversationStore([request]), streamingStore: makeStreamingStore() } });
    flushSync();
    const contextLinks = document.querySelectorAll<HTMLButtonElement>("button.context-link");
    expect(contextLinks).toHaveLength(1);
    contextLinks[0].click();
    await vi.waitFor(() => expect(fetchTurnContext).toHaveBeenCalledWith("refused-at-admission"));
    await vi.waitFor(() => expect(document.body.textContent).toContain("No context report was recorded for this turn."));
  });

  it("offers no record on a person's message whose turn is still running", () => {
    const request: MessageView = { role: "user", origin: "user", content: "Hello", timestamp: "2026-11-29T22:00:00Z", turn_id: "running", turn_state: "processing" };
    component = mount(MessageDisplay, { target: document.body, props: { store: makeConversationStore([request]), streamingStore: makeStreamingStore() } });
    flushSync();
    expect(document.querySelectorAll("button.context-link")).toHaveLength(0);
  });

  it("switches the shared inspector when two completed turns are opened in sequence", async () => {
    vi.mocked(fetchTurnContext).mockImplementation(async (turnId) => ({ report: {
      assembly_name: "balanced",
      elements: [],
      total_tokens: turnId === "turn-42" ? 12 : 24,
      budget: null,
      budget_remaining: null,
      compaction_applied: [],
      warnings: [],
      errors: [],
      declared_omissions: [],
      effective_tool_permissions: undefined,
      provider_visible: undefined,
      duration: { secs: 0, nanos: 1 },
    }, running: false, isolation: null }));
    const store = makeConversationStore([
      makeAssistantMessage(
        "First recorded response",
        undefined,
        undefined,
        "completed",
        "turn-42",
      ),
      makeAssistantMessage(
        "Second recorded response",
        undefined,
        undefined,
        "completed",
        "turn-43",
      ),
    ]);

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });

    const contextLinks = document.querySelectorAll<HTMLButtonElement>(
      "button.context-link",
    );
    contextLinks[0].click();

    await vi.waitFor(() =>
      expect(fetchTurnContext).toHaveBeenCalledWith("turn-42"),
    );
    expect(document.body.textContent?.replace(/\s+/g, " ")).toContain(
      "request total: 12 tokens",
    );
    expect(
      document.querySelector(".summary")?.closest(".message-display"),
    ).toBeNull();
    expect(document.querySelector(".summary")?.closest(".message")).toBeNull();

    contextLinks[1].click();

    await vi.waitFor(() =>
      expect(fetchTurnContext).toHaveBeenCalledWith("turn-43"),
    );
    expect(document.querySelectorAll(".context-inspector")).toHaveLength(1);
    expect(document.body.textContent?.replace(/\s+/g, " ")).toContain(
      "request total: 24 tokens",
    );

    (
      document.querySelector('button[aria-label="Close"]') as HTMLButtonElement
    ).click();
    await vi.waitFor(() =>
      expect(document.querySelector(".context-inspector")).toBeNull(),
    );
    // Closing hands the keyboard back to the control that opened the panel.
    expect(document.activeElement).toBe(contextLinks[1]);
  });
});

describe("assistant Markdown time blanks", () => {
  it.each(["__:__", "___:___", "____:____"])(
    "preserves the time blank %s",
    (content) => {
      component = mount(MessageDisplay, {
        target: document.body,
        props: {
          store: makeConversationStore([makeAssistantMessage(content)]),
        },
      });

      expect(
        document.querySelector(".assistant-content")?.textContent?.trim(),
      ).toBe(content);
    },
  );

  it("preserves Arrived and Left time blanks in a settled template", () => {
    const content = "Arrived at __:__.\nLeft at __:__.";
    component = mount(MessageDisplay, {
      target: document.body,
      props: { store: makeConversationStore([makeAssistantMessage(content)]) },
    });

    expect(
      document.querySelector(".assistant-content")?.textContent?.trim(),
    ).toBe(content);
  });

  it("preserves Arrived and Left time blanks in a streaming template", () => {
    const content = "Arrived at __:__.\nLeft at __:__.";
    component = mount(MessageDisplay, {
      target: document.body,
      props: {
        store: makeConversationStore([]),
        streamingStore: makeStreamingStore([], true, null, content),
      },
    });

    expect(
      document
        .querySelector(".streaming .assistant-content p")
        ?.textContent?.trim(),
    ).toBe(content);
  });

  it("control: preserves underscores separated by spaces", () => {
    component = mount(MessageDisplay, {
      target: document.body,
      props: { store: makeConversationStore([makeAssistantMessage("a __ b")]) },
    });

    expect(
      document.querySelector(".assistant-content")?.textContent?.trim(),
    ).toBe("a __ b");
  });

  it("control: renders ordinary underscore bold emphasis", () => {
    component = mount(MessageDisplay, {
      target: document.body,
      props: {
        store: makeConversationStore([makeAssistantMessage("__bold__")]),
      },
    });

    expect(
      document.querySelector(".assistant-content strong")?.textContent,
    ).toBe("bold");
  });
});

// ---------------------------------------------------------------------------
// Settled partial responses
// ---------------------------------------------------------------------------

describe("a reply's text as it streams", () => {
  const passages = "# Findings\n\nThe first paragraph, with `code`.\n\n```rust\nfn main() {}\n```\n\n- one\n- two\n\nThe last paragraph.";

  // A passage's markup, less the comments Svelte leaves and the white space
  // that ends it, which a block-level passage never shows.
  function passageMarkup(passage: Element): string {
    const content = passage.cloneNode(true) as Element;
    content.querySelector(".cursor")?.remove();
    while (content.lastChild?.nodeType === Node.COMMENT_NODE ||
        (content.lastChild?.nodeType === Node.TEXT_NODE && !content.lastChild.textContent?.trim())) {
      content.lastChild.remove();
    }
    return content.innerHTML.replace(/<!--.*?-->/g, "");
  }

  function streamedMarkup(): string {
    return passageMarkup(document.querySelector(".message.streaming .message-content")!);
  }

  it("shows at every token what the finished reply shows for the same text", () => {
    const store = makeConversationStore([]);
    const streamingStore = createStreamingStore({ conversationStore: store });
    streamingStore.startTurn("Report the findings");
    component = mount(MessageDisplay, { target: document.body, props: { store, streamingStore } });
    const settled = document.createElement("div");

    for (let length = 3; length < passages.length + 3; length += 3) {
      streamingStore.handleServerEvent({ type: "token", content: passages.slice(length - 3, length) });
      flushSync();

      const finished = mount(MessageDisplay, {
        target: settled,
        props: {
          store: makeConversationStore([makeAssistantMessage(passages.slice(0, length))]),
          streamingStore: makeStreamingStore(),
        },
      });
      flushSync();
      const expected = passageMarkup(settled.querySelector(".message.assistant .message-content")!);
      unmount(finished);
      expect(streamedMarkup(), JSON.stringify(passages.slice(0, length))).toBe(expected);
    }
  });

  it("leaves a finished block's elements in place while later text arrives", () => {
    const store = makeConversationStore([]);
    const streamingStore = createStreamingStore({ conversationStore: store });
    streamingStore.startTurn("Report the findings");
    component = mount(MessageDisplay, { target: document.body, props: { store, streamingStore } });
    const [early, late] = [passages.slice(0, passages.indexOf("- one")), passages.slice(passages.indexOf("- one"))];

    streamingStore.handleServerEvent({ type: "token", content: early });
    flushSync();
    const heading = document.querySelector(".message.streaming h1");
    const code = document.querySelector(".message.streaming pre");
    for (const character of late) {
      streamingStore.handleServerEvent({ type: "token", content: character });
      flushSync();
    }

    expect(document.querySelector(".message.streaming h1")).toBe(heading);
    expect(document.querySelector(".message.streaming pre")).toBe(code);
    expect(document.querySelector(".message.streaming")!.textContent).toContain("The last paragraph.");
  });
});

describe("following a reply as it streams", () => {
  const nextFrame = () => new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));

  /** Mounts a running reply in a view of the given size, which a test may grow. */
  function streamingView(size: { scrollHeight: number; clientHeight: number }) {
    const store = makeConversationStore([]);
    const streamingStore = createStreamingStore({ conversationStore: store });
    streamingStore.startTurn("Write at length");
    component = mount(MessageDisplay, { target: document.body, props: { store, streamingStore } });
    const element = document.querySelector<HTMLElement>(".message-display")!;
    let top = 0;
    Object.defineProperty(element, "scrollHeight", { get: () => size.scrollHeight });
    Object.defineProperty(element, "clientHeight", { get: () => size.clientHeight });
    Object.defineProperty(element, "scrollTop", {
      get: () => top,
      set: (value: number) => { top = Math.min(value, size.scrollHeight - size.clientHeight); },
    });
    const token = async () => {
      streamingStore.handleServerEvent({ type: "token", content: "More of the reply. " });
      flushSync();
      await nextFrame();
    };
    return { element, token };
  }

  it("goes on following when the reply has grown by the time a scroll is reported", async () => {
    const size = { scrollHeight: 1000, clientHeight: 400 };
    const { element, token } = streamingView(size);
    await token();
    expect(element.scrollTop).toBe(600);

    // More arrives between the scroll to the end and the report of it.
    size.scrollHeight = 1200;
    element.dispatchEvent(new Event("scroll"));
    await token();

    expect(element.scrollTop).toBe(800);
  });

  it("stays where the reader scrolled up to, and follows again from the end", async () => {
    const size = { scrollHeight: 1000, clientHeight: 400 };
    const { element, token } = streamingView(size);
    await token();
    element.dispatchEvent(new Event("scroll"));

    element.scrollTop = 300;
    element.dispatchEvent(new Event("scroll"));
    size.scrollHeight = 1200;
    await token();
    expect(element.scrollTop).toBe(300);

    element.scrollTop = 800;
    element.dispatchEvent(new Event("scroll"));
    size.scrollHeight = 1400;
    await token();
    expect(element.scrollTop).toBe(1000);
  });
});

describe("settled partial responses", () => {
  it("renders settled partial content only once after the turn ends", () => {
    const partialContent = "The response reached this point";
    const store = makeConversationStore([]);
    const streamingStore = createStreamingStore({ conversationStore: store });

    streamingStore.startTurn("Continue until stopped");
    streamingStore.handleServerEvent({
      type: "token",
      content: partialContent,
    });
    streamingStore.handleServerEvent({ type: "cancelled", turn_id: "turn-stopped" });

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore },
    });

    expect(
      document.body.textContent?.match(new RegExp(partialContent, "g")),
    ).toHaveLength(1);
  });

  it("shows an output-limited streamed reply as incomplete", () => {
    const store = makeConversationStore([]);
    const streamingStore = createStreamingStore({ conversationStore: store });
    streamingStore.startTurn("Compare");
    streamingStore.handleServerEvent({
      type: "token",
      content: "The answer ends at a",
    });
    streamingStore.handleServerEvent(
      JSON.parse(
        '{"type":"turn_complete","turn_id":"limited-turn","incomplete_reason":"length"}',
      ),
    );
    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore },
    });
    expect(document.body.textContent).toContain("The answer ends at a");
    expect(document.body.textContent).toContain("The reply is incomplete.");
    expect(document.body.textContent).not.toContain("Interrupted before the reply was finished.");
  });

  it("shows a reported step failure beside a completed reply as plain text", () => {
    const reason = "Preparation failed for <b>this request</b>.";
    const store = makeConversationStore([{
      ...makeAssistantMessage("The fallback reply."),
      step_failure_notices: [reason],
    }]);
    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });

    expect(document.body.textContent).toContain("The fallback reply.");
    expect(document.body.textContent).toContain(reason);
    expect(document.body.textContent).not.toContain("The reply failed before it was finished.");
    expect(document.body.querySelector(".turn-note b")).toBeNull();
  });

  it("distinguishes interrupted and failed responses for the user", () => {
    const store = makeConversationStore([
      makeAssistantMessage(
        "Stopped partial",
        undefined,
        undefined,
        "interrupted",
      ),
      makeAssistantMessage("Failed partial", undefined, undefined, "failed"),
    ]);

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });

    expect(document.body.textContent).toContain("Interrupted before the reply was finished.");
    expect(document.body.textContent).toContain("The reply failed before it was finished.");
    expect(
      document.body.textContent?.match(/Interrupted before the reply was finished\./g),
    ).toHaveLength(1);
  });
});

describe("an output-limited turn, as loaded", () => {
  it("says the reply is incomplete once, and the account says why", () => {
    const store = makeConversationStore([
      makeAssistantMessage("The answer ends at a", undefined, undefined, "incomplete", "limited"),
      {
        id: "account",
        role: "user",
        origin: "platform",
        content: "The reply stopped early: output token limit reached (length).",
        timestamp: "2026-03-20T10:01:00Z",
        turn_id: "limited",
        turn_state: "incomplete",
      },
    ]);
    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });
    expect(document.body.textContent?.match(/incomplete/gi)).toHaveLength(1);
    expect(document.body.textContent).toContain("output token limit reached (length)");
  });
});

describe("turns that ended without a reply, as loaded", () => {
  function makeRequest(overrides: Partial<MessageView>): MessageView {
    _msgSeq += 1;
    return {
      id: `m-${_msgSeq}`,
      role: "user",
      origin: "user",
      content: "write the file",
      timestamp: `2026-03-20T10:00:${String(_msgSeq).padStart(2, "0")}Z`,
      turn_id: "turn-1",
      turn_state: "interrupted",
      ...overrides,
    };
  }

  it("shows an interrupted turn's tool calls and state on its request", () => {
    const store = makeConversationStore([
      makeRequest({
        parts: callsThenText([
          makeToolCall({
            call_id: "write",
            tool: "file_write",
            status: "success",
          }),
          makeToolCall({
            call_id: "shell",
            tool: "shell",
            status: "interrupted",
            result: null,
          }),
        ]),
      }),
    ]);

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });

    const request = document.body.querySelector('[aria-label="Your message"]')!;
    openToolRuns(request);
    expect(request.querySelectorAll(".tool-call")).toHaveLength(2);
    expect(request?.textContent).toContain("file_write");
    expect(request?.textContent).toContain("Interrupted before a reply");
  });

  it("shows a failed turn's explanation on its request and retries the request", () => {
    const startTurn = vi.fn();
    const store = makeConversationStore([
      makeRequest({
        content: "Hello?",
        turn_state: "failed",
        failure_message: "provider unreachable: connection refused",
      }),
    ]);

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: { ...makeStreamingStore(), startTurn } },
    });

    const request = document.body.querySelector('[aria-label="Your message"]');
    expect(request?.querySelector('[role="alert"]')?.textContent).toContain(
      "provider unreachable: connection refused",
    );
    const retry = [...(request?.querySelectorAll("button") ?? [])].find(
      (button) => button.textContent === "Try again",
    );
    expect(retry).toBeDefined();
    retry!.click();
    expect(startTurn).toHaveBeenCalledWith({ content: "Hello?", retry_of: "turn-1" });
  });

  it("keeps the explanation and Retry for a failed turn under its partial reply", () => {
    const startTurn = vi.fn();
    const partial = {
      ...makeAssistantMessage(
        "Partial answer",
        undefined,
        undefined,
        "failed",
        "turn-1",
      ),
      failure_message: "stream reset by provider",
    };
    const store = makeConversationStore([
      makeRequest({ content: "Explain it", turn_state: "failed" }),
      partial,
    ]);

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: { ...makeStreamingStore(), startTurn } },
    });

    expect(
      document.body.querySelector('[role="alert"]')?.textContent,
    ).toContain("stream reset by provider");
    const retries = [...document.body.querySelectorAll("button")].filter(
      (button) => button.textContent === "Try again",
    );
    expect(retries).toHaveLength(1);
    retries[0].click();
    expect(startTurn).toHaveBeenCalledWith({ content: "Explain it", retry_of: "turn-1" });
  });

  it("shows a stopped request settled live, before it has a turn id, as interrupted", () => {
    const store = makeConversationStore([
      {
        role: "user",
        content: "Run sleep 30",
        timestamp: "2026-03-20T10:00:59Z",
        turn_state: "interrupted",
        parts: callsThenText([
          makeToolCall({
            call_id: "sleep",
            tool: "shell",
            status: "interrupted",
            result: null,
          }),
        ]),
      },
    ]);

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });

    const request = document.body.querySelector('[aria-label="Your message"]')!;
    openToolRuns(request);
    expect(request.querySelectorAll(".tool-call")).toHaveLength(1);
    expect(request?.textContent).toContain("Interrupted before a reply");
  });

  it("shows a running call stopped live as cancelled before any reload", async () => {
    const api = await import("../api/conversations");
    vi.spyOn(api, "createConversation").mockResolvedValue({ permission_preset: "workspace", ask_before_changes: false,
      id: "conv-live",
      agent_id: "gateway",
      agent_display_name: "Swage default",
      topic_id: "proj-1",
      created_at: "2026-03-20T10:00:00Z",
      last_activity: "2026-03-20T10:00:00Z",
    });
    const { createConversationStore } = await import("../stores/conversations");
    const store = createConversationStore();
    await store.createConversation("proj-1");
    const streamingStore = createStreamingStore({ conversationStore: store });

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore },
    });
    streamingStore.startTurn("Run sleep 30");
    streamingStore.handleServerEvent({
      type: "tool_start",
      call_id: "call-sleep",
      tool: "shell",
      arguments: { command: "sleep 30" },
    });
    // On Stop the gateway ends the running call as cancelled with no result
    // before it reports the turn cancelled. The absent result is JSON null.
    streamingStore.handleServerEvent({
      type: "tool_end",
      call_id: "call-sleep",
      tool: "shell",
      result: null,
      status: "cancelled",
      duration_ms: 6200,
      truncated: false,
    });
    streamingStore.handleServerEvent({ type: "cancelled", turn_id: "turn-stopped" });
    flushSync();

    const request = document.body.querySelector('[aria-label="Your message"]')!;
    // The person's own Stop is no fault: nothing of the call is drawn as one.
    expect(request.querySelector(".tool-run")?.getAttribute("data-state")).toBe("done");
    expect(request.querySelector(".tool-run .problems")).toBeNull();
    expect(request.querySelector(".run-line")?.textContent).toMatch(/Stopped\s+shell/);
    openToolRuns(request);
    const call = request.querySelector(".tool-call")!;
    expect(call.textContent).toContain("Stopped part-way. It may not have finished.");
    expect(call.classList.contains("error")).toBe(false);
    expect(request.textContent).toContain("Stopped before a reply.");
  });

  it("shows recorded reasoning on an unanswered request after reload", () => {
    const store = makeConversationStore([
      {
        ...makeRequest({ content: "Explain this", turn_state: "cancelled", turn_id: "turn-stopped" }),
        parts: [
          { type: "text", text: "Explain this" },
          { type: "reasoning", text: "Checking the logs before answering." },
        ],
      },
    ]);

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });

    const request = document.body.querySelector('[aria-label="Your message"]')!;
    openToolRuns(request);
    expect(request.textContent).toContain("Reasoning");
    expect(request.textContent).toContain("Checking the logs before answering.");
    expect(request.textContent).toContain("Stopped before a reply.");
  });

  it.each([
    ["delegation", "cancelled", "Stopped before a reply."],
    ["schedule", "cancelled", "Stopped before a reply."],
    ["schedule", "failed", "The turn failed before a reply."],
  ] as const)("says on a %s's brief that its %s turn had no reply", (origin, turnState, words) => {
    component = mount(MessageDisplay, {
      target: document.body,
      props: {
        store: makeConversationStore([makeRequest({ origin, turn_state: turnState })]),
        streamingStore: makeStreamingStore(),
      },
    });

    const note = [...document.querySelectorAll("article.message .turn-note")].find((line) => line.textContent?.includes(words));
    expect(note).toBeDefined();
    // A Stop is somebody's choice, so it is not drawn as an error.
    expect(note?.classList.contains("stopped")).toBe(turnState === "cancelled");
  });

  describe("a helper's page opened while it works", () => {
    // What the record gives of a turn still running: every call so far is
    // on the brief, the one in hand not yet settled.
    const read = makeToolCall({ call_id: "read", tool: "read_file" });
    const inHand = makeToolCall({ call_id: "shell", tool: "shell", status: undefined, result: undefined, duration_ms: undefined });
    const brief = () => makeRequest({
      origin: "delegation", content: "Find the failing test.", turn_id: "helper-turn", turn_state: "processing",
      parts: [{ type: "text", text: "Find the failing test." }, { type: "tool_call", call: read }, { type: "tool_call", call: inHand }],
    });
    const runs = () => [...document.querySelectorAll(".tool-run")];

    it("draws the calls once, as running, and calls none of them a problem", () => {
      component = mount(MessageDisplay, {
        target: document.body,
        props: { store: makeConversationStore([brief()]), streamingStore: makeStreamingStore([read, inHand], true) },
      });

      expect(runs()).toHaveLength(1);
      expect(runs()[0].getAttribute("data-state")).toBe("running");
      expect(document.body.textContent).not.toMatch(/problem/i);
      expect(document.body.textContent).toContain("Find the failing test.");
    });

    it("leaves nothing of them on the brief once the reply has come", () => {
      const settled = { ...inHand, status: "success" as const, result: "ok", duration_ms: 20 };
      component = mount(MessageDisplay, {
        target: document.body,
        props: {
          // The page read the brief while the turn ran, and has had its reply since.
          store: makeConversationStore([brief(), makeAssistantMessage("It is test_parse.", [read, settled], null, "completed", "helper-turn")]),
          streamingStore: makeStreamingStore(),
        },
      });

      expect(runs()).toHaveLength(1);
      expect(runs()[0].closest("article")!.getAttribute("aria-label")).toBe("Assistant message");
      expect(runs()[0].getAttribute("data-state")).toBe("done");
      expect(document.body.textContent).not.toMatch(/problem/i);
    });

    it("still shows on the brief the calls of a turn that ended with no reply", () => {
      component = mount(MessageDisplay, {
        target: document.body,
        props: {
          store: makeConversationStore([{ ...brief(), turn_state: "interrupted" }]),
          streamingStore: makeStreamingStore(),
        },
      });

      expect(runs()).toHaveLength(1);
      expect(runs()[0].textContent).toContain("shell");
    });
  });

  it("says that a turn Swage began itself was stopped before a reply, and leaves an account of another's alone", () => {
    const began: MessageView = {
      role: "user", origin: "platform", content: "The login you asked for is now stored.",
      timestamp: "2026-10-05T12:00:01Z", turn_id: "went-on", turn_state: "cancelled",
    };
    const show = (messages: MessageView[]) => {
      component = mount(MessageDisplay, {
        target: document.body,
        props: { store: makeConversationStore(messages), streamingStore: makeStreamingStore() },
      });
      return document.body.textContent!.split("Stopped before a reply.").length - 1;
    };
    expect(show([began])).toBe(1);
    unmount(component!);
    document.body.innerHTML = "";
    const asked = makeRequest({ turn_state: "cancelled", turn_id: "went-on" });
    expect(show([asked, { ...began, content: "The step was stopped." }])).toBe(0);
  });

  it("says what stopped a turn in place of the bare account, and not as a failure", () => {
    const account = "Stopped because this conversation's permissions were changed.";
    component = mount(MessageDisplay, {
      target: document.body,
      props: {
        store: makeConversationStore([makeRequest({ turn_state: "cancelled", failure_message: account })]),
        streamingStore: makeStreamingStore(),
      },
    });

    const notes = [...document.querySelectorAll("article.message .turn-note")];
    expect(notes.map((note) => note.textContent?.trim())).toEqual([account]);
    expect(notes[0].classList.contains("stopped")).toBe(true);
    expect(document.body.textContent).not.toContain("Stopped before a reply.");
    // The account is the turn's own, so no failure is drawn and nothing offers to try again.
    expect(document.querySelector(".turn-error")).toBeNull();
    expect([...document.querySelectorAll("button")].some((button) => button.textContent?.includes("Try again")))
      .toBe(false);
  });

  it("says what stopped a turn after the part of its reply that was written", () => {
    const account = "Stopped because this conversation's permissions were changed.";
    const store = makeConversationStore([
      makeRequest({ content: "Hi", turn_state: "cancelled" }),
      { ...makeAssistantMessage("Partial", undefined, undefined, "cancelled", "turn-1"), failure_message: account },
    ]);

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });

    const note = document.querySelector("article.message .turn-note.stopped");
    expect(note?.textContent?.trim()).toBe(account);
    expect(document.body.textContent).not.toContain("Stopped before the reply was finished.");
    expect(document.querySelector(".turn-error")).toBeNull();
  });

  it("leaves a request whose turn replied without a failure account", () => {
    const store = makeConversationStore([
      makeRequest({ content: "Hi", turn_state: "failed" }),
      makeAssistantMessage("Partial", undefined, undefined, "failed", "turn-1"),
    ]);

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });

    expect(document.body.textContent).not.toContain("The turn failed before a reply.");
    expect(document.body.textContent).toContain("The reply failed before it was finished.");
  });
});

// ---------------------------------------------------------------------------
// Historical tool calls (committed messages)
// ---------------------------------------------------------------------------

describe("historical tool calls from committed messages", () => {
  it("renders persisted rejected approvals as failed beside successful calls", () => {
    const store = makeConversationStore([
      makeAssistantMessage("The request was denied and the turn continued.", [
        makeToolCall({
          call_id: "successful",
          tool: "read_file",
          status: "success",
        }),
        makeToolCall({
          call_id: "rejected",
          tool: "write_file",
          result: "Tool call rejected: reviewer denied access",
          status: "rejected",
        }),
      ]),
    ]);

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });

    // Folded, the run's line names what went wrong.
    const line = document.querySelector<HTMLButtonElement>(".message.assistant .tool-run > button")!;
    expect(line.textContent).toContain("1 did not run: write_file");
    expect(line.getAttribute("aria-label")).toContain("Ran read_file once; 1 did not run: write_file");
    openToolRuns();
    const calls = document.querySelectorAll(".message.assistant .tool-run .tool-call");
    expect(calls).toHaveLength(2);
    expect(calls[0].classList.contains("error")).toBe(false);
    expect(calls[1].classList.contains("error")).toBe(true);
    expect(calls[1].querySelector(".error-icon")?.textContent).toBe("✗");
  });

  it("renders a .tool-call element for each tool call on an assistant message", () => {
    const store = makeConversationStore([
      makeAssistantMessage("Here is the file:", [makeToolCall()]),
    ]);
    const streaming = makeStreamingStore();

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: streaming },
    });

    openToolRuns();
    const toolCalls = document.querySelectorAll(".tool-call");
    expect(toolCalls).toHaveLength(1);
  });

  it("renders multiple tool calls in order", () => {
    const store = makeConversationStore([
      makeAssistantMessage("I ran two tools:", [
        makeToolCall({ call_id: "c1", tool: "read_file" }),
        makeToolCall({ call_id: "c2", tool: "shell" }),
      ]),
    ]);
    const streaming = makeStreamingStore();

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: streaming },
    });

    openToolRuns();
    const toolCalls = document.querySelectorAll(".tool-call");
    expect(toolCalls).toHaveLength(2);
    expect([...toolCalls].map((toolCall) => toolCall.querySelector(".tool-name")?.textContent)).toEqual(["read_file", "shell"]);
  });

  it("renders persisted tool calls before the assistant response", () => {
    const store = makeConversationStore([
      makeAssistantMessage("Here is the result.", [makeToolCall()]),
    ]);

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });

    const assistant = document.querySelector(".message.assistant");
    const toolCalls = assistant?.querySelector(".tool-run");
    const response = assistant?.querySelector(".assistant-content");
    expect(toolCalls).not.toBeNull();
    expect(response).not.toBeNull();
    expect(
      toolCalls!.compareDocumentPosition(response!) &
        Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
  });

  it("folds a run of calls into one line that says what ran and opens to each call", () => {
    const store = makeConversationStore([
      makeAssistantMessage("Read both.", [
        makeToolCall({ call_id: "first", duration_ms: 100 }),
        makeToolCall({ call_id: "second", duration_ms: 200 }),
      ]),
    ]);
    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });
    flushSync();

    const line = document.querySelector<HTMLButtonElement>(".message.assistant .tool-run > button")!;
    expect(line.getAttribute("aria-expanded")).toBe("false");
    expect(line.getAttribute("aria-label")).toBe("Tool calls. Ran read_file twice. Show the calls");
    expect(line.textContent?.replace(/\s+/g, " ")).toContain("Ran read_file twice");
    expect(line.textContent).toContain("300ms");
    expect(document.querySelectorAll(".tool-call")).toHaveLength(0);

    line.click();
    flushSync();
    expect(line.getAttribute("aria-expanded")).toBe("true");
    expect(line.getAttribute("aria-label")).toBe("Tool calls. Ran read_file twice. Hide the calls");
    const panel = document.getElementById(line.getAttribute("aria-controls")!)!;
    expect(panel.querySelectorAll(".tool-call")).toHaveLength(2);

    line.click();
    flushSync();
    expect(document.querySelectorAll(".tool-call")).toHaveLength(0);
  });

  it("opens a session surface beside the current branch, including inherited cards", () => {
    const href = "/conversations/conv-1/surfaces/chart";
    const other = "/conversations/conv-2/surfaces/table";
    const store = makeConversationStore([makeAssistantMessage("Ready", [
      makeToolCall({ result: { view_url: href } }),
      makeToolCall({ call_id: "other", result: { view_url: other } }),
    ])]);
    component = mount(MessageDisplay, {
      target: document.body, props: { store: { ...store, activeThreadId: "alternative" } },
    });
    flushSync();
    expect(Array.from(document.querySelectorAll("a.plate"), link => link.getAttribute("href")))
      .toEqual([href + "?branch=alternative", other]);
  });

  it("stands what a run of calls left to open under the run, named as it now stands", () => {
    const surfaceHref = "/conversations/conv-1/surfaces/surface-1";
    const store = makeConversationStore([
      makeAssistantMessage("The chart is ready.", [
        makeToolCall({ call_id: "draw", tool: "surface_write", summary: "Draw the chart", result: { view_url: surfaceHref } }),
      ]),
    ]);
    component = mount(MessageDisplay, {
      target: document.body,
      props: {
        store,
        streamingStore: makeStreamingStore(),
        surfaces: [{ id: "surface-1", title: "Monthly spending", updated_at: "2026-03-20T10:00:00Z" }],
      },
    });
    flushSync();

    const run = document.querySelector(".message.assistant .tool-run")!;
    const card = document.querySelector<HTMLAnchorElement>(`.message.assistant a[href="${surfaceHref}"]`)!;
    expect(card).not.toBeNull();
    // In view while the run is folded, and outside it.
    expect(run.contains(card)).toBe(false);
    expect(run.compareDocumentPosition(card) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(card.textContent?.replace(/\s+/g, " ").trim()).toBe("Monthly spending Surface");
  });

  it("does not render .tool-call for messages without tool calls", () => {
    const store = makeConversationStore([
      makeAssistantMessage("Plain response, no tools."),
    ]);
    const streaming = makeStreamingStore();

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: streaming },
    });

    expect(document.querySelectorAll(".tool-run")).toHaveLength(0);
    const toolCalls = document.querySelectorAll(".tool-call");
    expect(toolCalls.length).toBe(0);
  });

  it("renders assistant content as plain text when markdown rendering is disabled", () => {
    const store = makeConversationStore([makeAssistantMessage("**not bold**")]);
    const streaming = makeStreamingStore();

    component = mount(MessageDisplay, {
      target: document.body,
      props: {
        store,
        streamingStore: streaming,
        displayPreferences: {
          ...DEFAULT_DISPLAY_PREFERENCES, theme: "system",
          density: "compact",
          message_model_display: "off",
          conversation_rendering: "plain",
        },
      },
    });

    expect(document.querySelector("strong")).toBeNull();
    expect(document.body.textContent).toContain("**not bold**");
  });

  it("shows the message model id when one is reported", () => {
    const store = makeConversationStore([
      makeAssistantMessage("Plain response.", undefined, "gpt-4o"),
    ]);
    const streaming = makeStreamingStore();

    component = mount(MessageDisplay, {
      target: document.body,
      props: {
        store,
        streamingStore: streaming,
        displayPreferences: {
          ...DEFAULT_DISPLAY_PREFERENCES, theme: "system",
          density: "compact",
          message_model_display: "assistant",
          conversation_rendering: "markdown",
        },
      },
    });

    // The chip renders the real model id, not a permanent "Model not reported"
    // placeholder (UI audit f-9: omit the chip when no model is available).
    expect(document.body.textContent).toContain("gpt-4o");
    expect(document.body.textContent).not.toContain("Model not reported");
  });

  it("omits the model chip when the API did not report one", () => {
    const store = makeConversationStore([
      makeAssistantMessage("Plain response."),
    ]);
    const streaming = makeStreamingStore();

    component = mount(MessageDisplay, {
      target: document.body,
      props: {
        store,
        streamingStore: streaming,
        displayPreferences: {
          ...DEFAULT_DISPLAY_PREFERENCES, theme: "system",
          density: "compact",
          message_model_display: "assistant",
          conversation_rendering: "markdown",
        },
      },
    });

    expect(document.body.textContent).not.toContain("Model not reported");
    expect(document.querySelector(".message-model")).toBeNull();
  });

  it("renders tool calls from multiple messages independently", () => {
    const store = makeConversationStore([
      makeAssistantMessage("First turn", [makeToolCall({ call_id: "a" })]),
      makeAssistantMessage("Second turn", [
        makeToolCall({ call_id: "b" }),
        makeToolCall({ call_id: "c" }),
      ]),
    ]);
    const streaming = makeStreamingStore();

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: streaming },
    });

    // One run on each reply, opened apart: 1 + 2 = 3 tool call elements in total.
    const runs = document.querySelectorAll<HTMLButtonElement>(".tool-run > button");
    expect(runs).toHaveLength(2);
    runs[1].click();
    flushSync();
    expect(document.querySelectorAll(".tool-call")).toHaveLength(2);
    expect(runs[0].getAttribute("aria-expanded")).toBe("false");
    openToolRuns();
    const toolCalls = document.querySelectorAll(".tool-call");
    expect(toolCalls).toHaveLength(3);
  });

  it("historical tool calls do not show the pulse/in-progress indicator", () => {
    const store = makeConversationStore([
      makeAssistantMessage("Done", [makeToolCall({ status: "success" })]),
    ]);
    const streaming = makeStreamingStore();

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: streaming },
    });

    // Completed historical calls must not show a pulsing indicator.
    openToolRuns();
    const pulse = document.querySelector(".tool-call .pulse");
    expect(pulse).toBeNull();
  });
});

// ---------------------------------------------------------------------------
// A reply drawn in the order it happened
// ---------------------------------------------------------------------------

describe("a reply drawn in the order it happened", () => {
  const passage = (text: string): MessagePart => ({ type: "text", text });
  const call = (call_id: string, overrides: Partial<ToolCallView> = {}): MessagePart =>
    ({ type: "tool_call", call: makeToolCall({ call_id, ...overrides }) });
  const happened = (): MessagePart[] => [
    passage("Looking at the first file."),
    call("first"),
    call("second"),
    passage("Now the third."),
    call("third"),
    passage("All three read."),
  ];

  // What a reply shows, top to bottom: each passage's text, the tools of
  // each run of calls (opened to show them), and how its turn ended.
  function drawn(reply: Element | null): (string | string[])[] {
    expect(reply).not.toBeNull();
    const body = reply!.querySelector(":scope > .body")!;
    openToolRuns(body);
    const shown: (string | string[])[] = [];
    for (const child of body.children) {
      if (child.matches(".tool-run")) {
        shown.push([...child.querySelectorAll(".run-calls > .tool-call > .tool-header .tool-name")].map((name) => name.textContent ?? ""));
      } else if (child.matches(".message-content")) {
        const passage = child.cloneNode(true) as Element;
        passage.querySelector(".cursor")?.remove();
        shown.push(passage.textContent?.trim() ?? "");
      } else if (child.matches(".turn-note")) {
        shown.push(child.textContent?.trim() ?? "");
      }
    }
    return shown;
  }

  function mountWith(messages: MessageView[], streaming: StreamingStore): void {
    component = mount(MessageDisplay, {
      target: document.body,
      props: { store: makeConversationStore(messages), streamingStore: streaming },
    });
    flushSync();
  }

  it("draws a running reply's passages and calls where each arrived", () => {
    const parts = [
      passage("Looking at the first file."),
      call("first", { tool: "file_read" }),
      call("second", { tool: "file_list", status: null, result: null }),
    ];
    mountWith([], makeStreamingStore([], true, null, "", parts));

    const bubble = document.querySelector(".message.streaming");
    expect(bubble!.querySelector(".run-line")?.textContent?.trim()).toMatch(/^Running file_list/);
    expect(drawn(bubble)).toEqual(["Looking at the first file.", ["file_read", "file_list"]]);
    expect(bubble!.querySelectorAll(".cursor")).toHaveLength(0);
    // Nothing of the running reply is drawn outside its own message.
    expect(document.querySelectorAll(".tool-run")).toHaveLength(1);
    expect(bubble!.querySelector(".tool-run")).not.toBeNull();
  });

  it("draws a recorded reply as it drew the same reply while it ran", () => {
    mountWith([], makeStreamingStore([], true, null, "", happened()));
    const running = drawn(document.querySelector(".message.streaming"));
    unmount(component!);

    mountWith(
      [{ ...makeAssistantMessage("Looking at the first file.Now the third.All three read."), parts: happened() }],
      makeStreamingStore(),
    );
    const recorded = drawn(document.querySelector(".message.assistant:not(.streaming)"));

    expect(recorded).toEqual([
      "Looking at the first file.",
      ["read_file", "read_file"],
      "Now the third.",
      ["read_file"],
      "All three read.",
    ]);
    expect(running).toEqual(recorded);
  });

  it("keeps a finished call's card as tall while it runs as its record makes it", () => {
    // What later turns receive of a result is the record's to say. Its
    // line is held open until then, so nothing below the card moves. The
    // line is read with the run and each call opened, where it is shown.
    const lines = (reply: string) => {
      const message = document.querySelector(reply)!;
      openToolRuns(message);
      for (const header of message.querySelectorAll<HTMLButtonElement>('.tool-header[aria-expanded="false"]')) header.click();
      flushSync();
      return [...message.querySelectorAll(".model-delivery")].map((line) => line.textContent?.trim() ?? "");
    };
    const finished = [passage("Reading."), call("read", { status: "success" })];

    mountWith([], makeStreamingStore([], true, null, "", [
      ...finished, call("running", { status: null, result: null }),
    ]));
    expect(lines(".message.streaming")).toEqual([""]);
    unmount(component!);

    const settled = { ...makeAssistantMessage("Reading."), id: undefined, parts: finished };
    mountWith([settled], makeStreamingStore());
    expect(lines(".message.assistant")).toEqual([""]);
    unmount(component!);

    const recorded = [passage("Reading."), call("read", { status: "success", model_replay_truncated: false })];
    mountWith([{ ...makeAssistantMessage("Reading."), id: "recorded-reply", parts: recorded }], makeStreamingStore());
    expect(lines(".message.assistant")).toEqual(["Later turns are given this result in full."]);
    unmount(component!);

    // A recorded call the record gives no such line is drawn without one.
    mountWith([{ ...makeAssistantMessage("Reading."), id: "recorded-reply", parts: finished }], makeStreamingStore());
    expect(lines(".message.assistant")).toEqual([]);
  });

  it("draws the live reply even before the first non-blank reasoning arrives", () => {
    mountWith([], makeStreamingStore([], true, null, "", [{ type: "reasoning", text: "  \n" }]));
    expect(document.querySelector(".message.streaming .cursor")).not.toBeNull();
    expect(document.querySelector(".tool-run")).toBeNull();
  });

  it("keeps independent folds, reasoning and call details open across settlement and recording", async () => {
    const { writable, fromStore } = await import("svelte/store");
    const messages = writable<MessageView[]>([]);
    const rows = fromStore(messages);
    const base = makeConversationStore([]);
    const store: ConversationStore = {
      ...base,
      get activeConversation() {
        return { ...base.activeConversation!, root_thread_id: "main", messages: rows.current };
      },
      appendAssistantMessage(message) {
        messages.set([{ ...message, role: "assistant" }]);
      },
    };
    const streaming = createStreamingStore({ conversationStore: store });
    component = mount(MessageDisplay, { target: document.body, props: { store, streamingStore: streaming } });
    const send = (event: Parameters<StreamingStore["handleServerEvent"]>[0]) =>
      flushSync(() => streaming.handleServerEvent(event, "conv-1"));
    send({ type: "turn_started", turn_id: "turn", thread_id: "main" });
    send({ type: "reasoning", content: "First thought" });
    send({ type: "token", content: "Reading." });
    send({ type: "reasoning", content: "Second thought" });
    send({ type: "token", content: "Looking." });
    send({ type: "reasoning", content: "Check the file" });
    send({ type: "tool_start", call_id: "read", tool: "file_read", arguments: { path: "notes" } });
    send({ type: "tool_end", call_id: "read", tool: "file_read", result: "notes", status: "success",
      duration_ms: 10, truncated: false });
    const folds = () => [...document.querySelectorAll<HTMLButtonElement>(".run-line")];
    flushSync(() => folds()[0].click());
    flushSync(() => folds()[2].click());
    flushSync(() => document.querySelector<HTMLElement>(".run-calls details summary")!.click());
    flushSync(() => document.querySelector<HTMLButtonElement>(".tool-header")!.click());
    const args = document.querySelector<HTMLDetailsElement>("details.tool-arguments")!;
    args.open = true;
    args.dispatchEvent(new Event("toggle"));
    const check = () => {
      expect(folds().map(button => button.getAttribute("aria-expanded"))).toEqual(["true", "false", "true"]);
      expect(document.querySelector<HTMLDetailsElement>(".run-calls details")?.open).toBe(true);
      expect(document.querySelector<HTMLDetailsElement>("details.tool-arguments")?.open).toBe(true);
    };
    check();
    send({ type: "turn_complete", turn_id: "turn" });
    expect(document.querySelector(".message.streaming")).toBeNull();
    check();
    flushSync(() => messages.update(rows => rows.map(row => ({ ...row, id: "recorded" }))));
    check();
  });

  it("says how a reply's turn ended after its last call", () => {
    mountWith(
      [{
        ...makeAssistantMessage("Reading.", undefined, undefined, "interrupted"),
        parts: [passage("Reading."), call("cut-short", { status: "interrupted" })],
      }],
      makeStreamingStore(),
    );

    const bubble = document.querySelector(".message.assistant");
    expect(drawn(bubble)).toEqual(["Reading.", ["read_file"], "", "Interrupted before the reply was finished."]);
    expect(bubble!.querySelectorAll(".turn-note")).toHaveLength(1);
  });

  it("draws no empty passage for a reply that ended on a call", () => {
    mountWith(
      [{ ...makeAssistantMessage("Reading."), parts: [passage("Reading."), call("last")] }],
      makeStreamingStore(),
    );

    expect(drawn(document.querySelector(".message.assistant"))).toEqual(["Reading.", ["read_file"]]);
  });

  it("draws the calls either side of a passage of white space as one run", () => {
    mountWith(
      [{ ...makeAssistantMessage("\n\nDone."), parts: [call("one"), passage("\n\n"), call("two"), passage("Done.")] }],
      makeStreamingStore(),
    );

    expect(drawn(document.querySelector(".message.assistant"))).toEqual([["read_file", "read_file"], "Done."]);
  });

  it("draws the calls a failed turn left with no passage beside them", () => {
    mountWith([makeAssistantMessage("An earlier reply.")], makeStreamingStore([makeToolCall({ call_id: "kept" })], false));

    const bubble = document.querySelector(".message.streaming");
    expect(drawn(bubble)).toEqual([["read_file"]]);
    expect(bubble!.querySelector(".cursor")).toBeNull();
  });

  it("draws a recorded message that carries no parts as its text", () => {
    mountWith([makeAssistantMessage("Only text.")], makeStreamingStore());

    expect(drawn(document.querySelector(".message.assistant"))).toEqual(["Only text."]);
  });
});

// ---------------------------------------------------------------------------
// Live tool calls (activeToolCalls from streaming store)
// ---------------------------------------------------------------------------

describe("live tool calls from streaming store", () => {
  it("renders a live rejected approval as failed beside a successful call", () => {
    const store = makeConversationStore([]);
    const streaming = makeStreamingStore(
      [
        makeToolCall({
          call_id: "successful",
          tool: "read_file",
          status: "success",
        }),
        makeToolCall({
          call_id: "rejected",
          tool: "write_file",
          result: "Tool call rejected: reviewer denied access",
          status: "rejected",
        }),
      ],
      true,
    );

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: streaming },
    });

    const line = document.querySelector<HTMLButtonElement>(".message.streaming .tool-run > button")!;
    expect(line.textContent).toContain("1 did not run: write_file");
    expect(line.getAttribute("aria-label")).toContain("Ran read_file once; 1 did not run: write_file");
    openToolRuns();
    const calls = document.querySelectorAll(".message.streaming .tool-run .tool-call");
    expect(calls).toHaveLength(2);
    expect(calls[0].classList.contains("error")).toBe(false);
    expect(calls[1].classList.contains("error")).toBe(true);
    expect(calls[1].querySelector(".error-icon")?.textContent).toBe("✗");
  });

  it("renders a .tool-call element for each active tool call", () => {
    const store = makeConversationStore([]);
    const streaming = makeStreamingStore(
      [
        makeToolCall({
          call_id: "live-1",
          result: null,
          status: null,
          duration_ms: null,
        }),
      ],
      true,
    );

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: streaming },
    });

    openToolRuns();
    const toolCalls = document.querySelectorAll(".tool-call");
    expect(toolCalls).toHaveLength(1);
  });

  it("shows the pulse indicator for in-progress live tool calls (no result)", () => {
    const store = makeConversationStore([]);
    const streaming = makeStreamingStore(
      [
        makeToolCall({
          call_id: "live-1",
          result: null,
          status: null,
          duration_ms: null,
        }),
      ],
      true,
    );

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: streaming },
    });

    // An in-progress live tool call must show the pulse indicator.
    openToolRuns();
    const pulse = document.querySelector(".tool-call .pulse");
    expect(pulse).not.toBeNull();
  });

  it("does not show the pulse indicator for completed live tool calls (has result)", () => {
    const store = makeConversationStore([]);
    const streaming = makeStreamingStore(
      [makeToolCall({ call_id: "live-1", status: "success" })],
      true,
    );

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: streaming },
    });

    // A completed live tool call should look identical to a historical one.
    openToolRuns();
    const pulse = document.querySelector(".tool-call .pulse");
    expect(pulse).toBeNull();
  });

  it("renders live provider retry progress", () => {
    const store = makeConversationStore([]);
    const streaming = makeStreamingStore([], true, {
      turn_id: "turn-1",
      attempt: 2,
      max_retries: 3,
      provider: "anthropic",
      wait_ms: 4_000,
      status: "waiting",
    });

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: streaming },
    });

    const progress = document.querySelector<HTMLElement>('.message-display [role="status"]')!;
    expect(progress.textContent?.replace(/\s+/g, " ").trim()).toBe(
      "Waiting 4s before asking anthropic again. Attempt 2 of 3.",
    );
    expect(document.querySelector('[aria-live="polite"]')?.textContent).toBe(
      "Asking the provider again: attempt 2 of 3",
    );
    expect(document.body.textContent).not.toContain("SHELL");
  });
});

// ---------------------------------------------------------------------------
// Branching from a message
// ---------------------------------------------------------------------------

describe("branching from a message", () => {
  let component: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
  });

  it("offers a branch action on every recorded message and none on a pending one", async () => {
    const branchFrom = vi.fn(async () => "branch-1");
    const recorded = { ...makeAssistantMessage("recorded"), id: "msg-9" };
    const pending: MessageView = {
      role: "user",
      content: "not yet recorded",
      timestamp: "2026-03-20T10:59:00Z",
      turn_state: "pending",
    };
    component = mount(MessageDisplay, {
      target: document.body,
      props: {
        store: makeConversationStore([recorded, pending], branchFrom),
        streamingStore: makeStreamingStore(),
      },
    });

    const actions = document.querySelectorAll<HTMLButtonElement>(
      'button[aria-label="Branch from this message"]',
    );
    expect(actions).toHaveLength(1);
    actions[0].click();

    await vi.waitFor(() => expect(branchFrom).toHaveBeenCalledWith("msg-9"));
  });

  it("sends an edited request only after opening the branch", async () => {
    const original: MessageView = {
      id: "original",
      role: "user",
      content: "First draft",
      timestamp: "2026-03-20T10:00:00Z",
      attachments: [{ kind: "image_url", url: "/attachment" }],
    };
    const startTurn = vi.fn();
    let activeThreadId: string | null = null;
    const branchFrom = vi.fn(async () => {
      expect(startTurn).not.toHaveBeenCalled();
      activeThreadId = "edited";
      return activeThreadId;
    });
    const store = makeConversationStore([original], branchFrom);
    component = mount(MessageDisplay, {
      target: document.body,
      props: {
        store: { ...store, get activeThreadId() { return activeThreadId; } },
        streamingStore: { ...makeStreamingStore(), startTurn },
      },
    });

    flushSync();
    [...document.querySelectorAll("button")].find((button) => button.textContent === "Edit message")!.click();
    await vi.waitFor(() => expect(document.activeElement?.getAttribute("aria-label")).toBe("Edit message"));
    const field = document.querySelector<HTMLTextAreaElement>('textarea[aria-label="Edit message"]')!;
    field.value = "Revised question";
    field.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    [...document.querySelectorAll("button")].find((button) => button.textContent === "Send edited message")!.click();

    await vi.waitFor(() => expect(startTurn).toHaveBeenCalledWith(
      "Revised question", undefined, undefined, undefined, original.attachments,
    ));
    expect(branchFrom).toHaveBeenCalledWith("original", true, expect.any(AbortSignal));
    expect(original.content).toBe("First draft");
  });

  it("asks again from the first input of a streamed reply's turn before its row is fetched", async () => {
    const first: MessageView = {
      id: "input-a", role: "user", content: "First rewritten", submitted_content: "First",
      timestamp: "2026-03-20T10:00:00Z", turn_id: "turn",
    };
    const second: MessageView = {
      id: "input-b", role: "user", content: "Second",
      timestamp: "2026-03-20T10:00:01Z", turn_id: "turn",
    };
    const earlierReply = { ...makeAssistantMessage("Partial answer", undefined, undefined, "completed", "turn"), id: "partial" };
    const reply = makeAssistantMessage("Original answer", undefined, undefined, "completed", "turn");
    const branchFrom = vi.fn(async () => "retry");
    const startTurn = vi.fn();
    component = mount(MessageDisplay, {
      target: document.body,
      props: {
        store: { ...makeConversationStore([first, second, earlierReply, reply], branchFrom), activeThreadId: "retry" },
        streamingStore: { ...makeStreamingStore(), startTurn },
      },
    });

    const actions = [...document.querySelectorAll("button")].filter((button) => button.textContent === "Ask again");
    expect(actions).toHaveLength(1);
    actions[0].click();

    await vi.waitFor(() => expect(startTurn).toHaveBeenCalledWith("First\n\nSecond"));
    expect(branchFrom).toHaveBeenCalledWith("input-a", true);
    expect(reply.content).toBe("Original answer");
  });

  it("labels a message by who wrote it, never by the role that carried it", () => {
    // A schedule's brief rides the user role to the model, so the model
    // treats it as the task; the person must still see it was not theirs.
    const brief: MessageView = {
      id: "msg-brief",
      role: "user",
      origin: "schedule",
      content: "Summarise the **inbox**.",
      timestamp: "2026-03-20T11:00:00Z",
      turn_state: "pending",
    };
    const typed: MessageView = {
      role: "user",
      content: "Thanks",
      timestamp: "2026-03-20T11:00:01Z",
      turn_state: "pending",
    };
    component = mount(MessageDisplay, {
      target: document.body,
      props: {
        store: makeConversationStore([brief, typed]),
        streamingStore: makeStreamingStore(),
      },
    });

    const labels = Array.from(document.querySelectorAll(".role-label")).map(
      (label) => label.textContent?.trim(),
    );
    expect(labels).toEqual(["Schedule", "You"]);

    const briefElement = document.querySelector(
      '[aria-label="Schedule message"]',
    );
    expect(briefElement).not.toBeNull();
    // Not the person's words: it sits on the assistant's side, and renders
    // as the platform wrote it (markdown), not as typed plain text.
    expect(briefElement!.classList.contains("user")).toBe(false);
    expect(briefElement!.querySelector("strong")?.textContent).toBe("inbox");
    expect(
      document.querySelector('[aria-label="Your message"]'),
    ).not.toBeNull();
  });

  it("shows messages held for the next turn after the recorded ones, labelled as queued", () => {
    const store = makeConversationStore([makeAssistantMessage("so far")]);
    const detail = store.activeConversation!;
    detail.queued = [
      {
        id: "q-1",
        origin: "user",
        content: "and one more thing",
        thread_id: "root-1",
        queued_at: "2026-03-20T11:05:00Z",
      },
    ];
    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });

    const held = document.querySelector('[aria-label="Queued message"]');
    expect(held).not.toBeNull();
    expect(held!.querySelector(".role-label")?.textContent?.trim()).toBe("You");
    expect(held!.querySelector(".margin-note")?.textContent?.trim()).toBe(
      "held for the next turn",
    );
    // After the recorded ones.
    expect(
      document.querySelector('[aria-label="Assistant message"]')!.compareDocumentPosition(held!) &
        Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    expect(held!.textContent).toContain("and one more thing");
    // Not a recorded message: nothing to branch from.
    expect(
      held!.querySelector('button[aria-label="Branch from this message"]'),
    ).toBeNull();
  });

  const heldInput = (id: string, content: string) => ({
    id, content, origin: "user" as const, thread_id: "root-1", queued_at: "2026-03-20T11:05:00Z",
  });

  it.each([
    [["and one more thing"], "This message has not been sent. Your next message sends it too."],
    [["one", "two"], "These 2 messages have not been sent. Your next message sends them too."],
  ])("says what sends the messages %j that a Stop left held", (contents, words) => {
    vi.useFakeTimers();
    onTestFinished(() => { vi.useRealTimers(); });
    const store = makeConversationStore([makeAssistantMessage("so far")]);
    store.activeConversation!.queued = contents.map((content, index) => heldInput(`q-${index}`, content));
    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });
    flushSync();
    // A turn that hands on to its queue leaves the same picture for a moment.
    expect(document.body.textContent).not.toContain("not been sent");

    vi.advanceTimersByTime(1000);
    flushSync();
    expect(document.querySelector(".waiting-note")?.textContent?.trim()).toBe(words);
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
    onTestFinished(() => { vi.unstubAllGlobals(); });
    for (const row of document.querySelectorAll('[aria-label="Queued message"]')) {
      [...row.querySelectorAll("button")].find(button => button.textContent === "Copy message")!.click();
    }
    expect(writeText.mock.calls).toEqual(contents.map(text => [text]));
  });

  it("leaves the held messages without that note while a turn runs ahead of them", () => {
    vi.useFakeTimers();
    onTestFinished(() => { vi.useRealTimers(); });
    const store = makeConversationStore([makeAssistantMessage("so far")]);
    store.activeConversation!.queued = [heldInput("q-1", "and one more thing")];
    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore([], true) },
    });
    flushSync();
    vi.advanceTimersByTime(5000);
    flushSync();
    expect(document.body.textContent).toContain("and one more thing");
    expect(document.body.textContent).not.toContain("not been sent");
  });

  it("offers no branch action when the store cannot branch", () => {
    const recorded = { ...makeAssistantMessage("recorded"), id: "msg-9" };
    component = mount(MessageDisplay, {
      target: document.body,
      props: {
        store: makeConversationStore([recorded]),
        streamingStore: makeStreamingStore(),
      },
    });

    expect(
      document.querySelector('button[aria-label="Branch from this message"]'),
    ).toBeNull();
  });
});

describe("assistant message width", { timeout: 15_000 }, () => {
  it.each([false, true])("caps plain reply prose while streaming=%s", (live) => {
    const text = "A long plain reply. ".repeat(100);
    component = mount(MessageDisplay, {
      target: document.body,
      props: {
        store: makeConversationStore(live ? [] : [makeAssistantMessage(text)]),
        streamingStore: makeStreamingStore([], live, null, live ? text : ""),
        displayPreferences: {
          ...DEFAULT_DISPLAY_PREFERENCES, theme: "system", density: "compact", message_model_display: "off",
          conversation_rendering: "plain",
        },
      },
    });
    applyComponentStyles();
    const body = document.querySelector<HTMLElement>(".plain-body")!;
    expect(body.textContent).toBe(text);
    expect(getComputedStyle(body).maxWidth).toBe("46rem");
    expect(getComputedStyle(body).whiteSpace).toBe("pre-wrap");
  });

  const wideReply = [
    "Here is the comparison.",
    "",
    "| Merchant | Category | Amount | Date | Status |",
    "| --- | --- | --- | --- | --- |",
    "| Northwind Traders | Office supplies | 1,250.00 | 2026-09-14 | Reconciled |",
    "",
    "```",
    `const line = "${"a".repeat(240)}";`,
    "```",
  ].join("\n");

  function mountMessages(messages: MessageView[]) {
    component = mount(MessageDisplay, {
      target: document.body,
      props: { store: makeConversationStore(messages), streamingStore: makeStreamingStore() },
    });
    applyComponentStyles();
  }

  it("lets an assistant reply span the column while its prose keeps the line-length cap", () => {
    mountMessages([makeAssistantMessage(wideReply)]);
    const reply = document.querySelector<HTMLElement>('[aria-label="Assistant message"]')!;
    const style = (selector: string) => getComputedStyle(reply.querySelector(selector)!);

    expect(style(".message-content").maxWidth).toBe("none");
    expect(style("p").maxWidth).toBe("46rem");
    expect(style("table").maxWidth).toBe("100%");
    expect(style("pre").maxWidth).toBe("none");
  });

  it("scrolls a wide assistant table inside itself rather than breaking cell words", () => {
    mountMessages([makeAssistantMessage(wideReply)]);
    const reply = document.querySelector<HTMLElement>('[aria-label="Assistant message"]')!;
    const table = getComputedStyle(reply.querySelector("table")!);
    const cell = getComputedStyle(reply.querySelector("td")!);

    expect(table.display).toBe("block");
    expect(table.overflowX).toBe("auto");
    expect(table.width).toBe("max-content");
    expect(cell.wordBreak).toBe("normal");
  });
});

describe("authorship of platform-written messages", () => {
  function makeUserRoleMessage(
    origin: MessageView["origin"],
    content: string,
  ): MessageView {
    _msgSeq += 1;
    return {
      id: `m-${_msgSeq}`,
      role: "user",
      origin,
      content,
      timestamp: `2026-03-20T10:00:${String(_msgSeq).padStart(2, "0")}Z`,
      turn_state: "completed",
    };
  }

  it("labels delegation and schedule messages by origin and only the typed prompt as You", () => {
    const store = makeConversationStore([
      makeUserRoleMessage(
        "delegation",
        "Delegated Task\n\nSummarise the report",
      ),
      makeUserRoleMessage(
        "delegation",
        "Delegated agent researcher completed: done",
      ),
      makeUserRoleMessage(
        "schedule",
        "Check the queue.\n\nPrevious run outcome: ok",
      ),
      makeUserRoleMessage("user", "What did the researcher find?"),
    ]);

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });

    const labels = [
      ...document.body.querySelectorAll(".message .role-label"),
    ].map((label) => label.textContent?.trim());
    expect(labels).toEqual(["Delegation", "Delegation", "Schedule", "You"]);
    expect(
      document.body.querySelectorAll('[aria-label="Your message"]'),
    ).toHaveLength(1);
    expect(document.body.querySelectorAll(".message.platform")).toHaveLength(3);
  });

  it("keeps a continued helper's tasks, inherited context and restart separate from results", () => {
    const brief = (content: string, turn_id: string) => ({
      ...makeUserRoleMessage("delegation", content), turn_id,
    });
    const store = makeConversationStore([
      brief("Inherited background", "one"),
      brief("Measure the sample", "one"),
      { ...makeUserRoleMessage("assistant", "32 mm"), role: "assistant", turn_id: "one" },
      brief("Check the clearance", "two"),
      brief("More context", "two"),
      brief("Continue after the restart", "three"),
      { ...brief("Nested helper reported back", "three"), helper_result: "during_turn" },
    ]);
    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });
    expect(document.body.textContent).toContain("Check the clearance");
    const notes = document.body.querySelectorAll(".waiting-note");
    expect(notes).toHaveLength(1);
    expect(notes[0].closest(".message")?.textContent).toContain("Nested helper reported back");
  });

  it("shows when a helper result arrived mid-turn versus started a new turn by itself", () => {
    const store = makeConversationStore([
      {
        ...makeUserRoleMessage("user", "Run two helpers"),
        turn_id: "turn-1",
      },
      {
        ...makeUserRoleMessage("delegation", "Delegated agent scout completed:\nFirst result"),
        helper_result: "during_turn",
        turn_id: "turn-1",
      },
      {
        id: "a-1",
        role: "assistant",
        origin: "assistant",
        turn_id: "turn-1",
        content: "Handled the first result.",
        timestamp: "2026-03-20T10:01:00Z",
        turn_state: "completed",
      },
      {
        ...makeUserRoleMessage("delegation", "Delegated agent reviewer completed:\nSecond result"),
        helper_result: "started_turn",
        turn_id: "turn-2",
      },
      {
        id: "a-2",
        role: "assistant",
        origin: "assistant",
        turn_id: "turn-2",
        content: "Picked up the second result automatically.",
        timestamp: "2026-03-20T10:02:00Z",
        turn_state: "completed",
      },
    ]);

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });

    const notes = [...document.body.querySelectorAll(".waiting-note")].map((node) =>
      node.textContent?.trim(),
    );
    expect(notes).toEqual([
      "Arrived while this turn was running.",
      "Started a new turn from this helper’s result.",
    ]);
  });

  it("says of a helper's result only that it was sent, where the program tells no more", () => {
    const store = makeConversationStore([
      { ...makeUserRoleMessage("user", "Run a helper"), turn_id: "turn-1" },
      {
        ...makeUserRoleMessage("delegation", "Delegated agent scout completed:\nFound it"),
        helper_result: "during_turn",
        turn_id: "turn-1",
        steering_sent_to: "Antigravity",
      },
    ]);

    component = mount(MessageDisplay, {
      target: document.body,
      props: { store, streamingStore: makeStreamingStore() },
    });

    const note = document.body.querySelector(".waiting-note")?.textContent;
    expect(note).toContain("Sent to Antigravity");
    expect(note).toContain("doesn’t confirm whether the model read this result");
  });
});


describe("message link navigation", () => {
  afterEach(() => { document.body.replaceChildren(); });

  const childId = "18315217-1234-4567-89ab-0123456789ab";

  const surface = "/conversations/conv-1/surfaces/chart";

  it.each(["recorded", "streaming"])("keeps the branch on %s Markdown surface links", (phase) => {
    const onNavigate = vi.fn();
    const text = `[Chart](${surface}) and [absolute](${window.location.origin}${surface}?tab=plot#legend)`;
    const live = phase === "streaming";
    const store = makeConversationStore(live ? [] : [makeAssistantMessage(text)]);
    const streamingStore = makeStreamingStore([], live, null, text);
    const component = mount(MessageDisplay, {
      target: document.body,
      props: {
        store: { ...store, activeThreadId: "alternative" },
        streamingStore: live ? { ...streamingStore, streamFor: () => ({
          ...streamingStore, threadId: "alternative", stopRequested: false, waitingSends: [], refusedSends: [],
          awaitingConnection: new Set<string>(), unansweredRequest: null,
        }) } : undefined,
        onNavigate,
      },
    });
    onTestFinished(() => unmount(component));
    flushSync();
    const links = document.querySelectorAll<HTMLAnchorElement>(".markdown-body a");
    expect(Array.from(links, link => link.getAttribute("href"))).toEqual([
      surface + "?branch=alternative", surface + "?tab=plot&branch=alternative#legend",
    ]);
    links[0].click();
    expect(onNavigate).toHaveBeenCalledExactlyOnceWith(surface + "?branch=alternative");
    document.addEventListener("click", event => event.preventDefault(), { once: true });
    links[0].dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, ctrlKey: true }));
    expect(onNavigate).toHaveBeenCalledTimes(1);
  });

  it.each([
    ["names a main thread chosen by hand", "/conversations/conv-1?branch=main", "?branch=main"],
    ["names no thread on a main thread nobody chose", "/conversations/conv-1", ""],
    ["names no thread from another conversation's address", "/conversations/conv-2?branch=main", ""],
  ])("%s on surface links", (_, address, expected) => {
    const store = makeConversationStore([makeAssistantMessage(`[Chart](${surface})`, [
      makeToolCall({ result: { view_url: surface } }),
    ])]);
    const component = mount(MessageDisplay, {
      target: document.body, props: { store, route: parseRoute(address) },
    });
    onTestFinished(() => unmount(component));
    flushSync();
    expect(Array.from(document.querySelectorAll(".markdown-body a, a.plate"), a => a.getAttribute("href")))
      .toEqual([surface + expected, surface + expected]);
  });

  it("gives a surface link the address the router gives that surface and thread", () => {
    // An id the router escapes, so an address written here by hand would differ.
    const store = makeConversationStore([makeAssistantMessage("[Chart](/conversations/conv-1/surfaces/chart+1?tab=plot#legend)")]);
    const component = mount(MessageDisplay, {
      target: document.body, props: { store: { ...store, activeThreadId: "alternative" } },
    });
    onTestFinished(() => unmount(component));
    flushSync();
    expect(document.querySelector(".markdown-body a")?.getAttribute("href")).toBe(
      conversationThreadPath("conv-1", "alternative", "chart+1", { query: "?tab=plot", fragment: "#legend" }),
    );
  });

  it("leaves explicit destinations, other sessions, external sites and malformed links alone", () => {
    const addresses = [
      surface + "?branch=elsewhere", "/conversations/conv-2/surfaces/chart",
      "https://elsewhere.example" + surface, "/conversations/conv-1/surfaces/%ZZ",
      "/conversations/conv-1", "#here",
    ];
    const text = addresses.map(href => `[link](${href})`).join(" ");
    const store = makeConversationStore([makeAssistantMessage(text)]);
    const component = mount(MessageDisplay, {
      target: document.body, props: { store: { ...store, activeThreadId: "alternative" } },
    });
    onTestFinished(() => unmount(component));
    flushSync();
    expect(Array.from(document.querySelectorAll(".markdown-body a"), a => a.getAttribute("href"))).toEqual(addresses);
  });

  it("keeps the branch in expanded tool results including nested calls", () => {
    const store = makeConversationStore([makeAssistantMessage("Ready", [
      makeToolCall({ result: { view_url: surface }, sub_calls: [
        makeToolCall({ call_id: "child", result: { view_url: surface + "?tab=plot" } }),
      ] }),
    ])]);
    const component = mount(MessageDisplay, {
      target: document.body, props: { store: { ...store, activeThreadId: "alternative" } },
    });
    onTestFinished(() => unmount(component));
    flushSync();
    openToolRuns();
    document.querySelectorAll<HTMLButtonElement>(".tool-header").forEach(button => button.click());
    flushSync();
    const expected = [surface + "?branch=alternative", surface + "?tab=plot&branch=alternative"];
    for (const selector of ["a.result-link", "a.plate"]) {
      expect(Array.from(document.querySelectorAll(selector), link => link.getAttribute("href"))).toEqual(expected);
    }
  });

  it.each([
    `/sessions/${childId}`,
    `swage://session/${childId}`,
    `/sessions/${childId}?view=reply`,
    `swage://session/${childId}?view=reply`,
    `${window.location.origin}/sessions/${childId}?view=reply`,
  ])(
    "opens a child conversation from a reply: %s", (href) => {
      const onNavigate = vi.fn();
      const component = mount(MessageDisplay, {
        target: document.body,
        props: { store: makeConversationStore([makeAssistantMessage(`[Open child session](${href})`)]), onNavigate },
      });
      onTestFinished(() => unmount(component));
      flushSync();
      const link = document.querySelector<HTMLAnchorElement>(".markdown-body a")!;
      const expectedPath = `/conversations/${childId}${new URL(href, window.location.origin).search}`;
      expect(link.getAttribute("href")).toBe(expectedPath);
      const click = new MouseEvent("click", { bubbles: true, cancelable: true, button: 0 });
      let intercepted: boolean | undefined;
      // Observe the handler before suppressing jsdom's unsupported navigation.
      document.addEventListener("click", (event) => {
        intercepted = event.defaultPrevented;
        event.preventDefault();
      }, { once: true });
      link.dispatchEvent(click);
      expect(onNavigate).toHaveBeenCalledExactlyOnceWith(expectedPath);
      expect(intercepted).toBe(true);
    },
  );

  it.each([
    "swage://settings/providers",
    "swage://session/not-a-conversation-id",
    `swage://session/${childId}/extra`,
    `swage://session/${childId}#extra`,
    ` swage://session/${childId}`,
    `swage://session/${childId} `,
    `swage://session/${childId}\n`,
  ])("strips an unsupported swage href: %s", (href) => {
    const component = mount(MessageDisplay, {
      target: document.body,
      props: { store: makeConversationStore([makeAssistantMessage(`<a href="${href}">link</a>`)]) },
    });
    onTestFinished(() => unmount(component));
    flushSync();
    expect(document.querySelector(".markdown-body a")!.hasAttribute("href")).toBe(false);
  });

  it("keeps external and javascript links out of app navigation", () => {
    const onNavigate = vi.fn();
    const component = mount(MessageDisplay, {
      target: document.body,
      props: {
        store: makeConversationStore([makeAssistantMessage(
          '<a href="https://elsewhere.example/page">external</a> <a href="javascript:alert(1)">unsafe</a>',
        )]),
        onNavigate,
      },
    });
    onTestFinished(() => unmount(component));
    flushSync();
    const links = document.querySelectorAll<HTMLAnchorElement>(".markdown-body a");
    expect(links[0].getAttribute("href")).toBe("https://elsewhere.example/page");
    expect(links[1].hasAttribute("href")).toBe(false);
    for (const link of links) {
      document.addEventListener("click", (event) => event.preventDefault(), { once: true });
      link.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, button: 0 }));
    }
    expect(onNavigate).not.toHaveBeenCalled();
  });

  it.each(["/settings/memory?scope=general&reference=general%2Fprofile", `${window.location.origin}/settings/memory?scope=general&reference=general%2Fprofile`])("routes a memory notice inside the app: %s", (href) => {
    const onNavigate = vi.fn();
    const component = mount(MessageDisplay, {
      target: document.body,
      props: {
        store: makeConversationStore([makeAssistantMessage(`Memory updated from this conversation: [page](${href})`)]),
        onNavigate,
      },
    });
    onTestFinished(() => unmount(component));
    flushSync();
    const location = window.location.href;
    const link = document.querySelector<HTMLAnchorElement>(".markdown-body a")!;
    const click = new MouseEvent("click", { bubbles: true, cancelable: true, button: 0 });
    link.dispatchEvent(click);
    expect(onNavigate).toHaveBeenCalledExactlyOnceWith("/settings/memory?scope=general&reference=general%2Fprofile");
    expect(click.defaultPrevented).toBe(true);
    expect(window.location.href).toBe(location);
  });

  it.each([
    { href: "https://elsewhere.example/page", ctrlKey: false },
    { href: `https://elsewhere.example/sessions/${childId}`, ctrlKey: false },
    { href: `/sessions/${childId}#details`, ctrlKey: false },
    { href: `/sessions/${childId}?view=reply`, ctrlKey: true },
    { href: `swage://session/${childId}`, ctrlKey: true },
    { href: "/settings/memory", ctrlKey: true },
    { href: "/api/memory/pages", ctrlKey: false },
  ])("leaves ordinary browser navigation intact: $href ($ctrlKey)", ({ href, ctrlKey }) => {
    const onNavigate = vi.fn();
    const component = mount(MessageDisplay, {
      target: document.body,
      props: { store: makeConversationStore([makeAssistantMessage(`[page](${href})`)]), onNavigate },
    });
    onTestFinished(() => unmount(component));
    flushSync();
    const link = document.querySelector<HTMLAnchorElement>(".markdown-body a")!;
    if (href.includes("#") || href.startsWith("https://elsewhere.example")) {
      expect(link.getAttribute("href")).toBe(href);
    }
    const click = new MouseEvent("click", { bubbles: true, cancelable: true, button: 0, ctrlKey });
    let intercepted: boolean | undefined;
    // Observe the component's decision, then suppress jsdom's unsupported document navigation.
    document.addEventListener("click", (event) => { intercepted = event.defaultPrevented; event.preventDefault(); }, { once: true });
    link.dispatchEvent(click);
    expect(onNavigate).not.toHaveBeenCalled();
    expect(intercepted).toBe(false);
  });
});

describe("restarts and interruptions", () => {
  it("does not show Provider settings on an interrupted turn or duplicate a live shutdown box", () => {
    const streaming = makeStreamingStore();
    Object.defineProperty(streaming, "turnError", {
      get: () => ({ code: "gateway_shutdown", message: "the gateway is restarting" }),
    });
    const interrupted: MessageView = {
      id: "msg-1",
      role: "user",
      origin: "user",
      content: "Restart please",
      timestamp: "2026-12-26T00:00:00Z",
      turn_id: "turn-1",
      turn_state: "interrupted",
      failure_message: "The gateway shut down while the turn was running.",
    };
    const component = mount(MessageDisplay, {
      target: document.body,
      props: { store: makeConversationStore([interrupted]), streamingStore: streaming },
    });
    onTestFinished(() => unmount(component));
    flushSync();

    const boxes = document.querySelectorAll(".turn-error");
    expect(boxes).toHaveLength(1);
    expect(boxes[0].textContent).toContain("The gateway shut down while the turn was running.");
    expect(boxes[0].textContent).not.toContain("the gateway is restarting");
    expect(boxes[0].querySelector("a")).toBeNull();
  });

  it("shows a completed agent-requested restart line without fault or Provider settings", () => {
    const streaming = makeStreamingStore();
    Object.defineProperty(streaming, "turnError", {
      get: () => ({ code: "gateway_shutdown", message: "the gateway is restarting" }),
    });
    const request: MessageView = {
      id: "msg-1",
      role: "user",
      origin: "user",
      content: "Please restart Swage.",
      timestamp: "2026-12-26T00:00:00Z",
      turn_id: "turn-1",
      turn_state: "completed",
    };
    const restarted: MessageView = {
      id: "msg-2",
      role: "assistant",
      origin: "platform",
      content: "Swage restarted and is running.",
      timestamp: "2026-12-26T00:00:02Z",
      turn_id: "turn-1",
      turn_state: "completed",
    };
    const component = mount(MessageDisplay, {
      target: document.body,
      props: { store: makeConversationStore([request, restarted]), streamingStore: streaming },
    });
    onTestFinished(() => unmount(component));
    flushSync();

    expect(document.querySelector(".turn-error")).toBeNull();
    expect(document.body.textContent).not.toContain("Interrupted before a reply");
    expect(document.body.textContent).not.toContain("Provider settings");
    expect(document.body.textContent).toContain("Swage restarted and is running.");
  });

  it("preserves retry_of when clicking Send again on an unconfirmed retry", () => {
    const clearUnconfirmedSend = vi.fn(() => true);
    const startTurn = vi.fn();
    const streaming = {
      ...makeStreamingStore(),
      startTurn,
      clearUnconfirmedSend,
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
        waitingSends: [{
          client_id: "unconfirmed-retry",
          content: "Retry my request",
          retry_of: "failed-turn-42",
          thread_id: null,
          timestamp: "2026-12-26T00:00:00Z",
          unconfirmed: "This message did not arrive: Swage has no record of it.",
        }],
        refusedSends: [],
        awaitingConnection: new Set<string>(),
        unansweredRequest: null,
      }),
    };
    const component = mount(MessageDisplay, {
      target: document.body,
      props: { store: makeConversationStore([]), streamingStore: streaming },
    });
    onTestFinished(() => unmount(component));
    flushSync();

    const sendAgain = Array.from(document.querySelectorAll<HTMLButtonElement>("button"))
      .find((b) => b.textContent?.trim() === "Send again");
    expect(sendAgain).toBeDefined();
    flushSync(() => sendAgain!.click());
    expect(startTurn).toHaveBeenCalledExactlyOnceWith(
      { content: "Retry my request", retry_of: "failed-turn-42" },
      undefined, undefined, undefined, undefined, { replaces: "unconfirmed-retry" },
    );
    expect(clearUnconfirmedSend).not.toHaveBeenCalled();
  });
});

it("copies each message as written, including a partial reply, without tool or reasoning text", async () => {
  const writeText = vi.fn().mockResolvedValue(undefined);
  vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
  onTestFinished(() => { vi.unstubAllGlobals(); });
  const store = makeConversationStore([
    { role: "user", content: "My question\n", timestamp: "2026-03-20T09:00:00Z" },
    makeAssistantMessage("**Answer**", [makeToolCall()]),
  ]);
  const streamingStore = makeStreamingStore([], true, null, "Part", [
    { type: "reasoning", text: "Thinking" }, { type: "text", text: "Part" },
  ]);
  component = mount(MessageDisplay, { target: document.body, props: { store, streamingStore } });
  flushSync();
  const buttons = [...document.querySelectorAll("button")].filter(b => b.textContent === "Copy message");
  expect(buttons).toHaveLength(3);
  for (const button of buttons) button.click();
  await vi.waitFor(() => expect(document.body.textContent).toContain("Copied"));
  expect(writeText.mock.calls).toEqual([["My question\n"], ["**Answer**"], ["Part"]]);

  writeText.mockRejectedValueOnce(new Error("Permission denied"));
  buttons[0].click();
  await vi.waitFor(() => expect(buttons[0].parentElement?.textContent).toContain("Could not copy"));
});
