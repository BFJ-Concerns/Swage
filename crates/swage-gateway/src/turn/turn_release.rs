//! Settling a turn's ending: its terminal record, the hand-off of its
//! session, and the records a turn writes on its way out before the agent
//! has taken it over.
//!
//! Placed here because it has one responsibility a reader can hold without
//! the coordinator: every pre-agent failure path marks the turn terminal the
//! same way, the turn's owner hands its session on once, and the agent-call
//! attempt is recorded before either runtime may execute. The coordinator
//! decides when a path fails; these helpers are how it fails.
//!
//! The turn-state writes and the agent-call attempt are constitutive records
//! (record_durability.rs): each propagates its storage error.

use super::ownership::{DrainPermission, OwnedTurn, TurnFailure};
use super::{
    AppState, EarlyTurnEnd, GatewayError, SandboxGuard, ServerEvent, TurnState, Uuid,
    WorkflowAttemptResolution, shutdown_sandbox_guard,
};
use swage_protocol::client::conversation::ProviderFailure;

/// Identify a slow step while the session is still held. A delay is
/// diagnostic only: abandoning a record or letting the next turn overtake
/// its predecessor's delivery would change what a reconnecting view sees.
pub(super) fn await_ending<T>(
    session_id: Uuid,
    turn_id: Uuid,
    step: &'static str,
    work: impl Future<Output = T>,
) -> std::pin::Pin<Box<impl Future<Output = T>>> {
    // The timer and the pending write must not enlarge every caller's turn.
    crate::heap_future::build(move || async move {
        let mut work = std::pin::pin!(work);
        if let Ok(result) = tokio::time::timeout(std::time::Duration::from_secs(1), &mut work).await
        {
            return result;
        }
        tracing::info!(%session_id, %turn_id, step, "turn waiting to hand on");
        let result = work.await;
        tracing::info!(%session_id, %turn_id, step, "turn resumed hand-off");
        result
    })
}

/// Hand the session on from the turn `owner` holds. Settle a turn that is
/// still open, then flush its relayed events. If the coordinator ended on
/// an error, tell the session's views whether the turn failed or a Stop
/// won, using the recorded state. The owner holds the session until these
/// events have reached its listeners.
///
/// The returned permission drains the queue unless the turn was cancelled
/// or interrupted, or a Stop was acknowledged before the turn's ending was
/// chosen here: a runtime that records its own ending (the native agent,
/// Codex) never passes through `conclude`, so a Stop acknowledged while it
/// wrote that ending still keeps the queue standing, whatever the record
/// says. Interrupt and send reserves a new first message and explicitly
/// releases the queue even on cancellation.
/// A settlement the store cannot confirm keeps its owner until the
/// store can read back an ending.
pub(crate) async fn hand_off(
    state: &AppState,
    owner: OwnedTurn,
    error: Option<&GatewayError>,
) -> Option<DrainPermission> {
    hand_off_with_hooks(state, owner, error, None).await
}

