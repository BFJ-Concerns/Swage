//! Agent-definition mutations: validate, apply through the store, record.
//!
//! The reference shape for a configuration mutation surface (see
//! `config_change.rs`): validation runs before any store touch, the apply
//! goes through the resource's own store, and the recorded change carries
//! the whole prior and new state of the definition.

use std::collections::BTreeMap;
use uuid::Uuid;

use swage_core::GatewayError;
use swage_storage::NewAgentDefinition;

use crate::config_change::{ConfigChange, record_config_change};
use crate::state::AppState;
use swage_storage::Storage;

/// The outcome a mutation surface reports: which definition changed and a
/// human-readable account of what happened. The full record is the audit
/// trail's.
pub struct AgentDefinitionChange {
    pub agent_id: String,
    pub topic_id: Option<Uuid>,
    pub summary: String,
    /// The schedules whose runs no longer start, because the agent they ran
    /// as was deleted and no other has its id where they run.
    pub schedules_without_agent: Vec<swage_storage::Schedule>,
}

/// A definition in a topic's effective registry.
pub struct EffectiveAgentDefinition {
    pub definition: NewAgentDefinition,
    pub is_builtin: bool,
    /// Whether the picker offers it for a new session. Every definition is,
    /// except a platform agent that runs only where the platform runs it —
    /// the memory curator, which keeps the operator's memory.
    pub selectable: bool,
}

/// The platform's memory curator: present and enabled on a fresh install,
/// never offered by the picker, holding `memory_read` and `memory_write`
/// and nothing else. The one shipped agent definition besides the default.
fn memory_curator_definition() -> NewAgentDefinition {
    NewAgentDefinition {
        light_work: false,
        id: crate::memory::MEMORY_CURATOR_AGENT_ID.into(),
        topic_id: None,
        display_name: "Memory curator".into(),
        description: "Records what the operator states into their memory, after a \
                      conversation falls quiet or on an instruction from Settings."
            .into(),
        instructions: crate::memory_curation::CURATOR_INSTRUCTIONS.into(),
        model_id: None,
        tool_permissions: Some(serde_json::json!({
            "allow": ["memory_read", "memory_write"],
            "deny": [],
            "bundles": {},
        })),
        skills: Vec::new(),
        output_schema: None,
        output_max_retries: None,
    }
}

/// Durable identity used by released sessions, grants, schedules and agent directories.
pub(crate) const BUILTIN_ASSISTANT_ID: &str = "gateway";

fn assistant_definition() -> NewAgentDefinition {
    NewAgentDefinition {
        light_work: false,
        id: BUILTIN_ASSISTANT_ID.into(),
        topic_id: None,
        display_name: "Assistant".into(),
        description: "A general assistant with no instructions of its own: its model and \
                      tools are the ones this installation's settings give a session."
            .into(),
        instructions: String::new(),
        model_id: None,
        tool_permissions: None,
        skills: Vec::new(),
        output_schema: None,
        output_max_retries: None,
    }
}

/// Resolve the single definition every runtime consumer should use.
///
/// Authored topic and global rows retain storage's established precedence.
/// The shipped `gateway` default is the only definition that exists without
/// a row: nothing else ships as a global definition (a shipped workflow's
/// roles live inside its script as bare dispatches).
pub async fn resolve_effective_agent_definition(
    storage: &dyn Storage,
    agent_id: &str,
    topic_id: Uuid,
) -> Result<Option<EffectiveAgentDefinition>, GatewayError> {
    if agent_id == "gateway" {
        return Ok(Some(EffectiveAgentDefinition {
            definition: assistant_definition(),
            is_builtin: true,
            selectable: true,
        }));
    }
    if agent_id == crate::memory::MEMORY_CURATOR_AGENT_ID {
        return Ok(Some(EffectiveAgentDefinition {
            definition: memory_curator_definition(),
            is_builtin: true,
            selectable: false,
        }));
    }
    Ok(storage
        .resolve_agent_definition(agent_id, topic_id)
        .await
        .map_err(GatewayError::from)?
        .map(stored_definition))
}

