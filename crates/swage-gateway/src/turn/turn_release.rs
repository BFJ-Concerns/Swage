//! Releasing the turn's active-turn guard, and the records a turn writes on
//! its way out before the agent has taken it over.
//!
//! Placed here because it has one responsibility a reader can hold without
//! the coordinator: every pre-agent failure path marks the turn terminal and
//! frees the session's active-turn slot the same way, and the agent-call
//! attempt is recorded before either runtime may execute. The coordinator
//! decides when a path fails; these helpers are how it fails.
//!
//! The turn-state writes and the agent-call attempt are constitutive records
//! (record_durability.rs): each propagates its storage error.

use super::{
    AppState, GatewayError, SandboxGuard, TurnState, Uuid, WorkflowAttemptResolution,
    shutdown_sandbox_guard,
};

/// How a finished turn's release leaves its session.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionRelease {
    /// The turn told the session how it ended through its own events: the
    /// session is free once they are delivered.
    Free,
    /// The coordinator is returning an error its turn's owner has still to
    /// tell the session: an owned turn's session stays occupied until the
    /// owner hands it on (`turn_queue::hand_off_session`), so that nothing
    /// started after the turn can be taken for the one that failed.
    HoldForOwner,
}

/// Release the session from its finished turn. A turn whose events a
/// delivery carries to the session — a person's turn, or one a drained queue
/// started — has its buffered events enter the session's listeners first.
/// Returns whether the session was freed here; an owned turn released with
/// `HoldForOwner` is freed by its owner.
pub(super) async fn release_active_turn(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    release: SessionRelease,
) -> Result<bool, GatewayError> {
    let delivery = state
        .turn_event_deliveries
        .lock()
        .await
        .get(&turn_id)
        .cloned();
    if let Some(delivery) = delivery {
        // Settlement serialises releases for this turn without holding the registry.
        let relay = delivery.lock().await.take();
        let delivered = match relay {
            Some(relay) => relay.finish().await,
            None => Ok(()),
        };
        if release == SessionRelease::HoldForOwner {
            delivered?;
            return Ok(false);
        }
        state.turn_event_deliveries.lock().await.remove(&turn_id);
        state.active_turns.lock().await.remove(&session_id);
        crate::service::announce_session_updated(&state.broadcast, session_id);
        delivered?;
        Ok(true)
    } else {
        state.active_turns.lock().await.remove(&session_id);
        crate::service::announce_session_updated(&state.broadcast, session_id);
        Ok(true)
    }
}

/// Record the turn's terminal state and release the session. Every path a
/// turn ends on — before or after its agent ran — comes through here, so
/// this is also where a session nobody owns is handed to its queue: a turn
/// that fails at settlement drains what waited behind it as a completed one
/// does. An owned turn's session is handed on by its owner.
pub(crate) async fn record_terminal_state_and_release(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    turn_state: TurnState,
) -> Result<(), GatewayError> {
    let drains_queue = crate::turn_queue::drains_queue_after(turn_state.clone());
    let recorded = state.storage.update_turn_state(turn_id, turn_state).await;
    let freed =
        release_active_turn(state, session_id, turn_id, SessionRelease::HoldForOwner).await?;
    recorded?;
    if drains_queue && freed {
        crate::turn_queue::spawn_drain(state.clone(), session_id);
    }
    Ok(())
}

/// What the conversation keeps of a message a plugin refused: the message
/// itself is not recorded, so that it never reaches the agent's history.
const REFUSED_INBOUND_ACCOUNT: &str = "Your message was refused before it reached the agent, and it was not kept in this conversation.";

