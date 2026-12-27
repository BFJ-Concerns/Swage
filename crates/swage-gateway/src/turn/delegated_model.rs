//! The model a delegated child runs on.
//!
//! A model a person named for the work wins: the task definition's, then
//! the child agent's own, in its definition or its agent configuration.
//! Otherwise work marked light runs on the Light work model where one is
//! chosen, and everything else runs on the model of the conversation that
//! set the work going, at that conversation's effort. Only work that belongs
//! to no conversation, such as a message sent through the messages API with
//! no sender turn, falls to the Default.
//!
//! A turn the platform makes over what a conversation said takes that
//! conversation's model by the same reading ([`ModelFrom`]).

use std::path::Path;
use swage_storage::store::TopicStore;

use swage_config::{
    GenerationPresetConfig, ModelEndpointConfig, ProviderEndpointConfig, ResolvedConfig,
};
use swage_core::{Effort, GatewayError, ScopeLocation};
use swage_storage::{DelegatedModelSource, DelegatedSelection, ModelProviderScope, model::Session};
use uuid::Uuid;

use crate::state::AppState;

/// The model a conversation is on: its catalogue key, the configuration
/// that key was read from, what that configuration says of it now, and the
/// effort the conversation chose for it, if any.
#[derive(Debug, Clone)]
pub(crate) struct ConversationModel {
    pub(crate) key: String,
    pub(crate) provider_scope: ModelProviderScope,
    pub(crate) effort: Option<Effort>,
    pub(crate) standing: ModelStanding,
}

/// What the configuration a model came from says of its key now.
#[derive(Debug, Clone)]
pub(crate) enum ModelStanding {
    /// Offered, served by `entry` on `provider`; `provider` is `None` where
    /// the configuration no longer names the entry's provider, and `preset`
    /// holds the generation settings the entry names, if any.
    Offered {
        entry: ModelEndpointConfig,
        provider: Option<Box<ProviderEndpointConfig>>,
        preset: Option<GenerationPresetConfig>,
    },
    /// Switched off.
    SwitchedOff(ModelEndpointConfig),
    /// Offered, but the key now names a different model, `ModelEndpointConfig`.
    Replaced(ModelEndpointConfig),
    /// No longer in the configuration at all.
    Gone,
}

impl ModelStanding {
    /// Why a model in this standing is not the one work may run on, in
    /// words that end a sentence naming the model; `None` where it is.
    pub(crate) fn unavailable_reason(&self) -> Option<&'static str> {
        match self {
            Self::Offered { .. } => None,
            Self::SwitchedOff(_) => Some("switched off in Settings"),
            Self::Replaced(_) => Some("now the name of a different model"),
            Self::Gone => Some("no longer offered"),
        }
    }
}

/// The session metadata key under which a workflow worker records the
/// configuration whose catalogue its model came from, where that is its
/// run's rather than its own.
pub(crate) const MODEL_CATALOGUE_SCOPE_METADATA_KEY: &str = "model_catalogue_scope";

/// The configuration whose catalogue `session`'s model came from, where a
/// workflow worker recorded one.
pub(crate) fn recorded_catalogue_scope(session: &Session) -> Option<ModelProviderScope> {
    session
        .metadata
        .as_ref()?
        .get(MODEL_CATALOGUE_SCOPE_METADATA_KEY)
        .cloned()
        .and_then(|scope| serde_json::from_value(scope).ok())
}

/// The session metadata key under which a workflow worker records which
/// model its key named when it opened, so neither a continued turn nor work
/// the worker sets going is sent to another model the key has since been
/// pointed at.
pub(crate) const WORKER_MODEL_METADATA_KEY: &str = "worker_model";

