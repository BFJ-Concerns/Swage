<script lang="ts">
  import { onDestroy, tick, untrack } from "svelte";
  import { ApiError } from "../api/error";
  import { followWorkflowDiscussion, getWorkflowBoard, getWorkflowFindings, postWorkflowBoard } from "../protocol/client";
  import type { BoardMember } from "../protocol/BoardMember";
  import type { BoardPost } from "../protocol/BoardPost";
  import type { BoardReceipt } from "../protocol/BoardReceipt";
  import type { BoardTarget } from "../protocol/BoardTarget";
  import type { WorkflowBoard } from "../protocol/WorkflowBoard";
  import type { WorkflowRunDetailResponse } from "../protocol/WorkflowRunDetailResponse";
  import { randomUuid } from "../random-uuid";
  import { conversationPath } from "../router";
  import { formatRunTime } from "../run-times";
  import { boardDraft, confirmBoardDraft, writeBoardDraft, type BoardDraft } from "../stores/board-drafts";
  import {
    deliveryStatus, didNotArrive, discussionId, findMembers, mentionAt, namedMembers, readBoard, reasonLabel,
    wantsAnswer, type Discussion,
  } from "../workflow-board";
  import { describeAnswerer, runTakesAnswers } from "../workflow-decisions";
  import RenderedMarkdown from "./RenderedMarkdown.svelte";

  // Keyed by run. AppLayout replaces detail on every run update and reconnect.
  let { detail }: { detail: WorkflowRunDetailResponse } = $props();
  const runId = untrack(() => detail.run.id);
  const path = `/workflow-runs/${encodeURIComponent(runId)}#board`;
  let board = $state.raw<WorkflowBoard | null>(null);
  let absent = $state(false);
  let readError = $state("");
  const view = $derived(board && readBoard(board));
  const checks = $derived(detail.journal.flatMap(({ id, result, started_at, completed_at }) =>
    result?.kind === "board" && result.requests
      ? [{ id, at: completed_at ?? started_at, requests: result.requests }] : []));
  // The worker and call behind a specialist's answer, under the name the run's
  // list of workers gives it. Only the agent is known where the call is not.
  function workBehind({ author_id, source }: BoardPost) {
    if (!source.session_id || !view?.isSpecialist(author_id)) return undefined;
    const call = source.turn_id ? detail.journal.find(({ result }) =>
      result?.kind === "agent_call" && result.turn_id === source.turn_id) : undefined;
    return {
      href: conversationPath(source.session_id),
      name: call ? call.label ?? `worker ${call.seq}` : describeAnswerer(source),
      finished: call?.completed_at,
    };
  }
  let journalOpen = $state(false);
  const ended = $derived(board?.ended || !runTakesAnswers(detail.run));
  let disposed = false;
  let revision = 0;
  onDestroy(() => { disposed = true; });

  let hash = $state(window.location.hash);
  const [, page = "", target, privatePost] = $derived(hash.startsWith("#board/") ? hash.split("/") : []);
  const discussion = $derived(view?.discussions.get(page));
  const opening = $derived(page === "new");
  // Private messages with one member live at board/private/<member>.
  const inPrivate = $derived(page === "private");
  const partner = $derived(inPrivate && target ? view?.workers.find(member => member.id === target) : undefined);
  const slot = $derived(opening ? "new" : partner ? `private:${partner.id}` : discussion?.id);
  const draft = $derived(slot ? boardDraft(runId, slot) : undefined);
  const writing = $derived<BoardDraft>(draft ?? { title: "", body: "" });
  const addressed = $derived(writing.addressed ?? []);
  // Nothing more can be sent from here, though a draft may be left.
  const closed = $derived(ended || partner?.available === false);
  // Keep browsing the same collection when a link opens beside it.
  // A direct link from elsewhere starts with all discussions.
  const readingPost = $derived(!!page && !["following", "inbox", "asked"].includes(page));
  let collection = $state("");
  $effect(() => {
    if (!readingPost) collection = page;
    // Private messages are listed nowhere else.
    else if (inPrivate && untrack(() => collection) !== "asked") collection = "inbox";
  });
  const list = $derived(view?.latest.filter(item => collection !== "following" || item.following) ?? []);
  let replyField = $state<HTMLTextAreaElement>();
  const selected = $derived(discussion && (!target || discussion.posts.some(post => post.id === target)));
  const linked = $derived(
    selected && target ? view?.posts.get(target) :
    partner && privatePost ? view?.messages.get(partner.id)?.find(post => post.id === privatePost) : undefined,
  );

  // Match the fragment so the browser can revisit a post even when the
  // same link is activated twice and there is no second hashchange.
  function postAnchor(post: BoardPost) {
    const id = discussionId(post);
    return id ? `board/${id}/${post.id}` : `board/private/${view?.partner(post)}/${post.id}`;
  }
  // What a specialist found opens under its answer, at a link of its own.
  // It is read when opened, since it can be long and never changes.
  const openFindings = $derived(linked?.findings_chars && privatePost === "findings" ? linked.id : null);
  let findings = $state<{ post: string; body?: string; error?: string } | null>(null);
  async function readFindings(post: string) {
    findings = { post };
    let read: typeof findings;
    try {
      read = { post, body: (await getWorkflowFindings(runId, post)).body };
    } catch (error) {
      read = { post, error: message(error) };
    }
    if (!disposed && openFindings === post) findings = read;
  }
  $effect(() => {
    const post = openFindings;
    if (post) untrack(() => void readFindings(post));
  });

  const postLink = (post: BoardPost) => path.replace(/board$/, postAnchor(post));

  // The browser may have followed the fragment before the posts arrived.
  // Scroll once per destination, never on a background refresh.
  const anchor = $derived(!view || !hash.startsWith("#board") ? null : linked ? postAnchor(linked) : "board");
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

  // Typing @ offers the members to address. Only choosing one addresses
  // them. Typing on, a new line included, never chooses, since the person
  // may be writing out what somebody else said.
  let caret = $state(0);
  let choosing = $state(false);
  // Where the @ stands of the name being typed, until its offers are put away.
  let started = $state(-1);
  // The member the person has stepped to. The offers change while they are
  // open, so a place among them could come to mean somebody else.
  let highlighted = $state<string | null>(null);
  const typing = $derived(partner ? null : mentionAt(writing.body, caret));
  const mention = $derived(typing?.start === started ? typing : null);
  const offered = $derived(findMembers(view?.addressable ?? [], mention?.query ?? ""));
  const chosen = $derived(mention ? offered.find(member => member.id === highlighted) : undefined);
  const picking = $derived(!partner && (choosing || (!!mention && offered.length > 0)));
  $effect(() => {
    void slot;
    caret = 0;
    choosing = false;
    started = -1;
  });

  // Named in the text and not addressed. The person may have meant either.
  const onlyNamed = $derived(partner || picking ? [] : namedMembers(view?.addressable ?? [], writing.body).filter(({ id }) =>
    !addressed.some(item => item.member_id === id) && view?.posts.get(writing.answers ?? "")?.author_id !== id));

  // A member can finish after a draft has addressed them.
  const reachable = (id: string) => !!view?.addressable.some(member => member.id === id);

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
    if (post.run_id !== runId) return;
    const id = discussionId(post);
    const key = post.post.destination.kind === "open" ? "new" : id ?? `private:${view?.partner(post)}`;
    if (!confirmBoardDraft(runId, key, post.post.request_id)) return;
    delete errors[key];
    sent = { post, message: text };
    if (id && key === "new" && !disposed && window.location.pathname + window.location.hash === path + "/new") {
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

  // An edit is a new attempt, so it leaves the earlier request id behind.
  function edit(change: Partial<BoardDraft>) {
    if (!slot) return;
    delete errors[slot];
    writeBoardDraft(runId, slot, { ...writing, requestId: undefined, ...change });
  }

  function address(member: BoardMember, change: Partial<BoardDraft> = {}) {
    const chosen = addressed.some(item => item.member_id === member.id);
    const target: BoardTarget = view?.isSpecialist(member.id)
      ? { kind: "specialist", member_id: member.id, task: "" }
      : { kind: "mention", member_id: member.id };
    edit({ ...change, addressed: chosen ? addressed : [...addressed, target] });
  }

  function choose(member: BoardMember) {
    const { body } = writing;
    const name = `@${member.address} `;
    const start = mention ? mention.start : body.length;
    const before = body.slice(0, start) + (!start || /\s$/.test(body.slice(0, start)) ? "" : " ") + name;
    address(member, { body: before + body.slice(mention ? mention.end : start) });
    caret = before.length;
    choosing = false;
    started = -1;
    void tick().then(() => {
      replyField?.focus();
      replyField?.setSelectionRange(before.length, before.length);
    });
  }

  function write(event: Event & { currentTarget: HTMLTextAreaElement }) {
    edit({ body: event.currentTarget.value });
    if (event instanceof InputEvent && event.data === "@") started = event.currentTarget.selectionStart - 1;
    highlighted = null;
    moved(event);
  }

  function moved({ currentTarget: field }: { currentTarget: HTMLTextAreaElement }) {
    caret = field.selectionStart;
    if (mentionAt(field.value, caret)?.start !== started) started = -1;
  }

  function stepTo({ id }: BoardMember) {
    highlighted = id;
    // A long list scrolls, and Enter must not choose somebody out of sight.
    document.getElementById(`board-member-${id}`)?.scrollIntoView({ block: "nearest" });
  }

  function pick(event: KeyboardEvent) {
    if (!mention || !offered.length || event.isComposing) return;
    const place = chosen ? offered.indexOf(chosen) : -1;
    if (event.key === "ArrowDown") stepTo(offered[(place + 1) % offered.length]);
    else if (event.key === "ArrowUp") stepTo(offered[(place > 0 ? place : offered.length) - 1]);
    else if (chosen && (event.key === "Enter" || event.key === "Tab")) choose(chosen);
    else if (event.key === "Escape") { started = -1; choosing = false; }
    else return;
    event.preventDefault();
  }

  function setTarget(member: string, kind: "mention" | "question" | null) {
    edit({
      addressed: addressed.flatMap((item): BoardTarget[] =>
        item.member_id !== member ? [item] : kind ? [{ kind, member_id: member }] : []),
    });
  }

  function setTask(member: string, task: string) {
    edit({
      addressed: addressed.map((item): BoardTarget =>
        item.kind === "specialist" && item.member_id === member ? { ...item, task } : item),
    });
  }

  function answer(post: BoardPost) {
    edit({ answers: post.id });
    replyField?.focus();
  }

  // Swage gives nobody a turn for a message. Say what it does do.
  const arrival = $derived(view?.addressedTurns === "when_idle"
    ? "The workflow is told once they’re free, and decides whether to give them a turn for it."
    : "They get it when the workflow next gives them a turn.");

  const starting = $derived(addressed.flatMap(item => item.kind === "specialist" ? [`@${view?.name(item.member_id)}`] : []));

  // They can still be asked: the question arrives, and only the answer can't.
  const unanswerable = $derived(
    (partner ? (writing.needsAnswer ? [partner.id] : [])
      : addressed.flatMap(item => item.kind === "question" ? [item.member_id] : []))
      .filter(id => reachable(id) && view?.cannotPost(id)).map(id => view?.name(id)),
  );

  function outcome(receipt: BoardReceipt) {
    const recipients = receipt.goes_to.length ? ` Recipients · ${receipt.goes_to.join(", ")}.` : "";
    const waits = receipt.deliveries.some(item =>
      item.reason !== "following" && item.reason !== "specialist" && item.delivery.kind === "waiting");
    const work = receipt.deliveries.some(item => item.reason === "specialist")
      ? " The answer to your request will come back in this discussion." : "";
    return (receipt.already_sent ? "Already posted." : "Posted.") + recipients + (waits ? ` ${arrival}` : "") + work;
  }

  async function send() {
    if (!slot || !draft || closed || posting || !draft.body.trim() || (opening && !draft.title.trim())) return;
    const key = slot;
    const retry = !!draft.requestId;
    const requestId = draft.requestId ?? randomUuid();
    posting = requestId;
    delete errors[key];
    sent = null;
    const to = partner;
    const { title, body, answers, needsAnswer } = draft;
    // The post itself says what to do unless the person wrote it apart.
    const targets: BoardTarget[] = to
      ? [{ kind: needsAnswer ? "question" : "mention", member_id: to.id }]
      : addressed.map(item => item.kind === "specialist" ? { ...item, task: item.task.trim() || body } : item);
    if (!draft.requestId) writeBoardDraft(runId, key, { ...draft, requestId });
    try {
      const receipt = await postWorkflowBoard(runId, {
        request_id: requestId, body, addressed: targets, reply_to: answers, answers,
        destination: to ? { kind: "direct" } : key === "new" ? { kind: "open", title } : { kind: "discussion", discussion_id: key },
      });
      const post = receipt.post;
      if (post.run_id !== runId || post.post.request_id !== requestId) {
        throw new Error("The confirmation was for a different post.");
      }
      revision++;
      confirmPost(post, outcome(receipt));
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
        <div class="shortcuts">
          {#if !ended && view.recipients.length}<a class="btn" href="{path}/private">Private message</a>{/if}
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
        <a href={path} aria-current={!collection ? "location" : undefined}>All</a>
        <a href="{path}/following" aria-current={collection === "following" ? "location" : undefined}>Following</a>
        <a href="{path}/inbox" aria-current={collection === "inbox" ? "location" : undefined}>Inbox ({view.inbox.length})</a>
        <a href="{path}/asked" aria-current={collection === "asked" ? "location" : undefined}>Asked ({view.asked.length})</a>
      </nav>
      {#if ended}
        <p class="meta">This run has ended. Discussions are read-only.</p>
      {/if}
      <div class:split={readingPost}>
        <div class="entries">
          {#if collection === "inbox"}
            {#if view.waitingForPerson.length}
              <h4>Waiting for your answer</h4>
              {#each view.waitingForPerson as { post, discussion: item } (post.id)}
                {#if item}{@render entry(item, post, true)}{:else}{@render privateEntry(post, true)}{/if}
              {/each}
            {/if}
            {#if view.messages.size}
              <h4>Private messages</h4>
              {#each view.messages as [member, posts] (member)}
                {@render privateEntry(posts[posts.length - 1], false)}
              {/each}
            {/if}
            {#if view.updates.length}
              {#if view.waitingForPerson.length || view.messages.size}<h4>From discussions</h4>{/if}
              {#each view.updates as { post, discussion: item } (post.id)}
                {@render entry(item, post, true)}
              {/each}
            {/if}
            {#if !view.inbox.length && !view.messages.size}
              <p class="meta">No posts have been sent to your inbox.</p>
            {/if}
          {:else if collection === "asked"}
            {#each view.asked as post (post.id)}
              {@const item = view.discussions.get(discussionId(post) ?? "")}
              <div>
                {#if item}{@render entry(item, post, true)}{:else}{@render privateEntry(post, true)}{/if}
                {@render outcomes(post, true)}
              </div>
            {:else}
              <p class="meta">You haven’t asked a question or for any new work.</p>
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
            {#if sent && (partner ? partner.id === view.partner(sent.post) : page === discussionId(sent.post))}
              <p role="status" class="meta">
                {sent.message} <a href={postLink(sent.post)}>View post #{sent.post.seq}</a>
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
                {@render card(post)}
              {/each}
              {@render composer()}
            {:else if partner}
              <h4>Private messages with {partner.address}</h4>
              <p class="meta">{partner.responsibility}</p>
              {#each view.messages.get(partner.id) ?? [] as post (post.id)}
                {@render card(post)}
              {:else}
                <p class="meta">No messages yet.</p>
              {/each}
              {#if !partner.available && !ended}
                <p class="meta">{partner.address} has finished and can’t be written to.</p>
              {/if}
              {@render composer()}
            {:else if inPrivate && !target}
              <h4>Private message</h4>
              {@render audience("the member you choose")}
              {#each view.recipients as member (member.id)}
                <a class="entry" href="{path}/private/{member.id}">
                  <strong>{member.address}</strong>
                  <span class="meta">{member.responsibility}</span>
                </a>
              {:else}
                <p class="meta">Nobody on this board can be written to.</p>
              {/each}
            {:else if sent && page === sent.post.id && !discussion}
              <p role="status">Opening your discussion…</p>
            {:else}
              <p role="status">{inPrivate ? "That member isn’t on this board." : "That discussion or post isn’t on this board."}</p>
            {/if}
          </div>
        {/if}
      </div>
      {#if checks.length}
        <details bind:open={journalOpen}>
          <summary>Specialist requests in the run journal</summary>
          {#if journalOpen}
            {#each checks as check (check.id)}
              <p class="meta">
                {formatRunTime(check.at)} · {check.requests.length ? "Waiting for" : "No outstanding requests"}
                {#each check.requests as request, index}
                  {@const post = view.posts.get(request.post_id)}
                  {#if index > 0}, {/if}
                  {#if post}
                    <a href={postLink(post)}>@{view.name(request.member_id)} on #{post.seq}</a>
                  {:else}
                    @{view.name(request.member_id)}
                  {/if}
                {/each}
              </p>
            {/each}
          {/if}
        </details>
      {/if}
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
      {:else if view?.reasonForPerson(post)}
        · {view.reasonForPerson(post)}
      {/if}
    </span>
    <span class="preview">{post.post.body}</span>
  </a>
{/snippet}

{#snippet privateEntry(post: BoardPost, one: boolean)}
  {@const member = view?.partner(post) ?? ""}
  <a class="entry" aria-current={member === partner?.id && (!one || post.id === privatePost) ? "page" : undefined}
    href={one ? postLink(post) : `${path}/private/${member}`}>
    <strong>Private with {view?.name(member)}</strong>
    <span class="meta">
      {view?.name(post.author_id)} · {formatRunTime(post.posted_at)}
      {#if !one && boardDraft(runId, `private:${member}`)} · Draft{/if}
    </span>
    <span class="preview">{post.post.body}</span>
  </a>
{/snippet}

{#snippet outcomes(post: BoardPost, asked: boolean)}
  {#each view?.deliveries.get(post.id) ?? [] as record (record.member_id)}
    {@const reply = record.answer_post_id ? view?.posts.get(record.answer_post_id) : undefined}
    {#if !asked || wantsAnswer(record)}
      <p class="meta" class:missed={didNotArrive(record)}>
        {view?.name(record.member_id)}{asked ? "" : reasonLabel(post, record)} · {deliveryStatus(record, view?.cannotPost(record.member_id))}
        {#if reply}<a href={postLink(reply)}>Answer #{reply.seq}</a>{/if}
      </p>
    {/if}
  {/each}
{/snippet}

{#snippet card(post: BoardPost)}
  {@const question = post.post.answers ? view?.posts.get(post.post.answers) : undefined}
  {@const earlier = post.post.reply_to ? view?.posts.get(post.post.reply_to) : undefined}
  {@const work = workBehind(post)}
  <article tabindex="-1" id={postAnchor(post)} class:linked={linked?.id === post.id}>
    {#if discussion && linked?.id === post.id}
      <a class="context" href="{path}/{discussion.id}">{discussion.title} · Run {runId.slice(0, 8)}</a>
    {/if}
    <div class="row">
      <strong>
        {view?.name(post.author_id)}
        {#if post.author_id === view?.person && post.source.agent_id}
          via {describeAnswerer(post.source)}
        {/if}
      </strong>
      <a class="stamp" href={postLink(post)}>#{post.seq} · {formatRunTime(post.posted_at)}</a>
    </div>
    {#if question}
      <a href={postLink(question)}>Answers {view?.isSpecialist(post.author_id) ? "request" : "question"} #{question.seq}</a>
    {:else if earlier}
      <a href={postLink(earlier)}>
        {discussionId(earlier) === discussionId(post) ? "In reply to an earlier post" : `About a post in ${view?.discussions.get(discussionId(earlier) ?? "")?.title}`}
      </a>
    {/if}
    <p class="body">{post.post.body}</p>
    {#if work}
      <p class="meta">Work by <a href={work.href}>{work.name}</a>{#if work.finished}, finished {formatRunTime(work.finished)}{/if}</p>
    {/if}
    {#if post.findings_chars}
      {#if openFindings === post.id}
        <a href={postLink(post)}>Hide the findings</a>
        <div class="findings">
          {#if findings?.post === post.id && findings.body !== undefined}
            <RenderedMarkdown text={findings.body} />
          {:else if findings?.post === post.id && findings.error}
            <p role="alert">Could not open the findings. {findings.error}</p>
            <button type="button" class="btn" onclick={() => readFindings(post.id)}>Retry</button>
          {:else}
            <p role="status">Opening the findings…</p>
          {/if}
        </div>
      {:else}
        <a href="{postLink(post)}/findings">Read the findings</a>
      {/if}
    {/if}
    {@render outcomes(post, false)}
    {#if !closed && view?.waitingForPerson.some(item => item.post.id === post.id)}
      <button type="button" class="btn" onclick={() => answer(post)}>Answer</button>
    {/if}
  </article>
{/snippet}

<!-- Read before anything is written, so it says how far a message can
     travel, and not only who the board shows it to. -->
{#snippet audience(reader: string)}
  <p class="meta">The board shows this only to you and {reader}. It can still get further. They may repeat it in an event, which everyone who can read this run sees, or in a reply to the workflow, which can pass it on. Agents you allow to read conversations, or to read this board for you, can find it too.</p>
{/snippet}

{#snippet composer()}
  {#if closed}
    {#if draft && (draft.title || draft.body || starting.length)}
      <div class="notice warning" role="status">
        <div>
          {#if draft.requestId && !board?.ended && partner?.available !== false}
            Waiting for confirmation…
          {:else}
            Your draft was not posted.
          {/if}
          {#if draft.title}<strong>{draft.title}</strong>{/if}
          <p class="body">{draft.body}</p>
          {#each addressed as item (item.member_id)}
            {#if item.kind === "specialist"}
              <p class="body"><strong>For @{view?.name(item.member_id)}</strong>{item.task ? ` · ${item.task}` : " · As written in the post"}</p>
            {/if}
          {/each}
        </div>
      </div>
    {/if}
  {:else}
    {@const question = writing.answers ? view?.posts.get(writing.answers) : undefined}
    <form onsubmit={(event) => { event.preventDefault(); void send(); }}>
      {#if question}
        <div class="row">
          <span>Answering question #{question.seq} from {view?.name(question.author_id)}</span>
          <button type="button" class="btn" onclick={() => edit({ answers: undefined })}>Don’t answer it</button>
        </div>
      {/if}
      {#if opening}
        <label>Title
          <input class="input" required value={writing.title} oninput={event => edit({ title: event.currentTarget.value })} />
        </label>
      {/if}
      <label>{opening ? "Opening post" : partner ? "Message" : "Reply"}
        <textarea bind:this={replyField} class="input" rows="3" required value={writing.body}
          aria-autocomplete={partner ? undefined : "list"} aria-controls={picking ? "board-members" : undefined}
          aria-activedescendant={chosen ? `board-member-${chosen.id}` : undefined}
          oninput={write} onkeydown={pick} onselect={moved} onclick={moved} onkeyup={moved}></textarea>
      </label>
      {#if partner}
        <label class="choice">
          <input type="checkbox" checked={!!writing.needsAnswer}
            onchange={event => edit({ needsAnswer: event.currentTarget.checked })} />
          I need an answer
        </label>
        {@render audience(partner.address)}
        <p class="meta">{arrival}</p>
      {:else if view && (view.addressable.length || addressed.length)}
        <div class="shortcuts">
          {#if view.addressable.length}<button type="button" class="btn" aria-expanded={picking} aria-controls={picking ? "board-members" : undefined}
            onclick={() => { choosing = !picking; started = -1; }}>Address someone</button>{/if}
          {#each addressed as item (item.member_id)}
            <span class="chosen">
              <strong>@{view.name(item.member_id)}</strong>
              {#if item.kind === "specialist"}
                <label class="choice">
                  What should @{view.name(item.member_id)} do?
                  <input class="input" value={item.task} placeholder="What the post says"
                    oninput={event => setTask(item.member_id, event.currentTarget.value)} />
                </label>
              {:else if reachable(item.member_id)}
                <label class="choice">
                  <input type="checkbox" checked={item.kind === "question"}
                    onchange={event => setTarget(item.member_id, event.currentTarget.checked ? "question" : "mention")} />
                  Needs an answer
                </label>
              {:else}
                <span class="missed">has finished. Remove them to post this.</span>
              {/if}
              <button type="button" class="btn" aria-label="Don’t address {view.name(item.member_id)}"
                onclick={() => setTarget(item.member_id, null)}>Remove</button>
            </span>
          {/each}
        </div>
        {#each onlyNamed as member (member.id)}
          <div class="shortcuts">
            {#if view.isSpecialist(member.id)}
              <span class="meta">Posting this won’t start work for @{member.address}.</span>
              <button type="button" class="btn" onclick={() => address(member)}>Ask @{member.address} to start work</button>
            {:else}
              <span class="meta">The text names @{member.address}, but this isn’t addressed to them.</span>
              <button type="button" class="btn" onclick={() => address(member)}>Address @{member.address}</button>
            {/if}
          </div>
        {/each}
        {#if picking}
          {#if mention}<p class="meta">To address someone, press ↓ and then Enter, or click them.</p>{/if}
          <div id="board-members" class="members" role="listbox" aria-label="Members to address">
            {#each offered as member (member.id)}
              <button type="button" role="option" id="board-member-{member.id}" class="entry"
                aria-selected={member === chosen} onclick={() => choose(member)}>
                <strong>@{member.address}</strong>
                <span class="meta">{view.isSpecialist(member.id) ? "Starts new work · " : ""}{member.responsibility}</span>
              </button>
            {/each}
          </div>
        {/if}
      {/if}
      {#if !partner && addressed.some(item => item.kind !== "specialist" && reachable(item.member_id))}
        <p class="meta">{arrival}</p>
      {/if}
      {#if !partner && starting.length}
        <p class="meta">Posting this asks {starting.join(" and ")} to start new work. The answer comes back here for everyone.</p>
      {/if}
      {#if unanswerable.length}
        <p class="meta" role="status">
          {unanswerable.join(", ")} can read your question but {unanswerable.length > 1 ? "have" : "has"} no way to post an answer.
        </p>
      {/if}
      {#if !opening && !partner}<p class="meta">Replying doesn’t change which discussions you follow. Workers who follow get posts on their next turn.</p>{/if}
      {#if sendError}<p class="missed" role="alert">{sendError}</p>{/if}
      {#if draft?.requestId && posting !== draft.requestId}
        <p class="meta">Retrying won’t post twice. Editing starts a new post.</p>
      {/if}
      <button type="submit" class="btn primary" disabled={!!posting || !writing.body.trim() || (opening && !writing.title.trim())}>
        {posting && posting === draft?.requestId ? "Posting…" : draft?.requestId ? "Retry post" : opening ? "Open discussion" : partner ? "Send message" : question ? "Post answer" : "Post reply"}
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
  .choice, .chosen {
    display: inline-flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2);
    min-height: 2.75rem;
  }
  .members {
    border: var(--border);
    max-height: 16rem;
    overflow-y: auto;
  }
  .members .entry {
    width: 100%;
    text-align: left;
    cursor: pointer;
  }
  .members .entry[aria-selected="true"] { background: var(--surface-3); }
  .entries h4 {
    grid-column: 1 / -1;
    font-size: var(--font-body-lg);
    padding-top: var(--space-3);
  }
  .split .entries { display: none; }
  .entry, .entries > div > .meta { padding-inline: var(--space-3); }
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
    #discussion-reader h4 { font-size: var(--font-title-2); }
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

  .findings {
    margin-block: var(--space-2) var(--space-3);
    padding-left: var(--space-3);
    border-left: var(--border);
  }

  form { gap: var(--space-2); }
  .input { font-size: var(--font-body-lg); min-width: 0; }
  form .btn { justify-self: start; }
</style>
