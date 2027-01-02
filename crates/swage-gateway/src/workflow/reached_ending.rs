//! An ending a run reached but could not write.
//!
//! The supervisor tries a failed ending again until it is written. Should
//! the gateway stop first, the outcome would otherwise live only in memory
//! and the next start would replay the script, which can reach a different
//! ending. Record an `ending_reached` audit event when the ending fails
//! to write, or before a script limit stops outstanding work. A later start
//! can then write that ending without replaying the script.
//!
//! A script that returned while calls it did not wait for are still at work
//! has an output but no ending yet. Record a `script_returned` event then. A
//! later start runs the script again to finish those calls, starts nothing
//! for its specialists and keeps the recorded output.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use swage_core::StorageError;
use swage_protocol::client::workflow::WorkflowRunCancellation;
use swage_storage::{
    AuditEvent, AuditEventFilter, NewAuditEvent, Storage, WORKFLOW_SCRIPT_RETURNED_EVENT,
};
use uuid::Uuid;

use super::ending::WorkflowRunOutcome;

const ENDING_REACHED: &str = "ending_reached";

/// The record that run `run_id`'s script returned `output`, its JSON as the
/// engine gave it, with calls still at work.
pub(super) fn script_return_event(run_id: Uuid, output: &str) -> NewAuditEvent {
    NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id: None,
        entity_kind: "workflow_run".into(),
        entity_id: run_id.to_string(),
        event_kind: WORKFLOW_SCRIPT_RETURNED_EVENT.into(),
        summary: "Workflow script returned with calls still at work".into(),
        metadata: serde_json::json!({ "output": output }),
    }
}

/// What run `run_id`'s script returned, as its JSON, and when, where the run
/// went on from there.
pub(super) async fn recorded_script_return(
    storage: &dyn Storage,
    run_id: Uuid,
) -> Result<Option<(String, DateTime<Utc>)>, StorageError> {
    let Some(event) = last_event(storage, run_id, WORKFLOW_SCRIPT_RETURNED_EVENT).await? else {
        return Ok(None);
    };
    event.metadata["output"]
        .as_str()
        .map(|output| Some((output.to_owned(), event.created_at)))
        .ok_or_else(|| StorageError::QueryFailed("a script's return has no output".into()))
}

async fn last_event(
    storage: &dyn Storage,
    run_id: Uuid,
    kind: &str,
) -> Result<Option<AuditEvent>, StorageError> {
    Ok(storage
        .list_audit_events_filtered(AuditEventFilter {
            entity_kind: Some("workflow_run".into()),
            entity_id: Some(run_id.to_string()),
            event_kind: Some(kind.into()),
            limit: 1,
            ..Default::default()
        })
        .await?
        .into_iter()
        .next())
}

/// The outcome the engine settled, as recorded.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct ReachedEnding {
    state: String,
    /// A script that returned `null` has an output, unlike one that failed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    output: Option<Value>,
    handover: Option<Value>,
    error: Option<String>,
    cancellation: Option<WorkflowRunCancellation>,
    /// The audit events that were to be written with the ending.
    events: Vec<ReachedEvent>,
}

fn present<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(value).map(Some)
}

#[derive(Clone, Serialize, Deserialize)]
struct ReachedEvent {
    event_kind: String,
    summary: String,
    metadata: Value,
}

/// The record of `outcome`, reached by run `run_id` and not yet written.
pub(super) fn reached_ending_event(run_id: Uuid, outcome: &WorkflowRunOutcome) -> NewAuditEvent {
    let reached = ReachedEnding {
        state: outcome.state.into(),
        output: outcome.output.clone(),
        handover: outcome.handover.clone(),
        error: outcome.error.clone(),
        cancellation: outcome.cancellation.clone(),
        events: outcome
            .events
            .iter()
            .map(|event| ReachedEvent {
                event_kind: event.event_kind.clone(),
                summary: event.summary.clone(),
                metadata: event.metadata.clone(),
            })
            .collect(),
    };
    NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id: None,
        entity_kind: "workflow_run".into(),
        entity_id: run_id.to_string(),
        event_kind: ENDING_REACHED.into(),
        summary: format!(
            "Workflow run reached its ending ({}) before it could be written",
            outcome.state
        ),
        metadata: serde_json::to_value(reached).expect("a reached ending serialises"),
    }
}

/// The ending run `run_id` reached and has not written, with when it was
/// recorded.
pub(super) async fn recorded_reached_ending(
    storage: &dyn Storage,
    run_id: Uuid,
) -> Result<Option<(ReachedEnding, DateTime<Utc>)>, StorageError> {
    last_event(storage, run_id, ENDING_REACHED)
        .await?
        .map(|event| {
            serde_json::from_value(event.metadata)
                .map(|reached| (reached, event.created_at))
                .map_err(|error| StorageError::QueryFailed(error.to_string()))
        })
        .transpose()
}

impl ReachedEnding {
    /// The outcome to write for a run found in `expected_state`.
    pub(super) fn into_outcome(
        self,
        run_id: Uuid,
        expected_state: &'static str,
    ) -> Result<WorkflowRunOutcome, StorageError> {
        let state = match self.state.as_str() {
            "completed" => "completed",
            "failed" => "failed",
            "cancelled" => "cancelled",
            other => {
                return Err(StorageError::QueryFailed(format!(
                    "a reached ending names no terminal state: {other}"
                )));
            }
        };
        Ok(WorkflowRunOutcome {
            expected_state,
            state,
            output: self.output,
            handover: self.handover,
            error: self.error,
            cancellation: self.cancellation,
            events: self
                .events
                .into_iter()
                .map(|event| NewAuditEvent {
                    id: Uuid::new_v4().to_string(),
                    session_id: None,
                    entity_kind: "workflow_run".into(),
                    entity_id: run_id.to_string(),
                    event_kind: event.event_kind,
                    summary: event.summary,
                    metadata: event.metadata,
                })
                .collect(),
        })
    }
}
