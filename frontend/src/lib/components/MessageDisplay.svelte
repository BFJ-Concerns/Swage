<!--
  Message history display — renders the active conversation's messages.
  Handles markdown rendering, syntax highlighting, auto-scroll, and streaming.
-->
<script module lang="ts">
  import { marked, Tokenizer } from "marked";
  import DOMPurify from "dompurify";
  import { conversationPath, messageAnchor, parseRoute } from "../router";
  import type { MessageAttachment } from "../protocol/MessageAttachment";

  import { markedHighlight } from "marked-highlight";
  import hljs from "highlight.js/lib/core";
  import bash from "highlight.js/lib/languages/bash";
  import css from "highlight.js/lib/languages/css";
  import diff from "highlight.js/lib/languages/diff";
  import javascript from "highlight.js/lib/languages/javascript";
  import json from "highlight.js/lib/languages/json";
  import markdown from "highlight.js/lib/languages/markdown";
  import ini from "highlight.js/lib/languages/ini";
  import plaintext from "highlight.js/lib/languages/plaintext";
  import python from "highlight.js/lib/languages/python";
  import rust from "highlight.js/lib/languages/rust";
  import sql from "highlight.js/lib/languages/sql";
  import typescript from "highlight.js/lib/languages/typescript";
  import xml from "highlight.js/lib/languages/xml";
  import yaml from "highlight.js/lib/languages/yaml";

  const childSessionAddress = /^(?:swage:\/\/session|\/sessions)\/([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})$/;
  // Canonicalise child-session addresses before DOMPurify checks the URI.
  // This instance owns the hook so other rendered surfaces are unaffected.
  const markdownSanitiser = DOMPurify();
  markdownSanitiser.addHook("uponSanitizeAttribute", (node, attribute) => {
    if (node.nodeName !== "A" || attribute.attrName !== "href" ||
        node.getAttribute("href") !== attribute.attrValue) return;
    let url: URL;
    try {
      url = new URL(attribute.attrValue, window.location.href);
    } catch {
      return;
    }
    // Fragments keep browser scrolling, including on child-session paths.
    if (url.href.includes("#")) return;
    const childAddress = url.protocol === "swage:"
      ? attribute.attrValue.split("?")[0]
      : url.origin === window.location.origin ? url.pathname : "";
    const childId = childSessionAddress.exec(childAddress)?.[1];
    if (childId) attribute.attrValue = conversationPath(childId) + url.search;
  });

  // ---- Markdown configuration -----------------------------------------------
  // Module-level setup: runs once when this module is first imported.
  // highlight.js provides syntax colouring for fenced code blocks.
  // Register only the languages we actually expect to render in Swage output
  // so the conversation surface does not ship every lexer highlight.js offers.

  hljs.registerLanguage("bash", bash);
  hljs.registerLanguage("sh", bash);
  hljs.registerLanguage("shell", bash);
  hljs.registerLanguage("css", css);
  hljs.registerLanguage("diff", diff);
  hljs.registerLanguage("javascript", javascript);
  hljs.registerLanguage("js", javascript);
  hljs.registerLanguage("json", json);
  hljs.registerLanguage("ini", ini);
  hljs.registerLanguage("markdown", markdown);
  hljs.registerLanguage("md", markdown);
  hljs.registerLanguage("plaintext", plaintext);
  hljs.registerLanguage("text", plaintext);
  hljs.registerLanguage("txt", plaintext);
  hljs.registerLanguage("python", python);
  hljs.registerLanguage("py", python);
  hljs.registerLanguage("rust", rust);
  hljs.registerLanguage("rs", rust);
  hljs.registerLanguage("sql", sql);
  hljs.registerLanguage("toml", ini);
  hljs.registerLanguage("typescript", typescript);
  hljs.registerLanguage("ts", typescript);
  hljs.registerLanguage("html", xml);
  hljs.registerLanguage("xml", xml);
  hljs.registerLanguage("yaml", yaml);
  hljs.registerLanguage("yml", yaml);

  marked.use(
    {
      tokenizer: {
        emStrong(src, maskedSrc, prevChar) {
          const token = Tokenizer.prototype.emStrong.call(this, src, maskedSrc, prevChar);
          // Underscore-delimited punctuation is a fill-in blank in assistant
          // templates; keep its delimiters instead of emphasising the punctuation.
          if (token?.raw.startsWith("_") && /^[\p{P}\p{S}]+$/u.test(token.text)) {
            return undefined;
          }
          return token;
        },
      },
    },
    markedHighlight({
      langPrefix: "hljs language-",
      highlight(code, lang) {
        // Fall back to plain text if the language isn't registered in hljs.
        const language = hljs.getLanguage(lang) ? lang : "plaintext";
        return hljs.highlight(code, { language }).value;
      },
    }),
  );
</script>