pub(super) async fn hand_off_with_hooks(
    state: &AppState,
    owner: OwnedTurn,
    error: Option<&GatewayError>,
    end: Option<EarlyTurnEnd>,
) -> Option<DrainPermission> {
    let reason = error.map_or_else(|| UNSETTLED_TURN_REASON.to_owned(), ToString::to_string);
    let error = error
        .filter(|error| !matches!(error, GatewayError::TurnInProgress { .. }))
        .map(crate::websocket::classify_gateway_error);
    match await_ending(
        owner.session_id(),
        owner.id(),
        "settling the turn",
        settle_handoff(state, &owner, &reason),
    )
    .await
    {
        Ok(recorded) => finish_handoff(state, owner, recorded, error, end).await,
        Err(storage) => {
            tracing::warn!(turn_id = %owner.id(), %storage, "retaining the turn while its ending cannot be recorded");
            let state = state.clone();
            tokio::spawn(async move {
                let mut delay = tokio::time::Duration::from_millis(100);
                loop {
                    // A shutdown snapshots the owner and seals the ending
                    // before waking its token. Give that ending one last try.
                    let last = tokio::select! {
                        biased;
                        () = state.turn_endings_sealed.cancelled() => true,
                        () = tokio::time::sleep(delay) => false,
                    };
                    match await_ending(
                        owner.session_id(),
                        owner.id(),
                        "retrying settlement",
                        settle_handoff(&state, &owner, &reason),
                    )
                    .await
                    {
                        Ok(recorded) => {
                            publish_recorded_ending(&state, owner.session_id(), owner.id(), true)
                                .await;
                            if let Some(permission) =
                                finish_handoff(&state, owner, recorded, error, end).await
                            {
                                crate::turn_queue::spawn_drain_after(state.clone(), permission);
                            }
                            return;
                        }
                        Err(storage) if last => {
                            tracing::warn!(turn_id = %owner.id(), %storage, "turn settlement unavailable at shutdown");
                            return;
                        }
                        Err(storage) => {
                            tracing::debug!(turn_id = %owner.id(), %storage, "turn settlement is still unavailable");
                            delay = (delay * 2).min(tokio::time::Duration::from_secs(5));
                        }
                    }
                }
            });
            None
        }
    }
}

async fn finish_handoff(
    state: &AppState,
    mut owner: OwnedTurn,
    recorded: Option<swage_storage::Turn>,
    error: Option<(String, String)>,
    end: Option<EarlyTurnEnd>,
) -> Option<DrainPermission> {
    let session_id = owner.session_id();
    let owner_turn_id = owner.id();
    let settlement = owner.take_settlement();
    let final_state = recorded.as_ref().map(|turn| turn.state.clone());
    let ending = match &final_state {
        Some(ending) => ending.clone(),
        None => owner.conclude(TurnState::Failed).await,
    };
    let stopped = matches!(ending, TurnState::Cancelled | TurnState::Interrupted)
        || state
            .turn_ownership
            .session(session_id)
            .is_stopping(owner_turn_id)
            .await;
    // Turns that give one answer (schedules, workflow workers, delegated
    // children) and stopped turns leave no helpers at work behind them.
    let answers_a_schedule = match &recorded {
        Some(turn) if turn.attribution.automation_owned => true,
        Some(turn) => crate::resumption::goes_on_for_a_schedule(state, turn.id)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, turn_id = %turn.id, "could not tell whether the turn answered a schedule");
                false
            }),
        None => false,
    };
    let session_is_direct = state
        .storage
        .get_session(session_id)
        .await
        .ok()
        .flatten()
        .is_some_and(|session| matches!(session.origin, swage_storage::SessionOrigin::Direct));
    if (stopped || !session_is_direct || answers_a_schedule)
        && state.active_helpers.cancel_for_turn(owner_turn_id) > 0
    {
        super::announce_active_helpers(state, session_id);
    }
    // Whatever ended while this turn held the conversation was left to it.
    await_ending(
        session_id,
        owner_turn_id,
        "delivering what waited for the turn",
        crate::heap_future::build(|| {
            super::detached_delivery::deliver_as_turn_lets_go(
                state,
                session_id,
                recorded.as_ref().map(|turn| turn.thread_id),
                Some(owner_turn_id),
                stopped,
            )
        }),
    )
    .await;
    let permission = release_recorded(state, owner, ending, error).await;
    if let Some(settlement) = settlement {
        let _ = settlement.send(recorded);
    }
    if let Some(end) = end {
        if let Some(permission) = permission {
            crate::turn_queue::spawn_drain_after(state.clone(), permission);
        }
        end.tell(state, session_id, final_state).await;
        None
    } else {
        permission
    }
}

