//! Posts reach a worker at work with its model's next request, by the same
//! way in as a person's correction to a running turn. A post that no
//! request takes stays waiting, and the run's own choice about waking an
//! idle worker applies to it once the turn has ended.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use serde_json::{Value, json};
use swage_agent::AgentError;
use swage_agent::context::TurnExecutionContext;
use swage_agent::request_input::{Arrival, InputOffer, InputOrigin, InputReceipt, RequestInputs};
use swage_core::{ChatMessage, ContentPart, GatewayError, StorageError};
use swage_protocol::client::conversation::MessagePart;
use swage_protocol::client::workflow::board::{
    BoardDirectory, BoardPost, BoardRole, BoardWorkerTurn,
};
use swage_storage::{BoardOffer, Storage, board_evidence};
use tokio::sync::Mutex;
use uuid::Uuid;

use super::delivery::Mailbox;
use super::{BoardTools, member_board};
use crate::state::AppState;
use crate::tool::workflow_definitions::WORKFLOW_INSPECT;
use crate::websocket::ServerEvent;

/// The turns that can be sent posts as they work, with the conversation each
/// is in. It is known only of turns running here, so nothing of it is stored.
#[derive(Default)]
pub(crate) struct WorkersAtWork(std::sync::Mutex<HashMap<Uuid, Uuid>>);

impl WorkersAtWork {
    fn all(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, Uuid>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
}

/// A turn that has yet to ask for posts is not known to take any, so its
/// worker is only said to be busy.
pub(super) async fn mark_who_is_at_work(
    state: &AppState,
    directory: &mut BoardDirectory,
) -> Result<(), StorageError> {
    let busy = state
        .storage
        .board_workers_in_turn(directory.run_id)
        .await?;
    if busy.is_empty() {
        return Ok(());
    }
    let sessions: Vec<_> = state.workers_at_work.all().values().copied().collect();
    let mut taking = HashSet::new();
    for session in sessions {
        if let Some((run, worker)) = state.storage.board_worker(session).await?
            && run == directory.run_id
        {
            taking.insert(worker);
        }
    }
    for member in &mut directory.members {
        if let BoardRole::Worker { worker_id } = member.role
            && busy.contains(&worker_id)
        {
            member.at_work = Some(if taking.contains(&worker_id) {
                BoardWorkerTurn::TakesPosts
            } else {
                BoardWorkerTurn::TakesNone
            });
        }
    }
    Ok(())
}

pub(crate) struct Arrivals {
    state: AppState,
    run_id: Uuid,
    // Set by the first ask. A program that takes nothing while it works is
    // never asked for.
    turn: OnceLock<Uuid>,
    tools: BoardTools,
    given: Mutex<HashMap<Uuid, Given>>,
    // What the worker read for itself where an installed program keeps the
    // conversation.
    read: std::sync::Mutex<Vec<Value>>,
}

/// How a waiting post reaches this turn.
enum Given {
    /// With the turn's task, which has its own record.
    Opening,
    /// Brought to it. It waits until the request is on record, and until then
    /// it is given again each time: whoever makes the request knows whether
    /// the post is in it, and one picked up as a program finished a round is
    /// not.
    Brought {
        arrival: Box<Arrival>,
        shown: String,
    },
    /// The worker read it for itself. Nothing is put in, but every request
    /// has it from then on, and one that is never answered leaves as much
    /// doubt as an offer would. The round is the last one recorded.
    Read { recorded: Option<usize> },
}

impl Arrivals {
    /// For any worker's turn, since its script can open a board, and put the
    /// worker on it, while the turn runs.
    pub(crate) fn new(state: &AppState, run_id: Uuid, tools: BoardTools) -> Self {
        Self {
            state: state.clone(),
            run_id,
            turn: OnceLock::new(),
            tools,
            given: Mutex::default(),
            read: std::sync::Mutex::default(),
        }
    }

    fn read(&self) -> std::sync::MutexGuard<'_, Vec<Value>> {
        self.read.lock().unwrap_or_else(|error| error.into_inner())
    }
}

impl Drop for Arrivals {
    fn drop(&mut self) {
        if let Some(turn) = self.turn.get() {
            self.state.workers_at_work.all().remove(turn);
        }
    }
}

/// How `sent` holds a post already, if it does.
fn held_in(board_run: Uuid, post: &BoardPost, sent: &Value) -> Option<Given> {
    let (run, id) = (board_run.to_string(), post.id.to_string());
    let discussion = Mailbox::discussion_of(post).map(|id| id.to_string());
    let post = board_evidence::Post {
        run: &run,
        discussion: discussion.as_deref(),
        id: &id,
        seq: post.seq,
        body: &post.post.body,
    };
    let carried = post.carried(sent);
    if carried.delivered.is_some() {
        Some(Given::Opening)
    } else {
        carried.whole.then_some(Given::Read { recorded: None })
    }
}

pub(super) fn origin(run_id: Uuid, member_id: Uuid, post: &BoardPost) -> InputOrigin {
    InputOrigin::Board {
        run_id,
        post_id: post.id,
        member_id,
        author_id: post.author_id,
        source: post.source.clone(),
    }
}

fn arrival(run_id: Uuid, member_id: Uuid, post: &BoardPost, text: String) -> Arrival {
    Arrival::new(
        origin(run_id, member_id, post),
        post.posted_at,
        vec![ContentPart::Text { text }],
    )
}

