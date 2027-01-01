//! Agent definitions: the stored ones of a scope and their creation, update
//! and deletion, and the effective set a session would be offered.

use std::collections::HashSet;

use axum::extract::{Query, State};
use uuid::Uuid;

use swage_core::GatewayError;
use swage_protocol::hosting::{
    AgentDefinitionListResponse, AgentDefinitionMutationResponse, AgentDefinitionResponse,
    AgentDefinitionScopeQuery, ConversationModelCatalogue, CreateAgentDefinitionRequest,
    EffectiveAgentDefinitionListResponse, EffectiveAgentDefinitionResponse,
    EffectiveAgentDefinitionSourceScope, ScheduleWithoutAgent, SessionStart,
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
        light_work: definition.light_work,
        created_at: definition.created_at,
        updated_at: definition.updated_at,
    }
}

pub async fn set_default_agent(
    State(state): State<AppState>,
    caller: crate::config_change::RouteCaller,
    Json(request): Json<swage_protocol::client::topic::SetDefaultAgentRequest>,
) -> Result<axum::http::StatusCode, ApiError> {
    crate::service::default_agent::save(
        &state,
        request.topic_id,
        request.agent_id,
        caller.config_change(),
    )
    .await?;
    Ok(axum::http::StatusCode::NO_CONTENT)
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
/// default, resolved against the general scope. The catalogue also covers
/// agents that own existing sessions there.
pub async fn list_general_agent_definitions(
    State(state): State<AppState>,
) -> Result<Json<EffectiveAgentDefinitionListResponse>, ApiError> {
    let general = state
        .topic_store
        .general_scope()
        .await
        .map_err(GatewayError::from)?;
    // The installation picker lists agents available in General but edits
    // the inherited default. Each topic picker reads its own override.
    let mut catalogue = effective_agent_definitions_for_scope(&state, general.id).await?;
    catalogue.0.default_agent = state.active_config().default_agent;
    Ok(catalogue)
}

async fn effective_agent_definitions_for_scope(
    state: &AppState,
    scope_id: Uuid,
) -> Result<Json<EffectiveAgentDefinitionListResponse>, ApiError> {
    let topic = state
        .topic_store
        .get(scope_id)
        .await
        .map_err(GatewayError::from)?
        .ok_or_else(|| ApiError::not_found("topic", scope_id))?;
    let scope = topic.location();
    let running = state.active_config();
    let tools = state.tool_names();
    let mut definitions: Vec<_> =
        crate::service::effective_agent_definitions(state.storage.as_ref(), scope_id)
            .await?
            .into_iter()
            .map(|effective| {
                let config = crate::turn::load_session_config_from_root(
                    &state.config_root,
                    running.clone(),
                    &scope,
                    &effective.definition.id,
                )
                .map(|config| {
                    crate::turn::apply_agent_definition(
                        config,
                        &effective.definition,
                        &running,
                        &tools,
                    )
                });
                let tools_without_effect = config
                    .as_ref()
                    .map(|config| config.tools_without_effect.clone())
                    .unwrap_or_default();
                let session_start = session_start(&config);
                effective_agent_definition_response(
                    effective,
                    tools_without_effect,
                    session_start,
                    config
                        .as_ref()
                        .map(|cfg| {
                            crate::turn::ToolRuleSources::new(cfg, &running)
                                .unmatched_denials(&tools)
                        })
                        .unwrap_or_default(),
                    Some(conversation_model_catalogue(config)),
                )
            })
            .collect();
    let choice = crate::service::default_agent::choice(state, &topic).await?;
    for definition in &mut definitions {
        definition.is_default = definition.selectable && definition.id == choice.effective;
    }
    // A session can outlive its agent definition, and workflow workers
    // can have a session without one. Resolve their current file layers too.
    let mut known: HashSet<_> = definitions.iter().map(|agent| agent.id.clone()).collect();
    let sessions = state
        .storage
        .list_by_topic(scope_id)
        .await
        .map_err(GatewayError::from)?;
    for session in sessions {
        let id = session.agent_id;
        if !known.insert(id.clone()) {
            continue;
        }
        let config = crate::turn::load_session_config_from_root(
            &state.config_root,
            running.clone(),
            &scope,
            &id,
        );
        definitions.push(EffectiveAgentDefinitionResponse {
            display_name: id.clone(),
            id,
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: None,
            tools_without_effect: Vec::new(),
            unmatched_denials: config
                .as_ref()
                .map(|cfg| {
                    crate::turn::ToolRuleSources::new(cfg, &running).unmatched_denials(&tools)
                })
                .unwrap_or_default(),
            skills: Vec::new(),
            output_schema: None,
            output_max_retries: None,
            light_work: false,
            is_builtin: false,
            selectable: false,
            is_default: false,
            source_scope: if scope.is_general() {
                EffectiveAgentDefinitionSourceScope::Global
            } else {
                EffectiveAgentDefinitionSourceScope::Topic
            },
            session_start: session_start(&config),
            model_catalogue: Some(conversation_model_catalogue(config)),
        });
    }
    Ok(Json(EffectiveAgentDefinitionListResponse {
        definitions,
        default_agent: choice.configured,
    }))
}

fn effective_agent_definition_response(
    effective: crate::service::EffectiveAgentDefinition,
    tools_without_effect: Vec<swage_protocol::client::context::ToolWithoutEffect>,
    session_start: Option<SessionStart>,
    unmatched_denials: Vec<String>,
    model_catalogue: Option<ConversationModelCatalogue>,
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
        tools_without_effect,
        unmatched_denials,
        skills: definition.skills,
        output_schema: definition.output_schema,
        output_max_retries: definition.output_max_retries,
        light_work: definition.light_work,
        is_builtin: effective.is_builtin,
        selectable: effective.selectable,
        is_default: false,
        source_scope,
        session_start,
        model_catalogue,
    }
}

