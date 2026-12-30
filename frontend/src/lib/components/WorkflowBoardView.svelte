<script lang="ts">
  import { onDestroy, untrack } from "svelte";
  import { ApiError } from "../api/error";
  import { followWorkflowDiscussion, getWorkflowBoard, postWorkflowBoard } from "../protocol/client";
  import type { BoardMember } from "../protocol/BoardMember";
  import type { BoardPost } from "../protocol/BoardPost";
  import type { BoardTarget } from "../protocol/BoardTarget";
  import type { WorkflowBoard } from "../protocol/WorkflowBoard";
  import type { WorkflowRunDetailResponse } from "../protocol/WorkflowRunDetailResponse";
  import { randomUuid } from "../random-uuid";
  import { formatRunTime } from "../run-times";
  import { boardDraft, writeBoardDraft, type BoardDraft } from "../stores/board-drafts";
  import {
    deliveryStatus,
    discussionId,
    filterParticipants,
    mentionQuery,
    readBoard,
    reasonLabel,
    type Discussion,
  } from "../workflow-board";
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
  const [, page = "", target = "", subtarget = ""] = $derived(
    hash.startsWith("#board/") ? hash.split("/") : [],
  );
  const discussion = $derived(view?.discussions.get(page));
  const opening = $derived(page === "new");
  const directPage = $derived(page === "direct");
  const directPartner = $derived(
    directPage && target && target !== "new" ? view?.members.get(target) : undefined,
  );
  const directThread = $derived(
    directPartner ? view?.directByPartner.get(directPartner.id) : undefined,
  );
  const slot = $derived(
    opening
      ? "new"
      : discussion
        ? discussion.id
        : directPartner
          ? `direct:${directPartner.id}`
          : undefined,
  );
  const draft = $derived(slot ? boardDraft(runId, slot) : undefined);
  const writing = $derived<BoardDraft>(
    draft ?? { title: "", body: "", addressed: [], askAnswer: false },
  );
  const list = $derived(view?.latest.filter(item => page !== "following" || item.following) ?? []);
  const selected = $derived(discussion && (!target || discussion.posts.some(post => post.id === target)));

  // Autocomplete picker state for @mentions in public discussion composers.
  let bodyInput = $state<HTMLTextAreaElement | null>(null);
  let caret = $state(0);
  let pickerOpen = $state(false);
  let pickerHighlight = $state(0);
  const activeMention = $derived(!directPage ? mentionQuery(writing.body, caret) : null);
  const pickerVisible = $derived(
    !ended && !directPage && !!slot && (pickerOpen || activeMention !== null),
  );
  const pickerMatches = $derived(
    view ? filterParticipants(view.eligibleRecipients, activeMention?.query ?? "") : [],
  );

  // The browser may have followed the fragment before the posts arrived.
  // Scroll once per destination, never on a background refresh.
  const anchor = $derived(
    !view || !hash.startsWith("#board")
      ? null
      : selected && target
        ? "post-" + target
        : directPartner && subtarget
          ? "post-" + subtarget
          : "board",
  );
  $effect(() => {
    void hash;
    if (anchor) document.getElementById(anchor)?.scrollIntoView({ block: "start" });
  });

  let posting = $state<string | null>(null);
  let changing = $state<string | null>(null);
  let followError = $state<{ id: string; message: string } | null>(null);
  let errors = $state<Record<string, string>>({});
  let sent = $state<{ post: BoardPost; message: string } | null>(null);

  function message(error: unknown) {
    return error instanceof Error ? error.message : String(error);
  }

  function postHref(post: BoardPost): string {
    const discId = discussionId(post);
    if (discId) return `${path}/${discId}/${post.id}`;
    const partner =
      post.author_id === view?.person
        ? post.post.addressed[0]?.member_id
        : post.author_id;
    return partner ? `${path}/direct/${partner}/${post.id}` : `${path}/inbox`;
  }

  function postKey(post: BoardPost): string | null {
    if (post.post.destination.kind === "open") return "new";
    if (post.post.destination.kind === "discussion") return post.post.destination.discussion_id;
    if (post.post.destination.kind === "direct") {
      const recipient = post.post.addressed[0]?.member_id;
      return recipient ? `direct:${recipient}` : null;
    }
    return null;
  }

  // A receipt or the public record can settle the same attempt. Neither
  // owns anything written since, even if the person typed the same words.
  function confirmPost(post: BoardPost, text = "Posted.") {
    const key = postKey(post);
    if (post.run_id !== runId || !key) return;
    if (boardDraft(runId, key)?.requestId !== post.post.request_id) return;
    writeBoardDraft(runId, key, { title: "", body: "" });
    delete errors[key];
    sent = { post, message: text };
    pickerOpen = false;
    const id = discussionId(post);
    if (key === "new" && id && !disposed && window.location.pathname + window.location.hash === path + "/new") {
      window.location.hash = "board/" + id;
    }
  }

  function show(next: WorkflowBoard) {
    if (next.directory.run_id !== runId) throw new Error("This board belongs to a different run.");
    if (board?.ended && !next.ended) return;
    board = next;
    absent = false;
    readError = "";
    // Covers a lost acknowledgement, even if the run has since ended.
    for (const post of next.posts) {
      if (post.author_id === view?.person) confirmPost(post);
    }
  }

  async function refresh() {
    const read = ++revision;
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
    const change = ++revision;
    try {
      const next = await followWorkflowDiscussion(runId, { discussion_id: item.id, following: !item.following });
      if (disposed) return;
      // A read started during this change could fall either side of it.
      if (change === revision) show(next);
      else await refresh();
    } catch (error) {
      if (disposed) return;
      followError = { id: item.id, message: message(error) };
      await refresh();
    } finally {
      changing = null;
    }
  }

  function updateDraft(patch: Partial<BoardDraft>) {
    if (!slot) return;
    delete errors[slot];
    const next: BoardDraft = {
      title: patch.title ?? writing.title,
      body: patch.body ?? writing.body,
      addressed: patch.addressed ?? writing.addressed,
      answers: "answers" in patch ? patch.answers : writing.answers,
      replyTo: "replyTo" in patch ? patch.replyTo : writing.replyTo,
      askAnswer: patch.askAnswer ?? writing.askAnswer,
    };
    writeBoardDraft(runId, slot, next);
  }

  function selectParticipant(member: BoardMember) {
    if (!slot || member.role.kind === "specialist") return;
    const current = writing.addressed ?? [];
    const nextAddressed: BoardTarget[] = current.some(t => t.member_id === member.id)
      ? current
      : [...current, { kind: "mention", member_id: member.id }];
    let nextBody = writing.body;
    let nextCaret = caret;
    if (activeMention) {
      const inserted = `@${member.address} `;
      nextBody =
        writing.body.slice(0, activeMention.start) +
        inserted +
        writing.body.slice(activeMention.end);
      nextCaret = activeMention.start + inserted.length;
    } else if (!writing.body.includes(`@${member.address}`)) {
      const sep = writing.body.length > 0 && !/\s$/.test(writing.body) ? " " : "";
      const inserted = `${sep}@${member.address} `;
      nextBody = writing.body + inserted;
      nextCaret = nextBody.length;
    }
    updateDraft({ body: nextBody, addressed: nextAddressed });
    caret = nextCaret;
    pickerOpen = false;
    pickerHighlight = 0;
    queueMicrotask(() => {
      bodyInput?.focus();
      bodyInput?.setSelectionRange(nextCaret, nextCaret);
    });
  }

  function toggleTargetKind(memberId: string) {
    const next: BoardTarget[] = (writing.addressed ?? []).map(target => {
      if (target.member_id !== memberId || target.kind === "specialist") return target;
      return {
        kind: target.kind === "question" ? "mention" : "question",
        member_id: memberId,
      };
    });
    updateDraft({ addressed: next });
  }

  function removeTarget(memberId: string) {
    updateDraft({
      addressed: (writing.addressed ?? []).filter(target => target.member_id !== memberId),
    });
  }

  function beginAnswering(post: BoardPost) {
    const key = discussionId(post) ?? `direct:${post.author_id}`;
    const existing = boardDraft(runId, key) ?? { title: "", body: "" };
    writeBoardDraft(runId, key, {
      ...existing,
      requestId: undefined,
      answers: post.id,
      replyTo: post.id,
    });
    const dest = discussionId(post) ? `board/${discussionId(post)}` : `board/direct/${post.author_id}`;
    if (window.location.hash !== `#${dest}`) {
      window.location.hash = dest;
    }
    queueMicrotask(() => bodyInput?.focus());
  }

  function handleBodyKeydown(event: KeyboardEvent) {
    if (!pickerVisible || pickerMatches.length === 0) return;
    if (event.key === "ArrowDown") {
      event.preventDefault();
      pickerHighlight = (pickerHighlight + 1) % pickerMatches.length;
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      pickerHighlight = (pickerHighlight - 1 + pickerMatches.length) % pickerMatches.length;
    } else if (event.key === "Enter" || event.key === "Tab") {
      const chosen = pickerMatches[pickerHighlight];
      if (chosen && chosen.role.kind !== "specialist") {
        event.preventDefault();
        selectParticipant(chosen);
      }
    } else if (event.key === "Escape") {
      event.preventDefault();
      pickerOpen = false;
    }
  }

  async function send() {
    if (!slot || !draft || ended || posting || !draft.body.trim() || (opening && !draft.title.trim())) return;
    if (directPartner && !directPartner.available) return;
    const key = slot;
    const requestId = draft.requestId ?? randomUuid();
    posting = requestId;
    delete errors[key];
    sent = null;
    const snapshotDraft: BoardDraft = { ...draft, requestId };
    writeBoardDraft(runId, key, snapshotDraft);
    const addressed: BoardTarget[] = directPartner
      ? [
          {
            kind: snapshotDraft.askAnswer ? "question" : "mention",
            member_id: directPartner.id,
          },
        ]
      : (snapshotDraft.addressed ?? []);
    const destination =
      key === "new"
        ? ({ kind: "open", title: snapshotDraft.title } as const)
        : directPartner
          ? ({ kind: "direct" } as const)
          : ({ kind: "discussion", discussion_id: key } as const);
    try {
      const receipt = await postWorkflowBoard(runId, {
        request_id: requestId,
        body: snapshotDraft.body,
        addressed,
        destination,
        reply_to: snapshotDraft.replyTo ?? null,
        answers: snapshotDraft.answers ?? null,
      });
      const post = receipt.post;
      if (post.run_id !== runId || post.post.request_id !== requestId) {
        throw new Error("The confirmation was for a different post.");
      }
      const recipients = receipt.goes_to.length ? ` Recipients · ${receipt.goes_to.join(", ")}` : "";
      const timing =
        addressed.length > 0
          ? receipt.addressed_turns === "when_idle"
            ? " · Starts a turn when free"
            : " · Delivered on next turn"
          : "";
      confirmPost(post, (receipt.already_sent ? "Already posted." : "Posted.") + recipients + timing);
    } catch (error) {
      if (boardDraft(runId, key)?.requestId === requestId) {
        if (error instanceof ApiError && error.status < 500 && error.status !== 408 && !error.is("save_unconfirmed")) {
          writeBoardDraft(runId, key, { ...snapshotDraft, requestId: undefined });
          errors[key] = "Not posted. " + message(error);
        } else {
          errors[key] = "Could not confirm this post. " + message(error);
        }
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
        <div class="actions">
          {#if !ended && view.eligibleRecipients.length > 0}
            <a class="btn" href="{path}/direct/new">Direct message</a>
          {/if}
          <a class="btn" href="{path}/new">{boardDraft(runId, "new") ? "Discussion draft" : "New discussion"}</a>
        </div>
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
        <a href={path} aria-current={!page ? "page" : undefined}>All</a>
        <a href="{path}/following" aria-current={page === "following" ? "page" : undefined}>Following</a>
        <a href="{path}/inbox" aria-current={page === "inbox" || directPage ? "page" : undefined}>
          Inbox ({view.inbox.length})
        </a>
        <a href="{path}/asked" aria-current={page === "asked" ? "page" : undefined}>
          Asked ({view.asked.length})
        </a>
      </nav>
      {#if ended}
        <p class="meta">This run has ended. Discussions are read-only.</p>
      {/if}
      {#if sent && (page === discussionId(sent.post) || (directPartner && postKey(sent.post) === `direct:${directPartner.id}`))}
        <p role="status" class="meta">
          {sent.message} <a href={postHref(sent.post)}>View post #{sent.post.seq}</a>
        </p>
      {/if}
      {#if page === "inbox"}
        {#if view.questionsForPerson.length > 0}
          <h4>Waiting for your answer</h4>
          {#each view.questionsForPerson as item (item.post.id)}
            <article class="inbox-card">
              <div class="row">
                <strong>
                  {item.discussion ? item.discussion.title : `Direct from ${view.name(item.post.author_id)}`}
                </strong>
                <span class="badge">Question</span>
              </div>
              <p class="meta">{view.name(item.post.author_id)} · {formatRunTime(item.post.posted_at)}</p>
              <p class="preview">{item.post.post.body}</p>
              <div class="actions">
                <a class="btn" href={postHref(item.post)}>Open</a>
                {#if !ended}
                  <button type="button" class="btn primary" onclick={() => beginAnswering(item.post)}>
                    Answer
                  </button>
                {/if}
              </div>
            </article>
          {/each}
        {/if}

        <div class="row">
          <h4>Direct messages</h4>
          {#if !ended && view.eligibleRecipients.length > 0}
            <a class="btn" href="{path}/direct/new">New message</a>
          {/if}
        </div>
        {#each view.directThreads as thread (thread.partner.id)}
          <a class="entry" href="{path}/direct/{thread.partner.id}">
            <strong>
              @{thread.partner.address}
              {#if !thread.partner.available}<span class="meta"> (closed)</span>{/if}
            </strong>
            <span class="meta">
              {thread.partner.responsibility} · {thread.posts.length} {thread.posts.length === 1 ? "message" : "messages"}
              {#if thread.unansweredForPerson > 0} · {thread.unansweredForPerson} awaiting your answer{/if}
            </span>
            <span class="preview">{thread.latest.post.body}</span>
          </a>
        {:else}
          <p class="meta">No direct messages yet.</p>
        {/each}

        <h4>Updates and mentions</h4>
        {#each view.inbox.filter(item => item.discussion !== null) as item (item.post.id)}
          <a class="entry" href="{path}/{item.discussion!.id}/{item.post.id}">
            <div class="row">
              <strong>{item.discussion!.title}</strong>
              <span class="badge">{reasonLabel(item.delivery.reason)}</span>
            </div>
            <span class="meta">
              {view.name(item.post.author_id)} · {formatRunTime(item.post.posted_at)}
              {#if item.delivery.reason === "question"}
                · {item.delivery.answer_post_id ? "Answered" : "Needs your answer"}
              {/if}
            </span>
            <span class="preview">{item.post.post.body}</span>
          </a>
        {:else}
          <p class="meta">No board posts have been sent to your inbox.</p>
        {/each}
      {:else if page === "asked"}
        <h4>Questions you asked</h4>
        {#each view.asked as item (item.post.id)}
          <article class="asked-card">
            <div class="row">
              <a href={postHref(item.post)}>
                <strong>
                  {item.discussion
                    ? item.discussion.title
                    : item.partnerId
                      ? `Direct to @${view.name(item.partnerId)}`
                      : "Direct question"}
                </strong>
              </a>
              <span class="meta">
                #{item.post.seq} · {item.unanswered === 0 ? "All answered" : `${item.unanswered} unanswered`}
              </span>
            </div>
            <p class="preview">{item.post.post.body}</p>
            {#each item.deliveries as record (record.member_id)}
              <p class="meta" class:missed={record.delivery.kind === "missed" || (record.delivery.kind === "sent" && record.delivery.turn_failed)}>
                @{view.name(record.member_id)} · {deliveryStatus(record, view.addressedTurns)}
                {#if record.answer_post_id && view.postsById.get(record.answer_post_id)}
                  · <a href={postHref(view.postsById.get(record.answer_post_id)!)}>View answer</a>
                {/if}
              </p>
            {/each}
          </article>
        {:else}
          <p class="meta">You haven’t asked any questions on this board yet.</p>
        {/each}
      {:else if directPage && target === "new"}
        <h4>Start a direct message</h4>
        <p class="meta">Private between you and the recipient. Pick a participant by responsibility:</p>
        {#each view.eligibleRecipients.filter(m => m.role.kind === "worker") as member (member.id)}
          <a class="entry" href="{path}/direct/{member.id}">
            <strong>@{member.address}</strong>
            <span class="meta">{member.responsibility}</span>
          </a>
        {:else}
          <p class="meta">No available workers to message on this board.</p>
        {/each}
      {:else if directPartner}
        <div class="row">
          <div>
            <h4>Direct with @{directPartner.address}</h4>
            <p class="meta">
              {directPartner.responsibility}
              {#if !directPartner.available} · Worker closed (read-only){/if}
            </p>
          </div>
          <a class="btn" href="{path}/inbox">Back to inbox</a>
        </div>
        {#each directThread?.posts ?? [] as post (post.id)}
          {@render postCard(post, null, subtarget === post.id)}
        {:else}
          <p class="meta">No messages with @{directPartner.address} yet. Send one below.</p>
        {/each}
        {#if directPartner.available}
          {@render composer()}
        {/if}
      {:else if directPage}
        <p role="status">That participant isn’t on this board.</p>
      {:else if opening}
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
        {#each discussion.posts as post (post.id)}
          {@render postCard(post, discussion, target === post.id)}
        {/each}
        {@render composer()}
      {:else if sent && page === sent.post.id && !discussion}
        <p role="status">Opening your discussion…</p>
      {:else if page && page !== "following"}
        <p role="status">That discussion or post isn’t on this board.</p>
      {:else}
        {#each list as item (item.id)}
          {@render entry(item, item.latest, false)}
        {:else}
          <p class="meta">{page === "following" ? "You’re not following any discussions." : "No discussions yet."}</p>
        {/each}
      {/if}
    {:else if !readError}
      <p role="status">Loading discussions…</p>
    {/if}
  </section>
{/if}

{#snippet postCard(post: BoardPost, disc: Discussion | null, highlighted: boolean)}
  {@const records = view?.deliveries.get(post.id) ?? []}
  {@const answeredQuestion = post.post.answers ? view?.postsById.get(post.post.answers) : undefined}
  {@const replyTarget = post.post.reply_to ? view?.postsById.get(post.post.reply_to) : undefined}
  {@const myOpenQuestion = records.find(r => r.member_id === view?.person && r.reason === "question" && !r.answer_post_id)}
  <article id="post-{post.id}" class:linked={highlighted}>
    {#if highlighted && disc}
      <a class="context" href="{path}/{disc.id}">{disc.title} · Run {runId.slice(0, 8)}</a>
    {/if}
    <div class="row">
      <strong>
        {view?.name(post.author_id)}
        {#if post.author_id === view?.person && post.source.agent_id}
          via {describeAnswerer(post.source)}
        {/if}
      </strong>
      <a class="stamp" href={postHref(post)}>#{post.seq} · {formatRunTime(post.posted_at)}</a>
    </div>
    {#if answeredQuestion}
      <a class="meta link-line" href={postHref(answeredQuestion)}>
        Answers question #{answeredQuestion.seq}
      </a>
    {:else if replyTarget}
      <a class="meta link-line" href={postHref(replyTarget)}>
        {#if !disc && discussionId(replyTarget)}
          Linked board post · #{replyTarget.seq}
        {:else}
          In reply to #{replyTarget.seq}
        {/if}
      </a>
    {/if}
    <p class="body">{post.post.body}</p>
    {#if myOpenQuestion && !ended}
      <div class="actions">
        <button type="button" class="btn" onclick={() => beginAnswering(post)}>
          Answer this question
        </button>
      </div>
    {/if}
    {#each records as record (record.member_id)}
      {@const answerPost = record.answer_post_id ? view?.postsById.get(record.answer_post_id) : undefined}
      <p
        class="meta"
        class:missed={record.delivery.kind === "missed" || (record.delivery.kind === "sent" && record.delivery.turn_failed)}
      >
        {view?.name(record.member_id)}
        {#if record.reason !== "following"} ({reasonLabel(record.reason)}){/if}
        · {deliveryStatus(record, view?.addressedTurns)}
        {#if answerPost}
          · <a href={postHref(answerPost)}>View answer #{answerPost.seq}</a>
        {/if}
      </p>
    {/each}
  </article>
{/snippet}

{#snippet entry(item: Discussion, post: BoardPost, inbox: boolean)}
  <a class="entry" href="{path}/{item.id}{inbox ? '/' + post.id : ''}">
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
      {#if writing.answers && view?.postsById.get(writing.answers)}
        {@const q = view.postsById.get(writing.answers)!}
        <div class="answering-banner">
          <span>Answering question #{q.seq} from {view.name(q.author_id)}</span>
          <button type="button" class="btn" onclick={() => updateDraft({ answers: undefined, replyTo: undefined })}>
            Cancel
          </button>
        </div>
      {/if}
      {#if opening}
        <label>Title
          <input
            class="input"
            required
            value={writing.title}
            oninput={event => updateDraft({ title: event.currentTarget.value })}
          />
        </label>
      {/if}
      <label>{opening ? "Opening post" : directPartner ? `Message @${directPartner.address}` : "Reply"}
        <textarea
          bind:this={bodyInput}
          class="input"
          rows="3"
          required
          value={writing.body}
          onkeydown={handleBodyKeydown}
          oninput={(event) => {
            caret = event.currentTarget.selectionStart ?? event.currentTarget.value.length;
            updateDraft({ body: event.currentTarget.value });
            pickerHighlight = 0;
          }}
          onclick={(event) => {
            caret = event.currentTarget.selectionStart ?? writing.body.length;
          }}
          onkeyup={(event) => {
            caret = event.currentTarget.selectionStart ?? writing.body.length;
          }}
        ></textarea>
      </label>

      {#if !directPartner && view && view.eligibleRecipients.length > 0}
        <div class="address-controls">
          <button
            type="button"
            class="btn"
            aria-expanded={pickerVisible}
            onclick={() => { pickerOpen = !pickerOpen; pickerHighlight = 0; }}
          >
            @ Address participant
          </button>
          {#if (writing.addressed ?? []).length > 0}
            <div class="chips" aria-label="Selected recipients">
              {#each writing.addressed ?? [] as target (target.member_id)}
                {@const m = view.members.get(target.member_id)}
                {#if m}
                  <span class="chip">
                    <span>@{m.address}</span>
                    {#if target.kind !== "specialist"}
                      <button
                        type="button"
                        class="chip-btn"
                        onclick={() => toggleTargetKind(target.member_id)}
                      >
                        {target.kind === "question" ? "Needs answer" : "Mention"}
                      </button>
                    {/if}
                    <button
                      type="button"
                      class="chip-btn"
                      aria-label="Remove @{m.address}"
                      onclick={() => removeTarget(target.member_id)}
                    >
                      ×
                    </button>
                  </span>
                {/if}
              {/each}
            </div>
          {/if}
        </div>

        {#if pickerVisible}
          <div class="picker" role="listbox" aria-label="Choose a participant to address">
            {#each pickerMatches as member, idx (member.id)}
              <button
                type="button"
                role="option"
                aria-selected={idx === pickerHighlight}
                class="picker-item"
                class:highlighted={idx === pickerHighlight}
                disabled={member.role.kind === "specialist"}
                onclick={() => selectParticipant(member)}
              >
                <strong>@{member.address}</strong>
                <span class="meta">
                  {member.responsibility}
                  {#if member.role.kind === "specialist"} · Starts work (unavailable){/if}
                </span>
              </button>
            {:else}
              <p class="meta">No matching participants.</p>
            {/each}
          </div>
        {/if}
      {/if}

      {#if directPartner}
        <label class="checkbox-row">
          <input
            type="checkbox"
            checked={!!writing.askAnswer}
            onchange={event => updateDraft({ askAnswer: event.currentTarget.checked })}
          />
          <span>Ask for an answer</span>
        </label>
        <p class="meta">
          Private between you and @{directPartner.address}.
          {view?.addressedTurns === "when_idle"
            ? " Starts a turn when they are free."
            : " Delivered on their next planned turn."}
        </p>
      {:else if !opening}
        <p class="meta">
          Replying doesn’t change subscriptions. Quoted @names do nothing unless selected above.
          {view?.addressedTurns === "when_idle"
            ? " Addressed workers get a turn when free."
            : " Workers receive posts on their next turn."}
        </p>
      {/if}
      {#if slot && errors[slot]}<p class="missed" role="alert">{errors[slot]}</p>{/if}
      {#if draft?.requestId && posting !== draft.requestId}
        <p class="meta">Retrying won’t post twice. Editing starts a new post.</p>
      {/if}
      <button type="submit" class="btn primary" disabled={!!posting || !writing.body.trim() || (opening && !writing.title.trim())}>
        {posting && posting === draft?.requestId
          ? "Posting…"
          : draft?.requestId
            ? "Retry post"
            : opening
              ? "Open discussion"
              : directPartner
                ? "Send direct message"
                : writing.answers
                  ? "Post answer"
                  : "Post reply"}
      </button>
    </form>
  {/if}
{/snippet}

<style>
  section {
    max-width: var(--measure);
    margin-bottom: var(--space-4);
    overflow-wrap: anywhere;
    border-block: var(--border);
    padding-block: var(--space-3);
  }

  .row, nav, .actions, .chips, .address-controls, .answering-banner {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-2);
  }

  .actions, .chips, .address-controls {
    justify-content: start;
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

  .checkbox-row {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    min-height: 2.75rem;
  }

  .entry, form, .inbox-card, .asked-card {
    padding-block: var(--space-3);
  }

  .entry + .entry, article, form {
    border-top: var(--rule);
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

  .badge {
    font-size: var(--font-body-sm);
    color: var(--ink);
    border: var(--border);
    padding: 0 var(--space-2);
  }

  .chip {
    display: inline-flex;
    align-items: center;
    gap: var(--space-1);
    border: var(--border);
    padding: var(--space-1) var(--space-2);
    font-size: var(--font-body-sm);
  }

  .chip-btn {
    min-height: 2rem;
    padding: 0 var(--space-1);
    background: transparent;
    border: var(--border);
    color: var(--ink);
    cursor: pointer;
  }

  .picker {
    display: grid;
    border: var(--border);
    background: var(--surface);
  }

  .picker-item {
    display: grid;
    text-align: left;
    padding: var(--space-2);
    min-height: 2.75rem;
    background: transparent;
    border: 0;
    border-bottom: var(--rule);
    color: var(--ink);
    cursor: pointer;
  }

  .picker-item.highlighted {
    border-left: 2px solid var(--accent);
  }

  .answering-banner {
    padding: var(--space-2);
    border-left: 2px solid var(--accent);
    background: var(--surface);
  }

  .link-line {
    display: inline-block;
    padding-bottom: var(--space-1);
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