async fn settle_handoff(
    state: &AppState,
    owner: &OwnedTurn,
    reason: &str,
) -> Result<Option<swage_storage::Turn>, swage_core::StorageError> {
    let turn_id = owner.id();
    let mut recorded = state.storage.get_turn(turn_id).await?;
    if recorded
        .as_ref()
        .is_some_and(|turn| !turn.state.is_terminal())
    {
        let ending = owner.conclude(TurnState::Failed).await;
        crate::heap_future::build(|| {
            write_ending(state, owner.session_id(), turn_id, ending, reason)
        })
        .await?;
        recorded = state.storage.get_turn(turn_id).await?;
    }
    let Some(turn) = recorded else {
        return Ok(None);
    };
    if !turn.state.is_terminal() {
        return Err(swage_core::StorageError::QueryFailed(
            "turn ending did not take effect".into(),
        ));
    }
    if turn.state == TurnState::Failed {
        state
            .storage
            .settle_queued_input(turn_id, swage_storage::QueuedInputAdmission::Refused)
            .await?;
    }
    // A runtime may have persisted its ending but failed the following
    // idle write. Repair it while this turn still owns the session.
    if let Some(thread) = state.storage.get(turn.thread_id).await?
        && thread.state == swage_storage::ThreadState::Processing
    {
        state
            .storage
            .update_state(turn.thread_id, swage_storage::ThreadState::Idle)
            .await?;
    }
    Ok(Some(turn))
}

async fn release_recorded(
    state: &AppState,
    owner: OwnedTurn,
    recorded: TurnState,
    error: Option<(String, String)>,
) -> Option<DrainPermission> {
    let (session_id, turn_id) = (owner.session_id(), owner.id());
    // Freeze Stop before releasing and keep any Stop already acknowledged,
    // even where the runtime's successful terminal write won the store.
    let handoff = await_ending(
        session_id,
        turn_id,
        "confirming the ending",
        owner.conclude(recorded.clone()),
    )
    .await;
    let relayed = await_ending(
        session_id,
        turn_id,
        "delivering session events",
        flush_turn_events(state, turn_id),
    )
    .await;
    if !matches!(
        await_ending(
            session_id,
            turn_id,
            "checking the submission queue",
            state.storage.queued_api_request(turn_id),
        )
        .await,
        Ok(Some(swage_storage::QueuedApiRequest::Waiting))
    ) {
        state.turn_followers.finish(turn_id);
    }
    forget_turn_events(state, turn_id).await;
    if relayed && let Some((code, mut message)) = error {
        let mut provider_failure = None;
        if recorded == TurnState::Failed
            && let Ok(Some(turn)) = state.storage.get_turn(turn_id).await
            && let Some(reason) = turn.failure_message
        {
            message = reason;
            provider_failure = turn.provider_failure;
        }
        let event = match recorded {
            TurnState::Failed => Some(ServerEvent::TurnFailed {
                provider_failure,
                turn_id,
                code,
                message,
            }),
            TurnState::Cancelled => Some(ServerEvent::Cancelled { turn_id }),
            _ => None,
        };
        if let Some(event) = event {
            state.send_to_session(session_id, &event).await;
        }
    }
    let permission = owner
        .release(
            if matches!(recorded, TurnState::Cancelled | TurnState::Interrupted) {
                recorded
            } else {
                handoff
            },
        )
        .await;
    if matches!(state.storage.get_session(session_id).await, Ok(None)) {
        state.turn_ownership.forget_stopped(session_id);
    }
    crate::service::announce_session_updated(&state.broadcast, session_id);
    permission
}

/// Why a turn failed when nothing recorded a cause before its coordinator
/// returned with the turn still open.
const UNSETTLED_TURN_REASON: &str = "The turn stopped before it could record how it ended.";

/// Deliver the events a turn sent through its session relay
/// (`turn_queue::deliver_turn_to_session`) to the session's views, and close
/// the relay to further sends. Returns whether the turn's events go through
/// a relay; flushing it again is a no-op.
pub(crate) async fn flush_turn_events(state: &AppState, turn_id: Uuid) -> bool {
    let delivery = state
        .turn_event_deliveries
        .lock()
        .await
        .get(&turn_id)
        .cloned();
    let Some(delivery) = delivery else {
        return false;
    };
    let relay = delivery.lock().await.take();
    if let Some(relay) = relay
        && let Err(error) = relay.finish().await
    {
        tracing::warn!(%turn_id, %error, "a turn's events could not all reach its session");
    }
    true
}

