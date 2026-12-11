//! Delivery of completed detached delegations into the parent's thread.

use swage_agent::AgentError;
use swage_storage::MessageOrigin;

use std::sync::Arc;

use swage_storage::store::ThreadStore;

use super::{AppState, GatewayError, Uuid};
use crate::service::{PlatformMessage, append_platform_message};

/// Which turn a delivery attaches its notices to.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DeliveryPoint {
    /// A turn of the thread beginning or ending: everything waiting is
    /// attached to it.
    Turn(Uuid),
    /// A result arriving while no turn runs on the thread: a child that ended
    /// before the thread's last turn did is attached to that turn, whose
    /// reply could give only its earlier state; one that ended later stands
    /// on its own.
    Idle,
}

/// Deliveries into each thread, one at a time, so a result arriving as a
/// turn ends is delivered by one of them and never by both. A thread's gate
/// is dropped once nobody waits on it.
#[derive(Default)]
pub(crate) struct ThreadDeliveries(
    std::sync::Mutex<std::collections::HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>,
);

impl ThreadDeliveries {
    fn gates(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>
    {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn gate(&self, thread_id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(self.gates().entry(thread_id).or_default())
    }

    fn release(&self, thread_id: Uuid, gate: Arc<tokio::sync::Mutex<()>>) {
        drop(gate);
        let mut gates = self.gates();
        if gates
            .get(&thread_id)
            .is_some_and(|gate| Arc::strong_count(gate) == 1)
        {
            gates.remove(&thread_id);
        }
    }
}

/// Deliver completed detached delegations. A detached child's Result is
/// delivered at the first of three points: as it arrives, when no turn runs
/// on its parent's thread ([`deliver_to_idle_thread`]); as the turn running
/// when it arrived ends, so the child is reported with that turn's reply
/// rather than left standing as the launch state the reply gave; or as the
/// thread's next turn begins, so its model reads the result. Each point
/// delivers everything addressed to the thread that waits, so a delivery
/// that fails is made by the next. Each Result is appended as a durable
/// platform message of origin `delegation`, so the result enters the thread
/// record — labelled by its origin in the UI, announced to open views, part
/// of the audit trail, and carried to the model inside the delivered-material
/// frame, never as instructions. User role, deliberately: the history rebuild
/// carries Tool-role rows only when they answer a recorded tool call
/// (providers reject orphaned tool results), so a platform-delivered
/// notification rides the same role a channel or scheduled message would,
/// with the recorded origin naming its real sender. Record the result before
/// claiming it so a failed write leaves it available for the next delivery.
/// If a delivery hook blocks a result, the thread records the refusal without
/// exposing the child's output.
pub(super) async fn deliver_detached_results(
    state: &AppState,
    session_id: Uuid,
    agent_id: &str,
    thread_id: Uuid,
    point: DeliveryPoint,
) -> Result<(), GatewayError> {
    let gate = state.thread_deliveries.gate(thread_id);
    let delivered = {
        let _one_at_a_time = gate.lock().await;
        deliver_waiting(state, session_id, agent_id, thread_id, point).await
    };
    state.thread_deliveries.release(thread_id, gate);
    delivered
}

/// Deliver what waits for `thread_id` now, unless a turn is running on it:
/// that turn delivers it as it ends.
pub(crate) async fn deliver_to_idle_thread(
    state: &AppState,
    thread_id: Uuid,
) -> Result<(), GatewayError> {
    let Some(thread) = ThreadStore::get(state.storage.as_ref(), thread_id).await? else {
        return Ok(());
    };
    deliver_detached_results(
        state,
        thread.session_id,
        &thread.agent_id,
        thread_id,
        DeliveryPoint::Idle,
    )
    .await
}

async fn deliver_waiting(
    state: &AppState,
    session_id: Uuid,
    agent_id: &str,
    thread_id: Uuid,
    point: DeliveryPoint,
) -> Result<(), GatewayError> {
    // Read under the thread's gate: a turn that begins or ends after this
    // read makes its own delivery once the gate is free.
    let last_turn = match point {
        DeliveryPoint::Turn(_) => None,
        DeliveryPoint::Idle => {
            let last = state.storage.list_turns_by_thread(thread_id).await?.pop();
            if last.as_ref().is_some_and(|turn| !turn.state.is_terminal()) {
                return Ok(());
            }
            last
        }
    };
    let pending_results = swage_agent::mailbox::pending_results(&state.storage, agent_id)
        .await
        .map_err(|error| GatewayError::WebSocketError(error.to_string()))?;
    // The mailbox is the agent's, and an agent may run several sessions,
    // each with several threads: a Result that names the parent session
    // and thread it belongs to (recovery writes one so) is delivered only
    // there; one that names none is the agent's to take in whichever of
    // its sessions turns next.
    let here_session = session_id.to_string();
    let here_thread = thread_id.to_string();
    let named = |result: &swage_storage::model::AgentMessage, key: &str| {
        result
            .payload
            .get(key)
            .and_then(|value| value.as_str())
            .map(str::to_owned)
    };
    let addressed_here = |result: &swage_storage::model::AgentMessage| match point {
        DeliveryPoint::Turn(_) => {
            named(result, "parent_session_id").is_none_or(|parent| parent == here_session)
                && named(result, "parent_thread_id").is_none_or(|parent| parent == here_thread)
        }
        // Arrival delivers only what names this thread: an unaddressed
        // Result waits for whichever of the agent's sessions turns next.
        DeliveryPoint::Idle => {
            named(result, "parent_session_id").as_deref() == Some(here_session.as_str())
                && named(result, "parent_thread_id").as_deref() == Some(here_thread.as_str())
        }
    };
    let router = state.message_router();
    for result in pending_results
        .iter()
        .filter(|result| addressed_here(result))
    {
        let content = match router.check_delivery(result).await {
            Ok(()) => render_delegation_result(result),
            Err(AgentError::HookBlocked { reason, .. }) => format!(
                "Delegated agent {}'s result was blocked before delivery ({reason}).",
                result.sender_agent_id
            ),
            Err(error) => return Err(GatewayError::WebSocketError(error.to_string())),
        };
        let turn_id = match point {
            DeliveryPoint::Turn(turn_id) => Some(turn_id),
            DeliveryPoint::Idle => match &last_turn {
                Some(last) => ended_before(state, result, last).await.then_some(last.id),
                None => None,
            },
        };
        append_platform_message(
            state,
            PlatformMessage {
                session_id,
                thread_id,
                turn_id,
                agent_id: agent_id.to_owned(),
                origin: MessageOrigin::Delegation,
                content,
            },
        )
        .await?;
        // A blocked Result is already failed by the router and no longer
        // pending; the claim is a no-op for it and marks a passed one
        // delivered.
        swage_agent::mailbox::claim_result(&state.storage, result.id)
            .await
            .map_err(|error| GatewayError::WebSocketError(error.to_string()))?;
    }
    Ok(())
}

/// Whether the child that sent `result` ended before `turn` did, read from
/// the child thread's last turn. A child or turn with no recorded ending
/// reads as not.
async fn ended_before(
    state: &AppState,
    result: &swage_storage::model::AgentMessage,
    turn: &swage_storage::model::Turn,
) -> bool {
    let Some(turn_ended) = turn.completed_at else {
        return false;
    };
    let Some(child_thread) = result
        .payload
        .get("child_thread_id")
        .and_then(|value| value.as_str())
        .and_then(|value| Uuid::parse_str(value).ok())
    else {
        return false;
    };
    match state.storage.list_turns_by_thread(child_thread).await {
        Ok(turns) => turns
            .last()
            .and_then(|child| child.completed_at)
            .is_some_and(|child_ended| child_ended <= turn_ended),
        Err(error) => {
            tracing::warn!(%error, %child_thread, "the child's ending could not be read; its notice stands on its own");
            false
        }
    }
}

/// Render a completed delegation's Result message as thread content.
///
/// Reads the payload the delegation path writes — `response` with optional
/// `structured_output`, or `error` for a failed child — and falls back to
/// the raw JSON for any other shape, so an unrecognised payload is still
/// delivered rather than dropped.
pub(super) fn render_delegation_result(result: &swage_storage::model::AgentMessage) -> String {
    let sender = &result.sender_agent_id;
    let text_of = |key: &str| result.payload.get(key).and_then(|v| v.as_str());
    // A fate is read from the payload's error first: a refusal or a
    // failure may carry the text the child produced, and that text does
    // not make it a completion.
    let mut text = match (text_of("error"), text_of("response")) {
        (Some(error), response) => {
            let refused = result.payload.get("refused").and_then(|v| v.as_bool()) == Some(true);
            let heading = if refused {
                format!("Delegated agent {sender} refused the task")
            } else {
                format!("Delegated agent {sender} failed: {error}")
            };
            match response.filter(|text| !text.is_empty()) {
                Some(response) => format!("{heading}:\n{response}"),
                None => heading,
            }
        }
        (None, Some(response)) => match text_of("incomplete_reason") {
            Some(reason) => format!("Delegated agent {sender} incomplete ({reason}):\n{response}"),
            None => format!("Delegated agent {sender} completed:\n{response}"),
        },
        (None, None) => format!(
            "Delegated agent {sender} finished:\n{}",
            serde_json::to_string_pretty(&result.payload)
                .unwrap_or_else(|_| result.payload.to_string())
        ),
    };
    if let Some(structured) = result.payload.get("structured_output") {
        let rendered =
            serde_json::to_string_pretty(structured).unwrap_or_else(|_| structured.to_string());
        text.push_str("\n\nStructured output:\n```json\n");
        text.push_str(&rendered);
        text.push_str("\n```");
    }
    text
}

#[cfg(test)]
mod delivery_tests;
