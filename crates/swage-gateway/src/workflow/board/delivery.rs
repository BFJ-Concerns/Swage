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

pub(super) fn prepend(
    board: &WorkflowBoard,
    me: &BoardMember,
    reads: bool,
    takes_part: bool,
    prompt: String,
) -> String {
    let waiting: HashSet<_> = board
        .deliveries
        .iter()
        .filter(|d| d.member_id == me.id && matches!(d.delivery, BoardDeliveryState::Waiting))
        .map(|d| d.post_id)
        .collect();
    if waiting.is_empty() {
        return prompt;
    }
    let members: HashMap<_, _> = board.directory.members.iter().map(|m| (m.id, m)).collect();
    let mut titles = HashMap::new();
    let mut discussions: Vec<IncomingDiscussion<'_>> = Vec::new();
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
        if !waiting.contains(&post.id) {
            continue;
        }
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
    let delivery = IncomingPosts {
        run_id: board.directory.run_id,
        address: &me.address,
        reads,
        takes_part,
        discussions,
    };
    format!("{}\n\n{prompt}", delivery.text())
}