/// Resolve the names callers use for the built-in assistant and the starting agent.
/// A stored agent with either name keeps its identity. Existing sessions, agent
/// directories and grants continue to refer to the same durable id.
pub(crate) async fn agent_selector(
    storage: &dyn Storage,
    topic_id: Uuid,
    requested: &str,
    default: Option<&str>,
) -> Result<String, GatewayError> {
    if matches!(requested, "assistant" | "default")
        && storage
            .resolve_agent_definition(requested, topic_id)
            .await?
            .is_none()
    {
        return Ok(if requested == "default" {
            default.unwrap_or(BUILTIN_ASSISTANT_ID)
        } else {
            BUILTIN_ASSISTANT_ID
        }
        .to_owned());
    }
    Ok(requested.to_owned())
}

pub(crate) async fn admitted_agent_selector(
    state: &AppState,
    topic_id: Uuid,
    requested: &str,
) -> Result<String, GatewayError> {
    let default = if requested == "default" {
        let topic = state
            .topic_store
            .get(topic_id)
            .await?
            .ok_or(GatewayError::TopicNotFound { id: topic_id })?;
        Some(super::default_agent::choice(state, &topic).await?.effective)
    } else {
        None
    };
    let id = agent_selector(
        state.storage.as_ref(),
        topic_id,
        requested,
        default.as_deref(),
    )
    .await?;
    admit_named_agent(state.storage.as_ref(), &id, topic_id).await?;
    Ok(id)
}

/// Admit an agent a caller names to run in a topic — a new session, a
/// delegation, an agent message or a workflow agent call. The name must be
/// an agent id, visible to the topic, and selectable: the platform's own
/// curator runs only where the platform runs it. Admission comes before
/// anything reads the agent's files, so a name never becomes a path to an
/// unregistered directory.
pub async fn admit_named_agent(
    storage: &dyn Storage,
    agent_id: &str,
    topic_id: Uuid,
) -> Result<EffectiveAgentDefinition, GatewayError> {
    if !super::is_lowercase_identifier(agent_id) {
        return Err(GatewayError::ValidationError(format!(
            "{agent_id:?} is not an agent id: agent ids are lowercase ASCII letters, digits, and hyphens"
        )));
    }
    match resolve_effective_agent_definition(storage, agent_id, topic_id).await? {
        None => Err(GatewayError::ValidationError(format!(
            "no agent definition named '{agent_id}' is visible to this topic"
        ))),
        Some(definition) if !definition.selectable => Err(GatewayError::ValidationError(format!(
            "'{agent_id}' is the platform's own agent and runs only where the platform runs it"
        ))),
        Some(definition) => Ok(definition),
    }
}

/// Read the effective registry for a topic. Topic definitions shadow global
/// definitions with the same id; definitions from every other topic remain
/// invisible. The built-in definitions are available without a stored row.
pub async fn effective_agent_definitions(
    storage: &dyn Storage,
    topic_id: Uuid,
) -> Result<Vec<EffectiveAgentDefinition>, GatewayError> {
    agent_catalogue(storage, Some(topic_id)).await
}

/// A global choice cannot name an agent local to General or any other topic.
pub(crate) async fn agent_catalogue(
    storage: &dyn Storage,
    topic_id: Option<Uuid>,
) -> Result<Vec<EffectiveAgentDefinition>, GatewayError> {
    let mut effective = BTreeMap::new();
    for definition in storage
        .list_agent_definitions(None)
        .await
        .map_err(GatewayError::from)?
    {
        effective.insert(definition.id.clone(), stored_definition(definition));
    }
    if let Some(topic_id) = topic_id {
        for definition in storage
            .list_agent_definitions(Some(topic_id))
            .await
            .map_err(GatewayError::from)?
        {
            effective.insert(definition.id.clone(), stored_definition(definition));
        }
    }
    // `gateway` is a reserved creation selector whose behaviour is supplied
    // by shipped configuration, never by an authored registry row.
    effective.insert(
        "gateway".into(),
        EffectiveAgentDefinition {
            definition: assistant_definition(),
            is_builtin: true,
            selectable: true,
        },
    );
    // The curator is listed — the operator can read what runs over their
    // words — but never offered for a session.
    effective.insert(
        crate::memory::MEMORY_CURATOR_AGENT_ID.into(),
        EffectiveAgentDefinition {
            definition: memory_curator_definition(),
            is_builtin: true,
            selectable: false,
        },
    );
    Ok(effective.into_values().collect())
}

