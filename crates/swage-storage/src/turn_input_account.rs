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
    /// The queue settings needed to put an input back before admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueuedInputSettings>,
    /// Skills the input named, activated once admission lets it through.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_names: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QueuedInputSettings {
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub own_turn: bool,
    pub requested_model: Option<String>,
    pub turn_options: Option<crate::model::QueuedTurnOptions>,
    /// See [`QueuedTurnInput::limits_handed_on`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits_handed_on: Option<serde_json::Value>,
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
            queue: Some(QueuedInputSettings {
                created_at: input.created_at,
                own_turn: input.own_turn,
                requested_model: input.requested_model.clone(),
                turn_options: input.turn_options.clone(),
                limits_handed_on: input.limits_handed_on.clone(),
            }),
            skill_names: input.skill_names.clone(),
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
    /// Returned to the queue when Stop cut off admission.
    Requeued,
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
