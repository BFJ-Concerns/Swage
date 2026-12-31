//! Delivery of completed detached delegations into the parent's thread.

use swage_agent::AgentError;
use swage_core::MessageStatus;
use swage_storage::MessageOrigin;

use std::sync::Arc;

use swage_storage::store::ThreadStore;

use super::{AppState, GatewayError, Uuid};
use crate::heap_future;
use crate::service::{PlatformMessage, append_helper_result, append_platform_message};

/// When a delivery is made. Wherever it is made, a child's notice is
/// attached to the first of the thread's turns that ended after the child
/// did: that turn's reply could give only the child's earlier state. Only a
/// child that ended after every ended turn depends on the point.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DeliveryPoint {
    /// A turn of the thread beginning (or a non-interactive turn ending):
    /// unclaimed results are attached directly to this turn so its model reads
    /// them (or its transcript records them).
    Turn(Uuid),
    /// A result arriving on an idle thread, or left unclaimed as a turn lets
    /// go of its conversation. A direct conversation that was not stopped is
    /// started again with it, without the person having to write.
    Arrival {
        /// The turn currently releasing ownership of the session, if any.
        holding_turn: Option<Uuid>,
        /// Whether that turn was stopped, in which case results are recorded
        /// without starting another.
        stopped: bool,
    },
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
/// with the recorded origin naming its real sender. A result is recorded, or
/// queued as what starts the conversation again, in the write that takes it
/// from the mailbox, so it is given once wherever Swage stops.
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
        heap_future::build(|| deliver_waiting(state, session_id, agent_id, thread_id, point)).await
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
    deliver_on_arrival_at(state, thread_id, None, false).await
}

async fn deliver_on_arrival_at(
    state: &AppState,
    thread_id: Uuid,
    holding_turn: Option<Uuid>,
    stopped: bool,
) -> Result<(), GatewayError> {
    let Some(thread) = ThreadStore::get(state.storage.as_ref(), thread_id).await? else {
        return Ok(());
    };
    deliver_detached_results(
        state,
        thread.session_id,
        &thread.agent_id,
        thread_id,
        DeliveryPoint::Arrival {
            holding_turn,
            stopped,
        },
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
    holding_turn: Option<Uuid>,
    stopped: bool,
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
        if let Err(error) = deliver_on_arrival_at(state, thread_id, holding_turn, stopped).await {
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
    // Read before the turns: one write takes a message from the queue and
    // begins its turn, so a message that waited is found here or there.
    let message_waits = matches!(point, DeliveryPoint::Arrival { .. })
        && state
            .storage
            .list_queued_turn_inputs(session_id)
            .await?
            .iter()
            .any(|input| input.thread_id == thread_id);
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
        DeliveryPoint::Arrival { .. } => {
            named(result, "parent_session_id").as_deref() == Some(here_session.as_str())
                && named(result, "parent_thread_id").as_deref() == Some(here_thread.as_str())
        }
    };
    let router = state.message_router();
    let candidates: Vec<_> = pending_results
        .iter()
        .filter(|result| addressed_here(result))
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }

    let mut start_again = false;
    if let DeliveryPoint::Arrival { stopped, .. } = point {
        // The running turn is given them before its next request. Once Swage
        // is closing, the next start gives them.
        if turn_running
            || state
                .turn_shutdown_started
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(());
        }
        let rests_stopped = stopped
            || turns
                .last()
                .is_some_and(|turn| turn.state == swage_storage::TurnState::Cancelled);
        let is_direct = state
            .storage
            .get_session(session_id)
            .await?
            .is_some_and(|session| super::is_person_conversation(&session.origin));
        start_again = is_direct && !rests_stopped;
        // A message that waits here starts a turn of its own, which begins
        // with them. Nothing goes ahead of what a person has written.
        if start_again && message_waits {
            return Ok(());
        }
    }

    for result in candidates {
        // A helper explicitly stopped by its parent agent via `delegate_stop`
        // already returned its stop outcome to the agent; claim its mailbox
        // Result quietly so it never wakes a redundant turn.
        if result
            .correlation_id
            .is_some_and(|delegate_id| state.active_helpers.is_stopped_by_parent_agent(delegate_id))
        {
            swage_agent::mailbox::claim_result(&state.storage, result.id)
                .await
                .map_err(|error| GatewayError::WebSocketError(error.to_string()))?;
            continue;
        }

        let (mut content, blocked) = match router.check_delivery(result).await {
            Ok(()) => (render_delegation_result(result), false),
            Err(AgentError::HookBlocked { reason, .. }) => {
                (blocked_result_notice(result, &reason), true)
            }
            Err(error) => return Err(GatewayError::WebSocketError(error.to_string())),
        };

        if let DeliveryPoint::Arrival { holding_turn, .. } = point
            && start_again
            && result.payload["stopped"] != true
        {
            let failed_in_a_row = if result.payload.get("error").is_some() {
                state.storage.helper_failures_in_a_row(thread_id).await?
            } else {
                Default::default()
            };
            if failed_in_a_row.turns >= MOST_FAILED_ATTEMPTS {
                content.push_str(&format!(
                    "\n\nThe last {} helpers failed one after another, so the agent was not started again. Send a message to go on.",
                    failed_in_a_row.helpers
                ));
            } else if start_with(state, session_id, result, &content, blocked, holding_turn).await?
            {
                // What else waits is given to the turn this starts.
                return Ok(());
            }
        }

        let reply = child_ended_at(state, result).await.and_then(|child_ended| {
            turns.iter().find(|turn| {
                turn.state.is_terminal()
                    && turn
                        .completed_at
                        .is_some_and(|turn_ended| turn_ended >= child_ended)
            })
        });
        let begun = match point {
            DeliveryPoint::Turn(turn_id) => Some(turn_id),
            DeliveryPoint::Arrival { .. } => None,
        };
        let message = PlatformMessage {
            session_id,
            thread_id,
            turn_id: reply.map(|reply| reply.id).or(begun),
            agent_id: agent_id.to_owned(),
            origin: MessageOrigin::Delegation,
            content,
        };
        // The router has already taken a blocked one out of the mailbox.
        if blocked {
            append_platform_message(state, message).await?;
        } else {
            append_helper_result(state, result.id, message).await?;
        }
    }
    Ok(())
}

