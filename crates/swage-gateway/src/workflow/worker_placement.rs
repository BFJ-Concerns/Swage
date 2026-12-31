//! The directory a worker runs in, and its authority over it.
//!
//! A placement is a path with the grant that authorises it. It is resolved
//! and journalled before the call it places, provisioned as a worktree where
//! the call asks for isolation, and authorised again from its recorded root
//! on every launch, so a replay acquires no authority the run did not have.

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;
use swage_storage::{NewWorkflowJournalIntent, WorkflowJournalRecord, WorkflowRunWorkerPlacement};
use swage_workflow::{AgentCallRequest, ResolvedWorkerPlacement, journal_args_hash};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::state::AppState;
use crate::turn::{
    Limits, ResolvedWorkerDirectory, reauthorise_recorded_placement,
    reauthorise_session_worker_placement, resolve_authorised_worker_directory,
};

use super::journal::journal_entry_at;

pub(super) fn store_worker_placement(
    placement: ResolvedWorkerDirectory,
) -> WorkflowRunWorkerPlacement {
    WorkflowRunWorkerPlacement {
        path: placement.path.to_string_lossy().into_owned(),
        can_write: placement.can_write,
        authority_path: placement.authority_path.to_string_lossy().into_owned(),
        authority_context_id: placement.authority_context_id,
    }
}

pub(super) fn runtime_worker_placement(
    placement: &WorkflowRunWorkerPlacement,
) -> ResolvedWorkerPlacement {
    ResolvedWorkerPlacement {
        path: placement.path.clone(),
        can_write: placement.can_write,
        authority_path: placement.authority_path.clone(),
        authority_context_id: placement.authority_context_id,
        worktree_seq: None,
        worktree_base_commit: None,
    }
}

fn runtime_placement_from_directory(placement: ResolvedWorkerDirectory) -> ResolvedWorkerPlacement {
    ResolvedWorkerPlacement {
        path: placement.path.to_string_lossy().into_owned(),
        can_write: placement.can_write,
        authority_path: placement.authority_path.to_string_lossy().into_owned(),
        authority_context_id: placement.authority_context_id,
        worktree_seq: None,
        worktree_base_commit: None,
    }
}

fn worker_placement_directory(placement: &ResolvedWorkerPlacement) -> ResolvedWorkerDirectory {
    ResolvedWorkerDirectory {
        path: placement.path.clone().into(),
        can_write: placement.can_write,
        authority_path: placement.authority_path.clone().into(),
        authority_context_id: placement.authority_context_id,
    }
}