/// Fail a turn whose inbound message was refused, so that the refusal reads
/// the same after a reload as it did live. The refused text is never
/// recorded, so a platform account stands in the conversation where it would
/// have been, and carries the turn's failed state and `explanation` — the
/// error the open view was sent.
pub(super) async fn record_inbound_refusal_and_release(
    state: &AppState,
    session_id: Uuid,
    thread_id: Uuid,
    turn_id: Uuid,
    agent_id: &str,
    explanation: &str,
) -> Result<(), GatewayError> {
    if let Some(reason) =
        super::projection::record_failure_explanation(state, session_id, turn_id, explanation).await
    {
        tracing::error!(%reason, %turn_id, "turn record integrity lost");
    }
    // The account's view is read from the turn, so the turn is failed first.
    // A write that fails here is retried, and reported, by the release below.
    if state
        .storage
        .update_turn_state(turn_id, TurnState::Failed)
        .await
        .is_ok()
        && let Err(error) = crate::service::append_platform_message(
            state,
            crate::service::PlatformMessage {
                session_id,
                thread_id,
                turn_id: Some(turn_id),
                agent_id: agent_id.to_owned(),
                origin: swage_storage::MessageOrigin::Platform,
                content: REFUSED_INBOUND_ACCOUNT.to_owned(),
            },
        )
        .await
    {
        tracing::error!(%error, %turn_id, "failed to record the refused message's account");
        let _ = crate::record_durability::record_reconstruction_gap(
            state.storage.as_ref(),
            Some(session_id),
            turn_id,
            "refusal_account",
            &error,
        )
        .await;
    }
    record_terminal_state_and_release(state, session_id, turn_id, TurnState::Failed).await
}

/// Settle one queued message refused at admission while the turn that
/// drained it goes on with the rest. It takes the failed turn of its own a
/// direct message refused the same way would have had, carrying `refusal` as
/// its explanation: a refused message stays in the transcript and its view is
/// told what it became; a vetoed one is removed from the views, with the
/// account a vetoed direct message leaves in its place.
pub(super) async fn refuse_queued_message(
    state: &AppState,
    session_id: Uuid,
    thread_id: Uuid,
    agent_id: &str,
    message_id: Uuid,
    refusal: &super::InboundRefusal,
) -> Result<(), GatewayError> {
    let (disposition, explanation) = match refusal {
        super::InboundRefusal::Refused(error) => (swage_storage::QueuedMessageRefusal::Kept, error),
        super::InboundRefusal::Vetoed(error) => {
            (swage_storage::QueuedMessageRefusal::Discarded, error)
        }
    };
    let Some(turn_id) = state
        .storage
        .refuse_queued_message(message_id, disposition)
        .await?
    else {
        return Ok(());
    };
    if let Some(reason) = super::projection::record_failure_explanation(
        state,
        session_id,
        turn_id,
        &explanation.to_string(),
    )
    .await
    {
        tracing::error!(%reason, %turn_id, "turn record integrity lost");
    }
    match disposition {
        swage_storage::QueuedMessageRefusal::Kept => {
            if let Some(message) = state.storage.get_message(message_id).await? {
                announce_recorded_message(state, session_id, None, message).await?;
            }
        }
        swage_storage::QueuedMessageRefusal::Discarded => {
            state
                .send_to_session(
                    session_id,
                    &swage_protocol::client::websocket::ServerEvent::MessagesRemoved {
                        session_id,
                        message_ids: vec![message_id],
                    },
                )
                .await;
            crate::service::append_platform_message(
                state,
                crate::service::PlatformMessage {
                    session_id,
                    thread_id,
                    turn_id: Some(turn_id),
                    agent_id: agent_id.to_owned(),
                    origin: swage_storage::MessageOrigin::Platform,
                    content: REFUSED_INBOUND_ACCOUNT.to_owned(),
                },
            )
            .await?;
        }
    }
    Ok(())
}