/// The model a worker's key named when it opened, where recorded.
pub(crate) fn recorded_worker_model(
    session: &Session,
) -> Option<swage_storage::WorkflowModelIdentity> {
    session
        .metadata
        .as_ref()?
        .get(WORKER_MODEL_METADATA_KEY)
        .cloned()
        .and_then(|identity| serde_json::from_value(identity).ok())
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

/// `scope`'s configuration, read now, or `None` where its topic is gone. A
/// configuration that cannot be read is an error, never another scope's.
async fn scope_config(
    topics: &dyn TopicStore,
    root: &Path,
    active: ResolvedConfig,
    scope: &ModelProviderScope,
) -> Result<Option<ResolvedConfig>, GatewayError> {
    let Some(topic) = topics.get(scope.topic_id).await? else {
        return Ok(None);
    };
    super::load_session_config_from_root(root, active, &topic.location(), &scope.agent_id).map(Some)
}

/// Read a helper's original selection for the composer and for work
/// using that selection, even when its own catalogue has the same key.
pub(crate) async fn selected_model_at(
    topics: &dyn TopicStore,
    root: &Path,
    active: ResolvedConfig,
    scope: &ModelProviderScope,
    selection: &DelegatedSelection,
) -> Result<ModelStanding, GatewayError> {
    let current = scope_config(topics, root, active, scope)
        .await?
        .map_or(ModelStanding::Gone, |config| {
            catalogue_standing(&config, &selection.model_key)
        });
    Ok(as_selected(current, selection))
}

async fn origin_model(
    state: &AppState,
    scope: &ModelProviderScope,
    selection: &DelegatedSelection,
) -> Result<ModelStanding, GatewayError> {
    selected_model_at(
        state.topic_store.as_ref(),
        &state.config_root,
        state.active_config(),
        scope,
        selection,
    )
    .await
}

/// What `config`'s catalogue says of key `key`.
fn catalogue_standing(config: &ResolvedConfig, key: &str) -> ModelStanding {
    if let Some(entry) = config.models.entries.get(key) {
        return ModelStanding::Offered {
            provider: config
                .providers
                .entries
                .get(&entry.provider_id)
                .cloned()
                .map(Box::new),
            preset: entry
                .generation_preset
                .as_ref()
                .and_then(|id| config.generation.presets.get(id))
                .cloned(),
            entry: entry.clone(),
        };
    }
    match config.models.withheld.get(key) {
        Some(entry) => ModelStanding::SwitchedOff(entry.clone()),
        None => ModelStanding::Gone,
    }
}

fn same_model(a: &ModelEndpointConfig, b: &ModelEndpointConfig) -> bool {
    a.provider_id == b.provider_id && a.model_id == b.model_id
}

/// What decides a delegated child's model, beside the conversation's.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ChildModelRequest {
    /// A task definition applied to the child names a model.
    pub(crate) task_names_model: bool,
    /// The work is marked light, by the child's definition or the call.
    pub(crate) light: bool,
}

/// Until a person chooses a model, the child's creation selection is
/// its model. The key alone cannot identify a parent-scoped provider.
pub(crate) fn inherited_selection(session: &Session) -> Option<&DelegatedSelection> {
    if session.unmatched_model_choice.is_some()
        || session
            .selected_model_id
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty())
    {
        return None;
    }
    session
        .delegated_selection
        .as_ref()
        .filter(|selection| !selection.model_key.is_empty())
}

/// Keep the entry and preset chosen at creation, checking the model and
/// refreshing the API and capabilities where the entry came from.
fn as_selected(standing: ModelStanding, selection: &DelegatedSelection) -> ModelStanding {
    let Some(pinned) = selection.model.as_deref() else {
        return standing;
    };
    match standing {
        ModelStanding::Offered {
            entry, provider, ..
        } if same_model(&entry, pinned) => ModelStanding::Offered {
            entry: ModelEndpointConfig {
                checked: entry.checked,
                served_api: entry.served_api,
                ..pinned.clone()
            },
            provider,
            preset: selection.preset.clone(),
        },
        ModelStanding::Offered { entry, .. } => ModelStanding::Replaced(entry),
        other => other,
    }
}