/// The tools `definition` names that an agent run under it in `scope` is not
/// given, each with why.
pub(crate) fn tools_without_effect(
    state: &AppState,
    scope: &swage_core::ScopeLocation,
    definition: &NewAgentDefinition,
) -> Result<Vec<swage_protocol::client::context::ToolWithoutEffect>, GatewayError> {
    let config = crate::turn::load_session_config(state, scope, &definition.id)?;
    Ok(crate::turn::apply_agent_definition(
        config,
        definition,
        &state.active_config(),
        &state.tool_names(),
    )
    .tools_without_effect)
}

pub(crate) fn stored_definition(
    definition: swage_storage::AgentDefinition,
) -> EffectiveAgentDefinition {
    EffectiveAgentDefinition {
        definition: NewAgentDefinition {
            light_work: definition.light_work,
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
        },
        is_builtin: false,
        selectable: true,
    }
}

/// Create or replace a durable agent definition, recorded.
pub async fn upsert_agent_definition(
    state: &AppState,
    definition: NewAgentDefinition,
    source: &str,
    session_id: Option<Uuid>,
) -> Result<AgentDefinitionChange, GatewayError> {
    let guard = state.config_updates.lock().await;
    upsert_agent_definition_locked(state, guard, definition, source, session_id).await
}

/// A partial update holds the same lock as a bundle rename from the
/// first read of the fields it will keep through recording the change.
pub(crate) async fn upsert_agent_definition_locked(
    state: &AppState,
    _guard: tokio::sync::MutexGuard<'_, ()>,
    mut definition: NewAgentDefinition,
    source: &str,
    session_id: Option<Uuid>,
) -> Result<AgentDefinitionChange, GatewayError> {
    validate_definition(&definition)?;
    if let Some(model_id) = &mut definition.model_id {
        *model_id = configured_model_key(state, model_id)?;
    }

    let prior = snapshot_definition(state, &definition.id, definition.topic_id).await?;
    let action_word = if prior.is_some() {
        "updated"
    } else {
        "created"
    };
    let scope = definition
        .topic_id
        .map_or_else(|| "globally".to_string(), |id| format!("in topic {id}"));
    let summary = format!("{action_word} agent definition '{}' {scope}", definition.id);

    let agent_id = definition.id.clone();
    let topic_id = definition.topic_id;
    state
        .storage
        .upsert_agent_definition(definition)
        .await
        .map_err(GatewayError::from)?;
    let new_state = snapshot_definition(state, &agent_id, topic_id).await?;

    let recorded = record_config_change(
        state,
        ConfigChange {
            entity_kind: "agent_definition",
            entity_id: &scoped_entity_id(&agent_id, topic_id),
            action: "upsert_agent_definition",
            source,
            session_id,
            summary: &summary,
            prior_state: prior,
            new_state,
        },
    )
    .await;
    let _ = state
        .broadcast
        .send(swage_protocol::client::websocket::ServerEvent::AgentDefinitionsChanged);
    recorded?;

    Ok(AgentDefinitionChange {
        agent_id,
        topic_id,
        summary,
        schedules_without_agent: Vec::new(),
    })
}

/// Store other tool rules for a definition and leave the rest of it. The
/// caller holds the configuration lock and records the change.
pub(crate) async fn replace_agent_tool_permissions(
    state: &AppState,
    definition: &swage_storage::AgentDefinition,
    permissions: serde_json::Value,
) -> Result<swage_storage::AgentDefinition, GatewayError> {
    let mut changed = stored_definition(definition.clone()).definition;
    changed.tool_permissions = Some(permissions);
    Ok(state.storage.upsert_agent_definition(changed).await?)
}

/// Remove a durable agent definition, recorded with the state it removed.
pub async fn delete_agent_definition(
    state: &AppState,
    agent_id: &str,
    topic_id: Option<Uuid>,
    source: &str,
    session_id: Option<Uuid>,
) -> Result<AgentDefinitionChange, GatewayError> {
    if agent_id.trim().is_empty() {
        return Err(GatewayError::ValidationError(
            "deleting a definition needs its agent id".into(),
        ));
    }

    let guard = state.config_updates.lock().await;
    delete_agent_definition_locked(state, guard, agent_id, topic_id, source, session_id).await
}