/// Keep no more of a turn whose events its session has been sent
/// ([`flush_turn_events`]).
pub(crate) async fn forget_turn_events(state: &AppState, turn_id: Uuid) {
    state.turn_event_deliveries.lock().await.remove(&turn_id);
}

/// Fail the turn for `reason`, written with the failed state in one write
/// (`fail_turn`) so that no reader finds the turn failed without why, and
/// return the state the turn's row now holds. An acknowledged Stop still
/// makes the ending a cancellation, which records no reason
/// (`record_terminal_state`).
pub(crate) async fn record_failed_state(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    reason: &str,
) -> Result<TurnState, GatewayError> {
    record_failure(state, session_id, turn_id, reason, None).await
}

pub(super) async fn record_failure(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    reason: &str,
    provider_failure: Option<ProviderFailure>,
) -> Result<TurnState, GatewayError> {
    let turn_state = state
        .turn_ownership
        .session(session_id)
        .conclude_with_cause(turn_id, reason, provider_failure)
        .await;
    crate::heap_future::build(|| {
        write_ending(state, session_id, turn_id, turn_state.clone(), reason)
    })
    .await?;
    let recorded = state.storage.get_turn(turn_id).await?;
    Ok(recorded.map_or(turn_state, |turn| turn.state))
}

/// Tell the session's views that a plugin refused messages they were shown
/// as sent: each view drops the rows, and the one that sent a message, which
/// keeps its own copy until the agent has the message, gives it back.
async fn tell_messages_vetoed(
    state: &AppState,
    session_id: Uuid,
    vetoed: &[swage_storage::VetoedMessage],
) {
    if vetoed.is_empty() {
        return;
    }
    state
        .send_to_session(
            session_id,
            &ServerEvent::MessagesRemoved {
                session_id,
                message_ids: vetoed.iter().map(|message| message.id).collect(),
            },
        )
        .await;
    for client_id in vetoed.iter().filter_map(|message| message.client_id) {
        tell_message_given_back(state, session_id, client_id).await;
    }
}

/// Tell the view that sent the message `client_id` names to give it back:
/// a plugin refused it, and the conversation keeps none of it.
async fn tell_message_given_back(state: &AppState, session_id: Uuid, client_id: Uuid) {
    state
        .send_to_session(
            session_id,
            &ServerEvent::MessageRefused {
                client_id: Some(client_id),
                code: crate::websocket::error_codes::REQUEST_FAILED.to_string(),
                message: "A plugin refused your message, so it did not reach the agent. The conversation says why. You can change it and send it again.".to_string(),
            },
        )
        .await;
}

