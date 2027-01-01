//! A run as its readers see it.
//!
//! The run record's wire form, the detail of one run with its journal,
//! holds and metrics, and the list of a topic's runs.

use axum::extract::{Query, State};
use serde_json::Value;
use swage_protocol::client::workflow::{
    WorkflowBudget, WorkflowRun, WorkflowRunDetailResponse, WorkflowRunHandover,
    WorkflowRunHoldState, WorkflowRunInterruption, WorkflowRunListQuery, WorkflowRunListResponse,
    WorkflowRunModelBindings, WorkflowRunStanding, WorkflowRunState, WorkflowRunTerminalAccount,
};
use swage_storage::WorkflowRunRecord;
use uuid::Uuid;

use super::hold::run_hold_projections;
use super::internal;
use super::journal::journal_with_live_workers;
use super::private_replies::{RunReader, keep_from_runs};

use crate::config_change::RouteCaller;
use crate::error::{ApiError, Json, Path};
use crate::state::AppState;

#[cfg(test)]
use super::staged_pauses::workflow_test_hook;

pub(super) fn run_state(state: &str) -> Result<WorkflowRunState, ApiError> {
    match state {
        "running" => Ok(WorkflowRunState::Running),
        "completed" => Ok(WorkflowRunState::Completed),
        "failed" => Ok(WorkflowRunState::Failed),
        "cancelled" => Ok(WorkflowRunState::Cancelled),
        "interrupted" => Ok(WorkflowRunState::Interrupted),
        "parked" => Ok(WorkflowRunState::Parked),
        other => Err(internal(format!("unknown workflow run state: {other}"))),
    }
}

pub(super) fn budget_wire(value: &Value) -> WorkflowBudget {
    serde_json::from_value(value.clone()).unwrap_or_default()
}

pub(super) fn run_wire(record: WorkflowRunRecord) -> Result<WorkflowRun, ApiError> {
    let script_name = match (record.script_name, record.source.as_deref()) {
        (Some(name), _) => Some(name),
        (None, Some(source)) => swage_workflow::script_meta(source).map_err(internal)?.name,
        (None, None) => None,
    };
    Ok(WorkflowRun {
        dispatching_session_id: record.dispatching_session_id,
        wake_at: record.wake_at,
        id: record.id,
        topic_id: record.topic_id,
        script_id: record.script_id,
        script_name,
        script_version: record.script_version,
        carrying_skill: record.carrying_skill,
        task: record.task,
        source: record.source,
        source_hash: record.source_hash,
        state: run_state(&record.state)?,
        args: record.args,
        models: WorkflowRunModelBindings {
            roles: record.models.roles,
            role_families: record.models.role_families,
            inherited: record.models.inherited,
            catalogue_topic_id: record.models.catalogue_scope.as_ref().map(|scope| scope.topic_id),
            catalogue_agent_id: record.models.catalogue_scope.and_then(|scope| scope.agent_id),
            inherited_topic_id: record.models.inherited_scope.as_ref().map(|scope| scope.topic_id),
            inherited_agent_id: record.models.inherited_scope.and_then(|scope| scope.agent_id),
        },
        budget: budget_wire(&record.budget),
        final_output: record.final_output,
        handover: record
            .handover
            .map(serde_json::from_value::<WorkflowRunHandover>)
            .transpose()
            .map_err(|error| {
                internal(format!(
                    "workflow run {} handover does not match the recorded contract: {error}",
                    record.id
                ))
            })?,
        terminal_account: record
            .terminal_account
            .map(serde_json::from_value::<WorkflowRunTerminalAccount>)
            .transpose()
            .map_err(|error| {
                internal(format!(
                    "workflow run {} terminal account does not match the recorded contract: {error}",
                    record.id
                ))
            })?,
        interruptions: record
            .interruptions
            .into_iter()
            .map(serde_json::from_value::<WorkflowRunInterruption>)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| {
                internal(format!(
                    "workflow run {} interruption record does not match the recorded contract: {error}",
                    record.id
                ))
            })?,
        error_message: record.error_message,
        created_at: record.created_at,
        completed_at: record.completed_at,
    })
}

pub(crate) fn ending_notice(
    run: WorkflowRunRecord,
) -> Result<swage_protocol::client::workflow::WorkflowRunEndingNotice, ApiError> {
    Ok(swage_protocol::client::workflow::WorkflowRunEndingNotice {
        run_id: run.id,
        script_name: run.script_name,
        state: run_state(&run.state)?,
        completed_at: run.completed_at,
    })
}

