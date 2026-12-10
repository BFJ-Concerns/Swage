//! Cancelling a run.
//!
//! A cancellation is claimed in the record before it takes effect, so a
//! cancellation and a wake that race settle one way. It settles the entries
//! it caught in flight and writes the run's terminal records.

use axum::extract::State;
use swage_protocol::client::workflow::WorkflowRun;
use swage_storage::{NewAuditEvent, Storage};
use uuid::Uuid;

use super::ending::{WorkflowRunOutcome, finalise_workflow_run};
use super::internal;
use super::run_projection::{budget_wire, run_wire};

use crate::error::{ApiError, Json, Path};
use crate::state::AppState;
use crate::websocket::ServerEvent;

#[cfg(test)]
use super::staged_pauses::{
    PAUSE_AFTER_PARKED_CANCELLATION, PAUSE_BEFORE_CANCELLATION_CLAIM, workflow_pause_test_hook,
    workflow_test_hook,
};

pub(super) async fn recorded_cancellation(
    storage: &dyn Storage,
    run_id: Uuid,
) -> Result<
    Option<swage_protocol::client::workflow::WorkflowRunCancellation>,
    swage_core::StorageError,
> {
    let events = storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            entity_kind: Some("workflow_run".into()),
            entity_id: Some(run_id.to_string()),
            event_kind: Some("cancellation_requested".into()),
            limit: 1,
            ..Default::default()
        })
        .await?;
    events
        .into_iter()
        .next()
        .map(|event| {
            serde_json::from_value(event.metadata)
                .map_err(|error| swage_core::StorageError::QueryFailed(error.to_string()))
        })
        .transpose()
}

async fn record_cancellation_request(
    storage: &dyn Storage,
    id: Uuid,
    cancellation: &swage_protocol::client::workflow::WorkflowRunCancellation,
) -> Result<(), ApiError> {
    storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: None,
            entity_kind: "workflow_run".into(),
            entity_id: id.to_string(),
            event_kind: "cancellation_requested".into(),
            summary: format!("Workflow cancellation requested ({})", cancellation.source),
            metadata: serde_json::to_value(cancellation).expect("cancellation serialises"),
        })
        .await
        .map_err(internal)?;
    Ok(())
}

pub async fn cancel_run(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<WorkflowRun>, ApiError> {
    let cancellation = swage_protocol::client::workflow::WorkflowRunCancellation {
        source: "API request".into(),
        session_id: None,
        actor: None,
        requested_at: chrono::Utc::now(),
    };
    cancel_workflow_run(&state, id, cancellation)
        .await
        .map(Json)
}

/// Cancel run `id` for `cancellation`'s requester: a running run through its
/// engine, a parked one in its record so the waker never relaunches it. A
/// run already ended is returned as it stands.
pub(crate) async fn cancel_workflow_run(
    state: &AppState,
    id: Uuid,
    cancellation: swage_protocol::client::workflow::WorkflowRunCancellation,
) -> Result<WorkflowRun, ApiError> {
    let run = state
        .storage
        .get_workflow_run(id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("workflow run", id))?;
    if crate::tool::workflow_run_status::is_terminal_run_state(&run.state) {
        return run_wire(run);
    }
    if run.state == "interrupted" {
        return Err(ApiError::conflict(
            "interrupted workflow runs must resume before cancellation".into(),
        ));
    }
    if run.state != "parked" {
        let active = state.active_workflow_runs.lock().await;
        let token = active
            .get(&id)
            .filter(|token| !token.is_cancelled())
            .ok_or_else(|| {
                ApiError::conflict(format!(
                    "workflow run {id} has no active execution to cancel"
                ))
            })?;
        record_cancellation_request(state.storage.as_ref(), id, &cancellation).await?;
        token.cancel();
    }
    #[cfg(test)]
    workflow_test_hook::pause_once(id).await;
    // A parked run has no engine to signal: cancel it in the record so the
    // waker never relaunches it.
    if run.state == "parked" {
        #[cfg(test)]
        workflow_pause_test_hook::pause(PAUSE_BEFORE_CANCELLATION_CLAIM, id).await;
        let claimed = finalise_workflow_run(
            state,
            id,
            &budget_wire(&run.budget),
            WorkflowRunOutcome {
                expected_state: "parked",
                state: "cancelled",
                output: None,
                handover: None,
                error: None,
                cancellation: Some(cancellation.clone()),
            },
        )
        .await
        .map_err(internal)?;
        if !claimed {
            let run = state
                .storage
                .get_workflow_run(id)
                .await
                .map_err(internal)?
                .ok_or_else(|| ApiError::not_found("workflow run", id))?;
            // A completed run may already have swept while the stale claim
            // was present. Repeating its owner cleanup after withdrawing the
            // claim is idempotent; a running generation performs the cleanup
            // itself after it records completion.
            if run.state == "completed" {
                state.worktree_host.cleanup_owner(id).await;
            }
            return Err(ApiError::conflict(format!(
                "workflow run {id} is no longer parked; not cancelling"
            )));
        }
        #[cfg(test)]
        workflow_pause_test_hook::pause(PAUSE_AFTER_PARKED_CANCELLATION, id).await;
        record_cancellation_request(state.storage.as_ref(), id, &cancellation).await?;
        // The parked cancellation claim also closed its open holds atomically.
        let cancelled = state
            .storage
            .get_workflow_run(id)
            .await
            .map_err(internal)?
            .ok_or_else(|| ApiError::not_found("workflow run", id))?;
        let cancelled = run_wire(cancelled)?;
        // The run is terminal now, as a running run is once its engine
        // stops: announce it the same way.
        let _ = state.broadcast.send(ServerEvent::WorkflowRunCompleted {
            event: swage_protocol::client::workflow::WorkflowRunCompletedEvent {
                run: cancelled.clone(),
            },
        });
        return Ok(cancelled);
    }
    run_wire(run)
}

#[cfg(test)]
mod tests;