/// The model `session` is on: the one chosen for it, else the one a
/// delegated child was created on, else its agent's configured one, with
/// what the configuration it came from says of it now. A model that configuration has since switched off or
/// lost is still the conversation's, so work the conversation sets going
/// is refused by its name rather than moved to another model. `None` where
/// the session's configuration names no model at all.
pub(crate) async fn conversation_model(
    state: &AppState,
    session: &Session,
) -> Result<Option<ConversationModel>, GatewayError> {
    let chosen_effort = crate::conversation_effort::chosen_effort(session);
    if let Some(selection) = inherited_selection(session) {
        let provider_scope = selection
            .provider_scope
            .clone()
            .unwrap_or_else(|| own_provider_scope(session));
        // The model a child was handed stands only while the configuration
        // it came from still offers it, as the same model.
        let standing = origin_model(state, &provider_scope, selection).await?;
        return Ok(Some(ConversationModel {
            key: selection.model_key.clone(),
            provider_scope,
            standing,
            effort: chosen_effort
                .or_else(|| selection.effort.as_ref().map(|effort| effort.requested)),
        }));
    }
    // A choice an upgrade could not match is still the conversation's, so
    // its work is refused by that name as its own turns are.
    if let Some(choice) = &session.unmatched_model_choice {
        return Ok(Some(ConversationModel {
            key: choice.clone(),
            provider_scope: own_provider_scope(session),
            effort: chosen_effort,
            standing: ModelStanding::Gone,
        }));
    }
    let topic = state
        .topic_store
        .get(session.topic_id)
        .await?
        .ok_or_else(|| {
            GatewayError::ConfigError(format!("topic {} was not found", session.topic_id))
        })?;
    let mut config =
        super::load_agent_config(state, &topic.location(), &session.agent_id, topic.id, None)
            .await?;
    // A workflow worker on its run's catalogue chose its model from that.
    let catalogue_scope = recorded_catalogue_scope(session);
    if let Some(scope) = catalogue_scope.as_ref() {
        // A scope whose topic is gone offers nothing.
        let scoped = scope_config(
            state.topic_store.as_ref(),
            &state.config_root,
            state.active_config(),
            scope,
        )
        .await?
        .unwrap_or_default();
        super::WorkflowModelCatalogue::capture(&scoped).apply(&mut config);
    }
    let config = super::effective_session_config(
        config,
        session
            .selected_model_id
            .as_deref()
            .filter(|key| !key.is_empty()),
    );
    let key = config.models.default.clone();
    if key.is_empty() {
        return Ok(None);
    }
    let standing = match (
        catalogue_standing(&config, &key),
        recorded_worker_model(session),
    ) {
        (ModelStanding::Offered { entry, .. }, Some(opened_on))
            if entry.provider_id != opened_on.provider_id
                || entry.model_id != opened_on.model_id =>
        {
            ModelStanding::Replaced(entry)
        }
        (standing, _) => standing,
    };
    Ok(Some(ConversationModel {
        standing,
        key,
        provider_scope: catalogue_scope.unwrap_or_else(|| own_provider_scope(session)),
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
    // The reserved workflow worker has no agent configuration of its own.
    if agent_id == swage_config::RESERVED_WORKFLOW_AGENT_ID {
        return Ok(AgentModelChoice {
            names_model: false,
            light_work,
        });
    }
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
/// its entry and the provider endpoint and generation preset that entry
/// names, so the child runs on the very model, endpoint and generation
/// settings the conversation does, even where its own configuration lacks
/// that provider or preset or names another under the same id;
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
    put_model_in_place(config, &conversation.key, conversation.standing);
    SettledChildModel {
        source: DelegatedModelSource::Conversation,
        effort: conversation.effort,
        provider_scope: Some(conversation.provider_scope),
    }
}

/// A pass holds one catalogue, including the model selected when it started.
/// Inputs share a snapshot by identity, as they share their held turn end.
/// Keep the provider configuration out of the input's debug output.
#[derive(Clone)]
pub(crate) struct PassCatalogue {
    catalogue: std::sync::Arc<super::WorkflowModelCatalogue>,
    followed: bool,
}

impl std::fmt::Debug for PassCatalogue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PassCatalogue")
    }
}

impl PartialEq for PassCatalogue {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.catalogue, &other.catalogue)
    }
}

impl Eq for PassCatalogue {}

/// Where a turn's model comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModelFrom {
    /// The session: the model chosen for it, else the one its agent's
    /// configuration names.
    Session,
    /// The agent's configuration, whatever model the session holds, which
    /// keeps its own. For a turn the platform makes on its own account.
    AgentConfiguration,
    /// This other conversation: the model its own next turn would run on,
    /// whatever model the session holds, which keeps its own. For a turn the
    /// platform makes over what was said there.
    Conversation(Uuid),
    Pass(PassCatalogue),
}

impl ModelFrom {
    pub(crate) fn for_pass(config: &ResolvedConfig, session: &Session) -> Self {
        Self::Pass(PassCatalogue {
            catalogue: std::sync::Arc::new(super::WorkflowModelCatalogue::capture(config)),
            followed: session.selected_model_id.is_some(),
        })
    }

