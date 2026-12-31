<!--
  The composer: where a message is written, what goes with it, and who it is
  sent to. Images travel with the next message; files and folders register at
  once as the session's reference material. A message can steer the running
  turn, interrupt it or wait for a new one. Stop remains a separate action.
-->
<script lang="ts">
  import { tick, untrack } from "svelte";
  import { randomUuid } from "../random-uuid";
  import { archiveMaterial, createMaterial, listAttachedMaterials } from "../api/materials";
  import type { MessageAttachment } from "../protocol/MessageAttachment";
  import type { TurnPrompt } from "../types";
  import type { RefusedSend, SendSource, StreamingStore } from "../stores/streaming";
  import type { EffectiveAgentDefinitionResponse } from "../protocol/EffectiveAgentDefinitionResponse";
  import type { InheritedModel } from "../protocol/InheritedModel";
  import type { Effort } from "../protocol/Effort";
  import type { EffortChoices } from "../protocol/EffortChoices";
  import type { BusySend } from "../protocol/BusySend";
  import { changeSessionEffort, readSessionEffort, sessionEfforts } from "../stores/session-effort";
  import { fromStore, get } from "svelte/store";
  import {
    addDraftPictures, draftOf, drafts, moveDraft, prepareAppendToDraft, prepareSentDraft,
    removeDraftPictures, UNSTARTED_SESSION, writeDraftText,
    type DraftPicture,
  } from "../stores/drafts";
  import { openSharedWorkSurfaceChannel, type WorkSurfaceChannel } from "../api/work-surface";
  import SlashSuggestions from "./SlashSuggestions.svelte";
  import { hasSkillCommand, slashContext } from "../slash-names";
  import { unscopedWebActions, type WebActions } from "../web-actions";
  import { ApiError } from "../api/error";
  import CopyMessage from "./CopyMessage.svelte";
  import AgentPicker from "./AgentPicker.svelte";
  import Icon from "./Icon.svelte";
  import { stirField } from "../motion/hatching-field";
  import { modelLabels as labelModels } from "../model-names";

  interface Props {
    // Injected by App.svelte once all stores are wired.
    store?: StreamingStore;
    busySend?: BusySend;
    connected?: boolean;
    actions?: WebActions;
    selectedModelId?: string | null;
    inheritedModel?: InheritedModel | null;
    modelOptions?: string[];
    /** What each model is called in place of its catalogue key: the person's own name for it, else its listing's. A model without one is shown by its key. */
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
    topicId?: string | null;
    skillAgentId?: string;
    sessionId?: string | null;
    threadId?: string | null;
    followDefault?: boolean;
    onRefreshModels?: () => void;
    /** What each offered model offers someone choosing its effort, by catalogue key. */
    effortChoices?: Record<string, EffortChoices>;
    /** The effort chosen for the session in view; null leaves each turn to its model's default. */
    sessionEffort?: Effort | null;
    /** The gateway's session signal; the shared one unless a test supplies its own. */
    openChannel?: () => WorkSurfaceChannel;
    /**
     * Why nothing can be sent from where the composer stands, such as a
     * branch set aside. What is written stays in hand and can be changed.
     */
    closed?: string | null;
    /** Whether helpers of this conversation are at work, with a reply running or not. */
    helpersAtWork?: boolean;
  }

  let {
    store,
    busySend = "steer",
    connected = true,
    actions = unscopedWebActions,
    selectedModelId = null,
    inheritedModel = null,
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
    topicId = null,
    skillAgentId = "",
    sessionId = null,
    threadId = null,
    followDefault = false,
    onRefreshModels,
    effortChoices,
    sessionEffort = null,
    openChannel = openSharedWorkSurfaceChannel,
    closed = null,
    helpersAtWork = false,
  }: Props = $props();

  let modelOverride = $state("");
  // An empty menu value sends no override. A helper keeps the model it
  // started on, even if its own catalogue has a different one at that key.
  const inherited = $derived(inheritedModel?.unavailable_reason ? null : inheritedModel);
  const hasNoConfiguredModels = $derived(modelCatalogueReady && !inherited && modelOptions.length === 0);
  const offeredOverride = $derived(modelOptions.includes(modelOverride) ? modelOverride : "");
  const missingModel = $derived(modelOverride ? (offeredOverride ? null : modelOverride)
    : inheritedModel?.unavailable_reason ? inheritedModel.key : unavailableModel);
  const modelChoiceNeeded = $derived(missingModel !== null);
  const modelSwitchedOff = $derived(missingModel !== null && switchedOffModels.includes(missingModel));
  const modelUnavailable = $derived(topicConfigurationError !== null || hasNoConfiguredModels || modelChoiceNeeded);
  const canAttach = $derived(Boolean(sessionId) || (!modelUnavailable && modelOptions.length > 0));

  /** Each model by its name, with its key beside a name two models share. */
  const modelLabels = $derived(labelModels(modelOptions, modelNames));
  const stream = $derived(store?.streamFor?.(sessionId));
  const isStreamingHere = $derived(stream?.isStreaming ?? store?.isStreaming ?? false);
  const awaitingFirstSend = $derived(Boolean(
    stream?.unansweredRequest && stream.awaitingConnection.has(stream.unansweredRequest),
  ));
  // A message can wait for its connection after the turn it was sent behind
  // has ended, and Stop still takes it back.
  const awaitingConnection = $derived((stream?.awaitingConnection?.size ?? 0) > 0);
  // A reply that is stopping needs no second Stop. A message sent since,
  // which has not gone yet, still has one way back, and it is this button.
  const unsentToTakeBack = $derived(awaitingConnection || Boolean(stream?.savingSend));
  let stopSent = $state(false);
  const stopping = $derived((stopSent || (stream?.stopRequested ?? false)) && !unsentToTakeBack);
  const stopTitle = $derived.by(() => {
    if (isStreamingHere && !stream?.stopRequested) return "Stop this turn";
    if (unsentToTakeBack || !helpersAtWork) return "Take back what has not been sent";
    return "Stop the helpers at work";
  });

  // A session this composer is creating: until the creation settles, what
  // is written stays the unstarted session's, whichever session comes into
  // view meanwhile.
  let creatingSession = $state(false);
  // If the session opened but its first send could not be saved, a
  // retry must still relinquish the original, unstarted draft.
  let firstDraftSession = $state<string | null>(null);
  // What is written here is held as its conversation's draft, outside the
  // composer, so that it is still there when the composer comes back.
  const draftKey = $derived(!sessionId || creatingSession || sessionId === firstDraftSession ? UNSTARTED_SESSION : sessionId);
  const heldDrafts = fromStore(drafts);
  const draft = $derived(draftOf(heldDrafts.current, draftKey));
  const content = $derived(draft.text);
  const preferredModel = $derived(canSelectAgent
    ? agentDefinitions.find((definition) => definition.id === selectedAgentId)?.model_id
    : undefined);
  const modelFallback = $derived(inheritedModel || modelChoiceNeeded ? "" : preferredModel && modelOptions.includes(preferredModel)
    ? preferredModel
    : selectedModelId ?? modelOptions[0] ?? "");
  // If a draft override disappears, keep its placeholder distinct from
  // the inherited choice so the person can still return to that choice.
  const placeholder = $derived(inherited && modelChoiceNeeded ? modelOverride : "");
  const selectedModel = $derived(placeholder || offeredOverride || (followDefault ? "" : modelFallback));
  let modelSessionId = $state<string | null | undefined>(undefined);
  let modelAgentId = $state<string | undefined>(undefined);
  // The model the open conversation itself is on. When it changes from
  // anywhere else — another composer, an agent the person allowed — the
  // conversation's model is the newer choice, and an unsent choice made
  // here gives way to it.
  const conversationModel = $derived(sessionId && !followDefault ? selectedModelId : null);
  let modelConversationModel = $state<string | null | undefined>(undefined);

  // The composer's attachments. Images are part of the draft and travel
  // with the next message. Files, and the text files of a chosen folder,
  // register at once as the session's reference material, so the list below
  // the field is the session's active material, each removable.
  const images = $derived<readonly DraftPicture[]>(draft.pictures);
  let materials = $state<{ id: string; title: string }[]>([]);
  // The session's material is read one list at a time. A change to it the
  // gateway signals while a list is being read, or while files are being
  // attached here, is answered by one more read once that has ended: each
  // file a folder registers is signalled, and the folder is answered once.
  let materialReads = 0;
  let materialsStale = false;
  // Lists begun so far, and for each material registered here, how many
  // had begun when its registration ended: a list begun by then may have
  // been read before the material was kept, and cannot speak for it.
  let listsBegun = 0;
  const registeredAfter = new Map<string, number>();
  let attachmentError = $state<string | null>(null);
  let attachmentNotice = $state<string | null>(null);
  // Why the session's material could not be listed, until it has been.
  let listingFailure = $state<string | null>(null);
  let pendingReads = $state(0);
  let sending = $state(false);
  // Why the words in the box came back, and whether anything came back with
  // the reason: a message of pictures the browser had not kept gives none.
  let refusal = $state<{ sessionId: string; threadId: string | null; reason: string; text: string; gaveBack: boolean } | null>(null);
  const refusedHere = $derived((stream?.refusedSends ?? []).filter((send) => send.thread_id === threadId));

  let restoring = $state(false);
  let restoreFailed = $state<string | null>(null);

  function restoreSend(send: RefusedSend): void {
    const session = sessionId;
    if (!session || restoring) return;
    const pictures = (send.attachments ?? []).map(({ url }, index) => ({
      name: `Attachment ${images.length + index + 1}`, url,
    }));
    const notice = {
      sessionId: session, threadId, reason: send.reason, text: send.content,
      gaveBack: Boolean(send.content) || pictures.length > 0,
    };
    const saved = store?.takeRefusedSend?.(session, send.client_id, () => prepareAppendToDraft(
      draftKey, send.content, pictures,
      send.retry_of ? { turnId: send.retry_of, threadId: send.thread_id } : undefined,
    ));
    const finish = (ok: boolean) => {
      if (ok) refusal = notice;
      restoreFailed = ok ? null : send.client_id;
      restoring = false;
    };
    if (saved instanceof Promise) {
      restoring = true;
      void saved.then(finish);
    } else finish(Boolean(saved));
  }

  $effect(() => {
    const send = refusedHere[0];
    if (send && send.client_id !== restoreFailed && !restoring && !sending && !content && !images.length) restoreSend(send);
  });
  // The reason stands for as long as what came back is in the box. Once the
  // box is empty, by the person's hand or because another tab sent the same
  // draft, the message it spoke of is no longer waiting here to be sent.
  $effect(() => {
    if (refusal?.gaveBack && refusal.sessionId === sessionId && !content && !images.length) refusal = null;
  });
  let fileInput: HTMLInputElement | undefined = $state();
  let folderInput: HTMLInputElement | undefined = $state();
  let attachmentScope = $state<string | null | undefined>(undefined);
  // Bumped whenever the composer moves to another session; work begun for
  // the previous one checks it and stops.
  let attachmentGeneration = 0;
  // A session this composer is creating takes what is written and attached
  // with it. While the creation is outstanding, a move from no session to
  // some session keeps the attachments provisionally (`provisionalSession`);
  // when the creation settles, they stay, and the draft becomes that
  // session's, only if that session is the one created. A creation that
  // settles before its session arrives leaves the id it awaits in
  // `awaitedSession`. Any other move leaves the draft with the conversation
  // it was written in and lists the attachments afresh.
  let provisionalSession: string | null = null;
  let awaitedSession: string | null = null;

  // A folder brings in its text files only, and never a whole tree of them.
  const FOLDER_FILE_LIMIT = 500;
  const MATERIAL_BYTE_LIMIT = 1024 * 1024;

  $effect(() => {
    if (attachmentScope === sessionId) return;
    if (attachmentScope === untrack(() => firstDraftSession)) firstDraftSession = null;
    const fromNoSession = !attachmentScope && !!sessionId;
    attachmentScope = sessionId;
    if (fromNoSession && sessionId === awaitedSession) {
      awaitedSession = null;
      moveDraft(UNSTARTED_SESSION, sessionId!);
    } else if (fromNoSession && untrack(() => creatingSession)) {
      provisionalSession = sessionId;
    } else {
      provisionalSession = null;
      awaitedSession = null;
      clearAttachments();
    }
    if (sessionId) void loadMaterials(sessionId, attachmentGeneration);
  });

  function clearAttachments(): void {
    attachmentGeneration += 1;
    materials = [];
    materialsStale = false;
    registeredAfter.clear();
    attachmentError = null;
    attachmentNotice = null;
    listingFailure = null;
  }

  // A creation this composer started has settled with `created`, the new
  // session's id, or null when none was created.
  function settleCreation(created: string | null): void {
    creatingSession = false;
    if (created && store?.streamFor?.(created).sendError) {
      firstDraftSession = created;
      provisionalSession = null;
      return;
    }
    if (provisionalSession !== null) {
      const kept = provisionalSession === created;
      provisionalSession = null;
      if (kept) {
        moveDraft(UNSTARTED_SESSION, created);
      } else {
        clearAttachments();
        if (sessionId) void loadMaterials(sessionId, attachmentGeneration);
      }
    } else if (created && sessionId !== created) {
      awaitedSession = created;
    }
  }

  async function loadMaterials(target: string, generation: number): Promise<void> {
    materialReads += 1;
    const list = ++listsBegun;
    try {
      const attached = await listAttachedMaterials(target);
      if (generation !== attachmentGeneration) return;
      // The list is what is attached now. Material shown here and not in
      // it was removed or moved elsewhere, by this composer or by anyone
      // else, and goes; only what was registered here after the list was
      // begun stays, since the list may have been read before it was kept.
      const listed = new Set(attached.map((material) => material.id));
      const shown = [
        ...attached,
        ...materials.filter((own) => !listed.has(own.id) && (registeredAfter.get(own.id) ?? 0) >= list),
      ];
      // A notice of what a folder brought in no longer describes the list.
      if (materials.some((own) => !shown.some((material) => material.id === own.id))) attachmentNotice = null;
      materials = shown;
      listingFailure = null;
    } catch (error) {
      // Not something the person did: said beside the list, not as an alert.
      if (generation === attachmentGeneration) listingFailure = `Could not load this session's files: ${describe(error, "the gateway did not answer")}`;
    } finally {
      materialReads -= 1;
      rereadStaleMaterials();
    }
  }

  function rereadStaleMaterials(): void {
    if (!materialsStale || materialReads > 0 || pendingReads > 0 || !sessionId) return;
    materialsStale = false;
    void loadMaterials(sessionId, attachmentGeneration);
  }

  // The session's material changed somewhere: list it again.
  function refreshMaterials(): void {
    materialsStale = true;
    rereadStaleMaterials();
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
    if (!canAttach) throw new Error("Choose a model to start a session for this attachment.");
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
    registeredAfter.set(registered.id, listsBegun);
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
            addDraftPictures(draftKey, [{ name, url: body }]);
            continue;
          }
          if (body.includes("\u0000")) throw new Error("Choose a text file or a PNG or JPEG image.");
          target ??= await targetSession();
          if (generation !== attachmentGeneration) return;
          if (!target) throw new Error("Could not start a session for the file. Try again.");
          await register(generation, target, file.name, file.name, file, body);
        } catch (error) {
          errors.push(`${name}: ${describe(error, "Could not attach the file.")}`);
        }
      }
    } finally {
      pendingReads -= 1;
      if (generation === attachmentGeneration && errors.length) attachmentError = errors.join("\n");
      rereadStaleMaterials();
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
        throw new Error(`That folder has ${candidates.length} files; the limit is ${FOLDER_FILE_LIMIT}.`);
      }
      const target = await targetSession();
      if (!target) throw new Error("Could not start a session for the folder. Try again.");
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
      rereadStaleMaterials();
    }
  }

  async function removeMaterial(id: string): Promise<void> {
    const generation = attachmentGeneration;
    attachmentError = null;
    try {
      await archiveMaterial(id);
      registeredAfter.delete(id);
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
  // A session's effort as this browser knows it, shared by every composer
  // that shows the session: the effort the gateway last said it holds, the
  // changes on their way to it, and why the last one to end was refused.
  // Until the gateway has said, the effort the conversation was opened with.
  const knownEfforts = fromStore(sessionEfforts);
  const known = $derived(sessionId ? knownEfforts.current.get(sessionId) : undefined);
  // Nothing is sent while a change is on its way, so a turn never starts at
  // an effort the person has already changed.
  const effortChanging = $derived(Boolean(known?.changing));
  const effortError = $derived(known?.failure ?? null);
  // Before a session exists the effort is a draft that goes with the
  // session's creation.
  let draftEffort = $state<"" | Effort>("");
  // The effort the next turn asks for.
  const selectedEffort = $derived<"" | Effort>(
    sessionId ? ((known?.held !== undefined ? known.held : sessionEffort) ?? "") : draftEffort,
  );
  let effortSessionId = $state<string | null | undefined>(undefined);
  // A change that may cost a provider's prompt cache waits here for the
  // person to confirm it, with the model it was chosen for and the model
  // whose cache it may cost.
  let pendingEffort = $state<{ value: "" | Effort; model: string; cacheModel: string } | null>(null);

  $effect(() => {
    if (sessionId !== effortSessionId) {
      effortSessionId = sessionId;
      draftEffort = "";
      pendingEffort = null;
    }
  });

  // A change made anywhere else — another tab, another client, an agent,
  // the gateway itself — reaches the open session through the gateway's
  // signals: its effort by the session's, and the material attached to it
  // by the material's own, which no turn's start or end sends.
  $effect(() => {
    const id = sessionId;
    if (!id) return;
    const channel = openChannel();
    const rereadEffort = () => void readSessionEffort(id);
    channel.onSignal((event) => {
      if (event.type === "lagged") {
        rereadEffort();
        refreshMaterials();
      } else if (event.type === "session_updated" && event.session_id === id) {
        rereadEffort();
      } else if (event.type === "session_materials_changed" && event.session_id === id) {
        refreshMaterials();
      }
    });
    channel.onReconnect(() => {
      rereadEffort();
      refreshMaterials();
    });
    // The effort may have changed while nothing here was listening; the
    // material is listed as the composer comes to the session.
    rereadEffort();
    return () => {
      channel.close();
      // Nothing is read for a session this composer has left: a list still
      // owed when it closes is not begun once an attach or a read ends.
      materialsStale = false;
    };
  });

  const effortLabels: Record<Effort, string> = {
    off: "Reasoning off", minimal: "Minimal", low: "Low", medium: "Medium",
    high: "High", xhigh: "Extra high", max: "Maximum",
  };
  // The model the next turn runs on, whose effort control the menu offers.
  const effortModel = $derived(selectedModel || modelFallback);
  // What that model offers; unknown where no catalogue describes it.
  function choicesFor(model: string): EffortChoices | undefined {
    return model === "" ? inherited?.effort_choices : effortChoices?.[model];
  }
  const choices = $derived(choicesFor(effortModel));
  function servedBy(model: string, level: Effort): boolean {
    const offered = choicesFor(model);
    return Boolean(offered) && (Boolean(offered!.switch_on) || offered!.levels.includes(level));
  }
  const switchOn = $derived(choices?.switch_on ?? null);
  const effortOptions = $derived<{ value: Effort; label: string }[]>(
    !choices
      ? []
      : switchOn
        ? [{ value: "off", label: "Reasoning off" }, { value: switchOn, label: "On" }]
        : choices.levels.map((value) => ({ value, label: effortLabels[value] })),
  );
  // What "Model's default" comes to for the model the next turn runs on:
  // the level a turn is served while the session names none, or that
  // nothing says what it is, in which case no effort is sent and the model
  // reasons as its provider has it reason.
  const defaultEffortWords = $derived.by(() => {
    const served = choices?.served_default;
    if (served) return switchOn ? (served === "off" ? "Reasoning off" : "On") : effortLabels[served];
    if (choices && !switchOn && choices.levels.length === 0) return "no effort setting";
    return "unknown";
  });
  // Whether sending makes the model chosen in the composer the session's
  // own, as the gateway does where the message names a model other than the
  // one the session has chosen, or the session's choice was one it could
  // not match. Choosing the session's own model again changes nothing.
  const sessionsOwnModel = $derived(followDefault ? null : selectedModelId);
  const sendingSwitchesModel = $derived(
    Boolean(sessionId && offeredOverride && (offeredOverride !== sessionsOwnModel || unmatchedModel !== null)),
  );
  // The effort the next turn will ask for. Where sending makes another
  // model the session's own and that model does not take the session's
  // effort, the gateway returns the effort to that model's default as the
  // model becomes the session's, so the menu shows that default now.
  // Otherwise the session's effort stands, offered or not.
  const nextEffort = $derived<"" | Effort>(
    sendingSwitchesModel && choices && selectedEffort && !servedBy(effortModel, selectedEffort)
      ? ""
      : selectedEffort,
  );
  // A kept effort the model does not offer, or one no catalogue describes,
  // is still shown so that it can be seen and cleared.
  const unofferedEffort = $derived(nextEffort && !servedBy(effortModel, nextEffort) ? nextEffort : null);
  const offersEffort = $derived(effortOptions.length > 0 || unofferedEffort !== null);
  // A switch takes no level: any level but off is shown as On.
  const shownEffort = $derived(switchOn && nextEffort && nextEffort !== "off" ? switchOn : nextEffort);
  // No effort is sent only while the menu stands on the model's default
  // and nothing says what that is; a level the person chose is sent.
  const noEffortSent = $derived(shownEffort === "" && !choices?.served_default);

  // A select whose chosen option is replaced falls back to its first, even
  // where the value it shows is unchanged, so the shown effort is chosen
  // again whenever the options under it change.
  let effortMenu = $state<HTMLSelectElement | undefined>(undefined);
  $effect(() => {
    const value = shownEffort;
    void effortOptions;
    void unofferedEffort;
    if (effortMenu) effortMenu.value = value;
  });

  // A draft choice the model now chosen does not serve returns to its
  // default.
  $effect(() => {
    if (!sessionId && draftEffort && !servedBy(effortModel, draftEffort)) draftEffort = "";
  });

  function chooseModel(model: string): void {
    modelOverride = model;
    pendingEffort = null;
  }

  function chooseEffort(value: "" | Effort): void {
    pendingEffort = null;
    if (value === nextEffort) return;
    if (!sessionId) {
      draftEffort = value;
      return;
    }
    // The change is written to the session at once, while the session is
    // still on its own model: a model chosen in the composer becomes the
    // session's only when the message goes. So the session's model's cache
    // is at stake too, and where no catalogue says, a change may cost it.
    const costsCache = (model: string) => {
      const offered = choicesFor(model);
      return !offered || offered.change_costs_cache;
    };
    const cacheModel = costsCache(effortModel)
      ? effortModel
      : (inherited || modelFallback) && modelFallback !== effortModel && costsCache(modelFallback)
        ? modelFallback
        : null;
    if (cacheModel !== null) {
      pendingEffort = { value, model: effortModel, cacheModel };
      return;
    }
    applyEffort(value);
  }

  function confirmEffort(): void {
    const pending = pendingEffort;
    pendingEffort = null;
    if (!pending || pending.model !== effortModel) return;
    if (pending.value && !servedBy(effortModel, pending.value)) return;
    applyEffort(pending.value);
  }

  // The change's outcome is the shared record's, so it reaches whichever
  // composer shows the session when the change ends.
  function applyEffort(value: "" | Effort): void {
    if (sessionId) void changeSessionEffort(sessionId, value || null);
  }

  function effortName(value: "" | Effort): string {
    if (!value) return "the model's default";
    if (switchOn) return value === "off" ? "reasoning off" : "reasoning on";
    return effortLabels[value].toLowerCase();
  }

  $effect(() => {
    const conversationModelChanged = sessionId === modelSessionId
      && modelConversationModel !== undefined
      && conversationModel !== modelConversationModel;
    if (sessionId !== modelSessionId || (canSelectAgent && selectedAgentId !== modelAgentId) || conversationModelChanged) {
      modelOverride = "";
      modelSessionId = sessionId;
      modelAgentId = selectedAgentId;
    }
    modelConversationModel = conversationModel;
  });

  // Why the last Stop did not reach the work. That goes on, so this is a
  // notice beside the control, never the turn's own failure; it clears once
  // nothing is running here.
  let stopError = $state<string | null>(null);
  $effect(() => {
    if (!isStreamingHere && !helpersAtWork) stopError = null;
  });

  async function stop(): Promise<void> {
    stopError = null;
    stopSent = !isStreamingHere;
    try {
      await store!.cancelTurn();
    } catch (error) {
      // Helpers that have just finished leave nothing to stop.
      if (!isStreamingHere && error instanceof ApiError && error.status === 409) return;
      stopError = error instanceof Error ? error.message : "Try again.";
    } finally {
      stopSent = false;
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
      // Clamped to the CSS max-height; the field scrolls beyond that.
      textarea.style.height = `${Math.min(textarea.scrollHeight, 320)}px`;
    }
  });

  const EFFORT_CHANGING = "Still updating reasoning effort. Send again in a moment.";

  export function sendBlockedReason(): string | null {
    if (closed) return closed;
    if (topicConfigurationError) return topicConfigurationError;
    if (hasNoConfiguredModels) return "Enable a model in Settings before sending.";
    if (modelChoiceNeeded) return "Choose another model in the composer, then send again.";
    if (effortChanging) return EFFORT_CHANGING;
    return null;
  }

  export function prepareSendRequest() {
    const reason = sendBlockedReason();
    if (reason) throw new Error(reason);
    const model = offeredOverride || null;
    const agent = selectedAgentId || null;
    const effort = selectedEffort || null;
    const target = sessionId;
    return (text: TurnPrompt, attachments?: MessageAttachment[], source?: SendSource) => {
      // A send prepared ahead of its use, as a branch's is while the branch
      // opens, is refused if a change of the session's effort has begun
      // since, and has not yet landed.
      if (target && get(sessionEfforts).get(target)?.changing) throw new Error(EFFORT_CHANGING);
      return store?.startTurn(text, model, agent, effort, attachments?.length ? attachments : undefined, source);
    };
  }

  export function sendRequest(text: TurnPrompt, attachments?: MessageAttachment[], source?: SendSource) {
    if (!modelUnavailable && !effortChanging) return prepareSendRequest()(text, attachments, source);
  }

  const retryOf = $derived(draft.retry?.threadId === threadId ? draft.retry.turnId : undefined);
  const busy = $derived(isStreamingHere || stream?.turnAwaitingAnswer || stream?.savingSend || awaitingConnection);
  const hasMessage = $derived(Boolean(content.trim()) || images.length > 0);
  const cannotSend = $derived(!store || Boolean(closed) || !hasMessage || modelUnavailable ||
    pendingReads > 0 || effortChanging || sending);
  const queueReason = $derived.by(() => {
    if (!busy) return null;
    if (!connected || awaitingFirstSend || (awaitingConnection && !isStreamingHere)) {
      return "Your message will wait for the connection to return.";
    }
    if (stream?.stopRequested) return "This turn is stopping. Your message will wait for the next turn.";
    if (retryOf) return "A retry needs a new turn.";
    if (sendingSwitchesModel) return "Changing models needs a new turn.";
    if (hasSkillCommand(content)) return "A slash command loads a skill at the start of a new turn.";
    if (!stream?.steerTurnId) return "The agent can’t take messages mid-turn on this thread. Queue sends when the turn ends.";
    return null;
  });

  const interruptTarget = $derived(busy && connected && !retryOf && !awaitingFirstSend
    ? stream?.interruptTurnId : null);
  const interruptHint = "Interrupt and send stops this turn and sends your message before queued work.";
  const timingHint = {
    Steer: "Steer with the next model request",
    Queue: "Queue for the next turn",
  };
  type BusyAction = keyof typeof timingHint;
  type Action = "Send" | BusyAction;
  const primary = $derived<Action>(!busy ? "Send" : queueReason || busySend === "queue" ? "Queue" : "Steer");
  const alternate = $derived<BusyAction | null>(busy && !queueReason ? (primary === "Steer" ? "Queue" : "Steer") : null);

  function send(action: Action | "Interrupt") {
    if (cannotSend) return;
    const target = stream?.steerTurnId;
    if (action === "Interrupt" && !interruptTarget) return;
    if (action === "Steer" && (!target || queueReason)) return;
    // The message is sent as typed, its indentation and line breaks
    // included; whitespace alone sends no text.
    const typed = content;
    const text = typed.trim() ? typed : "";

    // At session start the gateway resolves the agent's current preference
    // unless the person explicitly chose a model in the composer.
    const sentFrom = draftKey;
    const sentImages = images.map((image) => image.id);
    // What went is no longer a draft. Anything written since stays.
    const releaseDraft = () => {
      const clear = prepareSentDraft(sentFrom, typed, sentImages);
      return () => {
        clear();
        if (firstDraftSession && firstDraftSession === sessionId) {
          moveDraft(UNSTARTED_SESSION, firstDraftSession);
          firstDraftSession = null;
        }
        refusal = null;
        textarea?.focus();
      };
    };
    const attachments = images.map(({ url }): MessageAttachment => ({ kind: "image_url", url }));
    // Capture the turn before a slow draft save or connection can outlive it.
    const prompt: TurnPrompt = action === "Send" && !retryOf ? text : {
      content: text,
      ...(retryOf ? { retry_of: retryOf } : {}),
      ...(action === "Steer" ? { steer_turn_id: target } : {}),
      ...(action === "Queue" ? { queue_only: true } : {}),
      ...(action === "Interrupt" ? { interrupt_turn_id: interruptTarget } : {}),
    };
    if (!sessionId) creatingSession = true;
    const result = prepareSendRequest()(prompt, attachments, releaseDraft);
    stirField(0.6);
    if (result) {
      sending = true;
      void result.then(async (sentTo) => {
        await tick();
        if (creatingSession) settleCreation(sentTo);
      }).finally(() => { sending = false; });
    } else {
      creatingSession = false;
    }
  }

  const listId = $props.id();
  let suggestions = $state<SlashSuggestions>();
  let activeId = $state<string>();
  let dismissed = $state(false);
  let caret = $state<number | null>(null);

  function trackCaret() {
    caret = textarea && textarea.selectionStart === textarea.selectionEnd ? textarea.selectionStart : null;
  }

  function trackInput() {
    dismissed = false;
    trackCaret();
  }

  // Match the standalone slash names the gateway recognises. Keep both
  // halves of the draft when completing a word in the middle of a sentence.
  const slash = $derived(dismissed || caret === null ? null : slashContext(content, caret));

  // What a completion replaces is read from the draft as it stands: the
  // text from the slash to the caret, and the name characters after the
  // caret only where the slash through them begins the chosen name, as when
  // the person comes back into a name already typed. Any other word after
  // the caret is the person's: it stays, a space apart from the name.
  function insertCommand(name: string) {
    if (!textarea || !slash) return;
    const { start, end, query, following } = slash;
    const continuesName = name.startsWith(query + following);
    const finish = continuesName ? end + following.length : end;
    const separator = finish === content.length || (following && !continuesName) ? " " : "";
    textarea.setRangeText(`/${name}${separator}`, start, finish, "end");
    if (!separator && textarea.value[textarea.selectionEnd] === " ") {
      const next = textarea.selectionEnd + 1;
      textarea.setSelectionRange(next, next);
    }
    writeDraftText(draftKey, textarea.value);
    textarea.focus();
    dismissed = true;
    trackCaret();
  }

  function handleKeydown(event: KeyboardEvent) {
    if (event.key === "Enter" && event.altKey && event.shiftKey && !event.isComposing) {
      event.preventDefault();
      if (interruptTarget && !event.repeat) send("Interrupt");
      return;
    }
    if (suggestions?.handleKey(event)) return;
    if (event.key === "Enter" && !event.shiftKey && !event.isComposing) {
      event.preventDefault();
      const action = event.altKey && busy ? alternate : primary;
      if (action) send(action);
    }
  }
</script>

{#snippet sendButton(action: Action, main: boolean)}
  <button
    type="button"
    class="btn small reactive action {action.toLowerCase()}"
    class:primary={main}
    class:quiet={!main}
    aria-keyshortcuts={main ? "Enter" : "Alt+Enter"}
    onclick={() => send(action)}
    disabled={cannotSend}
    title={action === "Send" ? "Send message" : queueReason ?? timingHint[action]}
  ><span>{action}</span>{#if main}<Icon name="send" />{/if}</button>
{/snippet}

{#snippet attachControl(label: string, icon: "attach" | "folder", input: HTMLInputElement | undefined, hint: string)}
  <button
    type="button"
    class="icon-btn"
    aria-label={label}
    title={`${label}. ${hint}`}
    disabled={!store || pendingReads > 0 || !canAttach}
    onclick={() => input?.click()}
  ><Icon name={icon} /></button>
{/snippet}

<div class="dock">
  <div class="composer reactive" class:disabled={!store}>
    {#if slash}
      <SlashSuggestions bind:this={suggestions} id={listId} bind:activeId
        query={slash.query} {topicId} agentId={skillAgentId || selectedAgentId}
        choose={insertCommand} dismiss={() => (dismissed = true)} />
    {/if}
    <textarea
      aria-autocomplete="list"
      aria-controls={slash ? listId : undefined}
      aria-activedescendant={slash ? activeId : undefined}
      oninput={trackInput}
      onselectionchange={trackCaret}
      onblur={() => (dismissed = true)}
      onfocus={() => { dismissed = false; trackCaret(); }}
      bind:this={textarea}
      bind:value={() => content, (value) => writeDraftText(draftKey, value)}
      placeholder={awaitingFirstSend
        ? "Write another message. It waits until the connection returns."
        : isStreamingHere && !alternate
          ? "Write the next message (sends when this turn ends)."
          : "Write a message. Type / for skills. Shift+Enter for a new line."}
      rows="2"
      onkeydown={handleKeydown}
      onpaste={handlePaste}
      aria-label="Message"
      aria-describedby={busy || stream?.pendingApproval ? listId + "-timing" : undefined}
    ></textarea>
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
    {#if images.length || materials.length}
      <ul class="attachments" aria-label="Attachments">
        {#each images as image (image.id)}
          <li class="tag attachment attached-image">
            <img src={image.url} alt="" />
            <span>{image.name}<span class="kept-as"> · with your next message</span></span>
            <button type="button" aria-label={`Remove ${image.name}`} title="Remove" onclick={() => removeDraftPictures(draftKey, [image.id])}><Icon name="close" size={0.7} /></button>
          </li>
        {/each}
        {#each materials as material (material.id)}
          <li class="tag attachment">
            <Icon name="attach" size={0.75} />
            <span>{material.title}<span class="kept-as"> · reference for this session</span></span>
            <button type="button" aria-label={`Remove ${material.title}`} title="Remove" onclick={() => removeMaterial(material.id)}><Icon name="close" size={0.7} /></button>
          </li>
        {/each}
      </ul>
    {/if}
    {#if pendingReads > 0}<p class="feedback" role="status">Attaching…</p>{/if}
    {#if effortChanging}<p class="feedback" role="status">Updating effort…</p>{/if}
    {#if attachmentNotice}<p class="feedback" role="status">{attachmentNotice}</p>{/if}
    {#if listingFailure}<p class="feedback" role="status">{listingFailure}</p>{/if}
    {#if attachmentError}<p class="feedback bad" role="alert">{attachmentError}</p>{/if}
    {#if pendingEffort !== null && pendingEffort.model === effortModel}
      <div class="feedback effort-confirmation">
        <p role="alert">
          {#if pendingEffort.cacheModel !== effortModel}
            This conversation stays on {pendingEffort.cacheModel === "" ? inherited?.name : modelLabels[pendingEffort.cacheModel] ?? pendingEffort.cacheModel} until
            your message goes, and changing to {effortName(pendingEffort.value)} now
            {choicesFor(pendingEffort.cacheModel) ? "loses" : "may lose"} its prompt cache, so a reply on it
            would pay for the whole conversation again.
          {:else if choices}
            Changing to {effortName(pendingEffort.value)} loses this model's prompt cache, so the next reply
            pays for the whole conversation again.
          {:else}
            Swage cannot tell whether changing to {effortName(pendingEffort.value)} keeps this model's prompt
            cache. If it does not, the next reply pays for the whole conversation again.
          {/if}
        </p>
        <span class="confirmation-actions">
          <button type="button" class="text-btn" onclick={confirmEffort}>Change effort</button>
          <button type="button" class="text-btn" onclick={() => (pendingEffort = null)}>Keep {effortName(nextEffort)}</button>
        </span>
      </div>
    {/if}
    {#if effortError}<p class="feedback bad" role="alert">Could not change effort: {effortError}</p>{/if}
    {#if stream?.sendError}<p class="feedback bad" role="alert">{stream.sendError}</p>{/if}
    {#if stopError}
      <p class="feedback bad" role="alert">Stop did not reach {isStreamingHere ? "the turn" : "the helpers"}: {stopError}</p>
    {/if}
    {#if refusal && refusal.sessionId === sessionId && refusal.threadId === threadId}
      <div class="feedback bad model-guidance configuration-error">
        <p role="alert">{refusal.reason}</p>
        {#if content && content === refusal.text}
          <CopyMessage {actions} text={content} />
        {/if}
      </div>
    {/if}
    {#each refusedHere as refused (refused.client_id)}
      <div class="feedback bad model-guidance configuration-error">
        <p role="alert">{refused.reason}</p>
        <p>{refused.content || "Message with attachments"}</p>
        <div class="refused-actions">
          {#if refused.content}<CopyMessage {actions} text={refused.content} />{/if}
          {#if restoreFailed === refused.client_id}
            <p role="alert">Your browser could not save this draft. Free some space and try adding it again.</p>
          {/if}
          <button type="button" class="text-btn" disabled={sending || restoring} onclick={() => restoreSend(refused)}>Add to draft</button>
        </div>
      </div>
    {/each}
    {#if topicConfigurationError !== null}
      <p class="feedback bad model-guidance configuration-error" role="alert">{topicConfigurationError}</p>
      {#if onRefreshModels}<button type="button" class="text-btn feedback" onclick={onRefreshModels}>Refresh models</button>{/if}
    {:else if modelChoiceNeeded}
      <p class="feedback bad model-guidance configuration-error" role="alert">
        {#if !modelOverride && inheritedModel?.unavailable_reason}
          The model {missingModel} is {inheritedModel.unavailable_reason}.
        {:else if missingModel === unmatchedModel}
          This session's model, {missingModel}, could not be matched to a model in Settings after an upgrade.
        {:else}
          The model {missingModel} is {modelSwitchedOff ? "switched off in Settings" : "no longer offered"}.
        {/if}
        {hasNoConfiguredModels ? "Switch a model on in Settings to send your message." : "Choose another model to send your message."}
      </p>
    {:else if hasNoConfiguredModels}
      <p class="feedback model-guidance">
        No models are enabled.
        <button type="button" class="text-btn" onclick={() => onNavigate?.("/settings/providers")}>Configure a provider in Settings</button>.
      </p>
    {/if}

    {#if busy || stream?.pendingApproval}
      <p class="feedback" id={listId + "-timing"} role="status">
        {#if alternate && primary !== "Send"}
          {timingHint[primary]} (Enter) · {timingHint[alternate]} (Alt+Enter)
        {:else if queueReason}
          Queue (Enter). {queueReason}
        {/if}
        {#if interruptTarget}
          {interruptHint} (Alt+Shift+Enter)
        {/if}
        {#if stream?.pendingApproval}
          Messages go to the agent. Use the buttons above to answer the question.
        {/if}
      </p>
    {/if}
    <div class="tools">
      {@render attachControl("Attach files", "attach", fileInput, "Images go with your next message. Text files stay with the session for the agent to read.")}
      {@render attachControl("Attach folder", "folder", folderInput, "Its text files stay with the session for the agent to read.")}
      {#if canSelectAgent}
        <AgentPicker definitions={agentDefinitions} bind:selectedAgentId disabled={!store || isStreamingHere} />
      {/if}
      {#if offersEffort}
        <label class="choice">
          <span class="choice-name" aria-hidden="true">Effort</span>
          <select
            bind:this={effortMenu}
            value={shownEffort}
            onchange={(event) => {
              const value = event.currentTarget.value as "" | Effort;
              event.currentTarget.value = shownEffort;
              chooseEffort(value);
            }}
            aria-label="Effort"
            title={`${sessionId ? "How hard the model reasons, from the next reply on" : "How hard the model reasons"}${noEffortSent ? ". This model's default is unknown, so Swage sends no effort setting and uses the provider's default" : ""}`}
            disabled={!store || (!sessionId && isStreamingHere)}
          >
            <option value="">Model default ({defaultEffortWords})</option>
            {#if unofferedEffort}
              <option value={unofferedEffort} disabled>{effortLabels[unofferedEffort]} ({choices ? "not offered by this model" : "this model's levels are unknown"})</option>
            {/if}
            {#each effortOptions as option (option.value)}
              <option value={option.value}>{option.label}</option>
            {/each}
          </select>
        </label>
      {/if}
      {#if inherited || modelOptions.length > 0}
        <label class="choice">
          <span class="choice-name" aria-hidden="true">Model</span>
          <select
            class="model-select"
            value={selectedModel}
            onchange={(event) => chooseModel(event.currentTarget.value)}
            aria-label="Model"
            disabled={!store}
          >
            {#if modelChoiceNeeded}
              <option value={placeholder} disabled>Choose a model</option>
            {/if}
            {#if inherited}
              <option value="" title={inherited.key}>Current · {inherited.name}</option>
            {:else if followDefault && !modelChoiceNeeded && !inheritedModel}
              <option value="">Default · {modelLabels[modelFallback] ?? modelFallback}</option>
            {/if}
            {#each modelOptions as modelId (modelId)}
              <option value={modelId} title={modelId}>{modelLabels[modelId] ?? modelId}</option>
            {/each}
          </select>
        </label>
      {/if}
      <span class="actions">
        {#if isStreamingHere || stream?.savingSend || awaitingConnection || helpersAtWork}
          <button type="button" class="btn small danger action stop" onclick={stop} disabled={stopping} title={stopTitle}>
            <Icon name="stop" /><span>{stopping ? "Stopping…" : "Stop"}</span>
          </button>
        {/if}
        {#if interruptTarget}
          {#key interruptTarget}
            <button type="button" class="btn small quiet action" aria-keyshortcuts="Alt+Shift+Enter"
              title={interruptHint} disabled={cannotSend} onclick={() => send("Interrupt")}>Interrupt and send</button>
          {/key}
        {/if}
        {#each alternate ? [alternate, primary] : [primary] as action (action)}
          {@render sendButton(action, action === primary)}
        {/each}
      </span>
    </div>
  </div>
</div>

<style>
  .dock {
    padding: 0 var(--space-5) var(--space-4);
  }

  /* The composer floats over the foot of the page, so it is boxed. */
  .composer {
    position: relative;
    max-width: 50rem;
    margin: 0 auto;
    border: var(--border-strong);
    border-bottom: 2px solid var(--ink-faint);
    border-radius: var(--radius);
    background: var(--surface);
    transition: border-color 0.25s;
  }

  .composer:focus-within {
    border-bottom-color: var(--accent);
  }

  .composer.disabled {
    opacity: 0.6;
  }

  textarea {
    position: relative;
    z-index: 1;
    display: block;
    width: 100%;
    min-height: 3.5rem;
    max-height: 320px;
    padding: 0.75rem 0.95rem 0.25rem;
    resize: none;
    border: 0;
    background: none;
    color: var(--ink);
    font-size: var(--font-reading);
    line-height: 1.5;
    overflow-y: auto;
  }

  textarea:focus-visible {
    outline: none;
  }

  textarea::placeholder {
    color: var(--ink-faint);
  }

  .attachments {
    position: relative;
    z-index: 1;
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
    padding: var(--space-1) 0.8rem var(--space-2);
    list-style: none;
  }

  .attachment {
    display: inline-flex;
    align-items: center;
    gap: var(--space-2);
    max-width: 100%;
  }

  .attachment > span {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .kept-as {
    color: var(--ink-mute);
  }

  .attachment img {
    width: 1.5rem;
    height: 1.5rem;
    object-fit: cover;
    border-radius: var(--radius);
  }

  .attachment button {
    display: inline-flex;
    color: var(--ink-mute);
  }

  .attachment button:hover {
    color: var(--error);
  }

  .feedback {
    position: relative;
    z-index: 1;
    padding: 0 0.95rem var(--space-2);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
    white-space: pre-line;
    overflow-wrap: anywhere;
  }

  .refused-actions {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
  }

  .feedback.bad {
    color: var(--error);
  }

  .tools {
    position: relative;
    z-index: 1;
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-1) var(--space-2);
    padding: 0.4rem 0.5rem;
    border-top: var(--border);
  }

  /* Keep the actions together at the end of the row. */
  .actions {
    display: inline-flex;
    flex-wrap: wrap;
    justify-content: flex-end;
    gap: var(--space-2);
    margin-left: auto;
  }

  .choice {
    display: inline-flex;
    align-items: center;
    gap: var(--space-1);
    min-width: 0;
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .choice select,
  .tools :global(.agent-picker select) {
    max-width: min(30vw, 13rem);
    min-height: 1.75rem;
    padding: 0 1.3rem 0 0.4rem;
    border: 1px solid transparent;
    border-radius: var(--radius);
    background-color: transparent;
    color: var(--ink);
    font-size: var(--font-label-md);
    text-overflow: ellipsis;
    cursor: pointer;
    transition: border-color 0.15s, background-color 0.15s;
  }

  .choice select:hover:not(:disabled),
  .tools :global(.agent-picker select:hover:not(:disabled)) {
    border-color: var(--rule-soft);
    background-color: var(--surface-2);
  }

  .choice select:disabled,
  .tools :global(.agent-picker select:disabled) {
    opacity: 0.5;
    cursor: not-allowed;
  }

  @media (max-width: 640px) {
    .dock {
      padding: 0 var(--space-2) var(--space-2);
    }

    .choice-name {
      display: none;
    }
  }
</style>
