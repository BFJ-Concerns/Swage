//! The installation and topic choices for the agent that opens a new conversation.
use std::path::Path;

use serde_json::json;
use swage_config::{HierarchyLevel, ResolvedConfig};
use swage_core::GatewayError;
use swage_storage::{Storage, Topic};
use uuid::Uuid;

use super::{
    BUILTIN_ASSISTANT_ID, admit_named_agent, agent_selector, resolve_effective_agent_definition,
};
use crate::config_change::{ConfigChange, ConfigChangeCaller, record_config_change};
use crate::error::ApiError;
use crate::scope_config::{read_partial, write_partial};
use crate::state::AppState;

pub(crate) struct Choice {
    pub configured: Option<String>,
    pub effective: String,
}

pub(crate) async fn choice(state: &AppState, topic: &Topic) -> Result<Choice, GatewayError> {
    configured(
        &state.config_root,
        &state.active_config(),
        topic,
        state.storage.as_ref(),
    )
    .await
}

pub(crate) async fn configured(
    root: &Path,
    config: &ResolvedConfig,
    topic: &Topic,
    storage: &dyn Storage,
) -> Result<Choice, GatewayError> {
    let configured = if topic.is_general {
        config.default_agent.clone()
    } else {
        let path = topic.location().data_dir(root).join("config.toml");
        read_partial(&path, &HierarchyLevel::Topic)
            .await
            .map_err(|error| GatewayError::ConfigError(error.to_string()))?
            .default_agent
    };
    let target = configured.as_ref().or(config.default_agent.as_ref());
    let effective = match target {
        Some(id)
            if resolve_effective_agent_definition(storage, id, topic.id)
                .await?
                .is_some_and(|agent| agent.selectable) =>
        {
            id.clone()
        }
        _ => BUILTIN_ASSISTANT_ID.to_owned(),
    };
    Ok(Choice {
        configured,
        effective,
    })
}

pub(crate) async fn save(
    state: &AppState,
    topic_id: Option<Uuid>,
    id: Option<String>,
    caller: ConfigChangeCaller<'_>,
) -> Result<(), ApiError> {
    let _lock = state.config_updates.lock().await;
    let topic = match topic_id {
        Some(id) => state
            .topic_store
            .get(id)
            .await
            .map_err(GatewayError::from)?
            .filter(|topic| !topic.is_general)
            .ok_or_else(|| ApiError::not_found("topic", id))?,
        None => state
            .topic_store
            .general_scope()
            .await
            .map_err(GatewayError::from)?,
    };
    let id = match id {
        Some(id) if topic.is_general => {
            let globals = state
                .storage
                .list_agent_definitions(None)
                .await
                .map_err(GatewayError::from)?;
            if globals.iter().any(|agent| agent.id == id) {
                Some(id)
            } else if matches!(id.as_str(), BUILTIN_ASSISTANT_ID | "assistant" | "default") {
                Some(BUILTIN_ASSISTANT_ID.to_owned())
            } else {
                return Err(ApiError::validation(
                    "Choose a global agent for the installation.".into(),
                ));
            }
        }
        Some(id) => {
            let id = agent_selector(state.storage.as_ref(), topic.id, &id, None).await?;
            admit_named_agent(state.storage.as_ref(), &id, topic.id).await?;
            Some(id)
        }
        None => None,
    };
    let (dir, level) = if topic.is_general {
        (state.config_root.clone(), HierarchyLevel::Global)
    } else {
        (
            topic.location().data_dir(&state.config_root),
            HierarchyLevel::Topic,
        )
    };
    let path = dir.join("config.toml");
    let mut partial = read_partial(&path, &level).await?;
    let prior = if topic.is_general {
        state.active_config().default_agent
    } else {
        partial.default_agent.clone()
    };
    if prior == id && partial.default_agent == id {
        return Ok(());
    }
    partial.default_agent.clone_from(&id);
    write_partial(&path, &level, &partial).await?;
    if topic.is_general {
        state
            .runtime_config
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .default_agent
            .clone_from(&id);
    }
    let _ = state
        .broadcast
        .send(swage_protocol::client::websocket::ServerEvent::AgentDefinitionsChanged);
    let (source, session_id) = caller.audit_fields();
    record_config_change(
        state,
        ConfigChange {
            entity_kind: "agent_definition",
            entity_id: &topic.id.to_string(),
            action: "set_default_agent",
            source,
            session_id,
            summary: "Changed the starting agent for new conversations",
            prior_state: Some(json!({"default_agent":prior})),
            new_state: Some(json!({"default_agent":id})),
        },
    )
    .await?;
    Ok(())
}
