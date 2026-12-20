//! The model a delegated child runs on.
//!
//! A model a person named for the work wins: the task definition's, then
//! the child agent's own, in its definition or its agent configuration.
//! Otherwise work marked light runs on the Light work model where one is
//! chosen, and everything else runs on the model of the conversation that
//! set the work going, at that conversation's effort. Only work that belongs
//! to no conversation, such as a message sent through the messages API with
//! no sender turn, falls to the Default.

use swage_config::{ModelEndpointConfig, ProviderEndpointConfig, ResolvedConfig};
use swage_core::{Effort, GatewayError, ScopeLocation};
use swage_storage::{DelegatedModelSource, DelegatedSelection, ModelProviderScope, model::Session};
use uuid::Uuid;

use crate::state::AppState;

/// The model a conversation is on: its catalogue key, the entry that
/// serves it, the provider endpoint the entry names, the configuration that
/// endpoint was read from, and the effort the conversation chose for it, if
/// any.
#[derive(Debug, Clone)]
pub(crate) struct ConversationModel {
    pub(crate) key: String,
    pub(crate) entry: ModelEndpointConfig,
    /// `None` where the configuration no longer names the entry's provider.
    pub(crate) provider: Option<ProviderEndpointConfig>,
    pub(crate) provider_scope: ModelProviderScope,
    pub(crate) effort: Option<Effort>,
}

/// The model a delegated child settled on, and where it came from.
#[derive(Debug, Clone)]
pub(crate) struct SettledChildModel {
    pub(crate) source: DelegatedModelSource,
    /// The conversation's chosen effort, for a child on its model.
    pub(crate) effort: Option<Effort>,
    /// The configuration whose provider serves the child's model, where it
    /// is not the child's own.
    pub(crate) provider_scope: Option<ModelProviderScope>,
}

/// The scope of `session`'s own configuration.
pub(crate) fn own_provider_scope(session: &Session) -> ModelProviderScope {
    ModelProviderScope {
        topic_id: session.topic_id,
        agent_id: session.agent_id.clone(),
    }
}

/// The endpoint `provider_id` names in `scope`'s configuration, read now.
/// `None` where the topic or the provider is gone, or the configuration
/// cannot be read; the child then runs on whatever its own configuration
/// names under that id, as before it carried the conversation's.
async fn provider_in_scope(
    state: &AppState,
    scope: &ModelProviderScope,
    provider_id: &str,
) -> Option<ProviderEndpointConfig> {
    let topic = state.topic_store.get(scope.topic_id).await.ok().flatten()?;
    super::load_session_config(state, &topic.location(), &scope.agent_id)
        .ok()?
        .providers
        .entries
        .remove(provider_id)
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
        let provider_scope = selection
            .provider_scope
            .clone()
            .unwrap_or_else(|| own_provider_scope(session));
        return Ok(Some(ConversationModel {
            key: selection.model_key.clone(),
            provider: provider_in_scope(state, &provider_scope, &entry.provider_id).await,
            provider_scope,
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
            provider: config.providers.entries.get(&entry.provider_id).cloned(),
            provider_scope: own_provider_scope(session),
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
/// its entry and the provider endpoint that entry names, so the child runs
/// on the very model and endpoint the conversation does, even where its own
/// configuration lacks that provider or names another under the same id;
/// the conversation's chosen effort is returned with it, for the child to
/// start at. With no conversation, the configuration's default stands.
pub(crate) fn settle_child_model(
    config: &mut ResolvedConfig,
    request: ChildModelRequest,
    agent_names_model: bool,
    conversation: Option<ConversationModel>,
) -> SettledChildModel {
    let own = |source| SettledChildModel {
        source,
        effort: None,
        provider_scope: None,
    };
    if request.task_names_model || agent_names_model {
        return own(DelegatedModelSource::Named);
    }
    if request.light && config.models.entries.contains_key(&config.models.light) {
        config.models.default.clone_from(&config.models.light);
        return own(DelegatedModelSource::LightWork);
    }
    let Some(conversation) = conversation else {
        return own(DelegatedModelSource::Default);
    };
    put_model_in_place(
        config,
        &conversation.key,
        conversation.entry,
        conversation.provider,
    );
    SettledChildModel {
        source: DelegatedModelSource::Conversation,
        effort: conversation.effort,
        provider_scope: Some(conversation.provider_scope),
    }
}

/// Make `key` the default of `config`, served by `entry` on `provider`.
fn put_model_in_place(
    config: &mut ResolvedConfig,
    key: &str,
    entry: ModelEndpointConfig,
    provider: Option<ProviderEndpointConfig>,
) {
    if let Some(provider) = provider {
        config
            .providers
            .entries
            .insert(entry.provider_id.clone(), provider);
    }
    config.models.entries.insert(key.to_owned(), entry);
    config.models.withheld.remove(key);
    key.clone_into(&mut config.models.default);
}

/// Put a continued child's model back in `config` where it came from its
/// conversation rather than the child's own configuration, so the child is
/// checked against, and runs on, the model and endpoint it started on.
/// Selections on the child's own models are left to be checked against its
/// configuration as it stands.
pub(crate) async fn restore_conversation_model(
    state: &AppState,
    config: &mut ResolvedConfig,
    selection: &DelegatedSelection,
) {
    let (Some(DelegatedModelSource::Conversation), Some(entry), Some(scope)) = (
        selection.model_source,
        selection.model.as_deref(),
        selection.provider_scope.as_ref(),
    ) else {
        return;
    };
    let provider = provider_in_scope(state, scope, &entry.provider_id).await;
    put_model_in_place(config, &selection.model_key, entry.clone(), provider);
}

/// The selection record of a delegated child settled on `config`'s default.
pub(crate) fn delegated_selection(
    state: &AppState,
    config: &ResolvedConfig,
    settled: &SettledChildModel,
    prompt: Option<swage_storage::VariantDecision>,
) -> DelegatedSelection {
    let model = config.models.default_model().cloned().map(Box::new);
    DelegatedSelection {
        model_key: config.models.default.clone(),
        model_id: if config.default_model_id().is_empty() {
            state.active_provider().model_id().to_owned()
        } else {
            config.default_model_id().to_owned()
        },
        preset: model
            .as_ref()
            .and_then(|model| model.generation_preset.as_ref())
            .and_then(|id| config.generation.presets.get(id))
            .cloned(),
        model,
        effort: None,
        prompt,
        model_source: Some(settled.source),
        provider_scope: settled.provider_scope.clone(),
    }
}
