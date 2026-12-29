<!--
  One topic's own settings: what it is called and for, the folders its agents
  work in (and pointing one at where a folder has moved to), the surfaces its
  sessions open with, its sessions, and its security checks. What every topic
  shares is set on the pages of SettingsPage.
-->
<script lang="ts">
  import AgentDefinitionsPanel from "./AgentDefinitionsPanel.svelte";
  import DirectoryPicker from "./DirectoryPicker.svelte";
  import "./settings/controls.css";
  import { messagePreview } from "../message-preview";
  import { workedRun } from "../session-origin-label";
  import { momentWords } from "../schedule-words";
  import { topicSettingsLabels as labels } from "../protocol/settings-labels";
  import { sessionInTrouble, sessionOutcomeLabel } from "../session-outcome";
  import { untrack } from "svelte";
  import { watchGatewaySignals, watchSessionList } from "../gateway-signal-updates";
  import WorkspaceAccessOptions from "./WorkspaceAccessOptions.svelte";
  import {
    attachTopicWorkspace,
    deleteTopic as deleteTopicAtGateway,
    detachTopicWorkspace,
    listTopicSessions,
    listTopicWorkspaces,
    relinkTopicWorkspace,
    updateTopicWorkspaceTrust,
    updateTopic,
  } from "../api/topics";
  import {
    addTopicDefaultSurface,
    listLibrary,
    listTopicDefaultSurfaces,
    removeTopicDefaultSurface,
  } from "../api/surfaces";
  import type { LibraryEntrySummary } from "../protocol/LibraryEntrySummary";
  import SecuritySettingsPanel from "./settings/SecuritySettingsPanel.svelte";
  import { nameOrKey } from "../model-names";
  import type { TopicSettingsTab } from "../router";
  import type { Topic, ConversationSummary, ServerEvent, WorkspaceAttachment } from "../types";

  interface Props {
    topic: Topic | null;
    settingsRevision?: number;
    tab?: TopicSettingsTab;
    onNavigate?: (path: string) => void;
    // The topic's description changed or the topic was deleted: the parent
    // reloads its topic list.
    onTopicsChanged?: () => void | Promise<void>;
    // How the topic is deleted. The page's owner deletes it in a way that
    // also tells the person what the gateway says went with it or was kept,
    // since this page is left as soon as the topic is gone.
    deleteTopic?: (topicId: string) => Promise<unknown>;
    /** What each model is called in place of its catalogue key. */
    modelNames?: Record<string, string>;
    /** The default topic's current display name. */
    generalName?: string;
  }

  let { topic, settingsRevision, tab = "overview", onNavigate, onTopicsChanged, deleteTopic = deleteTopicAtGateway, modelNames = {}, generalName = "General" }: Props = $props();

  const tabs: { id: TopicSettingsTab; label: string }[] = [
    { id: "overview", label: "About" },
    { id: "agents", label: "Agents" },
    { id: "workspaces", label: "Folders" },
    { id: "surfaces", label: "Surfaces" },
    { id: "sessions", label: "Sessions" },
    { id: "security", label: "Security" },
  ];

  // Where a library surface was saved from, by name.
  function savedFrom(entry: LibraryEntrySummary): string {
    if (entry.origin_topic_deleted) return "a topic since deleted";
    if (!entry.origin_topic_id) return topic?.isGeneral ? "this topic" : generalName;
    return entry.origin_topic_id === topic?.id ? "this topic" : "another topic";
  }

  function openTab(next: TopicSettingsTab): void {
    if (!topic) return;
    onNavigate?.(`/settings/topic/${encodeURIComponent(topic.slug)}/${next}`);
  }

  let workspaces = $state<WorkspaceAttachment[]>([]);
  // Attaching decides whether the new folder becomes the topic's working
  // folder from this list, so the form waits for a real load rather than
  // reading an empty placeholder as "no attachments yet".
  let workspacesLoaded = $state(false);
  let sessions = $state<ConversationSummary[]>([]);
  let sessionCount = $state(0);
  let sessionRetry = $state(0);
  let sessionError = $state<string | null>(null);
  let sessionListLoading = $state(false);
  let isLoading = $state(false);
  let error = $state<string | null>(null);
  let workspacePath = $state("");
  let workspaceLabel = $state("");
  let workspaceCanWrite = $state(true);
  let isMutating = $state(false);
  // The surface library and this topic's defaults from it, with the tags
  // whose entries an agent in the topic's sessions is shown first.
  let library = $state<LibraryEntrySummary[]>([]);
  let defaultSurfaces = $state<LibraryEntrySummary[]>([]);
  let tagsDraft = $state("");
  let tagsNotice = $state<string | null>(null);
  let surfacesLoaded = $state(false);
  let isLoadingSurfaces = $state(false);
  let surfaceError = $state<string | null>(null);
  const displayedError = $derived(error ?? surfaceError);
  let nameDraft = $state("");
  let aboutDraft = $state("");
  let aboutNotice = $state<string | null>(null);
  let readTopic = $state.raw<{ id: string; name: string; description: string } | null>(null);
  let savingAbout = false;
  let savingTags = false;
  // Replacement paths the person typed or browsed to, for workspaces whose
  // folder is missing. One they have not touched has no entry.
  let typedPlaces = $state<Record<string, string>>({});
  let relinkingWorkspaceId = $state<string | null>(null);
  let pendingDelete = $state(false);

  $effect(() => {
    const next = topic ? { id: topic.id, name: topic.name, description: topic.description ?? "" } : null;
    untrack(() => {
      if (savingAbout && readTopic?.id === next?.id) return;
      if (readTopic?.id !== next?.id || nameDraft === readTopic?.name) nameDraft = next?.name ?? "";
      if (readTopic?.id !== next?.id || aboutDraft === readTopic?.description) aboutDraft = next?.description ?? "";
      readTopic = next;
    });
  });

  const topicId = $derived(topic?.id);
  let workspaceLoad = 0;
  // The read that first fills the page for the topic in view.
  let firstLoad: Promise<void> = Promise.resolve();
  $effect(() => {
    const selected = topicId;
    untrack(() => {
      tagsFilled = false;
      tagsNotice = null;
      aboutNotice = null;
      workspaceLoad += 1;
      workspaces = [];
      workspacesLoaded = false;
      sessionCount = 0;
      typedPlaces = {};
      isLoading = false;
      firstLoad = selected ? loadTopicSettings() : Promise.resolve();
    });
    return () => { workspaceLoad += 1; };
  });

  // A folder attached, trusted, moved or detached anywhere else — another
  // tab, an agent the person allowed — reaches the open page through the
  // gateway's settings signal.
  const FOLDER_SIGNALS: ReadonlySet<ServerEvent["type"]> = new Set(["settings_changed", "lagged"]);
  $effect(() => {
    const selected = topicId;
    if (!selected) return;
    let watching = true;
    const stop = watchGatewaySignals(FOLDER_SIGNALS, async () => {
      // A change made while the first read was on its way may not be in it.
      await firstLoad;
      // The page may have been closed, or turned to another topic, while
      // that read was awaited: nothing is read for a page that has gone.
      if (watching) await refreshWorkspaces(selected);
    });
    return () => {
      watching = false;
      stop();
    };
  });

  // Read the topic's folders again without taking the page away. Paths
  // being typed for folders that have moved stay as typed.
  async function refreshWorkspaces(selected: string): Promise<void> {
    const generation = workspaceLoad;
    try {
      const workspaceList = await listTopicWorkspaces(selected);
      if (generation !== workspaceLoad || topic?.id !== selected) return;
      workspaces = workspaceList;
      workspacesLoaded = true;
    } catch {
      // A failed read leaves the folders as they were shown.
    }
  }

  $effect(() => {
    const topicId = topic?.id;
    void sessionRetry;
    if (tab !== "sessions" || !topicId) return;
    sessions = [];
    sessionError = null;
    sessionListLoading = true;

    let current = true;
    const refresh = async (): Promise<void> => {
      try {
        const list = await listTopicSessions(topicId);
        if (!current) return;
        sessions = list;
        sessionCount = list.length;
        sessionError = null;
      } catch (err) {
        if (!current) return;
        if (sessionListLoading) {
          sessionError = err instanceof Error ? err.message : "Could not load sessions.";
        }
      } finally {
        if (current) sessionListLoading = false;
      }
    };
    const initial = refresh();
    const stop = watchSessionList(async () => {
      await initial;
      if (current) await refresh();
    });
    return () => {
      current = false;
      stop();
    };
  });

  // The surfaces tab reads its library and defaults each time it is shown,
  // whether the page mounted on it or the user moved to it, and again when
  // the gateway says either may have changed: a default surface added or
  // taken off anywhere else, or a surface saved to the library or removed
  // from it. Nothing is read for the tab while another is showing, so a
  // change made meanwhile is met by the read on the way back.
  const SURFACE_SIGNALS: ReadonlySet<ServerEvent["type"]> = new Set(["settings_changed", "library_updated", "lagged"]);
  // The read that first fills the tab, and a count of the reads begun
  // since, so that an older answer never replaces a newer one.
  let firstSurfaceLoad: Promise<void> = Promise.resolve();
  let surfaceReads = 0;
  // The tags field is filled from the topic when the tab is first shown,
  // and again whenever the topic's tags change while the field holds what
  // it was last filled with: a tag another browser or an agent added then
  // shows here. Tags being typed are never replaced. tagsRead is the tags
  // the field was last filled from, which what is typed is measured against.
  let tagsFilled = false;
  let tagsRead = $state<string[]>([]);
  const tagsTyped = (text: string): string[] => [...new Set(text.split(",").map((tag) => tag.trim()).filter(Boolean))];
  const sameTags = (a: string[], b: string[]): boolean => a.length === b.length && a.every((tag) => b.includes(tag));
  function fillTags(tags: string[]): void {
    tagsRead = [...tags];
    tagsDraft = tags.join(", ");
  }
  $effect(() => {
    const held = topic?.tags ?? [];
    untrack(() => {
      if (!savingTags && tagsFilled && !sameTags(held, tagsRead) && tagsDraft === tagsRead.join(", ")) fillTags(held);
    });
  });
  $effect(() => {
    const selected = topicId;
    if (!selected || tab !== "surfaces") return;
    let showing = true;
    const readAgain = async (): Promise<void> => {
      // A change made while the first read was on its way may not be in it.
      await firstSurfaceLoad;
      if (!showing) return;
      await readSurfaceSettings();
    };
    untrack(() => {
      if (!tagsFilled) {
        fillTags(topic?.tags ?? []);
        tagsFilled = true;
      }
      void loadSurfaceSettings();
    });
    const stop = watchGatewaySignals(SURFACE_SIGNALS, readAgain);
    return () => {
      showing = false;
      surfaceReads++;
      isLoadingSurfaces = false;
      surfaceError = null;
      stop();
    };
  });

  function loadSurfaceSettings(): Promise<void> {
    firstSurfaceLoad = readSurfaceSettings();
    return firstSurfaceLoad;
  }

  // Fill the tab's lists: the library and the topic's defaults. Where
  // another read was begun after this one, that one fills the tab and says
  // how it went, and this one's answer is dropped whole.
  async function readSurfaceSettings(): Promise<void> {
    if (!topic) return;
    isLoadingSurfaces = true;
    surfaceError = null;
    const read = ++surfaceReads;
    try {
      const [catalogue, defaults] = await Promise.all([
        listLibrary(),
        listTopicDefaultSurfaces(topic.id),
      ]);
      if (read !== surfaceReads) return;
      library = catalogue.entries;
      defaultSurfaces = defaults.entries;
      surfacesLoaded = true;
    } catch (err) {
      if (read !== surfaceReads) return;
      surfaceError = err instanceof Error ? err.message : "Could not load the surface library.";
    } finally {
      if (read === surfaceReads) isLoadingSurfaces = false;
    }
  }

  async function designateDefault(entryId: string): Promise<void> {
    if (!topic) return;
    isMutating = true;
    try {
      defaultSurfaces = (await addTopicDefaultSurface(topic.id, entryId)).entries;
    } catch (err) {
      error = err instanceof Error ? err.message : "Could not add this surface.";
    } finally {
      isMutating = false;
    }
  }

  async function withdrawDefault(entryId: string): Promise<void> {
    if (!topic) return;
    isMutating = true;
    try {
      await removeTopicDefaultSurface(topic.id, entryId);
      defaultSurfaces = defaultSurfaces.filter((entry) => entry.id !== entryId);
    } catch (err) {
      error = err instanceof Error ? err.message : "Could not remove this surface.";
    } finally {
      isMutating = false;
    }
  }

  async function saveTags(): Promise<void> {
    if (!topic || sameTags(tagsTyped(tagsDraft), tagsRead)) return;
    isMutating = true;
    tagsNotice = null;
    savingTags = true;
    try {
      // What is saved is what the person added and took away, over the
      // tags the topic holds now: a tag someone else added since the
      // field was filled stays, and one they took off stays off.
      const id = topic.id;
      const pressed = tagsDraft;
      const typed = tagsTyped(pressed);
      const updated = await updateTopic(id, { tags: typed, tags_baseline: tagsRead });
      if (topic?.id !== id) return;
      if (tagsDraft === pressed) {
        fillTags(updated.tags ?? []);
        tagsNotice = "Saved.";
      } else {
        // The person continued from the list submitted, not from the
        // reply. Unseen tags in that reply cannot count as removals.
        tagsRead = typed;
      }
      savingTags = false;
      await onTopicsChanged?.();
    } catch (err) {
      error = err instanceof Error ? err.message : "Could not save tags.";
    } finally {
      savingTags = false;
      isMutating = false;
    }
  }

  async function loadTopicSettings(): Promise<void> {
    if (!topic) return;
    const topicId = topic.id;
    const generation = ++workspaceLoad;
    isLoading = true;
    error = null;
    try {
      const [workspaceList, sessionList] = await Promise.all([
        listTopicWorkspaces(topicId),
        tab === "sessions" ? Promise.resolve(null) : listTopicSessions(topicId),
      ]);
      if (generation !== workspaceLoad || topic?.id !== topicId) return;
      if (sessionList) sessionCount = sessionList.length;
      workspaces = workspaceList;
      workspacesLoaded = true;
      error = null;
    } catch (err) {
      if (generation === workspaceLoad && topic?.id === topicId) {
        error = err instanceof Error ? err.message : "Could not load topic settings.";
      }
    } finally {
      if (generation === workspaceLoad && topic?.id === topicId) isLoading = false;
    }
  }

  async function saveAbout(): Promise<void> {
    if (!topic) return;
    isMutating = true;
    aboutNotice = null;
    savingAbout = true;
    try {
      const id = topic.id;
      const submittedName = nameDraft;
      const submittedAbout = aboutDraft;
      const name = nameDraft.trim();
      const description = aboutDraft.trim();
      const updated = await updateTopic(topic.id, {
        name: name !== readTopic?.name ? name : undefined,
        description: description !== readTopic?.description ? description : undefined,
      });
      if (topic?.id !== id) return;
      savingAbout = false;
      readTopic = { id, name: updated.name, description: updated.description ?? "" };
      const keptName = nameDraft !== submittedName;
      const keptAbout = aboutDraft !== submittedAbout;
      if (!keptName) nameDraft = updated.name;
      if (!keptAbout) aboutDraft = updated.description ?? "";
      if (!keptName && !keptAbout) aboutNotice = "Saved.";
      await onTopicsChanged?.();
    } catch (err) {
      error = err instanceof Error ? err.message : "Could not save topic details.";
    } finally {
      savingAbout = false;
      isMutating = false;
    }
  }

  async function removeTopic(): Promise<void> {
    if (!topic) return;
    isMutating = true;
    try {
      await deleteTopic(topic.id);
      await onTopicsChanged?.();
      onNavigate?.("/settings/providers");
    } catch (err) {
      error = err instanceof Error ? err.message : "Could not delete this topic.";
      isMutating = false;
    }
  }

  // The place "Use this path" gives agents: the one typed, or else the one the
  // notice above the button names, so that accepting that is one choice.
  function replacementPlace(workspace: WorkspaceAttachment): string {
    return typedPlaces[workspace.id] ?? workspace.leads_to ?? "";
  }

  // Keep the attachment's identity and settings when its folder moves.
  async function relinkWorkspace(workspace: WorkspaceAttachment): Promise<void> {
    if (!topic) return;
    const replacementPath = replacementPlace(workspace).trim();
    if (!replacementPath) return;
    relinkingWorkspaceId = workspace.id;
    isMutating = true;
    error = null;
    try {
      await relinkTopicWorkspace(topic.id, workspace.id, replacementPath);
      delete typedPlaces[workspace.id];
      await loadTopicSettings();
    } catch (err) {
      error = err instanceof Error ? err.message : "Could not update the folder path.";
    } finally {
      relinkingWorkspaceId = null;
      isMutating = false;
    }
  }

  async function attachWorkspace(): Promise<void> {
    if (!topic || !workspacesLoaded || !workspacePath.trim()) return;
    isMutating = true;
    try {
      await attachTopicWorkspace(topic.id, {
        path: workspacePath.trim(),
        label: workspaceLabel.trim() || undefined,
        permissions: workspaceCanWrite ? ["read", "write"] : ["read"],
      });
      workspacePath = "";
      workspaceLabel = "";
      workspaceCanWrite = true;
      await loadTopicSettings();
    } catch (err) {
      error = err instanceof Error ? err.message : "Could not attach the folder.";
    } finally {
      isMutating = false;
    }
  }

  async function setWorkspaceTrust(workspace: WorkspaceAttachment, isTrusted: boolean): Promise<void> {
    if (!topic) return;
    isMutating = true;
    try {
      await updateTopicWorkspaceTrust(topic.id, workspace.id, { is_trusted: isTrusted });
      await loadTopicSettings();
    } catch (err) {
      error = err instanceof Error ? err.message : "Could not update folder trust.";
    } finally {
      isMutating = false;
    }
  }

  async function detachWorkspace(workspace: WorkspaceAttachment): Promise<void> {
    if (!topic) return;
    isMutating = true;
    try {
      await detachTopicWorkspace(topic.id, workspace.id);
      await loadTopicSettings();
    } catch (err) {
      error = err instanceof Error ? err.message : "Could not detach the folder.";
    } finally {
      isMutating = false;
    }
  }
