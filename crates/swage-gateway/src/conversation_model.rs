//! The model a conversation runs on, as the person chooses it in the
//! composer: the choice a message carries when it is sent, and the route
//! that makes a model the conversation's from its next turn.

use swage_core::GatewayError;
use uuid::Uuid;

use crate::{state::AppState, turn};

/// Make `model` the conversation's model, as the catalogue its next turn
/// is admitted under offers it by that key.
pub(crate) async fn select(
    state: &AppState,
    session_id: Uuid,
    model: &str,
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
    // Naming the model the conversation already has changes nothing, its
    // effort included, as when the message runs at once.
    if session.selected_model_id.as_deref() != Some(key.as_str())
        || session.unmatched_model_choice.is_some()
    {
        let session = state
            .storage
            .set_session_selected_model(session_id, Some(key.clone()))
            .await?;
        crate::conversation_effort::fit_to_selected_model(state, session, &config, &key).await?;
        crate::service::announce_session_updated(&state.broadcast, session_id);
    }
    Ok(key)
}