    /// Leave the model `session` holds out of this reading of it, where the
    /// turn's comes from elsewhere. The stored session keeps its own.
    pub(crate) fn leave_out_own_model(&self, session: &mut Session) {
        if !matches!(self, Self::Session) {
            session.selected_model_id = None;
            session.unmatched_model_choice = None;
        }
    }

    /// Where the turn follows another conversation, make that
    /// conversation's model the one this reading of `session` runs on under
    /// `config`, with the entry, endpoint and generation settings that serve
    /// it there. A model the conversation's own turn would be refused for is
    /// refused here for the same reason, never replaced by another.
    pub(crate) async fn put_in_place(
        &self,
        state: &AppState,
        config: &mut ResolvedConfig,
        session: &mut Session,
    ) -> Result<(), GatewayError> {
        let id = match self {
            Self::Session | Self::AgentConfiguration => return Ok(()),
            Self::Pass(snapshot) => {
                snapshot.catalogue.as_ref().clone().apply(config);
                if snapshot.followed {
                    session.selected_model_id = Some(config.models.default.clone());
                }
                return Ok(());
            }
            Self::Conversation(id) => *id,
        };
        let conversation = state
            .storage
            .get_session(id)
            .await?
            .ok_or(GatewayError::ConversationNotFound { id })?;
        if let Some(model) = conversation_model(state, &conversation).await? {
            put_model_in_place(config, &model.key, model.standing);
            session.selected_model_id = Some(model.key);
            return Ok(());
        }
        // With no model of its own to name, the conversation's turn is
        // decided by its catalogue as a whole: refused where every model in
        // it is switched off, and otherwise served by the provider the
        // gateway started with.
        let topic = state.topic_store.get(conversation.topic_id).await?.ok_or(
            GatewayError::TopicNotFound {
                id: conversation.topic_id,
            },
        )?;
        let followed = super::load_agent_config(
            state,
            &topic.location(),
            &conversation.agent_id,
            topic.id,
            None,
        )
        .await?;
        super::WorkflowModelCatalogue::capture(&followed).apply(config);
        Ok(())
    }
}

/// Make `key` the default of `config`, as `standing` says its
/// configuration holds it: an offered model with the entry, provider
/// endpoint and generation preset that serve it there, and a model no longer offered as such, so
/// the check every child's model passes refuses it, saying why.
fn put_model_in_place(config: &mut ResolvedConfig, key: &str, standing: ModelStanding) {
    match standing {
        ModelStanding::Offered {
            entry,
            provider,
            preset,
        } => {
            if let Some(provider) = provider {
                config
                    .providers
                    .entries
                    .insert(entry.provider_id.clone(), *provider);
            }
            if let Some(id) = &entry.generation_preset {
                config.generation.presets.remove(id);
                if let Some(preset) = preset {
                    config.generation.presets.insert(id.clone(), preset);
                }
            }
            config.models.entries.insert(key.to_owned(), entry);
            config.models.withheld.remove(key);
        }
        ModelStanding::SwitchedOff(entry) | ModelStanding::Replaced(entry) => {
            config.models.entries.remove(key);
            config.models.withheld.insert(key.to_owned(), entry);
        }
        ModelStanding::Gone => {
            config.models.entries.remove(key);
            config.models.withheld.remove(key);
        }
    }
    key.clone_into(&mut config.models.default);
}

/// Resolve both a direct message and a delegation against the same
/// creation selection. A lost model stays unavailable under its own key.
pub(crate) async fn restore_child_model(
    state: &AppState,
    config: &mut ResolvedConfig,
    selection: &DelegatedSelection,
) -> Result<(), GatewayError> {
    let key = &selection.model_key;
    let standing = match selection.provider_scope.as_ref() {
        Some(scope) => origin_model(state, scope, selection).await?,
        None => as_selected(catalogue_standing(config, key), selection),
    };
    if matches!(standing, ModelStanding::Replaced(_)) {
        return Err(GatewayError::ValidationError(format!(
            "The named child's model '{key}' now points to a different model. Start a new child under a different name."
        )));
    }
    put_model_in_place(config, key, standing);
    Ok(())
}

/// Resolve the inherited default only for work using the session's model.
/// A request that explicitly chooses another entry uses its own catalogue.
pub(crate) async fn restore_session_model(
    state: &AppState,
    config: &mut ResolvedConfig,
    session: &Session,
) -> Result<(), GatewayError> {
    if let Some(selection) = inherited_selection(session) {
        restore_child_model(state, config, selection).await?;
    }
    Ok(())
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
