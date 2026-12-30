//! The HTTP surface for a topic's saved workflow scripts: creating,
//! listing, reading and updating them, and the wire form of a script.
//! Listing shows every effective workflow; a carried one is read-only.

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::{
    CreateWorkflowScriptRequest, UpdateWorkflowScriptRequest, WorkflowArgumentContract,
    WorkflowScript, WorkflowScriptDetail, WorkflowScriptListResponse,
};
use uuid::Uuid;

use super::internal;
use super::resolution::{
    EffectiveWorkflow, discover_skills_for_reader, list_effective_workflows, resolve_workflow_by_id,
};

use crate::config_change::RouteCaller;
use crate::error::{ApiError, Json, Path};
use crate::state::AppState;

fn effective_script_wire(workflow: EffectiveWorkflow) -> WorkflowScript {
    WorkflowScript {
        id: workflow.id,
        topic_id: workflow.topic_id,
        name: workflow.name,
        description: workflow.description,
        head_version: workflow.head_version,
        carrying_skill: workflow.carrying_skill,
        has_delivery_grant: workflow.delivery_grant.is_some(),
        has_captured_sources_grant: workflow.captured_sources_grant,
        argument_contract: argument_contract(workflow.argument_schema),
        created_at: workflow.created_at,
        updated_at: workflow.updated_at,
    }
}

fn argument_contract(schema: Option<Value>) -> WorkflowArgumentContract {
    match schema {
        Some(schema) => WorkflowArgumentContract::Declared { schema },
        None => WorkflowArgumentContract::Unconstrained,
    }
}

pub async fn create_script(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(topic_id): Path<Uuid>,
    Json(request): Json<CreateWorkflowScriptRequest>,
) -> Result<Json<WorkflowScript>, ApiError> {
    state
        .topic_store
        .get(topic_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("topic", topic_id))?;
    let _write = state.workflow_script_writes.lock().await;
    let change = crate::service::create_workflow_script(
        &state,
        crate::service::WorkflowScriptDraft {
            topic_id,
            name: request.name,
            description: request.description,
            source: request.source,
            delivery_grant: request.delivery_grant,
            captured_sources_grant: request.captured_sources_grant.unwrap_or_default(),
            authoring_session_id: None,
            limits: caller.limits().await,
        },
        OPERATOR_SURFACE,
        None,
    )
    .await
    .map_err(ApiError::from)?;
    changed_script(&state, &caller, change.script_id).await
}

/// `GET /api/topics/:id/workflow-scripts` — the workflows a start in the
/// topic can name. An agent is listed the ones it would start itself, those
/// its own skills carry included.
pub async fn list_scripts(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(topic_id): Path<Uuid>,
) -> Result<Json<WorkflowScriptListResponse>, ApiError> {
    state
        .topic_store
        .get(topic_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("topic", topic_id))?;
    let skills = discover_skills_for_reader(&state, topic_id, calling_agent(&caller))
        .await
        .map_err(internal)?;
    let scripts = list_effective_workflows(&state, topic_id, &skills)
        .await
        .map_err(internal)?
        .into_iter()
        .map(effective_script_wire)
        .collect();
    Ok(Json(WorkflowScriptListResponse { scripts }))
}

pub(crate) async fn list_scripts_for_session(
    state: &AppState,
    session_id: Uuid,
) -> Result<WorkflowScriptListResponse, String> {
    let session = state
        .storage
        .get_session(session_id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("session {session_id} was not found"))?;
    let skills = crate::skill::discover_available_for_session(state, session_id).await?;
    let scripts = list_effective_workflows(state, session.topic_id, &skills)
        .await?
        .into_iter()
        .map(effective_script_wire)
        .collect();
    Ok(WorkflowScriptListResponse { scripts })
}

/// The agent a reading of scripts resolves for, where an agent asks.
fn calling_agent(caller: &RouteCaller) -> Option<&str> {
    caller.agent().map(|agent| agent.agent_id.as_ref())
}

/// The workflow `id` resolves to now, as `caller` starting it would run it.
async fn resolve_script(
    state: &AppState,
    caller: &RouteCaller,
    id: Uuid,
) -> Result<EffectiveWorkflow, ApiError> {
    resolve_workflow_by_id(state, id, calling_agent(caller))
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("workflow script", id))
}

/// `GET /api/workflow-scripts/:id` — a saved workflow with the script it
/// runs, so that whoever changes it can start from what is saved.
pub async fn get_script(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
) -> Result<Json<WorkflowScriptDetail>, ApiError> {
    let mut workflow = resolve_script(&state, &caller, id).await?;
    let source = std::mem::take(&mut workflow.source);
    Ok(Json(WorkflowScriptDetail {
        script: effective_script_wire(workflow),
        source,
    }))
}

/// The workflow as a change to it answers: without its script, which the
/// caller has just sent.
async fn changed_script(
    state: &AppState,
    caller: &RouteCaller,
    id: Uuid,
) -> Result<Json<WorkflowScript>, ApiError> {
    Ok(Json(effective_script_wire(
        resolve_script(state, caller, id).await?,
    )))
}

pub async fn update_script(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
    Json(request): Json<UpdateWorkflowScriptRequest>,
) -> Result<Json<WorkflowScript>, ApiError> {
    let workflow = resolve_script(&state, &caller, id).await?;
    if workflow.immutable {
        return Err(ApiError::conflict(
            "carried and built-in workflow scripts are immutable; create a same-named workflow in the topic to customise it".into(),
        ));
    }
    let _write = state.workflow_script_writes.lock().await;
    crate::service::update_workflow_script(
        &state,
        id,
        crate::service::WorkflowScriptEdit {
            description: request.description,
            source: request.source,
            delivery_grant: request.delivery_grant,
            captured_sources_grant: request.captured_sources_grant,
            authoring_session_id: None,
            limits: caller.limits().await,
        },
        OPERATOR_SURFACE,
        None,
    )
    .await
    .map_err(ApiError::from)?;
    changed_script(&state, &caller, id).await
}

/// The surface name an operator's own change is recorded under.
const OPERATOR_SURFACE: &str = "operator_http";

#[cfg(test)]
mod shipped_start_tests;
#[cfg(test)]
mod tests;
