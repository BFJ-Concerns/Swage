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
use swage_core::{ChatMessage, ContentPart, GatewayError};
use swage_protocol::client::conversation::MessagePart;
use swage_protocol::client::workflow::board::{BoardDirectory, BoardPost, BoardRole};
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

pub(super) async fn mark_who_is_at_work(state: &AppState, directory: &mut BoardDirectory) {
    let sessions: Vec<_> = state.workers_at_work.all().values().copied().collect();
    for session in sessions {
        match state.storage.board_worker(session).await {
            Ok(Some((run, worker))) if run == directory.run_id => {
                for member in &mut directory.members {
                    member.at_work |= matches!(
                        member.role,
                        BoardRole::Worker { worker_id } if worker_id == worker
                    );
                }
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(run_id = %directory.run_id, %error, "cannot read who is at work");
            }
        }
    }
}

pub(crate) struct Arrivals {
    state: AppState,
    run_id: Uuid,
    // Set by the first ask. A program that takes nothing while it works is
    // never asked for.
    turn: OnceLock<Uuid>,
    tools: BoardTools,
    // What this turn has been given, or had already, by post. One is never
    // given twice, though its row waits until the request is on record and
    // the text may since have been summarised away.
    given: Mutex<HashMap<Uuid, Option<Given>>>,
}

struct Given {
    arrival: Arrival,
    shown: String,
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
        }
    }

    /// What the worker read for itself in this turn. An installed program
    /// keeps its own conversation, so its reads are in no message here.
    async fn reads(&self, turn_id: Uuid) -> Result<Value, AgentError> {
        let calls = self.state.storage.list_tool_calls_by_turn(turn_id).await?;
        Ok(calls
            .into_iter()
            .filter(|call| call.tool == WORKFLOW_INSPECT)
            .filter_map(|call| call.result)
            .map(|result| json!({"type": "tool_result", "content": result}))
            .collect())
    }
}

impl Drop for Arrivals {
    fn drop(&mut self) {
        if let Some(turn) = self.turn.get() {
            self.state.workers_at_work.all().remove(turn);
        }
    }
}

fn carried_in(board_run: Uuid, post: &BoardPost, sent: &Value) -> bool {
    let (run, id) = (board_run.to_string(), post.id.to_string());
    let discussion = Mailbox::discussion_of(post).map(|id| id.to_string());
    board_evidence::Post {
        run: &run,
        discussion: discussion.as_deref(),
        id: &id,
        seq: post.seq,
        body: &post.post.body,
    }
    .carried(sent)
    .is_any()
}

fn arrival(run_id: Uuid, member_id: Uuid, post: &BoardPost, text: String) -> Arrival {
    Arrival::new(
        InputOrigin::Board {
            run_id,
            post_id: post.id,
            member_id,
            author_id: post.author_id,
            source: post.source.clone(),
        },
        post.posted_at,
        vec![ContentPart::Text { text }],
    )
}

#[async_trait::async_trait]
impl RequestInputs for Arrivals {
    async fn pending(
        &self,
        execution: &TurnExecutionContext,
        _round: usize,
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
        let fresh: Vec<_> = mailbox
            .waiting()
            .filter(|post| !given.contains_key(&post.id))
            .collect();
        if !fresh.is_empty() {
            let sent = json!([messages, self.reads(execution.turn_id).await?]);
            let mut joining = HashSet::new();
            for post in fresh {
                if carried_in(run_id, post, &sent) {
                    given.insert(post.id, None);
                } else {
                    joining.insert(post.id);
                }
            }
            for (post, text, shown) in mailbox.arriving(&joining, self.tools) {
                given.insert(
                    post.id,
                    Some(Given {
                        arrival: arrival(run_id, member_id, post, text),
                        shown: shown.to_owned(),
                    }),
                );
            }
            // Those that join now are in no message yet.
            return Ok(mailbox
                .waiting()
                .filter_map(|post| {
                    let given = given.get(&post.id)?.as_ref()?;
                    (joining.contains(&post.id) || messages.contains(given.arrival.message()))
                        .then(|| given.arrival.clone())
                })
                .collect());
        }
        // Offered again while the conversation still holds it, since only
        // the request that was answered proves which one carried it.
        Ok(mailbox
            .waiting()
            .filter_map(|post| given.get(&post.id)?.as_ref())
            .filter(|given| messages.contains(given.arrival.message()))
            .map(|given| given.arrival.clone())
            .collect())
    }

    async fn offered(&self, offers: Vec<InputOffer>) -> Result<(), AgentError> {
        let given = self.given.lock().await;
        let offers = offers
            .into_iter()
            .filter_map(|offer| {
                let given = given.get(&offer.origin.message_id())?.as_ref()?;
                Some(BoardOffer {
                    offer,
                    shown_body: given.shown.clone(),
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
