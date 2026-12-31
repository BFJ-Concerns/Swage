//! Project what one member may see of a board from one snapshot. The
//! snapshot already leaves out private messages between other members.
//! Looking never takes a delivery. Only a post read whole, in a request the
//! model answered, counts as having reached a worker.

use std::{cmp::Reverse, collections::HashMap};

use serde_json::{Value, json};
use swage_protocol::client::workflow::board::{
    BoardDelivery, BoardDeliveryReason, BoardDeliveryState, BoardDestination, BoardDirectory,
    BoardMember, BoardPost, BoardRole, BoardTarget, WorkflowBoard,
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
    listed(&board.directory, id)
}

fn listed(directory: &BoardDirectory, id: Uuid) -> &BoardMember {
    directory
        .members
        .iter()
        .find(|m| m.id == id)
        .expect("board member")
}

/// What became of a post for each member it went to, and of the work it asks
/// each specialist for.
pub(super) fn recipients<'a>(
    directory: &BoardDirectory,
    deliveries: impl IntoIterator<Item = &'a BoardDelivery>,
) -> Vec<Value> {
    deliveries
        .into_iter()
        .map(|d| {
            let member = listed(directory, d.member_id);
            let mut value = json!({"address": member.address});
            if d.reason == BoardDeliveryReason::Specialist {
                let status = match &d.delivery {
                    _ if d.answer_post_id.is_some() => "answered",
                    BoardDeliveryState::Working { .. } => "working",
                    BoardDeliveryState::Missed { reason } => {
                        value["failed_because"] = json!(reason);
                        "failed"
                    }
                    _ => "waiting",
                };
                value["status"] = json!(status);
                value["answer_post_id"] = json!(d.answer_post_id);
                return value;
            }
            let status = match &d.delivery {
                BoardDeliveryState::Waiting | BoardDeliveryState::Working { .. } => "waiting",
                BoardDeliveryState::Inbox { .. } => "in_inbox",
                BoardDeliveryState::Sent {
                    turn_failed: true, ..
                } => "turn_failed",
                BoardDeliveryState::Sent {
                    notice_only: true, ..
                } => "sent_in_part",
                BoardDeliveryState::Sent { .. } => "sent",
                BoardDeliveryState::Missed { reason } => {
                    value["missed_because"] = json!(reason);
                    "missed"
                }
            };
            value["status"] = json!(status);
            if d.reason == BoardDeliveryReason::Question {
                value["needs_answer"] = json!(true);
                value["answer_post_id"] = json!(d.answer_post_id);
                if d.answer_post_id.is_none() && member.cannot_post {
                    value["cannot_answer"] = json!(true);
                }
            }
            value
        })
        .collect()
}

fn post_value(board: &WorkflowBoard, reader: Uuid, post: &BoardPost) -> Value {
    let author = member(board, post.author_id);
    let mut value = json!({
        "post_id": post.id, "seq": post.seq, "author": author.address,
        "posted_at": post.posted_at, "body": post.post.body,
    });
    if let Some(reply) = post.post.reply_to {
        value["reply_to"] = json!(reply);
    }
    if let Some(question) = post.post.answers {
        value["answers"] = json!(question);
    }
    if let Some(chars) = post.findings_chars {
        value["findings_chars"] = json!(chars);
    }
    let (mut mentions, mut asks, mut work) = (vec![], vec![], vec![]);
    for target in &post.post.addressed {
        match target {
            BoardTarget::Mention { member_id } => mentions.push(&member(board, *member_id).address),
            BoardTarget::Question { member_id } => asks.push(&member(board, *member_id).address),
            // Everyone sees how the work stands, so that nobody has to ask
            // for it a second time.
            BoardTarget::Specialist { member_id, task } => {
                let asked = board.deliveries.iter().filter(|d| {
                    d.post_id == post.id
                        && d.member_id == *member_id
                        && d.reason == BoardDeliveryReason::Specialist
                });
                for mut request in recipients(&board.directory, asked) {
                    request["task"] = json!(task);
                    work.push(request);
                }
            }
        }
    }
    if discussion(post).is_none() {
        value["to"] = json!(mentions.iter().chain(&asks).next());
        value["needs_answer"] = json!(!asks.is_empty());
    } else {
        if !mentions.is_empty() {
            value["mentions"] = json!(mentions);
        }
        if !asks.is_empty() {
            value["asks_members"] = json!(asks);
        }
    }
    if !work.is_empty() {
        value["requests_work"] = json!(work);
    }
    if post.author_id == reader {
        value["recipients"] = json!(recipients(
            &board.directory,
            board.deliveries.iter().filter(|d| d.post_id == post.id),
        ));
    }
    if matches!(author.role, BoardRole::Operator)
        && let Some(name) = &post.source.agent_display_name
    {
        value["sent_by"] = json!(name);
    }
    value
}

