//! Deleting a conversation, or a topic with every conversation in it.
//!
//! Deleting the rows ends nothing that is running: a turn holds a provider
//! request open and goes on paying for it, with nowhere left to write its
//! reply. So whatever runs in a conversation is stopped, and waited for,
//! while the conversation is still there to record how it ended
//! ([`stop_work`]).
//!
//! Work may begin between that stop and the deletion, from a message queued
//! behind the turn that was stopped. It was admitted before the rows went,
//! so stopping the same conversations again afterwards reaches it, and
//! nothing is admitted later: admission reads the conversation first.

use serde_json::json;
use swage_core::GatewayError;
use swage_protocol::client::workflow::WorkflowRunCancellation;
use uuid::Uuid;

use crate::{
    config_change::{Changed, RouteCaller, record_callers_change},
    service::ConversationService,
    state::AppState,
};

/// Delete a conversation, stopping what runs in it, and record the deletion
/// as `caller`'s. The record is filed under no conversation, since the
/// deletion would take one filed under this.
pub(crate) async fn delete_conversation(
    state: &AppState,
    id: Uuid,
    caller: &RouteCaller,
) -> Result<(), GatewayError> {
    let session = state
        .storage
        .get_session(id)
        .await?
        .ok_or(GatewayError::ConversationNotFound { id })?;
    stop_work(state, id).await;
    ConversationService::new(state.storage.clone(), state.topic_store.clone())
        .with_broadcast(state.broadcast.clone())
        .delete_conversation(id)
        .await?;
    stop_work(state, id).await;
    state.turn_ownership.forget_stopped(id);
    record_callers_change(
        state,
        caller,
        Changed {
            entity_kind: swage_tool::configuration::CONVERSATION.kind(),
            entity_id: id,
            conversation: Some(id),
        },
        "delete_conversation",
        "Deleted a conversation",
        Some(json!({
            "agent_id": session.agent_id,
            "topic_id": session.topic_id,
            "created_at": session.created_at,
        })),
        None,
    )
    .await
}

/// Delete a topic with its conversations and workflow runs, stopping those
/// still running.
pub(crate) async fn remove_topic(
    state: &AppState,
    id: Uuid,
    caller: &RouteCaller,
) -> Result<(), GatewayError> {
    // The general scope is never deleted, so nothing in it is stopped.
    if state
        .topic_store
        .get(id)
        .await?
        .is_some_and(|topic| topic.is_general)
    {
        return Err(GatewayError::TopicConflict(
            "the general scope is not a topic and cannot be deleted".into(),
        ));
    }
    // A run starts conversations of its own, so the runs go first.
    for run in state.storage.list_workflow_runs(id).await? {
        if matches!(run.state.as_str(), "completed" | "failed" | "cancelled") {
            continue;
        }
        crate::workflow::cancel_workflow_run(
            state,
            run.id,
            WorkflowRunCancellation {
                source: "topic deletion".into(),
                session_id: caller.session_id(),
                actor: caller.agent().map(|agent| agent.agent_id.to_string()),
                requested_at: chrono::Utc::now(),
            },
        )
        .await
        .map_err(|error| {
            GatewayError::TopicConflict(format!(
                "a workflow run in the topic could not be stopped: {}",
                error.message()
            ))
        })?;
    }
    for session in state.storage.list_by_topic(id).await? {
        stop_work(state, session.id).await;
    }
    let sessions = state.storage.list_by_topic(id).await?;
    crate::plugin::installation::delete_topic(state, id).await?;
    for session in sessions {
        stop_work(state, session.id).await;
        state.turn_ownership.forget_stopped(session.id);
    }
    Ok(())
}

/// Stop every turn and reply control running in a conversation, wait for
/// each to end, and stop its plugin processes.
async fn stop_work(state: &AppState, session_id: Uuid) {
    // A turn's Stop leaves the hooks told of its end running, and the turn
    // is not over until they are.
    let _closed = state.plugin_invocations.close_session(session_id);
    state
        .session_authority
        .transition(session_id)
        .await
        .stop_and_drain()
        .await;
    state.plugins.stop_session(session_id).await;
}

#[cfg(test)]
mod tests;
