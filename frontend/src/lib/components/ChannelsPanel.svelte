<script lang="ts">
  import { onMount } from "svelte";
  import { listChannelStatuses, listChannelLinks, listChannelLinkCodes, createChannelLinkCode } from "../api/channels";
  import type { ChannelStatusResponse } from "../protocol/ChannelStatusResponse";
  import type { ChannelLinkResponse } from "../protocol/ChannelLinkResponse";
  import type { ChannelLinkCodeResponse } from "../protocol/ChannelLinkCodeResponse";
  import type { ExternalChannelIntegration } from "../protocol/ExternalChannelIntegration";
  import type { Topic } from "../types";
  import { LINKED_BY_CODE, channelName } from "../channel-names";

  interface Props {
    generalName?: string;
    topicId?: string | null;
    topics?: Topic[];
  }

  let { topicId = null, topics = [], generalName = "General" }: Props = $props();

  const nameOf = (id: string | null | undefined) => id ? topics.find((topic) => topic.id === id)?.name ?? id : generalName;
  const scopeName = $derived(nameOf(topicId));

  let channels = $state<ChannelStatusResponse[]>([]);
  let links = $state<ChannelLinkResponse[]>([]);
  let codes = $state<ChannelLinkCodeResponse[]>([]);
  let integration = $state<ExternalChannelIntegration>("telegram");
  let issuing = $state(false);
  let issueError = $state<string | null>(null);
  let loading = $state(true);
  let error = $state<string | null>(null);

  let statusUnavailable = $state(false);
  let checkingStatus = $state(false);

  onMount(() => {
    void load();
    const timer = window.setInterval(() => void refreshStatus(), 5_000);
    return () => window.clearInterval(timer);
  });

  // Keep link codes and the person's choice of integration in place. A full
  // reload and a status check must never overwrite each other's answers.
  async function refreshStatus(): Promise<void> {
    if (loading || checkingStatus) return;
    // A failed full read hid the links and codes too. Restore them together
    // before returning to status-only checks.
    if (error !== null) return load();
    checkingStatus = true;
    try {
      channels = await listChannelStatuses();
      statusUnavailable = false;
    } catch {
      statusUnavailable = true;
    } finally {
      checkingStatus = false;
    }
  }

  async function issueCode(): Promise<void> {
    issuing = true;
    issueError = null;
    try {
      const issued = await createChannelLinkCode({ integration, ...(topicId ? { topic_id: topicId } : {}) });
      codes = [issued, ...codes];
    } catch (err) {
      issueError = err instanceof Error ? err.message : "Could not create a link code.";
    } finally {
      issuing = false;
    }
  }

  async function load(): Promise<void> {
    statusUnavailable = false;
    loading = true;
    error = null;
    try {
      [channels, links, codes] = await Promise.all([
        listChannelStatuses(), listChannelLinks(), listChannelLinkCodes(),
      ]);
    } catch (err) {
      error = err instanceof Error ? err.message : "Could not load channels.";
    } finally {
      loading = false;
    }
  }
</script>

