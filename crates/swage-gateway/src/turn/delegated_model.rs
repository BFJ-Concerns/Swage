//! The model a delegated child runs on.
//!
//! A model a person named for the work wins: the task definition's, then
//! the child agent's own, in its definition or its agent configuration.
//! Otherwise work marked light runs on the Light work model where one is
//! chosen, and everything else runs on the model of the conversation that
//! set the work going, at that conversation's effort. Only work that belongs
//! to no conversation, such as a message sent through the messages API with
//! no sender turn, falls to the Default.

use swage_config::{ModelEndpointConfig, ResolvedConfig};
use swage_core::{Effort, GatewayError, ScopeLocation};
use swage_storage::{DelegatedModelSource, model::Session};
use uuid::Uuid;

use crate::state::AppState;

/// The model a conversation is on: its catalogue key, the entry that
/// serves it, and the effort the conversation chose for it, if any.
#[derive(Debug, Clone)]
pub(crate) struct ConversationModel {
    pub(crate) key: String,
    pub(crate) entry: ModelEndpointConfig,
    pub(crate) effort: Option<Effort>,
}

/// What decides a delegated child's model, beside the conversation's.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ChildModelRequest {
    /// A task definition applied to the child names a model.
    pub(crate) task_names_model: bool,
    /// The work is marked light, by the child's definition or the call.
    pub(crate) light: bool,
}

/// The model `session` is on, as its next turn would run: a delegated
/// child's own creation selection, else the session's chosen model, else
/// its agent's configured one. `None` where the session's configuration
/// offers it no model.
pub(crate) async fn conversation_model(
    state: &AppState,
    session: &Session,
) -> Result<Option<ConversationModel>, GatewayError> {
    let chosen_effort = crate::conversation_effort::chosen_effort(session);
    if let Some(selection) = session
        .delegated_selection
        .as_ref()
        .filter(|selection| !selection.model_key.is_empty())
        && let Some(entry) = selection.model.as_deref()
    {
        return Ok(Some(ConversationModel {
            key: selection.model_key.clone(),
            entry: entry.clone(),
            effort: chosen_effort
                .or_else(|| selection.effort.as_ref().map(|effort| effort.requested)),
        }));
    }
    let topic = state
        .topic_store
        .get(session.topic_id)
        .await?
        .ok_or_else(|| {
            GatewayError::ConfigError(format!("topic {} was not found", session.topic_id))
        })?;
    let config = super::effective_session_config(
        super::load_agent_config(state, &topic.location(), &session.agent_id, topic.id, None)
            .await?,
        session
            .selected_model_id
            .as_deref()
            .filter(|key| session.unmatched_model_choice.is_none() && !key.is_empty()),
    );
    let key = config.models.default.clone();
    Ok(config
        .models
        .entries
        .get(&key)
        .cloned()
        .map(|entry| ConversationModel {
            key,
            entry,
            effort: chosen_effort,
        }))
}

/// What an agent's own settings say of the model its delegated work runs
/// on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AgentModelChoice {
    /// A person named a model for the agent itself: in its agent
    /// definition, or as the default of its own agent configuration. A
    /// model the topic or the installation names is the Default, which
    /// decides what a new conversation opens on and nothing a conversation
    /// sets going.
    pub(crate) names_model: bool,
    /// The agent's definition marks its work light.
    pub(crate) light_work: bool,
}

/// What `agent_id`'s definition and agent configuration say of the model
/// its delegated work runs on.
pub(crate) async fn agent_model_choice(
    state: &AppState,
    scope: &ScopeLocation,
    agent_id: &str,
    topic_id: Uuid,
) -> Result<AgentModelChoice, GatewayError> {
    let definition = crate::service::resolve_effective_agent_definition(
        state.storage.as_ref(),
        agent_id,
        topic_id,
    )
    .await?
    .map(|resolved| resolved.definition);
    let light_work = definition
        .as_ref()
        .is_some_and(|definition| definition.light_work);
    if definition.is_some_and(|definition| {
        definition
            .model_id
            .is_some_and(|model| !model.trim().is_empty())
    }) {
        return Ok(AgentModelChoice {
            names_model: true,
            light_work,
        });
    }
    let layer = scope
        .agent_dir(&state.config_root, agent_id)
        .join("config.toml");
    // A layer that fails to load has already refused the agent's
    // configuration; this reads only whether one that loads names a model.
    let names_model =
        swage_config::resolve::load_config_layer(&layer, &swage_config::HierarchyLevel::Agent)
            .ok()
            .flatten()
            .and_then(|partial| partial.models)
            .is_some_and(|models| {
                models.default.is_some_and(|key| !key.trim().is_empty())
                    || models.default_model_id.is_some()
            });
    Ok(AgentModelChoice {
        names_model,
        light_work,
    })
}

/// Settle the default of `config`, the child's configuration, to the model
/// the child runs on, and say where it came from. A model the person named
/// is left in place. Light work takes the Light work model where `config`
/// offers one. Otherwise the conversation's model is put in place, with
/// its entry, so the child runs on the very model the conversation does;
/// the conversation's chosen effort is returned with it, for the child to
/// start at. With no conversation, the configuration's default stands.
pub(crate) fn settle_child_model(
    config: &mut ResolvedConfig,
    request: ChildModelRequest,
    agent_names_model: bool,
    conversation: Option<ConversationModel>,
) -> (DelegatedModelSource, Option<Effort>) {
    if request.task_names_model || agent_names_model {
        return (DelegatedModelSource::Named, None);
    }
    if request.light && config.models.entries.contains_key(&config.models.light) {
        config.models.default.clone_from(&config.models.light);
        return (DelegatedModelSource::LightWork, None);
    }
    let Some(conversation) = conversation else {
        return (DelegatedModelSource::Default, None);
    };
    config
        .models
        .entries
        .insert(conversation.key.clone(), conversation.entry);
    config.models.withheld.remove(&conversation.key);
    config.models.default = conversation.key;
    (DelegatedModelSource::Conversation, conversation.effort)
}
