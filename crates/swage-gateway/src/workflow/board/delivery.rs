//! Put together what a worker is sent as its turn opens: the posts still
//! waiting for it, and those an earlier turn carried, as it carried them.
//! Only a recorded model request can turn waiting into sent. Whether an
//! idle worker is due a turn is decided with the write that leaves it mail.

use std::collections::{HashMap, HashSet};

use swage_protocol::client::workflow::board::{
    BoardDelivery, BoardDeliveryReason, BoardDeliveryState, BoardDestination, BoardMember,
    BoardPost, BoardRole, WorkflowBoard,
};
use uuid::Uuid;

use super::super::incoming_posts::{IncomingPost, IncomingPosts, IncomingThread, PostBody, Thread};

#[derive(Default)]
pub(crate) struct WorkerPosts {
    pub waiting: Option<String>,
    pub earlier: HashMap<Uuid, String>,
}

/// How many characters of each waiting post there is room for. Room is kept
/// for the task, and what was sent to this worker by name comes before what
/// it follows, so that a busy discussion cannot crowd out a question.
fn shares(
    board: &WorkflowBoard,
    waiting: &HashSet<Uuid>,
    mine: &HashMap<Uuid, &BoardDelivery>,
) -> HashMap<Uuid, usize> {
    let mut room = 16_384usize;
    let followed = |post: &&BoardPost| mine[&post.id].reason == BoardDeliveryReason::Following;
    let mut posts: Vec<_> = board
        .posts
        .iter()
        .filter(|post| waiting.contains(&post.id))
        .collect();
    posts.sort_by_key(followed);
    posts
        .into_iter()
        .map(|post| {
            let share = room;
            room = room.saturating_sub(post.post.body.chars().count());
            (post.id, share)
        })
        .collect()
}

fn fitted(text: &str, room: usize) -> PostBody<'_> {
    let chars = text.chars().count();
    if chars <= room {
        PostBody::Whole(text)
    } else if room == 0 {
        PostBody::Withheld { chars }
    } else {
        let end = text.char_indices().nth(room).expect("more than room").0;
        PostBody::Beginning {
            shown: &text[..end],
            of_chars: chars,
        }
    }
}

pub(super) fn worker_posts(
    board: &WorkflowBoard,
    me: &BoardMember,
    earlier: &HashMap<Uuid, swage_storage::BoardPrefix>,
    reads: bool,
    takes_part: bool,
) -> WorkerPosts {
    let mine: HashMap<_, _> = board
        .deliveries
        .iter()
        .filter(|d| d.member_id == me.id)
        .map(|d| (d.post_id, d))
        .collect();
    let waiting: HashSet<_> = mine
        .values()
        .filter(|d| matches!(d.delivery, BoardDeliveryState::Waiting))
        .map(|d| d.post_id)
        .collect();
    if waiting.is_empty() && earlier.is_empty() {
        return WorkerPosts::default();
    }
    let shares = shares(board, &waiting, &mine);
    let members: HashMap<_, _> = board.directory.members.iter().map(|m| (m.id, m)).collect();
    let mut titles = HashMap::new();
    // None is the new task. A later full read through a tool leaves the
    // original task's excerpt in place, with the read in its tool round.
    let mut batches: HashMap<Option<Uuid>, Vec<IncomingThread<'_>>> = HashMap::new();
    for post in &board.posts {
        if let BoardDestination::Open { title } = &post.post.destination {
            titles.insert(post.id, title.as_str());
        }
        // A busy board still gives the worker a link to every update,
        // including those whose text did not fit.
        let (turn, body) = if waiting.contains(&post.id) {
            (None, fitted(&post.post.body, shares[&post.id]))
        } else if let Some(prefix) = earlier.get(&post.id) {
            let chars = post.post.body.chars().count();
            let body = if prefix.whole {
                PostBody::Whole(&post.post.body)
            } else if prefix.shown_body.is_empty() {
                PostBody::Withheld { chars }
            } else {
                PostBody::Beginning {
                    shown: &prefix.shown_body,
                    of_chars: chars.max(prefix.shown_body.chars().count()),
                }
            };
            (Some(prefix.turn_id), body)
        } else {
            continue;
        };
        let reason = mine[&post.id].reason;
        let thread = match &post.post.destination {
            BoardDestination::Open { title } => Thread::Discussion {
                discussion_id: post.id,
                title,
                enrolled: reason == BoardDeliveryReason::Following,
            },
            BoardDestination::Discussion { discussion_id } => Thread::Discussion {
                discussion_id: *discussion_id,
                title: titles[discussion_id],
                enrolled: false,
            },
            BoardDestination::Direct => Thread::Private,
        };
        let threads = batches.entry(turn).or_default();
        if threads
            .last()
            .is_none_or(|last| last.thread.discussion_id() != thread.discussion_id())
        {
            threads.push(IncomingThread {
                thread,
                posts: vec![],
            });
        }
        let author = members[&post.author_id];
        threads
            .last_mut()
            .expect("thread")
            .posts
            .push(IncomingPost {
                post_id: post.id,
                seq: post.seq,
                author: &author.address,
                responsibility: &author.responsibility,
                by_specialist: matches!(author.role, BoardRole::Specialist),
                sent_by: if matches!(author.role, BoardRole::Operator) {
                    post.source.agent_display_name.as_deref()
                } else {
                    None
                },
                posted_at: post.posted_at,
                reason,
                reply_to: post.post.reply_to,
                answers: post.post.answers,
                findings_chars: post.findings_chars,
                body,
            });
    }
    let mut posts = WorkerPosts::default();
    for (turn, threads) in batches {
        let delivery = IncomingPosts {
            run_id: board.directory.run_id,
            address: &me.address,
            reads,
            takes_part,
            replayed: turn.is_some(),
            threads,
        };
        let prefix = format!("{}\n\n", delivery.text());
        if let Some(turn) = turn {
            posts.earlier.insert(turn, prefix);
        } else {
            posts.waiting = Some(prefix);
        }
    }
    posts
}