/// Write the ending a turn was concluded with: a failure together with
/// `reason`, any other ending as it is.
async fn write_ending(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    ending: TurnState,
    reason: &str,
) -> Result<(), swage_core::StorageError> {
    match ending {
        TurnState::Failed => {
            let failure = state
                .turn_ownership
                .session(session_id)
                .failure(turn_id)
                .await;
            match failure {
                Some(failure) if failure.inbound_veto => {
                    let vetoed = state
                        .storage
                        .fail_inbound_veto(turn_id, &failure.reason)
                        .await?;
                    tell_messages_vetoed(state, session_id, &vetoed).await;
                    Ok(())
                }
                Some(TurnFailure {
                    reason,
                    provider_failure: Some(failure),
                    ..
                }) => {
                    let turn = state.storage.get_turn(turn_id).await?.ok_or_else(|| {
                        swage_core::StorageError::NotFound {
                            entity: "turn".into(),
                            id: turn_id.to_string(),
                        }
                    })?;
                    state
                        .storage
                        .end_turn(
                            turn.thread_id,
                            turn_id,
                            None,
                            vec![],
                            swage_storage::model::TurnEnding::ProviderFailed { reason, failure },
                        )
                        .await
                        .map(|_| ())
                }
                failure => {
                    state
                        .storage
                        .fail_turn(
                            turn_id,
                            failure.as_ref().map_or(reason, |failure| &failure.reason),
                        )
                        .await
                }
            }
        }
        TurnState::Cancelled => {
            let arrivals = state.queue_arrivals.lock().await;
            if let Some(restored) = state.storage.restore_unadmitted_queue(turn_id).await? {
                state
                    .send_to_session(
                        restored.session_id,
                        &ServerEvent::MessagesRemoved {
                            session_id: restored.session_id,
                            message_ids: restored.removed_messages,
                        },
                    )
                    .await;
                match restored
                    .inputs
                    .iter()
                    .map(crate::turn_queue::queued_message_view)
                    .collect::<Result<Vec<_>, _>>()
                {
                    Ok(inputs) => {
                        state
                            .send_to_session(
                                restored.session_id,
                                &ServerEvent::QueueRestored {
                                    session_id: restored.session_id,
                                    inputs,
                                },
                            )
                            .await
                    }
                    Err(error) => {
                        tracing::warn!(%turn_id, %error, "could not announce restored queue inputs")
                    }
                }
                return Ok(());
            }
            drop(arrivals);
            state
                .storage
                .settle_queued_input(turn_id, swage_storage::QueuedInputAdmission::Unreached)
                .await?;
            state.storage.update_turn_state(turn_id, ending).await
        }
        _ => state.storage.update_turn_state(turn_id, ending).await,
    }
}

/// Record the turn's terminal state and return the state the turn's row now
/// holds. While the turn holds its session, an acknowledged Stop makes the
/// ending a cancellation (`ownership::conclude`); a terminal state another
/// path recorded first, such as shutdown's interruption, stands.
/// The session itself is handed on by the turn's owner (`hand_off`).
pub(crate) async fn record_terminal_state(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    turn_state: TurnState,
    interruption_reason: Option<&str>,
) -> Result<TurnState, GatewayError> {
    let turn_state = state
        .turn_ownership
        .session(session_id)
        .conclude(turn_id, turn_state)
        .await;
    if let (TurnState::Interrupted, Some(reason)) = (&turn_state, interruption_reason) {
        state
            .storage
            .end_turn_with_reason(turn_id, TurnState::Interrupted, reason)
            .await?;
    } else {
        crate::heap_future::build(|| {
            write_ending(state, session_id, turn_id, turn_state.clone(), "")
        })
        .await?;
    }
    let recorded = state.storage.get_turn(turn_id).await?;
    Ok(recorded.map_or(turn_state, |turn| turn.state))
}

/// Settle a reply whose preparation failed before the runtime started,
/// tell its session how it ended, and return the state it settled in: failed,
/// cancelled where a Stop was acknowledged first, or interrupted where a
/// shutdown recorded its interruption first.
pub(super) async fn end_on_preparation_failure(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    config: &swage_config::ResolvedConfig,
    error: &swage_agent::AgentError,
    events: &tokio::sync::mpsc::UnboundedSender<ServerEvent>,
) -> Result<TurnState, GatewayError> {
    let provider_failure = error.key_failure(
        config.default_model_id(),
        config
            .models
            .default_model()
            .map(|model| model.provider_id.as_str()),
    );
    let (code, message) = match &provider_failure {
        Some(failure) => {
            let wording = super::TurnFailureWording::for_config(config);
            ("agent_error", wording.provider_error(failure))
        }
        None => ("required_step_failed", error.to_string()),
    };
    let settled = record_failure(
        state,
        session_id,
        turn_id,
        &message,
        provider_failure.clone(),
    )
    .await?;
    let event = match settled {
        TurnState::Cancelled => ServerEvent::Cancelled { turn_id },
        TurnState::Interrupted => ServerEvent::Error {
            code: "gateway_shutdown".into(),
            message: crate::shutdown::TURN_SHUTDOWN_REASON.into(),
        },
        _ => ServerEvent::TurnFailed {
            provider_failure,
            turn_id,
            code: code.into(),
            message,
        },
    };
    let _ = events.send(event);
    Ok(settled)
}

