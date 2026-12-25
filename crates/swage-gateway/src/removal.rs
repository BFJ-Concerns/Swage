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
//! so stopping the conversations that were deleted again afterwards reaches
//! it, and nothing is admitted later: admission reads the conversation first.

use std::time::{Duration, Instant};

use serde_json::json;
use swage_core::GatewayError;
use swage_protocol::client::workflow::WorkflowRunCancellation;
use uuid::Uuid;

use crate::{
    config_change::{Changed, RouteCaller, record_callers_change},
    service::{ConversationService, TopicService},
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
    // A schedule's run working in it ended with it.
    crate::schedule::notify_schedules_changed(state);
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

/// How long a topic's deletion waits for the workflow runs in it to end.
const RUNS_END_WITHIN: Duration = Duration::from_secs(30);

/// The pause between looks at a topic whose workflow runs are ending.
const RUNS_END_POLL: Duration = Duration::from_millis(25);

/// Delete a topic with its conversations and workflow runs, stopping those
/// still running. A topic that cannot be deleted is refused before anything
/// in it is stopped.
pub(crate) async fn remove_topic(
    state: &AppState,
    id: Uuid,
    caller: &RouteCaller,
) -> Result<(), GatewayError> {
    TopicService::for_gateway(state)
        .check_deletable(id)
        .await
        .map_err(|refused| match refused {
            GatewayError::TopicConflict(why) => {
                GatewayError::TopicConflict(format!("{why} Nothing in it was stopped."))
            }
            other => other,
        })?;
    // A run goes on in its record until it has wound down, and is the
    // topic's until then. Each pass also stops what began since the last.
    let deadline = Instant::now() + RUNS_END_WITHIN;
    let sessions = loop {
        // A run starts conversations of its own, so the runs go first.
        let unstopped = stop_workflow_runs(state, id, caller).await?;
        for session in state.storage.list_by_topic(id).await? {
            stop_work(state, session.id).await;
        }
        if let Some(sessions) = crate::plugin::installation::delete_topic(state, id).await? {
            crate::schedule::notify_schedules_changed(state);
            break sessions;
        }
        if Instant::now() >= deadline {
            return Err(GatewayError::TopicConflict(format!(
                "The topic was not deleted, because a workflow run in it has not ended{}. \
                 What was running in it has been told to stop. Try again shortly.",
                unstopped.map_or_else(String::new, |why| format!(" ({why})"))
            )));
        }
        tokio::time::sleep(RUNS_END_POLL).await;
    };
    for session_id in sessions {
        stop_work(state, session_id).await;
        state.turn_ownership.forget_stopped(session_id);
    }
    Ok(())
}

/// Ask every workflow run open in the topic to stop, for `caller`. Returns
/// why one could not be asked, such as a run between two states: the next
/// pass asks it again.
async fn stop_workflow_runs(
    state: &AppState,
    topic_id: Uuid,
    caller: &RouteCaller,
) -> Result<Option<String>, GatewayError> {
    let mut unstopped = None;
    for run in state.storage.list_workflow_runs(topic_id).await? {
        if crate::tool::workflow_run_status::is_terminal_run_state(&run.state) {
            continue;
        }
        let stopped = crate::workflow::cancel_workflow_run(
            state,
            run.id,
            WorkflowRunCancellation {
                source: "topic deletion".into(),
                session_id: caller.session_id(),
                actor: caller.agent().map(|agent| agent.agent_id.to_string()),
                requested_at: chrono::Utc::now(),
            },
        )
        .await;
        if let Err(error) = stopped {
            unstopped = Some(error.message().to_owned());
        }
    }
    Ok(unstopped)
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
