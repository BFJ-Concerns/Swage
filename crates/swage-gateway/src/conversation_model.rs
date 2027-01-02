//! The model a conversation runs on, as the person chooses it in the
//! composer: the choice a message carries when it is sent, and the route
//! that makes a model the conversation's from its next turn.

use serde::{Deserialize, Serialize};
use swage_core::GatewayError;
use swage_protocol::client::settings::Effort;
use swage_storage::Session;
use uuid::Uuid;

use crate::{
    config_change::{ConfigChange, ConfigChangeCaller, RouteCaller, config_change_event},
    conversation_effort,
    question::keep_change::{self, ModelChoice},
    state::AppState,
    turn,
};

/// What answers in a conversation: its model, by its catalogue key, and the
/// effort chosen for it, where one is. A conversation nobody chose a model
/// for follows the default, whichever that comes to be.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Answering {
    pub(crate) model: String,
    pub(crate) effort: Option<Effort>,
    pub(crate) follows_default: bool,
}

impl Answering {
    fn of(session: &Session, config: &swage_config::ResolvedConfig) -> Self {
        Self {
            model: session
                .selected_model_id
                .clone()
                .unwrap_or_else(|| config.models.default.clone()),
            effort: conversation_effort::chosen_effort(session),
            follows_default: session.selected_model_id.is_none(),
        }
    }

    /// The model `key` in place of this one's, chosen for the conversation,
    /// with the effort where it takes that.
    fn choosing(self, key: &str, config: &swage_config::ResolvedConfig) -> Self {
        Self {
            model: key.to_owned(),
            effort: conversation_effort::fitted_to_model(self.effort, config, key),
            follows_default: false,
        }
    }

    /// `before` in place of what `after` made of it, answered by `key`. An
    /// effort chosen since stays, where the model takes it.
    fn back_to(
        self,
        before: &Self,
        after: &Self,
        key: &str,
        config: &swage_config::ResolvedConfig,
    ) -> Self {
        // The model that answered before had this effort already, whether or
        // not the catalogue says that it takes it.
        let effort = if self.effort != after.effort {
            conversation_effort::fitted_to_model(self.effort, config, key)
        } else if key == before.model {
            before.effort
        } else {
            conversation_effort::fitted_to_model(before.effort, config, key)
        };
        Self {
            model: key.to_owned(),
            effort,
            follows_default: before.follows_default && config.models.default == key,
        }
    }
}

/// What came of putting a conversation's model back.
pub(crate) enum WentBack {
    /// It went back, to this.
    Now(Answering),
    /// It stood as before already.
    Already(Answering),
    /// Another model chosen since stays.
    Not,
}

/// Make `model` the conversation's model: one that the catalogue its next
/// turn is admitted under offers, by its key or by an alias. A change is
/// recorded as a `configuration_change` against the conversation, with the
/// model before and after, attributed to `caller`. Choosing the model the
/// conversation already has changes no model, and returns an effort that the
/// model does not take to its default. Returns what answered before and what
/// answers now.
pub(crate) async fn select(
    state: &AppState,
    session_id: Uuid,
    model: &str,
    caller: RouteCaller,
) -> Result<(Answering, Answering), GatewayError> {
    let writer = keep_change::writer(state).await;
    let (_, config) = next_admission(state, session_id).await?;
    let key = turn::resolve_requested_turn_model(&config, model)?;
    let turn = state.effort_changes.take_turn(session_id).await;
    // Once the choice may be written, stopping the tool must leave its
    // question and deadline in place too.
    let task_state = state.clone();
    let chosen = state.committed_changes.spawn(async move {
        let state = task_state;
        let mut choice = ModelChoice::by(&state, session_id, caller.agent()).await?;
        let session = state
            .storage
            .get_session(session_id)
            .await?
            .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
        let now = Answering::of(&session, &config);
        let next = match choice.unsettled(session_id) {
            // An agent that goes back to what answered before its change is
            // undoing it, and leaves the conversation as it had been.
            Some((was, made)) if was.model == key => {
                now.clone().back_to(&was, &made, &key, &config)
            }
            _ => now.clone().choosing(&key, &config),
        };
        choice.begin(&state, session_id, &now, &next).await?;
        let changed = change(
            &state,
            session_id,
            turn,
            &config,
            caller.config_change(),
            |_| Some(next),
        )
        .await;
        let (before, session) = match changed {
            Ok(changed) => changed,
            Err(error) => {
                choice.abandon(&state).await;
                return Err(error);
            }
        };
        choice.finish(&state, writer).await?;
        Ok((before, Answering::of(&session, &config)))
    });
    chosen.await.map_err(|error| {
        GatewayError::RuntimeError(format!("Choosing the conversation model failed: {error}"))
    })?
}