/// Record the veto's terminal state and its notice in one transaction.
/// A message sent to an idle conversation was never recorded, so no row of
/// it is removed: `unrecorded` names it for the view that sent it, which is
/// told to give it back as it is for a queued message.
pub(super) async fn record_inbound_refusal(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    explanation: &str,
    unrecorded: Option<Uuid>,
) -> Result<(), GatewayError> {
    let ending = state
        .turn_ownership
        .session(session_id)
        .conclude_veto(turn_id, explanation)
        .await;
    crate::heap_future::build(|| write_ending(state, session_id, turn_id, ending, explanation))
        .await?;
    if let Some(client_id) = unrecorded {
        tell_message_given_back(state, session_id, client_id).await;
    }
    Ok(())
}

/// Settle one queued message refused at admission while the turn that
/// drained it goes on with the rest. It takes the failed turn of its own a
/// direct message refused the same way would have had, carrying `refusal` as
/// its explanation: a refused message stays in the transcript and its view is
/// told what it became; a vetoed one is removed from the views and given back
/// to the one that sent it, with the account a vetoed direct message leaves in
/// its place. Answers the turn the message took, where it took one.
pub(super) async fn refuse_queued_message(
    state: &AppState,
    session_id: Uuid,
    message: &swage_storage::Message,
    refusal: &super::InboundRefusal,
    stop: &tokio_util::sync::CancellationToken,
) -> Result<Option<Uuid>, GatewayError> {
    let (disposition, explanation) = match refusal {
        super::InboundRefusal::Refused(error) => (swage_storage::QueuedMessageRefusal::Kept, error),
        super::InboundRefusal::Vetoed(error) => {
            (swage_storage::QueuedMessageRefusal::Discarded, error)
        }
    };
    let Some(turn_id) = super::inbound_hooks::admission_write(
        stop,
        state
            .storage
            .refuse_queued_message(message.id, disposition, &explanation.to_string()),
    )
    .await?
    else {
        return Ok(None);
    };
    match disposition {
        swage_storage::QueuedMessageRefusal::Kept => {
            if let Some(message) = state.storage.get_message(message.id).await? {
                announce_recorded_message(state, session_id, message).await?;
            }
        }
        swage_storage::QueuedMessageRefusal::Discarded => {
            let vetoed = swage_storage::VetoedMessage {
                id: message.id,
                client_id: message.client_id,
            };
            tell_messages_vetoed(state, session_id, &[vetoed]).await;
            announce_ending_rows(state, session_id, turn_id, false).await?;
        }
    }
    Ok(Some(turn_id))
}

/// Settle a turn whose coordinator returned `error`, so that what the turn
/// leaves reads after a reload, on a branch and in the API's poll as it did
/// when it happened. A turn still open is failed;
/// a failed turn keeps `error` as its explanation unless one was recorded
/// already, and what it was asked, `input`, when it ended before that
/// message was recorded — a turn refused at admission, say — as a message
/// the conversation shows and the model's history leaves out. A cancelled
/// input that never passed admission stays out of the transcript.
///
/// `TurnInProgress` is not this turn's failure: the session belongs to the
/// turn already running.
pub(crate) async fn settle_failed_turn(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    error: &GatewayError,
    input: Option<&super::TurnInput>,
) {
    if matches!(error, GatewayError::TurnInProgress { .. }) {
        return;
    }
    if let Err(settle_error) =
        settle_failed_turn_records(state, session_id, turn_id, error, input).await
    {
        tracing::error!(%settle_error, %turn_id, "a failed turn's records could not be settled");
    }
}

