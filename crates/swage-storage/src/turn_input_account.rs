//! Attribution held from queue claim through admission, including after a veto
//! removes the transcript row. The source carries no message content.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::model::{MessageOrigin, QueuedTurnInput};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QueuedInputSource {
    pub queued_id: Uuid,
    pub client_id: Option<Uuid>,
    pub origin: MessageOrigin,
    pub attended: bool,
    pub delivery_targets: Vec<serde_json::Value>,
    pub channel_message_ids: Vec<Uuid>,
    pub schedule_run_id: Option<Uuid>,
}

impl From<&QueuedTurnInput> for QueuedInputSource {
    fn from(input: &QueuedTurnInput) -> Self {
        Self {
            queued_id: input.id,
            client_id: input.client_id,
            origin: input.origin,
            attended: input.attended,
            delivery_targets: input.delivery_targets.clone(),
            channel_message_ids: input.channel_message_ids.clone(),
            schedule_run_id: input.schedule_run_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum InputOutcome {
    AwaitingAdmission,
    Admitted,
    /// Never entered the turn's history: admission refused or vetoed it, or
    /// the turn ended before admission decided.
    Refused,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnInputAccount {
    /// The id announced when the queued row became a transcript message.
    pub message_id: Uuid,
    pub source: QueuedInputSource,
    /// A final refusal can belong to the draining turn itself.
    pub turn_id: Uuid,
    pub outcome: InputOutcome,
}
