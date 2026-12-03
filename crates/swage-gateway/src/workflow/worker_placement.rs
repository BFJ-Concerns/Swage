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
use uuid::Uuid;

use crate::state::AppState;
use crate::turn::{
    ResolvedWorkerDirectory, reauthorise_session_worker_placement,
    resolve_authorised_worker_directory,
};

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

pub(super) fn runtime_placement_from_directory(
    placement: ResolvedWorkerDirectory,
) -> ResolvedWorkerPlacement {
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
        workspace_grant: None,
        special_authority: None,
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
) -> Result<Option<ResolvedWorkerPlacement>, String> {
    let inherited_worker_placement = match inherited_worker_placement {
        Some(placement) => {
            Some(reauthorise_worker_for_run(state, run_id, topic_id, placement.clone()).await?)
        }
        None => None,
    };
    let request = serde_json::json!({"cwd": cwd, "isolation": isolation});
    let hash = journal_args_hash(&request);
    #[cfg(target_os = "linux")]
    if let Some(policy) = &state.operator_policy
        && let Some(directory) = policy
            .database
            .workflow_directory(run_id, topic_id, current_seq)
            .map_err(|error| error.to_string())?
    {
        let existing = replay
            .get(current_seq as usize)
            .ok_or("missing worktree journal entry")?;
        if existing.kind != "worker_placement" || existing.args_hash != hash {
            return Err("NondeterministicReplayError".into());
        }
        let binding = policy
            .database
            .worktree(run_id, current_seq)
            .map_err(|error| error.to_string())?
            .ok_or("missing protected worktree record")?;
        let base = binding.base_commit.clone();
        let restored = state
            .worktree_host
            .restore(
                run_id,
                current_seq,
                &binding.repo,
                &binding.path(),
                base.clone(),
            )
            .await?;
        let mut placement = runtime_placement_from_directory(directory);
        placement.path = restored.path.to_string_lossy().into_owned();
        placement.worktree_seq = Some(current_seq);
        placement.worktree_base_commit = base;
        return Ok(Some(placement));
    }
    let existing = replay.get(current_seq as usize);
    if let Some(entry) = existing {
        if entry.kind != "worker_placement" || entry.args_hash != hash {
            Err("NondeterministicReplayError".into())
        } else if entry.status == "completed" {
            if state.operator_policy.is_some() {
                return Err("missing protected worktree placement".into());
            }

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
            let restored = state
                .worktree_host
                .restore(
                    run_id,
                    current_seq,
                    std::path::Path::new(&placement.authority_path),
                    std::path::Path::new(&placement.path),
                    placement.worktree_base_commit.clone(),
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
                inherited_worker_placement.as_ref(),
                cwd.as_deref(),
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
                    inherited_worker_placement.as_ref(),
                    cwd.as_deref(),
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
            Some(reauthorise_worker_for_run(state, run_id, topic_id, placement.clone()).await?)
        }
        None => None,
    };
    let request = serde_json::json!({"cwd": cwd, "isolation": null});
    let hash = journal_args_hash(&request);
    let existing = replay.get(current_seq as usize);
    if let Some(entry) = existing {
        if entry.kind != "worker_placement" || entry.args_hash != hash {
            Err("NondeterministicReplayError".into())
        } else if entry.status == "completed" {
            if let Some(policy) = &state.operator_policy {
                let protected = policy
                    .database
                    .workflow_directory(run_id, topic_id, current_seq)
                    .map_err(|error| error.to_string())?
                    .ok_or("missing protected worker directory")?;
                return Ok(Some(runtime_placement_from_directory(protected)));
            }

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
                current_seq,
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
                    current_seq,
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
                if let Some(policy) = &state.operator_policy
                    && !policy
                        .database
                        .owns_workflow_worker(run_id, session_ref.session_id, session_ref.thread_id)
                        .map_err(|error| error.to_string())?
                {
                    return Err(
                        "continued session is outside the run's protected worker bindings".into(),
                    );
                }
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
                    reauthorise_worker_for_run(state, run_id, topic_id, placement.clone())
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

async fn reauthorise_worker_for_run(
    state: &AppState,
    run: Uuid,
    topic: Uuid,
    placement: ResolvedWorkerPlacement,
) -> Result<ResolvedWorkerPlacement, String> {
    if let Some(policy) = &state.operator_policy {
        let mut placement = placement;
        let directory = policy
            .database
            .workflow_directory_for(run, topic, &placement.path, placement.authority_context_id)
            .map_err(|error| error.to_string())?;
        placement.can_write = directory.can_write;
        placement.authority_path = directory.authority_path.to_string_lossy().into_owned();
        return Ok(placement);
    }
    reauthorise_recorded_worker_placement(state, topic, placement).await
}

fn inherited_directory(
    state: &AppState,
    run: Uuid,
    topic: Uuid,
    inherited: Option<&ResolvedWorkerPlacement>,
) -> Result<Option<ResolvedWorkerDirectory>, String> {
    match (&state.operator_policy, inherited) {
        (Some(policy), _) => policy
            .database
            .workflow_inherited(run, topic)
            .map_err(|error| error.to_string()),
        (None, inherited) => Ok(inherited.map(worker_placement_directory)),
    }
}

async fn reauthorise_recorded_worker_placement(
    state: &AppState,
    topic_id: Uuid,
    mut placement: ResolvedWorkerPlacement,
) -> Result<ResolvedWorkerPlacement, String> {
    let authority = resolve_authorised_worker_directory(
        state,
        topic_id,
        placement.authority_context_id,
        None,
        None,
        None,
        &placement.authority_path,
    )
    .await
    .map_err(|error| format!("WorkerPlacementError: {error}"))?;
    placement.authority_path = authority.path.to_string_lossy().into_owned();
    placement.can_write = authority.can_write;
    Ok(placement)
}

async fn complete_worker_placement(
    state: &AppState,
    run_id: Uuid,
    topic_id: Uuid,
    seq: u64,
    entry_id: Uuid,
    inherited_worker_placement: Option<&ResolvedWorkerPlacement>,
    cwd: Option<&str>,
) -> Result<Option<ResolvedWorkerPlacement>, String> {
    let repo = cwd.ok_or_else(|| {
        "WorkerPlacementError: isolation=worktree requires cwd to name the git repository"
            .to_string()
    })?;
    let inherited_worker_placement =
        inherited_directory(state, run_id, topic_id, inherited_worker_placement)?;
    let repo = match resolve_authorised_worker_directory(
        state,
        topic_id,
        run_id,
        None,
        None,
        inherited_worker_placement.as_ref(),
        repo,
    )
    .await
    {
        Ok(repo) => repo,
        Err(error) => {
            let error = format!("WorkerPlacementError: {error}");
            let _ = state.fail_workflow_journal_entry(entry_id, &error).await;
            return Err(error);
        }
    };
    match state
        .worktree_host
        .provision_worker(run_id, seq, topic_id, &repo)
        .await
    {
        Ok(worktree) => {
            #[cfg(target_os = "linux")]
            if let Some(policy) = &state.operator_policy {
                let mut bound = repo.clone();
                bound.path = worktree.path.clone();
                bound.special_authority =
                    Some(crate::turn::WorkerDirectoryAuthority::Worktree { owner: run_id, seq });
                policy
                    .database
                    .bind_workflow_directory(run_id, topic_id, seq, &bound)
                    .map_err(|error| error.to_string())?;
            }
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
        Err(error) => {
            let _ = state.fail_workflow_journal_entry(entry_id, &error).await;
            Err(error)
        }
    }
}

async fn complete_worker_directory_resolution(
    state: &AppState,
    topic_id: Uuid,
    context_id: Uuid,
    seq: u64,
    entry_id: Uuid,
    inherited_worker_placement: Option<&ResolvedWorkerPlacement>,
    cwd: &str,
) -> Result<Option<ResolvedWorkerPlacement>, String> {
    let inherited_worker_placement =
        inherited_directory(state, context_id, topic_id, inherited_worker_placement)?;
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
            if let Some(policy) = &state.operator_policy {
                policy
                    .database
                    .bind_workflow_directory(context_id, topic_id, seq, &directory)
                    .map_err(|error| error.to_string())?;
            }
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
