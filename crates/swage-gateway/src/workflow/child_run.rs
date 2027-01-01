//! A workflow a script composes as a child run.
//!
//! The child is a run of its own, found again by its parent and position
//! when the parent replays, so it is resumed and never started twice; its
//! return value is the parent's journalled result.

use serde_json::Value;
use swage_protocol::client::workflow::WorkflowRunCancellation;
use swage_storage::{NewWorkflowRun, WorkflowRunModels, WorkflowRunRecord};
use swage_workflow::{WorkflowCallRequest, engine_version};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::engine_supervision::{ActiveWorkflowRun, launch_existing_run};
use super::internal;
use super::resolution::{EffectiveWorkflow, discover_skills_for_topic, resolve_workflow_by_name};
use super::resumption::ResumeFailure;
use super::start::{check_workflow_arguments, source_hash};

use crate::error::ApiError;
use crate::{state::AppState, turn::Limits};

/// Who a child run's cancellation names when its parent was cancelled.
pub(super) const PARENT_CANCELLATION_SOURCE: &str = "parent run cancelled";

/// Runs a parent's `workflow()` call as a real child run and journals its
/// final output. Recovery is by parentage, not re-execution: a child the
/// parent already started is found via (parent_run_id, parent_seq) and its
/// recorded outcome is used — resumed if interrupted, never duplicated.
pub(super) async fn complete_workflow_call_entry(
    state: &AppState,
    parent_run_id: Uuid,
    topic_id: Uuid,
    entry_id: Uuid,
    parent_seq: u64,
    request: WorkflowCallRequest,
    cancellation: CancellationToken,
    admission: Option<AdmittedChildWorkflow>,
) -> Result<Value, String> {
    let parent = state
        .storage
        .get_workflow_run(parent_run_id)
        .await
        .map_err(|error| error.to_string())?;
    let existing_child = state
        .storage
        .find_child_workflow_run(parent_run_id, parent_seq)
        .await
        .map_err(|error| error.to_string())?;
    let generation = state
        .active_workflow_runs
        .lock()
        .await
        .get(&parent_run_id)
        .cloned();
    if request.specialist_request.is_some()
        && let Some(parent) = &generation
    {
        parent.note_specialist_child(parent_seq);
    }
    let halted = || {
        cancellation.is_cancelled()
            || generation
                .as_ref()
                .is_some_and(ActiveWorkflowRun::dispatch_closed)
    };
    if halted() {
        return Err("WorkflowCancelledError: parent run halted".into());
    }
    let child = match existing_child {
        Some(child) => match child.state.as_str() {
            "completed" => child,
            // A parked child owed an ending, one it reached or a Stop's, is
            // ended with it. The wait below then reads it.
            "parked" => {
                if let Some(owed) = super::resumption::owed_ending(state, &child)
                    .await
                    .map_err(|error| error.message().to_owned())?
                    && let Err(error) =
                        super::resumption::end_owed_ending(state, &child, owed).await
                {
                    tracing::warn!(child_run_id = %child.id, error = error.message(), "could not end a stopped child run");
                }
                child
            }
            // An interrupted child is taken up as any run is: ended where it
            // is owed an ending, and otherwise resumed from its own recorded
            // version, not the script's current one. Where another has moved
            // it first, or this could not be written, the wait below sees
            // what became of it, the wake pass trying again.
            "interrupted" => {
                match super::resumption::resume_record(state.clone(), child.clone()).await {
                    Ok(_) => {}
                    Err(ResumeFailure::TryAgain(error)) => {
                        tracing::warn!(child_run_id = %child.id, error = error.message(), "could not take a child run up again; waiting for it");
                    }
                    Err(ResumeFailure::NotResumable(error)) => {
                        return refuse(state, entry_id, error.message().to_owned()).await;
                    }
                }
                child
            }
            _ => child,
        },
        None => {
            let AdmittedChildWorkflow { script, models } = match admission {
                Some(admitted) => admitted,
                None => {
                    let admission =
                        match find_composed_workflow(state, parent_run_id, topic_id, &request)
                            .await?
                        {
                            Some(script) => {
                                admit_child_workflow(
                                    state,
                                    parent_run_id,
                                    topic_id,
                                    &request,
                                    script,
                                )
                                .await?
                            }
                            None => Err(missing_composed_workflow(&request.name)),
                        };
                    match admission {
                        Ok(admitted) => admitted,
                        Err(refusal) => return refuse(state, entry_id, refusal).await,
                    }
                }
            };
            let inline_identity = script.inline_identity();
            // The child is held to what holds its parent, and to what holds
            // the script it runs.
            let limits = Limits::from_stored(
                parent
                    .as_ref()
                    .and_then(|parent| parent.limits_handed_on.as_ref()),
            )
            .map_err(|error| error.to_string())?;
            let held = script
                .hold(state, topic_id, &limits)
                .await
                .map_err(|error| error.to_string())?;
            let limits = limits.within(held.limits);
            let kept = crate::work_behind::Dispatch::FROM_NO_SESSION
                .of_script(held.by)
                .record();
            let parent_budget = parent
                .as_ref()
                .map(|parent| parent.budget.clone())
                .unwrap_or_else(|| serde_json::json!({}));
            #[cfg(test)]
            super::staged_pauses::workflow_pause_test_hook::pause(
                super::staged_pauses::PAUSE_BEFORE_CHILD_CREATION,
                parent_run_id,
            )
            .await;
            // Resolving the script and its permissions can outlast the
            // parent. Its intent can be retried on a gateway restart.
            if halted() {
                return Err("WorkflowCancelledError: parent run halted".into());
            }
            let record = state
                .storage
                .record_workflow_run(
                    NewWorkflowRun {
                        models,
                        topic_id,
                        parent_run_id: Some(parent_run_id),
                        parent_seq: Some(parent_seq),
                        dispatching_session_id: None,
                        script_version_id: script.script_version_id,
                        inline_workflow_id: inline_identity.as_ref().map(|identity| identity.id),
                        inline_workflow_name: inline_identity
                            .as_ref()
                            .map(|identity| identity.name.clone()),
                        inline_workflow_version: inline_identity.map(|identity| identity.version),
                        carrying_skill: script.carrying_skill.clone(),
                        task: script.task.clone(),
                        source: script
                            .script_version_id
                            .is_none()
                            .then(|| script.source.clone()),
                        source_hash: source_hash(&script.source),
                        args: request.args,
                        // The child inherits the parent's limits rather than
                        // running unbounded. Coarse — each child gets the full
                        // allowance again rather than drawing down a shared
                        // pool — but confinement flows down, which is what the
                        // budget contract promises.
                        budget: parent_budget,
                        engine_version: engine_version(),
                        // Confinement flows down here too: the child's workers
                        // stay bounded by whatever context dispatched the parent.
                        dispatch_bound_agent_ids: parent
                            .as_ref()
                            .map(|parent| parent.dispatch_bound_agent_ids.clone())
                            .unwrap_or_default(),
                        dispatch_bound_task_definition_ids: parent
                            .as_ref()
                            .map(|parent| parent.dispatch_bound_task_definition_ids.clone())
                            .unwrap_or_default(),
                        workflow_call_tools: parent
                            .as_ref()
                            .and_then(|parent| parent.workflow_call_tools.clone()),
                        inherited_worker_placement: parent
                            .and_then(|parent| parent.inherited_worker_placement),
                        limits_handed_on: limits.stored(),
                    },
                    None,
                    kept,
                )
                .await
                .map_err(|error| error.to_string())?;
            if let Err(error) = launch_existing_run(
                state.clone(),
                record.clone(),
                script.source.clone(),
                script.delivery_grant.clone(),
            )
            .await
            {
                return refuse(state, entry_id, error.message().to_owned()).await;
            }
            record
        }
    };
    let record = loop {
        let record = state
            .storage
            .get_workflow_run(child.id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "child workflow run disappeared".to_string())?;
        // A child waiting for a wake can have lost its script too.
        if crate::tool::workflow_run_status::never_goes_on(&record) {
            break record;
        }
        tokio::select! {
            () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            () = cancellation.cancelled() => {
                // The gateway stopping halts the child as it halts the
                // parent, and both resume at the next start: the child is
                // not the parent's to cancel then.
                if state.workflow_shutdown.is_cancelled() {
                    return Err("WorkflowCancelledError: the gateway is stopping".into());
                }
                stop_child_of_stopped_parent(state, child.id).await;
                return Err("WorkflowCancelledError: parent run cancelled".into());
            }
        }
    };
    match record.state.as_str() {
        "completed" => {
            let output = record.final_output.unwrap_or(Value::Null);
            state
                .complete_workflow_journal_entry(entry_id, output.clone())
                .await
                .map_err(|error| error.to_string())?;
            Ok(output)
        }
        other => {
            let failure = format!(
                "WorkflowCompositionError: child workflow run {} {}: {}",
                record.id,
                other,
                record.error_message.unwrap_or_default()
            );
            refuse(state, entry_id, failure).await
        }
    }
}