/// How a session opened with this agent starts, as `config` resolves it.
fn session_start(
    config: &Result<swage_config::ResolvedConfig, GatewayError>,
) -> Option<SessionStart> {
    let config = config.as_ref().ok()?;
    Some(SessionStart {
        permission_preset: config.permission_preset,
        ask_before_changes: config.ask_before_changes,
        sandbox_enabled: config.sandbox.enabled,
        questions_skipped: config.dangerously_skip_permissions,
    })
}

fn conversation_model_catalogue(
    config: Result<swage_config::ResolvedConfig, GatewayError>,
) -> ConversationModelCatalogue {
    match config {
        Ok(config) => {
            let mut switched_off: Vec<_> = config.models.withheld.keys().cloned().collect();
            switched_off.sort_unstable();
            let effort_choices = config
                .models
                .entries
                .iter()
                .map(|(key, model)| {
                    let choices = config
                        .providers
                        .entries
                        .get(&model.provider_id)
                        .map_or_else(
                            || swage_core::EffortCapability::None.choices(),
                            |provider| model.effort_choices(&provider.protocol),
                        );
                    (key.clone(), choices)
                })
                .collect();
            ConversationModelCatalogue {
                effort_choices,
                offered: config
                    .models
                    .entries
                    .into_iter()
                    .map(|(key, model)| {
                        let name = model.shown_name().unwrap_or(&key).to_owned();
                        (key, name)
                    })
                    .collect(),
                switched_off,
                default_model: (!config.models.default.is_empty()).then_some(config.models.default),
                configuration_error: None,
            }
        }
        Err(error) => ConversationModelCatalogue {
            offered: Default::default(),
            effort_choices: Default::default(),
            switched_off: Vec::new(),
            default_model: None,
            configuration_error: Some(error.to_string()),
        },
    }
}

fn new_agent_definition(
    id: String,
    request: UpdateAgentDefinitionRequest,
) -> swage_storage::NewAgentDefinition {
    swage_storage::NewAgentDefinition {
        light_work: request.light_work,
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
        schedules_without_agent: change
            .schedules_without_agent
            .into_iter()
            .map(|schedule| ScheduleWithoutAgent {
                id: schedule.id,
                message: schedule.message,
            })
            .collect(),
    }
}

/// Add an agent. An id its scope already has is refused, so that no agent
/// somebody made is replaced by a request to add one.
pub async fn create_agent_definition(
    State(state): State<AppState>,
    Json(request): Json<CreateAgentDefinitionRequest>,
) -> Result<Json<AgentDefinitionMutationResponse>, ApiError> {
    let _write = state.agent_definition_writes.lock().await;
    let taken = state
        .storage
        .list_agent_definitions(request.topic_id)
        .await
        .map_err(GatewayError::from)?
        .into_iter()
        .any(|definition| definition.id == request.id);
    if taken {
        return Err(ApiError::conflict(format!(
            "There is already an agent with the id '{0}' {1}, and it was left as it is. Choose another id, or change that agent with PUT /api/operator/agent-definitions/{0}.",
            request.id,
            if request.topic_id.is_some() {
                "in this topic"
            } else {
                "for every topic"
            },
        )));
    }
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
            light_work: request.light_work,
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