/// Delete a durable agent definition while holding the configuration lock so a
/// concurrent bundle rename cannot land between the caller's review check and
/// deletion.
pub(crate) async fn delete_agent_definition_locked(
    state: &AppState,
    _guard: tokio::sync::MutexGuard<'_, ()>,
    agent_id: &str,
    topic_id: Option<Uuid>,
    source: &str,
    session_id: Option<Uuid>,
) -> Result<AgentDefinitionChange, GatewayError> {
    if agent_id.trim().is_empty() {
        return Err(GatewayError::ValidationError(
            "deleting a definition needs its agent id".into(),
        ));
    }

    let prior = snapshot_definition(state, agent_id, topic_id).await?;
    let removed = state
        .storage
        .delete_agent_definition(agent_id, topic_id)
        .await
        .map_err(GatewayError::from)?;
    if !removed {
        return Err(GatewayError::ValidationError(format!(
            "no agent definition '{agent_id}' exists at that scope"
        )));
    }
    let summary = format!("deleted agent definition '{agent_id}'");

    let recorded = record_config_change(
        state,
        ConfigChange {
            entity_kind: "agent_definition",
            entity_id: &scoped_entity_id(agent_id, topic_id),
            action: "delete_agent_definition",
            source,
            session_id,
            summary: &summary,
            prior_state: prior,
            new_state: None,
        },
    )
    .await;
    let _ = state
        .broadcast
        .send(swage_protocol::client::websocket::ServerEvent::AgentDefinitionsChanged);
    recorded?;
    let schedules_without_agent =
        crate::schedule::schedules_without_agent(state, agent_id, topic_id).await?;

    Ok(AgentDefinitionChange {
        agent_id: agent_id.to_owned(),
        topic_id,
        summary,
        schedules_without_agent,
    })
}

/// Whether `id` is one of the shipped agents', which no stored definition
/// may take.
pub(crate) fn is_built_in(id: &str) -> bool {
    id == BUILTIN_ASSISTANT_ID || id == crate::memory::MEMORY_CURATOR_AGENT_ID
}

/// Validate a definition before anything is written.
pub fn validate_definition(definition: &NewAgentDefinition) -> Result<(), GatewayError> {
    if definition.id.trim().is_empty() {
        return Err(GatewayError::ValidationError(
            "an agent definition needs an id".into(),
        ));
    }
    if !super::is_lowercase_identifier(&definition.id) {
        return Err(GatewayError::ValidationError(
            "agent ids are lowercase ASCII letters, digits, and hyphens".into(),
        ));
    }
    if definition.id == "gateway" {
        return Err(GatewayError::ValidationError(
            "the gateway agent id is reserved".into(),
        ));
    }
    if definition.id == crate::memory::MEMORY_CURATOR_AGENT_ID {
        return Err(GatewayError::ValidationError(
            "the memory-curator agent id is reserved for the platform's curator".into(),
        ));
    }
    if definition.display_name.trim().is_empty() {
        return Err(GatewayError::ValidationError(
            "an agent definition needs a display name".into(),
        ));
    }
    if let Some(overlay) = &definition.tool_permissions {
        if overlay.get("require_approval").is_some() {
            return Err(GatewayError::ValidationError(
                "agent-definition tool_permissions cannot set require_approval; configure approvals in the configuration files".into(),
            ));
        }
        serde_json::from_value::<swage_config::model::ToolPermissionConfig>(overlay.clone())
            .map_err(|error| {
                GatewayError::ValidationError(format!(
                    "the permission overlay is not a permission configuration: {error}"
                ))
            })?;
    }
    if definition
        .skills
        .iter()
        .any(|skill| skill.trim().is_empty())
    {
        return Err(GatewayError::ValidationError(
            "declared skill names must not be empty".into(),
        ));
    }
    let mut unique_skills = std::collections::HashSet::new();
    if definition
        .skills
        .iter()
        .any(|skill| !unique_skills.insert(skill))
    {
        return Err(GatewayError::ValidationError(
            "declared skill names must be unique".into(),
        ));
    }
    if let Some(schema) = &definition.output_schema {
        swage_core::json_schema_validator(schema).map_err(|error| {
            GatewayError::ValidationError(format!(
                "the output contract is not a valid JSON Schema: {error}"
            ))
        })?;
    }
    Ok(())
}

