//! Creating a run.
//!
//! A top-level run begins in `start_run`, which checks the budget and the
//! arguments, writes the run record and hands it to engine supervision. The
//! HTTP handlers for an inline and a saved run are here, with the saved
//! workflow a step of the turn runs and waits for. A child run a script
//! composes begins in `child_run`, its arguments checked by the same
//! `check_workflow_arguments` before its call is journalled.

use axum::extract::State;
use serde_json::Value;
use sha2::{Digest, Sha256};
use swage_protocol::client::workflow::{
    StartInlineWorkflowRunRequest, StartWorkflowRunRequest, WorkflowBudget, WorkflowRun,
};
use swage_storage::{
    NewWorkflowRun, WorkflowCatalogueScope, WorkflowRunModels, WorkflowRunWorkerPlacement,
};
use swage_workflow::engine_version;
use uuid::Uuid;

use super::budget::validate_budget;
use super::engine_supervision::launch_existing_run;
use super::internal;
use super::resolution::{InlineWorkflowIdentity, resolve_workflow_by_id};

use crate::error::{ApiError, Json, Path};
use crate::state::AppState;

/// Whether `args` satisfy the arguments a workflow declares, checked before
/// any run is created: by a top-level start, and by a script's
/// `workflow()` call starting a child. The error names where the arguments
/// break the schema.
pub(super) fn check_workflow_arguments(schema: Option<&Value>, args: &Value) -> Result<(), String> {
    let Some(schema) = schema else {
        return Ok(());
    };
    let validator = swage_core::json_schema_validator(schema)
        .map_err(|error| format!("workflow argument schema is invalid: {error}"))?;
    validator.validate(args).map_err(|error| {
        let location = error.instance_path().to_string();
        let field = if location.is_empty() {
            "arguments"
        } else {
            &location
        };
        format!("workflow arguments violate the declared schema at {field}: {error}")
    })
}

