//! Project public posts from one snapshot. Browsing never takes a delivery.

use std::{cmp::Reverse, collections::HashMap};

use serde_json::{Value, json};
use swage_protocol::client::workflow::board::{
    BoardDestination, BoardMember, BoardPost, BoardRole, WorkflowBoard,
};
use uuid::Uuid;

pub(super) fn discussion(post: &BoardPost) -> Option<Uuid> {
    match post.post.destination {
        BoardDestination::Open { .. } => Some(post.id),
        BoardDestination::Discussion { discussion_id } => Some(discussion_id),
        BoardDestination::Direct => None,
    }
}

fn member(board: &WorkflowBoard, id: Uuid) -> &BoardMember {
    board
        .directory
        .members
        .iter()
        .find(|m| m.id == id)
        .expect("board member")
}

fn post_value(board: &WorkflowBoard, post: &BoardPost) -> Value {
    let author = member(board, post.author_id);
    let mut value = json!({
        "post_id": post.id, "seq": post.seq, "author": author.address,
        "posted_at": post.posted_at, "body": post.post.body,
    });
    if let Some(reply) = post.post.reply_to {
        value["reply_to"] = json!(reply);
    }
    if matches!(author.role, BoardRole::Operator)
        && let Some(name) = &post.source.agent_display_name
    {
        value["sent_by"] = json!(name);
    }
    value
}

pub(super) fn post(board: &WorkflowBoard, id: Uuid, within: Option<Uuid>) -> Option<Value> {
    let post = board.posts.iter().find(|p| p.id == id)?;
    let discussion_id = discussion(post)?;
    if within.is_some_and(|given| given != discussion_id) {
        return None;
    }
    let opening = board.posts.iter().find(|p| p.id == discussion_id)?;
    let BoardDestination::Open { title } = &opening.post.destination else {
        return None;
    };
    Some(json!({
        "run_id": board.directory.run_id, "discussion_id": discussion_id,
        "title": title, "post": post_value(board, post),
    }))
}

// Always make progress, even if the first post alone exceeds the page.
fn page(board: &WorkflowBoard, posts: &[&BoardPost]) -> (Vec<Value>, Option<u64>) {
    const PAGE_BYTES: usize = 16 * 1024;
    let mut bytes = 0;
    let mut values = Vec::new();
    for (index, post) in posts.iter().enumerate() {
        let value = post_value(board, post);
        bytes += value.to_string().len();
        if index > 0 && bytes > PAGE_BYTES {
            return (values, Some(posts[index - 1].seq));
        }
        values.push(value);
    }
    (values, None)
}

pub(super) fn read(
    board: &WorkflowBoard,
    reader: Uuid,
    selected: Option<Uuid>,
    after: Option<u64>,
) -> Option<Value> {
    let mut result = json!({
        "run_id": board.directory.run_id, "ended": board.ended,
        "reading_as": member(board, reader).address,
    });
    let mut discussions = HashMap::<Uuid, Vec<&BoardPost>>::new();
    let mut latest = 0;
    for post in &board.posts {
        if let Some(id) = discussion(post) {
            latest = latest.max(post.seq);
            if selected.is_none_or(|wanted| wanted == id) {
                discussions.entry(id).or_default().push(post);
            }
        }
    }
    let mut follows = HashMap::<Uuid, Vec<Uuid>>::new();
    for f in &board.followers {
        follows
            .entry(f.discussion_id)
            .or_default()
            .push(f.member_id);
    }
    let mut listed = Vec::new();
    for (id, mut posts) in discussions {
        posts.sort_unstable_by_key(|post| post.seq);
        let first = posts[0];
        let BoardDestination::Open { title } = &first.post.destination else {
            continue;
        };
        let last = posts.last().expect("discussion with an opening post");
        let start = after.map_or(0, |seq| posts.partition_point(|post| post.seq <= seq));
        if selected.is_none() && start == posts.len() {
            continue;
        }
        let follower_ids = follows.remove(&id).unwrap_or_default();
        let followers: Vec<_> = follower_ids
            .iter()
            .map(|id| member(board, *id).address.as_str())
            .collect();
        let mut item = json!({
            "discussion_id": id, "title": title, "opened_by": member(board, first.author_id).address,
            "opened_at": first.posted_at, "post_count": posts.len(),
            "followers": followers, "following": follower_ids.contains(&reader),
        });
        if selected.is_some() {
            let (values, next) = page(board, &posts[start..]);
            result.as_object_mut()?.append(item.as_object_mut()?);
            result["posts"] = Value::Array(values);
            result["next_after_post_seq"] = json!(next);
            return Some(result);
        }
        item["last_post_seq"] = json!(last.seq);
        item["last_post_at"] = json!(last.posted_at);
        item["last_post_by"] = json!(member(board, last.author_id).address);
        if after.is_some() {
            item["new_post_count"] = json!(posts.len() - start);
        }
        listed.push((last.seq, item));
    }
    if selected.is_some() {
        return None;
    }
    listed.sort_unstable_by_key(|(seq, _)| Reverse(*seq));
    result["latest_post_seq"] = json!(latest);
    result["discussions"] = Value::Array(listed.into_iter().map(|(_, item)| item).collect());
    result["members"] = Value::Array(
        board
            .directory
            .members
            .iter()
            .filter_map(|m| {
                let kind = match m.role {
                    BoardRole::Operator => "person",
                    BoardRole::Workflow => "script",
                    BoardRole::Worker { .. } => "worker",
                    BoardRole::Specialist => return None,
                };
                Some(json!({
                    "address": m.address,
                    "responsibility": m.responsibility,
                    "kind": kind,
                    "available": m.available,
                }))
            })
            .collect(),
    );
    Some(result)
}
