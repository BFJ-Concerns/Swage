import type { BoardDelivery } from "./protocol/BoardDelivery";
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

/** Null for a private message. */
export function discussionId(post: BoardPost) {
  const destination = post.post.destination;
  if (destination.kind === "open") return post.id;
  if (destination.kind === "discussion") return destination.discussion_id;
  return null;
}

/**
 * The name being typed at the caret, after an @ that opens the text or
 * follows a space. The @ of an email address starts no name.
 */
export function mentionAt(text: string, caret: number) {
  const name = /(?:^|\s)@(\S*)$/.exec(text.slice(0, caret));
  return name ? { start: caret - name[1].length - 1, end: caret, query: name[1] } : null;
}

const quotationMarks: Record<string, string> = {
  "“": "”", "„": "“”", "‘": "’", "«": "»", "»": "«", "‹": "›", "›": "‹", "「": "」", "『": "』",
  '"': '"', "'": "'", "`": "`",
};

/** Whether a place in the text is in somebody else's words: a quoted line, code or quotation marks. */
export function inQuotation(text: string, at: number) {
  const before = text.slice(0, at);
  if (/^\s*>/.test(before.slice(before.lastIndexOf("\n") + 1))) return true;
  if ((before.match(/^\s*(?:```|~~~)/gm) ?? []).length % 2) return true;
  let closing = "";
  for (let i = 0; i < before.length; i++) {
    const mark = before[i];
    const next = before[i + 1] ?? "";
    // A straight mark looks the same at both ends, and may be a stray
    // apostrophe or inch mark. A new paragraph ends any left open.
    const straight = `"'\``.includes(closing || mark);
    if (closing) {
      const apostrophe = "'’".includes(mark) && /[\p{L}\p{N}]/u.test(next);
      if ((closing.includes(mark) && !apostrophe) || (straight && mark + next === "\n\n")) closing = "";
    } else if (mark in quotationMarks) {
      const opens = /^[\s([{—–-]?$/.test(before[i - 1] ?? "") && /\S/.test(next) && !/'\d/.test(mark + next);
      if (!straight || opens) closing = quotationMarks[mark];
    }
  }
  return !!closing;
}

/** By address or by what each member is there to do. */
export function findMembers(members: BoardMember[], query: string) {
  const wanted = query.toLowerCase();
  return members.filter(
    ({ address, responsibility }) =>
      address.toLowerCase().includes(wanted) || responsibility.toLowerCase().includes(wanted),
  );
}

// A follow is the choice now. Only the recorded recipients tell us who
// was sent each post, even after someone has left the discussion.
export function readBoard(board: WorkflowBoard) {
  const { run_id, members, addressed_turns } = board.directory;
  const person = members.find((member) => member.role.kind === "operator")?.id;
  const names = new Map(
    members.map((member) => [member.id, member.id === person ? "You" : member.address]),
  );
  const cannotPost = new Set(members.flatMap((member) => (member.cannot_post ? [member.id] : [])));
  const workers = members.filter((member) => member.role.kind === "worker");
  const discussions = new Map<string, Discussion>();
  const posts = new Map<string, BoardPost>();
  const deliveries = new Map<string, BoardDelivery[]>();
  const messages = new Map<string, BoardPost[]>();
  const inbox: { post: BoardPost; delivery: BoardDelivery; discussion?: Discussion }[] = [];
  const asked: BoardPost[] = [];

  /** The other side of a private message. */
  function partner(post: BoardPost) {
    return post.author_id === person ? post.post.addressed[0]?.member_id : post.author_id;
  }

  for (const delivery of board.deliveries) {
    if (delivery.run_id !== run_id) continue;
    const records = deliveries.get(delivery.post_id) ?? [];
    records.push(delivery);
    deliveries.set(delivery.post_id, records);
  }
  for (const post of [...board.posts].sort((a, b) => a.seq - b.seq)) {
    if (post.run_id !== run_id) continue;
    const id = discussionId(post);
    const { destination } = post.post;
    const records = deliveries.get(post.id) ?? [];
    if (destination.kind === "open") {
      discussions.set(post.id, {
        id: post.id, title: destination.title, posts: [], followers: [],
        following: false, missed: 0, latest: post,
      });
    }
    const discussion = id ? discussions.get(id) : undefined;
    if (discussion) {
      discussion.posts.push(post);
      discussion.latest = post;
      discussion.missed += records.filter((item) => item.delivery.kind === "missed").length;
    } else if (id) {
      continue;
    } else {
      const other = partner(post);
      if (!other) continue;
      const thread = messages.get(other) ?? [];
      thread.push(post);
      messages.set(other, thread);
    }
    posts.set(post.id, post);
    const delivery = records.find((item) => item.member_id === person && item.delivery.kind === "inbox");
    if (delivery) inbox.push({ post, delivery, discussion });
    if (post.author_id === person && records.some((item) => item.reason === "question")) asked.push(post);
  }
  for (const { discussion_id, member_id } of board.followers) {
    const discussion = discussions.get(discussion_id);
    if (!discussion) continue;
    discussion.followers.push(member_id);
    if (member_id === person) discussion.following = true;
  }

  inbox.reverse();
  const waits = ({ reason, answer_post_id }: BoardDelivery) => reason === "question" && !answer_post_id;
  return {
    person,
    addressedTurns: addressed_turns,
    workers,
    /** Everyone the person can write to. */
    recipients: workers.filter((member) => member.available),
    posts,
    discussions,
    deliveries,
    partner,
    /** Private messages by the member they are with, the latest first. */
    messages: new Map(
      [...messages].sort(([, a], [, b]) => b[b.length - 1].seq - a[a.length - 1].seq),
    ),
    inbox,
    waitingForPerson: inbox.filter((item) => waits(item.delivery)),
    updates: inbox.flatMap(({ post, delivery, discussion }) =>
      discussion && !waits(delivery) ? [{ post, discussion }] : [],
    ),
    asked: asked.reverse(),
    name: (id: string) => names.get(id) ?? "Unknown member",
    cannotPost: (id: string) => cannotPost.has(id),
    reasonForPerson(post: BoardPost) {
      const own = deliveries.get(post.id)?.find((item) => item.member_id === person);
      if (!own || own.reason === "following") return "";
      if (own.reason === "question") return own.answer_post_id ? "You answered" : "Asks you";
      return post.post.answers ? "Answers your question" : "Mentions you";
    },
    latest: [...discussions.values()].sort((a, b) => b.latest.seq - a.latest.seq),
  };
}

/** Why a member was sent a post, where following does not explain it. */
export function reasonLabel(post: BoardPost, { reason }: BoardDelivery) {
  if (reason === "question") return " · Asked";
  // An answer goes back to whoever asked, without naming them.
  return reason === "mention" && !post.post.answers ? " · Mentioned" : "";
}

export function didNotArrive({ delivery }: BoardDelivery) {
  return delivery.kind === "missed" || (delivery.kind === "sent" && !!delivery.turn_failed);
}

function arrivalStatus({ delivery }: BoardDelivery) {
  switch (delivery.kind) {
    case "waiting": return "Waiting for the next turn";
    case "inbox": return "In your inbox";
    case "sent":
      if (delivery.turn_failed) return "Sent in a turn that didn’t finish";
      return delivery.notice_only ? "Notice sent in a turn" : "Full post sent in a turn";
    case "missed": return `Not delivered — ${delivery.reason}`;
  }
}

export function deliveryStatus(record: BoardDelivery, cannotPost = false) {
  if (record.reason !== "question") return arrivalStatus(record);
  if (record.answer_post_id) return "Answered";
  return `${arrivalStatus(record)} · ${cannotPost ? "Can’t answer, with no way to post here" : "No answer yet"}`;
}
