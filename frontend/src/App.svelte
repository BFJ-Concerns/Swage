<!--
  Root application component.

  Startup sequence:
    1. Create stores (synchronous, no IO).
    2. Wire cross-store events: connection → streaming, reconnect → refresh.
    3. onMount: load the topic list, bring back what this browser kept of
       the person's unsent writing, then initialise the router (reads the
       URL, selects any conversation referenced by the path — which brings
       that conversation's topic into scope).
    4. Render: loading splash → layout, or error screen if the gateway is unreachable.

  The page opens on a session ready for its first message, with every
  session listed beside it; a topic is the context a session carries, never a
  place the user must open first. Nothing is created until the first message
  is sent, in the scope chosen for it (a topic or none).
-->
<script lang="ts">
  import { namedByMessage } from "./lib/message-preview";
  import { pairingRequired } from "./lib/stores/access";
  import { onDestroy, onMount } from "svelte";
  import AppLayout from "./lib/components/AppLayout.svelte";
  import BackgroundField from "./lib/components/BackgroundField.svelte";
  import { fieldClearing } from "./lib/motion/hatching-field";
  import PairingDialog from "./lib/components/PairingDialog.svelte";
  import SetupDialog from "./lib/components/SetupDialog.svelte";
  import Icon from "./lib/components/Icon.svelte";
  import { getConversation, getThread, stopConversationTurn } from "./lib/api/conversations";
  import { accessStatus } from "./lib/protocol/client";
  import { keepsBetweenVisits, openShelf, type Shelf } from "./lib/kept-in-browser";
  import { openPage, type OpenPage } from "./lib/open-pages";
  import { reportTimeZone } from "./lib/person-time-zone";
  import { randomUuid } from "./lib/random-uuid";
  import {
    prepareRescue,
    discardDraft,
    draftConversationIds,
    keepDrafts,
  } from "./lib/stores/drafts";
  import { fetchSettings } from "./lib/api/settings";
  import { modelNames as namesOfModels } from "./lib/model-names";
  import { openSharedWorkSurfaceChannel } from "./lib/api/work-surface";
  import { listEffectiveAgentDefinitions } from "./lib/api/agent-definitions";
  import type { EffectiveAgentDefinitionResponse } from "./lib/protocol/EffectiveAgentDefinitionResponse";
  import type { EffortChoices } from "./lib/protocol/EffortChoices";
  import type { BusySend } from "./lib/protocol/BusySend";
  import type { ConversationStore } from "./lib/stores/conversations";
  import { savedInstallSecurity, topicSecuritySaves } from "./lib/stores/install-security";
  import type { ChosenPermissions, ConversationDetail, MessageView } from "./lib/types";
  import { ApiError } from "./lib/api/error";
  import { createConversationStore } from "./lib/stores/conversations";
  import { createConnectionStore } from "./lib/stores/connection";
  import { createSurfacesStore } from "./lib/stores/surfaces";
  import {
    createStreamingStore,
    isKeptSend,
    withConversationAutoCreate,
    type ConversationCreation,
    type KeptSend,
    type GivenBack,
    type SendsLookedFor,
  } from "./lib/stores/streaming";
  import { PICTURES_LOST } from "./lib/stores/kept-sends";
  import { createTopicStore } from "./lib/stores/topics";
  import { watchOpenConversation } from "./lib/open-conversation-updates";
  import { deletionOutcome, type DeletionAnswer } from "./lib/deletion-words";
  import { watchSessionList } from "./lib/gateway-signal-updates";
  import { followGatewayDisplayPreferences } from "./lib/gateway-display-preferences";
  import { conversationPath, conversationThreadPath, createRouter, libraryPath, shownThreadPath } from "./lib/router";
  import type { Route } from "./lib/router";
  import { getDesktopRuntime } from "./lib/runtime";
  import {
    DISPLAY_PREFERENCES_CHANGED,
    readDisplayPreferences,
    type DisplayPreferences,
  } from "./lib/display-preferences";
  import {
    applyDisplayPreferences,
    backgroundFieldShown,
    watchSystemPreferences,
  } from "./lib/apply-display-preferences";
  import { press, startMotion, trackSurfaces } from "./lib/motion/motion";

  // ---------------------------------------------------------------------------
  // Store creation
  // ---------------------------------------------------------------------------

  const topicStore = createTopicStore();
  let streamingStore: ReturnType<typeof createStreamingStore>;
  // This open page, by a name no other has: the messages sent from it, and
  // its connections, are told by it from those of the person's other tabs.
  const page = randomUuid();
  const conversationStore = createConversationStore(
    (record, threadId, checkMissing) => {
      const coming = streamingStore.reconcileWaitingSends(
        record.id, threadId, record.messages, record.queued, checkMissing, record,
      );
      if (coming || (record.processing && streamingStore.adriftSends(record.id).length)) lookAgainSoon(record.id);
    },
    (conversationId, threadId) => streamingStore.sendsLookedFor(conversationId, threadId),
    (conversationId, threadId) => router.replaceConversationThread(conversationId, threadId),
  );

  // A turn can outlive its socket and the view that sent it. Keep its
  // thread and generation until the gateway record accounts for the ending.
  type TurnRecovery = {
    generation: number;
    threadId: string | null;
    reportMissingRequest: boolean;
    stopping?: boolean;
    ending?: {
      accepts(record: ConversationDetail): boolean;
      visibleMessages: MessageView[];
    };
  };
  const recoveringTurns = new Map<string, TurnRecovery>();

  function recoveringTurn(conversationId: string): TurnRecovery | undefined {
    const recovery = recoveringTurns.get(conversationId);
    if (recovery) {
      const stream = streamingStore.streamFor(conversationId);
      const waiting = recovery.stopping ? stream.isStreaming : connectionStore.hasLocalStream(conversationId);
      if (recovery.ending || (waiting && stream.activeTurnGeneration === recovery.generation)) return recovery;
    }
    recoveringTurns.delete(conversationId);
    return undefined;
  }

  async function refreshRecoveringTurn(conversationId: string, recovery: TurnRecovery): Promise<void> {
    const ending = recovery.ending;
    const isCurrent = () => recoveringTurn(conversationId) === recovery && recovery.ending === ending;
    const record = await conversationStore.refreshConversationRecord(conversationId, recovery.threadId, {
      isCurrent,
      accepts: ending?.accepts,
      before: ending?.visibleMessages,
      reportFailure: true,
    });
    if (!isCurrent()) return;
    if (!record) {
      if (streamingStore.adriftSends(conversationId).length) lookAgainSoon(conversationId);
      return;
    }
    if (ending) {
      recoveringTurns.delete(conversationId);
    } else {
      streamingStore.reconcileAfterReconnect(
        recovery.generation, conversationId, record.messages, record.queued, recovery.reportMissingRequest, record,
      );
      // A pending request can be hidden by the running turn until this
      // read ends it. Give any remaining input its own delivery check.
      if (recovery.reportMissingRequest && (streamingStore.requestStillComing(conversationId, record) ||
          streamingStore.adriftSends(conversationId).length)) {
        lookAgainSoon(conversationId);
      }
    }
  }

  async function refreshObservedConversation(): Promise<void> {
    const conversationId = conversationStore.activeConversation?.id;
    if (!conversationId) return;
    const recovery = recoveringTurn(conversationId);
    if (recovery && conversationStore.branchIdFor(conversationId, recovery.threadId) === (conversationStore.activeThreadId ?? null)) {
      await refreshRecoveringTurn(conversationId, recovery);
      return;
    }

    if (conversationStore.historyRecoveryIncomplete) {
      await conversationStore.refreshConversationRecord(conversationId, conversationStore.activeThreadId ?? null, { reportFailure: true });
      return;
    }

    // A session signal can arrive before a locally sent request reaches the
    // gateway. Its transcript may still be empty while the socket opens.
    const stream = streamingStore.streamFor(conversationId);
    const generation = stream.activeTurnGeneration;
    const isObserving = () => connectionStore.status !== "connected" &&
      !connectionStore.hasLocalStream(conversationId) &&
      stream.activeTurnGeneration === generation;
    if (isObserving()) await conversationStore.refreshActiveConversation(isObserving);
  }

  const connectionStore = createConnectionStore({
    view: page,
    // The gateway offers every waiting question when a connection opens.
    onConnected: (conversationId) => streamingStore.awaitQuestionReplay(conversationId),
    onMessagesWritten: (conversationId, clientIds) => streamingStore.messagesWritten(conversationId, clientIds),
    onReconnect: (conversationId, writtenMessages) => {
      streamingStore.clearConnectionError(conversationId);
      streamingStore.clearShutdownError(conversationId);
      const stream = streamingStore.streamFor(conversationId);
      // A message written to this connection as it opened may still be on
      // its way when the record is read, and the gateway answers for it
      // here. Each one sent before that went to a connection now gone: the
      // record says whether it arrived, at this read or a later one where
      // this fails or finds a turn running.
      const written = new Set(writtenMessages);
      streamingStore.connectionReplaced(conversationId, written);
      if (connectionStore.hasLocalStream(conversationId)) {
        recoveringTurns.set(conversationId, {
          generation: stream.activeTurnGeneration,
          threadId: stream.threadId,
          reportMissingRequest: !stream.unansweredRequest || !written.has(stream.unansweredRequest),
        });
      }
      const recovery = recoveringTurn(conversationId);
      if (recovery) void refreshRecoveringTurn(conversationId, recovery);

      // One the gateway held may have been refused while there was no
      // connection to say so on.
      const threads = new Set([
        ...stream.waitingSends.map((send) => send.thread_id),
        ...streamingStore.adriftSends(conversationId).map((send) => send.threadId),
      ]);
      if (conversationStore.activeConversation?.id === conversationId) {
        threads.add(conversationStore.activeThreadId ?? null);
      }
      if (recovery) threads.delete(conversationStore.branchIdFor(conversationId, recovery.threadId));
      for (const threadId of threads) {
        void conversationStore.refreshConversationRecord(conversationId, threadId, { reportFailure: true }).then((record) => {
          if (!record && streamingStore.adriftSends(conversationId).length) lookAgainSoon(conversationId);
        });
      }
    },
    // A turn followed here goes on where this tab cannot hold its
    // conversation. The record then says what becomes of it, read now and at
    // each session signal, as for a conversation another tab holds.
    onUnavailable: (conversationId) => {
      streamingStore.connectionReplaced(conversationId, new Set());
      if (!connectionStore.hasLocalStream(conversationId)) {
        lookForWhatIsKept(conversationId);
        return;
      }
      const stream = streamingStore.streamFor(conversationId);
      const recovery = { generation: stream.activeTurnGeneration, threadId: stream.threadId, reportMissingRequest: true };
      recoveringTurns.set(conversationId, recovery);
      void refreshRecoveringTurn(conversationId, recovery);
    },
    // A socket that can no longer be opened because its session is gone.
    onDeleted: (conversationId) => sessionDeleted(conversationId),
  });

  // What this browser keeps for the person between visits to the page:
  // opened at startup, and null until then and where it keeps nothing.
  let shelf: Shelf | null = null;
  // Where a message that was not sent waits to be sent again: saved, where
  // the browser keeps anything, and otherwise held by this page alone.
  const heldThere = $derived($keepsBetweenVisits
    ? "It is saved there so you can send it again."
    : "It is held there for you to send again, until this page is closed or reloaded.");
  let openPages: OpenPage | null = null;
  onDestroy(() => openPages?.close());
  const KEPT_SEND = "sent:";

  streamingStore = createStreamingStore({
    conversationStore,
    connectionStore,
    page,
    keptSends: {
      put: (send) => shelf?.put(KEPT_SEND + send.client_id, send),
      remove: (clientId) => shelf?.remove(KEPT_SEND + clientId),
    },
    stopTurn: async (id) => {
      const stream = streamingStore.streamFor(id);
      const generation = stream.activeTurnGeneration;
      const threadId = connectionStore.hasLocalStream(id) ? stream.threadId : conversationStore.activeThreadId ?? null;
      await stopConversationTurn(id);
      if (!stream.isStreaming || stream.activeTurnGeneration !== generation) return;
      const recovery = { generation, threadId, stopping: true, reportMissingRequest: false };
      recoveringTurns.set(id, recovery);
      void refreshRecoveringTurn(id, recovery);
    },
  });

  // The messages whose turn ended before the gateway said that it held them.
  function endedUnheld(conversationId: string): string[] {
    return streamingStore.streamFor(conversationId).waitingSends
      .filter((send) => send.turnEnded).map((send) => send.client_id);
  }

  connectionStore.onServerEvent((event, conversationId) => {
    const recovery = recoveringTurn(conversationId);
    const recordedEnding = recovery && !recovery.ending && streamingStore.recordedTurnEnding(conversationId);
    const endedBefore = new Set(endedUnheld(conversationId));
    streamingStore.handleServerEvent(event, conversationId, Boolean(recordedEnding));
    // This socket may hear the refusal of a message sent by another
    // page before storage has caught up with its queue acknowledgement.
    if (event.type === "message_refused" && event.client_id && shelf &&
        !streamingStore.hasKeptSend(conversationId, event.client_id)) {
      const readAt = streamingStore.keptSendChanges;
      const clientId = event.client_id;
      void shelf.get(KEPT_SEND + clientId).then((send) => {
        if (!isKeptSend(send) || send.conversation_id !== conversationId || send.client_id !== clientId) return;
        streamingStore.refusedElsewhere(send, event.message, readAt);
        lookForWhatIsKept(conversationId);
      }).catch((error: unknown) => console.warn("Could not read the refused message:", error));
    }
    // The gateway may have refused a message, or failed a turn, over a model
    // that has changed. A message the page could not send says nothing of
    // the models, and the read would fail with the connection.
    const fromGateway = event.type === "turn_failed" ||
      (event.type === "message_refused" && event.code !== "not_connected");
    if (fromGateway && conversationStore.activeConversation?.id === conversationId) {
      void refreshScopeModels();
    }
    // A turn's ending may leave its thread idle, and only an idle thread's
    // record says that a message sent before a reconnect did not arrive.
    const turnEnded = event.type === "turn_complete" || event.type === "output_schema_failed" ||
      event.type === "cancelled" || event.type === "turn_failed" || event.type === "turn_interrupted";
    // An error can also end a send the gateway never said it held, and
    // nothing further need come of that one.
    const endedNow = endedUnheld(conversationId).some((id) => !endedBefore.has(id));
    // A reply to one member of a batch says nothing about a neighbour
    // refused while this page was away. Check every send still unsettled.
    if ((turnEnded || (endedNow && event.type === "error")) && streamingStore.adriftSends(conversationId).length > 0) {
      lookForWhatIsKept(conversationId);
    }
    if (recordedEnding && endedNow) {
      // The gateway may never have stored the message this turn was for, so
      // no record of its ending need come: the message is looked for instead.
      recoveringTurns.delete(conversationId);
    } else if (recordedEnding && (
      !connectionStore.hasLocalStream(conversationId) ||
      streamingStore.streamFor(conversationId).activeTurnGeneration !== recovery.generation
    )) {
      // Settle the live controls immediately. A second read includes the
      // recorded ending and retires any read that began while it was running.
      const turnId = turnEnded ? event.turn_id : undefined;
      const active = conversationStore.activeConversation;
      recovery.ending = {
        accepts: (record) => recordedEnding(record.messages, turnId),
        visibleMessages: active?.id === conversationId &&
          (conversationStore.branchIdFor(conversationId, recovery.threadId) === conversationStore.activeThreadId ||
            active.root_thread_id === undefined)
          ? active.messages : [],
      };
      void refreshRecoveringTurn(conversationId, recovery);
    }
  });

  // Bring back what the person wrote here before the page was last closed
  // or reloaded: each conversation's draft, and each message sent that the
  // gateway had not answered for. All of it is taken up as it is read, so
  // that whatever another tab does with it from then on is followed here; what
  // the gateway says of each conversation is asked for in the background, so
  // that one slow answer never holds the page on the loading screen.
  async function takeUpWhatWasKept(): Promise<void> {
    const { kept_for: keptFor } = await accessStatus();
    if (!keptFor) return;
    shelf = await openShelf(keptFor);
    if (!shelf) return;
    const activeShelf = shelf;
    const pages = openPage(page);
    openPages = pages;
    // Only an outstanding socket write needs the sending tab. Once the
    // gateway held or refused the message every tab can check its fate.
    const following = new Set([page]);
    const succeeded = new Map<string, "closed" | "silent">();
    const follow = (other: string): void => {
      if (following.has(other)) return;
      following.add(other);
      void pages.succeed(other).then((status) => {
        succeeded.set(other, status);
        return takeUp();
      }).catch((error: unknown) =>
        console.warn("Could not bring back what was sent from another tab:", error));
    };
    function consider(send: KeptSend, readAt: number): void {
      if (streamingStore.hasKeptSend(send.conversation_id, send.client_id)) return;
      if (send.page) follow(send.page);
      const status = send.page ? succeeded.get(send.page) ?? "open" : undefined;
      streamingStore.takeUpKeptSends([send], readAt, status);
    }
    const takeUp = async (): Promise<void> => {
      const readAt = streamingStore.keptSendChanges;
      for (const [key, value] of await activeShelf.entries()) {
        if (key.startsWith(KEPT_SEND) && isKeptSend(value)) consider(value, readAt);
      }
      lookForWhatIsKept();
    };
    activeShelf.onChangedElsewhere((key) => {
      if (!key.startsWith(KEPT_SEND)) return;
      const clientId = key.slice(KEPT_SEND.length);
      if (!clientId) return;
      // A storage change can supersede the whole-shelf read made on
      // takeover. Consider this message under the change's own revision.
      const read = activeShelf.get(key);
      const synced = streamingStore.syncKeptSendFromStorage(clientId, () => read);
      const readAt = streamingStore.keptSendChanges;
      void Promise.all([synced, read]).then(([, send]) => {
        if (!isKeptSend(send)) return;
        consider(send, readAt);
        lookForWhatIsKept(send.conversation_id);
      }).catch((error: unknown) => console.warn("Could not check a message from another tab:", error));
    });
    await keepDrafts(activeShelf);
    await takeUp();
  }

  // A conversation's record may be read while the gateway is still taking a
  // message in: it is read again until the message is in it, or is known not
  // to have come.
  const LOOK_AGAIN_MS = 2_000;
  const lookingAgain = new Map<string, ReturnType<typeof setTimeout>>();
  onDestroy(() => {
    for (const timer of lookingAgain.values()) clearTimeout(timer);
  });

  function lookAgainSoon(conversationId: string): void {
    if (lookingAgain.has(conversationId)) return;
    lookingAgain.set(conversationId, setTimeout(() => {
      lookingAgain.delete(conversationId);
      const recovery = recoveringTurn(conversationId);
      if (recovery) void refreshRecoveringTurn(conversationId, recovery).then(() => lookForWhatIsKept(conversationId));
      else lookForWhatIsKept(conversationId);
    }, LOOK_AGAIN_MS));
  }

  // Track in-flight lookups per conversation so a signal arriving while one
  // is running triggers one more check after it finishes.
  const pendingSendLookups = new Set<string>();
  const pendingSendLookupStale = new Set<string>();

  // Ask the gateway again about what is kept here for `conversationId`, or
  // for every conversation, whichever session the page shows: what became of
  // each send that only its thread's record can say (one sent to a
  // conversation still working when the page reloaded, say, once its turn
  // ends), and whether a conversation out of view that holds a message given
  // back, or words in its message box, still exists. The same is asked of
  // the session a library adds to where none is open, as on a page reloaded
  // there: nothing else this page reads would say that it has been deleted.
  function lookForWhatIsKept(conversationId?: string): void {
    // Even a connected page can have missed a refusal before it attached.
    const adrift = streamingStore.adriftSends(conversationId).map((send) => send.conversationId);
    const heldOffScreen = [
      ...streamingStore.givenBackIn.map((place) => place.conversationId),
      ...draftConversationIds(),
      ...(currentRoute.library && currentRoute.librarySessionId ? [currentRoute.librarySessionId] : []),
    ].filter((id) => (conversationId === undefined || id === conversationId) &&
      id !== conversationStore.activeConversation?.id);
    for (const id of new Set([...adrift, ...heldOffScreen])) {
      if (pendingSendLookups.has(id)) {
        pendingSendLookupStale.add(id);
        continue;
      }
      pendingSendLookups.add(id);
      void (async () => {
        try {
          const threads = new Map<string | null, SendsLookedFor>();
          for (const { threadId } of streamingStore.adriftSends(id)) {
            threads.set(threadId, streamingStore.sendsLookedFor(id, threadId));
          }
          // In the open thread, also install the fresh queue and
          // transcript. A missed Stop or refusal can have changed both.
          const active = conversationStore.activeThreadId ?? null;
          if (conversationStore.activeConversation?.id === id && threads.has(active) && !recoveringTurn(id)) {
            try {
              const refreshed = await conversationStore.refreshConversationRecord(id, active);
              if (!refreshed) lookAgainSoon(id);
              threads.delete(active);
              if (threads.size === 0) return;
            } catch (error) {
              // A missing branch and a deleted session need different
              // handling. Check the session first below.
              if (!(error instanceof ApiError && error.status === 404)) {
                console.warn("Could not check kept messages in conversation record:", error);
                lookAgainSoon(id);
                return;
              }
            }
          }
          let record: ConversationDetail;
          try {
            record = await getConversation(id);
          } catch (error) {
            if (error instanceof ApiError && error.status === 404) sessionDeleted(id);
            else {
              console.warn("Could not check kept messages in conversation record:", error);
              if (threads.size) lookAgainSoon(id);
            }
            return;
          }
          for (const [threadId, sends] of threads) {
            let snapshot: Pick<ConversationDetail, "messages" | "queued">;
            let processing = false;
            try {
              const branch = threadId === null ? undefined : await getThread(threadId);
              snapshot = branch ?? record;
              processing = branch?.state === "processing";
            } catch (error) {
              if (error instanceof ApiError && error.status === 404) snapshot = { messages: [], queued: record.queued };
              else {
                console.warn("Could not check kept messages in thread record:", error);
                lookAgainSoon(id);
                continue;
              }
            }
            if (streamingStore.reconcileWaitingSends(id, threadId, snapshot.messages, snapshot.queued, sends, {
              arriving: record.arriving, view: record.view, processing,
            })) {
              lookAgainSoon(id);
            }
          }
        } finally {
          pendingSendLookups.delete(id);
          if (pendingSendLookupStale.delete(id)) lookForWhatIsKept(id);
        }
      })();
    }
  }

  function isGivenBackInView(place: GivenBack): boolean {
    if (
      currentRoute.settingsTab !== null ||
      currentRoute.settingsTopicSlug !== null ||
      currentRoute.workflowRunId !== null ||
      currentRoute.browser !== null ||
      currentRoute.library ||
      currentRoute.place !== null
    ) {
      return false;
    }
    if (conversationStore.activeConversation?.id !== place.conversationId) return false;
    return conversationStore.branchIdFor(place.conversationId, place.threadId) ===
      (conversationStore.activeThreadId ?? null);
  }

  // Messages that did not go, in a session or branch the person is not
  // looking at. Dismissals are per message, never per conversation.
  let dismissedUnsent = $state<readonly string[]>([]);

  // Which session a message did not go in, named as the list of sessions
  // names it. One with no name yet is told by the message itself.
  function notSentIn(place: GivenBack): string {
    const session = conversationStore.conversations.find((listed) => listed.id === place.conversationId);
    const opening = session?.opening_message ?? session?.message_preview;
    if (opening) return `A message you sent in the session ${namedByMessage(opening)} was not sent.`;
    const there = streamingStore.streamFor(place.conversationId);
    const words = [...there.refusedSends, ...there.waitingSends]
      .find((send) => send.client_id === place.clientId)?.content.trim();
    return words
      ? `A message you sent in another session was not sent: ${namedByMessage(words)}.`
      : "A message you sent in another session was not sent.";
  }
  const unsentElsewhere = $derived(streamingStore.givenBackIn.filter((place) =>
    !isGivenBackInView(place) && !dismissedUnsent.includes(place.clientId)));

  // Surfaces and session lists share the gateway’s page-wide signal channel.
  const surfacesStore = createSurfacesStore();
  onDestroy(() => surfacesStore.stopListening());

  // ---------------------------------------------------------------------------
  // Router-aware conversation actions
  // ---------------------------------------------------------------------------
  // These wrappers add URL and WebSocket side effects to the raw store methods.
  // Child components receive a proxy shaped like ConversationStore that calls
  // these instead of the originals, keeping the URL and connection in sync.

  // Opens a conversation on the thread an address names: a branch by its id,
  // the main thread for null, and for an address that names none, the thread
  // something last happened on.
  async function openConversation(
    id: string, isCurrent: () => boolean, sourceThread?: string | null,
  ): Promise<void> {
    actionError = null;
    scopeGeneration += 1;
    const generationBefore = streamingStore.streamFor(id).activeTurnGeneration;
    await conversationStore.selectConversation(id, isCurrent, (record) => {
      connectionStore.connectTo(id);
      if (!connectionStore.hasLocalStream(id)) return;
      const stream = streamingStore.streamFor(id);
      const generation = stream.activeTurnGeneration;
      // A terminal row for this turn retires its live output, even if the
      // socket missed the ending: in the same update as the selected
      // transcript when the turn ran there, else once its own thread is read.
      const settleFrom = (messages: MessageView[], queued: ConversationDetail["queued"]) => {
        if (!streamingStore.recordedTurnEnding(id)(messages)) return;
        streamingStore.reconcileAfterReconnect(generation, id, messages, queued, false);
        recoveringTurn(id);
      };
      if (conversationStore.branchIdFor(id, stream.threadId) === null) {
        // A turn that began while the record was read may not be in it yet,
        // which says nothing of whether it has ended.
        if (generation !== generationBefore && stream.turnId &&
            !record.messages.some((row) => row.turn_id === stream.turnId)) return;
        settleFrom(record.messages, record.queued);
        return;
      }
      void conversationStore.refreshConversationRecord(id, stream.threadId, {
        isCurrent: () => stream.activeTurnGeneration === generation,
        reportFailure: true,
      }).then((thread) => {
        if (thread) settleFrom(thread.messages, thread.queued);
      });
    }, sourceThread);
    if (!isCurrent()) return;
    // The address named a branch this conversation does not have: its main
    // thread is shown, and the person is told why.
    if (sourceThread && conversationStore.branchIdFor(id, sourceThread) !== (conversationStore.activeThreadId ?? null)) {
      actionError = "Could not open branch";
    }
    if (currentRoute.surfaceId) surfacesOpen = true;
    pendingStart = null;

    const conversation = conversationStore.activeConversation;
    if (conversation) {
      await bringScopeIntoView(conversation.topic_id ?? null, undefined, true).catch((error) => {
        if (isCurrent()) actionError = describeActionError("Could not load session scope", error);
      });
    }
  }

  // The sidebar and agent list follow the session's scope: its topic, or
  // the general scope for a session without one. Opening a conversation
  // reads the catalogue again so it reflects current scope files.
  async function bringScopeIntoView(
    topicId: string | null,
    knownDefinitions?: EffectiveAgentDefinitionResponse[],
    reopening = false,
  ): Promise<void> {
    const inView = topicStore.currentTopic?.id ?? null;
    if (inView === topicId && scopeLoadedFor === topicId) {
      if (reopening) await loadScopeAgentDefinitions(topicId);
      return;
    }
    scopeLoadedFor = topicId;
    agentDefinitions = knownDefinitions ?? [];
    scopedCatalogueError = null;
    // Clear the old rows before publishing the new scope. Awaiting even a
    // local topic selection can yield a rendered frame beneath its header.
    const loading = conversationStore.loadConversations(topicId);
    if (topicId && inView !== topicId) {
      await Promise.all([loading, topicStore.selectTopic(topicId)]);
    } else {
      if (!topicId && inView) topicStore.closeTopic();
      await loading;
    }
    if (scopeLoadedFor === topicId) await loadScopeAgentDefinitions(topicId);
  }

  let scopeDefinitionsGeneration = 0;
  let scopedCatalogueError = $state<string | null>(null);

  async function refreshScopeModels(): Promise<void> {
    if (scopeLoadedFor === undefined) return;
    const open = conversationStore.activeConversation;
    await loadScopeAgentDefinitions(scopeLoadedFor, open?.inherited_model && !open.selected_model_id ? open : null);
  }

  async function loadScopeAgentDefinitions(topicId: string | null, helper: ConversationDetail | null = null): Promise<void> {
    const generation = ++scopeDefinitionsGeneration;
    try {
      const [definitions, detail] = await Promise.all([
        listEffectiveAgentDefinitions(topicId),
        helper ? getConversation(helper.id) : null,
      ]);
      if (generation === scopeDefinitionsGeneration && scopeLoadedFor === topicId) {
        agentDefinitions = definitions;
        scopedCatalogueError = null;
        // A settings change can withdraw the inherited model at its source.
        // Keep live messages, the branch in view and any newer choice.
        const current = conversationStore.activeConversation;
        if (detail && current?.id === detail.id && current.inherited_model === helper?.inherited_model &&
            !current.selected_model_id && !current.unmatched_model_choice) {
          conversationStore.replaceActiveConversationIfCurrent?.({
            ...current,
            inherited_model: detail.inherited_model,
            selected_model_id: detail.selected_model_id,
            unmatched_model_choice: detail.unmatched_model_choice,
          });
        }
      }
    } catch (error) {
      if (generation === scopeDefinitionsGeneration && scopeLoadedFor === topicId) {
        agentDefinitions = [];
        scopedCatalogueError = "Could not load the conversation's models. Refresh models to try again.";
      }
      console.error("Failed to load agent definitions:", error);
    }
  }

  // The scope whose sidebar and agent list are loaded; null for the general
  // scope, undefined before any load.
  let scopeLoadedFor: string | null | undefined = undefined;

  // Connect and navigate only if this creation still owns the view.
  async function createAndNavigate(
    selectedModelId?: string | null,
    agentId?: string | null,
    effort?: import("./lib/protocol/Effort").Effort | null,
  ): Promise<ConversationCreation> {
    const generation = ++scopeGeneration;
    try {
      actionError = null;
      // The scope in view, or none: a conversation started without a topic
      // runs in the general scope.
      const topicId = topicStore.currentTopic?.id ?? null;
      const made = await conversationStore.createConversation(
        topicId,
        selectedModelId,
        agentId,
        effort,
        () => generation === scopeGeneration,
        draftPermissions,
      );
      // The person has gone elsewhere since: the session exists, and is
      // left where it was made for whatever was sent in it.
      if (generation !== scopeGeneration) return made ? { status: "left", id: made } : { status: "superseded" };
      const id = conversationStore.activeConversation?.id;
      if (!id) return { status: "failed" };
      pendingStart = null;
      connectionStore.connectTo(id);
      router.navigate(conversationPath(id));
      return { status: "created", id };
    } catch (err) {
      // Said wherever the person now is: what they sent or attached was
      // waiting on this session, and has not gone.
      actionError = describeActionError("Could not create session", err);
      return generation !== scopeGeneration ? { status: "superseded" } : { status: "failed" };
    }
  }

  // Bumped whenever the scope in view changes, so an in-flight creation can
  // tell it has been overtaken.
  let scopeGeneration = 0;

  function startNewConversation(): void {
    notFound = false;
    void startSession({ topicId: topicStore.currentTopic?.id ?? null, agentId: null });
  }

  // ---------------------------------------------------------------------------
  // Deletion
  // ---------------------------------------------------------------------------

  // What this tab is itself deleting. A session that goes with it goes by
  // the person's own doing here, and the deletion's own answer says what
  // became of it: that is not news of a deletion made somewhere else.
  const deletingSessions = new Set<string>();
  const deletingTopics = new Set<string>();

  // What a deletion made here kept on the disk or deleted besides, told
  // once the deleted thing has gone from view. Each stays until dismissed.
  let deletionNotices = $state<{ id: number; deleted: "session" | "topic"; lines: string[] }[]>([]);
  let deletionNoticeCount = 0;
  // Notices for unsent messages, given back or still being written, rescued
  // from a conversation that was deleted off-screen elsewhere, so the person
  // knows where to find them.
  let rescuedNotices = $state<{ id: number; count: number; picturesLost: boolean }[]>([]);
  let rescuedNoticeCount = 0;
  const rescuing = new Set<string>();
  let rescueFailed = $state<string[]>([]);

  function tellDeletionOutcome(deleted: "session" | "topic", answer: DeletionAnswer): void {
    const lines = deletionOutcome(deleted, answer);
    deletionNotices.push({ id: ++deletionNoticeCount, deleted, lines });
  }

  // Nothing runs, waits for an answer or is followed here in a session that
  // no longer exists, and nothing sent there waits to go or to be sent again.
  function forgetSession(
    id: string,
    rescue?: Parameters<typeof streamingStore.forgetSends>[1],
  ) {
    recoveringTurns.delete(id);
    streamingStore.endDeletedConversation(id);
    return streamingStore.forgetSends(id, rescue);
  }

  // A session open here, or one holding kept sends or drafts off-screen, was
  // deleted somewhere else: in another window, or by an agent deleting it or
  // its topic. This tab learns of it from a read the gateway answers with
  // "not found", or from a socket that can no longer be opened. The person did
  // not delete it in this tab, so its draft and any kept sends are rescued
  // into the unstarted session's draft before the deleted session is forgotten.
  function sessionDeleted(id: string): void {
    const open = conversationStore.activeConversation;
    if (deletingSessions.has(id)) return;
    if (open?.id === id && open.topic_id && deletingTopics.has(open.topic_id)) return;
    // One out of view may belong to the topic being deleted here, and its
    // words go with it. What is kept is looked for again once that is done.
    if (open?.id !== id && deletingTopics.size > 0) return;
    const inViewHere = open?.id === id || currentRoute.conversationId === id;
    // The library's address names the session it adds to, open here or not.
    // The library stays in view even if the session was open. The new draft
    // does not, so the person is told where their words went.
    const namedByLibrary = currentRoute.library && currentRoute.librarySessionId === id;
    if (rescuing.has(id) || rescueFailed.includes(id)) return;
    rescuing.add(id);
    let rescuedCount = draftConversationIds().includes(id) ? 1 : 0;
    let picturesLost = false;
    const saved = forgetSession(id, (sends) => {
      rescuedCount += sends.length;
      picturesLost = sends.some((send) => send.left_out?.includes("attachments"));
      return prepareRescue(id, sends);
    });
    const finish = (ok: boolean) => {
      rescuing.delete(id);
      if (!ok) {
        rescueFailed = [...rescueFailed, id];
        return;
      }
      if ((!inViewHere || namedByLibrary) && rescuedCount > 0) {
        rescuedNotices = [...rescuedNotices, { id: ++rescuedNoticeCount, count: rescuedCount, picturesLost }];
      }
      // A tab may have handed over more sends while IndexedDB was busy.
      if (streamingStore.keptConversationIds().includes(id)) sessionDeleted(id);
    };
    if (typeof saved === "boolean") finish(saved);
    else void saved.then(finish);
    if (!inViewHere && !namedByLibrary) return;
    router.conversationDeleted(id);
    void conversationStore.refreshConversations!();
    // Its topic may have been deleted with it.
    void leaveDeletedScope(true);
  }

  // The scope in view is a topic that has been deleted: the general scope
  // takes its place, so that the session about to start has somewhere to be.
  async function leaveDeletedScope(readTopics: boolean): Promise<void> {
    const topicId = scopeLoadedFor;
    if (!topicId) return;
    try {
      if (readTopics) await topicStore.loadTopics();
      if (scopeLoadedFor !== topicId || topicStore.topics.some((topic) => topic.id === topicId)) return;
      scopeGeneration += 1;
      if (pendingStart?.topicId === topicId) pendingStart = { topicId: null, agentId: null };
      await bringScopeIntoView(null);
    } catch (error) {
      console.error("Failed to leave a deleted topic's scope:", error);
    }
  }

  // Deletes a topic from its settings page, and rejects where the gateway
  // refuses, for that page to say. The topic's sessions go with it: the one
  // open here leaves the view, work followed in any of them is followed no
  // longer, and what the gateway kept or deleted besides is told wherever
  // the person goes next.
  async function deleteTopic(topicId: string): Promise<void> {
    deletingTopics.add(topicId);
    let answer;
    try {
      // Asked before the topic goes: afterwards the gateway can say that a
      // session is gone, and not whether it went with this topic.
      const holdingUnsent = await sessionsHoldingUnsent(topicId);
      answer = await topicStore.deleteTopic(topicId);
      const clearDeleted = (id: string) => {
        forgetSession(id);
        discardDraft(id);
      };
      const deleted = new Set([...answer.conversations_stopped, ...holdingUnsent]);
      if (scopeLoadedFor === topicId) {
        for (const summary of conversationStore.conversations) deleted.add(summary.id);
      }
      const open = conversationStore.activeConversation;
      if (open?.topic_id === topicId) deleted.add(open.id);
      for (const id of deleted) clearDeleted(id);
      if (open && deleted.has(open.id)) {
        scopeGeneration += 1;
        connectionStore.deselect?.();
        conversationStore.clearActiveConversation();
      }
    } finally {
      deletingTopics.delete(topicId);
      // A session found gone meanwhile that was not the topic's was deleted
      // somewhere else, and what was unsent in it is still the person's.
      if (deletingTopics.size === 0) lookForWhatIsKept();
    }
    tellDeletionOutcome("topic", answer);
    await leaveDeletedScope(false);
  }

  // The sessions of a topic with a message or a draft kept here for them. One
  // that cannot be read is left out: if it proves to be gone, its words move
  // to the next session's box, where the person can clear them, and not away.
  async function sessionsHoldingUnsent(topicId: string): Promise<string[]> {
    const holding = new Set([...streamingStore.keptConversationIds(), ...draftConversationIds()]);
    const inTopic = await Promise.all([...holding].map(async (id) => {
      try {
        return (await getConversation(id)).topic_id === topicId ? [id] : [];
      } catch {
        return [];
      }
    }));
    return inTopic.flat();
  }

  async function deleteAndNavigate(id: string): Promise<void> {
    actionError = null;
    let answer;
    deletingSessions.add(id);
    try {
      answer = await conversationStore.deleteConversation(id);
    } catch (error) {
      deletingSessions.delete(id);
      // Something else deleted it first: the person asked to delete it here,
      // so clear its state without rescuing its draft or kept sends.
      if (error instanceof ApiError && error.status === 404) {
        forgetSession(id);
        discardDraft(id);
        const inViewHere = conversationStore.activeConversation?.id === id || currentRoute.conversationId === id;
        if (inViewHere) {
          router.conversationDeleted(id);
          void conversationStore.refreshConversations!();
          void leaveDeletedScope(true);
        }
      } else {
        actionError = describeActionError("Could not delete session", error);
      }
      return;
    }
    deletingSessions.delete(id);
    forgetSession(id);
    // What was being written in a session the person deleted goes with it.
    discardDraft(id);
    tellDeletionOutcome("session", answer);
    // A library opened from it has no session to add to now, and no way back.
    if (currentRoute.library && currentRoute.librarySessionId === id) {
      connectionStore.deselect?.();
      await router.navigate(libraryPath(), { replace: true });
      return;
    }
    if (currentRoute.conversationId !== id) return;

    connectionStore.deselect?.();
    const next = conversationStore.conversations[0];
    await router.navigate(next ? conversationPath(next.id) : "/", { replace: true });
  }

  // Child components use the same navigation path as conversation links.
  const routerAwareStore: ConversationStore = {
    get conversations() {
      return conversationStore.conversations;
    },
    get activeConversation() {
      return conversationStore.activeConversation;
    },
    get isLoading() {
      return conversationStore.isLoading;
    },
    get historyRecoveryIncomplete() {
      return conversationStore.historyRecoveryIncomplete;
    },
    get activeThreadId() {
      return conversationStore.activeThreadId;
    },
    get branches() {
      return conversationStore.branches;
    },
    loadConversations: (topicId) =>
      conversationStore.loadConversations(topicId),
    refreshConversations: () => conversationStore.refreshConversations!(),
    selectConversation: (id) => router.navigate(conversationPath(id), { keepPreviousOnMissing: true }),
    // The proxy captures topicId from topicStore at call time so child
    // components don't need to know about topics.
    createConversation: async (_topicId, selectedModelId, agentId, effort) => {
      await createAndNavigate(selectedModelId, agentId, effort);
    },
    deleteConversation: deleteAndNavigate,
    clearActiveConversation: () => conversationStore.clearActiveConversation(),
    appendOptimisticUserMessage: (msg) =>
      conversationStore.appendOptimisticUserMessage(msg),
    appendAssistantMessage: (msg, conversationId) =>
      conversationStore.appendAssistantMessage(msg, conversationId),
    appendRecordedMessage: (msg, conversationId) =>
      conversationStore.appendRecordedMessage(msg, conversationId),
    appendQueuedMessage: (queued, conversationId) =>
      conversationStore.appendQueuedMessage(queued, conversationId),
    clearQueuedMessages: (conversationId, queuedIds) =>
      conversationStore.clearQueuedMessages(conversationId, queuedIds),
    refreshActiveConversation: (shouldInstall) =>
      conversationStore.refreshActiveConversation(shouldInstall),
    async selectThread(threadId) {
      const id = conversationStore.activeConversation?.id;
      const previous = conversationStore.activeThreadId ?? null;
      if (id && threadId === previous) {
        const recovery = recoveringTurn(id);
        if (recovery && conversationStore.branchIdFor(id, recovery.threadId) === threadId) {
          await refreshRecoveringTurn(id, recovery);
          return;
        }
      }
      await conversationStore.selectThread!(threadId);
    },
    branchFrom: (messageId, before, signal) => conversationStore.branchFrom!(messageId, before, signal),
    openBranch: (conversationId, branch) => conversationStore.openBranch!(conversationId, branch),
    abandonActiveBranch: () => conversationStore.abandonActiveBranch!(),
  };

  // The streaming store handed to the layout: identical to the base store,
  // except that sending with no conversation in scope creates one in the
  // current topic first (connect, then dispatch — the WebSocket client queues
  // the frame during the handshake). The composer that renders in an empty
  // topic therefore just works instead of dropping the message.
  const composerStreamingStore = withConversationAutoCreate(streamingStore, {
    activeConversationId: () => conversationStore.activeConversation?.id ?? null,
    createConversation: createAndNavigate,
    // Added to the reason the creation gave, so that one notice says both.
    messageLeftUnsent: () => {
      const why = actionError ? `${actionError.replace(/[.\s]*$/, "")}. ` : "";
      actionError = `${why}Your message was not sent. It is still in the message box of a new session.`;
    },
  });

  // ---------------------------------------------------------------------------
  // Router
  // ---------------------------------------------------------------------------
  // Links, session selectors and browser history share the same loading path.

  function handleRouteChange(route: Route, threadReplaced: boolean): void {
    const leavingSurface = currentRoute.surfaceId !== null &&
      currentRoute.conversationId === route.conversationId;
    currentRoute = route;
    notFound = route.notFound;
    deletedElsewhere = route.deleted;
    // A URL that names a surface opens the surfaces pane beside the
    // conversation, and one that stops naming it closes the pane. A switch of
    // thread leaves the pane as the person had it, whatever the address names.
    if (!threadReplaced && route.conversationId && route.conversationId === conversationStore.activeConversation?.id) {
      if (route.surfaceId) surfacesOpen = true;
      else if (leavingSurface) surfacesOpen = false;
    }
    // A conversation the URL named is gone. Someone who was working in a
    // scope stays there with the composer ready, so the next message starts
    // afresh where they were; with no scope in view, a draft is started.
    if (route.notFound && scopeLoadedFor !== undefined && !pendingStart) {
      draftPermissions = null;
      pendingStart = { topicId: scopeLoadedFor, agentId: null };
    }
    ensureDraft();
  }

  const router = createRouter({
    conversationStore: {
      get activeConversationId() {
        return conversationStore.activeConversation?.id ?? null;
      },
      get activeThreadId() {
        return conversationStore.activeThreadId ?? null;
      },
      checkConversationExists: async (id) => {
        await getConversation(id);
      },
      clearActiveConversation: () => {
        scopeGeneration += 1;
        connectionStore.deselect?.();
        conversationStore.clearActiveConversation();
        pendingStart = null;
      },
      selectConversation: openConversation,
    },
    onRouteChange: handleRouteChange,
    onNavigationError: (error) => {
      actionError = describeActionError("Could not open session", error);
    },
  });

  // ---------------------------------------------------------------------------
  // UI state
  // ---------------------------------------------------------------------------

  let isInitialising = $state(true);
  let loadError = $state<string | null>(null);
  let actionError = $state<string | null>(null);

  function describeActionError(action: string, error: unknown): string {
    const detail = error instanceof Error ? error.message : String(error);
    return `${action}: ${detail}`;
  }
  // Set to true when the router detects that the URL contained a stale ID,
  // or is told that the session open here is gone.
  let notFound = $state(false);
  // With it, whether the session had been open here, so that the page knows
  // it was deleted and need not guess.
  let deletedElsewhere = $state(false);
  // Whether the session's surfaces are open beside its conversation.
  let surfacesOpen = $state(false);
  let currentRoute = $state<Route>(router.currentRoute);
  let globalModelOptions = $state<string[]>([]);
  // What each offered model is called in place of its catalogue key.
  let modelNames = $state<Record<string, string>>({});
  // What each model offers someone choosing its effort, by catalogue key.
  let busySend = $state<BusySend>("steer");
  let modelEffortChoices = $state<Record<string, EffortChoices>>({});
  let switchedOffModels = $state<string[]>([]);
  let modelCatalogueReady = $state(false);
  let globalDefaultModelId = $state<string | null>(null);
  const sessionScope = $derived(topicStore.currentTopic ?? topicStore.general);
  const topicConfigurationError = $derived(sessionScope?.configuration_error ?? null);
  const defaultModelId = $derived(sessionScope
    ? sessionScope.effective_default_model ?? null : globalDefaultModelId);
  const modelOptions = $derived(sessionScope && !defaultModelId ? []
    : defaultModelId && !globalModelOptions.includes(defaultModelId)
      ? [...globalModelOptions, defaultModelId] : globalModelOptions);
  // The definitions offered by the scope in view: the composer's agent list.
  let agentDefinitions = $state<EffectiveAgentDefinitionResponse[]>([]);
  // A session about to start: the scope and agent chosen on the front door.
  // The composer is open; the first message creates the conversation.
  let pendingStart = $state<{ topicId: string | null; agentId: string | null } | null>(null);
  // How the person chose that session will run; null while it follows its topic.
  let draftPermissions = $state<ChosenPermissions | null>(null);
  const desktopRuntime = getDesktopRuntime();

  let catalogueRequest = 0;
  async function refreshModelCatalogue(): Promise<void> {
    const request = ++catalogueRequest;
    const settings = await fetchSettings();
    if (request !== catalogueRequest) return;
    // The settings catalogue marks the keys switched off globally.
    globalModelOptions = Object.keys(settings.models).filter((id) => settings.models[id].offered !== false);
    switchedOffModels = Object.keys(settings.models).filter((id) => settings.models[id].offered === false);
    modelNames = namesOfModels(Object.fromEntries(globalModelOptions.map((id) => [id, settings.models[id]])));
    busySend = settings.busy_send ?? "steer";
    modelEffortChoices = settings.model_effort_choices;
    globalDefaultModelId = settings.default_model;
    modelCatalogueReady = true;
  }

  let settingsRevision = $state(0);

  async function refreshModelCatalogueAfterSave(): Promise<void> {
    await Promise.all([
      refreshModelCatalogue().catch((error) => {
        console.error("Failed to refresh model settings after saving:", error);
      }),
      topicStore.loadTopics().then(() => {
        // A topic deleted somewhere else may be the scope of a session not
        // yet started here. A session open in it is told of by its own
        // signal, and takes the scope with it as it leaves.
        if (!conversationStore.activeConversation) return leaveDeletedScope(false);
      }, (error) => {
        console.error("Failed to refresh topics after saving:", error);
      }),
      refreshScopeModels(),
    ]);
  }

  // ---------------------------------------------------------------------------
  // Display and accessibility preferences
  // ---------------------------------------------------------------------------
  // How to draw the page: theme, contrast, text size, movement. The gateway
  // holds the person's choices and this browser keeps its own where it holds
  // none; this applies them, and applies them again when the gateway's change
  // or a preference that follows the system sees it change.

  let displayPreferences = $state<DisplayPreferences>(readDisplayPreferences());
  // Counted so that what follows the system is worked out again when the system changes.
  let systemPreferenceChanges = $state(0);
  const showBackgroundField = $derived.by(() => {
    void systemPreferenceChanges;
    return backgroundFieldShown(displayPreferences);
  });

  onMount(() => {
    applyDisplayPreferences(displayPreferences);
    startMotion();
    const stopTracking = trackSurfaces(".reactive");
    const stopPress = press(".btn, .pressable");
    const stopWatching = watchSystemPreferences(() => displayPreferences, () => { systemPreferenceChanges += 1; });
    const onPreferencesChange = (event: Event) => {
      displayPreferences = (event as CustomEvent<DisplayPreferences>).detail;
      applyDisplayPreferences(displayPreferences);
    };
    window.addEventListener(DISPLAY_PREFERENCES_CHANGED, onPreferencesChange);
    // The gateway holds the person's choices, so every browser draws them.
    const stopFollowing = followGatewayDisplayPreferences();
    const stopReporting = reportTimeZone();
    return () => {
      stopFollowing();
      stopReporting();
      stopTracking();
      stopPress();
      stopWatching();
      window.removeEventListener(DISPLAY_PREFERENCES_CHANGED, onPreferencesChange);
    };
  });

  // The scoped list is what a deleted session's successor is chosen from.
  onMount(() => watchSessionList(() => conversationStore.refreshConversations!()));

  // A conversation open in this tab while another tab holds its socket follows
  // the gateway's session signal, so a turn stopped or settled elsewhere — or
  // by this tab's own Stop — shows here too. Its branches follow that signal
  // whichever tab holds the socket.
  onMount(() =>
    watchOpenConversation({
      openConversationId: () => conversationStore.activeConversation?.id ?? null,
      openingConversationId: () => conversationStore.openingConversationId ?? null,
      opened: () => conversationStore.whenOpened(),
      holdsSocket: () => {
        const id = conversationStore.activeConversation?.id;
        return connectionStore.status === "connected" && !conversationStore.historyRecoveryIncomplete &&
          (id === undefined || recoveringTurn(id) === undefined);
      },
      refresh: refreshObservedConversation,
      refreshBranches: () => conversationStore.refreshBranches!(),
      deleted: sessionDeleted,
    }),
  );

  // Passed to ConnectionIndicator so the user can trigger a manual reconnect.
  function handleRetry(): void {
    const id = conversationStore.activeConversation?.id;
    if (id) connectionStore.connectTo(id);
  }

  // Opens or closes the session's surfaces beside its conversation. Closing
  // them takes the surface out of the address, so a reload opens what was shown.
  function setSurfacesOpen(open: boolean): void {
    surfacesOpen = open;
    const id = conversationStore.activeConversation?.id;
    if (!open && id && currentRoute.surfaceId) {
      void router.navigate(shownThreadPath(currentRoute, id, conversationStore.activeThreadId ?? null));
    }
  }

  function navigate(path: string, options?: { replace?: boolean }): void {
    router.navigate(path, options);
  }

  // ---------------------------------------------------------------------------
  // Startup
  // ---------------------------------------------------------------------------

  // Starts a session: the chosen scope comes into view with the composer
  // open, and the first message creates the conversation there. Nothing is
  // created until then, so an abandoned start leaves no empty session behind.
  async function startSession(
    choice: { topicId: string | null; agentId: string | null; permissions?: ChosenPermissions },
  ): Promise<void> {
    try {
      scopeGeneration += 1;
      connectionStore.deselect?.();
      conversationStore.clearActiveConversation();
      // Set before the address changes: the route change looks for a pending
      // start and would otherwise begin one of its own.
      pendingStart = choice;
      draftPermissions = choice.permissions ?? null;
      // Already at the address a draft lives at: nothing to navigate to, and
      // a notice the route carries (a session that no longer exists) stays.
      if (currentRoute.path !== "/") router.navigate("/");
      await bringScopeIntoView(choice.topicId);
    } catch (err) {
      console.error("Failed to start a session:", err);
    }
  }

  onMount(() => {
    const channel = openSharedWorkSurfaceChannel();
    function refreshUnseenRecovery(id: string): void {
      const active = conversationStore.activeConversation;
      const recovery = recoveringTurn(id);
      if (!recovery) return;
      // Stop can be acknowledged over HTTP even if its socket ending never
      // reaches this view. The session signal follows the recorded ending.
      if (!recovery.stopping && active?.id === id &&
          conversationStore.branchIdFor(id, recovery.threadId) === (conversationStore.activeThreadId ?? null)) return;
      void refreshRecoveringTurn(id, recovery);
    }
    function refreshUnseenRecoveries(): void {
      for (const id of recoveringTurns.keys()) refreshUnseenRecovery(id);
    }
    channel.onSignal((event) => {
      if (event.type === "agent_definitions_changed") void refreshScopeModels();
      if (event.type === "settings_changed" || event.type === "lagged") {
        settingsRevision++;
        void refreshModelCatalogueAfterSave();
      }
      if (event.type === "session_updated") {
        refreshUnseenRecovery(event.session_id);
        lookForWhatIsKept(event.session_id);
      }
      if (event.type === "lagged") {
        refreshUnseenRecoveries();
        lookForWhatIsKept();
      }
    });
    channel.onReconnect(() => {
      settingsRevision++;
      void refreshModelCatalogueAfterSave();
      refreshUnseenRecoveries();
      lookForWhatIsKept();
    });
    return () => channel.close();
  });

  // The definitions say how a session started here would run, so they are
  // read again once the security settings saved on this page decide it.
  onMount(() => {
    let subscribed = false;
    const reread = () => { if (subscribed) void refreshScopeModels(); };
    const unsubscribes = [savedInstallSecurity.subscribe(reread), topicSecuritySaves.subscribe(reread)];
    subscribed = true;
    return () => { for (const unsubscribe of unsubscribes) unsubscribe(); };
  });

  // Creates a topic and returns its id. Creating a topic is not opening it:
  // the scope in view stays as it was, and the caller decides what the new
  // topic is for.
  async function createTopic(name: string): Promise<string> {
    const inView = topicStore.currentTopic?.id ?? null;
    await topicStore.createTopic(name);
    const created = topicStore.currentTopic!.id;
    if (inView === null) topicStore.closeTopic();
    else await topicStore.selectTopic(inView);
    return created;
  }

  // The sessions place is never empty: an address that names no session
  // shows one ready for its first message, in the scope last in view.
  let listenForDraftRoute = false;
  function ensureDraft(): void {
    if (!listenForDraftRoute || pendingStart || conversationStore.activeConversation) return;
    if (currentRoute.path !== "/" || currentRoute.conversationId) return;
    void startSession({ topicId: scopeLoadedFor ?? null, agentId: null });
  }

  onMount(async () => {
    try {
      // 1. Load the topic list. No topic is restored as "open": a session
      //    brings its own scope into view when it is selected.
      await topicStore.loadTopics();
      topicStore.closeTopic();

      // 2. Fetch global model settings. Scoped data (conversations, agent
      //    definitions) loads when a session comes into view.
      try {
        await refreshModelCatalogue();
      } catch (error) {
        console.error("Failed to load model settings:", error);
      }

      // 3. Bring back what the person had written and not sent. Without
      //    it the page still works, keeping what is written while it is open.
      try {
        await takeUpWhatWasKept();
      } catch (error) {
        console.warn("Could not bring back what was written before:", error);
      }

      // 4. Open session and its scope when the URL names one.
      await router.init();
      listenForDraftRoute = true;
      ensureDraft();
    } catch (error) {
      if (!(error instanceof ApiError && error.status === 401)) {
        loadError = "Swage could not reach its gateway at this address. Check that the gateway is running, then try again.";
      }
    } finally {
      isInitialising = false;
    }
  });