pub(super) async fn provision_worker_command(
    state: &AppState,
    run_id: Uuid,
    topic_id: Uuid,
    replay: &[WorkflowJournalRecord],
    current_seq: u64,
    inherited_worker_placement: Option<&ResolvedWorkerPlacement>,
    cwd: Option<String>,
    isolation: swage_protocol::client::workflow::WorkerIsolation,
    cancellation: &CancellationToken,
) -> Result<Option<ResolvedWorkerPlacement>, String> {
    let inherited_worker_placement = match inherited_worker_placement {
        Some(placement) => {
            Some(reauthorise_recorded_worker_placement(state, topic_id, placement.clone()).await?)
        }
        None => None,
    };
    if cancellation.is_cancelled() && journal_entry_at(replay, current_seq).is_none() {
        return Err("WorkflowCancelledError".into());
    }
    let request = serde_json::json!({"cwd": cwd, "isolation": isolation});
    let hash = journal_args_hash(&request);
    let existing = journal_entry_at(replay, current_seq);
    if let Some(entry) = existing {
        if entry.kind != "worker_placement" || entry.args_hash != hash {
            Err("NondeterministicReplayError".into())
        } else if entry.status == "completed" {
            let (path, can_write, authority_path, authority_context_id, worktree_base_commit) =
                entry
                    .result
                    .as_ref()
                    .and_then(|result| {
                        Some((
                            result.get("path")?.as_str()?.to_string(),
                            result.get("can_write")?.as_bool()?,
                            result.get("authority_path")?.as_str()?.to_string(),
                            Uuid::parse_str(result.get("authority_context_id")?.as_str()?).ok()?,
                            result.get("base_commit")?.as_str()?.to_string(),
                        ))
                    })
                    .ok_or_else(|| "completed worker placement has no path".to_string())?;
            cwd.as_deref().ok_or_else(|| {
                "WorkerPlacementError: isolation=worktree requires cwd to name the git repository"
                    .to_string()
            })?;
            let placement = reauthorise_recorded_worker_placement(
                state,
                topic_id,
                ResolvedWorkerPlacement {
                    path,
                    can_write,
                    authority_path,
                    authority_context_id,
                    worktree_seq: Some(current_seq),
                    worktree_base_commit: Some(worktree_base_commit),
                },
            )
            .await?;
            // A successful call has already finished its checkout. Replaying
            // the answer must neither recreate a clean worktree nor put a
            // changed one back under this generation's cleanup.
            if journal_entry_at(replay, current_seq + 1)
                .is_some_and(|call| call.kind == "agent_call" && call.status == "completed")
            {
                return Ok(Some(placement));
            }
            let restored = state
                .worktree_host
                .restore(
                    run_id,
                    current_seq,
                    std::path::Path::new(&placement.authority_path),
                    std::path::Path::new(&placement.path),
                    placement.worktree_base_commit.clone(),
                    cancellation,
                )
                .await
                .map_err(|error| error.to_string())?;
            Ok(Some(ResolvedWorkerPlacement {
                path: restored.path.to_string_lossy().into_owned(),
                ..placement
            }))
        } else if entry.status == "failed" {
            Err(entry
                .error_message
                .clone()
                .unwrap_or_else(|| "recorded worker placement failure".into()))
        } else {
            complete_worker_placement(
                state,
                run_id,
                topic_id,
                current_seq,
                entry.id,
                true,
                inherited_worker_placement.as_ref(),
                cwd.as_deref(),
                cancellation,
            )
            .await
        }
    } else {
        match state
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id,
                seq: current_seq,
                kind: "worker_placement".into(),
                args_hash: hash,
                request,
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
        {
            Ok(intent) => {
                complete_worker_placement(
                    state,
                    run_id,
                    topic_id,
                    current_seq,
                    intent.id,
                    false,
                    inherited_worker_placement.as_ref(),
                    cwd.as_deref(),
                    cancellation,
                )
                .await
            }
            Err(error) => Err(error.to_string()),
        }
    }
}

pub(super) async fn resolve_worker_directory_command(
    state: &AppState,
    run_id: Uuid,
    topic_id: Uuid,
    replay: &[WorkflowJournalRecord],
    current_seq: u64,
    inherited_worker_placement: Option<&ResolvedWorkerPlacement>,
    cwd: String,
) -> Result<Option<ResolvedWorkerPlacement>, String> {
    let inherited_worker_placement = match inherited_worker_placement {
        Some(placement) => {
            Some(reauthorise_recorded_worker_placement(state, topic_id, placement.clone()).await?)
        }
        None => None,
    };
    let request = serde_json::json!({"cwd": cwd, "isolation": null});
    let hash = journal_args_hash(&request);
    let existing = journal_entry_at(replay, current_seq);
    if let Some(entry) = existing {
        if entry.kind != "worker_placement" || entry.args_hash != hash {
            Err("NondeterministicReplayError".into())
        } else if entry.status == "completed" {
            let placement = entry
                .result
                .as_ref()
                .and_then(|result| {
                    Some(ResolvedWorkerPlacement {
                        path: result.get("path")?.as_str()?.to_string(),
                        can_write: result.get("can_write")?.as_bool()?,
                        authority_path: result.get("authority_path")?.as_str()?.to_string(),
                        authority_context_id: Uuid::parse_str(
                            result.get("authority_context_id")?.as_str()?,
                        )
                        .ok()?,
                        worktree_seq: None,
                        worktree_base_commit: None,
                    })
                })
                .ok_or_else(|| "completed worker directory resolution has no result".to_string())?;
            reauthorise_recorded_worker_placement(state, topic_id, placement)
                .await
                .map(Some)
        } else if entry.status == "failed" {
            Err(entry
                .error_message
                .clone()
                .unwrap_or_else(|| "recorded worker directory resolution failure".into()))
        } else {
            complete_worker_directory_resolution(
                state,
                topic_id,
                run_id,
                entry.id,
                inherited_worker_placement.as_ref(),
                &cwd,
            )
            .await
        }
    } else {
        match state
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id,
                seq: current_seq,
                kind: "worker_placement".into(),
                args_hash: hash,
                request,
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
        {
            Ok(intent) => {
                complete_worker_directory_resolution(
                    state,
                    topic_id,
                    run_id,
                    intent.id,
                    inherited_worker_placement.as_ref(),
                    &cwd,
                )
                .await
            }
            Err(error) => Err(error.to_string()),
        }
    }
}