/// Journal what the parent's script is told in place of a result. It may
/// catch this and go on, so a replay must tell it the same at the same point.
async fn refuse(state: &AppState, entry_id: Uuid, refusal: String) -> Result<Value, String> {
    state
        .fail_workflow_journal_entry(entry_id, &refusal)
        .await
        .map_err(|error| error.to_string())?;
    Err(refusal)
}

/// The Stop that ends `child` in its parent's name, where its parent has
/// been stopped or has ended. Nothing for a run no script composed.
pub(super) async fn stop_of_its_parent(
    state: &AppState,
    child: &WorkflowRunRecord,
) -> Result<Option<WorkflowRunCancellation>, ApiError> {
    let Some(parent_id) = child.parent_run_id else {
        return Ok(None);
    };
    let halted = state
        .active_workflow_runs
        .lock()
        .await
        .get(&parent_id)
        .is_some_and(ActiveWorkflowRun::is_stopped);
    let stopped_at = match state
        .storage
        .get_workflow_run(parent_id)
        .await
        .map_err(internal)?
    {
        Some(parent) => super::resumption::parent_stopped_at(state.storage.as_ref(), &parent)
            .await
            .map_err(internal)?,
        None => None,
    };
    Ok(stopped_at
        .or_else(|| halted.then(chrono::Utc::now))
        .map(parent_stop))
}

