<script lang="ts">
  import { onDestroy, untrack } from "svelte";
  import { ApiError } from "../api/error";
  import { followWorkflowDiscussion, getWorkflowBoard, postWorkflowBoard } from "../protocol/client";
  import type { BoardPost } from "../protocol/BoardPost";
  import type { WorkflowBoard } from "../protocol/WorkflowBoard";
  import type { WorkflowRunDetailResponse } from "../protocol/WorkflowRunDetailResponse";
  import { randomUuid } from "../random-uuid";
  import { formatRunTime } from "../run-times";
  import { boardDraft, confirmBoardDraft, writeBoardDraft } from "../stores/board-drafts";
  import { deliveryStatus, discussionId, readBoard, type Discussion } from "../workflow-board";
  import { describeAnswerer, runTakesAnswers } from "../workflow-decisions";

  // Keyed by run. AppLayout replaces detail on every run update and reconnect.
  let { detail }: { detail: WorkflowRunDetailResponse } = $props();
  const runId = untrack(() => detail.run.id);
  const path = `/workflow-runs/${encodeURIComponent(runId)}#board`;
  let board = $state.raw<WorkflowBoard | null>(null);
  let absent = $state(false);
  let readError = $state("");
  const view = $derived(board && readBoard(board));
  const ended = $derived(board?.ended || !runTakesAnswers(detail.run));
  let disposed = false;
  let revision = 0;
  onDestroy(() => { disposed = true; });

  let hash = $state(window.location.hash);
  const [, page = "", target] = $derived(hash.startsWith("#board/") ? hash.split("/") : []);
  const discussion = $derived(view?.discussions.get(page));
  const opening = $derived(page === "new");
  const slot = $derived(opening ? "new" : discussion?.id);
  const draft = $derived(slot ? boardDraft(runId, slot) : undefined);
  const writing = $derived(draft ?? { title: "", body: "" });
  // Keep browsing the same collection when a link opens beside it.
  // A direct link from elsewhere starts with all discussions.
  const readingPost = $derived(!!page && page !== "following" && page !== "inbox");
  let collection = $state("");
  $effect(() => {
    if (!readingPost) collection = page;
  });
  const list = $derived(view?.latest.filter(item => collection !== "following" || item.following) ?? []);
  let replyField = $state<HTMLTextAreaElement>();
  const selected = $derived(discussion && (!target || discussion.posts.some(post => post.id === target)));

  // Match the fragment so the browser can revisit a post even when the
  // same link is activated twice and there is no second hashchange.
  const postAnchor = (id: string, post: string) => `board/${id}/${post}`;

  // The browser may have followed the fragment before the posts arrived.
  // Scroll once per destination, never on a background refresh.
  const anchor = $derived(!view || !hash.startsWith("#board") ? null :
    selected && target ? postAnchor(page, target) : "board");
  $effect(() => {
    void hash;
    if (!anchor) return;
    const destination = document.getElementById(anchor);
    destination?.scrollIntoView({ block: "start" });
    if (readingPost) {
      const focus = anchor === "board" ? document.getElementById("discussion-reader") : destination;
      focus?.focus({ preventScroll: true });
    }
  });

  let posting = $state<string | null>(null);
  let changing = $state<string | null>(null);
  let followError = $state<{ id: string; message: string } | null>(null);
  let errors = $state<Record<string, { requestId: string; message: string }>>({});
  const sendError = $derived(slot && errors[slot]?.requestId === draft?.requestId ? errors[slot]?.message : null);
  let sent = $state<{ post: BoardPost; message: string } | null>(null);

  function message(error: unknown) {
    return error instanceof Error ? error.message : String(error);
  }

  // A receipt or the public record can settle the same attempt. Neither
  // owns anything written since, even if the person typed the same words.
  function confirmPost(post: BoardPost, text = "Posted.") {
    const id = discussionId(post);
    if (post.run_id !== runId || !id) return;
    const key = post.post.destination.kind === "open" ? "new" : id;
    if (!confirmBoardDraft(runId, key, post.post.request_id)) return;
    delete errors[key];
    sent = { post, message: text };
    if (key === "new" && !disposed && window.location.pathname + window.location.hash === path + "/new") {
      window.location.hash = "board/" + id;
    }
  }

  function show(next: WorkflowBoard) {
    if (next.directory.run_id !== runId) throw new Error("This board belongs to a different run.");
    if (board && ((board.ended && !next.ended) || board.posts.length > next.posts.length)) return;
    board = next;
    absent = false;
    readError = "";
    // Covers a lost acknowledgement, even if the run has since ended.
    for (const post of next.posts) {
      if (post.author_id === view?.person) confirmPost(post);
    }
  }

  // Show progress even if the run changes faster than a board read.
  // Only a successful local change can supersede an outstanding read.
  let reading = false;
  let readAgain = false;
  async function refresh() {
    if (reading) {
      readAgain = true;
      return;
    }
    reading = true;
    const read = revision;
    try {
      const next = await getWorkflowBoard(runId);
      if (!disposed && read === revision) show(next);
    } catch (error) {
      if (disposed || read !== revision) return;
      if (error instanceof ApiError && error.status === 404) {
        absent = true;
        board = null;
      } else {
        readError = message(error);
      }
    } finally {
      reading = false;
      if (readAgain && !disposed) {
        readAgain = false;
        void refresh();
      }
    }
  }

  $effect(() => {
    void detail;
    void refresh();
  });

  async function follow() {
    const item = discussion;
    if (!item || changing || ended) return;
    changing = item.id;
    followError = null;
    try {
      const next = await followWorkflowDiscussion(runId, { discussion_id: item.id, following: !item.following });
      if (disposed) return;
      revision++;
      show(next);
    } catch (error) {
      if (disposed) return;
      followError = { id: item.id, message: message(error) };
    } finally {
      changing = null;
      if (!disposed) void refresh();
    }
  }

  function edit(title: string, body: string) {
    if (!slot) return;
    delete errors[slot];
    writeBoardDraft(runId, slot, { title, body });
  }

  async function send() {
    if (!slot || !draft || ended || posting || !draft.body.trim() || (opening && !draft.title.trim())) return;
    const key = slot;
    const retry = !!draft.requestId;
    const requestId = draft.requestId ?? randomUuid();
    posting = requestId;
    delete errors[key];
    sent = null;
    const { title, body } = draft;
    if (!draft.requestId) writeBoardDraft(runId, key, { title, body, requestId });
    try {
      const receipt = await postWorkflowBoard(runId, {
        request_id: requestId, body, addressed: [],
        destination: key === "new" ? { kind: "open", title } : { kind: "discussion", discussion_id: key },
      });
      const post = receipt.post;
      if (post.run_id !== runId || post.post.request_id !== requestId) {
        throw new Error("The confirmation was for a different post.");
      }
      revision++;
      const recipients = receipt.goes_to.length ? ` Recipients · ${receipt.goes_to.join(", ")}` : "";
      confirmPost(post, (receipt.already_sent ? "Already posted." : "Posted.") + recipients);
    } catch (error) {
      if (boardDraft(runId, key)?.requestId === requestId) {
        // A refusal on a retry says nothing about the earlier attempt.
        // Only an edit gives the draft a new identity.
        const refused = !retry && error instanceof ApiError && error.status < 500 &&
          error.status !== 408 && !error.is("save_unconfirmed");
        const status = refused ? "Not posted. " : "Could not confirm this post. ";
        errors[key] = { requestId, message: status + message(error) };
      }
    } finally {
      posting = null;
      if (!disposed) await refresh();
    }
  }
