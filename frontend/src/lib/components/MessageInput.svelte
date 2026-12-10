<!--
  Message input with send/stop toggle — handles text entry and submission.
  Delegates sends to the streaming store; attaches images to the next message and registers
  files and folders as the session's reference material through the materials API.
-->
<script lang="ts">
  import { tick } from "svelte";
  import { randomUuid } from "../random-uuid";
  import { archiveMaterial, createMaterial, listSessionMaterials } from "../api/materials";
  import type { MessageAttachment } from "../protocol/MessageAttachment";
  import type { RefusedSend, StreamingStore } from "../stores/streaming";
  import type { EffectiveAgentDefinitionResponse } from "../protocol/EffectiveAgentDefinitionResponse";
  import type { Effort } from "../protocol/Effort";
  import AgentPicker from "./AgentPicker.svelte";

  interface Props {
    // Injected by App.svelte once all stores are wired.
    store?: StreamingStore;
    selectedModelId?: string | null;
    modelOptions?: string[];
    /** The name each model's listing gives it, by catalogue key; a model without one is shown by its key. */
    modelNames?: Record<string, string>;
    /** The conversation's own model where the catalogue no longer offers it. */
    unavailableModel?: string | null;
    unmatchedModel?: string | null;
    switchedOffModels?: string[];
    modelCatalogueReady?: boolean;
    topicConfigurationError?: string | null;
    onNavigate?: (path: string) => void;
    agentDefinitions?: EffectiveAgentDefinitionResponse[];
    canSelectAgent?: boolean;
    selectedAgentId?: string;
    sessionId?: string | null;
    threadId?: string | null;
    followDefault?: boolean;
    onRefreshModels?: () => void;
  }

  let {
    store,
    selectedModelId = null,
    modelOptions = [],
    modelNames = {},
    unavailableModel = null,
    unmatchedModel = null,
    switchedOffModels = [],
    modelCatalogueReady = false,
    topicConfigurationError = null,
    onNavigate,
    agentDefinitions = [],
    canSelectAgent = false,
    selectedAgentId = $bindable(""),
    sessionId = null,
    threadId = null,
    followDefault = false,
    onRefreshModels,
  }: Props = $props();

  let modelOverride = $state("");
  const hasNoConfiguredModels = $derived(modelCatalogueReady && modelOptions.length === 0);
  const offeredOverride = $derived(modelOptions.includes(modelOverride) ? modelOverride : "");
  const missingModel = $derived(modelOverride ? (offeredOverride ? null : modelOverride) : unavailableModel);
  const modelChoiceNeeded = $derived(missingModel !== null);
  const modelSwitchedOff = $derived(missingModel !== null && switchedOffModels.includes(missingModel));
  const modelUnavailable = $derived(topicConfigurationError !== null || hasNoConfiguredModels || modelChoiceNeeded);
  const canAttach = $derived(Boolean(sessionId) || (!modelUnavailable && modelOptions.length > 0));

  /** Each model by its listing's name, with its key beside a name two models share. */
  const modelLabels = $derived.by(() => {
    const named = modelOptions.map((id) => modelNames[id]).filter(Boolean);
    return Object.fromEntries(modelOptions.map((id) => {
      const name = modelNames[id];
      if (!name) return [id, id];
      return [id, named.filter((other) => other === name).length > 1 ? `${name} (${id})` : name];
    })) as Record<string, string>;
  });
  const stream = $derived(store?.streamFor?.(sessionId));
  const isStreamingHere = $derived(stream?.isStreaming ?? store?.isStreaming ?? false);
  const stopping = $derived(stream?.stopRequested ?? false);

  // Local draft content — cleared after every successful send.
  let content = $state("");
  const preferredModel = $derived(canSelectAgent
    ? agentDefinitions.find((definition) => definition.id === selectedAgentId)?.model_id
    : undefined);
  const modelFallback = $derived(modelChoiceNeeded ? "" : preferredModel && modelOptions.includes(preferredModel)
    ? preferredModel
    : selectedModelId ?? modelOptions[0] ?? "");
  const selectedModel = $derived(offeredOverride || (followDefault ? "" : modelFallback));
  let modelSessionId = $state<string | null | undefined>(undefined);
  let modelAgentId = $state<string | undefined>(undefined);

  // The composer's attachments. Images are a draft that travels with the
  // next message. Files, and the text files of a chosen folder, register at
  // once as the session's reference material, so the list below the field
  // is the session's active material, each removable.
  type DraftImage = { name: string; url: string };
  let images = $state<DraftImage[]>([]);
  let materials = $state<{ id: string; title: string }[]>([]);
  let attachmentError = $state<string | null>(null);
  let attachmentNotice = $state<string | null>(null);
  let pendingReads = $state(0);
  let sending = $state(false);
  let refusal = $state<{ sessionId: string; threadId: string | null; reason: string } | null>(null);
  const refusedHere = $derived((stream?.refusedSends ?? []).filter((send) => send.thread_id === threadId));

  function restoreSend(send: RefusedSend): void {
    if (!sessionId) return;
    refusal = { sessionId, threadId, reason: send.reason };
    content = [content, send.content].filter(Boolean).join("\n\n");
    images = [...images, ...(send.attachments ?? []).map(({ url }, index) => ({
      name: `Attachment ${images.length + index + 1}`, url,
    }))];
    store?.takeRefusedSend?.(sessionId, send.client_id);
  }

  $effect(() => {
    const send = refusedHere[0];
    if (send && !sending && !content && !images.length) restoreSend(send);
  });
  let fileInput: HTMLInputElement | undefined = $state();
  let folderInput: HTMLInputElement | undefined = $state();
  let attachmentScope = $state<string | null | undefined>(undefined);
  // Bumped whenever the composer moves to another session; work begun for
  // the previous one checks it and stops.
  let attachmentGeneration = 0;
  // A session this composer is creating keeps the draft. While the creation
  // is outstanding, a move from no session to some session keeps it
  // provisionally (`provisionalSession`); when the creation settles, the
  // draft stays only if that session is the one created. A creation that
  // settles before its session arrives leaves the id it awaits in
  // `awaitedSession`. Any other move clears the draft.
  let creatingSession = false;
  let provisionalSession: string | null = null;
  let awaitedSession: string | null = null;

  // A folder brings in its text files only, and never a whole tree of them.
  const FOLDER_FILE_LIMIT = 500;
  const MATERIAL_BYTE_LIMIT = 1024 * 1024;

  $effect(() => {
    if (attachmentScope === sessionId) return;
    const fromNoSession = !attachmentScope && !!sessionId;
    attachmentScope = sessionId;
    if (fromNoSession && sessionId === awaitedSession) {
      awaitedSession = null;
    } else if (fromNoSession && creatingSession) {
      provisionalSession = sessionId;
    } else {
      provisionalSession = null;
      awaitedSession = null;
      clearDraft();
    }
    if (sessionId) void loadMaterials(sessionId, attachmentGeneration);
  });

  function clearDraft(): void {
    attachmentGeneration += 1;
    images = [];
    materials = [];
    attachmentError = null;
    attachmentNotice = null;
  }

  // A creation this composer started has settled with `created`, the new
  // session's id, or null when none was created.
  function settleCreation(created: string | null): void {
    creatingSession = false;
    if (provisionalSession !== null) {
      const kept = provisionalSession === created;
      provisionalSession = null;
      if (!kept) {
        clearDraft();
        if (sessionId) void loadMaterials(sessionId, attachmentGeneration);
      }
    } else if (created && sessionId !== created) {
      awaitedSession = created;
    }
  }

  async function loadMaterials(target: string, generation: number): Promise<void> {
    try {
      const listed = (await listSessionMaterials(target))
        .filter((material) => material.status === "active")
        .map(({ id, title }) => ({ id, title }));
      if (generation !== attachmentGeneration) return;
      // Material registered while the list was loading stays shown.
      materials = [...listed, ...materials.filter((own) => !listed.some((m) => m.id === own.id))];
    } catch (error) {
      // Not something the person did: said beside the list, not as an alert.
      if (generation === attachmentGeneration) attachmentNotice = `Could not list this session's files: ${describe(error, "the gateway did not answer")}`;
    }
  }

  function describe(error: unknown, fallback: string): string {
    return error instanceof Error ? error.message : fallback;
  }

  function readFile(file: File, image: boolean): Promise<string> {
    return new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(String(reader.result));
      reader.onerror = () => reject(new Error(`Could not read ${file.name}.`));
      if (image) reader.readAsDataURL(file);
      else reader.readAsText(file);
    });
  }

  function isImage(file: File): boolean {
    return ["image/png", "image/jpeg"].includes(file.type);
  }

  function materialMimeType(name: string, type: string): string {
    if (/\.(md|markdown)$/i.test(name)) return "text/markdown";
    return type.startsWith("text/") ? type : "text/plain";
  }

  // The session files register against: the one in view, or one created
  // for them when the composer stands on none.
  async function targetSession(): Promise<string | null> {
    if (sessionId) return sessionId;
    if (!canAttach) throw new Error("Choose an available model to start a conversation for this attachment.");
    creatingSession = true;
    const created = await store?.ensureConversation?.(offeredOverride || null, selectedAgentId || null, selectedEffort || null) ?? null;
    await tick();
    settleCreation(created);
    return created;
  }

  // Registers one file against `target`. The list takes it only while the
  // composer still stands where the attach began.
  async function register(generation: number, target: string, title: string, path: string, file: File, body: string): Promise<void> {
    const segments = path.split("/").map((segment) => segment.replace(/[^a-zA-Z0-9._-]/g, "-"));
    const registered = await createMaterial({
      scope_kind: "session",
      session_id: target,
      title,
      relative_path: `composer/${randomUuid()}/${segments.join("/")}`,
      mime_type: materialMimeType(file.name, file.type),
      content_text: body,
    });
    if (generation !== attachmentGeneration) return;
    materials = [...materials, { id: registered.id, title: registered.title }];
  }

  async function attachFiles(files: File[]): Promise<void> {
    const generation = attachmentGeneration;
    attachmentError = null;
    attachmentNotice = null;
    pendingReads += 1;
    const errors: string[] = [];
    let target: string | null = null;
    try {
      for (const file of files) {
        if (generation !== attachmentGeneration) return;
        const name = file.name || "Pasted image";
        try {
          const image = isImage(file);
          if (!image && file.type.startsWith("image/")) throw new Error("Choose a PNG or JPEG image.");
          if (!file.size) throw new Error("The file is empty.");
          const body = await readFile(file, image);
          if (generation !== attachmentGeneration) return;
          if (image) {
            images = [...images, { name, url: body }];
            continue;
          }
          if (body.includes("\u0000")) throw new Error("Choose a text file or a PNG or JPEG image.");
          target ??= await targetSession();
          if (generation !== attachmentGeneration) return;
          if (!target) throw new Error("Could not create a session for the file. Please try again.");
          await register(generation, target, file.name, file.name, file, body);
        } catch (error) {
          errors.push(`${name}: ${describe(error, "Could not attach the file.")}`);
        }
      }
    } finally {
      pendingReads -= 1;
      if (generation === attachmentGeneration && errors.length) attachmentError = errors.join("\n");
    }
  }

  async function attachFolder(files: File[]): Promise<void> {
    const generation = attachmentGeneration;
    attachmentError = null;
    attachmentNotice = null;
    if (!files.length) return;
    pendingReads += 1;
    let attached = 0;
    let skipped = 0;
    try {
      // Hidden directories (.git and the like) are not reference material.
      const candidates = files.filter((file) =>
        !(file.webkitRelativePath || file.name).split("/").some((segment) => segment.startsWith(".")));
      skipped += files.length - candidates.length;
      if (candidates.length > FOLDER_FILE_LIMIT) {
        throw new Error(`That folder holds ${candidates.length} files; attach a folder of at most ${FOLDER_FILE_LIMIT}.`);
      }
      const target = await targetSession();
      if (!target) throw new Error("Could not create a session for the folder. Please try again.");
      for (const file of candidates) {
        if (generation !== attachmentGeneration) return;
        if (file.size > MATERIAL_BYTE_LIMIT || file.size === 0) { skipped += 1; continue; }
        const body = await readFile(file, false);
        if (body.includes("\u0000")) { skipped += 1; continue; }
        if (generation !== attachmentGeneration) return;
        const path = file.webkitRelativePath || file.name;
        await register(generation, target, path, path, file, body);
        attached += 1;
      }
    } catch (error) {
      if (generation === attachmentGeneration) attachmentError = describe(error, "Could not attach the folder.");
    } finally {
      pendingReads -= 1;
      if (generation === attachmentGeneration && (attached || skipped)) {
        attachmentNotice = `${attached} file${attached === 1 ? "" : "s"} attached from the folder` +
          (skipped ? `; ${skipped} skipped (not text, empty, over 1 MB, or hidden)` : "") + ".";
      }
    }
  }

  async function removeMaterial(id: string): Promise<void> {
    const generation = attachmentGeneration;
    attachmentError = null;
    try {
      await archiveMaterial(id);
      if (generation === attachmentGeneration) materials = materials.filter((material) => material.id !== id);
    } catch (error) {
      if (generation === attachmentGeneration) attachmentError = describe(error, "Could not remove the file.");
    }
  }

  function handlePaste(event: ClipboardEvent): void {
    if (event.clipboardData?.getData("text/plain")) return;
    const files = Array.from(event.clipboardData?.items ?? [])
      .filter((item) => item.kind === "file" && item.type.startsWith("image/"))
      .map((item) => item.getAsFile())
      .filter((file): file is File => file !== null);
    if (files.length) {
      event.preventDefault();
      void attachFiles(files);
    }
  }
  let selectedEffort = $state<"" | Effort>("");
  let effortSessionId = $state<string | null | undefined>(undefined);

  $effect(() => {
    if (effortSessionId === undefined) {
      effortSessionId = sessionId;
    } else if (sessionId !== effortSessionId) {
      selectedEffort = "";
      effortSessionId = sessionId;
    }
  });

  $effect(() => {
    if (sessionId !== modelSessionId || (canSelectAgent && selectedAgentId !== modelAgentId)) {
      modelOverride = "";
      modelSessionId = sessionId;
      modelAgentId = selectedAgentId;
    }
  });

  // Why the last Stop did not reach the turn. The turn keeps running, so this
  // is a notice beside the control, never the turn's own failure; it clears
  // once nothing is running here.
  let stopError = $state<string | null>(null);
  $effect(() => {
    if (!isStreamingHere) stopError = null;
  });

  async function stop(): Promise<void> {
    stopError = null;
    try {
      await store!.cancelTurn();
    } catch (error) {
      stopError = error instanceof Error ? error.message : "Stop did not reach the turn.";
    }
  }

  // Direct reference to the textarea DOM node for height adjustment and refocus.
  let textarea: HTMLTextAreaElement | undefined = $state(undefined);

  // Auto-grow: recalculate textarea height whenever content changes.
  // We reset to "auto" first so the element can shrink when text is deleted.
  // The CSS min-height holds the comfortable multi-line default; this only
  // takes over once the content outgrows it.
  $effect(() => {
    // Reading `content` makes this reactive — the effect re-runs on every keystroke.
    content;
    if (textarea) {
      textarea.style.height = "auto";
      // Clamp to the CSS max-height (320px) — overflow-y handles scrolling beyond that.
      textarea.style.height = `${Math.min(textarea.scrollHeight, 320)}px`;
    }
  });

  export function sendBlockedReason(): string | null {
    if (topicConfigurationError) return topicConfigurationError;
    if (hasNoConfiguredModels) return "Offer a model in Settings before sending.";
    if (modelChoiceNeeded) return "Choose another model in the composer, then send again.";
    return null;
  }

  export function prepareSendRequest() {
    const reason = sendBlockedReason();
    if (reason) throw new Error(reason);
    const model = offeredOverride || null;
    const agent = selectedAgentId || null;
    const effort = selectedEffort || null;
    return (text: string, attachments?: MessageAttachment[]) => attachments?.length
      ? store?.startTurn(text, model, agent, effort, attachments)
      : store?.startTurn(text, model, agent, effort);
  }

  export function sendRequest(text: string, attachments?: MessageAttachment[]) {
    if (!modelUnavailable) return prepareSendRequest()(text, attachments);
  }

  function send() {
    const trimmed = content.trim();
    // Guard: no-op when there is nothing to send. A turn in progress is not
    // a reason to refuse: the gateway queues the message for the next turn.
    if (!store || (!trimmed && images.length === 0) || modelUnavailable || pendingReads > 0 || sending) return;

    // At session start the gateway resolves the agent's current preference
    // unless the person explicitly chose a model in the composer.
    const sentImages = images;
    const clearSentDraft = () => {
      images = images.filter((image) => !sentImages.includes(image));
      if (content.trim() === trimmed) content = "";
      refusal = null;
      textarea?.focus();
    };
    const attachments = images.map(({ url }): MessageAttachment => ({ kind: "image_url", url }));
    if (!sessionId) creatingSession = true;
    const result = sendRequest(trimmed, attachments);
    if (result) {
      sending = true;
      void result.then(async (sentTo) => {
        await tick();
        settleCreation(sentTo);
        if (sentTo) clearSentDraft();
      }).finally(() => { sending = false; });
    } else {
      clearSentDraft();
    }
  }

  function handleKeydown(event: KeyboardEvent) {
    if (event.key === "Enter" && !event.shiftKey && !event.isComposing) {
      event.preventDefault();
      send();
    }
  }
