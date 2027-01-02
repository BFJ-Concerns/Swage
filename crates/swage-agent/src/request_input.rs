//! Material arriving while a turn is running. The embedder binds its
//! sources through [`AgentBuilder::request_inputs`](crate::AgentBuilder::request_inputs).
//! The loop asks once per request, after the previous tool round is whole
//! and before any [`ModelCallSteps`](crate::ModelCallSteps). Retries within
//! that request share its offers.
//!
//! A program driving its own loop uses [`HostedTurn::request_inputs`](crate::HostedTurn::request_inputs)
//! at a same-turn input opportunity. Bind the program's live turn to
//! [`TurnExecutionContext`], pass each message separately and correlate by
//! id. A wake or acceptance for later processing proves no receipt. Only
//! the program's evidence of inclusion in a particular request can supply
//! [`ReceivedBy::Program`]. Where the program owns a submitted prompt and
//! cannot report inclusion, record [`ReceivedBy::SentToProgram`] separately
//! so that the queue never submits that prompt twice.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use swage_core::{ChatMessage, ContentPart, Role, board_post};
pub use swage_storage::request_input::{InputOffer, InputOrigin, InputReceipt, ReceivedBy};
use uuid::Uuid;

use crate::{AgentError, context::TurnExecutionContext};

/// One admitted message. Only the source can frame a delivery with its
/// author's words and attribution. Neither source can supply a tool result.
#[derive(Clone)]
pub struct Arrival {
    origin: InputOrigin,
    message: ChatMessage,
}

impl Arrival {
    pub fn new(origin: InputOrigin, created_at: DateTime<Utc>, content: Vec<ContentPart>) -> Self {
        let message =
            ChatMessage::recorded_parts(origin.message_id(), created_at, Role::User, content)
                .with_delivered(matches!(origin, InputOrigin::Board { .. }));
        Self { origin, message }
    }

    pub fn message(&self) -> &ChatMessage {
        &self.message
    }

    /// Whether `message` of a request holds this item. A post names itself in
    /// its own words, so it is known by them where a step has added to the
    /// message or written it anew. The person's words name nothing: only the
    /// whole message, with its id, parts and delivery mark, is theirs.
    fn is_in(&self, message: &ChatMessage) -> bool {
        match &self.origin {
            InputOrigin::Person { .. } => message == &self.message,
            InputOrigin::Board { post_id, .. } => {
                message.role() == Role::User
                    && message.tool_replay().is_none()
                    && message.content().iter().any(|part| {
                        matches!(part, ContentPart::Text { text }
                            if board_post::deliveries(text).iter().any(|(id, _)| id == post_id))
                    })
            }
        }
    }

    pub fn offer(
        self,
        execution: &TurnExecutionContext,
        round: usize,
        position: usize,
    ) -> InputOffer {
        InputOffer {
            turn_id: execution.turn_id,
            round,
            position,
            origin: self.origin,
        }
    }
}

#[async_trait]
pub trait RequestInputs: Send + Sync {
    /// Return promptly, in delivery order, one arrival per source item
    /// addressed to this exact session, thread and turn. Use the source's
    /// sequence within each queue or board. The messages let a source see
    /// what the request already carries, including manual reads. Reuse the
    /// admitted parts and source timestamp when offering an item again. Return
    /// an item until it is received. The caller puts in none that is there
    /// already, and no message of the person's that it has put in before, so
    /// one it never got to put in goes with its next request.
    async fn pending(
        &self,
        execution: &TurnExecutionContext,
        round: usize,
        messages: &[ChatMessage],
    ) -> Result<Vec<Arrival>, AgentError>;

    /// A program that keeps its own conversation has handed its model what
    /// `tool` gave. No message of [`Self::pending`] holds it. Results handed
    /// to a helper the program started are not told of here: the turn's own
    /// model has not got them.
    fn handed_result(&self, _tool: &str, _output: &serde_json::Value) {}

    /// Save these candidates against their source rows before dispatch.
    /// Either call can be cancelled. Neither consumes anything. Join offers
    /// to [`swage_storage::request_input::answered_requests`] as snapshots
    /// and round outcomes are stored. Settle only the matching items with
    /// their [`InputReceipt`]. All others stay pending.
    async fn offered(&self, offers: Vec<InputOffer>) -> Result<(), AgentError>;
}

/// A still-pending offer may already be in the context the loop kept. What
/// the person wrote is put in once: a step or a compaction that has since
/// taken it out of the context is not undone, and `placed` says which have
/// been. A post is put in until the model is known to have had it.
pub(crate) fn append(
    messages: &mut Vec<ChatMessage>,
    arrivals: &[Arrival],
    placed: impl Fn(Uuid) -> bool,
) {
    for arrival in arrivals {
        let taken_out =
            matches!(arrival.origin, InputOrigin::Person { .. }) && placed(arrival.message.id());
        if !taken_out
            && !messages
                .iter()
                .any(|m| m.id() == arrival.message.id() || arrival.is_in(m))
        {
            messages.push(arrival.message.clone());
        }
    }
}

/// A step can drop, rewrite or reorder messages. Preserve the actual order,
/// and offer only what is still there.
pub(crate) fn offers(
    execution: &TurnExecutionContext,
    round: usize,
    messages: &[ChatMessage],
    arrivals: Vec<Arrival>,
) -> Vec<InputOffer> {
    let mut offers: Vec<_> = arrivals
        .into_iter()
        .filter_map(|arrival| {
            let position = messages.iter().position(|m| arrival.is_in(m))?;
            Some(arrival.offer(execution, round, position))
        })
        .collect();
    offers.sort_by_key(|offer| offer.position);
    offers
}
