//! Cancelling a run.
//!
//! A running run is stopped through its engine generation, whose supervisor
//! writes the ending. A run with no engine, parked or interrupted, is ended
//! in its record by a claim on the state it was read in, so a cancellation
//! and a wake that race settle one way. Either way the ending settles the
//! entries it caught in flight and writes the run's terminal records.

use axum::extract::State;
use swage_protocol::client::workflow::WorkflowRun;
use swage_storage::{NewAuditEvent, Storage};
use uuid::Uuid;

use super::ending::{WorkflowRunOutcome, finalise_workflow_run};
use super::engine_supervision::announce_ending;
use super::internal;
use super::run_projection::{budget_wire, run_wire};

use crate::config_change::RouteCaller;
use crate::error::{ApiError, Json, Path};
use crate::state::AppState;

#[cfg(test)]
use super::staged_pauses::{
    PAUSE_AFTER_PARKED_CANCELLATION, PAUSE_BEFORE_CANCELLATION_CLAIM, workflow_pause_test_hook,
    workflow_test_hook,
};

/// The cancellation recorded for run `run_id`, if a Stop that ends it as
/// cancelled was accepted.
pub(super) async fn recorded_cancellation(
    storage: &dyn Storage,
    run_id: Uuid,
) -> Result<
    Option<swage_protocol::client::workflow::WorkflowRunCancellation>,
    swage_core::StorageError,
> {
    recorded_request(storage, run_id, "cancellation_requested").await
}

/// The Stop recorded for run `run_id` while its work drained after its
/// script returned, if one was accepted.
pub(super) async fn recorded_drain_stop(
    storage: &dyn Storage,
    run_id: Uuid,
) -> Result<
    Option<swage_protocol::client::workflow::WorkflowRunCancellation>,
    swage_core::StorageError,
> {
    recorded_request(storage, run_id, DRAIN_STOP_REQUESTED).await
}

const DRAIN_STOP_REQUESTED: &str = "drain_stop_requested";

async fn recorded_request(
    storage: &dyn Storage,
    run_id: Uuid,
    event_kind: &str,
) -> Result<
    Option<swage_protocol::client::workflow::WorkflowRunCancellation>,
    swage_core::StorageError,
> {
    let events = storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            entity_kind: Some("workflow_run".into()),
            entity_id: Some(run_id.to_string()),
            event_kind: Some(event_kind.into()),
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

/// The record of a Stop asked of run `id`. `dispatched_from` is the
/// conversation whose work started the run
/// ([`super::dispatching_session`]), which the record is found from.
pub(super) fn cancellation_request_event(
    id: Uuid,
    dispatched_from: Option<Uuid>,
    cancellation: &swage_protocol::client::workflow::WorkflowRunCancellation,
) -> NewAuditEvent {
    let mut metadata = serde_json::to_value(cancellation).expect("cancellation serialises");
    // An agent's Stop is found from its conversation as its other acts are.
    if let (Some(agent_id), Some(session_id)) = (&cancellation.actor, cancellation.session_id) {
        swage_storage::ActingAgent {
            agent_id: agent_id.clone(),
            session_id,
            turn_id: None,
        }
        .name_in(&mut metadata);
    }
    if let Some(session_id) = dispatched_from {
        swage_storage::name_acted_on(session_id, &mut metadata);
    }
    NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id: None,
        entity_kind: "workflow_run".into(),
        entity_id: id.to_string(),
        event_kind: "cancellation_requested".into(),
        summary: format!("Workflow cancellation requested ({})", cancellation.source),
        metadata,
    }
}

/// A Stop that reached a run after its script had returned or thrown: it
/// halts the work still draining and leaves the ending the script's own, so
/// it is recorded apart from a cancellation request. Where the gateway is
/// gone before that ending is on record anywhere, the run ends as cancelled
/// by this Stop: taking it up again would start its unfinished work again.
pub(super) fn drain_stop_event(
    id: Uuid,
    dispatched_from: Option<Uuid>,
    cancellation: &swage_protocol::client::workflow::WorkflowRunCancellation,
) -> NewAuditEvent {
    NewAuditEvent {
        event_kind: DRAIN_STOP_REQUESTED.into(),
        summary: format!(
            "Workflow Stop requested while its work drained ({})",
            cancellation.source
        ),
        ..cancellation_request_event(id, dispatched_from, cancellation)
    }
}

