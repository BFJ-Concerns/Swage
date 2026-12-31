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
use swage_core::{ChatMessage, ContentPart, Role};
pub use swage_storage::request_input::{InputOffer, InputOrigin, InputReceipt, ReceivedBy};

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
                .with_delivered(matches!(
                    origin,
                    InputOrigin::Board { .. } | InputOrigin::Delegation { .. }
                ));
        Self { origin, message }
    }

    pub fn origin(&self) -> &InputOrigin {
        &self.origin
    }

    pub fn message(&self) -> &ChatMessage {
        &self.message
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
    /// admitted parts and source timestamp when offering an item again.
    async fn pending(
        &self,
        execution: &TurnExecutionContext,
        round: usize,
        messages: &[ChatMessage],
    ) -> Result<Vec<Arrival>, AgentError>;

    /// Save these candidates against their source rows before dispatch.
    /// Either call can be cancelled. Neither consumes anything. Join offers
    /// to [`swage_storage::request_input::answered_requests`] as snapshots
    /// and round outcomes are stored. Settle only the matching items with
    /// their [`InputReceipt`]. All others stay pending.
    async fn offered(&self, offers: Vec<InputOffer>) -> Result<(), AgentError>;

    /// Where a translator owns the wire format and cannot prove inclusion,
    /// a sent request can establish the hand-off to this provider only.
    fn unconfirmed_by(&self) -> Option<&str> {
        None
    }
}

/// A still-pending offer may already be in the context the loop kept.
pub(crate) fn append(messages: &mut Vec<ChatMessage>, arrivals: &[Arrival]) {
    for arrival in arrivals {
        if !messages.iter().any(|m| m.id() == arrival.message.id()) {
            messages.push(arrival.message.clone());
        }
    }
}

/// A step can drop, rewrite or reorder messages. Preserve the actual order
/// and require the whole item, including its id, parts and delivery mark.
pub(crate) fn offers(
    execution: &TurnExecutionContext,
    round: usize,
    messages: &[ChatMessage],
    arrivals: Vec<Arrival>,
) -> Vec<InputOffer> {
    let mut offers: Vec<_> = arrivals
        .into_iter()
        .filter_map(|arrival| {
            let position = messages.iter().position(|m| m == arrival.message())?;
            Some(arrival.offer(execution, round, position))
        })
        .collect();
    offers.sort_by_key(|offer| offer.position);
    offers
}
