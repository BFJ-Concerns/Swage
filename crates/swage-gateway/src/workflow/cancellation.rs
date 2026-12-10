//! Cancelling a run.
//!
//! A cancellation is claimed in the record before it takes effect, so a
//! cancellation and a wake that race settle one way. It settles the entries
//! it caught in flight and writes the run's terminal records.

use axum::extract::State;
use swage_protocol::client::workflow::{WorkflowRun, WorkflowRunEnding};
use swage_storage::{NewAuditEvent, Storage};
use uuid::Uuid;

use super::budget::record_terminal_budget_from_journal;
use super::ending::{
    CANCELLED_JOURNAL_SETTLEMENT, cut_short_termination, cut_short_worker_metadata,
    interrupt_cut_short_worker_rounds, refine_ending, retained_placements,
    terminal_account_from_journal,
};
use super::held_worker::close_open_held_workers;
use super::internal;
use super::run_projection::{budget_wire, run_wire};

use crate::error::{ApiError, Json, Path};
use crate::state::AppState;
use crate::websocket::ServerEvent;

#[cfg(test)]
use super::staged_pauses::{
    PAUSE_BEFORE_CANCELLATION_CLAIM, workflow_cleanup_test_hook, workflow_pause_test_hook,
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
        close_open_held_workers(state.storage.as_ref(), id).await;
        let journal = state
            .storage
            .list_workflow_journal(id)
            .await
            .map_err(internal)?;
        let ending = refine_ending(WorkflowRunEnding::Cancelled, &journal);
        let journal_error =
            matches!(ending, WorkflowRunEnding::Cancelled).then_some(CANCELLED_JOURNAL_SETTLEMENT);
        let cut_short = cut_short_termination(&ending);
        let journal_termination = cut_short
            .clone()
            .map(|termination| serde_json::to_value(termination).expect("termination serialises"));
        let mut account =
            terminal_account_from_journal(&journal, ending, cut_short).map_err(internal)?;
        if matches!(account.ending, WorkflowRunEnding::Cancelled) {
            account.cancellation = Some(cancellation.clone());
        }
        let placements = retained_placements(&account);
        let claim = state.worktree_host.retain(id, &placements).await;
        #[cfg(test)]
        workflow_cleanup_test_hook::pause_at(
            id,
            workflow_cleanup_test_hook::Point::ParkedCancellationRetained,
        )
        .await;
        let account = serde_json::to_value(account).expect("terminal account serialises to JSON");
        let mut journal_metadata = std::collections::HashMap::new();
        if journal_error.is_some() {
            for entry in journal.iter().filter(|entry| entry.status == "started") {
                if let Some(metadata) =
                    cut_short_worker_metadata(state.storage.as_ref(), entry).await
                {
                    journal_metadata.insert(entry.id, metadata);
                }
            }
        }
        let claimed = state
            .storage
            .try_cancel_parked_workflow_run(
                id,
                account,
                journal_error,
                journal_termination,
                journal_metadata,
            )
            .await
            .map_err(internal)?;
        if !claimed {
            if let Some(claim) = claim {
                state.worktree_host.withdraw(id, claim).await;
            }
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
        record_cancellation_request(state.storage.as_ref(), id, &cancellation).await?;
        if placements.is_empty() {
            state.worktree_host.release(id).await;
        }
        if journal_error.is_some() {
            interrupt_cut_short_worker_rounds(state.storage.as_ref(), id, &journal).await;
        }
        let budget = budget_wire(&run.budget);
        if let Err(problem) = record_terminal_budget_from_journal(state, id, &budget).await {
            tracing::warn!(%id, %problem, "could not record terminal budget audit entry");
        }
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
