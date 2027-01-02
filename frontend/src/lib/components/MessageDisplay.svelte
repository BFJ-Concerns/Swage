<!--
  The thread of a session: its recorded messages, the reply being written,
  and the messages held for the next turn. A reply is drawn in the order it
  happened — passages, and between them each run of tool calls folded into
  one line — with whatever a call left to open (a surface, a workflow run)
  standing under its run, in view.
-->
<script module lang="ts">
  import { marked, Tokenizer } from "marked";
  import DOMPurify from "dompurify";
  import {
    addressedThread, conversationThreadPath, messageAnchor, parseRoute, type Route,
  } from "../router";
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
  import { setContext, tick, untrack } from "svelte";

  import type { ConversationStore } from "../stores/conversations";
  import type { SendSource, StreamingStore } from "../stores/streaming";
  import { keepsBetweenVisits } from "../kept-in-browser";
  import { followPageLinks, sessionLinkPath } from "../session-links";
  import { authorLabel, isPersonsMessage } from "../message-authorship";
  import {
    DEFAULT_DISPLAY_PREFERENCES,
    type DisplayPreferences,
  } from "../display-preferences";
  import type { MessageView, TurnPrompt } from "../types";
  import type { ConversationCompaction } from "../protocol/ConversationCompaction";
  import { callsOf, drawingOf, endingOnPassage, hasReplyOutput, textOf, type DrawnPart } from "../message-parts";
  import { openableByRun, openableResults, type OpenableKind, type OpenableResult } from "../tool-result-links";
  import { stirField } from "../motion/hatching-field";
  import type { SurfaceSummary } from "../protocol/SurfaceSummary";
  import Icon from "./Icon.svelte";
  import StreamedPassage from "./StreamedPassage.svelte";
  import { RESULT_HREF_CONTEXT, TOOL_CALL_OPEN_CONTEXT, type ToolCallOpenState } from "./ToolCallDisplay.svelte";
  import { REFUSED_QUESTIONS_CONTEXT, RefusedQuestions } from "../refused-questions.svelte";
  import { runningTool } from "../tool-call-summary";
  import { displayedTool } from "../tool-call-outcome";
  import ToolPreparation from "./ToolPreparation.svelte";
  import ToolCallGroup, { TOOL_GROUP_OPEN_CONTEXT } from "./ToolCallGroup.svelte";
  import { unscopedWebActions, type WebActions } from "../web-actions";
  import CopyMessage from "./CopyMessage.svelte";
  import ReplyControls from "./ReplyControls.svelte";
  import WorkflowRunStanding from "./WorkflowRunStanding.svelte";

  // What the person opened stays open when a reply's record replaces the
  // running reply and its calls are drawn again from the record.
  setContext(TOOL_CALL_OPEN_CONTEXT, new Map<string, ToolCallOpenState>());
  setContext(TOOL_GROUP_OPEN_CONTEXT, new Map<string, boolean>());
  import { listReplyControls, type AvailableReplyControl } from "../api/plugins";
  import type { StartedReply } from "../protocol/StartedReply";
  import TurnContextInspectorTrigger from "./TurnContextInspectorTrigger.svelte";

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
    actions?: WebActions;
    /** Injected by App.svelte — provides streaming state. */
    streamingStore?: StreamingStore;
    displayPreferences?: DisplayPreferences;
    threadAbandoned?: boolean;
    /** The session's surfaces, so a card that opens one can name it. */
    surfaces?: SurfaceSummary[];
    /** The address the page has now, which says whether it names the thread shown. */
    route?: Route;
    onNavigate?: (path: string) => void;
    sendBlockedReason?: () => string | null | undefined;
    refreshSendModels?: () => Promise<void>;
    sendRequest?: (content: TurnPrompt, attachments?: MessageAttachment[], source?: SendSource) => void | Promise<string | null>;
    prepareSendRequest?: () => Props["sendRequest"];
  }

  let {
    actions = unscopedWebActions, store, streamingStore, onNavigate, sendRequest, sendBlockedReason, refreshSendModels, prepareSendRequest,
    displayPreferences = DEFAULT_DISPLAY_PREFERENCES,
    threadAbandoned = false,
    surfaces = [],
    route,
  }: Props = $props();

  // ---- What a call left to open ---------------------------------------------

  const OPENABLE_KINDS: Record<OpenableKind, string> = {
    surface: "Surface",
    workflow_run: "Workflow run",
    page: "Result",
  };

  // Put the thread in the actual address, as the page does in its own, so
  // copying a link or opening it in a new tab keeps the same view as an
  // ordinary click.
  function replyHref(href: string, parsed?: URL): string {
    if (!conversationInView || !href || href.startsWith("#")) return href;
    const branchId = store?.activeThreadId ?? null;
    if (addressedThread(route, conversationInView, branchId) === null) return href;
    try {
      const url = parsed ?? new URL(href, window.location.href);
      if (url.origin !== window.location.origin || url.protocol !== window.location.protocol) return href;
      const link = parseRoute(url.pathname + url.search);
      if (!link.surfaceId || link.conversationId !== conversationInView || link.namesThread) return href;
      return conversationThreadPath(
        conversationInView, branchId, link.surfaceId, { query: url.search, fragment: url.hash },
      );
    } catch {
      // Leave malformed addresses to the normal URI checks.
      return href;
    }
  }
  setContext(RESULT_HREF_CONTEXT, replyHref);
  const refusedQuestions = new RefusedQuestions(() => conversationInView);
  setContext(REFUSED_QUESTIONS_CONTEXT, refusedQuestions);
  // A question that is answered or runs out leaves the calls already drawn to
  // say so.
  $effect(() => {
    void (stream ?? streamingStore)?.pendingApproval?.approval_id;
    untrack(() => refusedQuestions.readAgain());
  });

  // Each conversation owns its link hook. DOMPurify checks the resulting URI.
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
    attribute.attrValue = replyHref(attribute.attrValue, url);
    attribute.attrValue = sessionLinkPath(attribute.attrValue, url) ?? attribute.attrValue;
  });

  // A surface is named by its title as it now stands; anything else by the
  // headline of the call that made it.
  function openableTitle(result: OpenableResult): string {
    const surface = result.surfaceId ? surfaces.find((candidate) => candidate.id === result.surfaceId) : undefined;
    return surface?.title ?? result.headline ?? (result.kind === "surface" ? "Open surface" : "Open result");
  }

  /** The time a message was sent, with the day where that was not today. */
  function clockTime(sent: Date): string {
    const time = sent.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
    if (sent.toDateString() === new Date().toDateString()) return time;
    return `${sent.toLocaleDateString([], { day: "numeric", month: "short" })} ${time}`;
  }

  function messageLinks(node: HTMLElement) {
    return followPageLinks(node, () => onNavigate);
  }

  // ---- Auto-scroll ----------------------------------------------------------

  let scrollEl: HTMLDivElement | undefined = $state();
  let fragment = $state(window.location.hash);
  let inspectorTarget: HTMLDivElement | undefined = $state();

  // Paused when the user has scrolled up to read earlier messages.
  // Resumes automatically when they scroll back within the 50 px threshold.
  // Only a move up pauses it: while a reply streams, the end moves away
  // between a scroll and its event, so a view far from the end has not
  // necessarily been scrolled there.
  let userScrolledUp = $state(false);
  let lastScrollTop = 0;

  function handleScroll() {
    if (!scrollEl) return;
    const gap =
      scrollEl.scrollHeight - scrollEl.scrollTop - scrollEl.clientHeight;
    if (gap <= 50) userScrolledUp = false;
    else if (scrollEl.scrollTop < lastScrollTop) userScrolledUp = true;
    lastScrollTop = scrollEl.scrollTop;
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
    void liveParts;
    void preparingTools;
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

  // ---- What is in view ------------------------------------------------------

  const messages = $derived(store?.activeConversation?.messages ?? []);
  // Several model requests can make up a single reply. Keep their summaries
  // together at that reply, or with the last input if no reply arrived.
  const compactions = $derived.by(() => {
    const records = store?.activeConversation?.compactions ?? [];
    const owners = new Map<string, MessageView>();
    if (records.length) {
      for (const message of messages) {
        const turn = message.turn_id;
        if (turn && owners.get(turn)?.role !== "assistant") owners.set(turn, message);
      }
    }
    return Map.groupBy(records, record => owners.get(record.turn_id));
  });
  const threadInView = $derived(store?.activeThreadId ?? store?.activeConversation?.root_thread_id);
  const queued = $derived((store?.activeConversation?.queued ?? []).filter(
    (input) => threadInView === undefined || input.thread_id === threadInView,
  ));
  const hasConversation = $derived(store?.activeConversation != null);
  const stream = $derived(
    streamingStore?.streamFor?.(store?.activeConversation?.id ?? null),
  );
  // A turn's ending runs the queue at once, except where a Stop ended it: the
  // queue then stands until the next message. The pause keeps the moment
  // between a turn and the queue it hands on from showing as that.
  const queueIdle = $derived(queued.length > 0 && !threadAbandoned && streamingStore !== undefined
    && !(stream?.isStreaming ?? streamingStore.isStreaming));
  let queueStands = $state(false);
  $effect(() => {
    if (!queueIdle) return;
    const timer = setTimeout(() => { queueStands = true; }, 1000);
    return () => {
      clearTimeout(timer);
      queueStands = false;
    };
  });
  const waiting = $derived((stream?.waitingSends ?? []).filter(
    (send) => send.thread_id === (store?.activeThreadId ?? null),
  ));
  const streamInView = $derived(
    (stream?.threadId ?? store?.activeConversation?.root_thread_id ?? null) ===
      (threadInView ?? null),
  );
  const isStreaming = $derived(streamInView && (stream?.isStreaming ?? streamingStore?.isStreaming ?? false));
  // As a correction arrives, the record takes over the preceding work.
  // Match the completed calls in order because providers can reuse an id.
  const priorWork = $derived.by(() => {
    const ids: string[] = [];
    if (!stream?.turnId) return ids;
    for (const [index, message] of messages.entries()) {
      if (message.turn_id !== stream.turnId || !isPersonsMessage(message) || !hasLaterInput(index)) continue;
      for (const part of message.parts ?? []) {
        if (part.type === "tool_call" && !part.call.parent_call_id) ids.push(part.call.call_id);
      }
    }
    return ids;
  });

  function hasLaterInput(index: number) {
    const next = messages[index + 1];
    return next && next.turn_id === messages[index].turn_id && isPersonsMessage(next);
  }

  const liveParts = $derived.by(() => {
    if (!streamInView) return [];
    const parts = stream?.parts ?? streamingStore?.parts ?? [];
    if (!priorWork.length) return parts;
    let matched = 0;
    let through = -1;
    for (const [index, part] of parts.entries()) {
      if (part.type !== "tool_call") continue;
      if (part.call.call_id !== priorWork[matched] || !part.call.status) break;
      matched++;
      through = index;
    }
    return parts.filter((part, index) => index > through || part.type === "text");
  });
  const turnError = $derived(streamInView ? (stream?.turnError ?? streamingStore?.turnError ?? null) : null);
  const stopping = $derived(streamInView && (stream?.stopRequested ?? false));
  const providerRetry = $derived(
    streamInView && !stopping ? (stream?.providerRetry ?? streamingStore?.providerRetry ?? null) : null,
  );
  const recordedFailure = $derived(
    messages.at(-1)?.failure_message === turnError?.message ||
    (turnError?.code === "gateway_shutdown" &&
      (messages.at(-1)?.turn_state === "interrupted" || messages.at(-1)?.turn_state === "completed")) ||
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
  function providerSettingsLink(detail: string, failure?: MessageView["provider_failure"]): string {
    const provider = failure ? failure.provider_id : failureDiagnostic(detail).provider;
    return provider ? `/settings/providers?provider=${encodeURIComponent(provider)}` : "/settings/providers";
  }

  function errorSummary(detail: string, model?: string | null, interrupted = false, failure?: MessageView["provider_failure"], refusedBecause?: string | null): string {
    if (interrupted) return detail;
    // No request was made of any provider: the message was stopped on its
    // way in, and the reason is the refuser's own.
    if (refusedBecause) return `This message was refused before it reached the agent: ${refusedBecause}`;
    if (!failure && detail.startsWith("validation error: ")) return detail.slice("validation error: ".length);
    const { model: recordedModel, provider } = failure
      ? { model: failure.model, provider: failure.provider_id }
      : failureDiagnostic(detail);
    const cause = failure?.cause ?? detail;
    let reportedCause = failure?.cause;
    const jsonStart = cause.indexOf("{");
    if (jsonStart >= 0) {
      try {
        const body = JSON.parse(cause.slice(jsonStart));
        if (typeof body?.error?.message === "string" && !body.error.message.includes("{")) reportedCause = body.error.message;
        else if (body?.error) reportedCause = undefined;
      } catch { /* A cause can contain braces in ordinary text. */ }
    }
    // A server can fail with a whole web page. What came before it says how
    // the request failed; the page itself is for Full error.
    const page = reportedCause?.search(/<(?:!doctype|html|head|body)\b/i) ?? -1;
    if (page >= 0) reportedCause = reportedCause?.slice(0, page).replace(/[:\s]+$/, "");
    const route = provider ? ` to provider ${provider}` : "";
    const effectiveModel = recordedModel ?? model;
    const selection = effectiveModel ? ` using model ${effectiveModel}` : "";
    return `Request${route}${selection} failed${reportedCause ? `: ${reportedCause}` : ". See Full error for details."}`;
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
  // A message that has not gone is kept by the browser, where the browser
  // keeps anything: where it does not, the page alone holds it.
  const notSentYet = $derived($keepsBetweenVisits
    ? "Not sent yet. It will send when connected, or stay saved in this browser for you to send again if it cannot."
    : "Not sent yet. It will send when connected, or be given back here for you to send again if it cannot. This browser is storing nothing for Swage, so the message is lost if this page is closed or reloaded before then.");
  // The messages sent here that have not gone yet: each waits for the
  // conversation's connection, and no reply is being prepared for it.
  const notYetSent = $derived(stream?.awaitingConnection ?? new Set<string>());
  const requestNotYetSent = $derived(streamInView && messages.some((message) =>
    message.id === undefined && message.client_id !== undefined && notYetSent.has(message.client_id)));
  let clearFailed = $state<string | null>(null);
  async function clearSend(clientId: string): Promise<void> {
    clearFailed = null;
    if (!await streamingStore?.clearUnconfirmedSend?.(clientId)) clearFailed = clientId;
  }

  const isGenerating = $derived(isStreaming && !awaitingApproval && !stopping && !requestNotYetSent);
  // The cursor follows the answer. Active reasoning has its own indicator.
  const preparingTools = $derived(isGenerating ? stream?.preparingTools ?? [] : []);
  const preparingTool = $derived(preparingTools.map((tool) => tool.tool).join(", "));
  const running = $derived(isGenerating ? runningTool(callsOf(liveParts)) : null);
  const thinking = $derived.by(() => {
    const last = liveParts.at(-1);
    return isGenerating && !preparingTool && last?.type === "reasoning" && /\S/.test(last.text);
  });
  const liveDrawing = $derived.by(() => {
    // A refresh can bring in the saved reply before the correction's
    // receipt and the last live frame. Draw that reply only once.
    const last = messages.at(-1);
    if (stream?.turnId && last?.turn_id === stream.turnId && last.origin === "assistant"
        && last.content && !running && !thinking && last.content === textOf(liveParts)) return [];
    const drawn = drawingOf(liveParts);
    return isGenerating && !thinking && !running ? endingOnPassage(drawn) : drawn;
  });
  const preparing = $derived(isGenerating && (preparingTool || !hasReplyOutput(liveParts)) && !providerRetry);
  const preparation = $derived(preparingTool ? `Preparing ${preparingTool}`
    : stream?.compactingSince ? "Summarising conversation history" : "Preparing reply");
  // The figure beside a wait counts from when what the words name began, as
  // the gateway tells it, so every window gives the same one. Until that is
  // known the words stand alone.
  const preparingSince = $derived(preparingTools.length
    ? preparingTools.reduce((first, tool) => tool.startedAt < first ? tool.startedAt : first, preparingTools[0].startedAt)
    : stream?.compactingSince ?? stream?.turnStartedAt ?? null);
  let now = $state(Date.now());
  const waitingSeconds = $derived(preparingSince === null
    ? 0 : Math.max(0, Math.floor((now - Date.parse(preparingSince)) / 1000)));
  const preparationLabel = $derived(preparation + "…" + (waitingSeconds > 0
    ? ` ${Math.floor(waitingSeconds / 60)}:${String(waitingSeconds % 60).padStart(2, "0")}` : ""));
  $effect(() => {
    if (!preparing) return;
    now = Date.now();
    const timer = setInterval(() => { now = Date.now(); }, 1000);
    return () => clearInterval(timer);
  });

  // How a reply's turn ended, where that is said on the reply.
  const TURN_ENDINGS: Record<string, string> = {
    cancelled: "Stopped before the reply was finished.",
    interrupted: "Interrupted before the reply was finished.",
    incomplete: "The reply is incomplete.",
    failed: "The reply failed before it was finished.",
  };

  function turnEnding(message: (typeof messages)[number]): string | undefined {
    if (message.role !== "assistant") return undefined;
    return stopAccount(message) ?? TURN_ENDINGS[message.turn_state ?? ""];
  }

  // What stopped a turn, where its record says, such as a change to the
  // conversation's permissions. It is said where the stop is said, in place
  // of the bare account, and never as a failure: the turn did as it was told.
  function stopAccount(message: (typeof messages)[number]): string | undefined {
    return message.turn_state === "cancelled" ? message.failure_message ?? undefined : undefined;
  }

  // The record puts a turn's calls on its request for as long as the turn
  // has no reply to hold them. A read made while the turn ran has them there,
  // the call in hand unsettled. The running reply draws them as they happen
  // and the reply's record holds them after, so the request keeps only its
  // own words unless its turn ended with no reply.
  function turnGoesOnElsewhere(message: (typeof messages)[number]): boolean {
    if (message.role !== "user" || !message.turn_id) return false;
    return (message.turn_state != null && RUNNING_TURN_STATES.has(message.turn_state))
      || messages.some((other) => other.role === "assistant" && other.turn_id === message.turn_id);
  }

  // A recorded message as it is drawn: its passages and calls in the order
  // they happened. It holds at least one passage, and ends on one where how
  // its turn ended is said after everything else.
  function recordedDrawing(message: (typeof messages)[number]): DrawnPart[] {
    const parts = message.parts ?? [{ type: "text", text: message.content }];
    const drawn = drawingOf(turnGoesOnElsewhere(message) ? parts.filter((part) => part.type === "text") : parts);
    const closes = turnEnding(message) !== undefined || !drawn.some((part) => part.type === "text");
    return closes ? endingOnPassage(drawn) : drawn;
  }

  // A turn can be recorded across several messages. Number its folds
  // in order, independently of message IDs and the tools inside each fold.
  function foldKeys(drawn: DrawnPart[], turn: string | null | undefined, counts = new Map<string, number>()) {
    return drawn.map(part => {
      if (!turn || part.type !== "tool_calls") return undefined;
      const index = counts.get(turn) ?? 0;
      counts.set(turn, index + 1);
      return `${turn}/${index}`;
    });
  }

  const recorded = $derived.by(() => {
    const counts = new Map<string, number>();
    return messages.map((message, index) => {
      // Calls completed before a correction belong with the preceding input.
      if (isPersonsMessage(message)) {
        const active = message.turn_id && message.turn_id === stream?.turnId;
        if ((active || (message.turn_state && RUNNING_TURN_STATES.has(message.turn_state))) && !hasLaterInput(index)) return;
        const drawn = drawingOf((message.parts ?? []).filter((part) => part.type !== "text"));
        return { drawn, keys: foldKeys(drawn, message.turn_id, counts) };
      }
      if (message.role !== "assistant") return;
      const drawn = recordedDrawing(message);
      return { drawn, keys: foldKeys(drawn, message.turn_id, counts) };
    });
  });
  const liveKeys = $derived(foldKeys(liveDrawing, stream?.turnId));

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

  function beganItsTurn(message: (typeof messages)[number]): boolean {
    if (!message.turn_id) return false;
    const index = messages.indexOf(message);
    // A person's request can be without its turn's id until it is recorded.
    const answersThePerson = index > 0 && !messages[index - 1].turn_id && isPersonsMessage(messages[index - 1]);
    return !answersThePerson && messages.findIndex((other) => other.turn_id === message.turn_id) === index;
  }

  function endedWithoutReply(message: (typeof messages)[number]): boolean {
    if (message.turn_state !== "failed" && message.turn_state !== "interrupted" && message.turn_state !== "cancelled") return false;
    // A brief nobody typed, a schedule's or a delegated task, says how its
    // turn ended as a person's request does, and so does what Swage began a
    // turn of its own with. Its account of another's turn already says it.
    if (message.role !== "user" || !isLastTurnMessage(message)) return false;
    if (message.origin === "platform" && !beganItsTurn(message)) return false;
    if (!message.turn_id) {
      // A person's request settled live, before the gateway's record names
      // its turn: a reply would follow it directly.
      return isPersonsMessage(message) && messages[messages.indexOf(message) + 1]?.role !== "assistant";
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
    // An edit is sent as typed, as a new message is.
    const content = edit.content.trim() ? edit.content : "";
    void branchAt(edit.id, { content, attachments }, edit.id, submission.signal)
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
  type Resubmission = NonNullable<ReturnType<typeof turnRequest>> & { retryOf?: string };

  function retryRequest(message: (typeof messages)[number]): Resubmission | null {
    if (threadAbandoned || message.turn_state !== "failed" || !isLastTurnMessage(message)) return null;
    const input = endedWithoutReply(message) && !message.turn_id ? message : turnRequest(message);
    if (!input || attemptedSince(message, input)) return null;
    return message.turn_id ? { ...input, retryOf: message.turn_id } : input;
  }

  const ATTEMPT_SETTLED = new Set(["completed", "incomplete", "failed"]);

  // Whether the request a failed turn was for has since been sent again on
  // this thread and answered, or failed again. The offer to try again is
  // then the later failure's, or nobody's: the request has had its answer.
  // A later attempt that was stopped or cut off leaves the offer here.
  function attemptedSince(message: (typeof messages)[number], request: Pick<MessageView, "content" | "attachments">): boolean {
    const pictures = JSON.stringify(request.attachments ?? []);
    const later = messages.slice(messages.indexOf(message) + 1);
    const turns = new Set(later.flatMap((row) => row.turn_id && row.turn_id !== message.turn_id ? [row.turn_id] : []));
    return [...turns].some((turnId) => {
      const rows = later.filter((row) => row.turn_id === turnId);
      if (!rows.some((row) => ATTEMPT_SETTLED.has(row.turn_state ?? ""))) return false;
      const asked = turnRequest(rows[0]);
      return asked !== null && asked.content === request.content && JSON.stringify(asked.attachments ?? []) === pictures;
    });
  }

  // A retry names its failed attempt. Edits and Ask again already have a
  // branch ending before the request, so they send ordinary input.
  function retry(request: Resubmission, source?: SendSource) {
    const prompt = request.retryOf
      ? { content: request.content, retry_of: request.retryOf }
      : request.content;
    if (source) {
      if (sendRequest) return sendRequest(prompt, request.attachments, source);
      return streamingStore?.startTurn(prompt, undefined, undefined, undefined, request.attachments, source);
    }
    if (sendRequest) return sendRequest(prompt, request.attachments);
    if (request.attachments?.length) {
      streamingStore?.startTurn(prompt, undefined, undefined, undefined, request.attachments);
    } else {
      streamingStore?.startTurn(prompt);
    }
  }

  function shouldShowModel(role: "user" | "assistant"): boolean {
    return (
      displayPreferences.message_model_display === "all" ||
      (displayPreferences.message_model_display === "assistant" && role === "assistant")
    );
  }

  // ---- What is announced ----------------------------------------------------
  // The thread is not a live region: a reply's passage is redrawn as each
  // token arrives, and announcing that would read the reply out a fragment at
  // a time. One line is announced instead, and it changes only where a turn
  // changes state — a handful of times a turn.
  const activity = $derived(preparing ? "preparing" : running ? "running" : thinking ? "thinking" : "writing");
  const streamingStatus = $derived(
    stopping
      ? "Stopping the reply"
      : awaitingApproval
        ? "Waiting for your answer"
        : turnError
          ? errorSummary(turnError.message, undefined, liveInterruption, turnError.provider_failure)
          : providerRetry
            ? `Asking the provider again: attempt ${providerRetry.attempt} of ${providerRetry.max_retries}`
            : requestNotYetSent
              ? "Your message has not been sent yet"
            : isStreaming
              ? preparing ? preparation : running ? `Running ${displayedTool(running)}` : thinking ? "Thinking" : "Writing a reply"
              : liveParts.some((part) => part.type === "text")
                ? "Reply finished"
                : "",
  );

  // ---- The background answers the turn --------------------------------------
  // A call starting and a turn ending each stir the field once; nothing
  // moves while a reply is only being written.
  let stirredFor = { calls: 0, streaming: false };
  $effect(() => {
    const calls = liveParts.reduce((count, part) => count + (part.type === "tool_call" ? 1 : 0), 0);
    const streaming = isStreaming;
    if (calls > stirredFor.calls) stirField(0.3);
    else if (stirredFor.streaming && !streaming) stirField(0.45);
    stirredFor = { calls, streaming };
  });
</script>

<!--
  The thread is a plain region, not a log: a log is announced as it changes,
  and a reply that streams would be read out token by token. The line below
  announces only what a listener needs: that a reply started, is waiting on
  them, failed or finished.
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
  <div class="sr-only" aria-live="polite" aria-atomic="true">{streamingStatus}</div>
  {#if !hasConversation}
    <!-- A session that has not started: the page says what starts it. -->
    <div class="empty-state">
      <p class="empty-headline">New session</p>
      <p class="empty-help">Write the first message below. It starts a session in the topic chosen above.</p>
    </div>
  {:else if messages.length === 0 && !isStreaming && !store?.historyRecoveryIncomplete
    && queued.length === 0 && waiting.length === 0}
    <div class="empty-state">
      <p class="empty-headline">No messages yet</p>
      {#if !threadAbandoned}<p class="empty-help">Write a message below to begin.</p>{/if}
    </div>
  {:else}
    <div class="column">
    <!-- ---- The recorded messages ---- -->
    {#each messages as message, row (message.id ?? message.timestamp)}
      {@const isReply = message.role === "assistant"}
      {@const anchor = message.position == null ? undefined : messageAnchor(message.position, store?.activeThreadId)}
      {@const summaries = compactions.get(message)}
      {#if summaries && isReply}{@render conversationSummaries(summaries)}{/if}
      <article
        class="message"
        id={anchor}
        class:source-target={anchor !== undefined && fragment === `#${anchor}`}
        class:user={isPersonsMessage(message)}
        class:assistant={!isPersonsMessage(message)}
        class:platform={!isPersonsMessage(message) && message.role === "user"}
        class:latest={row === messages.length - 1}
        aria-label={isPersonsMessage(message) ? "Your message" : `${authorLabel(message)} message`}
      >
        <!-- Who wrote the message and when, in the margin. The author is the
             person, the assistant, or the part of the platform that composed
             it (a schedule, a delegation), never the role the model was shown,
             so a brief the platform wrote is not shown as the person's words. -->
        <header class="margin">
          <span class="role-label">{authorLabel(message)}</span>
          {#if message.id === undefined && message.client_id !== undefined && notYetSent.has(message.client_id)}
            <span class="margin-note">not sent yet</span>
          {:else}
            {@render sentAt(message.timestamp)}
          {/if}
        </header>
        <div class="body" class:route={!isPersonsMessage(message)}>
        {#if isPersonsMessage(message)}
          {@const target = message.steer_turn_id ?? (message.id && stream?.steeringTargets?.get(message.id))}
          {#if message.steering_sent_to}
            <p class="waiting-note" role="status">
              Sent to {message.steering_sent_to}. It doesn’t confirm whether the model read this message. Swage won’t send it again.
            </p>
          {:else if target && message.turn_id}
            <p class="waiting-note" role="status">
              {target === message.turn_id
                ? "Steered this turn."
                : "The turn ended before the agent got this message. Sent from the queue in a later turn."}
            </p>
          {/if}
          {#if edit && edit.id === message.id}
            <form class="edit-message" onsubmit={(event) => {
              event.preventDefault();
              submitEdit(message.attachments);
            }}>
              <textarea class="input" aria-label="Edit message" rows="3" bind:this={editField} bind:value={edit.content}
                onkeydown={(event) => editKeydown(event, message.attachments)}></textarea>
              {@render attachedImages(message.attachments)}
              <div class="edit-actions">
                <button type="submit" class="btn small primary reactive"
                  disabled={!canContinueOnBranch || !(edit.content.trim() || message.attachments?.length)}
                >Send edited message</button>
                <button type="button" class="btn small quiet" onclick={cancelEdit}>Cancel</button>
              </div>
            </form>
          {:else}
            <div class="message-content user-content slip">
              {message.content}
              {@render attachedImages(message.attachments)}
            </div>
            {#if message.id === undefined && message.client_id !== undefined && notYetSent.has(message.client_id)}
              <p class="waiting-note" role="status">{notSentYet} Click Stop to cancel sending it.</p>
            {/if}
          {/if}
        {:else}
          <!-- A reply is drawn as it happened: each passage, and between
               passages the calls made there, folded into one line. What a
               call left to open stands under its run, never inside it. -->
          {@const drawn = recorded[row]?.drawn ?? recordedDrawing(message)}
          {@const opened = openableByRun(drawn)}
          {#each drawn as part, index (index)}
            {#if part.type === "board_post"}
              {@render boardPost(part)}
            {:else if part.type === "tool_calls"}
              <ToolCallGroup entries={part.entries} turnId={message.turn_id ?? undefined} foldKey={recorded[row]?.keys[index]} awaitsRecord={message.id === undefined} />
              {@render openable(opened.get(index))}
            {:else}
              <div
                class="message-content assistant-content markdown-body prose-tables"
                class:interrupted={turnEnding(message) !== undefined}
              >
                {#if shouldRenderMarkdown}
                  <!-- The rendered passage is sanitised by renderMarkdown. -->
                  <!-- eslint-disable-next-line svelte/no-at-html-tags -->
                  {@html renderMarkdown(part.text)}
                {:else}
                  <div class="plain-body">{part.text}</div>
                {/if}
              </div>
              <!-- How the turn ended is said on its reply, after all of it.
                   A platform account of the same turn says it in its own
                   words. -->
              {#if index === drawn.length - 1 && turnEnding(message)}
                <p class="turn-note" class:stopped={message.turn_state === "cancelled"}>{turnEnding(message)}</p>
              {/if}
            {/if}
          {/each}
        {/if}
        {#if message.workflow_run_id}
          {#key message.workflow_run_id}
            <WorkflowRunStanding runId={message.workflow_run_id} notice />
          {/key}
        {/if}
        {#if message.origin === "platform" && message.turn_state === "refused" && streamingStore && !threadAbandoned}
          {@const input = turnRequest(message)}
          {#if input !== null}
            <button class="text-btn" disabled={isStreaming} onclick={() => retry(input)}>Send again</button>
          {/if}
        {/if}
        {#if isPersonsMessage(message)}
          {#each recorded[row]?.drawn ?? [] as part, index (index)}
            {#if part.type === "board_post"}
              {@render boardPost(part)}
            {:else if part.type === "tool_calls"}
              <div class="route unanswered">
                <ToolCallGroup entries={part.entries} turnId={message.turn_id ?? undefined} foldKey={recorded[row]?.keys[index]} />
                {@render openable(openableResults(callsOf(part.entries)))}
              </div>
            {/if}
          {/each}
        {/if}
        {#if endedWithoutReply(message)}
          {#if message.turn_state !== "failed" || !message.failure_message}
            <p class="turn-note" class:stopped={message.turn_state === "cancelled"}>
              {message.turn_state === "cancelled" ? stopAccount(message) ?? "Stopped before a reply." : message.turn_state === "interrupted" ? "Interrupted before a reply." : "The turn failed before a reply."}
            </p>
          {/if}
        {/if}
        {#each message.step_failure_notices ?? [] as notice}
          {#if notice !== message.failure_message}
            <p class="turn-note">{notice}</p>
          {/if}
        {/each}
        {#if message.failure_message && message.turn_state !== "cancelled" && isLastTurnMessage(message)}
          {@render failureNotice(message.failure_message, message.model, retryRequest(message), message.turn_state === "interrupted", message.provider_failure, message.refused_because)}
        {/if}
        {#if !message.failure_message && retryRequest(message) !== null && !isStreaming}
          <button class="text-btn" onclick={() => retry(retryRequest(message)!)}>Try again</button>
        {/if}
        <!-- ---- What can be done with this message, and what it ran on ---- -->
        {#if !edit || edit.id !== message.id}
          {@const id = message.id}
          {@const askFrom = store?.branchFrom && isReply && streamingStore && lastReplyOfTurn(message) ? turnInputs(message)[0]?.id : undefined}
          {@const request = askFrom ? turnRequest(message) : null}
          {@const showsModel = shouldShowModel(message.role) && !!message.model}
          {@const opensRecord = !!message.turn_id && opensTurnRecord(message)}
          {#if message.content || showsModel || opensRecord || (store?.branchFrom && (id || request))}
            <div class="colophon message-actions">
              {#if message.content}<CopyMessage {actions} text={message.content} />{/if}
              {#if showsModel}<span class="tag message-model">{message.model}</span>{/if}
              {#if message.turn_id && opensRecord}
                <!-- Everything the model was given for this turn is one click away. -->
                <TurnContextInspectorTrigger
                  turnId={message.turn_id}
                  label="Turn context"
                  presentation="message"
                  {inspectorTarget}
                />
              {/if}
              {#if store?.branchFrom}
                {#if id && streamingStore && isPersonsMessage(message)}
                  <button class="text-btn" disabled={!canContinueOnBranch}
                    onclick={() => openEdit(id, message.submitted_content ?? message.content)}>Edit message</button>
                {/if}
                {#if askFrom && request}
                  <button class="text-btn" disabled={!canContinueOnBranch}
                    onclick={() => branchAt(askFrom, request, id ?? message.timestamp)}>Ask again</button>
                {/if}
                {#if id}
                  <button class="text-btn" disabled={branching} aria-label="Branch from this message"
                    onclick={() => branchAt(id)}>Branch from here</button>
                {/if}
              {/if}
            </div>
          {/if}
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
        {#if branchError && branchError.messageId === (message.id ?? message.timestamp)}
          <p class="thread-action-error" role="alert">{branchError.detail}</p>
        {/if}
        </div>
      </article>
      {#if summaries && !isReply}{@render conversationSummaries(summaries)}{/if}
    {/each}

    <!-- ---- The running reply, drawn as its frames arrive: each passage and
         each run of calls where it happened, as its record will be drawn ---- -->
    {#if liveDrawing.length > 0}
      {@const opened = openableByRun(liveDrawing)}
      {@const replyText = textOf(liveParts)}
      <article class="message assistant streaming" class:generating={isGenerating} aria-label="Assistant message">
        <header class="margin">
          <span class="role-label">Assistant</span>
          {#if isGenerating}<span class="margin-note live">{activity}</span>{/if}
        </header>
        <div class="body route">
        {#each liveDrawing as part, index (index)}
          {#if part.type === "board_post"}
            {@render boardPost(part)}
          {:else if part.type === "tool_calls"}
            <ToolCallGroup entries={part.entries} turnId={stream?.turnId ?? undefined} foldKey={liveKeys[index]} thinking={thinking && index === liveDrawing.length - 1} live awaitsRecord />
            {@render openable(opened.get(index))}
          {:else if part.text || !preparing}
            <div class="message-content assistant-content markdown-body prose-tables">
              {#if shouldRenderMarkdown}
                <StreamedPassage text={part.text} render={renderMarkdown} />
              {:else}
                <div class="plain-body">{part.text}</div>
              {/if}

              {#if isGenerating && !preparing && index === liveDrawing.length - 1}
                <!-- Where the reply is being written. Decoration only. -->
                <span class="cursor" aria-hidden="true"></span>
              {/if}
            </div>
          {/if}
        {/each}
        {#if replyText}
          <div class="colophon message-actions"><CopyMessage {actions} text={replyText} /></div>
        {/if}
        {#if preparing}
          <div class="preparation">
            {#if preparingTools.length}
              {#key conversationInView}
                <ToolPreparation label={preparationLabel} tools={preparingTools} watch={stream?.watchToolArguments} />
              {/key}
            {:else}
              {preparationLabel}
            {/if}
          </div>
        {/if}
        </div>
      </article>
    {/if}

    {#if providerRetry}
      <p class="notice warning inline-retry" role="status">
        <span>
          {providerRetry.status === "waiting"
            ? `Waiting ${retryWaitSeconds}s before asking ${providerRetry.provider} again.`
            : providerRetry.status === "resuming"
              ? `Asking ${providerRetry.provider} again.`
              : `${providerRetry.provider} did not answer.`}
          Attempt {providerRetry.attempt} of {providerRetry.max_retries}.
        </span>
      </p>
    {/if}

    {#if store?.historyRecoveryIncomplete}
      <div class="notice warning" role="status">
        <span>Some messages in this session could not be loaded, so the history or queue may be incomplete.</span>
        {#if store.selectThread}
          <button type="button" class="text-btn" onclick={() => store?.selectThread?.(store.activeThreadId ?? null)}>Reload</button>
        {/if}
      </div>
    {/if}

    <!-- ---- A failure of the running turn, after whatever it wrote ---- -->
    {#if turnError && !recordedFailure}
      {@render failureNotice(turnError.message, undefined, null, liveInterruption, turnError.provider_failure)}
    {/if}

    <!-- ---- Messages held until the agent can take them ---- -->
    {#each queued as held, index (held.id)}
      <article class="message queued" class:user={held.origin === "user"} aria-label="Queued message">
        <header class="margin">
          <span class="role-label">{authorLabel({ role: "user", origin: held.origin })}</span>
          <span class="margin-note" role="status">{held.interrupt_turn_id && !queueStands
            ? "first after this turn stops" : held.steer_turn_id && !queueStands &&
            (!stream?.turnId || held.steer_turn_id === stream.turnId)
            ? "waiting to steer this turn" : "held for the next turn"}</span>
        </header>
        <div class="body">
          {@render pendingMessage(held.content, held.attachments)}
          {#if queueStands && index === queued.length - 1}
            <p class="waiting-note" role="status">
              {queued.length === 1
                ? "This message has not been sent. Your next message sends it too."
                : `These ${queued.length} messages have not been sent. Your next message sends them too.`}
            </p>
          {/if}
        </div>
      </article>
    {/each}
    <!-- Sent while the turn runs, and not yet held or run by the gateway. -->
    {#each waiting as send (send.client_id)}
      <article class="message queued user" aria-label="Waiting message">
        <header class="margin">
          <span class="role-label">You</span>
          <span class="margin-note">{
            send.unconfirmed ? (send.mayHaveArrived ? "delivery uncertain" : "not sent")
              : send.checkingDelivery ? "checking delivery"
              : notYetSent.has(send.client_id) ? "not sent yet"
              : send.steer_turn_id ? "sending to this turn" : "sending"
          }</span>
        </header>
        <div class="body">
          {@render pendingMessage(send.content, send.attachments)}
          {#if notYetSent.has(send.client_id)}
            <p class="waiting-note" role="status">{notSentYet}</p>
          {/if}
          {#if send.unconfirmed}
            <p class="waiting-note" role="status">{send.unconfirmed}</p>
            <div class="error-actions">
              {#if !threadAbandoned}
                <button type="button" class="text-btn" disabled={Boolean(sendBlockedReason?.())} onclick={() => {
                  if (sendBlockedReason?.()) return;
                  retry(
                    { content: send.content, attachments: send.attachments, retryOf: send.retry_of },
                    { replaces: send.client_id },
                  );
                }}>Send again</button>
              {/if}
              <button type="button" class="text-btn"
                onclick={() => clearSend(send.client_id)}>Clear</button>
              {#if clearFailed === send.client_id}
                <span role="alert">Your browser could not clear this message. Free some space and try again.</span>
              {/if}
            </div>
          {/if}
        </div>
      </article>
    {/each}
    </div>
  {/if}
</div>

{#snippet conversationSummaries(records: ConversationCompaction[])}
  {#each records as record (record.sequence)}
    <details class="compaction">
      <summary>Conversation compacted · before round {record.round}</summary>
      <p>{record.reason}</p>
      <h3>Summary {record.sequence}</h3>
      <p>{record.summary}</p>
      {#if record.account}
        <h3>Account of the conversation so far</h3>
        <p>{record.account}</p>
      {/if}
    </details>
  {/each}
{/snippet}

{#snippet pendingMessage(content: string, attachments: MessageAttachment[] | null | undefined)}
  <div class="message-content user-content slip queued-content">{content}{@render attachedImages(attachments)}</div>
  {#if content}
    <div class="colophon message-actions"><CopyMessage {actions} text={content} /></div>
  {/if}
{/snippet}

<!-- When a message was sent: the time, and the day where it was not today. -->
{#snippet sentAt(timestamp: string)}
  {@const sent = new Date(timestamp)}
  {#if !Number.isNaN(sent.getTime())}
    <time datetime={timestamp} title={sent.toLocaleString()}>{clockTime(sent)}</time>
  {/if}
{/snippet}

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

<!-- What a run of calls left to open: a surface, a workflow run, a page. -->
{#snippet openable(results: OpenableResult[] | undefined)}
  {#each results ?? [] as result (result.href)}
    <a class="plate reactive" href={replyHref(result.href)}>
      <span class="plate-mark" aria-hidden="true">
        <Icon name={result.kind === "surface" ? "surfaces" : result.kind === "workflow_run" ? "activity" : "link"} size={1.1} />
      </span>
      <span class="plate-text">
        <span class="plate-title">{openableTitle(result)}</span>
        <span class="plate-kind">{OPENABLE_KINDS[result.kind]}{#if result.workflowRunId}<WorkflowRunStanding runId={result.workflowRunId} />{/if}</span>
      </span>
      <span class="plate-open" aria-hidden="true"><Icon name="external" size={0.85} /></span>
    </a>
  {/each}
{/snippet}

{#snippet failureNotice(detail: string, model: string | null | undefined, request: Resubmission | null, interrupted = false, failure?: MessageView["provider_failure"], refusedBecause?: string | null)}
  <div class="turn-error" role="alert">
    <span class="error-icon" aria-hidden="true"><Icon name="alert" /></span>
    <div class="error-message">
      <p>{errorSummary(detail, model, interrupted, failure, refusedBecause)}</p>
      <div class="error-actions">
        {#if request !== null}
          <button class="text-btn" disabled={isStreaming} onclick={() => retry(request)}>Try again</button>
        {/if}
        {#if !interrupted && !refusedBecause}
          <a class="text-btn" href={providerSettingsLink(detail, failure)}>Provider settings</a>
        {/if}
      </div>
      <details><summary>Full error</summary><pre>{detail}</pre></details>
    </div>
  </div>
{/snippet}

<div class="turn-context-inspector-outlet" bind:this={inspectorTarget}></div>

{#snippet boardPost(post: Extract<DrawnPart, { type: "board_post" }>)}
  <aside class="board-post">
    <strong>{post.private ? "Private message" : "Board post"} from {post.author}</strong>
    {#if post.unconfirmed}<p>Delivery to the model wasn’t confirmed.</p>{/if}
    {#if post.changed}<p>A plugin changed this before it was sent, so it isn’t quite what they wrote.</p>{/if}
    {#if post.partial}<p>{post.text ? "Only the beginning was sent." : "Only a notice was sent."}</p>{/if}
    {#if post.text}<div class="plain-body">{post.text}</div>{/if}
  </aside>
{/snippet}

<style>
  .board-post {
    border-inline-start: 2px solid currentColor;
    padding-inline-start: 1em;
    overflow-wrap: anywhere;
  }

  /* The thread scrolls inside the page; the column in it holds a reading
     measure and is centred, so the margin labels sit beside it. */
  .message-display {
    container-type: inline-size;
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: var(--space-6) var(--space-5) calc(var(--space-7) + var(--question-height, 0px));
    scrollbar-gutter: stable;
  }

  .column {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: var(--space-6);
    max-width: calc(var(--measure) + 5.75rem);
    margin: 0 auto;
  }

  :global(body.density-compact) .column {
    gap: var(--space-5);
  }

  /* ---- Nothing to show yet --------------------------------------------- */

  .empty-state {
    display: grid;
    place-content: center;
    justify-items: center;
    gap: var(--space-2);
    min-height: 100%;
    text-align: center;
  }

  .empty-headline {
    font-size: var(--font-title-3);
    font-weight: 500;
    letter-spacing: -0.01em;
  }

  .empty-help {
    max-width: 36ch;
    color: var(--ink-mute);
    font-size: var(--font-body-md);
    line-height: 1.55;
  }

  .compaction {
    border-block: 1px solid var(--rule-soft);
    overflow-wrap: anywhere;
    font-size: var(--font-body-sm);
    line-height: 1.55;
  }

  .compaction summary {
    padding-block: var(--space-2);
    color: var(--ink-soft);
    cursor: pointer;
  }

  .compaction h3 {
    font-size: inherit;
    font-weight: 500;
  }

  .compaction p {
    margin: 0 0 var(--space-3);
    white-space: pre-wrap;
  }

  /* ---- A message: who and when in the margin, the words beside it ------ */

  .message {
    display: grid;
    grid-template-columns: 4.5rem minmax(0, 1fr);
    gap: 0 1.25rem;
    align-items: start;
  }

  .message.source-target {
    outline: 1px solid var(--rule-strong);
    outline-offset: 0.5rem;
    scroll-margin-block-start: 1rem;
  }

  .margin {
    display: grid;
    justify-items: end;
    gap: 0.3rem;
    padding-top: 0.2rem;
    text-align: right;
  }

  .role-label {
    color: var(--ink-soft);
    font-size: var(--font-label-md);
    font-weight: 500;
    line-height: 1.2;
  }

  .message.user .role-label {
    color: var(--ink);
  }

  .margin time,
  .margin-note {
    color: var(--ink-mute);
    font-family: var(--font-mono);
    font-size: var(--font-label-sm);
    line-height: 1.3;
  }

  .margin-note {
    color: var(--warning);
  }

  .preparation {
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    font-variant-numeric: tabular-nums;
  }

  .margin-note.live {
    color: var(--accent-text);
  }

  .body {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 0.8rem;
    min-width: 0;
  }

  /* A reply is a route: a line down its side, a mark on it at each run of calls. */
  .route {
    --rail-offset: 1.25rem;
    padding-left: var(--rail-offset);
    border-left: 1px solid var(--rule-soft);
  }

  .route.unanswered {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 0.8rem;
  }

  /* While the reply is written its line ends in a mark that breathes. */
  .streaming.generating .route {
    border-image: linear-gradient(var(--rule-soft) calc(100% - 2.75rem), var(--accent)) 1;
  }

  /* On a narrow page the margin lies over the message instead of beside it. */
  @container (max-width: 38rem) {
    .message {
      grid-template-columns: minmax(0, 1fr);
      gap: 0.4rem;
    }

    .margin {
      display: flex;
      align-items: baseline;
      justify-items: start;
      gap: 0.6rem;
      padding-top: 0;
      text-align: left;
    }
  }

  /* ---- The person's message: a slip ------------------------------------ */

  .slip {
    justify-self: start;
    max-width: min(100%, 38rem);
    padding: 0.65rem 0.9rem;
    border: var(--border);
    border-left: 2px solid var(--ink-soft);
    border-radius: 0 var(--radius) var(--radius) 0;
    background: var(--surface-2);
    font-size: var(--font-reading);
    line-height: 1.55;
    /* What the person typed keeps its line breaks. */
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  /* Held for the next turn: the person's words, not yet taken up. */
  .queued .slip {
    border-style: dashed;
    background: none;
    color: var(--ink-soft);
  }

  .waiting-note {
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .attached-images {
    display: flex;
    flex-wrap: wrap;
    gap: 0.4rem;
    margin-top: 0.5rem;
  }

  .attached-image {
    max-width: 10rem;
    max-height: 7.5rem;
    object-fit: contain;
    border: var(--border);
  }

  .edit-message {
    display: grid;
    gap: 0.5rem;
    max-width: 38rem;
  }

  .edit-message textarea {
    resize: vertical;
    font-size: var(--font-reading);
    line-height: 1.55;
  }

  .edit-actions {
    display: flex;
    gap: 0.5rem;
  }

  /* ---- A reply's passages ---------------------------------------------- */

  .assistant-content {
    min-width: 0;
    color: var(--ink);
    font-size: var(--font-reading);
    line-height: 1.65;
    overflow-wrap: anywhere;
  }

  /* What the platform wrote reads a step back from the assistant's reply. */
  .message.platform .assistant-content {
    color: var(--ink-soft);
  }

  .plain-body {
    max-width: var(--measure);
    white-space: pre-wrap;
  }

  /* Where the reply is being written. */
  .cursor {
    display: inline-block;
    width: 2px;
    height: 1.05em;
    margin-left: 2px;
    vertical-align: -0.16em;
    background: var(--accent);
    animation: nib 1s steps(2, jump-none) infinite;
  }

  @keyframes nib {
    50% { opacity: 0.15; }
  }

  .turn-note {
    color: var(--error);
    font-size: var(--font-body-sm);
  }

  /* A Stop is somebody's choice, not a failure. */
  .turn-note.stopped {
    color: var(--ink-mute);
  }

  /* ---- What a run left to open ----------------------------------------- */

  .plate {
    justify-self: start;
    display: grid;
    grid-template-columns: auto minmax(0, 1fr) auto;
    align-items: center;
    gap: 0.75rem;
    min-width: min(100%, 18rem);
    max-width: min(100%, 30rem);
    padding: 0.55rem 0.75rem;
    border: var(--border-strong);
    border-radius: var(--radius);
    background: var(--surface);
    color: var(--ink);
    text-decoration: none;
    transition: border-color 0.15s, translate 0.2s var(--ease-spring);
  }

  .plate:hover {
    border-color: var(--accent);
  }

  .plate:active {
    translate: 0 1px;
  }

  .plate-mark {
    display: grid;
    place-items: center;
    width: 2rem;
    height: 2rem;
    border: var(--border);
    background: var(--hatch);
    color: var(--ink-soft);
  }

  .plate-text {
    display: grid;
    gap: 0.15rem;
    min-width: 0;
  }

  .plate-title {
    overflow: hidden;
    font-size: var(--font-body-md);
    font-weight: 500;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .plate-kind {
    color: var(--ink-mute);
    font-family: var(--font-mono);
    font-size: var(--font-label-sm);
    letter-spacing: 0.08em;
    text-transform: uppercase;
  }

  .plate-open {
    display: inline-flex;
    color: var(--ink-mute);
  }

  .plate:hover .plate-open {
    color: var(--accent-text);
  }

  /* ---- What can be done with a message --------------------------------- */

  .colophon {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 0.3rem 1rem;
    min-height: 1.375rem;
    transition: opacity 0.15s;
  }

  .colophon :global(.context-link) {
    color: var(--ink-soft);
    font-size: var(--font-label-md);
  }

  /* With a pointer that hovers, the actions of earlier messages wait until
     the message is pointed at or holds the focus; they keep their place, so
     nothing moves when they show. */
  @media (hover: hover) {
    .message:not(.latest):not(:hover):not(:focus-within) .colophon {
      opacity: 0;
    }

    :global(body.contrast-more) .message .colophon {
      opacity: 1;
    }
  }

  .thread-action-error {
    color: var(--error);
    font-size: var(--font-label-md);
  }

  /* ---- A turn that failed ---------------------------------------------- */

  .turn-error {
    display: flex;
    align-items: flex-start;
    gap: 0.6rem;
    max-width: var(--measure);
    padding: 0.65rem 0.85rem;
    border-left: 2px solid var(--error);
    background: var(--surface);
    font-size: var(--font-body-sm);
    line-height: 1.5;
    overflow-wrap: anywhere;
  }

  .error-icon {
    flex: none;
    display: inline-flex;
    padding-top: 0.15rem;
    color: var(--error);
  }

  .error-message {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 0.45rem;
    min-width: 0;
  }

  .error-actions {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 0.3rem 1rem;
  }

  .error-message summary {
    color: var(--ink-mute);
    font-size: var(--font-label-md);
    cursor: pointer;
  }

  .error-message pre {
    margin-top: 0.4rem;
    color: var(--ink-soft);
    font-family: var(--font-mono);
    font-size: var(--font-label-md);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  .inline-retry {
    justify-self: start;
  }

  /* ---- Rendered Markdown ------------------------------------------------ */
  /* These reach into rendered output, which carries no scoping class. */

  .markdown-body :global(p) {
    margin: 0 0 0.8em;
  }

  .markdown-body :global(> :last-child) {
    margin-bottom: 0;
  }

  .markdown-body :global(> :first-child) {
    margin-top: 0;
  }

  .markdown-body :global(h1),
  .markdown-body :global(h2),
  .markdown-body :global(h3),
  .markdown-body :global(h4) {
    margin: 1.3em 0 0.45em;
    color: var(--ink);
    font-weight: 600;
    line-height: 1.25;
    letter-spacing: -0.01em;
  }

  .markdown-body :global(h1) { font-size: 1.3em; }
  .markdown-body :global(h2) { font-size: 1.16em; }
  .markdown-body :global(h3) { font-size: 1.05em; }
  .markdown-body :global(h4) { font-size: 1em; color: var(--ink-soft); }

  .markdown-body :global(strong) {
    font-weight: 600;
  }

  .markdown-body :global(ul),
  .markdown-body :global(ol) {
    margin: 0.5em 0 0.8em;
    padding-left: 1.4em;
  }

  .markdown-body :global(li) {
    margin: 0.25em 0;
  }

  .markdown-body :global(li::marker) {
    color: var(--ink-mute);
  }

  .markdown-body :global(code) {
    padding: 0.08em 0.35em;
    border: var(--border);
    border-radius: var(--radius);
    background: var(--surface-2);
    font-family: var(--font-mono);
    font-size: 0.86em;
  }

  .markdown-body :global(pre) {
    margin: 0.8em 0;
    padding: 0.75rem 1rem;
    overflow-x: auto;
    border-left: 2px solid var(--ink-faint);
    background: var(--surface);
    font-family: var(--font-mono);
    line-height: 1.6;
  }

  .markdown-body :global(pre code) {
    padding: 0;
    border: none;
    background: none;
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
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
    margin: 0.8em 0;
    padding-left: 1em;
    border-left: 2px solid var(--rule-strong);
    color: var(--ink-soft);
  }

  .markdown-body :global(a) {
    color: var(--accent-text);
    text-decoration: underline;
    text-decoration-color: color-mix(in srgb, var(--accent-text) 45%, transparent);
    text-decoration-thickness: 1px;
    text-underline-offset: 0.18em;
  }

  .markdown-body :global(a:hover) {
    text-decoration-color: currentColor;
  }

  .markdown-body :global(hr) {
    margin: 1.2em 0;
    border: none;
    border-top: var(--border);
  }

  /* Prose holds a reading measure; tables and code take the column's width.
     A table wider than the column scrolls inside itself, as code does,
     so it neither breaks its cells mid-word nor widens the reply. */
  .markdown-body :global(p),
  .markdown-body :global(ul),
  .markdown-body :global(ol),
  .markdown-body :global(h1),
  .markdown-body :global(h2),
  .markdown-body :global(h3),
  .markdown-body :global(h4),
  .markdown-body :global(blockquote) {
    max-width: var(--measure);
  }

  .markdown-body :global(table) {
    display: block;
    overflow-x: auto;
    width: max-content;
    max-width: 100%;
  }

  .markdown-body :global(th),
  .markdown-body :global(td) {
    word-break: normal;
    overflow-wrap: normal;
  }
</style>
