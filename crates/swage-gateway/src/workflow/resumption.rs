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

use super::cancellation::{
    cancel_without_engine, end_without_engine, recorded_cancellation, recorded_drain_stop,
};
use super::child_run::parent_stop;
use super::ending::{account_for_interrupted_run, record_terminal_account};
use super::engine_supervision::{
    announce_ending, claim_run, relaunch_claimed_run, return_unlaunched_run,
};
use super::internal;
use super::reached_ending::{ReachedEnding, recorded_reached_ending, recorded_script_return};

use crate::error::{ApiError, Json, Path};
use crate::state::AppState;

pub(crate) async fn resume_run_for_caller(
    state: State<AppState>,
    caller: crate::config_change::RouteCaller,
    path: Path<Uuid>,
) -> Result<Json<WorkflowRun>, ApiError> {
    let Json(mut run) = resume_run(state.clone(), path).await?;
    super::run_projection::for_run_reader(&state, &caller, std::slice::from_mut(&mut run)).await;
    Ok(Json(run))
}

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
/// A run owed an ending (see [`owed_ending`]) is never replayed: it is
/// ended here with that ending.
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
pub(super) enum ResumeFailure {
    /// The run cannot be relaunched — its source or grant cannot be found —
    /// and keeps the state it was found in.
    NotResumable(ApiError),
    /// The run moved first, or its ending or launch could not be written or
    /// prepared this time; the next pass takes it up again.
    TryAgain(ApiError),
}

impl ResumeFailure {
    pub(super) fn into_error(self) -> ApiError {
        match self {
            Self::NotResumable(error) | Self::TryAgain(error) => error,
        }
    }
}

pub(super) async fn resume_record(
    state: AppState,
    run: WorkflowRunRecord,
) -> Result<WorkflowRun, ResumeFailure> {
    tokio::spawn(resume_detached(state, run))
        .await
        .map_err(|error| ResumeFailure::TryAgain(internal(error)))?
}

/// The ending a run is owed in place of a resume or a wake.
pub(super) enum OwedEnding {
    /// The ending its engine reached before the gateway could write it.
    Reached(Box<ReachedEnding>),
    /// A cancellation, with whether its request still has to be recorded.
    Cancellation(WorkflowRunCancellation, bool),
}

/// The ending `run` is owed in place of a resume, if any.
///
/// A run whose engine reached an ending the gateway could not write is owed
/// that ending, so a replay never reaches another. A run a Stop was accepted
/// for carries its request already: its ending was not written, a failed
/// write or a stopping gateway having cut it off. So does one stopped while
/// its work drained, whose own ending is on record nowhere. A composed child
/// whose parent has ended, has a Stop recorded, has reached an ending not yet
/// written, or can never resume, is owed a cancellation in its parent's name,
/// so it never wakes or resumes after its parent has stopped, even where
/// stopping it failed to write.
pub(super) async fn owed_ending(
    state: &AppState,
    run: &WorkflowRunRecord,
) -> Result<Option<OwedEnding>, ApiError> {
    let storage = state.storage.as_ref();
    if let Some((reached, _)) = recorded_reached_ending(storage, run.id)
        .await
        .map_err(internal)?
    {
        return Ok(Some(OwedEnding::Reached(Box::new(reached))));
    }
    if let Some(cancellation) = recorded_cancellation(storage, run.id)
        .await
        .map_err(internal)?
    {
        return Ok(Some(OwedEnding::Cancellation(cancellation, false)));
    }
    // A Stop that came after the script's own ending would have left that
    // ending alone, but nothing holds it now, and a replay would start again
    // the work the Stop halted.
    if let Some(stop) = recorded_drain_stop(storage, run.id)
        .await
        .map_err(internal)?
    {
        return Ok(Some(OwedEnding::Cancellation(stop, false)));
    }
    let Some(parent_id) = run.parent_run_id else {
        return Ok(None);
    };
    let Some(parent) = storage
        .get_workflow_run(parent_id)
        .await
        .map_err(internal)?
    else {
        return Ok(None);
    };
    let requested_at = match parent_stopped_at(storage, &parent, run.parent_seq)
        .await
        .map_err(internal)?
    {
        Some(stopped_at) => stopped_at,
        None if matches!(parent.state.as_str(), "parked" | "interrupted") => {
            match resume_source(state, &parent).await {
                Ok(_) => return Ok(None),
                Err(ResumeFailure::NotResumable(_)) => chrono::Utc::now(),
                Err(ResumeFailure::TryAgain(error)) => return Err(error),
            }
        }
        None => return Ok(None),
    };
    Ok(Some(OwedEnding::Cancellation(
        parent_stop(requested_at),
        true,
    )))
}