pub(super) async fn resolve_agent_placement_command(
    state: &AppState,
    run_id: Uuid,
    topic_id: Uuid,
    replay: &[WorkflowJournalRecord],
    seq: &AtomicU64,
    inherited_worker_placement: Option<&ResolvedWorkerPlacement>,
    request: &AgentCallRequest,
    cancellation: &CancellationToken,
) -> Result<Option<ResolvedWorkerPlacement>, String> {
    if request.session.is_some() && (request.cwd.is_some() || request.isolation.is_some()) {
        return Err(
            "WorkerPlacementError: a continued worker keeps its original placement; cwd and \
             isolation cannot be supplied with session"
                .into(),
        );
    }
    match request.isolation {
        Some(isolation) => {
            let current_seq = seq.fetch_add(1, Ordering::SeqCst);
            provision_worker_command(
                state,
                run_id,
                topic_id,
                replay,
                current_seq,
                inherited_worker_placement,
                request.cwd.clone(),
                isolation,
                cancellation,
            )
            .await
        }
        None => match request.cwd.clone() {
            Some(cwd) => {
                let current_seq = seq.fetch_add(1, Ordering::SeqCst);
                resolve_worker_directory_command(
                    state,
                    run_id,
                    topic_id,
                    replay,
                    current_seq,
                    inherited_worker_placement,
                    cwd,
                )
                .await
            }
            None if request.session.is_some() => {
                let session_ref = request.session.as_ref().expect("checked above");
                let session = state
                    .storage
                    .get_session(session_ref.session_id)
                    .await
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| {
                        format!(
                            "AgentCallError: continued session {} no longer exists",
                            session_ref.session_id
                        )
                    })?;
                reauthorise_session_worker_placement(state, &session)
                    .await
                    .map_err(|error| error.to_string())?
                    .map(runtime_placement_from_directory)
                    .map_or_else(|| Ok(None), |placement| Ok(Some(placement)))
            }
            None => match inherited_worker_placement {
                Some(placement) => {
                    reauthorise_recorded_worker_placement(state, topic_id, placement.clone())
                        .await
                        .map(Some)
                }
                None => Ok(None),
            },
        },
    }
}

pub(super) fn classify_agent_placement_error(error: String) -> String {
    if error.starts_with("WorkerPlacementError") || error.starts_with("NondeterministicReplayError")
    {
        error
    } else {
        format!("WorkerPlacementError: {error}")
    }
}

async fn reauthorise_recorded_worker_placement(
    state: &AppState,
    topic_id: Uuid,
    placement: ResolvedWorkerPlacement,
) -> Result<ResolvedWorkerPlacement, String> {
    let authorised = reauthorise_recorded_placement(
        state,
        topic_id,
        placement.authority_context_id,
        None,
        None,
        None,
        worker_placement_directory(&placement),
    )
    .await
    .map_err(|error| format!("WorkerPlacementError: {error}"))?;
    Ok(ResolvedWorkerPlacement {
        worktree_seq: placement.worktree_seq,
        worktree_base_commit: placement.worktree_base_commit,
        ..runtime_placement_from_directory(authorised)
    })
}

/// The limits the run's work was handed on with.
async fn limits_of(state: &AppState, run_id: Uuid) -> Result<Limits, String> {
    let run = state
        .storage
        .get_workflow_run(run_id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("workflow run {run_id} no longer exists"))?;
    Limits::from_stored(run.limits_handed_on.as_ref()).map_err(|error| error.to_string())
}