</script>

<!--
  Riso input bar: navy "WRITE" label block on the left, paper-coloured field
  in the middle, fluoro orange "SEND" block on the right. Translucent orange
  offset shadow underneath when the bar is active.
-->
<div class="message-input" class:disabled={!store}>
  <span class="input-label" aria-hidden="true">Write</span>
  <!-- Field column: the textarea fills the height, with the model picker
       parked in a slim toolbar beneath it so the composer stays a clean
       three-block bar (WRITE · field · SEND) however tall it grows. -->
  <div class="field">
    <textarea
      bind:this={textarea}
      bind:value={content}
      placeholder="Send a message — Shift+Enter for a new line"
      rows="3"
      onkeydown={handleKeydown}
      onpaste={handlePaste}
      aria-label="Message"
    ></textarea>
    <div class="attachment-controls">
      <input
        bind:this={fileInput}
        type="file"
        multiple
        aria-label="Attach images or files"
        hidden
        onchange={(event) => {
          const files = Array.from(event.currentTarget.files ?? []);
          event.currentTarget.value = "";
          void attachFiles(files);
        }}
      />
      <input
        bind:this={folderInput}
        type="file"
        webkitdirectory
        aria-label="Attach a folder"
        hidden
        onchange={(event) => {
          const files = Array.from(event.currentTarget.files ?? []);
          event.currentTarget.value = "";
          void attachFolder(files);
        }}
      />
      <button type="button" disabled={!store || pendingReads > 0 || !canAttach} onclick={() => fileInput?.click()}>Attach files</button>
      <button type="button" disabled={!store || pendingReads > 0 || !canAttach} onclick={() => folderInput?.click()}>Attach folder</button>
      <span class="attachment-hint">Images go with your next message; files and folders stay with this session for the agent to read.</span>
    </div>
    {#if pendingReads > 0}<p class="attachment-feedback" role="status">Attaching…</p>{/if}
    {#if images.length || materials.length}
      <ul class="attachments" aria-label="Attachments">
        {#each images as image (image)}
          <li class="attachment attached-image">
            <img src={image.url} alt={image.name} />
            <span>{image.name} · with your next message</span>
            <button type="button" aria-label={`Remove ${image.name}`} onclick={() => { images = images.filter((other) => other !== image); }}>Remove</button>
          </li>
        {/each}
        {#each materials as material (material.id)}
          <li class="attachment">
            <span>{material.title} · reference for this session</span>
            <button type="button" aria-label={`Remove ${material.title}`} onclick={() => removeMaterial(material.id)}>Remove</button>
          </li>
        {/each}
      </ul>
    {/if}
    {#if attachmentNotice}<p class="attachment-feedback" role="status">{attachmentNotice}</p>{/if}
    {#if attachmentError}<p class="attachment-feedback" role="alert">{attachmentError}</p>{/if}
    {#if modelOptions.length > 0 || canSelectAgent}
      <div class="field-toolbar">
        {#if canSelectAgent}
          <AgentPicker definitions={agentDefinitions} bind:selectedAgentId disabled={!store || isStreamingHere} />
          <label class="toolbar-choice">
            <span class="toolbar-choice-name" aria-hidden="true">Effort</span>
            <select class="toolbar-select" bind:value={selectedEffort} aria-label="Effort" disabled={!store || isStreamingHere}>
              <option value="">Model's default</option>
              <option value="off">Reasoning off</option>
              <option value="minimal">Minimal effort</option>
              <option value="low">Low effort</option>
              <option value="medium">Medium effort</option>
              <option value="high">High effort</option>
              <option value="xhigh">Extra-high effort</option>
              <option value="max">Maximum effort</option>
            </select>
          </label>
        {/if}
        {#if modelOptions.length > 0}
          <label class="toolbar-choice">
            <span class="toolbar-choice-name" aria-hidden="true">Model</span>
            <select
              class="toolbar-select model-select"
              value={selectedModel}
              onchange={(event) => { modelOverride = event.currentTarget.value; }}
              aria-label="Model"
              disabled={!store}
            >
              {#if modelChoiceNeeded}
                <option value="" disabled>Choose a model</option>
              {:else if followDefault}
                <option value="">Default · {modelLabels[modelFallback] ?? modelFallback}</option>
              {/if}
              {#each modelOptions as modelId (modelId)}
                <option value={modelId}>{modelLabels[modelId] ?? modelId}</option>
              {/each}
            </select>
          </label>
        {/if}
      </div>
    {/if}
    {#if stopError}
      <p class="stop-notice" role="alert">Stop did not reach the turn: {stopError}</p>
    {/if}
    {#if refusal && refusal.sessionId === sessionId && refusal.threadId === threadId}
      <p class="model-guidance configuration-error" role="alert">{refusal.reason}</p>
    {/if}
    {#each refusedHere as refused (refused.client_id)}
      <div class="model-guidance configuration-error">
        <p role="alert">{refused.reason}</p>
        <p>{refused.content || "Message with attachments"}</p>
        <button type="button" disabled={sending} onclick={() => restoreSend(refused)}>Add to draft</button>
      </div>
    {/each}
    {#if topicConfigurationError !== null}
      <p class="model-guidance configuration-error" role="alert">{topicConfigurationError}</p>
      {#if onRefreshModels}<button type="button" onclick={onRefreshModels}>Refresh models</button>{/if}
    {:else if modelChoiceNeeded}
      <p class="model-guidance configuration-error" role="alert">
        {#if missingModel === unmatchedModel}
          The previous model choice, {missingModel}, could not be matched during upgrade.
        {:else}
          Model {missingModel} is {modelSwitchedOff ? "switched off in Settings" : "no longer offered"}.
        {/if}
        {hasNoConfiguredModels ? "Offer a model in Settings to send your message." : "Choose another model to send your message."}
      </p>
    {:else if hasNoConfiguredModels}
      <p class="model-guidance">
        No chat models are available. Check the model catalogue in
        <button type="button" onclick={() => onNavigate?.("/settings/providers")}>Settings</button>.
      </p>
    {/if}
  </div>

  {#if isStreamingHere}
    <button class="action stop" onclick={stop} disabled={stopping}>
      {stopping ? "Stopping…" : "Stop"}
    </button>
  {:else}
    <button
      class="action send"
      onclick={send}
      disabled={(!content.trim() && images.length === 0) || !store || modelUnavailable || pendingReads > 0 || sending}
    >
      Send
    </button>
  {/if}
</div>

<style>
  .attachment-controls {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    padding: 6px 14px;
    font-size: 0.8rem;
    flex-wrap: wrap;
  }

  .attachment-hint {
    color: var(--ink-soft);
  }

  .attachments {
    list-style: none;
    margin: 0;
    padding: 0 14px 6px;
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    max-height: 160px;
    overflow-y: auto;
    font-size: 0.8rem;
  }

  .attachment {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    padding: 2px 6px;
    border: 1px solid var(--rule-soft);
  }

  .attached-image img {
    width: 48px;
    height: 48px;
    object-fit: contain;
  }

  .attachment-feedback {
    white-space: pre-line;
    margin: 0;
    padding: 6px 14px;
    font-size: 0.8rem;
  }

  .message-input {
    /* Padding lives on the conversation pane — the bar itself sits flush. */
    margin: 12px 22px 18px;
    border: 2px solid var(--ink);
    background: var(--paper);
    display: grid;
    grid-template-columns: 64px 1fr auto;
    align-items: stretch;
    position: relative;
    flex-shrink: 0;
    isolation: isolate;
  }

  /* The composer carries its presence through the 2px ink frame alone — no
     riso offset shadow. The translucent orange offset is reserved for the
     single active selection / primary action so it keeps meaning rather than
     reading as texture on every always-on surface (UI audit f-18). */

  .message-input.disabled {
    opacity: 0.5;
  }

  /* Left-hand block: navy fill with cream display label. */
  .input-label {
    background: var(--ink);
    color: var(--paper);
    display: flex;
    align-items: center;
    justify-content: center;
    font-family: var(--font-display);
    font-size: 18px;
    line-height: 1;
    letter-spacing: 0.06em;
    text-transform: uppercase;
  }

  /* Field column: textarea stacked over the optional model toolbar. */
  .field {
    display: flex;
    flex-direction: column;
    min-width: 0;
  }

  /* The menus shrink to the field before any of them leaves it, and wrap
     onto another line where even that is too narrow. */
  .field-toolbar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    padding: 6px 14px;
    border-top: 1px dotted var(--rule-soft);
    gap: 6px 1rem;
    min-width: 0;
  }

  /* Each menu is named beside it, so effort and model read apart. */
  .toolbar-choice {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    flex: 0 1 auto;
    min-width: 0;
  }

  /* Named as the agent picker beside them names itself. */
  .toolbar-choice-name {
    flex: none;
    color: var(--ink-soft);
    font-family: var(--font-mono);
    font-size: 0.72rem;
  }

  .toolbar-select.model-select {
    max-width: min(34vw, 18rem, 100%);
  }

  .toolbar-select {
    min-width: 0;
    max-width: 100%;
    flex: 0 1 auto;
    text-overflow: ellipsis;
    border: 1px solid var(--rule-soft);
    background: var(--paper);
    color: var(--ink-soft);
    font-family: var(--font-mono);
    font-size: 0.72rem;
    letter-spacing: 0.04em;
    padding: 3px 6px;
    cursor: pointer;
  }

  .model-guidance,
  .stop-notice {
    margin: 0;
    padding: 7px 14px;
    border-top: 1px dotted var(--rule-soft);
    color: var(--ink-soft);
    font-family: var(--font-body);
    font-size: 0.8rem;
  }

  .configuration-error {
    overflow-wrap: anywhere;
    white-space: pre-line;
  }

  .model-guidance button {
    border: 0;
    padding: 0;
    background: none;
    color: var(--ink);
    font: inherit;
    text-decoration: underline;
    cursor: pointer;
  }

  textarea {
    flex: 1;
    border: none;
    background: transparent;
    padding: 14px 16px;
    font-family: var(--font-body);
    font-size: 14px;
    line-height: 1.55;
    color: var(--ink);
    /* Comfortable ~3-line default; grows to max before scrolling (kept in
       sync with the auto-grow clamp in the script). */
    min-height: 96px;
    max-height: 320px;
    resize: none;
    outline: none;
    overflow-y: auto;
  }

  textarea::placeholder {
    color: color-mix(in srgb, var(--ink) 50%, transparent);
    font-style: italic;
  }

  textarea:focus {
    background: color-mix(in srgb, var(--accent) 4%, transparent);
  }

  /* Right-hand block: fluoro orange fill with cream display label.
     Stop replaces Send during streaming — same geometry, redder fill. */
  .action {
    padding: 0 18px;
    background: var(--accent);
    color: var(--paper);
    font-family: var(--font-display);
    font-size: 16px;
    line-height: 1;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    border: none;
    cursor: pointer;
    display: flex;
    align-items: center;
    border-left: 1px solid color-mix(in srgb, var(--paper) 20%, transparent);
  }

  .action.stop {
    background: var(--ink);
  }

  .action.send:hover:not(:disabled),
  .action.stop:hover {
    filter: brightness(0.92);
  }

  .action:disabled {
    opacity: 0.4;
    cursor: not-allowed;
  }
</style>
