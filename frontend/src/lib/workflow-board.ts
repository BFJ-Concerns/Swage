import type { AddressedTurns } from "./protocol/AddressedTurns";
import type { BoardDelivery } from "./protocol/BoardDelivery";
import type { BoardDeliveryReason } from "./protocol/BoardDeliveryReason";
import type { BoardMember } from "./protocol/BoardMember";
import type { BoardPost } from "./protocol/BoardPost";
import type { WorkflowBoard } from "./protocol/WorkflowBoard";

export interface Discussion {
  id: string;
  title: string;
  posts: BoardPost[];
  followers: string[];
  following: boolean;
  missed: number;
  latest: BoardPost;
}

export interface InboxItem {
  post: BoardPost;
  delivery: BoardDelivery;
  discussion: Discussion | null;
  partnerId: string | null;
}

export interface DirectThread {
  partner: BoardMember;
  posts: BoardPost[];
  unansweredForPerson: number;
  latest: BoardPost;
}

export interface AskedQuestion {
  post: BoardPost;
  discussion: Discussion | null;
  partnerId: string | null;
  deliveries: BoardDelivery[];
  unanswered: number;
}

export interface MentionQuery {
  start: number;
  end: number;
  query: string;
}

export function discussionId(post: BoardPost) {
  const destination = post.post.destination;
  if (destination.kind === "open") return post.id;
  if (destination.kind === "discussion") return destination.discussion_id;
  return null;
}

/**
 * Find an active `@prefix` token immediately preceding `caret` when `@` opens
 * the text or follows whitespace, so pasted emails or quoted handles elsewhere
 * do not trigger the picker.
 */
export function mentionQuery(text: string, caret: number): MentionQuery | null {
  if (caret < 1 || caret > text.length) return null;
  const before = text.slice(0, caret);
  const at = before.lastIndexOf("@");
  if (at === -1) return null;
  if (at > 0 && !/\s/.test(before[at - 1])) return null;
  const query = before.slice(at + 1);
  if (/\s/.test(query)) return null;
  return { start: at, end: caret, query };
}

/**
 * Filter eligible participants by handle or responsibility, so someone who
 * remembers what a worker owns finds its address.
 */
export function filterParticipants(eligible: BoardMember[], query: string): BoardMember[] {
  const needle = query.trim().toLowerCase();
  if (!needle) return eligible;
  return eligible.filter(
    (member) =>
      member.address.toLowerCase().includes(needle) ||
      member.responsibility.toLowerCase().includes(needle),
  );
}