async fn complete_worker_placement(
    state: &AppState,
    run_id: Uuid,
    topic_id: Uuid,
    seq: u64,
    entry_id: Uuid,
    retry: bool,
    inherited_worker_placement: Option<&ResolvedWorkerPlacement>,
    cwd: Option<&str>,
    cancellation: &CancellationToken,
) -> Result<Option<ResolvedWorkerPlacement>, String> {
    let repo =
        match cwd {
            _ if cancellation.is_cancelled() => {
                let error = "WorkflowCancelledError".to_owned();
                if state.workflow_shutdown.is_cancelled() {
                    return Err(error);
                }
                return fail_placement(state, entry_id, error).await;
            }
            Some(repo) => repo,
            None => return fail_placement(
                state,
                entry_id,
                "WorkerPlacementError: isolation=worktree requires cwd to name the git repository"
                    .into(),
            )
            .await,
        };
    let inherited_worker_placement = inherited_worker_placement.map(worker_placement_directory);
    let authorised = resolve_authorised_worker_directory(
        state,
        topic_id,
        run_id,
        None,
        None,
        inherited_worker_placement.as_ref(),
        repo,
    )
    .await;
    let open_to_the_run = match authorised {
        Ok(repo) => limits_of(state, run_id)
            .await
            .and_then(|limits| limits.may_copy(&repo.path))
            .map(|()| repo),
        Err(error) => Err(error),
    };
    let repo = match open_to_the_run {
        Ok(repo) => repo,
        Err(error) => {
            let error = format!("WorkerPlacementError: {error}");
            return fail_placement(state, entry_id, error).await;
        }
    };
    match state
        .worktree_host
        .provision_placement(run_id, seq, &repo.path, retry, cancellation)
        .await
    {
        Ok(worktree) => {
            let path = worktree.path.to_string_lossy().into_owned();
            state
                .complete_workflow_journal_entry(
                    entry_id,
                    serde_json::json!({
                        "path": &path,
                        "base_commit": &worktree.base_commit,
                        "can_write": repo.can_write,
                        "authority_path": repo.authority_path,
                        "authority_context_id": repo.authority_context_id,
                    }),
                )
                .await
                .map_err(|error| error.to_string())?;
            Ok(Some(ResolvedWorkerPlacement {
                path,
                can_write: repo.can_write,
                authority_path: repo.authority_path.to_string_lossy().into_owned(),
                authority_context_id: repo.authority_context_id,
                worktree_seq: Some(seq),
                worktree_base_commit: Some(worktree.base_commit),
            }))
        }
        Err(error) if cancellation.is_cancelled() && state.workflow_shutdown.is_cancelled() => {
            Err(error)
        }
        Err(error) => fail_placement(state, entry_id, error).await,
    }
}

async fn fail_placement(
    state: &AppState,
    entry_id: Uuid,
    error: String,
) -> Result<Option<ResolvedWorkerPlacement>, String> {
    state
        .fail_workflow_journal_entry(entry_id, &error)
        .await
        .map_err(|failure| failure.to_string())?;
    Err(error)
}

async fn complete_worker_directory_resolution(
    state: &AppState,
    topic_id: Uuid,
    context_id: Uuid,
    entry_id: Uuid,
    inherited_worker_placement: Option<&ResolvedWorkerPlacement>,
    cwd: &str,
) -> Result<Option<ResolvedWorkerPlacement>, String> {
    let inherited_worker_placement = inherited_worker_placement.map(worker_placement_directory);
    match resolve_authorised_worker_directory(
        state,
        topic_id,
        context_id,
        None,
        None,
        inherited_worker_placement.as_ref(),
        cwd,
    )
    .await
    {
        Ok(directory) => {
            let placement = runtime_placement_from_directory(directory);
            state
                .complete_workflow_journal_entry(
                    entry_id,
                    serde_json::json!({
                        "path": placement.path,
                        "can_write": placement.can_write,
                        "authority_path": placement.authority_path,
                        "authority_context_id": placement.authority_context_id,
                    }),
                )
                .await
                .map_err(|error| error.to_string())?;
            Ok(Some(placement))
        }
        Err(error) => {
            let error = format!("WorkerPlacementError: {error}");
            let _ = state.fail_workflow_journal_entry(entry_id, &error).await;
            Err(error)
        }
    }
}

pub(super) async fn complete_worker_placement_listing(
    state: &AppState,
    run_id: Uuid,
    entry_id: Uuid,
) -> Result<Value, String> {
    let journal = state
        .storage
        .list_workflow_journal(run_id)
        .await
        .map_err(|error| error.to_string())?;
    let paths = journal
        .into_iter()
        .filter(|entry| {
            entry.kind == "worker_placement"
                && entry.status == "completed"
                && entry.request.get("isolation").and_then(Value::as_str) == Some("worktree")
        })
        .filter_map(|entry| entry.result)
        .filter_map(|result| {
            result
                .get("path")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect::<Vec<_>>();
    let result = serde_json::json!({"paths": paths});
    state
        .complete_workflow_journal_entry(entry_id, result.clone())
        .await
        .map_err(|error| error.to_string())?;
    Ok(result)
}

#[cfg(test)]
mod tests;
