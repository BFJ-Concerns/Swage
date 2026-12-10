//! Resuming a run from its journal.
//!
//! An interrupted run, and a parked one whose wake is due, is launched
//! again from its recorded source and arguments. The wake loop resumes
//! every run that is owed one, at startup and on a tick.

use axum::extract::State;
use swage_protocol::client::workflow::{WorkflowRun, WorkflowRunCancellation};
use swage_storage::WorkflowRunRecord;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::cancellation::{cancel_without_engine, recorded_cancellation};
use super::child_run::PARENT_CANCELLATION_SOURCE;
use super::ending::{account_for_interrupted_run, record_terminal_account};
use super::engine_supervision::relaunch_existing_run;
use super::internal;

use crate::error::{ApiError, Json, Path};
use crate::state::AppState;

pub async fn resume_run(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<WorkflowRun>, ApiError> {
    let run = state
        .storage
        .get_workflow_run(id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("workflow run", id))?;
    if run.state != "interrupted" {
        return Err(ApiError::conflict(
            "only interrupted workflow runs can resume".into(),
        ));
    }
    Ok(Json(resume_workflow_run_record(state, run).await?))
}

/// Relaunch an interrupted or due-parked run by journal replay: resolve its
/// recorded source and grant, transition it to running, and launch.
///
/// A run owed a cancellation (see [`owed_cancellation`]) is never replayed:
/// it is ended here as cancelled, as it was ending.
pub(super) async fn resume_workflow_run_record(
    state: AppState,
    run: WorkflowRunRecord,
) -> Result<WorkflowRun, ApiError> {
    // The ending or the transition and launch run apart from the caller, so
    // a caller that goes away part-way cannot leave the run recorded as
    // running with nothing to run it, or a cancellation half-written.
    resume_record(state, run)
        .await
        .map_err(ResumeFailure::into_error)
}

/// Why a run was not resumed.
enum ResumeFailure {
    /// The run cannot be relaunched — its source or grant cannot be found —
    /// and keeps the state it was found in.
    NotResumable(ApiError),
    /// The run moved first, or its ending or launch could not be written or
    /// prepared this time; the next pass takes it up again.
    TryAgain(ApiError),
}

impl ResumeFailure {
    fn into_error(self) -> ApiError {
        match self {
            Self::NotResumable(error) | Self::TryAgain(error) => error,
        }
    }
}

async fn resume_record(
    state: AppState,
    run: WorkflowRunRecord,
) -> Result<WorkflowRun, ResumeFailure> {
    tokio::spawn(resume_detached(state, run))
        .await
        .map_err(|error| ResumeFailure::TryAgain(internal(error)))?
}

/// The cancellation a run is owed in place of a resume, with whether its
/// request still has to be recorded. A run a Stop was accepted for carries
/// its request already: its ending was not written, a failed write or a
/// stopping gateway having cut it off. A composed child whose parent has
/// ended, or has a Stop recorded whose ending is not yet written, is owed
/// one in its parent's name, so it never wakes or resumes after its parent
/// has stopped, even where stopping it failed to write.
pub(super) async fn owed_cancellation(
    state: &AppState,
    run: &WorkflowRunRecord,
) -> Result<Option<(WorkflowRunCancellation, bool)>, ApiError> {
    if let Some(cancellation) = recorded_cancellation(state.storage.as_ref(), run.id)
        .await
        .map_err(internal)?
    {
        return Ok(Some((cancellation, false)));
    }
    let Some(parent_id) = run.parent_run_id else {
        return Ok(None);
    };
    let Some(parent) = state
        .storage
        .get_workflow_run(parent_id)
        .await
        .map_err(internal)?
    else {
        return Ok(None);
    };
    let requested_at = if crate::tool::workflow_run_status::is_terminal_run_state(&parent.state) {
        parent.completed_at.unwrap_or_else(chrono::Utc::now)
    } else {
        match recorded_cancellation(state.storage.as_ref(), parent.id)
            .await
            .map_err(internal)?
        {
            Some(stop) => stop.requested_at,
            None => return Ok(None),
        }
    };
    Ok(Some((
        WorkflowRunCancellation {
            source: PARENT_CANCELLATION_SOURCE.into(),
            session_id: None,
            actor: None,
            requested_at,
        },
        true,
    )))
}

/// End a parked or interrupted run that is owed a cancellation.
pub(super) async fn end_owed_cancellation(
    state: &AppState,
    run: &WorkflowRunRecord,
    cancellation: &WorkflowRunCancellation,
    record_request: bool,
) -> Result<WorkflowRun, ApiError> {
    let expected_state = match run.state.as_str() {
        "interrupted" => "interrupted",
        "parked" => "parked",
        other => {
            return Err(ApiError::conflict(format!(
                "workflow run {} is {other}; not resuming",
                run.id
            )));
        }
    };
    cancel_without_engine(state, run, expected_state, cancellation, record_request)
        .await?
        .ok_or_else(|| {
            ApiError::conflict(format!(
                "workflow run {} is no longer {expected_state}; not ending it",
                run.id
            ))
        })
}

async fn resume_detached(
    state: AppState,
    run: WorkflowRunRecord,
) -> Result<WorkflowRun, ResumeFailure> {
    if let Some((cancellation, record_request)) = owed_cancellation(&state, &run)
        .await
        .map_err(ResumeFailure::TryAgain)?
    {
        return end_owed_cancellation(&state, &run, &cancellation, record_request)
            .await
            .map_err(ResumeFailure::TryAgain);
    }
    let (source, grant) = resume_source(&state, &run)
        .await
        .map_err(ResumeFailure::NotResumable)?;
    claim_and_relaunch(state, run, source, grant)
        .await
        .map_err(ResumeFailure::TryAgain)
}

/// A run's recorded source and delivery grant.
async fn resume_source(
    state: &AppState,
    run: &WorkflowRunRecord,
) -> Result<(String, Option<serde_json::Value>), ApiError> {
    let source = match (&run.source, run.script_version_id) {
        (Some(source), _) => source.clone(),
        (None, Some(version_id)) => {
            state
                .storage
                .get_workflow_script_version(version_id)
                .await
                .map_err(internal)?
                .ok_or_else(|| internal("workflow script version is missing"))?
                .source
        }
        (None, None) => return Err(internal("workflow run has no source")),
    };
    let grant = if let Some(version_id) = run.script_version_id {
        let version = state
            .storage
            .get_workflow_script_version(version_id)
            .await
            .map_err(internal)?
            .ok_or_else(|| internal("workflow script version is missing"))?;
        state
            .storage
            .get_workflow_script(version.script_id)
            .await
            .map_err(internal)?
            .and_then(|script| script.effective_delivery_grant())
    } else {
        None
    };
    Ok((source, grant))
}

async fn claim_and_relaunch(
    state: AppState,
    run: WorkflowRunRecord,
    source: String,
    grant: Option<serde_json::Value>,
) -> Result<WorkflowRun, ApiError> {
    // The transition is a compare-and-swap on the state this caller read:
    // losing it means someone else moved the run first — a concurrent
    // cancellation, or another wake pass — and relaunching would resurrect
    // a run its owner already settled.
    let claimed = state
        .storage
        .try_transition_workflow_run_state(run.id, &run.state, "running")
        .await
        .map_err(internal)?;
    if !claimed {
        return Err(ApiError::conflict(format!(
            "workflow run {} is no longer {}; not resuming",
            run.id, run.state
        )));
    }
    let running = state
        .storage
        .get_workflow_run(run.id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("workflow run", run.id))?;
    relaunch_existing_run(state, running, source, grant).await
}

const WORKFLOW_WAKE_TICK: std::time::Duration = std::time::Duration::from_secs(5);

/// The runs a boot or wake pass owes a relaunch right now: every
/// interrupted run, and every parked run whose wake time has arrived.
async fn resumable_workflow_runs(state: &AppState) -> Vec<WorkflowRunRecord> {
    let mut due = Vec::new();
    match state.storage.list_interrupted_workflow_runs().await {
        Ok(runs) => due.extend(runs),
        Err(error) => tracing::warn!(%error, "could not list interrupted workflow runs"),
    }
    match state
        .storage
        .list_due_parked_workflow_runs(chrono::Utc::now())
        .await
    {
        Ok(runs) => due.extend(runs),
        Err(error) => tracing::warn!(%error, "could not list due parked workflow runs"),
    }
    due
}

/// Every parked run, however far off its wake: a run owed a cancellation is
/// ended at the next pass, not when its wake falls due — a wait on an event
/// may have none for a century.
async fn parked_workflow_runs(state: &AppState) -> Vec<WorkflowRunRecord> {
    let furthest = chrono::NaiveDate::from_ymd_opt(9999, 12, 31)
        .and_then(|date| date.and_hms_opt(23, 59, 59))
        .expect("a valid date")
        .and_utc();
    match state.storage.list_due_parked_workflow_runs(furthest).await {
        Ok(runs) => runs,
        Err(error) => {
            tracing::warn!(%error, "could not list parked workflow runs");
            Vec::new()
        }
    }
}

/// End `run` if it is owed a cancellation. Returns whether it was owed one,
/// written or not: where the ending cannot be written yet, the run stays as
/// it is for the next pass, with no account written apart from its ending.
async fn end_if_owed(state: &AppState, run: &WorkflowRunRecord) -> bool {
    let run_id = run.id;
    let owed = match owed_cancellation(state, run).await {
        Ok(owed) => owed,
        Err(error) => {
            tracing::warn!(%run_id, error = %error, "could not read whether a workflow run was stopped; trying again next pass");
            return true;
        }
    };
    let Some((cancellation, record_request)) = owed else {
        return false;
    };
    let ended = tokio::spawn({
        let state = state.clone();
        let run = run.clone();
        async move { end_owed_cancellation(&state, &run, &cancellation, record_request).await }
    })
    .await;
    match ended {
        Ok(Ok(_)) => {
            tracing::info!(%run_id, from_state = %run.state, "ended a stopped workflow run")
        }
        Ok(Err(error)) => {
            tracing::warn!(%run_id, error = %error, "could not end a stopped workflow run; trying again next pass")
        }
        Err(error) => {
            tracing::warn!(%run_id, %error, "could not end a stopped workflow run; trying again next pass")
        }
    }
    true
}

/// One boot/wake pass: end every run owed a cancellation, and relaunch
/// everything else `resumable_workflow_runs` owes. Returns how many runs
/// were relaunched.
pub(super) async fn resume_owed_workflow_runs(state: &AppState) -> usize {
    let mut resumed = 0;
    let due = resumable_workflow_runs(state).await;
    for run in parked_workflow_runs(state).await {
        if !due.iter().any(|owed| owed.id == run.id) {
            end_if_owed(state, &run).await;
        }
    }
    for run in due {
        let run_id = run.id;
        let was = run.state.clone();
        if end_if_owed(state, &run).await {
            continue;
        }
        match resume_record(state.clone(), run).await {
            Ok(_) => {
                resumed += 1;
                tracing::info!(%run_id, from_state = %was, "resumed workflow run");
            }
            Err(ResumeFailure::TryAgain(error)) => {
                tracing::warn!(%run_id, error = %error, "could not resume workflow run; trying again next pass");
            }
            Err(ResumeFailure::NotResumable(error)) => {
                tracing::warn!(%run_id, error = %error, "failed to resume workflow run");
                // A run this pass cannot relaunch has ended by gateway death:
                // nothing will run its script again, so it accounts for
                // itself here rather than reading as silence. Resume policy
                // is untouched: the run's own state is left exactly as it
                // was found.
                let result = match account_for_interrupted_run(
                    state.storage.as_ref(),
                    run_id,
                    error.message().to_string(),
                )
                .await
                {
                    Ok(account) => {
                        record_terminal_account(
                            state.storage.as_ref(),
                            &state.worktree_host,
                            run_id,
                            account,
                        )
                        .await
                    }
                    Err(error) => Err(error),
                };
                if let Err(error) = result {
                    tracing::warn!(%run_id, %error, "could not record the interrupted run's terminal account");
                }
            }
        }
    }
    resumed
}

/// Durable waits need no held-open process: this loop is what wakes parked
/// runs when they are due (and re-checks for interrupted strays). One pass
/// runs immediately at spawn — the boot resume — then every tick until
/// cancelled.
pub(crate) fn spawn_workflow_wake_loop(
    state: AppState,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            resume_owed_workflow_runs(&state).await;
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(WORKFLOW_WAKE_TICK) => {}
            }
        }
    })
}

#[cfg(test)]
mod tests;
