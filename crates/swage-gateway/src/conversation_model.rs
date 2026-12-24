//! The model a conversation runs on, as the person chooses it in the
//! composer: the choice a message carries when it is sent, and the route
//! that makes a model the conversation's from its next turn.

use swage_core::GatewayError;
use uuid::Uuid;

use crate::{state::AppState, turn};

/// Make `model` the conversation's model, as the catalogue its next turn
/// is admitted under offers it by that key. A change is recorded as a
/// `configuration_change` against the conversation, with the model before
/// and after, attributed to `caller`.
pub(crate) async fn select(
    state: &AppState,
    session_id: Uuid,
    model: &str,
    caller: crate::config_change::ConfigChangeCaller<'_>,
) -> Result<String, GatewayError> {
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
    let _settings = state.config_updates.lock().await;
    let (config, _) =
        turn::resolve_turn_admission_config(state, &topic.location(), &session, None).await?;
    let key = turn::resolve_offered_model_key(&config, model)?;
    make_own(state, session, &config, &key, caller).await?;
    Ok(key)
}

/// Make the offered model `key` the conversation's own from its next turn:
/// keep it, record the change as a `configuration_change` against the
/// conversation with the model before and after, attributed to `caller`,
/// fit the conversation's effort to it, and tell open views. Naming the
/// model the conversation already has changes nothing, its effort
/// included. Returns the session as it now stands.
pub(crate) async fn make_own(
    state: &AppState,
    session: swage_storage::Session,
    config: &swage_config::ResolvedConfig,
    key: &str,
    caller: crate::config_change::ConfigChangeCaller<'_>,
) -> Result<swage_storage::Session, GatewayError> {
    if session.selected_model_id.as_deref() == Some(key) && session.unmatched_model_choice.is_none()
    {
        return Ok(session);
    }
    let session_id = session.id;
    let prior = session.selected_model_id.clone();
    let session = state
        .storage
        .set_session_selected_model(session_id, Some(key.to_owned()))
        .await?;
    let (source, actor_session) = caller.audit_fields();
    crate::config_change::record_config_change(
        state,
        crate::config_change::ConfigChange {
            entity_kind: swage_tool::configuration::CONVERSATION.kind(),
            entity_id: &session_id.to_string(),
            action: "set_conversation_model",
            source,
            session_id: actor_session.or(Some(session_id)),
            summary: &format!(
                "conversation model changed from {} to {key}",
                prior.as_deref().unwrap_or("its default")
            ),
            prior_state: Some(serde_json::json!({ "model": prior })),
            new_state: Some(serde_json::json!({ "model": key })),
        },
    )
    .await?;
    let session =
        crate::conversation_effort::fit_to_selected_model(state, session, config, key, caller)
            .await?;
    crate::service::announce_session_updated(&state.broadcast, session_id);
    Ok(session)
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
}