async fn settle_failed_turn_records(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    error: &GatewayError,
    input: Option<&super::TurnInput>,
) -> Result<(), GatewayError> {
    let Some(mut turn) = state.storage.get_turn(turn_id).await? else {
        return Ok(());
    };
    if !turn.state.is_terminal() {
        turn.state = record_failed_state(state, session_id, turn_id, &error.to_string()).await?;
    }
    if !matches!(turn.state, TurnState::Failed | TurnState::Cancelled) {
        return Ok(());
    }
    if turn.state == TurnState::Failed {
        // Keep queue inputs that never passed admission in the transcript only.
        state
            .storage
            .settle_queued_input(turn_id, swage_storage::QueuedInputAdmission::Refused)
            .await?;
    }
    if turn.state == TurnState::Cancelled {
        return Ok(());
    }
    keep_unadmitted_input(state, &turn, input).await?;
    if let Some(reason) = super::projection::record_failure_explanation(
        state,
        session_id,
        turn_id,
        &error.to_string(),
    )
    .await
    {
        tracing::error!(%reason, %turn_id, "turn record integrity lost");
    }
    crate::service::announce_session_updated(&state.broadcast, session_id);
    Ok(())
}

/// A change of permissions can cancel the turn before the request was
/// recorded. Keep it for the person to see what stopped, outside model history.
pub(super) async fn record_permission_stop(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    input: Option<&super::TurnInput>,
) {
    let turn = match state.storage.get_turn(turn_id).await {
        Ok(Some(turn)) if turn.state == TurnState::Cancelled => turn,
        Ok(_) => return,
        Err(error) => {
            tracing::error!(%error, %turn_id, "could not read the stopped turn");
            return;
        }
    };
    if let Some(reason) = super::projection::record_failure_explanation(
        state,
        session_id,
        turn_id,
        crate::permission_preset::STOPPED_BY_SWITCH,
    )
    .await
    {
        tracing::error!(%reason, %turn_id, "turn record integrity lost");
    }
    if let Err(error) = keep_unadmitted_input(state, &turn, input).await {
        tracing::error!(%error, %turn_id, "could not retain the stopped request");
    }
}

async fn keep_unadmitted_input(
    state: &AppState,
    turn: &swage_storage::Turn,
    input: Option<&super::TurnInput>,
) -> Result<(), GatewayError> {
    let turn_id = turn.id;
    if let Some(input) = input {
        let recorded = state
            .storage
            .list_messages_by_thread(turn.thread_id)
            .await?
            .iter()
            .any(|message| message.turn_id == Some(turn_id));
        // The turn records an input it admitted itself, so one recorded here
        // never passed admission or the inbound hooks: the person sees it
        // whole, its attachments with it, and the model's history never
        // replays it. A view forgets its own copy once this is announced.
        if !recorded {
            state
                .storage
                .append_message_with_history(
                    swage_storage::model::AppendMessage {
                        client_id: input.client_id,
                        thread_id: turn.thread_id,
                        attachments: super::attachment_records(&input.attachments),
                        turn_id: Some(turn_id),
                        role: swage_core::Role::User,
                        origin: input.origin,
                        delivered: false,
                        content: input.text.clone(),
                        agent_id: turn.agent_id.clone(),
                    },
                    swage_storage::MessageHistory::TranscriptOnly,
                )
                .await?;
        }
    }
    Ok(())
}

/// Flush the live events and publish the transcript rows needed to settle
/// the view before another turn takes the session. A view that opened
/// mid-turn may have missed the beginning of the reply or its tool calls.
pub(crate) async fn publish_recorded_ending(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    announce_request_with_reply: bool,
) {
    await_ending(
        session_id,
        turn_id,
        "delivering session events",
        flush_turn_events(state, turn_id),
    )
    .await;
    if let Err(error) = await_ending(
        session_id,
        turn_id,
        "publishing recorded messages",
        announce_ending_rows(state, session_id, turn_id, announce_request_with_reply),
    )
    .await
    {
        tracing::warn!(%error, %turn_id, "the turn's ending rows could not be announced");
    }
}