<script lang="ts">
  import { tick } from "svelte";
  import { on } from "svelte/events";

  import type { ConversationStore } from "../stores/conversations";
  import type { StreamingStore } from "../stores/streaming";
  import { authorLabel, isPersonsMessage } from "../message-authorship";
  import {
    DEFAULT_DISPLAY_PREFERENCES,
    type DisplayPreferences,
  } from "../display-preferences";
  import type { MessageView, ToolCallView } from "../types";
  import ToolCallDisplay from "./ToolCallDisplay.svelte";
  import ReplyControls from "./ReplyControls.svelte";
  import { listReplyControls, type AvailableReplyControl } from "../api/plugins";
  import type { StartedReply } from "../protocol/StartedReply";
  import TurnContextInspectorTrigger from "./TurnContextInspectorTrigger.svelte";

  /**
   * Build a display tree from a flat tool_calls list returned by the API.
   *
   * The API returns all tool calls in insertion order with parent_call_id set on
   * sub-tool calls. This function groups sub-calls under their parent so
   * ToolCallDisplay can render them recursively.
   */
  // A call id can recur within a turn, so a sub-call joins the latest call
  // of its parent's id listed before it, else the first listed after it.
  function buildToolCallTree(calls: ToolCallView[]): ToolCallView[] {
    const enclosing = (index: number): number => {
      const parent = calls[index].parent_call_id;
      let before = -1;
      for (let other = index - 1; other >= 0; other--) {
        if (!calls[other].parent_call_id && calls[other].call_id === parent) { before = other; break; }
      }
      return before >= 0 ? before : calls.findIndex((call, other) =>
        other > index && !call.parent_call_id && call.call_id === parent);
    };
    const subs = new Map<number, ToolCallView[]>();
    calls.forEach((call, index) => {
      if (!call.parent_call_id) return;
      const owner = enclosing(index);
      if (owner >= 0) subs.set(owner, [...(subs.get(owner) ?? []), call]);
    });
    return calls.flatMap((call, index) => {
      if (call.parent_call_id) return [];
      const nested = subs.get(index);
      return [nested ? { ...call, sub_calls: nested } : call];
    });
  }

  function renderMarkdown(content: string): string {
    // marked.parse is synchronous when no async extensions are loaded.
    // DOMPurify sanitises the output to prevent XSS via crafted tool results
    // or prompt injection carrying malicious HTML/script payloads.
    const raw = marked.parse(content) as string;
    return markdownSanitiser.sanitize(raw);
  }

  // ---- Props ----------------------------------------------------------------

  interface Props {
    /** Injected by App.svelte once all stores are wired. */
    store?: ConversationStore;
    /** Injected by App.svelte — provides streaming state. */
    streamingStore?: StreamingStore;
    displayPreferences?: DisplayPreferences;
    threadAbandoned?: boolean;
    onNavigate?: (path: string) => void;
    sendBlockedReason?: () => string | null | undefined;
    refreshSendModels?: () => Promise<void>;
    sendRequest?: (content: string, attachments?: MessageAttachment[]) => void | Promise<string | null>;
    prepareSendRequest?: () => Props["sendRequest"];
  }

  let {
    store, streamingStore, onNavigate, sendRequest, sendBlockedReason, refreshSendModels, prepareSendRequest,
    displayPreferences = DEFAULT_DISPLAY_PREFERENCES,
    threadAbandoned = false,
  }: Props = $props();

  function messageLinks(node: HTMLElement) {
    return {
      destroy: on(node, "click", (event) => {
        if (!onNavigate || event.defaultPrevented || event.button !== 0 ||
            event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
        const link = event.target instanceof Element ? event.target.closest("a[href]") : null;
        if (!(link instanceof HTMLAnchorElement) || !node.contains(link) ||
            link.hasAttribute("download") || (link.target && link.target !== "_self")) return;
        const url = new URL(link.href);
        // Fragments keep browser scrolling, including on child-session paths.
        if (url.href.includes("#")) return;
        if (url.origin !== window.location.origin) return;
        // Unknown paths are gateway resources.
        try {
          if (parseRoute(url.pathname).path !== url.pathname) return;
        } catch {
          // Malformed encoded addresses are not app routes.
          return;
        }
        const path = url.pathname + url.search;
        if (window.location.hash && path === window.location.pathname + window.location.search) return;
        event.preventDefault();
        onNavigate(path);
      }),
    };
  }

  // ---- Auto-scroll ----------------------------------------------------------

  let scrollEl: HTMLDivElement | undefined = $state();
  let fragment = $state(window.location.hash);
  let inspectorTarget: HTMLDivElement | undefined = $state();

  // Paused when the user has scrolled up to read earlier messages.
  // Resumes automatically when they scroll back within the 50 px threshold.
  let userScrolledUp = $state(false);

  function handleScroll() {
    if (!scrollEl) return;
    const gap =
      scrollEl.scrollHeight - scrollEl.scrollTop - scrollEl.clientHeight;
    userScrolledUp = gap > 50;
  }

  let previousView = "";
  let previousSourceTarget: Element | null = null;
  let previousInput: string | undefined;
  let previousQueuedInput: string | undefined;

  $effect(() => {
    const element = scrollEl;
    const view = `${store?.activeConversation?.id ?? ""}/${store?.activeThreadId ?? ""}`;
    const lastInput = messages.findLast(isPersonsMessage)?.client_id;
    const lastQueuedInput = waiting.at(-1)?.client_id ?? queued.at(-1)?.client_id;
    const opened = view !== previousView;
    const sent = (lastInput && lastInput !== previousInput) ||
      (lastQueuedInput && lastQueuedInput !== previousQueuedInput);
    previousView = view;
    previousInput = lastInput ?? undefined;
    previousQueuedInput = lastQueuedInput ?? undefined;
    void messages.length;
    void streamedContent.length;
    void awaitingApproval;

    if (!element) return;
    if (opened || sent) userScrolledUp = false;
    const scrolledUp = userScrolledUp;
    const sourceFragment = fragment;

    const frame = requestAnimationFrame(() => {
      // On a direct link, the row arrives after the browser's fragment lookup.
      const target = sourceFragment ? document.getElementById(sourceFragment.slice(1)) : null;
      const source = target && element.contains(target) ? target : null;
      if (source && (opened || source !== previousSourceTarget)) {
        source.scrollIntoView({ block: "start" });
      } else if (!scrolledUp) {
        element.scrollTop = element.scrollHeight;
      }
      previousSourceTarget = source;
    });
    return () => cancelAnimationFrame(frame);
  });

  // Refresh offers for this scope while the current reply keeps its form.
  let loadedReplyControls = $state<{ scope: string; controls: AvailableReplyControl[] } | null>(null);
  let replyControlsGeneration = 0;
  const conversationInView = $derived(store?.activeConversation?.id ?? null);
  const replyControlScope = $derived(conversationInView === null
    ? null
    : JSON.stringify([conversationInView, store?.activeConversation?.topic_id]));
  const replyControls = $derived(
    loadedReplyControls?.scope === replyControlScope ? loadedReplyControls.controls : [],
  );

  $effect(() => {
    const generation = ++replyControlsGeneration;
    const conversation = conversationInView;
    const scope = replyControlScope;
    // The same conversation may settle a turn and refresh its offers.
    void store?.activeConversation;
    if (conversation === null || scope === null) return;
    void listReplyControls(conversation)
      .then((controls) => {
        if (generation === replyControlsGeneration) loadedReplyControls = { scope, controls };
      })
      .catch((err: unknown) => {
        if (generation === replyControlsGeneration) console.warn("Plugin reply controls could not be listed", err);
      });
  });

  // ---- Derived display state ------------------------------------------------
  // These will become fully reactive once the stores are converted to $state.

  const messages = $derived(store?.activeConversation?.messages ?? []);
  const threadInView = $derived(store?.activeThreadId ?? store?.activeConversation?.root_thread_id);
  const queued = $derived((store?.activeConversation?.queued ?? []).filter(
    (input) => threadInView === undefined || input.thread_id === threadInView,
  ));
  const hasConversation = $derived(store?.activeConversation != null);
  const stream = $derived(
    streamingStore?.streamFor?.(store?.activeConversation?.id ?? null),
  );
  const waiting = $derived((stream?.waitingSends ?? []).filter(
    (send) => send.thread_id === (store?.activeThreadId ?? null),
  ));
  const streamInView = $derived(
    (stream?.threadId ?? store?.activeConversation?.root_thread_id ?? null) ===
      (threadInView ?? null),
  );
  const isStreaming = $derived(streamInView && (stream?.isStreaming ?? streamingStore?.isStreaming ?? false));
  const streamedContent = $derived(streamInView ? (stream?.streamedContent ?? streamingStore?.streamedContent ?? "") : "");
  const turnError = $derived(streamInView ? (stream?.turnError ?? streamingStore?.turnError ?? null) : null);
  const stopping = $derived(streamInView && (stream?.stopRequested ?? false));
  const providerRetry = $derived(
    streamInView && !stopping ? (stream?.providerRetry ?? streamingStore?.providerRetry ?? null) : null,
  );
  const recordedFailure = $derived(
    messages.at(-1)?.failure_message === turnError?.message ||
    (turnError?.code === "provider_refused" &&
      messages.at(-1)?.origin === "platform" && messages.at(-1)?.turn_state === "refused"),
  );
  const liveInterruption = $derived(turnError?.code === "gateway_shutdown" || turnError?.code === "approval_timeout");
  // A failure's diagnostic: the model that sent the request, the provider
  // the failure names, and the cause. The provider that refused the request
  // is named over the configured route, since routing may have tried that
  // route first and moved on.
  function failureDiagnostic(detail: string) {
    // The diagnostic identifies the model that sent the request. The
    // conversation's current selection can change before the notice renders.
    const recorded = detail.match(/^Model (.+?): /);
    const diagnostic = recorded ? detail.slice(recorded[0].length) : detail;
    const configuredRoute = diagnostic.match(/^(?:provider error: )?provider '([^']+)' at \S+: /);
    const cause = configuredRoute ? diagnostic.slice(configuredRoute[0].length) : diagnostic;
    const rejectingProvider = cause.match(/^rate limited by provider (.+)$/)?.[1]
      ?? cause.match(/^provider (.+?) overloaded: /)?.[1];
    return { model: recorded?.[1], provider: rejectingProvider ?? configuredRoute?.[1] };
  }

  // The settings link opens Providers with the provider the failure names
  // in view.
  function providerSettingsLink(detail: string): string {
    const { provider } = failureDiagnostic(detail);
    return provider ? `/settings/providers?provider=${encodeURIComponent(provider)}` : "/settings/providers";
  }

  function errorSummary(detail: string, model?: string | null, interrupted = false): string {
    if (interrupted) return detail;
    if (detail.startsWith("validation error: ")) return detail.slice("validation error: ".length);
    const { model: recordedModel, provider } = failureDiagnostic(detail);
    let reportedCause: string | undefined;
    const jsonStart = detail.indexOf("{");
    if (jsonStart >= 0) {
      try {
        const body = JSON.parse(detail.slice(jsonStart));
        if (typeof body?.error?.message === "string" && !body.error.message.includes("{")) reportedCause = body.error.message;
      } catch { /* Unstructured diagnostics remain in Technical details. */ }
    }
    const route = provider ? ` to provider ${provider}` : "";
    const effectiveModel = recordedModel ?? model;
    const selection = effectiveModel ? ` using model ${effectiveModel}` : "";
    return `The request${route}${selection} failed. ${reportedCause ? `Reported cause: ${reportedCause}` : "See the details for the reported cause."}`;
  }
  const retryWaitSeconds = $derived(
    providerRetry ? Math.max(1, Math.ceil(providerRetry.wait_ms / 1000)) : 0,
  );
  const shouldRenderMarkdown = $derived(displayPreferences.conversation_rendering === "markdown");
  // A turn blocked on the user's decision is not generating: its approval
  // card speaks for it, so no empty generating bubble stands in. A reply
  // action's question does not hold the turn, which keeps generating.
  const awaitingApproval = $derived(
    streamInView && (stream?.turnAwaitingAnswer ?? streamingStore?.turnAwaitingAnswer ?? false),
  );
  const isGenerating = $derived(isStreaming && !awaitingApproval && !stopping);
  // Live tool calls for the current in-progress turn.
  const activeToolCalls = $derived(streamInView ? (stream?.activeToolCalls ?? streamingStore?.activeToolCalls ?? []) : []);

  // A turn that ended without a reply carries its account — state, tool
  // calls, failure explanation — on its request, since no assistant message
  // exists to hold it. The last input carries the account for a batch.
  function isLastTurnMessage(message: (typeof messages)[number]): boolean {
    return !message.turn_id || messages.findLast((other) => other.turn_id === message.turn_id) === message;
  }

  const RUNNING_TURN_STATES = new Set(["pending", "processing", "awaiting_approval", "delegating"]);

  // A turn's record opens from its reply; a turn that ended without one
  // opens from its last message, so the turns that failed before any reply
  // can still be looked into.
  function opensTurnRecord(message: (typeof messages)[number]): boolean {
    if (!message.turn_id) return false;
    if (message.role === "assistant") return true;
    if (!message.turn_state || RUNNING_TURN_STATES.has(message.turn_state)) return false;
    return isLastTurnMessage(message)
      && !messages.some((other) => other.role === "assistant" && other.turn_id === message.turn_id);
  }

  function endedWithoutReply(message: (typeof messages)[number]): boolean {
    if (message.turn_state !== "failed" && message.turn_state !== "interrupted" && message.turn_state !== "cancelled") return false;
    if (!isPersonsMessage(message) || !isLastTurnMessage(message)) return false;
    if (!message.turn_id) {
      // A request settled live, before the gateway's record names its turn:
      // a reply would follow it directly.
      return messages[messages.indexOf(message) + 1]?.role !== "assistant";
    }
    return !messages.some((other) => other.role === "assistant" && other.turn_id === message.turn_id);
  }

  function turnInputs(message: MessageView): MessageView[] {
    if (!message.turn_id) return [];
    return messages.filter((candidate) => isPersonsMessage(candidate) && candidate.turn_id === message.turn_id);
  }

  // Queue inputs retain the recorded order and the gateway's separator.
  // Before the request is recorded, the optimistic input has no turn id.
  function turnRequest(message: MessageView): Pick<MessageView, "content" | "attachments"> | null {
    const requests = turnInputs(message);
    if (requests.length > 0) return {
      content: requests.map((request) => request.submitted_content ?? request.content).join("\n\n"),
      attachments: requests.flatMap((request) => request.attachments ?? []),
    };
    const index = messages.indexOf(message);
    let previous = messages[index - 1];
    // A live refusal can carry partial text before its recorded account.
    if (message.turn_state === "refused" && previous?.role === "assistant" &&
        previous.turn_state === "refused" && !previous.id && !previous.turn_id) {
      previous = messages[index - 2];
    }
    return previous && isPersonsMessage(previous) && !previous.id && !previous.turn_id ? previous : null;
  }

  function lastReplyOfTurn(message: MessageView): boolean {
    return !!message.turn_id && messages.findLast(
      (candidate) => candidate.role === "assistant" && candidate.turn_id === message.turn_id,
    ) === message;
  }

  let edit = $state<{ id: string; content: string } | null>(null);
  let editField: HTMLTextAreaElement | undefined = $state();
  let branching = $state(false);
  let editSubmission: AbortController | undefined;
  const canContinueOnBranch = $derived(!branching && !(stream?.isStreaming ?? isStreaming));
  let branchError = $state<{ messageId: string; detail: string } | null>(null);

  $effect(() => {
    void conversationInView;
    void threadInView;
    edit = null;
    branchError = null;
  });

  async function openEdit(id: string, content: string) {
    edit = { id, content };
    branchError = null;
    await tick();
    editField?.focus();
  }

  function cancelEdit() {
    editSubmission?.abort();
    edit = null;
  }

  function submitEdit(attachments?: MessageAttachment[]) {
    if (!edit || !canContinueOnBranch || !(edit.content.trim() || attachments?.length)) return;
    const submission = new AbortController();
    editSubmission = submission;
    void branchAt(edit.id, { content: edit.content.trim(), attachments }, edit.id, submission.signal)
      .finally(() => { editSubmission = undefined; });
  }

  function editKeydown(event: KeyboardEvent, attachments?: MessageAttachment[]) {
    if (event.key === "Escape") {
      event.preventDefault();
      cancelEdit();
    } else if (event.key === "Enter" && !event.shiftKey && !event.isComposing) {
      event.preventDefault();
      submitEdit(attachments);
    }
  }

  async function branchAt(
    messageId: string,
    request?: Pick<MessageView, "content" | "attachments">,
    actionMessageId = messageId,
    signal?: AbortSignal,
  ) {
    if (branching || (request && !canContinueOnBranch) || !store?.branchFrom) return;
    const conversation = conversationInView;
    const thread = threadInView;
    branching = true;
    branchError = null;
    try {
      let sendOnBranch = retry;
      if (request) {
        if (refreshSendModels) {
          await refreshSendModels();
          await tick();
        }
        if (signal?.aborted || conversation !== conversationInView || thread !== threadInView) return;
        const prepared = prepareSendRequest?.();
        if (prepared) sendOnBranch = (input) => prepared(input.content, input.attachments);
      }
      const child = request
        ? await (signal ? store.branchFrom(messageId, true, signal) : store.branchFrom(messageId, true))
        : await store.branchFrom(messageId);
      if (request && child) {
        await tick();
        if (!signal?.aborted && conversation === conversationInView && store.activeThreadId === child) {
          await sendOnBranch(request);
        }
      }
    } catch (error) {
      if (conversation === conversationInView && !signal?.aborted) {
        branchError = {
          messageId: actionMessageId,
          detail: error instanceof Error ? error.message : "The branch could not be opened.",
        };
      }
    } finally {
      branching = false;
    }
  }

  // A reply control's fresh reply runs on a branch of its own, opened as
  // "Ask again" opens its branch while the person is still in the
  // conversation the control was used in.
  async function openStartedReply(conversation: string, reply: StartedReply) {
    await store?.openBranch?.(conversation, reply.branch);
  }

  // What Retry resends for a failed turn, shown on the message holding the
  // turn's account: the request itself when no reply came, or — under a
  // partial reply — the request that partial reply answered.
  function retryRequest(message: (typeof messages)[number]): ReturnType<typeof turnRequest> {
    if (threadAbandoned || message.turn_state !== "failed" || !isLastTurnMessage(message)) return null;
    if (endedWithoutReply(message) && !message.turn_id) return message;
    return turnRequest(message);
  }

  // Retry resends the request through the ordinary send path.
  function retry(request: NonNullable<ReturnType<typeof turnRequest>>) {
    if (sendRequest) return sendRequest(request.content, request.attachments);
    if (request.attachments?.length) {
      streamingStore?.startTurn(request.content, undefined, undefined, undefined, request.attachments);
    } else {
      streamingStore?.startTurn(request.content);
    }
  }

  function shouldShowModel(role: "user" | "assistant"): boolean {
    return (
      displayPreferences.message_model_display === "all" ||
      (displayPreferences.message_model_display === "assistant" && role === "assistant")
    );
  }

  // ---- Assistive status announcement ----------------------------------------
  // The message history itself is NOT a live region: the streaming renderer
  // rewrites the in-progress assistant message's innerHTML on every token, and
  // a live region on that container would queue each token for announcement —
  // an unusable wall of noise for screen-reader users (UI audit f-1).
  // Instead we derive a single coarse status string from the streaming store's
  // coarse flags. These flags only change on turn boundaries, so the dedicated
  // live region below updates a handful of times per turn, not per token.
  const streamingStatus = $derived(
    stopping
      ? "Stopping response"
      : awaitingApproval
        ? "Waiting for your approval"
        : turnError
          ? errorSummary(turnError.message, undefined, liveInterruption)
          : providerRetry
            ? `Retrying provider: attempt ${providerRetry.attempt} of ${providerRetry.max_retries}`
            : isStreaming
              ? "Generating response"
              : streamedContent
                ? "Response complete"
                : "",
  );