/// Put `before` back where the conversation still has what `after` made of
/// it. An effort chosen since stays, where the model takes it. The caller
/// holds the settings writer lock.
pub(crate) async fn put_back(
    state: &AppState,
    _settings: &keep_change::Writer,
    session_id: Uuid,
    before: &Answering,
    after: &Answering,
) -> Result<WentBack, GatewayError> {
    let (_, config) = next_admission(state, session_id).await?;
    let turn = state.effort_changes.take_turn(session_id).await;
    let session = state
        .storage
        .get_session(session_id)
        .await?
        .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
    let now = Answering::of(&session, &config);
    if now.follows_default == before.follows_default
        && (before.follows_default || now.model == before.model)
    {
        return Ok(WentBack::Already(now));
    }
    if now.model != after.model {
        return Ok(WentBack::Not);
    }
    let default = &config.models.default;
    let model = if before.follows_default && !default.is_empty() {
        default.clone()
    } else {
        turn::resolve_requested_turn_model(&config, &before.model)?
    };
    let caller = ConfigChangeCaller::NOT_KEPT;
    let (_, session) = change(state, session_id, turn, &config, caller, |now| {
        Some(now.back_to(before, after, &model, &config))
    })
    .await?;
    Ok(WentBack::Now(Answering::of(&session, &config)))
}

/// The key of the offered model that a message to be kept waiting chose.
pub(crate) async fn offered(
    state: &AppState,
    session_id: Uuid,
    choice: &str,
) -> Result<String, GatewayError> {
    let (_, config) = next_admission(state, session_id).await?;
    turn::resolve_offered_model_key(&config, choice)
}

/// Make the model a waiting message was sent for, an offered key, the
/// conversation's own, as the message would were it to run at once.
pub(crate) async fn take_from_message(
    state: &AppState,
    session_id: Uuid,
    key: &str,
) -> Result<(), GatewayError> {
    let _settings = state.config_updates.lock().await;
    let (session, config) = next_admission(state, session_id).await?;
    make_own(
        state,
        session,
        &config,
        key,
        ConfigChangeCaller::MODEL_CHOICE,
    )
    .await?;
    Ok(())
}

/// The conversation, and the configuration its next turn is admitted under.
async fn next_admission(
    state: &AppState,
    session_id: Uuid,
) -> Result<(Session, swage_config::ResolvedConfig), GatewayError> {
    let session = state
        .storage
        .get_session(session_id)
        .await?
        .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
    let topic =
        state
            .topic_store
            .get(session.topic_id)
            .await?
            .ok_or(GatewayError::TopicNotFound {
                id: session.topic_id,
            })?;
    let (config, _) =
        turn::resolve_turn_admission_config(state, &topic.location(), &session, None).await?;
    Ok((session, config))
}

/// Make the offered model `key` the conversation's own from its next turn,
/// as [`select`] does, for a message that carries the model it was sent
/// with. Every message carries one, so one naming the model the conversation
/// already has changes nothing, its effort included. Returns the session as
/// it now stands.
pub(crate) async fn make_own(
    state: &AppState,
    session: Session,
    config: &swage_config::ResolvedConfig,
    key: &str,
    caller: ConfigChangeCaller<'_>,
) -> Result<Session, GatewayError> {
    if is_own(&session, key) {
        return Ok(session);
    }
    let turn = state.effort_changes.take_turn(session.id).await;
    let (_, session) = change(state, session.id, turn, config, caller, |now| {
        Some(now.choosing(key, config))
    })
    .await?;
    keep_change::chosen_with_a_message(state, session.id).await?;
    Ok(session)
}

fn is_own(session: &Session, key: &str) -> bool {
    has_chosen(session, Some(key))
}

