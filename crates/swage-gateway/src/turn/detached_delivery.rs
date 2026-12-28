//! Delivery of completed detached delegations into the parent's thread.

use swage_agent::AgentError;
use swage_storage::MessageOrigin;

use std::sync::Arc;

use swage_storage::store::ThreadStore;

use super::{AppState, GatewayError, Uuid};
use crate::service::{PlatformMessage, append_platform_message};

/// When a delivery is made. Wherever it is made, a child's notice is
/// attached to the first of the thread's turns that ended after the child
/// did: that turn's reply could give only the child's earlier state. Only a
/// child that ended after every ended turn depends on the point.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DeliveryPoint {
    /// A turn of the thread beginning or ending: a child that ended after
    /// every ended turn is attached to this one.
    Turn(Uuid),
    /// A result arriving: a child that ended after every ended turn waits
    /// for the turn running on the thread to end, and stands on its own
    /// where none runs.
    Arrival,
}

/// Deliveries into each thread, one at a time, so a result arriving as a
/// turn ends is delivered by one of them and never by both. A thread's gate
/// is dropped once nobody waits on it.
#[derive(Default)]
pub(crate) struct ThreadDeliveries {
    gates: std::sync::Mutex<std::collections::HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>,
    /// Whether a workflow notice could not be delivered since the last scan
    /// for the ones that wait.
    workflow_notice_missed: std::sync::atomic::AtomicBool,
}