/// Turns in a row whose helpers all failed before a result no longer starts
/// the conversation again. Helpers that get something done never count.
const MOST_FAILED_ATTEMPTS: u32 = 5;

/// Start the conversation again with a helper's result, as the turn that sent
/// the helper would have gone on. Says whether it did: not where that turn's
/// work is not to go on ([`leads_on`]), or was stopped, or its record is gone.
async fn start_with(
    state: &AppState,
    session_id: Uuid,
    result: &swage_storage::model::AgentMessage,
    content: &str,
    blocked: bool,
    holding_turn: Option<Uuid>,
) -> Result<bool, GatewayError> {
    let Some(sent_by) = sent_by(state, result).await?.filter(leads_on) else {
        return Ok(false);
    };
    let Some(input) =
        crate::resumption::with_helper_result(state, session_id, sent_by.id, content.to_owned())
            .await?
    else {
        return Ok(false);
    };
    let (state, result_id) = (state.clone(), result.id);
    let queued = tokio::spawn(async move {
        let persist = async {
            if blocked {
                state
                    .storage
                    .enqueue_reserved_turn_input(result_id, input)
                    .await
                    .map(|queued| vec![queued])
            } else {
                state.storage.enqueue_helper_result(result_id, input).await
            }
        };
        crate::turn_queue::queue_arrival(&state, session_id, holding_turn, persist).await
    })
    .await
    .map_err(|error| {
        GatewayError::RuntimeError(format!("queueing a helper's result failed: {error}"))
    })??;
    Ok(!queued.is_empty())
}