</script>

<PairingDialog />

{#if showBackgroundField}<BackgroundField />{/if}

{#if $pairingRequired}
  <!-- Pairing reloads the page after the gateway admits the device. -->
{:else if isInitialising}
  <div class="splash reading-band" use:fieldClearing role="status" aria-label="Loading Swage">
    <p class="splash-mark">Swage</p>
    <p class="splash-note">Connecting to the gateway…</p>
  </div>
{:else if loadError}
  <!-- Gateway unreachable at startup: say so, and offer the one thing to do. -->
  <div class="error-screen reading-band" use:fieldClearing role="alert">
    <h1 class="error-heading">The gateway did not answer</h1>
    <p class="error-detail">{loadError}</p>
    <button class="btn primary reactive" onclick={() => window.location.reload()}>Try again</button>
  </div>
{:else}
  <AppLayout
    conversationStore={routerAwareStore}
    {connectionStore}
    streamingStore={composerStreamingStore}
    {topicStore}
    {pendingStart}
    {draftPermissions}
    onChooseDraftPermissions={(chosen) => (draftPermissions = chosen)}
    onStartSession={(choice) => {
      notFound = false;
      void startSession(choice);
    }}
    onCreateTopic={createTopic}
    onDeleteTopic={deleteTopic}
    onRetry={handleRetry}
    {surfacesOpen}
    onSetSurfacesOpen={setSurfacesOpen}
    onSessionGone={sessionDeleted}
    {surfacesStore}
    {desktopRuntime}
    {displayPreferences}
    {modelOptions}
    {modelNames}
    {busySend}
    {modelEffortChoices}
    {switchedOffModels}
    {modelCatalogueReady}
    {topicConfigurationError}
    {scopedCatalogueError}
    onRefreshModels={refreshScopeModels}
    {defaultModelId}
    {agentDefinitions}
    onNewConversation={startNewConversation}
    route={currentRoute}
    onNavigate={navigate}
    {settingsRevision}
    onSettingsSaved={refreshModelCatalogueAfterSave}
    />

  <SetupDialog onAnswered={() => void refreshScopeModels()} />

  <div class="toasts" aria-live="assertive">
    {#if actionError}
      <div class="toast float" role="alert">
        <span>{actionError}</span>
        <button class="icon-btn" aria-label="Dismiss error" onclick={() => (actionError = null)}><Icon name="close" /></button>
      </div>
    {/if}

    {#each unsentElsewhere as place (place.clientId)}
      {@const sameConversation = place.conversationId === conversationStore.activeConversation?.id &&
        currentRoute.settingsTab === null && currentRoute.settingsTopicSlug === null &&
        currentRoute.workflowRunId === null && currentRoute.browser === null &&
        !currentRoute.library && currentRoute.place === null}
      <div class="toast float" role="alert">
        <span>{place.mayHaveArrived
          ? "A message from another tab may have arrived. Check the conversation before sending it again."
          : sameConversation
          ? `A message you sent on another branch was not sent. ${heldThere}`
          : `${notSentIn(place)} ${heldThere}`}</span>
        <button class="text-btn" onclick={() => navigate(
          conversationThreadPath(place.conversationId, place.threadId),
        )}>{sameConversation ? "Open branch" : "Open session"}</button>
        <button class="icon-btn" aria-label="Dismiss notice"
          onclick={() => (dismissedUnsent = [...dismissedUnsent, place.clientId])}><Icon name="close" /></button>
      </div>
    {/each}

    {#each rescueFailed as id (id)}
      <div class="toast float" role="alert">
        <span>Your browser could not move the messages from a deleted session to a new draft. Free some space and try again.</span>
        <button class="text-btn" onclick={() => {
          rescueFailed = rescueFailed.filter((failed) => failed !== id);
          sessionDeleted(id);
        }}>Retry move</button>
      </div>
    {/each}

    {#each rescuedNotices as notice (notice.id)}
      {@const onNewDraft = conversationStore.activeConversation === null && currentRoute.path === "/"}
      <div class="toast float" role="alert">
        <span>{notice.count === 1
          ? "A message kept for a deleted session was moved to a new conversation draft."
          : "Messages kept for a deleted session were moved to a new conversation draft."}{notice.picturesLost
          ? ` ${PICTURES_LOST}` : ""}</span>
        {#if !onNewDraft}
          <button class="text-btn" onclick={() => {
            rescuedNotices = rescuedNotices.filter((shown) => shown.id !== notice.id);
            startNewConversation();
          }}>Open new conversation</button>
        {/if}
        <button class="icon-btn" aria-label="Dismiss notice"
          onclick={() => (rescuedNotices = rescuedNotices.filter((shown) => shown.id !== notice.id))}><Icon name="close" /></button>
      </div>
    {/each}

    {#if notFound}
      <!--
        The session the URL named, or the one open here, no longer exists.
        The router has already taken it out of view; this notice explains
        why, and says what became of it where the page knows.
      -->
      <div class="toast float" role="alert">
        <span>{deletedElsewhere ? "The session you had open was deleted." : "That session no longer exists. It may have been deleted."}</span>
        <button class="icon-btn" aria-label="Dismiss notice" onclick={() => (notFound = false)}><Icon name="close" /></button>
      </div>
    {/if}

    {#each deletionNotices as notice (notice.id)}
      <div class="toast float told" role="status">
        <div class="toast-text">
          <p>The {notice.deleted} was deleted.</p>
          {#each notice.lines as line, index (index)}<p>{line}</p>{/each}
        </div>
        <button
          class="icon-btn"
          aria-label="Dismiss notice"
          onclick={() => (deletionNotices = deletionNotices.filter((shown) => shown.id !== notice.id))}
        ><Icon name="close" /></button>
      </div>
    {/each}
  </div>
{/if}

<style>
  .splash,
  .error-screen {
    position: relative;
    width: 100%;
    height: 100%;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: var(--space-3);
    padding: var(--space-6);
    text-align: center;
  }

  .splash-mark {
    font-size: var(--font-title-1);
    font-weight: 600;
    letter-spacing: -0.02em;
  }

  .splash-note,
  .error-detail {
    color: var(--ink-mute);
    font-size: var(--font-body-sm);
    max-width: 32rem;
  }

  .error-heading {
    font-size: var(--font-title-1);
  }

  .error-screen .btn {
    margin-top: var(--space-2);
  }

  /* Notices sit at the top of the viewport so they never cover the message
     box or its controls, including on phone screens. Several can outgrow
     that space together, even if each fits, so the stack scrolls. */
  .toasts {
    position: fixed;
    top: calc(var(--space-3) + env(safe-area-inset-top, 0px));
    left: 50%;
    translate: -50% 0;
    z-index: 100;
    display: grid;
    gap: var(--space-2);
    width: min(34rem, calc(100vw - 2rem));
    grid-auto-rows: max-content;
    max-height: min(40vh, 20rem);
    overflow-y: auto;
    overscroll-behavior: contain;
  }

  .toast {
    display: flex;
    align-items: center;
    gap: var(--space-3);
    padding: var(--space-2) var(--space-2) var(--space-2) var(--space-4);
    border-left: 2px solid var(--error);
    font-size: var(--font-body-sm);
    overflow-wrap: anywhere;
  }

  .toast .icon-btn {
    position: sticky;
    top: var(--space-2);
    align-self: flex-start;
    flex-shrink: 0;
  }

  .toast span,
  .toast-text {
    flex: 1;
    min-width: 0;
  }

  /* Something to know about what was just done, where nothing failed. */
  .toast.told {
    border-left-color: var(--warning);
  }

  .toast-text {
    display: grid;
    gap: var(--space-1);
  }
</style>