pub(super) async fn record_cancellation_request(
    storage: &dyn Storage,
    id: Uuid,
    dispatched_from: Option<Uuid>,
    cancellation: &swage_protocol::client::workflow::WorkflowRunCancellation,
) -> Result<(), ApiError> {
    storage
        .create_audit_event(cancellation_request_event(
            id,
            dispatched_from,
            cancellation,
        ))
        .await
        .map_err(internal)?;
    Ok(())
}

pub async fn cancel_run(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
) -> Result<Json<WorkflowRun>, ApiError> {
    let (source, actor) = match caller.agent() {
        Some(agent) => ("agent request", Some(agent.agent_id.to_string())),
        None => ("API request", None),
    };
    let cancellation = swage_protocol::client::workflow::WorkflowRunCancellation {
        source: source.into(),
        session_id: caller.session_id(),
        actor,
        requested_at: chrono::Utc::now(),
    };
    let mut run = cancel_workflow_run(&state, id, cancellation).await?;
    super::run_projection::for_run_reader(&state, &caller, std::slice::from_mut(&mut run)).await;
    Ok(Json(run))
}

/// How many times a Stop reads a run again that is recorded as running with
/// no engine generation installed, before it reports the conflict.
const CANCELLATION_ATTEMPTS: usize = 20;

/// The pause between those reads while a run is between generations.
const CANCELLATION_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(25);

/// Cancel run `id` for `cancellation`'s requester: a running run through its
/// engine, a parked or interrupted one in its record so the waker never
/// relaunches it. A run already ended is returned as it stands.
///
/// The cancellation runs apart from its caller: a caller that goes away
/// cannot leave a run with its ending written and its workers' provider
/// rounds still open, or a worktree claim kept for an ending never written.
pub(crate) async fn cancel_workflow_run(
    state: &AppState,
    id: Uuid,
    cancellation: swage_protocol::client::workflow::WorkflowRunCancellation,
) -> Result<WorkflowRun, ApiError> {
    let state = state.clone();
    tokio::spawn(async move { cancel_detached(&state, id, cancellation).await })
        .await
        .map_err(internal)?
}

async fn cancel_detached(
    state: &AppState,
    id: Uuid,
    cancellation: swage_protocol::client::workflow::WorkflowRunCancellation,
) -> Result<WorkflowRun, ApiError> {
    for attempt in 0..CANCELLATION_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(CANCELLATION_RETRY_INTERVAL).await;
        }
        let run = state
            .storage
            .get_workflow_run(id)
            .await
            .map_err(internal)?
            .ok_or_else(|| ApiError::not_found("workflow run", id))?;
        if crate::tool::workflow_run_status::is_terminal_run_state(&run.state) {
            return run_wire(run);
        }
        let dispatched_from = super::dispatching_session(state, &run)
            .await
            .map_err(internal)?;
        let expected_state = match run.state.as_str() {
            "parked" => Some("parked"),
            "interrupted" => Some("interrupted"),
            _ => None,
        };
        match expected_state {
            Some(expected_state) => {
                #[cfg(test)]
                workflow_test_hook::pause_once(id).await;
                #[cfg(test)]
                workflow_pause_test_hook::pause(PAUSE_BEFORE_CANCELLATION_CLAIM, id).await;
                match cancel_without_engine(state, &run, expected_state, &cancellation, true)
                    .await?
                {
                    Some(cancelled) => return Ok(cancelled),
                    // The run was woken or resumed first. This Stop was not
                    // accepted, and says so; the resumed run is not stopped
                    // behind its caller's back.
                    None => {
                        return Err(ApiError::conflict(format!(
                            "workflow run {id} is no longer {expected_state}; not cancelling"
                        )));
                    }
                }
            }
            None => {
                let active = state.active_workflow_runs.lock().await;
                if let Some(generation) = active.get(&id) {
                    // A generation already stopping takes no second request.
                    if !generation.is_stopped() {
                        let event = if generation.result_taken() {
                            drain_stop_event(id, dispatched_from, &cancellation)
                        } else {
                            cancellation_request_event(id, dispatched_from, &cancellation)
                        };
                        state
                            .storage
                            .create_audit_event(event)
                            .await
                            .map_err(internal)?;
                        let asked_by = asking_conversation(&cancellation);
                        generation.request_stop(cancellation, true);
                        drop(active);
                        crate::resumption::stop_what_follows(state, id, asked_by).await;
                    }
                    #[cfg(test)]
                    workflow_test_hook::pause_once(id).await;
                    return run_wire(run);
                }
                // Recorded as running with no generation installed: one is
                // being launched, or the last has just parked or ended.
                // Read the run again.
            }
        }
    }
    Err(ApiError::conflict(format!(
        "workflow run {id} has no active execution to cancel"
    )))
}