pub(super) fn source_hash(source: &str) -> String {
    Sha256::digest(source.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Run the saved workflow named `name` in the general scope with `args` and
/// wait for its result: a turn-graph step filled by a workflow. The run is
/// an ordinary run — recorded, budgeted, inspectable — whose return value
/// is the step's output; a run that does not complete within `wait`, or
/// ends any other way, is the step's failure.
pub(crate) async fn run_saved_workflow_for_slot(
    state: AppState,
    name: &str,
    args: Value,
    wait: std::time::Duration,
    session_id: Option<Uuid>,
    catalogue_topic_id: Option<Uuid>,
    inherited_model: Option<String>,
) -> Result<Value, String> {
    let general = state
        .topic_store
        .general_scope()
        .await
        .map_err(|error| error.to_string())?;
    let script = state
        .storage
        .list_workflow_scripts(general.id)
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|script| script.name == name)
        .ok_or_else(|| format!("no saved workflow named '{name}' in the general scope"))?;
    let workflow = resolve_workflow_by_id(&state, script.id, None)
        .await?
        .ok_or_else(|| format!("workflow '{name}' could not be resolved"))?;
    let catalogue_scope = match catalogue_topic_id {
        Some(topic_id) => Some(WorkflowCatalogueScope {
            topic_id,
            agent_id: match session_id {
                Some(id) => Some(
                    state
                        .storage
                        .get_session(id)
                        .await
                        .map_err(|error| error.to_string())?
                        .ok_or_else(|| format!("calling session {id} no longer exists"))?
                        .agent_id,
                ),
                None => None,
            },
        }),
        None => None,
    };
    let run = start_run(
        state.clone(),
        workflow.topic_id,
        session_id,
        workflow.script_version_id,
        workflow.inline_identity(),
        workflow.source.clone(),
        workflow.argument_schema.clone(),
        None,
        args,
        WorkflowBudget::default(),
        workflow.delivery_grant.clone(),
        workflow.carrying_skill.clone(),
        Vec::new(),
        Vec::new(),
        None,
        None,
        Some(WorkflowRunModels {
            catalogue_scope,
            inherited: inherited_model,
            ..Default::default()
        }),
    )
    .await
    .map_err(|error| error.to_string())?;
    let started = std::time::Instant::now();
    loop {
        let record = state
            .storage
            .get_workflow_run(run.id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("run {} vanished", run.id))?;
        match record.state.as_str() {
            "running" | "parked" => {}
            "completed" => return Ok(record.final_output.unwrap_or(Value::Null)),
            other => {
                return Err(format!(
                    "workflow '{name}' ended {other}: {}",
                    record.error_message.unwrap_or_default()
                ));
            }
        }
        if started.elapsed() >= wait {
            // The step has failed; the run does not outlive it — cancelled
            // so it neither holds a run slot nor delivers to no one later.
            if let Some(token) = state
                .active_workflow_runs
                .lock()
                .await
                .get(&run.id)
                .cloned()
            {
                token.cancel();
            }
            return Err(format!(
                "workflow '{name}' did not complete within {}s; the run {} is cancelled",
                wait.as_secs(),
                run.id
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

pub(super) async fn start_run(
    state: AppState,
    topic_id: Uuid,
    dispatching_session_id: Option<Uuid>,
    script_version_id: Option<Uuid>,
    inline_identity: Option<InlineWorkflowIdentity>,
    source: String,
    argument_schema: Option<Value>,
    task: Option<String>,
    args: Value,
    budget: WorkflowBudget,
    delivery_grant: Option<Value>,
    carrying_skill: Option<String>,
    dispatch_bound_agent_ids: Vec<String>,
    dispatch_bound_task_definition_ids: Vec<String>,
    workflow_call_tools: Option<Vec<String>>,
    inherited_worker_placement: Option<WorkflowRunWorkerPlacement>,
    model_context: Option<WorkflowRunModels>,
) -> Result<WorkflowRun, ApiError> {
    validate_budget(&budget)?;
    check_workflow_arguments(argument_schema.as_ref(), &args).map_err(ApiError::validation)?;
    // Each run owns a V8 isolate and an OS thread. Keep the default bound
    // explicit until workflow settings join the resolved configuration model.
    if state.active_workflow_runs.lock().await.len() >= 4 {
        return Err(ApiError::conflict(
            "workflow run limit reached (maximum 4 active runs)".into(),
        ));
    }
    let models = super::staffing::capture_models(
        &state,
        topic_id,
        &source,
        &args,
        model_context.unwrap_or_default(),
    )
    .await?;
    let record = state
        .storage
        .create_workflow_run(NewWorkflowRun {
            models,
            topic_id,
            parent_run_id: None,
            parent_seq: None,
            dispatching_session_id,
            script_version_id,
            inline_workflow_id: inline_identity.as_ref().map(|identity| identity.id),
            inline_workflow_name: inline_identity
                .as_ref()
                .map(|identity| identity.name.clone()),
            inline_workflow_version: inline_identity.map(|identity| identity.version),
            carrying_skill,
            task,
            source: script_version_id.is_none().then(|| source.clone()),
            source_hash: source_hash(&source),
            args,
            budget: serde_json::to_value(budget).map_err(internal)?,
            engine_version: engine_version(),
            dispatch_bound_agent_ids,
            dispatch_bound_task_definition_ids,
            workflow_call_tools,
            inherited_worker_placement,
        })
        .await
        .map_err(internal)?;
    launch_existing_run(state, record, source, delivery_grant).await
}

pub async fn start_inline_run(
    State(state): State<AppState>,
    Path(topic_id): Path<Uuid>,
    Json(request): Json<StartInlineWorkflowRunRequest>,
) -> Result<Json<WorkflowRun>, ApiError> {
    state
        .topic_store
        .get(topic_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("topic", topic_id))?;
    let meta = swage_workflow::script_meta(&request.source).map_err(|error| {
        ApiError::validation(format!("inline workflow has invalid metadata: {error}"))
    })?;
    Ok(Json(
        start_run(
            state,
            topic_id,
            None,
            None,
            None,
            request.source,
            meta.argument_schema,
            meta.task,
            request.args,
            request.budget.unwrap_or_default(),
            None,
            None,
            // Operator-started: no dispatch bound beyond each worker's own
            // resolved config.
            vec![],
            vec![],
            None,
            None,
            None,
        )
        .await?,
    ))
}

pub async fn start_saved_run(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<StartWorkflowRunRequest>,
) -> Result<Json<WorkflowRun>, ApiError> {
    let script = resolve_workflow_by_id(&state, id, None)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("workflow script", id))?;
    Ok(Json(
        start_run(
            state,
            script.topic_id,
            None,
            script.script_version_id,
            script.inline_identity(),
            script.source,
            script.argument_schema,
            script.task,
            request.args,
            request.budget.unwrap_or_default(),
            script.delivery_grant,
            script.carrying_skill,
            vec![],
            vec![],
            None,
            None,
            None,
        )
        .await?,
    ))
}

#[cfg(test)]
mod tests;
