//! Put together what a worker is sent: as its turn opens, the posts still
//! waiting for it and those an earlier turn opened with, as it carried them;
//! and one by one, those that join a turn under way.
//! Only a recorded model request can turn waiting into sent. Whether an
//! idle worker is due a turn is decided with the write that leaves it mail.

use std::collections::{HashMap, HashSet};

use swage_protocol::client::workflow::board::{
    BoardDelivery, BoardDeliveryReason, BoardDeliveryState, BoardDestination, BoardMember,
    BoardPost, BoardRole, WorkflowBoard,
};
use swage_storage::BoardOffer;
use swage_storage::request_input::{InputOffer, InputOrigin};
use uuid::Uuid;

use super::super::incoming_posts::{
    ArrivingPost, BoardTools, IncomingPost, IncomingPosts, IncomingThread, PostBody, Thread,
};

#[derive(Default)]
pub(crate) struct WorkerPosts {
    pub waiting: Option<String>,
    /// Each post in `waiting`, with what is shown of its own words.
    shown: Vec<(InputOrigin, String)>,
    pub earlier: HashMap<Uuid, String>,
}

impl WorkerPosts {
    /// That a turn opens with these. Its own number is 0: what opens a turn
    /// goes with every request it makes.
    pub fn take_offers(&mut self, turn_id: Uuid) -> Vec<BoardOffer> {
        std::mem::take(&mut self.shown)
            .into_iter()
            .enumerate()
            .map(|(position, (origin, shown_body))| BoardOffer {
                offer: InputOffer {
                    turn_id,
                    round: 0,
                    position,
                    origin,
                },
                shown_body,
            })
            .collect()
    }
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

/// What was shown of a post when it was carried, shown again.
fn as_carried<'a>(post: &'a BoardPost, carried: &'a swage_storage::BoardCarried) -> PostBody<'a> {
    let chars = post.post.body.chars().count();
    if carried.whole {
        PostBody::Whole(&post.post.body)
    } else if carried.changed {
        PostBody::Changed(&carried.shown_body)
    } else if carried.shown_body.is_empty() {
        PostBody::Withheld { chars }
    } else {
        PostBody::Beginning {
            shown: &carried.shown_body,
            of_chars: chars.max(carried.shown_body.chars().count()),
        }
    }
}

/// One worker's side of a board.
pub(super) struct Mailbox<'a> {
    board: &'a WorkflowBoard,
    me: &'a BoardMember,
    mine: HashMap<Uuid, &'a BoardDelivery>,
    members: HashMap<Uuid, &'a BoardMember>,
    titles: HashMap<Uuid, &'a str>,
}

impl<'a> Mailbox<'a> {
    pub(super) fn of(board: &'a WorkflowBoard, member_id: Uuid) -> Option<Self> {
        Some(Self {
            me: board.directory.members.iter().find(|m| m.id == member_id)?,
            mine: board
                .deliveries
                .iter()
                .filter(|d| d.member_id == member_id)
                .map(|d| (d.post_id, d))
                .collect(),
            members: board.directory.members.iter().map(|m| (m.id, m)).collect(),
            titles: board
                .posts
                .iter()
                .filter_map(|post| match &post.post.destination {
                    BoardDestination::Open { title } => Some((post.id, title.as_str())),
                    _ => None,
                })
                .collect(),
            board,
        })
    }