pub async fn get_run_standing(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<WorkflowRunStanding>, ApiError> {
    let (state, open_decisions, cannot_resume) = state
        .storage
        .workflow_run_standing(id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("workflow run", id))?;
    Ok(Json(WorkflowRunStanding {
        state: run_state(&state)?,
        open_decisions,
        cannot_resume,
    }))
}

// A workflow grant covers the run, not its board. Inline source and
// arguments can contain the very text and addresses the script posted.
// Keep the person's own run page intact. Even a member reads board data
// through the separately authorised discussions view.
fn hide_board_inputs(run: &mut WorkflowRun) {
    run.source = None;
    run.args = Value::Null;
}

pub(super) async fn for_run_reader(
    state: &AppState,
    caller: &RouteCaller,
    runs: &mut [WorkflowRun],
) {
    keep_from_runs(state, RunReader::of(caller), runs).await;
    if caller.agent().is_none() || runs.is_empty() {
        return;
    }
    let ids: Vec<_> = runs.iter().map(|run| run.id).collect();
    // A stop or resume may have committed already. Keep its outcome
    // even if we cannot establish which inputs may be shared.
    match state.storage.workflow_board_inputs(&ids).await {
        Ok(private) => {
            for run in runs.iter_mut().filter(|run| private.contains_key(&run.id)) {
                hide_board_inputs(run);
            }
        }
        Err(error) => {
            tracing::warn!(%error, "withholding run inputs without a board lookup");
            runs.iter_mut().for_each(hide_board_inputs);
        }
    }
}

pub(crate) async fn get_run_for_caller(
    state: State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
) -> Result<Json<WorkflowRunDetailResponse>, ApiError> {
    use swage_protocol::client::workflow::WorkflowJournalEntryKind;
    let mut detail = run_detail(&state, id, RunReader::of(&caller)).await?;
    if caller.agent().is_some() {
        let private = state
            .storage
            .workflow_board_inputs(&[detail.run.id])
            .await
            .map_err(internal)?;
        let calls = private.get(&detail.run.id);
        let mut board = detail.has_board || calls.is_some();
        for entry in &mut detail.journal {
            if entry.kind == WorkflowJournalEntryKind::Board {
                // A result links to the post. An error can name an address
                // even if the script caught it and went on without a board.
                entry.result = None;
                entry.error_message = None;
                board = true;
            } else if entry.kind == WorkflowJournalEntryKind::WorkflowCall
                && calls.is_some_and(|seqs| seqs.contains(&entry.seq))
            {
                // The same input is stored twice, on the child and on
                // the call that launched it. Keep the name and output.
                entry.request = serde_json::json!({"name":entry.request["name"]});
            }
        }
        if board {
            hide_board_inputs(&mut detail.run);
        }
    }
    Ok(Json(detail))
}

pub(crate) async fn list_runs_for_caller(
    state: State<AppState>,
    caller: RouteCaller,
    Path(topic_id): Path<Uuid>,
    Query(query): Query<WorkflowRunListQuery>,
) -> Result<Json<WorkflowRunListResponse>, ApiError> {
    let mut runs = topic_runs(&state, topic_id, &query).await?;
    for_run_reader(&state, &caller, &mut runs).await;
    Ok(Json(WorkflowRunListResponse { runs }))
}

pub async fn get_run(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<WorkflowRunDetailResponse>, ApiError> {
    run_detail(&state, id, RunReader::Person).await.map(Json)
}

async fn run_detail(
    state: &AppState,
    id: Uuid,
    reader: RunReader,
) -> Result<WorkflowRunDetailResponse, ApiError> {
    let run = state
        .storage
        .get_workflow_run(id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("workflow run", id))?;
    let entries = state
        .storage
        .list_workflow_journal(id)
        .await
        .map_err(internal)?;
    // Wake economics are derived, never stored: the journal and the event
    // queue already hold the history, so the counters cannot drift from it.
    let mut gate_evaluations = 0u32;
    let mut gate_wakes = 0u32;
    let mut gate_suppressions = 0u32;
    for entry in &entries {
        if entry.kind == "gate" && entry.status == "completed" {
            gate_evaluations += 1;
            match entry
                .result
                .as_ref()
                .and_then(|result| result.get("wake"))
                .and_then(Value::as_bool)
            {
                Some(true) => gate_wakes += 1,
                Some(false) => gate_suppressions += 1,
                None => {}
            }
        }
    }
    let events = state
        .storage
        .list_workflow_run_events(id)
        .await
        .map_err(internal)?;
    let wake_metrics = swage_protocol::client::workflow::WorkflowWakeMetrics {
        gate_evaluations,
        gate_wakes,
        gate_suppressions,
        events_posted: events.len() as u32,
        events_pending: events
            .iter()
            .filter(|event| event.delivered_at.is_none())
            .count() as u32,
    };
    // The run detail is the read that carries the provider rounds, so a
    // reader can tell an outstanding request from a tool loop. Every attempt
    // the entry dispatched contributes its own rounds, ordered by attempt and
    // then by round: a call interrupted and re-dispatched would otherwise
    // surface only the attempt that finished, hiding the rounds the
    // interrupted one actually made.
    #[cfg(test)]
    workflow_test_hook::pause_once(id).await;
    let mut journal = journal_with_live_workers(state, id, entries, true, reader)
        .await
        .map_err(internal)?;
    let mut holds = run_hold_projections(state, id).await?;
    super::ListedNames::new(state)
        .name_answerers(run.topic_id, &mut journal, &mut holds)
        .await
        .map_err(internal)?;
    // Hold economics are derived the same way the wake economics are: the
    // hold rows and their rejections are the history, and a stored counter
    // could only drift from them.
    let hold_metrics = swage_protocol::client::workflow::WorkflowHoldMetrics {
        holds_open: holds
            .iter()
            .filter(|hold| matches!(hold.state, WorkflowRunHoldState::Open))
            .count() as u32,
        holds_answered: holds
            .iter()
            .filter(|hold| matches!(hold.state, WorkflowRunHoldState::Answered))
            .count() as u32,
        answers_rejected: holds
            .iter()
            .map(|hold| hold.rejections.len())
            .sum::<usize>() as u32,
    };
    let timer_wake_at = run.timer_wake_at;
    let mut run = run_wire(run)?;
    keep_from_runs(state, reader, std::slice::from_mut(&mut run)).await;
    Ok(WorkflowRunDetailResponse {
        has_board: state
            .storage
            .workflow_board(id)
            .await
            .map_err(internal)?
            .is_some(),
        run,
        timer_wake_at,
        journal,
        wake_metrics,
        holds,
        hold_metrics,
    })
}

pub async fn list_runs(
    State(state): State<AppState>,
    Path(topic_id): Path<Uuid>,
    Query(query): Query<WorkflowRunListQuery>,
) -> Result<Json<WorkflowRunListResponse>, ApiError> {
    let mut runs = topic_runs(&state, topic_id, &query).await?;
    keep_from_runs(&state, RunReader::Person, &mut runs).await;
    Ok(Json(WorkflowRunListResponse { runs }))
}

async fn topic_runs(
    state: &AppState,
    topic_id: Uuid,
    query: &WorkflowRunListQuery,
) -> Result<Vec<WorkflowRun>, ApiError> {
    state
        .storage
        .list_workflow_runs(topic_id)
        .await
        .map_err(internal)?
        .into_iter()
        .filter(|run| {
            query
                .task
                .as_ref()
                .is_none_or(|task| run.task.as_ref() == Some(task))
        })
        .map(run_wire)
        .collect()
}

#[cfg(test)]
mod tests;

/// The session whose turn started `run`, or started the run it was
/// composed from: a child run records none of its own, so the chain is
/// followed to the first run that does. `None` for a chain the operator API
/// or a schedule started.
pub(crate) async fn dispatching_session(
    state: &AppState,
    run: &WorkflowRunRecord,
) -> Result<Option<Uuid>, swage_core::StorageError> {
    // Boxed, since the walk holds whole run records and every reading of a
    // session's lineage awaits it.
    Ok(Box::pin(originating_run(state, run))
        .await?
        .and_then(|run| run.dispatching_session_id))
}

/// The run `run`'s chain began with: itself, or the run it was composed
/// from, followed up to the one a session dispatched or nothing composed.
/// `None` where a run between them is no longer stored.
pub(crate) async fn originating_run(
    state: &AppState,
    run: &WorkflowRunRecord,
) -> Result<Option<WorkflowRunRecord>, swage_core::StorageError> {
    let mut origin = run.clone();
    // A run's parent is recorded when the run starts and names a run that
    // already exists, so the chain ends.
    while origin.dispatching_session_id.is_none()
        && let Some(parent) = origin.parent_run_id
    {
        let Some(record) = state.storage.get_workflow_run(parent).await? else {
            return Ok(None);
        };
        origin = record;
    }
    Ok(Some(origin))
}
