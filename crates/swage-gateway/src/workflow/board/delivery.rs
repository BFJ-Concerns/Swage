//! Plan only a still-waiting worker delivery. A busy worker may pick it
//! up through its inbox. Reconsider what remains on turn settlement and
//! recovery. Only a recorded model request can turn waiting into sent.

use swage_protocol::client::workflow::board::{AddressedTurns, BoardDeliveryReason};

pub enum WorkerAvailability {
    Busy,
    Idle,
    Gone,
}

pub enum WorkerDelivery {
    Wait,
    /// Signal the script once for this worker's waiting batch. Its normal
    /// held-worker send still owns serialisation, limits and approvals.
    Due,
    Missed,
}

impl WorkerAvailability {
    pub fn delivery(self, reason: BoardDeliveryReason, policy: AddressedTurns) -> WorkerDelivery {
        let addressed = matches!(
            reason,
            BoardDeliveryReason::Mention
                | BoardDeliveryReason::Direct
                | BoardDeliveryReason::Question
        );
        match self {
            Self::Gone => WorkerDelivery::Missed,
            Self::Idle if addressed && policy == AddressedTurns::WhenIdle => WorkerDelivery::Due,
            Self::Idle | Self::Busy => WorkerDelivery::Wait,
        }
    }
}

use super::super::incoming_posts::{IncomingDiscussion, IncomingPost, IncomingPosts, PostBody};
use std::collections::{HashMap, HashSet};
use swage_protocol::client::workflow::board::{
    BoardDeliveryState, BoardDestination, BoardMember, BoardRole, WorkflowBoard,
};
use uuid::Uuid;

#[derive(Default)]
pub(crate) struct WorkerPosts {
    pub waiting: Option<String>,
    pub earlier: HashMap<Uuid, String>,
}

pub(super) fn worker_posts(
    board: &WorkflowBoard,
    me: &BoardMember,
    earlier: &HashMap<Uuid, swage_storage::BoardPrefix>,
    reads: bool,
    takes_part: bool,
) -> WorkerPosts {
    let waiting: HashSet<_> = board
        .deliveries
        .iter()
        .filter(|d| d.member_id == me.id && matches!(d.delivery, BoardDeliveryState::Waiting))
        .map(|d| d.post_id)
        .collect();
    if waiting.is_empty() && earlier.is_empty() {
        return WorkerPosts::default();
    }
    let members: HashMap<_, _> = board.directory.members.iter().map(|m| (m.id, m)).collect();
    let mut titles = HashMap::new();
    // None is the new task. A later full read through a tool leaves the
    // original task's excerpt in place, with the read in its tool round.
    let mut batches: HashMap<Option<Uuid>, Vec<IncomingDiscussion<'_>>> = HashMap::new();
    // Keep room for the task. A busy board still gives the worker a link
    // to every update, including those whose text did not fit.
    let mut room = 16_384usize;
    for post in &board.posts {
        let discussion_id = match &post.post.destination {
            BoardDestination::Open { title } => {
                titles.insert(post.id, title.as_str());
                post.id
            }
            BoardDestination::Discussion { discussion_id } => *discussion_id,
            BoardDestination::Direct => continue,
        };
        let (turn, prefix) = if waiting.contains(&post.id) {
            (None, None)
        } else if let Some(prefix) = earlier.get(&post.id) {
            (Some(prefix.turn_id), Some(prefix))
        } else {
            continue;
        };
        let discussions = batches.entry(turn).or_default();
        if discussions
            .last()
            .is_none_or(|d| d.discussion_id != discussion_id)
        {
            discussions.push(IncomingDiscussion {
                discussion_id,
                title: titles[&discussion_id],
                enrolled: discussion_id == post.id,
                posts: vec![],
            });
        }
        let author = members[&post.author_id];
        let body = match prefix {
            None => {
                let text = &post.post.body;
                let chars = text.chars().count();
                let body = if chars <= room {
                    PostBody::Whole(text)
                } else if room == 0 {
                    PostBody::Withheld { chars }
                } else {
                    let end = text.char_indices().nth(room).expect("more than room").0;
                    PostBody::Beginning {
                        shown: &text[..end],
                        of_chars: chars,
                    }
                };
                room = room.saturating_sub(chars);
                body
            }
            Some(prefix) => {
                let chars = post.post.body.chars().count();
                if prefix.whole {
                    PostBody::Whole(&post.post.body)
                } else if prefix.shown_body.is_empty() {
                    PostBody::Withheld { chars }
                } else {
                    PostBody::Beginning {
                        shown: &prefix.shown_body,
                        of_chars: chars.max(prefix.shown_body.chars().count()),
                    }
                }
            }
        };
        discussions
            .last_mut()
            .expect("discussion")
            .posts
            .push(IncomingPost {
                post_id: post.id,
                seq: post.seq,
                author: &author.address,
                responsibility: &author.responsibility,
                sent_by: if matches!(author.role, BoardRole::Operator) {
                    post.source.agent_display_name.as_deref()
                } else {
                    None
                },
                posted_at: post.posted_at,
                reply_to: post.post.reply_to,
                body,
            });
    }
    let mut posts = WorkerPosts::default();
    for (turn, discussions) in batches {
        let delivery = IncomingPosts {
            run_id: board.directory.run_id,
            address: &me.address,
            reads: turn.is_none() && reads,
            takes_part: turn.is_none() && takes_part,
            discussions,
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