impl ThreadDeliveries {
    fn gates(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>
    {
        self.gates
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

    fn workflow_notice_missed(&self) {
        self.workflow_notice_missed
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

/// Deliver completed detached delegations. A detached child's Result is
/// delivered at the first of three points: as it arrives
/// ([`deliver_on_arrival`]), unless it is the turn running on the parent's
/// thread that should report it; as a turn of the thread ends, so the child
/// is reported with that turn's reply rather than left standing as the
/// launch state the reply gave, or as the turn lets the conversation go
/// where it never got that far ([`deliver_as_turn_lets_go`]); or as the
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

/// Deliver what waits for `thread_id` as a Result arrives, leaving to the
/// turn running there any child that ended while it ran.
pub(crate) async fn deliver_on_arrival(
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
        DeliveryPoint::Arrival,
    )
    .await
}

/// Deliver what waited for the turn letting its conversation go. Called once
/// the turn's ending is recorded, whichever way it ended and whether or not
/// it ever opened, so a result that arrives later no longer waits for it. A
/// Stop that gave the turn's messages back leaves no turn to name a thread,
/// and each of the session's is looked at.
pub(super) async fn deliver_as_turn_lets_go(
    state: &AppState,
    session_id: Uuid,
    thread_id: Option<Uuid>,
) {
    let threads = match thread_id {
        Some(thread_id) => vec![thread_id],
        None => match state.storage.list_by_session(session_id).await {
            Ok(threads) => threads.into_iter().map(|thread| thread.id).collect(),
            Err(error) => {
                state.thread_deliveries.workflow_notice_missed();
                tracing::warn!(%error, %session_id, "could not find the threads a stopped turn may have kept waiting");
                return;
            }
        },
    };
    for thread_id in threads {
        if let Err(error) = deliver_on_arrival(state, thread_id).await {
            state.thread_deliveries.workflow_notice_missed();
            tracing::warn!(%error, %thread_id, "could not deliver what waited for the turn; it is tried again");
        }
    }
}

/// Try again to deliver workflow notices, where a delivery has failed since
/// this last ran.
pub(crate) async fn retry_workflow_notices(state: &AppState) {
    if state
        .thread_deliveries
        .workflow_notice_missed
        .swap(false, std::sync::atomic::Ordering::AcqRel)
    {
        deliver_workflow_arrivals(state, None).await;
    }
}

/// A run can end on an idle thread, or during another reply. At boot
/// recover any notices left between recording the ending and delivery.
pub(crate) async fn deliver_workflow_arrivals(state: &AppState, run_id: Option<Uuid>) {
    let pending = match state.storage.pending_workflow_notices(None, run_id).await {
        Ok(pending) => pending,
        Err(error) => {
            state.thread_deliveries.workflow_notice_missed();
            tracing::warn!(%error, "could not find workflow notices waiting for delivery");
            return;
        }
    };
    let threads: std::collections::HashSet<_> =
        pending.into_iter().map(|notice| notice.thread_id).collect();
    for thread in threads {
        if let Err(error) = deliver_on_arrival(state, thread).await {
            state.thread_deliveries.workflow_notice_missed();
            tracing::warn!(%error, %thread, "could not deliver a workflow notice");
        }
    }
}

async fn deliver_workflow_notices(
    state: &AppState,
    session_id: Uuid,
    agent_id: &str,
    thread_id: Uuid,
) -> Result<(), GatewayError> {
    // Re-read under the same thread gate as detached workers. The message
    // and its run link are written together, so a retry sees the receipt.
    for notice in state
        .storage
        .pending_workflow_notices(Some(thread_id), None)
        .await?
    {
        let id = notice.run_id;
        let run = match state.storage.get_workflow_run(id).await? {
            Some(run) => format!("“{}”", crate::workflow::RunName::of(state, &run)),
            None => "it started".into(),
        };
        let content = match notice.state.as_str() {
            _ if notice.not_resumable => {
                format!("The workflow run {run} was interrupted and could not be resumed.")
            }
            "completed" => format!("The workflow run {run} finished."),
            "failed" => format!("The workflow run {run} failed."),
            "cancelled" => format!("The workflow run {run} was cancelled."),
            _ => format!("The reply was stopped. The workflow run {run} was still in progress."),
        };
        crate::service::record_platform_message(
            state,
            PlatformMessage {
                session_id,
                thread_id,
                turn_id: notice.stopped_turn,
                origin: MessageOrigin::Workflow,
                content,
                agent_id: agent_id.to_owned(),
            },
            Some(id),
        )
        .await?;
    }
    Ok(())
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
    let turns = state.storage.list_turns_by_thread(thread_id).await?;
    let turn_running = turns.last().is_some_and(|turn| !turn.state.is_terminal());
    if (!turn_running || matches!(point, DeliveryPoint::Turn(_)))
        && let Err(error) = deliver_workflow_notices(state, session_id, agent_id, thread_id).await
    {
        // Tried again shortly, without holding up delegated results.
        state.thread_deliveries.workflow_notice_missed();
        tracing::warn!(%error, %thread_id, "could not deliver workflow notices");
    }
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
        DeliveryPoint::Arrival => {
            named(result, "parent_session_id").as_deref() == Some(here_session.as_str())
                && named(result, "parent_thread_id").as_deref() == Some(here_thread.as_str())
        }
    };
    let router = state.message_router();
    for result in pending_results
        .iter()
        .filter(|result| addressed_here(result))
    {
        let reply = child_ended_at(state, result).await.and_then(|child_ended| {
            turns.iter().find(|turn| {
                turn.state.is_terminal()
                    && turn
                        .completed_at
                        .is_some_and(|turn_ended| turn_ended >= child_ended)
            })
        });
        let turn_id = match (reply, point) {
            (Some(reply), _) => Some(reply.id),
            (None, DeliveryPoint::Turn(turn_id)) => Some(turn_id),
            (None, DeliveryPoint::Arrival) if turn_running => continue,
            (None, DeliveryPoint::Arrival) => None,
        };
        let content = match router.check_delivery(result).await {
            Ok(()) => render_delegation_result(result),
            Err(AgentError::HookBlocked { reason, .. }) => format!(
                "Delegated agent {}'s result was blocked before delivery ({reason}).",
                result.sender_agent_id
            ),
            Err(error) => return Err(GatewayError::WebSocketError(error.to_string())),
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

/// When the child that sent `result` ended: the ending of the child turn
/// the Result names, or, for a Result that names none, of the child thread's
/// last ended turn; none where that is not recorded.
async fn child_ended_at(
    state: &AppState,
    result: &swage_storage::model::AgentMessage,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let named = |key: &str| {
        result
            .payload
            .get(key)
            .and_then(|value| value.as_str())
            .and_then(|value| Uuid::parse_str(value).ok())
    };
    let ending =
        match (named("child_turn_id"), named("child_thread_id")) {
            (Some(child_turn), _) => state
                .storage
                .get_turn(child_turn)
                .await
                .map(|turn| turn.and_then(|turn| turn.completed_at)),
            (None, Some(child_thread)) => state
                .storage
                .list_turns_by_thread(child_thread)
                .await
                .map(|turns| {
                    turns
                        .iter()
                        .rev()
                        .find(|turn| turn.state.is_terminal())
                        .and_then(|turn| turn.completed_at)
                }),
            (None, None) => return None,
        };
    ending.unwrap_or_else(|error| {
        tracing::warn!(%error, result_id = %result.id, "the child's ending could not be read; its notice is placed by when it is delivered");
        None
    })
}

/// Render a completed delegation's Result message as thread content.
///
/// Reads the payload the delegation path writes — `response` with optional
/// `structured_output`, or `error` for a failed child, marked `refused` or
/// `stopped` where it did not fail of itself — and falls back to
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
            let marked =
                |fate: &str| result.payload.get(fate).and_then(|v| v.as_bool()) == Some(true);
            let heading = if marked("stopped") {
                format!("Delegated agent {sender} was stopped")
            } else if marked("refused") {
                format!("Delegated agent {sender} refused the task")
            } else {
                format!("Delegated agent {sender} failed: {error}")
            };
            match response.filter(|text| !text.is_empty()) {
                Some(response) => format!("{heading}:\n{response}"),
                None if marked("stopped") => format!("{heading}."),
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
