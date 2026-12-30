import type { BoardDelivery } from "./protocol/BoardDelivery";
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

export function discussionId(post: BoardPost) {
  const destination = post.post.destination;
  if (destination.kind === "open") return post.id;
  if (destination.kind === "discussion") return destination.discussion_id;
  return null;
}

// A follow is the choice now. Only the recorded recipients tell us who
// was sent each post, even after someone has left the discussion.
export function readBoard(board: WorkflowBoard) {
  const { run_id, members } = board.directory;
  const person = members.find(member => member.role.kind === "operator")?.id;
  const names = new Map(members.map(member => [member.id, member.id === person ? "You" : member.address]));
  const discussions = new Map<string, Discussion>();
  const deliveries = new Map<string, BoardDelivery[]>();
  const inbox: { discussion: Discussion; post: BoardPost }[] = [];

  for (const delivery of board.deliveries) {
    if (delivery.run_id !== run_id || delivery.reason !== "following") continue;
    const records = deliveries.get(delivery.post_id) ?? [];
    records.push(delivery);
    deliveries.set(delivery.post_id, records);
  }
  for (const post of [...board.posts].sort((a, b) => a.seq - b.seq)) {
    if (post.run_id !== run_id) continue;
    const id = discussionId(post);
    if (!id) continue;
    const destination = post.post.destination;
    if (destination.kind === "open") {
      discussions.set(id, { id, title: destination.title, posts: [], followers: [], following: false, missed: 0, latest: post });
    }
    const discussion = discussions.get(id);
    if (!discussion) continue;
    discussion.posts.push(post);
    discussion.latest = post;
    const records = deliveries.get(post.id) ?? [];
    discussion.missed += records.filter(item => item.delivery.kind === "missed").length;
    if (records.some(item => item.member_id === person && item.delivery.kind === "inbox")) {
      inbox.push({ discussion, post });
    }
  }
  for (const { discussion_id, member_id } of board.followers) {
    const discussion = discussions.get(discussion_id);
    if (!discussion) continue;
    discussion.followers.push(member_id);
    if (member_id === person) discussion.following = true;
  }
  return {
    person, discussions, deliveries,
    name: (id: string) => names.get(id) ?? "Unknown member",
    inbox: inbox.reverse(),
    latest: [...discussions.values()].sort((a, b) => b.latest.seq - a.latest.seq),
  };
}

export function deliveryStatus({ delivery }: BoardDelivery) {
  switch (delivery.kind) {
    case "inbox": return "In your inbox";
    case "waiting": return "Waiting for the next turn";
    case "sent": return delivery.notice_only ? "Notice sent in a turn" : "Full post sent in a turn";
    case "missed": return `Not delivered — ${delivery.reason}`;
  }
}