// A follow is the choice now. Only the recorded recipients tell us who
// was sent each post, even after someone has left the discussion.
export function readBoard(board: WorkflowBoard) {
  const { run_id, members, addressed_turns } = board.directory;
  const person = members.find((member) => member.role.kind === "operator")?.id;
  const memberById = new Map(members.map((member) => [member.id, member]));
  const names = new Map(
    members.map((member) => [member.id, member.id === person ? "You" : member.address]),
  );
  const eligibleRecipients = members.filter(
    (member) =>
      member.available &&
      member.id !== person &&
      (member.role.kind === "worker" || member.role.kind === "specialist"),
  );
  const discussions = new Map<string, Discussion>();
  const postsById = new Map<string, BoardPost>();
  const deliveries = new Map<string, BoardDelivery[]>();
  const inbox: InboxItem[] = [];
  const directByPartner = new Map<string, BoardPost[]>();
  const asked: AskedQuestion[] = [];

  for (const delivery of board.deliveries) {
    if (delivery.run_id !== run_id) continue;
    const records = deliveries.get(delivery.post_id) ?? [];
    records.push(delivery);
    deliveries.set(delivery.post_id, records);
  }

  for (const post of [...board.posts].sort((a, b) => a.seq - b.seq)) {
    if (post.run_id !== run_id) continue;
    postsById.set(post.id, post);
    const records = deliveries.get(post.id) ?? [];
    const id = discussionId(post);
    if (id) {
      const destination = post.post.destination;
      if (destination.kind === "open") {
        discussions.set(id, {
          id,
          title: destination.title,
          posts: [],
          followers: [],
          following: false,
          missed: 0,
          latest: post,
        });
      }
      const discussion = discussions.get(id);
      if (!discussion) continue;
      discussion.posts.push(post);
      discussion.latest = post;
      discussion.missed += records.filter((item) => item.delivery.kind === "missed").length;
      const myDelivery = records.find(
        (item) => item.member_id === person && item.delivery.kind === "inbox",
      );
      if (myDelivery) {
        inbox.push({ post, delivery: myDelivery, discussion, partnerId: null });
      }
      const questions = records.filter((item) => item.reason === "question");
      if (post.author_id === person && questions.length > 0) {
        asked.push({
          post,
          discussion,
          partnerId: null,
          deliveries: questions,
          unanswered: questions.filter((item) => !item.answer_post_id).length,
        });
      }
    } else if (post.post.destination.kind === "direct") {
      const recipientId =
        post.post.addressed[0]?.member_id ??
        records.find((item) => item.member_id !== post.author_id)?.member_id;
      const partnerId = post.author_id === person ? recipientId : post.author_id;
      if (partnerId) {
        const list = directByPartner.get(partnerId) ?? [];
        list.push(post);
        directByPartner.set(partnerId, list);
      }
      const myDelivery = records.find(
        (item) => item.member_id === person && item.delivery.kind === "inbox",
      );
      if (myDelivery) {
        inbox.push({ post, delivery: myDelivery, discussion: null, partnerId: partnerId ?? null });
      }
      const questions = records.filter((item) => item.reason === "question");
      if (post.author_id === person && questions.length > 0) {
        asked.push({
          post,
          discussion: null,
          partnerId: partnerId ?? null,
          deliveries: questions,
          unanswered: questions.filter((item) => !item.answer_post_id).length,
        });
      }
    }
  }

  for (const { discussion_id, member_id } of board.followers) {
    const discussion = discussions.get(discussion_id);
    if (!discussion) continue;
    discussion.followers.push(member_id);
    if (member_id === person) discussion.following = true;
  }

  const directThreads: DirectThread[] = [];
  for (const [partnerId, posts] of directByPartner) {
    const partner = memberById.get(partnerId);
    if (!partner || posts.length === 0) continue;
    let unansweredForPerson = 0;
    for (const post of posts) {
      const records = deliveries.get(post.id) ?? [];
      if (
        records.some(
          (item) =>
            item.member_id === person && item.reason === "question" && !item.answer_post_id,
        )
      ) {
        unansweredForPerson += 1;
      }
    }
    directThreads.push({
      partner,
      posts,
      unansweredForPerson,
      latest: posts[posts.length - 1],
    });
  }
  directThreads.sort((a, b) => b.latest.seq - a.latest.seq);

  const questionsForPerson = inbox
    .filter((item) => item.delivery.reason === "question" && !item.delivery.answer_post_id)
    .reverse();

  return {
    person,
    addressedTurns: addressed_turns,
    members: memberById,
    eligibleRecipients,
    postsById,
    discussions,
    deliveries,
    directThreads,
    directByPartner: new Map(directThreads.map((thread) => [thread.partner.id, thread])),
    questionsForPerson,
    asked: asked.reverse(),
    name: (id: string) => names.get(id) ?? "Unknown member",
    inbox: inbox.reverse(),
    latest: [...discussions.values()].sort((a, b) => b.latest.seq - a.latest.seq),
  };
}

export function reasonLabel(reason: BoardDeliveryReason): string {
  switch (reason) {
    case "following":
      return "Following";
    case "mention":
      return "Mention";
    case "direct":
      return "Direct";
    case "question":
      return "Question";
    case "specialist":
      return "Specialist";
  }
}

export function deliveryStatus(
  { reason, delivery, answer_post_id }: BoardDelivery,
  addressedTurns: AddressedTurns = "next_turn",
): string {
  if (reason === "question") {
    if (answer_post_id) return "Answered";
    switch (delivery.kind) {
      case "inbox":
        return "In your inbox · awaiting answer";
      case "waiting":
        return addressedTurns === "when_idle"
          ? "Waiting (starts a turn when free) · unanswered"
          : "Waiting for the next turn · unanswered";
      case "sent":
        if (delivery.turn_failed) return "Turn failed · still unanswered";
        return delivery.notice_only
          ? "Notice sent in a turn · awaiting answer"
          : "Included in a turn · awaiting answer";
      case "missed":
        return `Not delivered — ${delivery.reason} · unanswered`;
    }
  }
  switch (delivery.kind) {
    case "inbox":
      return "In your inbox";
    case "waiting":
      return reason !== "following" && addressedTurns === "when_idle"
        ? "Waiting (starts a turn when free)"
        : "Waiting for the next turn";
    case "sent":
      if (delivery.turn_failed) return "Turn failed after delivery";
      return delivery.notice_only ? "Notice sent in a turn" : "Full post sent in a turn";
    case "missed":
      return `Not delivered — ${delivery.reason}`;
  }
}
