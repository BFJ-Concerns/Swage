//! The effort a conversation's turns ask for.
//!
//! A conversation keeps the effort the person chose, in its metadata's
//! `effort` key, and each turn asks for it (`turn::requested_effort`);
//! with none kept, each turn takes its model's default effort. The person
//! can change it at any point: a change reaches the next turn, never the
//! one already running, whose requests were resolved when it started. A
//! person's message that makes another model the conversation's own returns
//! a chosen effort that model does not take to its default. Every change is
//! recorded with both values.

use swage_core::GatewayError;
use swage_protocol::client::conversation::{
    ConversationEffortResponse, SetConversationEffortRequest,
};
use swage_protocol::client::settings::Effort;
use swage_storage::model::Session;
use uuid::Uuid;

use crate::config_change::{ConfigChange, ConfigChangeCaller, record_config_change};
use crate::error::ApiError;
use crate::state::AppState;

/// The session metadata key a conversation's chosen effort is kept under.
pub(crate) const EFFORT_METADATA_KEY: &str = "effort";

/// The effort chosen for `session`, where one is kept. A worker session
/// pinned to no effort at all (`null`) has none chosen in this sense.
pub(crate) fn chosen_effort(session: &Session) -> Option<Effort> {
    session
        .metadata
        .as_ref()?
        .get(EFFORT_METADATA_KEY)
        .and_then(|value| serde_json::from_value(value.clone()).ok())
}

/// The effort a conversation's next turn asks for.
pub(crate) async fn read(
    state: &AppState,
    session_id: Uuid,
) -> Result<ConversationEffortResponse, ApiError> {
    let session = crate::permission_preset::read_session(state, session_id).await?;
    Ok(ConversationEffortResponse {
        effort: chosen_effort(&session),
    })
}

/// Set the effort a conversation's turns ask for, from its next turn on,
/// or clear it so each turn takes its model's default.
pub(crate) async fn set(
    state: &AppState,
    session_id: Uuid,
    request: SetConversationEffortRequest,
    caller: ConfigChangeCaller<'_>,
) -> Result<ConversationEffortResponse, ApiError> {
    apply(state, session_id, request.effort, caller).await?;
    Ok(ConversationEffortResponse {
        effort: request.effort,
    })
}

/// What [`apply`] found and did: the effort chosen before it, and whether
/// it changed that.
pub(crate) struct EffortChange {
    pub(crate) previous: Option<Effort>,
    pub(crate) changed: bool,
}

/// Make `next` the effort chosen for the conversation, or with `None`
/// clear its choice, reporting the effort it replaced.
pub(crate) async fn apply(
    state: &AppState,
    session_id: Uuid,
    next: Option<Effort>,
    caller: ConfigChangeCaller<'_>,
) -> Result<EffortChange, ApiError> {
    let session = crate::permission_preset::read_session(state, session_id).await?;
    let changed = change(state, &session, next, caller).await?.is_some();
    Ok(EffortChange {
        previous: chosen_effort(&session),
        changed,
    })
}

/// Return the conversation's chosen effort to its model's default where
/// the model a person's message has just made the conversation's own, `key`
/// in `config`, does not take it. A change of model already costs the
/// provider's whole cache, so the person is not asked again. An effort the
/// new model takes, and a model the catalogue cannot describe, leave it.
/// Returns the session as it now stands.
pub(crate) async fn fit_to_selected_model(
    state: &AppState,
    session: Session,
    config: &swage_config::ResolvedConfig,
    key: &str,
) -> Result<Session, GatewayError> {
    let Some(level) = chosen_effort(&session) else {
        return Ok(session);
    };
    let Some(model) = config.models.entries.get(key) else {
        return Ok(session);
    };
    let Some(provider) = config.providers.entries.get(&model.provider_id) else {
        return Ok(session);
    };
    if model.effort_choices(&provider.protocol).serves(level) {
        return Ok(session);
    }
    Ok(
        change(state, &session, None, ConfigChangeCaller::MODEL_CHOICE)
            .await?
            .unwrap_or(session),
    )
}