/// Settle a turn whose coordinator returned `error`, so that what the turn
/// leaves reads after a reload, on a branch and in the API's poll as it did
/// when it happened. A turn still open is failed and its session released;
/// a failed turn keeps `error` as its explanation unless one was recorded
/// already, and the text it was asked, `input`, when it ended before that
/// message was recorded — a turn refused at admission, say — as a message
/// the conversation shows and the model's history leaves out. A turn that
/// ended in any other state was settled by its own path and is left alone.
///
/// `TurnInProgress` is not this turn's failure: the session belongs to the
/// turn already running, whose slot this must not release.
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
        record_terminal_state_and_release(state, session_id, turn_id, TurnState::Failed).await?;
        turn.state = TurnState::Failed;
    }
    if turn.state != TurnState::Failed {
        return Ok(());
    }
    // Input a drained queue recorded for the turn and the turn never
    // admitted stays in the transcript only, as a refused direct message is
    // kept, without the attachments admission may have refused.
    state
        .storage
        .settle_queued_input(turn_id, swage_storage::QueuedInputAdmission::Refused)
        .await?;
    if let Some(input) = input {
        let recorded = state
            .storage
            .list_messages_by_thread(turn.thread_id)
            .await?
            .iter()
            .any(|message| message.turn_id == Some(turn_id));
        // The turn records an input it admitted itself, so one recorded here
        // never passed admission or the inbound hooks: the person sees it,
        // and the model's history never replays it. Its attachments are
        // what admission may have refused, so only the text is kept.
        if !recorded {
            state
                .storage
                .append_message_with_history(
                    swage_storage::model::AppendMessage {
                        thread_id: turn.thread_id,
                        attachments: Vec::new(),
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

/// Tell the views on the session what a request became once its turn has
/// ended without a reply: the person's messages as recorded, with their
/// identity, turn and cause, which no live event otherwise names. A direct
/// request is found by the client id it was sent with; queued input, which
/// its views already show under its recorded id, is found by that. A turn
/// that replied names itself as it completes, and a request refused
/// outright, whose message was not kept, has none to announce.
pub(crate) async fn announce_unanswered_request(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    client_id: Option<Uuid>,
) {
    if let Err(error) =
        announce_unanswered_request_records(state, session_id, turn_id, client_id).await
    {
        tracing::warn!(%error, %turn_id, "an unanswered request's record could not be announced");
    }
}

async fn announce_unanswered_request_records(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    client_id: Option<Uuid>,
) -> Result<(), GatewayError> {
    let Some(turn) = state.storage.get_turn(turn_id).await? else {
        return Ok(());
    };
    if !turn.state.is_terminal() {
        return Ok(());
    }
    let messages = state
        .storage
        .list_messages_by_thread(turn.thread_id)
        .await?;
    let of_turn = |message: &&swage_storage::Message| message.turn_id == Some(turn_id);
    if messages
        .iter()
        .filter(of_turn)
        .any(|message| message.role == swage_core::Role::Assistant)
    {
        return Ok(());
    }
    let requests: Vec<&swage_storage::Message> = messages
        .iter()
        .filter(of_turn)
        .filter(|message| {
            message.role == swage_core::Role::User
                && message.origin == swage_storage::MessageOrigin::User
        })
        .collect();
    // A direct request is one message; its client id names that one.
    let requests = match client_id {
        Some(_) => requests
            .last()
            .map(|message| vec![*message])
            .unwrap_or_default(),
        None => requests,
    };
    for message in requests {
        announce_recorded_message(state, session_id, client_id, message.clone()).await?;
    }
    Ok(())
}

/// Send the views on the session `message` as the conversation now records
/// it, for the view showing it to put in place of its own copy.
pub(crate) async fn announce_recorded_message(
    state: &AppState,
    session_id: Uuid,
    client_id: Option<Uuid>,
    message: swage_storage::Message,
) -> Result<(), GatewayError> {
    let message = crate::service::recorded_message_view(state.storage.as_ref(), message).await?;
    state
        .send_to_session(
            session_id,
            &swage_protocol::client::websocket::ServerEvent::RequestRecorded {
                session_id,
                client_id,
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
        record_terminal_state_and_release(state, session_id, prepared_turn_id, TurnState::Failed)
            .await?;
        return Err(error);
    }
    Ok(())
}

pub(super) async fn record_failed_turn_and_release_on_error<T>(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    result: Result<T, GatewayError>,
) -> Result<T, GatewayError> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            record_terminal_state_and_release(state, session_id, turn_id, TurnState::Failed)
                .await?;
            Err(error)
        }
    }
}
