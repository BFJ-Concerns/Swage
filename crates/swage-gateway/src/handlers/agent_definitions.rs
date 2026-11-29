//! Agent definitions: the stored ones of a scope and their creation, update
//! and deletion, and the effective set a session would be offered.

use axum::extract::{Query, State};
use uuid::Uuid;

use swage_core::GatewayError;
use swage_protocol::hosting::{
    AgentDefinitionListResponse, AgentDefinitionMutationResponse, AgentDefinitionResponse,
    AgentDefinitionScopeQuery, CreateAgentDefinitionRequest, EffectiveAgentDefinitionListResponse,
    EffectiveAgentDefinitionResponse, EffectiveAgentDefinitionSourceScope,
    UpdateAgentDefinitionRequest,
};

use crate::{
    error::{ApiError, Json, Path},
    state::AppState,
};

fn agent_definition_response(
    definition: swage_storage::AgentDefinition,
) -> AgentDefinitionResponse {
    AgentDefinitionResponse {
        id: definition.id,
        topic_id: definition.topic_id,
        display_name: definition.display_name,
        description: definition.description,
        instructions: definition.instructions,
        model_id: definition.model_id,
        tool_permissions: definition.tool_permissions,
        skills: definition.skills,
        output_schema: definition.output_schema,
        output_max_retries: definition.output_max_retries,
        created_at: definition.created_at,
        updated_at: definition.updated_at,
    }
}

pub async fn list_agent_definitions(
    State(state): State<AppState>,
    Query(query): Query<AgentDefinitionScopeQuery>,
) -> Result<Json<AgentDefinitionListResponse>, ApiError> {
    let definitions = state
        .storage
        .list_agent_definitions(query.topic_id)
        .await
        .map_err(GatewayError::from)?
        .into_iter()
        .map(agent_definition_response)
        .collect();
    Ok(Json(AgentDefinitionListResponse { definitions }))
}

pub async fn list_effective_agent_definitions(
    State(state): State<AppState>,
    Path(topic_id): Path<Uuid>,
) -> Result<Json<EffectiveAgentDefinitionListResponse>, ApiError> {
    effective_agent_definitions_for_scope(&state, topic_id).await
}

/// `GET /api/agent-definitions` — the agent definitions a session started
/// without a topic can run under: the global definitions and the built-in
/// default, resolved against the general scope.
pub async fn list_general_agent_definitions(
    State(state): State<AppState>,
) -> Result<Json<EffectiveAgentDefinitionListResponse>, ApiError> {
    let general = state
        .topic_store
        .general_scope()
        .await
        .map_err(GatewayError::from)?;
    effective_agent_definitions_for_scope(&state, general.id).await
}

async fn effective_agent_definitions_for_scope(
    state: &AppState,
    scope_id: Uuid,
) -> Result<Json<EffectiveAgentDefinitionListResponse>, ApiError> {
    let definitions = crate::service::effective_agent_definitions(state.storage.as_ref(), scope_id)
        .await?
        .into_iter()
        .map(effective_agent_definition_response)
        .collect();
    Ok(Json(EffectiveAgentDefinitionListResponse { definitions }))
}

fn effective_agent_definition_response(
    effective: crate::service::EffectiveAgentDefinition,
) -> EffectiveAgentDefinitionResponse {
    let definition = effective.definition;
    let source_scope = if effective.is_builtin {
        EffectiveAgentDefinitionSourceScope::BuiltIn
    } else if definition.topic_id.is_some() {
        EffectiveAgentDefinitionSourceScope::Topic
    } else {
        EffectiveAgentDefinitionSourceScope::Global
    };
    EffectiveAgentDefinitionResponse {
        id: definition.id,
        display_name: definition.display_name,
        description: definition.description,
        instructions: definition.instructions,
        model_id: definition.model_id,
        tool_permissions: definition.tool_permissions,
        skills: definition.skills,
        output_schema: definition.output_schema,
        output_max_retries: definition.output_max_retries,
        is_builtin: effective.is_builtin,
        selectable: effective.selectable,
        source_scope,
    }
}

fn new_agent_definition(
    id: String,
    request: UpdateAgentDefinitionRequest,
) -> swage_storage::NewAgentDefinition {
    swage_storage::NewAgentDefinition {
        id,
        topic_id: request.topic_id,
        display_name: request.display_name,
        description: request.description,
        instructions: request.instructions,
        model_id: request.model_id,
        tool_permissions: request.tool_permissions,
        skills: request.skills,
        output_schema: request.output_schema,
        output_max_retries: request.output_max_retries,
    }
}

fn mutation_response(
    change: crate::service::AgentDefinitionChange,
) -> AgentDefinitionMutationResponse {
    AgentDefinitionMutationResponse {
        agent_id: change.agent_id,
        topic_id: change.topic_id,
        summary: change.summary,
    }
}

pub async fn create_agent_definition(
    State(state): State<AppState>,
    Json(request): Json<CreateAgentDefinitionRequest>,
) -> Result<Json<AgentDefinitionMutationResponse>, ApiError> {
    let _write = state.agent_definition_writes.lock().await;
    let definition = new_agent_definition(
        request.id,
        UpdateAgentDefinitionRequest {
            topic_id: request.topic_id,
            display_name: request.display_name,
            description: request.description,
            instructions: request.instructions,
            model_id: request.model_id,
            tool_permissions: request.tool_permissions,
            skills: request.skills,
            output_schema: request.output_schema,
            output_max_retries: request.output_max_retries,
        },
    );
    let change =
        crate::service::upsert_agent_definition(&state, definition, "operator_http", None).await?;
    Ok(Json(mutation_response(change)))
}

pub async fn update_agent_definition(
    State(state): State<AppState>,
    Path(agent_id): Path<String>,
    Json(request): Json<UpdateAgentDefinitionRequest>,
) -> Result<Json<AgentDefinitionMutationResponse>, ApiError> {
    let _write = state.agent_definition_writes.lock().await;
    let change = crate::service::upsert_agent_definition(
        &state,
        new_agent_definition(agent_id, request),
        "operator_http",
        None,
    )
    .await?;
    Ok(Json(mutation_response(change)))
}

pub async fn delete_agent_definition(
    State(state): State<AppState>,
    Path(agent_id): Path<String>,
    Query(query): Query<AgentDefinitionScopeQuery>,
) -> Result<Json<AgentDefinitionMutationResponse>, ApiError> {
    let _write = state.agent_definition_writes.lock().await;
    let change = crate::service::delete_agent_definition(
        &state,
        &agent_id,
        query.topic_id,
        "operator_http",
        None,
    )
    .await?;
    Ok(Json(mutation_response(change)))
}

#[cfg(test)]
mod tests;