/// A Stop of a composed child in its parent's name.
pub(super) fn parent_stop(requested_at: chrono::DateTime<chrono::Utc>) -> WorkflowRunCancellation {
    WorkflowRunCancellation {
        source: PARENT_CANCELLATION_SOURCE.into(),
        session_id: None,
        actor: None,
        requested_at,
    }
}

/// Each pass has one attempt per child. A parked child that cannot
/// be written must not delay a different run's wake. The next pass finds
/// parked and interrupted runs by state, and working ones by generation.
pub(super) fn stop_children(
    state: &AppState,
    run_id: Uuid,
) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>> {
    Box::pin(async move {
        match unfinished_children(state, run_id).await {
            Ok(children) => {
                for child_id in children {
                    try_stop_child(state, child_id, &parent_stop(chrono::Utc::now())).await;
                }
            }
            Err(error) => {
                tracing::warn!(%run_id, %error, "could not read a stopped run's children; the wake pass will try again");
            }
        }
    })
}

pub(super) async fn stop_orphaned_generations(state: &AppState) {
    let ids: Vec<_> = state
        .active_workflow_runs
        .lock()
        .await
        .keys()
        .copied()
        .collect();
    for id in ids {
        let child = match state.storage.get_workflow_run(id).await {
            Ok(Some(child)) if child.state == "running" && child.parent_run_id.is_some() => child,
            Ok(_) => continue,
            Err(error) => {
                tracing::warn!(%id, %error, "could not check a running workflow's parent");
                continue;
            }
        };
        match stop_of_its_parent(state, &child).await {
            Ok(Some(stop)) => {
                try_stop_child(state, id, &stop).await;
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(%id, %error, "could not check whether a parent stopped"),
        }
    }
}

async fn unfinished_children(
    state: &AppState,
    run_id: Uuid,
) -> Result<Vec<Uuid>, swage_core::StorageError> {
    let mut children = Vec::new();
    for call in state.storage.list_workflow_journal(run_id).await? {
        if call.kind == "workflow_call"
            && let Some(child) = state
                .storage
                .find_child_workflow_run(run_id, call.seq)
                .await?
            && !crate::tool::workflow_run_status::never_goes_on(&child)
        {
            children.push(child.id);
        }
    }
    Ok(children)
}

pub(super) struct AdmittedChildWorkflow {
    script: EffectiveWorkflow,
    models: WorkflowRunModels,
}

/// Validate a child before recording it as work the gateway can start.
pub(super) async fn admit_child_workflow(
    state: &AppState,
    parent_run_id: Uuid,
    topic_id: Uuid,
    request: &WorkflowCallRequest,
    script: EffectiveWorkflow,
) -> Result<Result<AdmittedChildWorkflow, String>, String> {
    let refusal = |error| format!("WorkflowArgumentsError: {:?}: {error}", request.name);
    if let Err(error) = check_workflow_arguments(script.argument_schema.as_ref(), &request.args) {
        return Ok(Err(refusal(error)));
    }
    let model_context = state
        .storage
        .get_workflow_run(parent_run_id)
        .await
        .map_err(|error| error.to_string())?
        .map(|parent| WorkflowRunModels {
            inherited: parent.models.inherited,
            catalogue_scope: parent.models.catalogue_scope,
            inherited_scope: parent.models.inherited_scope,
            inherited_model: parent.models.inherited_model,
            graph_step: parent.models.graph_step,
            ..Default::default()
        })
        .unwrap_or_default();
    match super::staffing::capture_models(
        state,
        topic_id,
        &script.source,
        &request.args,
        model_context,
    )
    .await
    {
        Ok(models) => Ok(Ok(AdmittedChildWorkflow { script, models })),
        Err(error) if error.status().is_server_error() => Err(error.message().to_owned()),
        Err(error) => Ok(Err(refusal(error.message().to_owned()))),
    }
}

pub(super) async fn find_composed_workflow(
    state: &AppState,
    parent_run_id: Uuid,
    topic_id: Uuid,
    request: &WorkflowCallRequest,
) -> Result<Option<EffectiveWorkflow>, String> {
    let parent = state
        .storage
        .get_workflow_run(parent_run_id)
        .await
        .map_err(|error| error.to_string())?;
    let agent_id = parent
        .as_ref()
        .and_then(|run| run.dispatch_bound_agent_ids.last())
        .map(String::as_str);
    let skills = discover_skills_for_topic(state, topic_id, agent_id).await?;
    resolve_workflow_by_name(state, topic_id, &request.name, &skills).await
}

pub(super) fn missing_composed_workflow(name: &str) -> String {
    format!("WorkflowReferenceError: workflow script {name:?} was not found")
}

async fn try_stop_child(
    state: &AppState,
    child_id: Uuid,
    request: &WorkflowRunCancellation,
) -> bool {
    let error =
        match super::cancellation::cancel_workflow_run(state, child_id, request.clone()).await {
            Ok(_) => return true,
            Err(error) => error,
        };
    tracing::warn!(%child_id, error = error.message(), "could not write the Stop of a child run");
    if let Some(generation) = state.active_workflow_runs.lock().await.get(&child_id) {
        if !generation.is_stopped() {
            generation.request_stop(request.clone(), false);
        }
        return true;
    }
    false
}

#[cfg(test)]
mod tests;

/// The first pause before a parent's Stop of its child is tried again, and
/// the longest.
const CHILD_STOP_RETRY_FIRST: std::time::Duration = std::time::Duration::from_millis(100);
const CHILD_STOP_RETRY_LONGEST: std::time::Duration = std::time::Duration::from_secs(5);

/// Stop a cancelled parent's child as a person's Stop would, so a parked or
/// interrupted child is ended in its record and never wakes after its
/// parent has stopped. A running child whose Stop cannot be recorded is
/// halted all the same, its ending recording who stopped it. Any other
/// failure is tried again until it holds or the gateway stops; the parent's
/// own ending waits for it, being joined with the work it left behind, and
/// a later start ends the child through the wake pass, which never resumes
/// a child whose parent has ended or been stopped.
async fn stop_child_of_stopped_parent(state: &AppState, child_id: Uuid) {
    let request = parent_stop(chrono::Utc::now());
    let mut pause = CHILD_STOP_RETRY_FIRST;
    loop {
        if try_stop_child(state, child_id, &request).await {
            return;
        }
        tokio::select! {
            () = state.workflow_shutdown.cancelled() => return,
            () = tokio::time::sleep(pause) => {}
        }
        pause = (pause * 2).min(CHILD_STOP_RETRY_LONGEST);
    }
}