</script>

<svelte:window onhashchange={() => { hash = window.location.hash; }} />

{#if !absent}
  <section id="board" aria-label="Team discussions">
    <div class="row">
      <h3>Team discussions</h3>
      {#if view && !opening && (!ended || boardDraft(runId, "new"))}
        <a class="btn" href="{path}/new">{boardDraft(runId, "new") ? "Discussion draft" : "New discussion"}</a>
      {/if}
    </div>
    {#if readError}
      <div class="notice error" role="alert">
        <span>Could not update discussions. {readError}</span>
        <button class="btn" onclick={refresh}>Retry</button>
      </div>
    {/if}
    {#if view}
      <nav aria-label="Browse discussions">
        <a href={path} aria-current={!collection ? "location" : undefined}>All</a>
        <a href="{path}/following" aria-current={collection === "following" ? "location" : undefined}>Following</a>
        <a href="{path}/inbox" aria-current={collection === "inbox" ? "location" : undefined}>Inbox ({view.inbox.length})</a>
      </nav>
      {#if ended}
        <p class="meta">This run has ended. Discussions are read-only.</p>
      {/if}
      <div class:split={readingPost}>
        <div class="entries">
          {#if collection === "inbox"}
            {#each view.inbox as item (item.post.id)}
              {@render entry(item.discussion, item.post, true)}
            {:else}
              <p class="meta">No posts have been sent to your inbox.</p>
            {/each}
          {:else}
            {#each list as item (item.id)}
              {@render entry(item, item.latest, false)}
            {:else}
              <p class="meta">{collection === "following" ? "You’re not following any discussions." : "No discussions yet."}</p>
            {/each}
          {/if}
        </div>
        {#if readingPost}
          <div id="discussion-reader" tabindex="-1">
            {#if sent && page === discussionId(sent.post)}
              <p role="status" class="meta">
                {sent.message} <a href="{path}/{discussionId(sent.post)}/{sent.post.id}">View post #{sent.post.seq}</a>
              </p>
            {/if}
            {#if opening}
              <h4>New discussion</h4>
              {#if !ended}<p class="meta">Everyone on this board can read it. You’ll follow it automatically.</p>{/if}
              {@render composer()}
            {:else if discussion && selected}
              <div class="row">
                <h4>{discussion.title}</h4>
                {#if !ended}
                  <button class="btn" disabled={!!changing} onclick={follow}>
                    {changing === discussion.id ? "Saving…" : discussion.following ? "Leave" : "Follow"}
                  </button>
                {/if}
              </div>
              <p class="meta">Followers · {discussion.followers.map(view.name).join(", ") || "None"}</p>
              {#if followError?.id === discussion.id}
                <p role="alert">Could not confirm the change. {followError.message}</p>
              {/if}
              <div class="shortcuts">
                {#if discussion.posts.length > 1}
                  <a href="{path}/{discussion.id}/{discussion.latest.id}">Latest post (#{discussion.latest.seq})</a>
                {/if}
                {#if !ended}
                  <button class="btn" onclick={() => replyField?.focus()}>Write a reply</button>
                {/if}
              </div>
              {#each discussion.posts as post (post.id)}
                <article tabindex="-1" id={postAnchor(discussion.id, post.id)} class:linked={target === post.id}>
                  {#if target === post.id}
                    <a class="context" href="{path}/{discussion.id}">{discussion.title} · Run {runId.slice(0, 8)}</a>
                  {/if}
                  <div class="row">
                    <strong>
                      {view.name(post.author_id)}
                      {#if post.author_id === view.person && post.source.agent_id}
                        via {describeAnswerer(post.source)}
                      {/if}
                    </strong>
                    <a class="stamp" href="{path}/{discussion.id}/{post.id}">#{post.seq} · {formatRunTime(post.posted_at)}</a>
                  </div>
                  {#if post.post.reply_to && discussion.posts.some(other => other.id === post.post.reply_to)}
                    <a href="{path}/{discussion.id}/{post.post.reply_to}">In reply to an earlier post</a>
                  {/if}
                  <p class="body">{post.post.body}</p>
                  {#each view.deliveries.get(post.id) ?? [] as record (record.member_id)}
                    <p class="meta" class:missed={record.delivery.kind === "missed"}>
                      {view.name(record.member_id)} · {deliveryStatus(record)}
                    </p>
                  {/each}
                </article>
              {/each}
              {@render composer()}
            {:else if sent && page === sent.post.id && !discussion}
              <p role="status">Opening your discussion…</p>
            {:else}
              <p role="status">That discussion or post isn’t on this board.</p>
            {/if}
          </div>
        {/if}
      </div>
    {:else if !readError}
      <p role="status">Loading discussions…</p>
    {/if}
  </section>
{/if}

{#snippet entry(item: Discussion, post: BoardPost, inbox: boolean)}
  <a class="entry" aria-current={item.id === discussion?.id && (!inbox || post.id === target) ? "page" : undefined}
    href="{path}/{item.id}{inbox ? '/' + post.id : ''}">
    <strong>{item.title}</strong>
    <span class="meta">
      {view?.name(post.author_id)} · {formatRunTime(post.posted_at)}
      {#if !inbox}
        · {item.posts.length} {item.posts.length === 1 ? "post" : "posts"}
        {#if item.following} · Following{/if}
        {#if boardDraft(runId, item.id)} · Draft{/if}
        {#if item.missed} · <span class="missed">{item.missed} missed {item.missed === 1 ? "delivery" : "deliveries"}</span>{/if}
      {/if}
    </span>
    <span class="preview">{post.post.body}</span>
  </a>
{/snippet}

{#snippet composer()}
  {#if ended}
    {#if draft}
      <div class="notice warning" role="status">
        <div>
          {#if draft.requestId && !board?.ended}
            Waiting for confirmation…
          {:else}
            Your draft was not posted.
          {/if}
          {#if draft.title}<strong>{draft.title}</strong>{/if}
          <p class="body">{draft.body}</p>
        </div>
      </div>
    {/if}
  {:else}
    <form onsubmit={(event) => { event.preventDefault(); void send(); }}>
      {#if opening}
        <label>Title
          <input class="input" required value={writing.title} oninput={event => edit(event.currentTarget.value, writing.body)} />
        </label>
      {/if}
      <label>{opening ? "Opening post" : "Reply"}
        <textarea bind:this={replyField} class="input" rows="3" required value={writing.body}
          oninput={event => edit(writing.title, event.currentTarget.value)}></textarea>
      </label>
      {#if !opening}<p class="meta">Replying doesn’t change which discussions you follow. Workers who follow get posts on their next turn.</p>{/if}
      {#if sendError}<p class="missed" role="alert">{sendError}</p>{/if}
      {#if draft?.requestId && posting !== draft.requestId}
        <p class="meta">Retrying won’t post twice. Editing starts a new post.</p>
      {/if}
      <button type="submit" class="btn primary" disabled={!!posting || !writing.body.trim() || (opening && !writing.title.trim())}>
        {posting && posting === draft?.requestId ? "Posting…" : draft?.requestId ? "Retry post" : opening ? "Open discussion" : "Post reply"}
      </button>
    </form>
  {/if}
{/snippet}

<style>
  section {
    container-type: inline-size;
    margin-bottom: var(--space-4);
    overflow-wrap: anywhere;
    border-block: var(--border);
    padding-block: var(--space-3);
  }

  .row, nav {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-2);
  }

  h3 { font-size: var(--font-title-2); }
  h4 { font-size: var(--font-title-3); }
  nav {
    justify-content: start;
    column-gap: var(--space-4);
    margin-bottom: var(--space-3);
    border-bottom: var(--rule);
  }

  nav a, .stamp, .btn {
    display: inline-flex;
    align-items: center;
    min-height: 2.75rem;
  }
  nav a[aria-current] {
    color: var(--ink);
    box-shadow: inset 0 -2px var(--accent);
  }

  .entry, form, label {
    display: grid;
    gap: var(--space-1);
  }

  .entry, form {
    padding-block: var(--space-3);
  }

  .entry, article, form {
    border-top: var(--rule);
  }

  .shortcuts {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-3);
    margin-bottom: var(--space-2);
  }
  .shortcuts:empty { display: none; }
  .split .entries { display: none; }
  .entry { padding-inline: var(--space-3); }
  .entry:hover { background: var(--surface-2); }
  .entry[aria-current] {
    background: var(--surface-3);
    box-shadow: inset 3px 0 var(--accent);
  }
  .entry:focus-visible { outline-offset: -2px; }
  #discussion-reader { min-width: 0; }

  @container (min-width: 46rem) {
    .entries {
      display: grid;
      grid-template-columns: repeat(2, minmax(0, 1fr));
      column-gap: var(--space-4);
    }
    .split {
      display: grid;
      grid-template-columns: 33% minmax(0, 1fr);
      gap: var(--space-5);
      align-items: start;
    }
    .split .entries {
      display: block;
      position: sticky;
      top: var(--space-3);
      max-height: 80dvh;
      overflow-y: auto;
      border-right: var(--border);
    }
    h4 { font-size: var(--font-title-2); }
  }

  .preview {
    color: var(--ink);
    display: -webkit-box;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    overflow: hidden;
  }

  .meta, .stamp {
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  .context { display: block; padding-top: var(--space-2); }
  .stamp { text-decoration: underline; }
  .meta { padding-bottom: var(--space-2); }
  .missed { color: var(--error); }
  .linked {
    padding-left: var(--space-3);
    border-left: 2px solid var(--accent);
  }
  .body {
    font-size: var(--font-reading);
    white-space: pre-wrap;
    padding-bottom: var(--space-3);
  }

  form { gap: var(--space-2); }
  .input { font-size: var(--font-body-lg); min-width: 0; }
  form .btn { justify-self: start; }
</style>