#[async_trait::async_trait]
impl RequestInputs for Arrivals {
    async fn pending(
        &self,
        execution: &TurnExecutionContext,
        round: usize,
        messages: &[ChatMessage],
    ) -> Result<Vec<Arrival>, AgentError> {
        if self.turn.set(execution.turn_id).is_ok() {
            let (turn, session) = (execution.turn_id, execution.session_id);
            self.state.workers_at_work.all().insert(turn, session);
            let run_id = self.run_id;
            let _ = self
                .state
                .broadcast
                .send(ServerEvent::WorkflowRunUpdated { run_id });
        }
        let storage = self.state.storage.as_ref();
        let Some((run_id, member_id)) = storage.board_mail(execution.session_id).await? else {
            return Ok(Vec::new());
        };
        let board = member_board(storage, run_id, member_id).await?;
        let Some(mailbox) = Mailbox::of(&board, member_id) else {
            return Ok(Vec::new());
        };
        let mut given = self.given.lock().await;
        let reads = self.read().clone();
        if !reads.is_empty() {
            let reads = Value::Array(reads.clone());
            for post in mailbox.waiting() {
                if matches!(given.get(&post.id), Some(Given::Brought { .. }))
                    && let Some(held) = held_in(run_id, post, &reads)
                {
                    given.insert(post.id, held);
                }
            }
        }
        let fresh: Vec<_> = mailbox
            .waiting()
            .filter(|post| !given.contains_key(&post.id))
            .collect();
        if !fresh.is_empty() {
            let sent = json!([messages, reads]);
            let mut joining = HashSet::new();
            for post in fresh {
                if let Some(held) = held_in(run_id, post, &sent) {
                    given.insert(post.id, held);
                } else {
                    joining.insert(post.id);
                }
            }
            for (post, text, shown) in mailbox.arriving(&joining, self.tools) {
                given.insert(
                    post.id,
                    Given::Brought {
                        arrival: Box::new(arrival(run_id, member_id, post, text)),
                        shown: shown.to_owned(),
                    },
                );
            }
        }
        let read: Vec<_> = mailbox
            .waiting()
            .filter(|post| {
                matches!(given.get(&post.id),
                    Some(Given::Read { recorded }) if *recorded != Some(round))
            })
            .collect();
        if !read.is_empty() {
            let offers = read.iter().map(|post| BoardOffer {
                offer: InputOffer {
                    turn_id: execution.turn_id,
                    round,
                    // It has no place of its own: it is in a tool's result.
                    position: 0,
                    origin: origin(run_id, member_id, post),
                },
                shown_body: post.post.body.clone(),
            });
            storage.offer_board_posts(offers.collect()).await?;
            for post in read {
                let recorded = Some(round);
                given.insert(post.id, Given::Read { recorded });
            }
        }
        // Offered again with every request, since only the one that was
        // answered proves which of them carried it.
        Ok(mailbox
            .waiting()
            .filter_map(|post| match given.get(&post.id)? {
                Given::Brought { arrival, .. } => Some(arrival.as_ref().clone()),
                Given::Opening | Given::Read { .. } => None,
            })
            .collect())
    }

    fn handed_result(&self, tool: &str, output: &Value) {
        if tool == WORKFLOW_INSPECT {
            self.read()
                .push(json!({"type": "tool_result", "content": output}));
        }
    }

    async fn offered(&self, offers: Vec<InputOffer>) -> Result<(), AgentError> {
        let given = self.given.lock().await;
        let offers = offers
            .into_iter()
            .filter_map(|offer| {
                let Given::Brought { shown, .. } = given.get(&offer.origin.message_id())? else {
                    return None;
                };
                Some(BoardOffer {
                    offer,
                    shown_body: shown.clone(),
                })
            })
            .collect();
        self.state.storage.offer_board_posts(offers).await?;
        Ok(())
    }
}

pub(crate) struct JoinedPost {
    pub receipt: InputReceipt,
    pub message: ChatMessage,
    pub transcript: MessagePart,
}

/// The posts that joined `turns` while they ran, each with the receipt that
/// says where, for rebuilding what those turns were sent.
pub(crate) async fn joined_posts(
    storage: &dyn Storage,
    turns: &[Uuid],
) -> Result<Vec<JoinedPost>, GatewayError> {
    let mut by_member: HashMap<_, Vec<_>> = HashMap::new();
    for receipt in storage.steering_receipts(turns).await? {
        if let InputOrigin::Board {
            run_id, member_id, ..
        } = receipt.offer.origin
        {
            by_member
                .entry((run_id, member_id))
                .or_default()
                .push(receipt);
        }
    }
    let mut joined = Vec::new();
    for ((run_id, member_id), receipts) in by_member {
        let board = member_board(storage, run_id, member_id).await?;
        let carried = storage.board_carried(run_id, member_id).await?;
        let Some(mailbox) = Mailbox::of(&board, member_id) else {
            continue;
        };
        for receipt in receipts {
            let post_id = receipt.offer.origin.message_id();
            let Some(carried) = carried.get(&post_id) else {
                continue;
            };
            let Some((post, text)) = mailbox.joined_before(post_id, carried) else {
                continue;
            };
            let message = arrival(run_id, member_id, post, text).message().clone();
            let transcript = mailbox.transcript(post, carried);
            joined.push(JoinedPost {
                receipt,
                message,
                transcript,
            });
        }
    }
    Ok(joined)
}