/// Accept the name at authoring time but store the catalogue key that
/// turns use, so renaming a model cannot redirect a saved agent.
fn configured_model_key(state: &AppState, model_id: &str) -> Result<String, GatewayError> {
    let catalogue = state.active_config().models;
    if let Some((key, _)) = catalogue.lookup(model_id).map_err(|_| {
        GatewayError::ValidationError(format!(
            "Several models are named '{model_id}'. Use the model key instead."
        ))
    })? {
        return Ok(key.to_owned());
    }
    let mut configured: Vec<&str> = catalogue.entries.keys().map(String::as_str).collect();
    configured.sort_unstable();
    Err(GatewayError::ValidationError(format!(
        "model '{model_id}' is not in the configured catalogue; configured models: {}",
        if configured.is_empty() {
            "none".to_string()
        } else {
            configured.join(", ")
        }
    )))
}

/// The definition's current stored state, `None` when absent.
async fn snapshot_definition(
    state: &AppState,
    agent_id: &str,
    topic_id: Option<Uuid>,
) -> Result<Option<serde_json::Value>, GatewayError> {
    let definitions = state
        .storage
        .list_agent_definitions(topic_id)
        .await
        .map_err(GatewayError::from)?;
    Ok(definitions
        .into_iter()
        .find(|definition| definition.id == agent_id)
        .map(|definition| serde_json::to_value(definition).unwrap_or(serde_json::Value::Null)))
}

/// Agent ids are unique only within a scope, so the recorded identity
/// carries the scope — a global `assistant` and a topic-scoped `assistant`
/// must never share an audit identity.
pub(crate) fn scoped_entity_id(id: &str, topic_id: Option<Uuid>) -> String {
    match topic_id {
        Some(topic) => format!("{id}@{topic}"),
        None => format!("{id}@global"),
    }
}

#[cfg(test)]
mod validation_tests {
    use super::*;
    use swage_storage::{AgentDefinitionStore, NewTopic, SqliteStorage, TopicStore};

    fn definition(id: &str) -> NewAgentDefinition {
        NewAgentDefinition {
            light_work: false,
            id: id.into(),
            topic_id: None,
            display_name: "Test agent".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: None,
            skills: Vec::new(),
            output_schema: None,
            output_max_retries: None,
        }
    }

    /// A preference for a model the catalogue does not configure is refused
    /// before anything is written, naming the models that would be accepted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refuses_a_model_outside_the_catalogue_before_saving() {
        let storage = std::sync::Arc::new(SqliteStorage::in_memory().unwrap());
        let state = crate::test_support::state(storage.clone());
        let mut config = state.active_config();
        config.models.entries.insert(
            "local-small".into(),
            swage_config::model::ModelEndpointConfig {
                provider_id: "local".into(),
                model_id: "small".into(),
                aliases: vec![],
                context_window: None,
                generation_preset: None,
                default_effort: None,
                capabilities: swage_config::model::ModelCapabilitiesConfig::default(),
                listed: Default::default(),
                checked: Default::default(),
                missing_from_listing: false,
                offered: true,
                from_listing: false,
                served_api: None,
            },
        );
        *state.runtime_config.write().unwrap() = config;

        let mut elsewhere = definition("roamer");
        elsewhere.model_id = Some("nowhere".into());
        let error = upsert_agent_definition(&state, elsewhere, "test", None)
            .await
            .err()
            .expect("an unconfigured model must be refused");
        assert!(
            error.to_string().contains("nowhere") && error.to_string().contains("local-small"),
            "{error}"
        );
        assert!(
            storage
                .list_agent_definitions(None)
                .await
                .unwrap()
                .is_empty(),
            "refused definition was persisted"
        );

