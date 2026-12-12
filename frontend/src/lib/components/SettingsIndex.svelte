<!--
  The index of Settings: its pages in groups, then the topics, each of which
  has settings of its own. A new topic is made here too, since a topic is
  something a person sets up.
-->
<script lang="ts">
  import Icon from "./Icon.svelte";
  import { SETTINGS_GROUPS } from "../settings-pages";
  import type { SettingsTab } from "../router";
  import type { Topic } from "../types";

  interface Props {
    /** The page in view, or null while a topic's settings are. */
    tab: SettingsTab | null;
    topics?: Topic[];
    /** The topic whose settings are in view, by slug. */
    topicSlug?: string | null;
    onNavigate?: (path: string) => void;
    onCreateTopic?: (name: string) => Promise<void>;
  }

  let { tab, topics = [], topicSlug = null, onNavigate, onCreateTopic }: Props = $props();

  let naming = $state(false);
  let newTopicName = $state("");
  let creating = $state(false);
  let createError = $state<string | null>(null);

  async function submitTopic(event: Event): Promise<void> {
    event.preventDefault();
    const name = newTopicName.trim();
    if (!name || !onCreateTopic) return;
    creating = true;
    createError = null;
    try {
      await onCreateTopic(name);
      naming = false;
      newTopicName = "";
    } catch (error) {
      createError = error instanceof Error ? error.message : "The topic could not be created.";
    } finally {
      creating = false;
    }
  }

  function cancelNaming(): void {
    naming = false;
    newTopicName = "";
    createError = null;
  }
</script>

<nav class="settings-index" aria-label="Settings pages">
  <h2>Settings</h2>
  {#each SETTINGS_GROUPS as group (group.title)}
    <section>
      <h3 class="eyebrow">{group.title}</h3>
      <ul>
        {#each group.pages as page (page.tab)}
          <li>
            <a
              class="entry reactive"
              href={`/settings/${page.tab}`}
              aria-current={tab === page.tab ? "page" : undefined}
              onclick={(event) => {
                if (!onNavigate || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
                event.preventDefault();
                onNavigate(`/settings/${page.tab}`);
              }}
            >{page.title}</a>
          </li>
        {/each}
      </ul>
    </section>
  {/each}

  <section>
    <h3 class="eyebrow">Topics</h3>
    <ul>
      {#each topics as topic (topic.id)}
        {@const path = `/settings/topic/${encodeURIComponent(topic.slug)}/overview`}
        <li>
          <a
            class="entry reactive"
            href={path}
            aria-current={topicSlug === topic.slug ? "page" : undefined}
            onclick={(event) => {
              if (!onNavigate || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
              event.preventDefault();
              onNavigate(path);
            }}
          >{topic.name}</a>
        </li>
      {/each}
    </ul>
    {#if topics.length === 0 && !naming}
      <p class="empty">No topics yet. A topic keeps its own memory, folders and settings.</p>
    {/if}
    {#if onCreateTopic}
      {#if naming}
        <form class="new-topic" onsubmit={submitTopic}>
          <!-- svelte-ignore a11y_autofocus -->
          <input
            class="input"
            type="text"
            aria-label="Name of the new topic"
            placeholder="Topic name"
            bind:value={newTopicName}
            autocomplete="off"
            autofocus
            required
            onkeydown={(event) => { if (event.key === "Escape") cancelNaming(); }}
          />
          <div class="new-topic-actions">
            <button type="submit" class="btn small primary" disabled={creating || !newTopicName.trim()}>{creating ? "Creating…" : "Create topic"}</button>
            <button type="button" class="btn small quiet" onclick={cancelNaming}>Cancel</button>
          </div>
          {#if createError}<p class="create-error" role="alert">{createError}</p>{/if}
        </form>
      {:else}
        <button type="button" class="btn small quiet add-topic" onclick={() => (naming = true)}><Icon name="plus" size={0.75} /><span>New topic</span></button>
      {/if}
    {/if}
  </section>
</nav>

<style>
  .settings-index {
    height: 100%;
    overflow-y: auto;
    background: var(--ground);
    padding: var(--space-4) 0 var(--space-6);
  }

  h2 {
    padding: 0 var(--space-4) var(--space-3);
    font-size: var(--font-title-2);
  }

  section {
    padding-top: var(--space-4);
  }

  h3 {
    padding: 0 var(--space-4) var(--space-2);
  }

  ul {
    list-style: none;
  }

  .entry {
    display: block;
    padding: 0.4rem var(--space-4);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    text-decoration: none;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    transition: background 0.15s, color 0.15s;
  }

  .entry:hover {
    background: var(--surface);
    color: var(--ink);
    text-decoration: none;
  }

  .entry[aria-current="page"] {
    background: var(--surface-2);
    color: var(--ink);
    font-weight: 500;
    box-shadow: inset 2px 0 0 var(--accent);
  }

  .empty {
    padding: 0 var(--space-4) var(--space-2);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .add-topic {
    margin: var(--space-2) var(--space-3) 0;
  }

  .new-topic {
    display: grid;
    gap: var(--space-2);
    padding: var(--space-2) var(--space-4) 0;
  }

  .new-topic-actions {
    display: flex;
    gap: var(--space-2);
  }

  .create-error {
    color: var(--error);
    font-size: var(--font-label-md);
  }
</style>