/// The turn that sent off the helper `result` is from.
async fn sent_by(
    state: &AppState,
    result: &swage_storage::model::AgentMessage,
) -> Result<Option<swage_storage::Turn>, GatewayError> {
    let Some(child) = result.payload["child_turn_id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
    else {
        return Ok(None);
    };
    let sender = state
        .storage
        .get_turn(child)
        .await?
        .and_then(|turn| turn.parent_turn_id);
    match sender {
        Some(sender) => Ok(state.storage.get_turn(sender).await?),
        None => Ok(None),
    }
}

/// Whether a helper's result may start its conversation again after `sender`,
/// the turn that sent it. A schedule's turn gave the one answer its run has.
/// One that ended because nobody answered its question was given up, where one
/// that Swage closed on goes on.
fn leads_on(sender: &swage_storage::Turn) -> bool {
    use crate::shutdown::{TURN_RECOVERY_REASON, TURN_SHUTDOWN_REASON};
    let closed_on = || {
        matches!(
            sender.failure_message.as_deref(),
            Some(TURN_SHUTDOWN_REASON | TURN_RECOVERY_REASON)
        )
    };
    !sender.attribution.automation_owned
        && (sender.state != swage_storage::TurnState::Interrupted || closed_on())
}

/// Deliver the results that waited while Swage was closed, those of the
/// helpers its closing cut off among them.
pub(crate) async fn deliver_waiting_at_startup(state: &AppState) -> Result<(), GatewayError> {
    let threads: std::collections::BTreeSet<Uuid> = state
        .storage
        .list_waiting_helper_results()
        .await?
        .iter()
        .filter_map(|result| {
            result.payload["parent_thread_id"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
        })
        .collect();
    for thread_id in threads {
        if let Err(error) = deliver_on_arrival(state, thread_id).await {
            tracing::warn!(%error, %thread_id, "a helper's result could not be delivered at startup; the conversation's next turn delivers it");
        }
    }
    Ok(())
}

pub(super) fn blocked_result_notice(
    result: &swage_storage::model::AgentMessage,
    reason: &str,
) -> String {
    format!(
        "The result of delegated agent {} was blocked before delivery ({reason}).",
        which_helper(result)
    )
}

/// The helper `result` is from, told apart from others of the same agent: by
/// the name it was given, or by the id the call that sent it returned.
fn which_helper(result: &swage_storage::model::AgentMessage) -> String {
    let agent = &result.sender_agent_id;
    match (result.payload["child_name"].as_str(), result.correlation_id) {
        (Some(name), _) => format!("{agent} (child {name:?})"),
        (None, Some(id)) => format!("{agent} (task {id})"),
        (None, None) => agent.clone(),
    }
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

/// The results waiting for the conversation `thread_id` of `session_id`, in the
/// order the helpers ended. One the agent stopped itself is dealt with already.
pub(crate) async fn results_waiting_for(
    state: &AppState,
    agent_id: &str,
    session_id: Uuid,
    thread_id: Uuid,
) -> Result<Vec<swage_storage::AgentMessage>, AgentError> {
    let (session, thread) = (session_id.to_string(), thread_id.to_string());
    let mut waiting = swage_agent::mailbox::pending_results(&state.storage, agent_id).await?;
    waiting.retain(|result| {
        result.payload["parent_session_id"] == session.as_str()
            && result.payload["parent_thread_id"] == thread.as_str()
            && !result.correlation_id.is_some_and(|delegate_id| {
                state.active_helpers.is_stopped_by_parent_agent(delegate_id)
            })
    });
    Ok(waiting)
}

/// The paths taken by the helpers that had finished when a wait answered.
#[derive(Default)]
pub(crate) struct WaitAnswer {
    pub(crate) results: Vec<(swage_storage::AgentMessage, String)>,
    pub(crate) in_conversation: Vec<swage_storage::AgentMessage>,
}

/// Give `results`, which wait for `thread_id`, in the answer of the call
/// `call_id`, each with the text the agent is given. Those taken elsewhere
/// since are left out. They stay in the mailbox until the call's answer is
/// recorded, so none is lost where Swage closes or the call is stopped first.
pub(crate) async fn give_in_answer(
    state: &AppState,
    thread_id: Uuid,
    call_id: Option<Uuid>,
    results: Vec<swage_storage::AgentMessage>,
) -> Result<WaitAnswer, AgentError> {
    let gate = state.thread_deliveries.gate(thread_id);
    let given = {
        let _one_at_a_time = gate.lock().await;
        let router = state.message_router();
        let mut offered = Vec::with_capacity(results.len());
        for result in results {
            let refused = router
                .delivery_refusal(&result)
                .await
                .map(|(_, reason)| reason);
            let text = match &refused {
                Some(reason) => blocked_result_notice(&result, reason),
                None => render_delegation_result(&result),
            };
            offered.push((result, text, refused));
        }
        take_for_answer(state, call_id, &offered)
            .await
            .map(|taken| {
                let mut answer = WaitAnswer::default();
                for (result, text, _) in offered {
                    if taken.in_answer.contains(&result.id) {
                        answer.results.push((result, text));
                    } else if taken.in_conversation.contains(&result.id) {
                        answer.in_conversation.push(result);
                    }
                }
                answer
            })
    };
    state.thread_deliveries.release(thread_id, gate);
    given
}

async fn take_for_answer(
    state: &AppState,
    call_id: Option<Uuid>,
    offered: &[(swage_storage::AgentMessage, String, Option<String>)],
) -> Result<swage_storage::model::HelperDeliveries, AgentError> {
    if let Some(call_id) = call_id {
        let results = offered
            .iter()
            .map(
                |(result, _, refused)| swage_storage::model::ResultInAnswer {
                    message_id: result.id,
                    refused: refused.clone(),
                },
            )
            .collect();
        return Ok(state
            .storage
            .give_results_in_answer(call_id, results)
            .await?);
    }
    // A call that keeps no record has no later write to take them out.
    let mut taken = swage_storage::model::HelperDeliveries::default();
    for (result, _, refused) in offered {
        let status = match refused {
            Some(_) => MessageStatus::Failed,
            None => MessageStatus::Delivered,
        };
        if state
            .storage
            .update_agent_message_status(result.id, status, refused.as_deref())
            .await?
        {
            taken.in_answer.push(result.id);
        }
    }
    Ok(taken)
}

/// Render a completed delegation's Result message as thread content.
///
/// Reads the payload the delegation path writes — `response` with optional
/// `structured_output`, or `error` for a failed child, marked `refused` or
/// `stopped` where it did not fail of itself — and falls back to
/// the raw JSON for any other shape, so an unrecognised payload is still
/// delivered rather than dropped.
pub(crate) fn render_delegation_result(result: &swage_storage::model::AgentMessage) -> String {
    let sender = which_helper(result);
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