/// Keep `next` as `session`'s chosen effort, record the change with both
/// values and tell open views, returning the session as the store now
/// holds it; asking for the effort it has changes nothing.
async fn change(
    state: &AppState,
    session: &Session,
    next: Option<Effort>,
    caller: ConfigChangeCaller<'_>,
) -> Result<Option<Session>, GatewayError> {
    let session_id = session.id;
    let prior = chosen_effort(session);
    if prior == next {
        return Ok(None);
    }
    let changed = match next {
        Some(effort) => {
            state
                .storage
                .set_session_metadata_key(
                    session_id,
                    EFFORT_METADATA_KEY,
                    serde_json::json!(effort),
                )
                .await?
        }
        None => {
            state
                .storage
                .clear_session_metadata_key(session_id, EFFORT_METADATA_KEY)
                .await?
        }
    };
    let describe = |effort: Option<Effort>| {
        effort.map_or_else(|| "its model's default".to_owned(), |e| e.to_string())
    };
    let (source, actor_session) = caller.audit_fields();
    record_config_change(
        state,
        ConfigChange {
            entity_kind: swage_tool::configuration::SESSION_EFFORT.kind(),
            entity_id: &session_id.to_string(),
            action: "set_session_effort",
            source,
            session_id: actor_session.or(Some(session_id)),
            summary: &format!(
                "session effort changed from {} to {}",
                describe(prior),
                describe(next)
            ),
            prior_state: Some(serde_json::json!({ "effort": prior })),
            new_state: Some(serde_json::json!({ "effort": next })),
        },
    )
    .await?;
    crate::service::announce_session_updated(&state.broadcast, session_id);
    Ok(Some(changed))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_storage::{SessionStore, SqliteStorage, TopicStore};

    use super::*;

    async fn fixture(config: swage_config::ResolvedConfig) -> (AppState, Uuid, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let general = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(general.id))
            .await
            .unwrap();
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![]))
                as Arc<dyn swage_provider::LlmProvider>,
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_path_buf(),
        );
        (state, session.id, root)
    }

    fn effort_request(effort: Option<Effort>) -> SetConversationEffortRequest {
        SetConversationEffortRequest { effort }
    }

    async fn effort_changes(state: &AppState, session_id: Uuid) -> Vec<serde_json::Value> {
        state
            .storage
            .list_audit_events_by_session(session_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.metadata["action"] == "set_session_effort")
            .map(|event| event.metadata)
            .collect()
    }

    async fn next_turn_effort(
        state: &AppState,
        session_id: Uuid,
        config: &swage_config::ResolvedConfig,
    ) -> Option<Effort> {
        let session = state
            .storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap();
        crate::turn::requested_effort(None, session.metadata.as_ref(), Some("chosen"), config)
            .unwrap()
    }

    fn config_with_model_default(default: Effort) -> swage_config::ResolvedConfig {
        let mut config = swage_config::ResolvedConfig::default();
        config.models.entries.insert(
            "chosen".to_owned(),
            swage_config::ModelEndpointConfig {
                default_effort: Some(default),
                ..Default::default()
            },
        );
        config
    }

    /// A conversation's effort changes part-way through, the next turn
    /// asks for it, and clearing it hands each turn back to its model's
    /// default while every other metadata key stays as it was.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_changed_effort_reaches_the_next_turn_and_clearing_it_restores_the_default() {
        let config = config_with_model_default(Effort::Low);
        let (state, session_id, _root) = fixture(config.clone()).await;
        state
            .storage
            .set_session_metadata_key(session_id, "kept", serde_json::json!("as it was"))
            .await
            .unwrap();
        let mut updates = state.broadcast.subscribe();

        let set = set(
            &state,
            session_id,
            effort_request(Some(Effort::High)),
            ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap();
        assert_eq!(set.effort, Some(Effort::High));
        assert_eq!(
            read(&state, session_id).await.unwrap().effort,
            Some(Effort::High)
        );
        assert_eq!(
            next_turn_effort(&state, session_id, &config).await,
            Some(Effort::High)
        );
        assert!(
            updates.try_recv().is_ok(),
            "open views hear the session changed"
        );

        let cleared = super::set(
            &state,
            session_id,
            effort_request(None),
            ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap();
        assert_eq!(cleared.effort, None);
        let session = state
            .storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap();
        let metadata = session.metadata.unwrap();
        assert!(metadata.get(EFFORT_METADATA_KEY).is_none(), "{metadata}");
        assert_eq!(metadata["kept"], "as it was");
        assert_eq!(
            next_turn_effort(&state, session_id, &config).await,
            Some(Effort::Low)
        );

        let changes: Vec<_> = effort_changes(&state, session_id)
            .await
            .into_iter()
            .map(|change| {
                (
                    change["prior_state"]["effort"].clone(),
                    change["new_state"]["effort"].clone(),
                )
            })
            .collect();
        assert_eq!(changes.len(), 2, "{changes:?}");
        let null = serde_json::Value::Null;
        assert!(
            changes.contains(&(null.clone(), "high".into())),
            "{changes:?}"
        );
        assert!(changes.contains(&("high".into(), null)), "{changes:?}");
    }

    /// Asking for the effort the conversation already has changes and
    /// records nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_effort_already_chosen_is_not_recorded_again() {
        let (state, session_id, _root) = fixture(Default::default()).await;
        for _ in 0..2 {
            set(
                &state,
                session_id,
                effort_request(Some(Effort::Medium)),
                ConfigChangeCaller::OPERATOR_HTTP,
            )
            .await
            .unwrap();
        }
        assert_eq!(effort_changes(&state, session_id).await.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_conversation_that_does_not_exist_is_not_found() {
        let (state, _, _root) = fixture(Default::default()).await;
        let error = set(
            &state,
            Uuid::new_v4(),
            effort_request(Some(Effort::High)),
            ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.code(),
            swage_protocol::client::error::ErrorCode::NotFound
        );
    }
}