/// When `parent` stopped needing the child its call at `call` began: when it
/// ended, when a Stop was accepted for it — before or after its script
/// returned — when it reached an ending not yet written, or, for a
/// specialist's child, when its script returned. `None` while it still needs
/// the child.
pub(super) async fn parent_stopped_at(
    storage: &dyn swage_storage::Storage,
    parent: &WorkflowRunRecord,
    call: Option<u64>,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, swage_core::StorageError> {
    if crate::tool::workflow_run_status::never_goes_on(parent) {
        return Ok(Some(parent.completed_at.unwrap_or_else(chrono::Utc::now)));
    }
    if let Some(stop) = recorded_cancellation(storage, parent.id).await? {
        return Ok(Some(stop.requested_at));
    }
    if let Some(stop) = recorded_drain_stop(storage, parent.id).await? {
        return Ok(Some(stop.requested_at));
    }
    if let Some((_, reached_at)) = recorded_reached_ending(storage, parent.id).await? {
        return Ok(Some(reached_at));
    }
    let Some((_, returned_at)) = recorded_script_return(storage, parent.id).await? else {
        return Ok(None);
    };
    let specialists = storage
        .list_workflow_journal(parent.id)
        .await?
        .iter()
        .any(|entry| Some(entry.seq) == call && super::journal::is_specialist_child(entry));
    Ok(specialists.then_some(returned_at))
}

/// End a parked or interrupted run with the ending it is owed.
pub(super) async fn end_owed_ending(
    state: &AppState,
    run: &WorkflowRunRecord,
    owed: OwedEnding,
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
    let ended = match owed {
        OwedEnding::Reached(reached) => {
            let outcome = (*reached)
                .into_outcome(run.id, expected_state)
                .map_err(internal)?;
            let ended = end_without_engine(state, run, outcome).await?;
            if ended.is_some() {
                announce_ending(state, run.id).await;
            }
            ended
        }
        OwedEnding::Cancellation(cancellation, record_request) => {
            cancel_without_engine(state, run, expected_state, &cancellation, record_request).await?
        }
    };
    ended.ok_or_else(|| {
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
    if let Some(owed) = owed_ending(&state, &run)
        .await
        .map_err(ResumeFailure::TryAgain)?
    {
        return end_owed_ending(&state, &run, owed)
            .await
            .map_err(ResumeFailure::TryAgain);
    }
    let (source, grant) = resume_source(&state, &run).await?;
    claim_and_relaunch(state, run, source, grant)
        .await
        .map_err(ResumeFailure::TryAgain)
}

/// A run's recorded source and delivery grant. A store that cannot be read
/// says nothing about whether they are there.
async fn resume_source(
    state: &AppState,
    run: &WorkflowRunRecord,
) -> Result<(String, Option<serde_json::Value>), ResumeFailure> {
    let unread = |error| ResumeFailure::TryAgain(internal(error));
    let missing = |what: &str| ResumeFailure::NotResumable(internal(what));
    let Some(version_id) = run.script_version_id else {
        return run
            .source
            .clone()
            .map(|source| (source, None))
            .ok_or_else(|| missing("workflow run has no source"));
    };
    let version = state
        .storage
        .get_workflow_script_version(version_id)
        .await
        .map_err(unread)?
        .ok_or_else(|| missing("workflow script version is missing"))?;
    let script = state
        .storage
        .get_workflow_script(version.script_id)
        .await
        .map_err(unread)?
        .ok_or_else(|| missing("workflow script is missing"))?;
    Ok((
        run.source.clone().unwrap_or(version.source),
        script.effective_delivery_grant(),
    ))
}

async fn claim_and_relaunch(
    state: AppState,
    run: WorkflowRunRecord,
    source: String,
    grant: Option<serde_json::Value>,
) -> Result<WorkflowRun, ApiError> {
    let Some(generation) = claim_run(&state, &run).await? else {
        return Err(ApiError::conflict(format!(
            "workflow run {} is no longer {}; not resuming",
            run.id, run.state
        )));
    };
    let running = match state.storage.get_workflow_run(run.id).await {
        Ok(Some(running)) => running,
        unread => {
            return_unlaunched_run(&state, run.id, generation).await;
            return Err(match unread {
                Err(error) => internal(error),
                _ => ApiError::not_found("workflow run", run.id),
            });
        }
    };
    relaunch_claimed_run(state, running, source, grant, generation).await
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
    match state.storage.list_parked_workflow_runs().await {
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
    let owed = match owed_ending(state, run).await {
        Ok(owed) => owed,
        Err(error) => {
            tracing::warn!(%run_id, error = %error, "could not read whether a workflow run was stopped; trying again next pass");
            return true;
        }
    };
    let Some(owed) = owed else {
        return false;
    };
    let ended = tokio::spawn({
        let state = state.clone();
        let run = run.clone();
        async move { end_owed_ending(&state, &run, owed).await }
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
    super::child_run::stop_orphaned_generations(state).await;
    if let Err(error) = state.storage.reconsider_board_wakes(None, None).await {
        tracing::warn!(%error, "could not reconsider owed workflow board wakes");
    }
    let mut resumed = 0;
    let due = resumable_workflow_runs(state).await;
    for run in parked_workflow_runs(state).await {
        if due.iter().any(|owed| owed.id == run.id) || end_if_owed(state, &run).await {
            continue;
        }
        // An event may never arrive. Discover missing source before
        // inviting an answer that cannot reach the script.
        if run.terminal_account.is_none()
            && (run.source.is_none() || run.script_version_id.is_some())
        {
            match resume_source(state, &run).await {
                Err(ResumeFailure::NotResumable(error)) => {
                    record_unavailable(state, run.id, &error).await
                }
                Err(ResumeFailure::TryAgain(error)) => {
                    tracing::warn!(run_id = %run.id, %error, "could not check a waiting run's script")
                }
                Ok(_) => {}
            }
        }
    }
    for run in due {
        let run_id = run.id;
        let was = run.state.clone();
        let accounted_for = run.terminal_account.is_some();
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
                if !accounted_for {
                    record_unavailable(state, run_id, &error).await;
                }
            }
        }
    }
    resumed
}

/// A missing source ends the run whether it needed to wake now or
/// later. Keep the state in which the interruption found it.
async fn record_unavailable(state: &AppState, run_id: Uuid, error: &ApiError) {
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
    match result {
        Ok(()) => announce_ending(state, run_id).await,
        Err(error) => {
            tracing::warn!(%run_id, %error, "could not record the interrupted run's terminal account")
        }
    }
}

/// Durable waits need no held-open process: this loop is what wakes parked
/// runs when they are due (and re-checks for interrupted strays), and what
/// tries again to tell a conversation about a run that ended. One pass
/// runs immediately at spawn — the boot resume — then every tick until
/// cancelled.
pub(crate) fn spawn_workflow_wake_loop(
    state: AppState,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        crate::turn::deliver_workflow_arrivals(&state, None).await;
        loop {
            resume_owed_workflow_runs(&state).await;
            crate::turn::retry_workflow_notices(&state).await;
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(WORKFLOW_WAKE_TICK) => {}
            }
        }
    })
}

#[cfg(test)]
mod tests;