    /// In the order they were made.
    pub(super) fn waiting(&self) -> impl Iterator<Item = &'a BoardPost> {
        self.board.posts.iter().filter(|post| {
            self.mine
                .get(&post.id)
                .is_some_and(|d| matches!(d.delivery, BoardDeliveryState::Waiting { .. }))
        })
    }

    pub(super) fn discussion_of(post: &BoardPost) -> Option<Uuid> {
        match &post.post.destination {
            BoardDestination::Open { .. } => Some(post.id),
            BoardDestination::Discussion { discussion_id } => Some(*discussion_id),
            BoardDestination::Direct => None,
        }
    }

    fn thread(&self, post: &'a BoardPost) -> Thread<'a> {
        match Self::discussion_of(post) {
            Some(discussion_id) => Thread::Discussion {
                discussion_id,
                title: self.titles[&discussion_id],
                enrolled: discussion_id == post.id
                    && self.mine[&post.id].reason == BoardDeliveryReason::Following,
            },
            None => Thread::Private,
        }
    }

    fn incoming(&self, post: &'a BoardPost, body: PostBody<'a>) -> IncomingPost<'a> {
        let author = self.members[&post.author_id];
        let mine = self.mine[&post.id];
        IncomingPost {
            post_id: post.id,
            seq: post.seq,
            author: &author.address,
            responsibility: &author.responsibility,
            author_role: &author.role,
            sent_by: if matches!(author.role, BoardRole::Operator) {
                post.source.agent_display_name.as_deref()
            } else {
                None
            },
            posted_at: post.posted_at,
            reason: mine.reason,
            answer_post_id: mine.answer_post_id,
            may_have_arrived: matches!(
                mine.delivery,
                BoardDeliveryState::Waiting {
                    may_have_arrived: true
                }
            ),
            reply_to: post.post.reply_to,
            answers: post.post.answers,
            body,
        }
    }

    /// `tools` are those of the turn it joins now, or `None` for a turn that
    /// is over.
    fn joining(
        &self,
        post: &'a BoardPost,
        body: PostBody<'a>,
        tools: Option<BoardTools>,
    ) -> String {
        ArrivingPost {
            run_id: self.board.directory.run_id,
            address: &self.me.address,
            tools,
            thread: self.thread(post),
            post: self.incoming(post, body),
        }
        .text()
    }

    /// The posts of `joining` as they go into a turn under way, each with
    /// what is shown of its own words.
    pub(super) fn arriving(
        &self,
        joining: &HashSet<Uuid>,
        tools: BoardTools,
    ) -> Vec<(&'a BoardPost, String, &'a str)> {
        let shares = shares(self.board, joining, &self.mine);
        self.waiting()
            .filter(|post| joining.contains(&post.id))
            .map(|post| {
                let body = fitted(&post.post.body, shares[&post.id]);
                let shown = body.shown();
                (post, self.joining(post, body, Some(tools)), shown)
            })
            .collect()
    }

    /// A transcript shows the excerpt the worker got, without the directions
    /// surrounding it or any of the rest of a private exchange.
    pub(super) fn transcript(
        &self,
        post: &BoardPost,
        carried: &swage_storage::BoardCarried,
    ) -> swage_protocol::client::conversation::MessagePart {
        let author = self.members[&post.author_id];
        let mut name = author.address.clone();
        if matches!(author.role, BoardRole::Operator)
            && let Some(agent) = &post.source.agent_display_name
        {
            name.push_str(&format!(" via {agent}"));
        }
        swage_protocol::client::conversation::MessagePart::BoardPost {
            run_id: self.board.directory.run_id,
            post_id: post.id,
            author: name,
            text: carried.shown_body.clone(),
            private: Self::discussion_of(post).is_none(),
            partial: !carried.whole && !carried.changed,
            changed: carried.changed,
            unconfirmed: carried.unconfirmed,
        }
    }

    /// A post that joined an earlier turn, as that turn was sent it.
    pub(super) fn joined_before(
        &self,
        post_id: Uuid,
        carried: &swage_storage::BoardCarried,
    ) -> Option<(&'a BoardPost, String)> {
        let post = self.board.posts.iter().find(|post| post.id == post_id)?;
        self.mine.get(&post_id)?;
        Some((post, self.joining(post, as_carried(post, carried), None)))
    }
}

pub(super) fn worker_posts(
    mailbox: &Mailbox<'_>,
    earlier: &HashMap<Uuid, swage_storage::BoardCarried>,
    tools: BoardTools,
) -> WorkerPosts {
    let waiting: HashSet<_> = mailbox.waiting().map(|post| post.id).collect();
    if waiting.is_empty() && earlier.is_empty() {
        return WorkerPosts::default();
    }
    let shares = shares(mailbox.board, &waiting, &mailbox.mine);
    // None is the new task. A later full read through a tool leaves the
    // original task's excerpt in place, with the read in its tool round.
    let mut batches: HashMap<Option<Uuid>, Vec<IncomingThread<'_>>> = HashMap::new();
    let mut posts = WorkerPosts::default();
    let run_id = mailbox.board.directory.run_id;
    for post in &mailbox.board.posts {
        // A busy board still gives the worker a link to every update,
        // including those whose text did not fit.
        let (turn, body) = if waiting.contains(&post.id) {
            let body = fitted(&post.post.body, shares[&post.id]);
            let origin = super::arrivals::origin(run_id, mailbox.me.id, post);
            posts.shown.push((origin, body.shown().to_owned()));
            (None, body)
        } else if let Some(carried) = earlier.get(&post.id).filter(|carried| !carried.joined) {
            (Some(carried.turn_id), as_carried(post, carried))
        } else {
            continue;
        };
        let thread = mailbox.thread(post);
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
        threads
            .last_mut()
            .expect("thread")
            .posts
            .push(mailbox.incoming(post, body));
    }
    for (turn, threads) in batches {
        let delivery = IncomingPosts {
            run_id,
            address: &mailbox.me.address,
            reads: tools.reads,
            takes_part: tools.takes_part,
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