</script>

<div class="settings-pane topic-settings-pane" aria-label="Topic settings">
  {#if !topic && pendingDelete && isMutating}
    <p role="status">Deleting the topic…</p>
  {:else if !topic}
    <header class="settings-head">
      <h1>Topic not found</h1>
      <p class="summary">This topic does not exist. It may have been deleted; topics are listed on the left.</p>
    </header>
  {:else}
    <header class="settings-head">
      <p class="eyebrow">{topic.isGeneral ? "Default topic" : "Topic"}</p>
      <h1>{topic.name}</h1>
      <p class="summary">{topic.isGeneral
        ? "These settings apply to sessions started without choosing another topic."
        : "Settings for this topic only. Topic-specific agents, skills, plugins, and channels are on their own Settings pages under “Showing”."}</p>
    </header>
    {#if onNavigate}
      <nav class="segmented topic-tabs" aria-label="This topic’s settings">
        {#each tabs as entry (entry.id)}
          <button type="button" aria-pressed={tab === entry.id} onclick={() => openTab(entry.id)}>{entry.label}</button>
        {/each}
      </nav>
    {/if}

    {#if displayedError}
      <p class="notice error" role="alert">
        <span>{displayedError}</span>
        <button type="button" class="text-btn" disabled={isLoading || isLoadingSurfaces} onclick={() => void (error ? loadTopicSettings() : loadSurfaceSettings())}>Reload</button>
      </p>
    {:else if isLoading}
      <p class="settings-empty" aria-live="polite">Loading topic settings…</p>
    {/if}

    {#if tab === "overview"}
      <form
        class="settings-group"
        onsubmit={(event) => {
          event.preventDefault();
          void saveAbout();
        }}
      >
        <div class="setting">
          <label class="setting-text" for="topic-name">{labels.name}</label>
          <div class="setting-control"><input id="topic-name" class="input" required bind:value={nameDraft} oninput={() => aboutNotice = null} /></div>
        </div>
        <div class="setting">
          <label class="setting-text" for="topic-about">
            {labels.description}
            <small>What this topic is for. Shown to agents in this topic's sessions.</small>
          </label>
          <div class="setting-control">
            <textarea id="topic-about" class="input" aria-label="Topic about text" rows="3" bind:value={aboutDraft} oninput={() => aboutNotice = null}></textarea>
          </div>
        </div>
        <div class="setting">
          <span class="setting-text"></span>
          <div class="setting-control">
            <button type="submit" class="btn primary" disabled={isMutating || !nameDraft.trim() || (nameDraft.trim() === readTopic?.name && aboutDraft.trim() === readTopic?.description)}>Save</button>
            {#if aboutNotice}<span class="saved" role="status">{aboutNotice}</span>{/if}
          </div>
        </div>
      </form>

      <section class="settings-group">
        <h2>At a glance</h2>
        <dl class="facts">
          <div>
            <dt>Model</dt>
            <dd title={topic.configuration_error ? undefined : topic.effective_default_model ?? undefined}>{topic.configuration_error ? "Configuration error" : topic.effective_default_model ? nameOrKey(topic.effective_default_model, modelNames) : "None"}</dd>
          </div>
          <div><dt>Folders</dt><dd>{workspaces.length}</dd></div>
          <div><dt>Sessions</dt><dd>{sessionCount}</dd></div>
          <div><dt>Name in addresses</dt><dd><code>{topic.slug}</code></dd></div>
        </dl>
      </section>

      {#if !topic.isGeneral}
        <section class="settings-group">
          <h2>Delete this topic</h2>
          <p class="settings-group-lead">Deleting this topic stops running work and deletes its sessions, surfaces, schedules, and Swage-created session folders (unless used elsewhere). Attached folders are kept.</p>
          {#if pendingDelete}
            <p>Library entries saved from this topic stay in the Library, but you will no longer be able to open their saved text here. New copies will have empty modules. Copy any text you need before deleting this topic.</p>
            <p>The topic’s settings, agents and memory stay in <code>topics/{topic.slug}</code> under the Swage data folder. Files from schedules and earlier work can stay in <code>scratch/topics/{topic.slug}/sessions</code>. Swage will list the folders it keeps. A new topic with this name starts fresh.</p>
            <div class="row-actions">
              <button type="button" class="btn danger" disabled={isMutating} onclick={() => void removeTopic()}>Delete {topic.name}</button>
              <button type="button" class="btn quiet" disabled={isMutating} onclick={() => (pendingDelete = false)}>Cancel</button>
            </div>
          {:else}
            <button type="button" class="btn danger" onclick={() => (pendingDelete = true)}>Delete topic…</button>
          {/if}
        </section>
      {/if}
    {:else if tab === "agents"}
      <AgentDefinitionsPanel topicId={topic.id} />
    {:else if tab === "workspaces"}
      <section class="settings-group">
        <h2>Folders agents work in</h2>
        <p class="settings-group-lead">Attached folders are trusted by default: agents in this topic can access their files and follow their instruction files. Untrusting a folder blocks access to both until you trust it again.</p>
        <ul class="ruled-list">
          {#each workspaces as workspace (workspace.id)}
            <li class="record workspace-record">
              <div class="record-text">
                <strong>{workspace.label}</strong>
                <span class="path">{workspace.path}</span>
                <span class="record-meta">
                  {workspace.is_trusted ? "Trusted" : "Not trusted"} ·
                  {workspace.permissions.includes("write") ? "agents may change files" : "agents may only read"}{workspace.is_default ? " · the working folder" : ""}
                </span>
                {#if workspace.is_missing}
                  <div class="missing-workspace">
                    {#if workspace.leads_to}
                      <p class="notice warning"><span>This path now points to <span class="path">{workspace.leads_to}</span>, not the folder you attached. Agents cannot access it until you update the path below or approve an agent's request to relink it.{workspace.permissions.includes("write") ? "" : " Files there stay read-only."}</span></p>
                    {:else}
                      <p class="notice warning"><span>This folder is no longer at this path. Enter its new path if it moved.</span></p>
                    {/if}
                    <div class="relink-row">
                      <DirectoryPicker
                        id={`relink-${workspace.id}`}
                        bind:value={() => replacementPlace(workspace), (path) => { typedPlaces[workspace.id] = path; }}
                        startAt={workspace.path}
                        placeholder="/new/path/to/folder"
                        label={`Replacement path for ${workspace.label}, last at ${workspace.path}`}
                        disabled={relinkingWorkspaceId === workspace.id}
                      />
                      <button
                        type="button"
                        class="btn small"
                        onclick={() => void relinkWorkspace(workspace)}
                        disabled={relinkingWorkspaceId === workspace.id || !replacementPlace(workspace).trim()}
                      >
                        {relinkingWorkspaceId === workspace.id ? "Updating…" : "Use this path"}
                      </button>
                    </div>
                  </div>
                {/if}
              </div>
              <div class="row-actions">
                {#if workspace.is_trusted}
                  <button type="button" class="btn small" onclick={() => void setWorkspaceTrust(workspace, false)} disabled={isMutating}>Stop trusting</button>
                {:else}
                  <button type="button" class="btn small" onclick={() => void setWorkspaceTrust(workspace, true)} disabled={isMutating}>Trust</button>
                {/if}
                <button type="button" class="btn small danger" onclick={() => void detachWorkspace(workspace)} disabled={isMutating}>Detach</button>
              </div>
            </li>
          {:else}
            {#if workspacesLoaded && !isLoading}
              <li class="settings-empty">No folders attached.</li>
            {/if}
          {/each}
        </ul>
      </section>

      <form class="settings-group" onsubmit={(event) => { event.preventDefault(); void attachWorkspace(); }}>
        <h2>Attach a folder</h2>
        <div class="setting">
          <label class="setting-text" for="workspace-path">
            Folder
            <small>Browse or enter the full path on the gateway machine.</small>
          </label>
          <div class="setting-control">
            <DirectoryPicker id="workspace-path" bind:value={workspacePath} placeholder="/path/to/folder" disabled={isMutating} />
          </div>
        </div>
        <div class="setting">
          <label class="setting-text" for="workspace-label">
            Name
            <small>Display name. Leave empty to use the folder's name.</small>
          </label>
          <div class="setting-control">
            <input id="workspace-label" class="input" bind:value={workspaceLabel} disabled={isMutating} />
          </div>
        </div>
        <div class="setting">
          <span class="setting-text">Access</span>
          <div class="setting-control stack">
            <WorkspaceAccessOptions bind:canWrite={workspaceCanWrite} disabled={isMutating} />
            <button type="submit" class="btn primary" disabled={isMutating || !workspacesLoaded || !workspacePath.trim()}>
              {isMutating ? "Saving…" : "Attach folder"}
            </button>
          </div>
        </div>
      </form>
    {:else if tab === "security"}
      {#key topic.id}<SecuritySettingsPanel {settingsRevision} topicId={topic.id} />{/key}
    {:else if tab === "surfaces"}
      <section class="settings-group">
        <h2>Open in every new session</h2>
        <p class="settings-group-lead">Surfaces from the library that each new session in this topic starts with. Any other library surface can still be added to a session when it is wanted.</p>
        <ul class="ruled-list" aria-label="Default surfaces">
          {#each defaultSurfaces as entry (entry.id)}
            <li class="record">
              <div class="record-text">
                <strong>{entry.name}</strong>
                {#if entry.description}<span>{entry.description}</span>{/if}
                <span class="record-meta">Saved <time datetime={entry.created_at}>{momentWords(entry.created_at)}</time> from {savedFrom(entry)}</span>
              </div>
              <div class="row-actions">
                <button type="button" class="btn small" disabled={isMutating} onclick={() => void withdrawDefault(entry.id)}>Remove</button>
              </div>
            </li>
          {:else}
            {#if !surfaceError}
              <li class="settings-empty">{surfacesLoaded && !isLoadingSurfaces ? "No default surfaces." : "Loading library…"}</li>
            {/if}
          {/each}
        </ul>
      </section>
      <section class="settings-group">
        <h2>In the library</h2>
        <p class="settings-group-lead">
          Every surface saved to the library, whichever topic it was saved from.
          <a
            href="/library"
            onclick={(event) => {
              if (!onNavigate || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
              event.preventDefault();
              onNavigate("/library");
            }}
          >Rename or remove them in the library</a>.
        </p>
        <ul class="ruled-list" aria-label="Surface library">
          {#each library.filter((entry) => !defaultSurfaces.some((d) => d.id === entry.id)) as entry (entry.id)}
            <li class="record">
              <div class="record-text">
                <strong>{entry.name}</strong>
                {#if entry.description}<span>{entry.description}</span>{/if}
                <span class="record-meta">
                  Saved <time datetime={entry.created_at}>{momentWords(entry.created_at)}</time> from {savedFrom(entry)}{entry.tags.length > 0 ? ` · ${entry.tags.join(", ")}` : ""}
                </span>
              </div>
              <div class="row-actions">
                <button type="button" class="btn small" disabled={isMutating} onclick={() => void designateDefault(entry.id)}>Open in every new session</button>
              </div>
            </li>
          {:else}
            {#if !surfaceError}
              <li class="settings-empty">
                {#if !surfacesLoaded || isLoadingSurfaces}
                  Loading library…
                {:else if library.length === 0}
                  The library is empty. Save a surface from a session and it appears here.
                {:else}
                  All library surfaces already open in new sessions.
                {/if}
              </li>
            {/if}
          {/each}
        </ul>
      </section>
      <form
        class="settings-group"
        onsubmit={(event) => {
          event.preventDefault();
          void saveTags();
        }}
      >
        <div class="setting">
          <label class="setting-text" for="topic-tags">
            {labels.tags}
            <small>Library surfaces carrying one of these tags are listed first for agents in this topic. A tag gives access to nothing.</small>
          </label>
          <div class="setting-control">
            <input id="topic-tags" class="input" aria-label="Topic tags" placeholder="tides, planning" bind:value={tagsDraft} oninput={() => tagsNotice = null} />
            <button type="submit" class="btn" disabled={isMutating || sameTags(tagsTyped(tagsDraft), tagsRead)}>Save tags</button>
            {#if tagsNotice}<span class="saved" role="status">{tagsNotice}</span>{/if}
            <p class="setting-note">Separate tags with commas.</p>
          </div>
        </div>
      </form>
    {:else if tab === "sessions"}
      <section class="settings-group">
        <h2>Sessions in this topic</h2>
        {#if sessionError}
          <p class="notice error" role="alert">
            <span>{sessionError}</span>
            <button type="button" class="text-btn" onclick={() => { sessionRetry += 1; }}>Reload</button>
          </p>
        {:else if sessionListLoading}
          <p class="settings-empty" aria-live="polite">Loading sessions…</p>
        {:else}
          <ul class="ruled-list">
            {#each sessions as session (session.id)}
              {@const outcome = sessionOutcomeLabel(session.latest_turn_state)}
              <li class="record">
                <div class="record-text">
                  <strong>{session.workflow_worker?.label ?? (session.message_preview ? messagePreview(session.message_preview) : "No messages yet")}</strong>
                  <span class="record-meta">
                    {#if session.workflow_worker}Part of {workedRun(session.workflow_worker)} · {/if}{session.agent_display_name} · <time datetime={session.last_activity}>{momentWords(session.last_activity)}</time>{#if outcome} · <span class:outcome={sessionInTrouble(session.latest_turn_state)}>{outcome}</span>{/if}
                  </span>
                </div>
                {#if onNavigate}
                  <div class="row-actions">
                    <button type="button" class="btn small" onclick={() => onNavigate?.(`/conversations/${encodeURIComponent(session.id)}`)}>Open</button>
                  </div>
                {/if}
              </li>
            {:else}
              <li class="settings-empty">No sessions yet.</li>
            {/each}
          </ul>
        {/if}
      </section>
    {/if}
  {/if}
</div>

<style>
  .topic-settings-pane {
    max-width: 60rem;
    margin: 0 auto;
    padding: var(--space-6) var(--space-6) var(--space-7);
  }

  .settings-head {
    padding-bottom: var(--space-4);
  }

  h1 {
    margin-top: var(--space-1);
    font-size: var(--font-title-1);
  }

  .summary {
    margin-top: var(--space-2);
    max-width: var(--measure);
    color: var(--ink-soft);
  }

  .topic-tabs {
    margin-bottom: var(--space-4);
  }

  .topic-settings-pane > :global(.notice) {
    margin-bottom: var(--space-4);
  }

  .input {
    width: 100%;
    max-width: 30rem;
  }

  textarea.input {
    resize: vertical;
  }

  .saved {
    color: var(--success);
    font-size: var(--font-label-md);
  }

  .facts > div {
    display: grid;
    grid-template-columns: minmax(11rem, 17rem) minmax(0, 1fr);
    gap: var(--space-6);
    padding: var(--space-3) 0;
    border-top: var(--border);
    font-size: var(--font-body-sm);
  }

  .facts dt {
    color: var(--ink-soft);
  }

  .facts code,
  .path {
    font-family: var(--font-mono);
    font-size: var(--font-label-md);
  }

  .record {
    display: flex;
    align-items: flex-start;
    gap: var(--space-4);
    padding: var(--space-3) 0;
  }

  .record-text {
    flex: 1;
    display: grid;
    gap: 0.15rem;
    min-width: 0;
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    overflow-wrap: anywhere;
  }

  .record-text strong {
    color: var(--ink);
    font-weight: 500;
  }

  .record-meta {
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .outcome {
    color: var(--warning);
  }

  .row-actions {
    display: flex;
    flex: none;
    flex-wrap: wrap;
    gap: var(--space-2);
  }

  li.settings-empty {
    padding: var(--space-3) 0;
  }

  .missing-workspace {
    display: grid;
    gap: var(--space-2);
    padding-top: var(--space-2);
  }

  .relink-row {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
  }

  @media (max-width: 640px) {
    .topic-settings-pane {
      padding: var(--space-4) var(--space-3) var(--space-6);
    }

    .record {
      flex-direction: column;
    }

    .facts > div {
      grid-template-columns: minmax(0, 1fr);
      gap: var(--space-1);
    }
  }
</style>