fn title(board: &WorkflowBoard, discussion_id: Uuid) -> Option<&str> {
    let opening = board.posts.iter().find(|p| p.id == discussion_id)?;
    match &opening.post.destination {
        BoardDestination::Open { title } => Some(title),
        _ => None,
    }
}

/// One post of a discussion, or one private message.
pub(super) fn post(
    board: &WorkflowBoard,
    reader: Uuid,
    id: Uuid,
    within: Option<Uuid>,
) -> Option<Value> {
    let post = board.posts.iter().find(|p| p.id == id)?;
    let discussion_id = discussion(post);
    if within.is_some() && within != discussion_id {
        return None;
    }
    let mut result = json!({
        "run_id": board.directory.run_id, "post": post_value(board, reader, post),
    });
    if let Some(discussion_id) = discussion_id {
        result["discussion_id"] = json!(discussion_id);
        result["title"] = json!(title(board, discussion_id)?);
    }
    Some(result)
}

/// A question as it stands in a list: enough to tell it from the others, and
/// the id that reads it whole.
fn question(board: &WorkflowBoard, post: &BoardPost) -> Value {
    const BEGINS_CHARS: usize = 200;
    let mut value = json!({
        "post_id": post.id, "seq": post.seq,
        "author": member(board, post.author_id).address, "posted_at": post.posted_at,
        "begins": post.post.body.chars().take(BEGINS_CHARS).collect::<String>(),
        "private": discussion(post).is_none(),
    });
    if let Some(discussion_id) = discussion(post) {
        value["discussion_id"] = json!(discussion_id);
        value["title"] = json!(title(board, discussion_id));
    }
    value
}

/// What passes to and from the reader: the questions it owes an answer to, those it asked
/// and the work it asked specialists for, with what became of each, and its private messages in both directions.
pub(super) fn messages(board: &WorkflowBoard, reader: Uuid, after: Option<u64>) -> Value {
    // A specialist is never the reader, so it owes nobody anything here.
    let expects_answer = |d: &BoardDelivery| {
        matches!(
            d.reason,
            BoardDeliveryReason::Question | BoardDeliveryReason::Specialist
        )
    };
    let questions = |of: &dyn Fn(&BoardDelivery) -> bool| {
        board
            .posts
            .iter()
            .filter(|post| {
                board
                    .deliveries
                    .iter()
                    .any(|d| d.post_id == post.id && expects_answer(d) && of(d))
            })
            .collect::<Vec<_>>()
    };
    let to_answer: Vec<_> = questions(&|d| d.member_id == reader && d.answer_post_id.is_none())
        .into_iter()
        .map(|post| question(board, post))
        .collect();
    let asked: Vec<_> = questions(&|_| true)
        .into_iter()
        .filter(|post| post.author_id == reader)
        .map(|post| {
            let mut value = question(board, post);
            value["recipients"] = json!(recipients(
                &board.directory,
                board
                    .deliveries
                    .iter()
                    .filter(|d| d.post_id == post.id && expects_answer(d)),
            ));
            value
        })
        .collect();
    let private: Vec<_> = board
        .posts
        .iter()
        .filter(|post| discussion(post).is_none() && after.is_none_or(|seq| post.seq > seq))
        .collect();
    let (posts, next) = page(board, reader, &private);
    json!({
        "run_id": board.directory.run_id, "ended": board.ended,
        "reading_as": member(board, reader).address,
        "to_answer": to_answer, "asked": asked,
        "posts": posts, "next_after_post_seq": next,
    })
}

// Always make progress, even if the first post alone exceeds the page.
fn page(board: &WorkflowBoard, reader: Uuid, posts: &[&BoardPost]) -> (Vec<Value>, Option<u64>) {
    const PAGE_BYTES: usize = 16 * 1024;
    let mut bytes = 0;
    let mut values = Vec::new();
    for (index, post) in posts.iter().enumerate() {
        let value = post_value(board, reader, post);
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
            let (values, next) = page(board, reader, &posts[start..]);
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
            .map(|m| {
                let kind = match m.role {
                    BoardRole::Operator => "person",
                    BoardRole::Workflow => "script",
                    BoardRole::Worker { .. } => "worker",
                    BoardRole::Specialist => "specialist",
                };
                let mut listed = json!({
                    "address": m.address,
                    "responsibility": m.responsibility,
                    "kind": kind,
                    "available": m.available,
                });
                if m.cannot_post {
                    listed["cannot_post"] = json!(true);
                }
                listed
            })
            .collect(),
    );
    Some(result)
}