        let mut configured = definition("roamer");
        configured.model_id = Some("local-small".into());
        upsert_agent_definition(&state, configured, "test", None)
            .await
            .expect("a configured model is accepted");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_agent_saved_by_model_name_selects_the_same_key_after_a_rename() {
        let storage = std::sync::Arc::new(SqliteStorage::in_memory().unwrap());
        let state = crate::test_support::state(storage.clone());
        let mut config = state.active_config();
        config.models.entries.insert(
            "local-small".into(),
            swage_config::ModelEndpointConfig {
                provider_id: "local".into(),
                model_id: "small".into(),
                aliases: vec!["Quick".into()],
                ..Default::default()
            },
        );
        *state.runtime_config.write().unwrap() = config.clone();
        let mut named = definition("named");
        named.model_id = Some("Quick".into());
        upsert_agent_definition(&state, named, "test", None)
            .await
            .expect("a unique alias is accepted");
        let saved = stored_definition(
            storage
                .list_agent_definitions(None)
                .await
                .unwrap()
                .pop()
                .unwrap(),
        )
        .definition;
        assert_eq!(saved.model_id.as_deref(), Some("local-small"));
        config
            .models
            .entries
            .get_mut("local-small")
            .unwrap()
            .aliases
            .clear();
        let applied = crate::turn::apply_agent_definition(
            config.clone(),
            &saved,
            &config,
            &state.tool_names(),
        );
        let mut session = swage_storage::fixtures::session(Uuid::new_v4());
        session.agent_id = saved.id;
        let selected = crate::turn::conversation_model_config(
            applied,
            &session,
            crate::turn::ModelUse::Message,
        )
        .unwrap();
        assert_eq!(selected.models.default, "local-small");
        assert_eq!(selected.models.default_model().unwrap().model_id, "small");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refuses_approval_fields_before_saving_an_agent_definition() {
        let storage = std::sync::Arc::new(SqliteStorage::in_memory().unwrap());
        let state = crate::test_support::state(storage.clone());
        for approvals in [serde_json::json!(["shell"]), serde_json::json!([])] {
            let mut bad = definition("restricted");
            bad.tool_permissions = Some(
                serde_json::json!({"allow": ["*"], "deny": [], "bundles": {}, "require_approval": approvals}),
            );
            let error = upsert_agent_definition(&state, bad, "test", None)
                .await
                .err()
                .expect("an unsupported approval field must be refused");
            assert!(error.to_string().contains("require_approval"), "{error}");
            assert!(
                storage
                    .resolve_agent_definition("restricted", Uuid::nil())
                    .await
                    .unwrap()
                    .is_none(),
                "refused definition was persisted"
            );
        }
        let mut good = definition("restricted");
        good.tool_permissions =
            Some(serde_json::json!({"allow": ["file_read"], "deny": [], "bundles": {}}));
        upsert_agent_definition(&state, good, "test", None)
            .await
            .unwrap();
        assert!(
            storage
                .resolve_agent_definition("restricted", Uuid::nil())
                .await
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn rejects_an_invalid_agent_id() {
        let result = validate_definition(&definition("Not Valid"));
        assert!(matches!(
            result,
            Err(GatewayError::ValidationError(message))
                if message.contains("lowercase")
        ));
    }

    #[test]
    fn rejects_the_reserved_gateway_agent_id() {
        let result = validate_definition(&definition("gateway"));
        assert!(matches!(
            result,
            Err(GatewayError::ValidationError(message))
                if message.contains("reserved")
        ));
    }

    #[test]
    fn rejects_an_empty_display_name() {
        let mut bad = definition("ok-id");
        bad.display_name = "  ".into();
        assert!(validate_definition(&bad).is_err());
    }

    #[test]
    fn rejects_a_malformed_permission_overlay() {
        let mut bad = definition("ok-id");
        bad.tool_permissions = Some(serde_json::json!({ "allow": "not-a-list" }));
        assert!(matches!(
            validate_definition(&bad),
            Err(GatewayError::ValidationError(message))
                if message.contains("permission configuration")
        ));
    }

    #[test]
    fn rejects_blank_and_duplicate_skills() {
        let mut blank = definition("ok-id");
        blank.skills = vec!["real".into(), "  ".into()];
        assert!(validate_definition(&blank).is_err());

        let mut duplicate = definition("ok-id");
        duplicate.skills = vec!["twice".into(), "twice".into()];
        assert!(validate_definition(&duplicate).is_err());
    }

    #[test]
    fn rejects_an_invalid_output_schema() {
        let mut bad = definition("ok-id");
        bad.output_schema = Some(serde_json::json!({ "type": 42 }));
        assert!(matches!(
            validate_definition(&bad),
            Err(GatewayError::ValidationError(message))
                if message.contains("JSON Schema")
        ));
    }

    #[test]
    fn accepts_a_complete_valid_definition() {
        let mut good = definition("research-lead");
        good.skills = vec!["search".into(), "cite".into()];
        good.output_schema = Some(serde_json::json!({ "type": "object" }));
        assert!(validate_definition(&good).is_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn effective_registry_merges_scopes_around_the_shipped_default() {
        let storage = SqliteStorage::in_memory().unwrap();
        let current = storage
            .create(NewTopic {
                name: "Current".into(),
                slug: "current".into(),
            })
            .await
            .unwrap();
        let other = storage
            .create(NewTopic {
                name: "Other".into(),
                slug: "other".into(),
            })
            .await
            .unwrap();

        let mut global = definition("shared");
        global.instructions = "global".into();
        storage.upsert_agent_definition(global).await.unwrap();
        let mut local = definition("shared");
        local.topic_id = Some(current.id);
        local.instructions = "local".into();
        storage.upsert_agent_definition(local).await.unwrap();
        let mut global_only = definition("global-only");
        global_only.instructions = "visible globally".into();
        storage.upsert_agent_definition(global_only).await.unwrap();
        let mut foreign = definition("foreign");
        foreign.topic_id = Some(other.id);
        storage.upsert_agent_definition(foreign).await.unwrap();

        let effective = effective_agent_definitions(&storage, current.id)
            .await
            .unwrap();
        let ids = effective
            .iter()
            .map(|entry| entry.definition.id.as_str())
            .collect::<Vec<_>>();

        assert_eq!(
            ids,
            vec!["gateway", "global-only", "memory-curator", "shared"]
        );
        assert!(effective[0].is_builtin && effective[0].selectable);
        assert_eq!(effective[0].definition.display_name, "Assistant");
        assert!(!effective[1].is_builtin && effective[1].selectable);
        assert!(
            effective[2].is_builtin && !effective[2].selectable,
            "the curator is listed but never offered"
        );
        assert_eq!(effective[3].definition.instructions, "local");
    }

    /// The curator is the one shipped definition beside the default: present
    /// on a fresh install, holding the memory tools alone, never offered by
    /// the picker, and its id reserved against authoring.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_memory_curator_ships_unselectable_and_holds_only_the_memory_tools() {
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage.general_scope().await.unwrap();
        let curator = resolve_effective_agent_definition(
            &storage,
            crate::memory::MEMORY_CURATOR_AGENT_ID,
            topic.id,
        )
        .await
        .unwrap()
        .expect("the curator resolves on a fresh store");
        assert!(curator.is_builtin);
        assert!(!curator.selectable);
        let permissions: swage_config::ToolPermissionConfig =
            serde_json::from_value(curator.definition.tool_permissions.expect("overlay")).unwrap();
        assert_eq!(permissions.allow, vec!["memory_read", "memory_write"]);
        assert_eq!(
            curator.definition.instructions,
            crate::memory_curation::CURATOR_INSTRUCTIONS,
            "the curator runs under its instructions"
        );
        assert!(matches!(
            validate_definition(&definition(crate::memory::MEMORY_CURATOR_AGENT_ID)),
            Err(GatewayError::ValidationError(message)) if message.contains("reserved")
        ));
    }

    /// Nothing ships as a global definition: a fresh store resolves only the
    /// `gateway` default, and a shipped workflow's role names are not
    /// definitions a session can select.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_fresh_store_holds_only_the_shipped_default() {
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage.general_scope().await.unwrap();

        let effective = effective_agent_definitions(&storage, topic.id)
            .await
            .unwrap();
        assert_eq!(effective.len(), 2, "the default and the platform's curator");
        assert_eq!(effective[0].definition.id, "gateway");
        assert!(effective[0].is_builtin);
        assert_eq!(
            effective[1].definition.id,
            crate::memory::MEMORY_CURATOR_AGENT_ID
        );
        assert!(effective[1].is_builtin && !effective[1].selectable);

        for role in ["researcher", "organiser", "synthesist"] {
            assert!(
                resolve_effective_agent_definition(&storage, role, topic.id)
                    .await
                    .unwrap()
                    .is_none(),
                "{role} must not resolve without an authored row"
            );
        }
    }
}