/// Whether `key` is the model chosen for the session, or none is.
fn has_chosen(session: &Session, key: Option<&str>) -> bool {
    session.selected_model_id.as_deref() == key && session.unmatched_model_choice.is_none()
}

/// Keep the model, the effort fitted to it and the record of each change in
/// one write, so that the conversation never holds a new model with an
/// effort it does not take or a change that nothing records. It is made in
/// the session's turn among its effort changes, since it may be one.
///
/// `next` says, of what answers then, what is to answer; none leaves
/// everything as it is. Returns what
/// answered before, and the session as it now stands.
async fn change(
    state: &AppState,
    session_id: Uuid,
    _turn: tokio::sync::OwnedMutexGuard<()>,
    config: &swage_config::ResolvedConfig,
    caller: ConfigChangeCaller<'_>,
    next: impl FnOnce(Answering) -> Option<Answering>,
) -> Result<(Answering, Session), GatewayError> {
    let session = state
        .storage
        .get_session(session_id)
        .await?
        .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
    let before = Answering::of(&session, config);
    let Some(next) = next(before.clone()) else {
        return Ok((before, session));
    };
    let key = next.model.as_str();
    let chosen = (!next.follows_default).then_some(key);
    let mut metadata = Vec::new();
    let mut records = Vec::new();
    if !has_chosen(&session, chosen) {
        let prior = &session.selected_model_id;
        let (source, actor_session) = caller.audit_fields();
        records.push(config_change_event(ConfigChange {
            entity_kind: swage_tool::configuration::CONVERSATION.kind(),
            entity_id: &session_id.to_string(),
            action: "set_conversation_model",
            source,
            session_id: actor_session.or(Some(session_id)),
            summary: &format!(
                "conversation model changed from {} to {}",
                prior.as_deref().unwrap_or("its default"),
                chosen.unwrap_or("its default")
            ),
            prior_state: Some(serde_json::json!({ "model": prior })),
            new_state: Some(serde_json::json!({ "model": chosen })),
        }));
    }
    if next.effort != before.effort {
        metadata.push((
            conversation_effort::EFFORT_METADATA_KEY,
            next.effort.map(|effort| serde_json::json!(effort)),
        ));
        records.push(conversation_effort::change_event(
            session_id,
            before.effort,
            next.effort,
            caller,
        ));
    }
    if records.is_empty() {
        return Ok((before, session));
    }
    let session = state
        .storage
        .change_session_model(session_id, chosen.map(str::to_owned), metadata, records)
        .await?;
    crate::service::announce_session_updated(&state.broadcast, session_id);
    Ok((before, session))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_storage::{SessionStore, SqliteStorage, TopicStore};

    use super::*;
    use crate::config_change::{AgentCaller, RouteCaller};

    /// A change of model is recorded against the conversation with the
    /// model before and after, as the caller's; naming the model it already
    /// has records nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_of_model_is_recorded_as_its_callers_and_a_repeat_is_not() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let general = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(general.id))
            .await
            .unwrap();
        let agent_session = storage
            .create_session(swage_storage::fixtures::new_session(general.id))
            .await
            .unwrap()
            .id;
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let caller: RouteCaller = AgentCaller {
            tool: "conversation",
            session_id: agent_session,
            agent_id: "gateway".into(),
            turn_id: None,
            access: None,
            reply_control: None,
        }
        .into();
        let config = swage_config::ResolvedConfig::default();

        let session = make_own(&state, session, &config, "chosen", caller.config_change())
            .await
            .unwrap();
        assert_eq!(session.selected_model_id.as_deref(), Some("chosen"));
        make_own(&state, session, &config, "chosen", caller.config_change())
            .await
            .unwrap();

        let changes: Vec<_> = state
            .storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.metadata["action"] == "set_conversation_model")
            .collect();
        assert_eq!(changes.len(), 1, "{changes:?}");
        let change = &changes[0];
        assert_eq!(change.session_id, Some(agent_session));
        assert_eq!(change.metadata["source"], "conversation");
        assert_eq!(
            change.metadata["prior_state"]["model"],
            serde_json::Value::Null
        );
        assert_eq!(change.metadata["new_state"]["model"], "chosen");
    }

    /// A conversation offered `careful`, which answers to `best` and takes
    /// low effort alone, and `quick`, which takes every level.
    async fn offered_two() -> (AppState, uuid::Uuid) {
        use swage_protocol::client::settings::{Effort, EffortCapability};

        let model = |aliases: &[&str], levels: Vec<Effort>| swage_config::ModelEndpointConfig {
            provider_id: "maker".into(),
            model_id: "a-model".into(),
            aliases: aliases.iter().map(|alias| (*alias).to_owned()).collect(),
            capabilities: swage_config::ModelCapabilitiesConfig {
                effort: Some(EffortCapability::Levels {
                    levels,
                    can_disable: false,
                }),
                ..Default::default()
            },
            offered: true,
            ..Default::default()
        };
        let mut config = swage_config::ResolvedConfig::default();
        config.providers.entries.insert(
            "maker".into(),
            swage_config::ProviderEndpointConfig::default(),
        );
        config
            .models
            .entries
            .insert("careful".into(), model(&["best"], vec![Effort::Low]));
        config.models.entries.insert(
            "quick".into(),
            model(&[], vec![Effort::Low, Effort::Medium, Effort::High]),
        );
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let (state, session_id) = crate::test_support::make_state_with_provider_and_root(
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            storage,
            None,
        )
        .await;
        state.replace_runtime(
            config,
            state.active_provider(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
        );
        (state, session_id)
    }

    async fn stored(state: &AppState, session_id: uuid::Uuid) -> Session {
        state
            .storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_model_is_chosen_by_its_alias_as_by_its_key() {
        let (state, session_id) = offered_two().await;
        for (named, key) in [("best", "careful"), ("quick", "quick")] {
            let (_, chosen) = select(&state, session_id, named, RouteCaller::PERSON)
                .await
                .unwrap_or_else(|error| panic!("{named}: {error}"));
            assert_eq!(chosen.model, key);
            assert_eq!(
                stored(&state, session_id)
                    .await
                    .selected_model_id
                    .as_deref(),
                Some(key)
            );
        }
        assert!(
            select(&state, session_id, "worst", RouteCaller::PERSON)
                .await
                .is_err()
        );
    }

    /// A conversation holding a model with an effort it does not take, as a
    /// change cut off part-way on 0.1.0 or earlier left one.
    #[tokio::test(flavor = "multi_thread")]
    async fn choosing_the_same_model_again_returns_an_effort_it_does_not_take() {
        let (state, session_id) = offered_two().await;
        state
            .storage
            .set_session_selected_model(session_id, Some("careful".into()))
            .await
            .unwrap();
        state
            .storage
            .set_session_metadata_key(session_id, "effort", serde_json::json!("high"))
            .await
            .unwrap();

        select(&state, session_id, "careful", RouteCaller::PERSON)
            .await
            .unwrap();

        let session = stored(&state, session_id).await;
        assert_eq!(conversation_effort::chosen_effort(&session), None);
        assert_eq!(session.selected_model_id.as_deref(), Some("careful"));
    }

    /// The model, its effort and the records are one write: an audit event
    /// the store refuses leaves the conversation as it was.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_that_cannot_be_recorded_changes_nothing() {
        use swage_storage::AuditStore;

        let storage = SqliteStorage::in_memory().unwrap();
        let general = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(general.id))
            .await
            .unwrap();
        storage
            .set_session_metadata_key(session.id, "effort", serde_json::json!("high"))
            .await
            .unwrap();
        let record = config_change_event(ConfigChange {
            entity_kind: "conversation",
            entity_id: "any",
            action: "set_conversation_model",
            source: "conversation",
            session_id: None,
            summary: "",
            prior_state: None,
            new_state: None,
        });
        storage.create_audit_event(record.clone()).await.unwrap();

        // The same id again is what the store refuses.
        let refused = storage
            .change_session_model(
                session.id,
                Some("careful".into()),
                vec![("effort", None)],
                vec![record],
            )
            .await;

        assert!(refused.is_err());
        let session = storage.get_session(session.id).await.unwrap().unwrap();
        assert_eq!(session.selected_model_id, None);
        assert!(conversation_effort::chosen_effort(&session).is_some());
    }
}