/// The conversation of the agent that asked for a run to be stopped. Its own
/// turn goes on, even where it took up what the run asked for.
fn asking_conversation(
    cancellation: &swage_protocol::client::workflow::WorkflowRunCancellation,
) -> Option<Uuid> {
    cancellation.actor.as_ref().and(cancellation.session_id)
}

/// End a run that has no engine — parked, or interrupted and not yet
/// resumed — as cancelled, in its record. The ending, its account, its last
/// budget reading and, where `record_request` is set, the request that ended
/// it are written together or not at all. Returns `None` when the run had
/// moved on from `expected_state` and nothing was written.
pub(super) async fn cancel_without_engine(
    state: &AppState,
    run: &swage_storage::WorkflowRunRecord,
    expected_state: &'static str,
    cancellation: &swage_protocol::client::workflow::WorkflowRunCancellation,
    record_request: bool,
) -> Result<Option<WorkflowRun>, ApiError> {
    let dispatched_from = super::dispatching_session(state, run)
        .await
        .map_err(internal)?;
    let outcome = WorkflowRunOutcome {
        expected_state,
        state: "cancelled",
        output: None,
        handover: None,
        error: None,
        cancellation: Some(cancellation.clone()),
        events: if record_request {
            vec![cancellation_request_event(
                run.id,
                dispatched_from,
                cancellation,
            )]
        } else {
            Vec::new()
        },
    };
    let ended = end_without_engine(state, run, outcome).await?;
    #[cfg(test)]
    if ended.is_some() {
        workflow_pause_test_hook::pause(PAUSE_AFTER_PARKED_CANCELLATION, run.id).await;
    }
    if let Some(ended) = &ended {
        super::child_run::stop_children(state, ended.id).await;
        announce_ending(state, ended.id).await;
        crate::resumption::stop_what_follows(state, ended.id, asking_conversation(cancellation))
            .await;
    }
    Ok(ended)
}

/// Write `outcome` as the ending of a run that has no engine, claimed on
/// `outcome.expected_state`. Returns the ended run, or `None` when the run
/// had moved on and nothing was written. The caller announces the ending.
pub(super) async fn end_without_engine(
    state: &AppState,
    run: &swage_storage::WorkflowRunRecord,
    outcome: WorkflowRunOutcome,
) -> Result<Option<WorkflowRun>, ApiError> {
    let id = run.id;
    let completed = outcome.state == "completed";
    let written = swage_storage::WorkflowRunRecord {
        state: outcome.state.into(),
        final_output: outcome.output.clone(),
        handover: outcome.handover.clone(),
        error_message: outcome.error.clone(),
        wake_at: None,
        timer_wake_at: None,
        ..run.clone()
    };
    let claimed = Box::pin(finalise_workflow_run(
        state,
        id,
        &budget_wire(&run.budget),
        outcome,
    ))
    .await
    .map_err(internal)?;
    let read = state.storage.get_workflow_run(id).await;
    if !claimed {
        let ended = read
            .map_err(internal)?
            .ok_or_else(|| ApiError::not_found("workflow run", id))?;
        // A completed run may already have swept while the stale claim was
        // present. Repeating its owner cleanup after withdrawing the claim
        // is idempotent; a running generation performs the cleanup itself
        // after it records completion.
        if ended.state == "completed" {
            state.worktree_host.cleanup_owner(id).await;
        }
        return Ok(None);
    }
    if completed {
        state.worktree_host.cleanup_owner(id).await;
    }
    // The ending is written, so the caller has one to tell of whether or not
    // the run can be read back: what this function was given then stands in.
    let ended = match read {
        Ok(Some(ended)) => ended,
        unread => {
            if let Err(error) = unread {
                tracing::warn!(run_id = %id, %error, "could not read back a workflow run that has ended");
            }
            swage_storage::WorkflowRunRecord {
                completed_at: Some(chrono::Utc::now()),
                ..written
            }
        }
    };
    run_wire(ended).map(Some)
}

#[cfg(test)]
mod tests;