</script>

<!--
  The history container uses role="region", NOT role="log". role="log" carries
  an implicit aria-live="polite", which would re-announce every streamed token
  (UI audit f-1). A neutral region lets sighted users read the stream while a
  dedicated sr-only live region below announces only coarse status.
-->
<svelte:window onhashchange={() => { fragment = window.location.hash; }} />

<div
  class="message-display"
  bind:this={scrollEl}
  onscroll={handleScroll}
  role="region"
  use:messageLinks
  aria-label="Conversation messages"
>
  <!-- Dedicated, throttled assistive status — see streamingStatus above. -->
  <div class="sr-only" aria-live="polite" aria-atomic="true">{streamingStatus}</div>
  {#if !hasConversation}
    <!-- No active conversation — first-time user, or every conversation
         deleted. The help copy points at the channel's own session controls,
         which travel with it onto every surface, rather than at a sidebar
         list that only one surface has.
         Three registers, not one: Bebas display for the headline (caps are
         fine in display type), sentence-case body for the help copy, and
         uppercase mono reserved for the small category label. UI audit f-10. -->
    <div class="empty-state">
      <p class="empty-headline">Nothing here yet</p>
      <p class="empty-help">Pick up a conversation from the selector above, or start a new one there.</p>
      <p class="empty-label">Empty · Conversation</p>
    </div>
  {:else if messages.length === 0 && !isStreaming && !store?.historyRecoveryIncomplete
    && queued.length === 0 && waiting.length === 0}
    <!-- Conversation created but no messages exchanged yet. -->
    <div class="empty-state">
      <p class="empty-headline">No messages</p>
      {#if !threadAbandoned}<p class="empty-help">Send a message below to start the conversation.</p>{/if}
    </div>
  {:else}
    <!-- ---- Committed messages from conversation history ---- -->
    {#each messages as message (message.id ?? message.timestamp)}
      {@const isReply = message.role === "assistant"}
      {@const anchor = message.position == null ? undefined : messageAnchor(message.position, store?.activeThreadId)}
      <div
        class="message"
        id={anchor}
        class:source-target={anchor !== undefined && fragment === `#${anchor}`}
        class:user={isPersonsMessage(message)}
        class:assistant={!isPersonsMessage(message)}
        class:platform={!isPersonsMessage(message) && message.role === "user"}
        aria-label={isPersonsMessage(message) ? "Your message" : `${authorLabel(message)} message`}
      >
        <!-- The author label is real DOM text, not a CSS ::before — so it
             reaches the accessibility tree reliably across screen-reader/browser
             combos (UI audit f-14). It names who wrote the message — the person,
             the assistant, or the platform path (a schedule, a delegation) that
             composed it — never the provider-facing role, so a brief the
             platform wrote is not shown as the person's words. The person's
             messages sit on the right with mirrored borders so the sides read
             at a glance even with colour off (UI audit f-23). -->
        <span class="role-label" class:user-label={isPersonsMessage(message)}>
          {authorLabel(message)}
        </span>
        <!-- The assistant invokes tools before producing its response. Keep
             persisted calls inside that turn and ahead of its content. -->
        {#if message.role === "assistant" && message.tool_calls && message.tool_calls.length > 0}
          <div class="tool-calls-history">
            {#each buildToolCallTree(message.tool_calls) as toolCall, index (`${index}:${toolCall.call_id}`)}
              <ToolCallDisplay {toolCall} isLive={false} />
            {/each}
          </div>
        {/if}
        {#if isPersonsMessage(message)}
          {#if edit && edit.id === message.id}
            <form class="edit-message" onsubmit={(event) => {
              event.preventDefault();
              submitEdit(message.attachments);
            }}>
              <textarea aria-label="Edit message" rows="3" bind:this={editField} bind:value={edit.content}
                onkeydown={(event) => editKeydown(event, message.attachments)}></textarea>
              {@render attachedImages(message.attachments)}
              <div class="message-actions">
                <button type="button" class="branch-link" onclick={cancelEdit}>Cancel</button>
                <button type="submit" class="branch-link"
                  disabled={!canContinueOnBranch || !(edit.content.trim() || message.attachments?.length)}
                >Send edited message</button>
              </div>
            </form>
          {:else}
            <div class="message-content user-content">
              {message.content}
              {@render attachedImages(message.attachments)}
            </div>
          {/if}
        {:else}
          <!-- Assistant messages render as markdown. -->
          <div
            class="message-content assistant-content markdown-body riso-tables"
            class:interrupted={isReply &&
              (message.turn_state === "interrupted" || message.turn_state === "cancelled" ||
                message.turn_state === "failed" || message.turn_state === "incomplete")}
          >
            {#if shouldRenderMarkdown}
              <!-- marked output is trusted (server-generated content only). -->
              <!-- eslint-disable-next-line svelte/no-at-html-tags -->
              {@html renderMarkdown(message.content)}
            {:else}
              <div class="plain-body">{message.content}</div>
            {/if}

            <!-- How the turn ended is said on its reply. A platform account
                 of the same turn says it in its own words. -->
            {#if isReply}
              {#if message.turn_state === "cancelled"}
                <p class="interrupted-notice">Response cancelled</p>
              {:else if message.turn_state === "interrupted"}
                <!-- Subtle notice below the partial response. -->
                <p class="interrupted-notice">↩ Response interrupted</p>
              {:else if message.turn_state === "incomplete"}
                <p class="interrupted-notice">⚠ Response incomplete</p>
              {:else if message.turn_state === "failed"}
                <p class="interrupted-notice">⚠ Response failed</p>
              {/if}
            {/if}
          </div>
        {/if}
        {#if message.origin === "platform" && message.turn_state === "refused" && streamingStore && !threadAbandoned}
          {@const input = turnRequest(message)}
          {#if input !== null}
            <button class="branch-link" disabled={isStreaming} onclick={() => retry(input)}>Retry request</button>
          {/if}
        {/if}
        {#if endedWithoutReply(message)}
          {#if message.tool_calls && message.tool_calls.length > 0}
            <div class="tool-calls-history">
              {#each buildToolCallTree(message.tool_calls) as toolCall, index (`${index}:${toolCall.call_id}`)}
                <ToolCallDisplay {toolCall} isLive={false} />
              {/each}
            </div>
          {/if}
          {#if message.turn_state !== "failed" || !message.failure_message}
            <p class="interrupted-notice">
              {message.turn_state === "cancelled" ? "Cancelled before a reply" : message.turn_state === "interrupted" ? "↩ Interrupted before a reply" : "⚠ No reply — the turn failed"}
            </p>
          {/if}
        {/if}
        {#each message.step_failure_notices ?? [] as notice}
          {#if notice !== message.failure_message}
            <p class="interrupted-notice">{notice}</p>
          {/if}
        {/each}
        {#if message.failure_message && isLastTurnMessage(message)}
          {@render failureNotice(message.failure_message, message.model, retryRequest(message), message.turn_state === "interrupted")}
        {/if}
        {#if !message.failure_message && retryRequest(message) !== null && !isStreaming}
          <button class="branch-link" onclick={() => retry(retryRequest(message)!)}>Retry</button>
        {/if}
        {#if shouldShowModel(message.role) && message.model}
          <div class="message-model">{message.model}</div>
        {/if}
        {#if message.turn_id && opensTurnRecord(message)}
          <!-- Inspectability affordance: every agent turn's assembled
               context is one click away, per the platform's
               reconstructable-afterwards claim. -->
          <TurnContextInspectorTrigger
            turnId={message.turn_id}
            presentation="message"
            {inspectorTarget}
          />
        {/if}
        {#if isReply && (message.id !== undefined || message.turn_id) && conversationInView !== null}
          {#key replyControlScope}
            <ReplyControls
              conversationId={conversationInView}
              messageId={message.id}
              turnId={message.turn_id}
              threadId={message.thread_id ?? threadInView ?? null}
              controls={replyControls}
              onReplyStarted={openStartedReply}
            />
          {/key}
        {/if}
        {#if store?.branchFrom && (!edit || edit.id !== message.id)}
          {@const id = message.id}
          {@const anchor = isReply && streamingStore && lastReplyOfTurn(message) ? turnInputs(message)[0]?.id : undefined}
          {@const request = anchor ? turnRequest(message) : null}
          {#if id || request}
            <div class="message-actions">
              {#if id && streamingStore && isPersonsMessage(message)}
                <button class="branch-link" disabled={!canContinueOnBranch}
                  onclick={() => openEdit(id, message.submitted_content ?? message.content)}>Edit message</button>
              {/if}
              {#if anchor && request}
                <button class="branch-link" disabled={!canContinueOnBranch}
                  onclick={() => branchAt(anchor, request, id ?? message.timestamp)}>Ask again</button>
              {/if}
              {#if id}
                <button class="branch-link" disabled={branching} aria-label="Branch from this message"
                  onclick={() => branchAt(id)}>Branch from here</button>
              {/if}
            </div>
          {/if}
        {/if}
        {#if branchError && branchError.messageId === (message.id ?? message.timestamp)}
          <p class="thread-action-error" role="alert">{branchError.detail}</p>
        {/if}
      </div>
    {/each}

    <!-- ---- Live tool calls: updated in real-time as the agent works ---- -->
    <!-- isLive is true for calls still running (no result yet), false once done. -->
    {#if activeToolCalls.length > 0}
      <div class="tool-calls-live">
        {#each activeToolCalls as toolCall, index (`${index}:${toolCall.call_id}`)}
          <ToolCallDisplay {toolCall} isLive={toolCall.status === null} />
        {/each}
      </div>
    {/if}

    <!-- ---- Live streaming content: grows as tokens arrive ---- -->
    {#if isGenerating || streamedContent}
      <div class="message assistant streaming" aria-label="Assistant message">
        <span class="role-label">Assistant</span>
        <div class="message-content assistant-content markdown-body riso-tables">
          {#if shouldRenderMarkdown}
            <!-- Incremental markdown render — re-parses on each token. -->
            <!-- eslint-disable-next-line svelte/no-at-html-tags -->
            {@html renderMarkdown(streamedContent)}
          {:else}
            <div class="plain-body">{streamedContent}</div>
          {/if}

          {#if isGenerating}
            <!-- Blinking cursor to signal active generation. Decoration only —
                 muted ink so it stops competing with status/error colour
                 (UI audit f-17). -->
            <span class="cursor" aria-hidden="true">▌</span>
          {/if}
        </div>
      </div>
    {/if}

    {#if providerRetry}
      <div class="inline-retry" role="status">
        <span class="retry-mark">
          {providerRetry.status === "waiting"
            ? `WAIT ${retryWaitSeconds}s`
            : providerRetry.status === "resuming"
              ? "RESUME"
              : "FAILED"}
        </span>
        <span class="retry-label">
          retry {providerRetry.attempt} of {providerRetry.max_retries} · provider · {providerRetry.provider}
        </span>
      </div>
    {/if}

    {#if store?.historyRecoveryIncomplete}
      <p class="interrupted-notice" role="status">Could not recover the complete conversation. The messages and queue shown may be incomplete.</p>
      {#if store.selectThread}
        <button type="button" class="branch-link" onclick={() => store?.selectThread?.(store.activeThreadId ?? null)}>Retry reading thread</button>
      {/if}
    {/if}

    <!-- ---- Turn error: shown inline after any partial response ---- -->
    {#if turnError && !recordedFailure}
      {@render failureNotice(turnError.message, undefined, null, liveInterruption)}
    {/if}

    <!-- ---- Messages held for the next turn ---- -->
    {#each queued as held (held.id)}
      <div class="message queued" class:user={held.origin === "user"} aria-label="Queued message">
        <span class="role-label" class:user-label={held.origin === "user"}>
          {authorLabel({ role: "user", origin: held.origin })} · queued
        </span>
        <div class="message-content user-content queued-content">{held.content}{@render attachedImages(held.attachments)}</div>
      </div>
    {/each}
    <!-- Sent while the turn runs, not yet held or run by the gateway. -->
    {#each waiting as send (send.client_id)}
      <div class="message queued user" aria-label="Waiting message">
        <span class="role-label user-label">You · {send.unconfirmed ? "not confirmed" : "waiting"}</span>
        <div class="message-content user-content queued-content">{send.content}{@render attachedImages(send.attachments)}</div>
        {#if send.unconfirmed}
          <p class="waiting-note" role="status">{send.unconfirmed}</p>
          <div class="error-actions">
            {#if !threadAbandoned}
              <button type="button" class="branch-link" disabled={Boolean(sendBlockedReason?.())} onclick={() => {
                if (!sendBlockedReason?.() && streamingStore?.clearUnconfirmedSend?.(send.client_id)) retry(send);
              }}>Send again</button>
            {/if}
            <button type="button" class="branch-link"
              onclick={() => streamingStore?.clearUnconfirmedSend?.(send.client_id)}>Clear</button>
          </div>
        {/if}
      </div>
    {/each}
  {/if}
</div>

<!-- Images the person sent with a message, shown as they sent them. -->
{#snippet attachedImages(attachments: MessageAttachment[] | null | undefined)}
  {#if attachments?.length}
    <span class="attached-images">
      {#each attachments as attachment, index (index)}
        {#if attachment.kind === "image_url"}
          <img class="attached-image" src={attachment.url} alt={`Attached image ${index + 1}`} />
        {/if}
      {/each}
    </span>
  {/if}
{/snippet}

{#snippet failureNotice(detail: string, model: string | null | undefined, request: ReturnType<typeof turnRequest>, interrupted = false)}
  <div class="turn-error" role="alert">
    <span class="error-icon" aria-hidden="true">⚠</span>
    <div class="error-message">
      <p>{errorSummary(detail, model, interrupted)}</p>
      <div class="error-actions">
        {#if request !== null}
          <button class="branch-link" disabled={isStreaming} onclick={() => retry(request)}>Retry</button>
        {/if}
        <a href={providerSettingsLink(detail)}>Provider settings</a>
      </div>
      <details><summary>Technical details</summary><pre>{detail}</pre></details>
    </div>
  </div>
{/snippet}

<div class="turn-context-inspector-outlet" bind:this={inspectorTarget}></div>


<style>
  .attached-images {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin-top: 6px;
  }

  .attached-image {
    max-width: 160px;
    max-height: 120px;
    object-fit: contain;
    border: 1px solid var(--rule-soft);
  }

  /* The branch action reads like the context link beside it: a dotted
     underline in soft ink, no button chrome, so it never competes with the
     message. */
  .branch-link {
    border: none;
    background: none;
    padding: 0;
    margin-top: 4px;
    align-self: flex-start;
    font-size: 0.75rem;
    color: var(--ink-soft);
    cursor: pointer;
    text-decoration: underline dotted;
  }
  .branch-link:hover { color: var(--ink); }
  .message-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 12px;
  }

  .message.user .message-actions { justify-content: flex-end; }

  .branch-link:disabled {
    cursor: default;
    opacity: 0.55;
  }

  .edit-message {
    width: min(32rem, 100%);
  }

  .edit-message textarea {
    box-sizing: border-box;
    width: 100%;
    padding: 8px;
    resize: vertical;
    font: inherit;
    color: var(--ink);
    background: var(--paper);
    border: 1px solid var(--rule-soft);
  }

  .thread-action-error {
    margin: 4px 0 0;
    color: var(--error);
    font-size: 0.75rem;
  }

  /*
    Riso conversation surface. Messages are not bubbles in the design — they
    are short ink-coloured passages prefixed by an uppercased "WHO" label,
    bordered with a single coloured rule:
      ASSISTANT  → left ink rule + faint ink wash, left-aligned
      USER       → right ink-orange rule + faint orange wash, right-aligned
    Roles sit on opposite sides with mirrored borders so they read at a glance
    even with colour off (UI audit f-23).
  */

  .message-display {
    flex: 1;
    overflow-y: auto;
    padding: 18px 22px;
    display: flex;
    flex-direction: column;
    gap: 14px;
    min-height: 0;
    background: var(--paper);
  }

  /* ---- Empty state -------------------------------------------------------- */
  /* Three registers (UI audit f-10): display headline carries the caps burden,
     sentence-case body delivers the help, uppercase mono is reserved for the
     small category label. The old all-caps-mono help copy hurt word-shape
     recognition and was indistinguishable from a metadata label. */

  .empty-state {
    flex: 1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 8px;
    text-align: center;
    color: var(--ink);
    padding: 24px;
  }

  .empty-headline {
    margin: 0;
    font-family: var(--font-display);
    font-weight: 400;
    font-size: var(--font-display-2);
    line-height: 1;
    letter-spacing: 0.04em;
    text-transform: uppercase;
    color: var(--ink);
  }

  .empty-help {
    margin: 0;
    font-family: var(--font-body);
    font-size: var(--font-body-sm);
    line-height: 1.55;
    color: var(--ink-soft);
    max-width: 34ch;
  }

  .empty-label {
    margin: 6px 0 0;
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: var(--font-meta);
    line-height: 1;
    letter-spacing: 0.18em;
    text-transform: uppercase;
    color: var(--ink-soft);
  }

  /* ---- Message rows ------------------------------------------------------- */

  .message {
    display: flex;
    flex-direction: column;
    gap: 4px;
  }

  .message.source-target {
    outline: 1px solid var(--ink);
    outline-offset: 4px;
    scroll-margin-block-start: 8px;
  }

  /* User messages sit on the right; assistant messages on the left. The role
     label and content both follow the side, so the border side mirrors too. */
  .message.user {
    align-items: flex-end;
  }

  /* The "WHO" label is real DOM text (UI audit f-14) — not a CSS ::before,
     which screen readers expose inconsistently. */
  .role-label {
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: var(--font-meta);
    line-height: 1;
    letter-spacing: 0.2em;
    text-transform: uppercase;
    color: var(--ink-soft);
  }

  .role-label.user-label {
    color: var(--ink-orange);
  }

  /* A message the platform wrote — a schedule's brief, a delegation's
     notice — reads on the assistant's side with a softer rule, so it is
     neither the person's words nor the model's reply at a glance. */
  .message.platform .message-content {
    border-left-color: var(--ink-soft);
  }

  /* A message held for the next turn: the person's words, not yet taken up,
     so it reads muted until the running turn ends. */
  .message.queued .queued-content {
    opacity: 0.7;
    border-style: dashed;
  }

  .waiting-note {
    margin: 4px 0 0;
    font-size: var(--font-meta);
    color: var(--ink-soft);
  }

  /* ---- Message content ---------------------------------------------------- */

  .message-content {
    padding: 10px 14px;
    border-left: 3px solid var(--ink);
    background: color-mix(in srgb, var(--ink) 6%, transparent);
    font-family: var(--font-body);
    font-size: var(--font-body-sm);
    line-height: 1.55;
    color: var(--ink);
    word-break: break-word;
    max-width: 80ch;
  }

  /* An assistant reply spans the conversation column, as tool blocks do, so
     tables and code blocks have room; the readable line-length cap sits on
     its prose elements instead (see the reply rules after the markdown body).
     Platform-written messages keep the bubble cap. */
  .message:not(.platform) .assistant-content {
    max-width: none;
  }

  :global(body.display-density-comfortable) .message-display {
    gap: 18px;
  }

  :global(body.display-density-comfortable) .message-content {
    padding: 14px 18px;
    font-size: var(--font-body-md);
    line-height: 1.7;
  }

  /* Assistant: left rule, left-aligned (default above). */
  .user-content {
    /* Mirror to the right side so user and assistant read as distinct roles
       even with colour off (UI audit f-23). */
    border-left: none;
    border-right: 3px solid var(--ink-orange);
    background: color-mix(in srgb, var(--accent) 8%, transparent);
    /* User-written text preserves manual line breaks. */
    white-space: pre-wrap;
  }

  .plain-body {
    max-width: 80ch;
    white-space: pre-wrap;
  }

  .message-model {
    width: fit-content;
    margin-top: 2px;
    padding: 3px 6px;
    border: 1px solid var(--rule-soft);
    color: var(--ink-soft);
    font-family: var(--font-mono);
    font-size: var(--font-meta);
    letter-spacing: 0.12em;
    text-transform: uppercase;
  }

  .assistant-content.interrupted {
    /* Dashed error-coloured rule replaces the solid ink rule when a turn was
       cut. Uses --error so an interrupted turn reads as trouble, not "another
       orange thing" (UI audit f-17). */
    border-left-style: dashed;
    border-left-color: var(--error);
  }

  /* ---- Streaming cursor --------------------------------------------------- */

  .cursor {
    display: inline-block;
    animation: blink 1s step-start infinite;
    /* Decoration drops to muted ink so it stops competing with status and
       error colour (UI audit f-17). */
    color: var(--ink-soft);
    font-family: var(--font-mono);
  }

  @keyframes blink {
    0%, 100% { opacity: 1; }
    50% { opacity: 0; }
  }

  /* ---- Interrupted turn notice -------------------------------------------- */

  .interrupted-notice {
    margin: 8px 0 0;
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: var(--font-meta);
    letter-spacing: 0.16em;
    text-transform: uppercase;
    color: var(--error);
  }

  /* ---- Inline retry chip -------------------------------------------------- */

  .inline-retry {
    align-self: flex-start;
    display: inline-flex;
    align-items: center;
    gap: 8px;
    padding: 6px 10px;
    background: var(--paper);
    border: 1px solid var(--error);
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: var(--font-label-sm);
    line-height: 1;
    letter-spacing: 0.12em;
    text-transform: uppercase;
    color: var(--ink);
    max-width: 80ch;
  }

  .retry-mark {
    padding: 2px 6px;
    background: var(--error);
    color: var(--paper);
    font-size: var(--font-meta);
    letter-spacing: 0.18em;
  }

  .retry-label {
    color: var(--ink-soft);
    text-transform: none;
    font-family: var(--font-body);
    font-weight: 400;
    font-size: var(--font-label-md);
    letter-spacing: 0;
  }

  /* ---- Inline turn error -------------------------------------------------- */

  .turn-error {
    align-self: flex-start;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 8px 12px;
    background: color-mix(in srgb, var(--error) 10%, transparent);
    border-left: 3px solid var(--error);
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: var(--font-label-sm);
    letter-spacing: 0.08em;
    text-transform: none;
    color: var(--error);
    max-width: min(100%, 80ch);
    box-sizing: border-box;
    min-width: 0;
    overflow-wrap: anywhere;
  }

  .error-message { min-width: 0; }
  .error-message p { margin: 0 0 8px; }
  .error-message pre { white-space: pre-wrap; overflow-wrap: anywhere; }
  .error-actions { display: flex; flex-wrap: wrap; gap: 16px; align-items: center; margin-bottom: 8px; }
  .error-icon {
    flex-shrink: 0;
  }

  /* ---- Markdown body ------------------------------------------------------ */
  /* Scoped via :global() to reach into {@html} output. */

  .markdown-body :global(p) {
    margin: 0 0 0.75em;
  }

  .markdown-body :global(p:last-child) {
    margin-bottom: 0;
  }

  .markdown-body :global(h1),
  .markdown-body :global(h2),
  .markdown-body :global(h3),
  .markdown-body :global(h4) {
    margin: 0.75em 0 0.25em;
    font-family: var(--font-display);
    font-weight: 400;
    line-height: 1.1;
    letter-spacing: 0.04em;
    text-transform: uppercase;
    color: var(--ink-orange);
  }

  .markdown-body :global(h1) { font-size: 22px; }
  .markdown-body :global(h2) { font-size: 19px; }
  .markdown-body :global(h3) { font-size: 17px; }
  .markdown-body :global(h4) { font-size: 15px; }

  .markdown-body :global(ul),
  .markdown-body :global(ol) {
    margin: 0.5em 0;
    padding-left: 1.5em;
  }

  .markdown-body :global(li) {
    margin: 0.2em 0;
  }

  .markdown-body :global(code) {
    /* Inline code is decoration, not status — drop off the orange family so it
       stops competing with primary action and error colour (UI audit f-17). */
    font-family: var(--font-mono);
    font-size: 0.85em;
    background: var(--paper-deep);
    border: 1px solid var(--rule-faint);
    padding: 0.05em 0.35em;
    color: var(--ink);
  }

  .markdown-body :global(pre) {
    background: var(--paper-deep);
    color: var(--ink);
    border-left: 3px solid var(--ink);
    padding: 12px 16px;
    overflow-x: auto;
    margin: 0.6em 0;
    font-family: var(--font-mono);
  }

  .markdown-body :global(pre code) {
    background: none;
    border: none;
    padding: 0;
    color: inherit;
    font-size: 0.85em;
  }

  .markdown-body :global(pre) :global(.hljs-keyword),
  .markdown-body :global(pre) :global(.hljs-built_in),
  .markdown-body :global(pre) :global(.hljs-selector-tag),
  .markdown-body :global(pre) :global(.hljs-meta),
  .markdown-body :global(pre) :global(.hljs-deletion) {
    color: var(--code-keyword);
  }

  .markdown-body :global(pre) :global(.hljs-string),
  .markdown-body :global(pre) :global(.hljs-number),
  .markdown-body :global(pre) :global(.hljs-literal),
  .markdown-body :global(pre) :global(.hljs-regexp),
  .markdown-body :global(pre) :global(.hljs-addition) {
    color: var(--code-literal);
  }

  .markdown-body :global(pre) :global(.hljs-comment) {
    color: var(--code-comment);
  }

  .markdown-body :global(blockquote) {
    border-left: 3px dashed var(--rule-soft);
    margin: 0.5em 0;
    padding-left: 1em;
    color: var(--ink-soft);
  }

  .markdown-body :global(a) {
    color: var(--ink-orange);
    text-decoration: underline;
    text-decoration-thickness: 1px;
    text-underline-offset: 2px;
  }

  /* An assistant reply spans the column, so its prose carries the readable
     line-length cap while tables and code blocks use the full width. A table
     wider than the column scrolls inside itself, as pre does, rather than
     wrapping its cells mid-word or widening the reply. Platform-written
     messages keep the bubble cap and the markdown rules above unchanged. */
  .message:not(.platform) .markdown-body :global(p),
  .message:not(.platform) .markdown-body :global(ul),
  .message:not(.platform) .markdown-body :global(ol),
  .message:not(.platform) .markdown-body :global(h1),
  .message:not(.platform) .markdown-body :global(h2),
  .message:not(.platform) .markdown-body :global(h3),
  .message:not(.platform) .markdown-body :global(h4),
  .message:not(.platform) .markdown-body :global(blockquote) {
    max-width: 80ch;
  }

  .message:not(.platform) .markdown-body :global(table) {
    display: block;
    overflow-x: auto;
    width: max-content;
    max-width: 100%;
  }

  .message:not(.platform) .markdown-body :global(th),
  .message:not(.platform) .markdown-body :global(td) {
    word-break: normal;
  }
</style>