<section class="channels" aria-label="Channel inventory">
  {#if loading}
    <p class="settings-empty" role="status">Loading channels…</p>
  {:else if error !== null}
    <div class="notice error" role="alert"><span>{error}</span><button type="button" class="btn small" onclick={load}>Reload</button></div>
  {:else}
    <section class="settings-group" aria-label="Channel statuses">
      <div class="settings-group-head">
        <h2>Channels</h2>
        <button type="button" class="btn small quiet" onclick={load} disabled={loading || issuing || checkingStatus}>Refresh</button>
      </div>
      {#if statusUnavailable}
        <p role="status">Could not check the connection. Trying again…</p>
      {:else}
        <ul class="ruled-list" aria-live="polite">
          {#each channels as channel (channel.integration)}
            <li class="channel">
              <article>
                <h3>{channelName(channel.integration)}</h3>
                <dl>
                  <div><dt>Status</dt><dd>{channel.status}</dd></div>
                  {#if channel.problem}<div><dt>Problem</dt><dd>{channel.problem}</dd></div>{/if}
                  <div><dt>Routes</dt><dd>{channel.route_count}</dd></div>
                  <div><dt>Deliveries</dt><dd>{channel.delivery_count}</dd></div>
                  <div><dt>Last delivery</dt><dd>{channel.last_delivery_at ? new Date(channel.last_delivery_at).toLocaleString() : "None"}</dd></div>
                  {#if channel.uncertain_replies}
                    {@const replies = channel.uncertain_replies}
                    <div><dt>Unconfirmed replies</dt><dd>{replies.count}</dd></div>
                    <div>
                      <dt>Last unconfirmed reply</dt>
                      <dd>Chat {replies.conversation} · {new Date(replies.latest_at).toLocaleString()}.
                        All or part of the reply may have arrived. Check the chat before sending it again.</dd>
                    </div>
                  {/if}
                </dl>
              </article>
            </li>
          {:else}
            <li class="none">No channels configured.</li>
          {/each}
        </ul>
      {/if}
    </section>
    <section class="settings-group" aria-label="Channel links">
      <div class="settings-group-head"><h2>Linked chats</h2></div>
      <ul class="ruled-list">
        {#each links as link (JSON.stringify([link.integration, link.account, link.conversation]))}
          <li class="channel">
            <article>
              <h3>{channelName(link.integration)} · {link.conversation}</h3>
              <dl>
                <div><dt>Account</dt><dd>{link.account}</dd></div>
                <div><dt>Topic</dt><dd>{topics.find((topic) => topic.id === link.topic_id)?.name ?? link.topic_id}</dd></div>
                <div><dt>Agent</dt><dd>{link.agent_id}</dd></div>
                <div><dt>Session</dt><dd>{link.session_id ?? "None"}</dd></div>
                <div><dt>Linked</dt><dd>{new Date(link.linked_at).toLocaleString()}</dd></div>
              </dl>
            </article>
          </li>
        {:else}
          <li class="none">No linked chats.</li>
        {/each}
      </ul>
    </section>
    <section class="settings-group" aria-label="Unredeemed link codes">
      <div class="settings-group-head"><h2>Link a chat</h2></div>
      <p class="settings-group-lead" aria-label="Link destination">Link a chat on a messaging service to {scopeName}.</p>
      <form class="issue" onsubmit={(event) => { event.preventDefault(); void issueCode(); }}>
        <label for="link-integration">Integration</label>
        <select id="link-integration" class="input" bind:value={integration} disabled={issuing}>
          {#each LINKED_BY_CODE as value (value)}
            <option {value}>{channelName(value)}</option>
          {/each}
        </select>
        <button type="submit" class="btn primary reactive" disabled={issuing}>{issuing ? "Creating…" : "Create link code"}</button>
      </form>
      {#if issueError}<p class="notice error" role="alert"><span>{issueError}</span></p>{/if}
      <ul class="ruled-list">
        {#each codes as code (code.link_code)}
          <li class="channel">
            <article>
              <h3>{channelName(code.integration)}</h3>
              {#if code.integration === "telegram"}
                <p>Send this command to your Telegram bot to link your chat to {nameOf(code.topic_id)}.</p>
                <code>{`/link ${code.link_code}`}</code>
              {:else if code.integration === "dev_dm"}
                <p>This code belongs to the development direct-message integration. Its inbound API links conversations directly; code redemption is not available.</p>
                <code>{code.link_code}</code>
              {:else if code.integration === "dev_thread"}
                <p>This code belongs to the development thread integration. Its inbound API links threads directly; code redemption is not available.</p>
                <code>{code.link_code}</code>
              {:else}
                <p>Redeem this code through the {code.integration} integration.</p>
                <code>{code.link_code}</code>
              {/if}
              <p class="expiry">Expires <time datetime={code.expires_at}>{new Date(code.expires_at).toLocaleString()}</time>.</p>
            </article>
          </li>
        {:else}
          <li class="none">No pending link codes.</li>
        {/each}
      </ul>
    </section>
  {/if}
</section>

<style>
  .channel {
    padding: var(--space-3) 0;
  }

  article {
    display: grid;
    gap: 0.35rem;
    min-width: 0;
  }

  h3 {
    font-size: var(--font-body-md);
    font-weight: 500;
  }

  dl {
    display: flex;
    flex-wrap: wrap;
    gap: 0.2rem var(--space-5);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  dl div {
    display: flex;
    gap: 0.4rem;
    min-width: 0;
  }

  dt {
    color: var(--ink-mute);
  }

  dd {
    overflow-wrap: anywhere;
  }

  p {
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  code {
    justify-self: start;
    padding: 0.3rem 0.55rem;
    border: var(--border);
    background: var(--surface);
    font-family: var(--font-mono);
    font-size: var(--font-body-sm);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    user-select: all;
  }

  .expiry,
  .none {
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .none {
    padding: var(--space-3) 0;
    font-size: var(--font-body-sm);
  }

  .issue {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-3);
    margin-bottom: var(--space-3);
    color: var(--ink-mute);
    font-size: var(--font-body-sm);
  }

  .issue select {
    width: auto;
    min-width: 14rem;
  }
</style>