async fn announce_ending_rows(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    announce_request_with_reply: bool,
) -> Result<(), GatewayError> {
    let Some(turn) = state.storage.get_turn(turn_id).await? else {
        return Ok(());
    };
    if !turn.state.is_terminal() {
        return Ok(());
    }
    let mut messages = state
        .storage
        .list_messages_by_thread(turn.thread_id)
        .await?;
    messages.retain(|message| message.turn_id == Some(turn_id));
    let replied = messages
        .iter()
        .any(|message| message.role == swage_core::Role::Assistant);
    let stopped = matches!(turn.state, TurnState::Cancelled | TurnState::Interrupted);
    let announce_request = !replied
        || stopped
        || announce_request_with_reply
        || !state
            .storage
            .steering_receipts(&[turn_id])
            .await?
            .is_empty();
    for message in
        crate::service::recorded_turn_message_views(state.storage.as_ref(), turn, messages).await?
    {
        let event = match message.role.as_str() {
            "user" if announce_request && message.origin == swage_storage::MessageOrigin::User => {
                ServerEvent::RequestRecorded {
                    session_id,
                    message,
                }
            }
            // A notice about a workflow run is announced as it is recorded.
            "user" if message.workflow_run_id.is_some() => continue,
            // A brief no person typed was shown as it was admitted, if it
            // was, and still reads as running where no reply followed it.
            "user"
                if message.origin != swage_storage::MessageOrigin::User
                    && (message.failure_message.is_some()
                        || !message.step_failure_notices.is_empty()
                        || (stopped && !replied)) =>
            {
                ServerEvent::MessageAppended {
                    session_id,
                    message,
                }
            }
            "assistant" => ServerEvent::MessageAppended {
                session_id,
                message,
            },
            _ => continue,
        };
        state.send_to_session(session_id, &event).await;
    }
    Ok(())
}

/// Send the views on the session `message` as the conversation now records
/// it, for the view showing it to put in place of its own copy.
pub(crate) async fn announce_recorded_message(
    state: &AppState,
    session_id: Uuid,
    message: swage_storage::Message,
) -> Result<(), GatewayError> {
    let message = crate::service::recorded_message_view(state.storage.as_ref(), message).await?;
    state
        .send_to_session(
            session_id,
            &swage_protocol::client::websocket::ServerEvent::RequestRecorded {
                session_id,
                message,
            },
        )
        .await;
    Ok(())
}

/// Persist the resolved dispatch before a provider can execute it.
///
/// Both provider runtimes share this refusal path so neither can make a call
/// whose workflow attempt cannot be reconstructed from the durable record.
pub(super) async fn record_agent_call_attempt_before_execution(
    state: &AppState,
    session_id: Uuid,
    prepared_turn_id: Uuid,
    agent_call_scope: Option<Uuid>,
    resolution: &WorkflowAttemptResolution,
    sandbox_guard: &Option<SandboxGuard>,
) -> Result<(), GatewayError> {
    let Some(agent_call_scope) = agent_call_scope else {
        return Ok(());
    };
    let result = match serde_json::to_value(resolution) {
        Ok(resolution) => crate::workflow::resolve_agent_call_attempt(
            state.storage.as_ref(),
            agent_call_scope,
            resolution,
        )
        .await
        .map_err(|error| {
            GatewayError::WebSocketError(format!("failed to record agent call attempt: {error}"))
        }),
        Err(error) => Err(GatewayError::WebSocketError(format!(
            "agent call attempt could not be serialised: {error}"
        ))),
    };
    if let Err(error) = result {
        shutdown_sandbox_guard(
            sandbox_guard,
            "failed to shut down sandbox after agent call attempt recording failure",
        )
        .await;
        record_failed_state(state, session_id, prepared_turn_id, &error.to_string()).await?;
        return Err(error);
    }
    Ok(())
}

pub(super) async fn record_failed_turn_on_error<T>(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    result: Result<T, GatewayError>,
) -> Result<T, GatewayError> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            if let Err(storage) =
                record_failed_state(state, session_id, turn_id, &error.to_string()).await
            {
                tracing::warn!(%turn_id, %storage, "could not keep the turn's original error");
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod failed_turn_tests;
