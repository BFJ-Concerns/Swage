use std::{str::FromStr, sync::Arc};

use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

use swage_agent::approval::ApprovalDecisionValue;
use swage_core::GatewayError;

use crate::skill::discover_available_for_session;
use crate::{state::AppState, subscription::SubscriptionState, turn};

use super::{ClientEvent, ServerEvent, error_codes};

fn activation_event(result: crate::skill::SkillActivationResult, name: &str) -> ServerEvent {
    use crate::skill::SkillActivationResult;
    match result {
        SkillActivationResult::Activated {
            name,
            display_name,
            description,
            token_count,
        } => ServerEvent::SkillActivated {
            name,
            display_name,
            description,
            token_count,
        },
        SkillActivationResult::AlreadyActive => {
            ServerEvent::SkillAlreadyActive { name: name.into() }
        }
    }
}

/// The skills a person's message names, in message order and each once,
/// resolved against the session's catalogue. The message itself reaches the
/// model as typed, commands included, so the agent sees which part of the
/// request each skill applies to. Nothing is activated here: the turn that
/// admits the message activates the names ([`activate_named_skills`]), so
/// a message that waits, or is refused, changes no other turn's skills.
pub(crate) async fn message_skill_names(
    state: &AppState,
    session_id: Uuid,
    content: &str,
) -> Result<Vec<String>, (String, String)> {
    if crate::skill::slash_skill_names(content).next().is_none() {
        return Ok(Vec::new());
    }
    let available = discover_available_for_session(state, session_id)
        .await
        .map_err(|message| (error_codes::INTERNAL_ERROR.to_owned(), message))?;
    let mut names: Vec<String> = Vec::new();
    for name in crate::skill::slash_skill_names(content) {
        if available.iter().any(|skill| skill.name == name)
            && !names.iter().any(|known| known == name)
        {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

/// Activate the skills a message named, as the turn carrying it starts.
/// A name the session can no longer use is passed over; an activation the
/// store cannot record fails.
pub(crate) async fn activate_named_skills(
    state: &AppState,
    session_id: Uuid,
    names: &[String],
) -> Result<Vec<ServerEvent>, GatewayError> {
    use crate::skill::SkillManager;
    use swage_context::tokeniser::TiktokenTokeniser;

    if names.is_empty() {
        return Ok(Vec::new());
    }
    let available = discover_available_for_session(state, session_id)
        .await
        .map_err(GatewayError::RuntimeError)?;
    let config = state.active_config();
    let tokeniser = TiktokenTokeniser::new(config.default_model_id());
    let mut events = Vec::new();
    for name in names {
        if !available.iter().any(|skill| &skill.name == name) {
            continue;
        }
        let result = SkillManager::activate(
            session_id,
            name,
            &available,
            state.storage.as_ref(),
            &tokeniser,
        )
        .await
        .map_err(|error| {
            tracing::warn!(%session_id, skill = %name, ?error, "skill activation failed");
            GatewayError::RuntimeError(format!("the skill {name} could not be activated"))
        })?;
        events.push(activation_event(result, name));
    }
    Ok(events)
}

/// Take a message the person sends as the answer to a question open in the
/// conversation. One that answers nothing is theirs to the agent.
async fn answered_in_words(
    state: &AppState,
    session_id: Uuid,
    thread_id: Option<Uuid>,
    client_id: Option<Uuid>,
    content: &str,
    attachments: &[swage_protocol::client::turn::MessageAttachment],
    shown_approval_id: Option<Uuid>,
) -> Result<Option<ServerEvent>, GatewayError> {
    if attachments.is_empty()
        && let Some(answered) = crate::question::in_words::answer(
            state,
            session_id,
            thread_id,
            content,
            shown_approval_id,
        )
        .await?
    {
        return Ok(Some(ServerEvent::MessageAnswered {
            client_id,
            approval_id: answered.question.id,
            allowed: answered.allowed,
            scope: answered.scope,
        }));
    }
    Ok(None)
}

/// Only a normal message can also be an answer to a pending question.
#[derive(Clone, Copy)]
enum SendTiming {
    Normal,
    Queue,
    Steer(Uuid),
    Interrupt(Uuid),
}

/// Start a new turn or queue the message with the timing the person chose.
async fn submit_person_turn(
    state: &AppState,
    session_id: Uuid,
    thread_id: Option<Uuid>,
    mut input: turn::TurnInput,
    timing: SendTiming,
    tx: mpsc::UnboundedSender<ServerEvent>,
) {
    // A send that fails before it has a turn is that send's failure: it
    // goes to the client that sent it, which keeps what was typed, and any
    // running turn carries on.
    let client_id = input.client_id;
    let send_failed = |error: GatewayError| {
        let _ = tx.send(ServerEvent::MessageRefused {
            client_id,
            code: error_codes::REQUEST_FAILED.to_string(),
            message: error.to_string(),
        });
    };
    // Addressed messages always use the queue. A late steer becomes a
    // normal queued message. A late interrupt must go back to its sender.
    let found_holding = if matches!(timing, SendTiming::Steer(_) | SendTiming::Interrupt(_)) {
        state.turn_ownership.session(session_id).holder().await
    } else {
        match turn::claim_person_turn(state, session_id, thread_id, &input).await {
            Ok((turn, owner)) => {
                // How the turn ends reaches the views open on the session
                // as the turn hands the session on.
                // It is not in the conversation yet: the turn records it once
                // its hooks have passed it, and records nothing if they do not.
                let arrival =
                    client_id.map(|client_id| state.arrivals.take_in(session_id, client_id));
                let state = state.clone();
                tokio::spawn(async move {
                    let _arrival = arrival;
                    let _ = turn::run_person_turn(&state, session_id, turn, owner, input).await;
                });
                return;
            }
            Err(turn::PersonTurnRefusal::Held { turn_id }) => Some(turn_id),
            Err(turn::PersonTurnRefusal::Queued) => None,
            Err(turn::PersonTurnRefusal::Failed(error)) => return send_failed(error),
        }
    };
    let thread = match crate::thread_selection::resolve_thread_for_session(
        state.storage.as_ref(),
        session_id,
        thread_id,
    )
    .await
    {
        Ok(thread) => thread,
        Err(error) => return send_failed(error),
    };
    if let SendTiming::Interrupt(target) = timing {
        if found_holding != Some(target) {
            return send_failed(turn::ownership::interrupt_missed());
        }
        match state.storage.get_turn(target).await {
            Ok(Some(turn)) if turn.thread_id == thread.id && !turn.state.is_terminal() => {}
            Ok(_) => return send_failed(turn::ownership::interrupt_missed()),
            Err(error) => return send_failed(error.into()),
        }
    }
    // A message that waits holds the key it was sent for, so a later
    // message's choice does not move it. The conversation takes that choice
    // once it has the message.
    if let Some(choice) = input.model_choice.take() {
        match crate::conversation_model::offered(state, session_id, &choice).await {
            Ok(key) => input.model_choice = Some(key),
            Err(error) => return send_failed(error),
        }
    }
    // A message sent in place of an answer goes to the agent that waits for
    // one, in the turn that waits.
    let steered_to = match (timing, found_holding) {
        (SendTiming::Steer(target), _) => Some(target),
        (SendTiming::Normal, Some(holding)) if input.retry_of.is_none() => {
            match crate::agent_questions::holds(state, holding, thread.id).await {
                Ok(holds) => holds.then_some(holding),
                Err(error) => return send_failed(error),
            }
        }
        _ => None,
    };
    let options = match timing {
        SendTiming::Interrupt(target) => Some(swage_storage::QueuedTurnOptions {
            interrupt_turn_id: Some(target),
            ..Default::default()
        }),
        _ => steered_to.map(|target| swage_storage::QueuedTurnOptions {
            steer_turn_id: Some(target),
            ..swage_storage::QueuedTurnOptions::message_instead()
        }),
    };
    let chosen = input.model_choice.clone();
    let queued = if options.is_some() {
        let model = chosen.clone();
        crate::turn_queue::queue_input_with_options(
            state,
            session_id,
            thread.id,
            input,
            model,
            options,
            crate::turn_queue::QueueAttendance::Attended,
            found_holding,
        )
        .await
    } else {
        crate::turn_queue::queue_input(state, session_id, thread.id, input, found_holding).await
    };
    if let Err(error) = queued {
        return send_failed(error);
    }
    if let Some(key) = chosen
        && let Err(error) =
            crate::conversation_model::take_from_message(state, session_id, &key).await
    {
        tracing::warn!(%session_id, %error, "the conversation did not take the model its message was sent for");
    }
    // A queued assignment can wait for a decision. A correction lets the
    // intended turn go on without a yes, never a successor on another thread.
    let Some(holding) = found_holding else { return };
    if matches!(timing, SendTiming::Queue | SendTiming::Interrupt(_)) {
        return;
    }
    if let SendTiming::Steer(target) = timing {
        if target != holding {
            return;
        }
        match state.storage.get_turn(holding).await {
            Ok(Some(turn)) if turn.thread_id == thread.id => {}
            Ok(_) => return,
            Err(error) => {
                tracing::warn!(%session_id, %error, "could not check the thread of a waiting turn");
                return;
            }
        }
    }
    if let Err(error) = crate::question::waiting::let_go(state, session_id, holding).await {
        tracing::warn!(%session_id, %error, "a turn waits for an answer still, with a message behind it");
    }
}

/// Dispatch a client frame arriving on a live conversation WebSocket.
/// Subscription changes are enqueued on `view_tx` as [`crate::state::ViewFrame`]
/// items so they take effect in FIFO order at their acknowledgement rather than
/// re-filtering frames already queued ahead of them.
pub(crate) async fn dispatch_client_message_on_view(
    text: &str,
    state: &AppState,
    session_id: Uuid,
    view_tx: mpsc::UnboundedSender<crate::state::ViewFrame>,
) {
    match serde_json::from_str::<ClientEvent>(text) {
        Ok(ClientEvent::Subscribe { channels }) => {
            state.subscribe_view(session_id, &view_tx, channels).await;
            return;
        }
        Ok(ClientEvent::Unsubscribe { channels }) => {
            let _ = view_tx.send(crate::state::ViewFrame::Unsubscribe(channels));
            return;
        }
        _ => {}
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    let forward = view_tx.clone();
    let bridge = tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            if forward.send(crate::state::ViewFrame::event(event)).is_err() {
                break;
            }
        }
    });
    let unused_subscription = Arc::new(Mutex::new(SubscriptionState::new(false)));
    dispatch_client_message(text, state, session_id, tx, unused_subscription).await;
    let _ = bridge.await;
}

pub(crate) async fn dispatch_client_message(
    text: &str,
    state: &AppState,
    session_id: Uuid,
    tx: mpsc::UnboundedSender<ServerEvent>,
    subscription: Arc<Mutex<SubscriptionState>>,
) {
    use crate::skill::{SkillError, SkillManager};
    use swage_context::tokeniser::TiktokenTokeniser;

    let event = match serde_json::from_str::<ClientEvent>(text) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(%session_id, error = %e, raw = text, "unparseable client event");
            let _ = tx.send(ServerEvent::Error {
                code: error_codes::REQUEST_FAILED.to_string(),
                message: format!("invalid event: {e}"),
            });
            return;
        }
    };

    match event {
        ClientEvent::Subscribe { channels } => {
            let channels = subscription.lock().await.subscribe(&channels);
            let _ = tx.send(ServerEvent::Subscribed { channels });
        }
        ClientEvent::Unsubscribe { channels } => {
            subscription.lock().await.unsubscribe(&channels);
        }

        ClientEvent::SendMessage {
            interrupt_turn_id,
            steer_turn_id,
            queue_only,
            client_id,
            retry_of,
            content,
            attachments,
            thread_id,
            selected_model_id,
            answering_approval_id,
            no_question_shown,
        } => {
            if state
                .turn_shutdown_started
                .load(std::sync::atomic::Ordering::Acquire)
                || state.shutdown_signal.is_cancelled()
            {
                let _ = tx.send(ServerEvent::MessageRefused {
                    client_id,
                    code: error_codes::REQUEST_FAILED.to_string(),
                    message: "Your message was not sent, because the gateway is shutting down. Send it again once it is back.".to_string(),
                });
                return;
            }
            // Retrying a failed turn ("Try again") or sending when the view
            // confirmed no question card was showing repeats or sends that
            // message to the agent and never answers a pending question.
            let timing = match (interrupt_turn_id, steer_turn_id, queue_only) {
                (None, None, false) => SendTiming::Normal,
                (None, None, true) => SendTiming::Queue,
                (None, Some(id), false) if retry_of.is_none() => SendTiming::Steer(id),
                (Some(id), None, false) if retry_of.is_none() => SendTiming::Interrupt(id),
                _ => {
                    let _ = tx.send(ServerEvent::MessageRefused {
                        client_id,
                        code: error_codes::REQUEST_FAILED.to_string(),
                        message: "Choose one way to send this message. A retry starts a new turn."
                            .into(),
                    });
                    return;
                }
            };
            if retry_of.is_none() && !no_question_shown && matches!(timing, SendTiming::Normal) {
                let answered = answered_in_words(
                    state,
                    session_id,
                    thread_id,
                    client_id,
                    &content,
                    &attachments,
                    answering_approval_id,
                );
                match answered.await {
                    Ok(Some(event)) => {
                        let _ = tx.send(event);
                        return;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let _ = tx.send(ServerEvent::MessageRefused {
                            client_id,
                            code: error_codes::REQUEST_FAILED.to_string(),
                            message: error.to_string(),
                        });
                        return;
                    }
                }
            }
            let model_choice = normalise_selected_model_id(selected_model_id);

            // The send fails and nothing else does: a turn already
            // running carries on, and the client keeps what was typed.
            let skill_names = match message_skill_names(state, session_id, &content).await {
                Ok(names) => names,
                Err((code, message)) => {
                    let _ = tx.send(ServerEvent::MessageRefused {
                        client_id,
                        code,
                        message,
                    });
                    return;
                }
            };
            submit_person_turn(
                state,
                session_id,
                thread_id,
                turn::TurnInput::with_attachments(content, attachments)
                    .with_client_id(client_id)
                    .with_retry_of(retry_of)
                    .with_model_choice(model_choice)
                    .with_skill_names(skill_names),
                timing,
                tx.clone(),
            )
            .await;
        }

        ClientEvent::ActivateSkill { name } => {
            let available = match discover_available_for_session(state, session_id).await {
                Ok(available) => available,
                Err(message) => {
                    tracing::warn!(%session_id, skill = %name, %message, "skill discovery failed");
                    let _ = tx.send(ServerEvent::Error {
                        code: error_codes::REQUEST_FAILED.to_string(),
                        message,
                    });
                    return;
                }
            };
            let config = state.active_config();
            let tok = TiktokenTokeniser::new(config.default_model_id());

            match SkillManager::activate(
                session_id,
                &name,
                &available,
                state.storage.as_ref(),
                &tok,
            )
            .await
            {
                Ok(result) => {
                    let _ = tx.send(activation_event(result, &name));
                }
                Err(SkillError::NotFound(n)) => {
                    let _ = tx.send(ServerEvent::Error {
                        code: error_codes::SKILL_NOT_FOUND.to_string(),
                        message: format!("skill '{n}' not found"),
                    });
                }
                Err(e) => {
                    tracing::error!(%session_id, skill = %name, error = ?e, "skill activation error");
                    let _ = tx.send(ServerEvent::Error {
                        code: error_codes::REQUEST_FAILED.to_string(),
                        message: "skill activation failed".to_string(),
                    });
                }
            }
        }

        ClientEvent::DeactivateSkill { name } => {
            let available = match discover_available_for_session(state, session_id).await {
                Ok(available) => available,
                Err(message) => {
                    tracing::warn!(%session_id, skill = %name, %message, "skill discovery failed");
                    let _ = tx.send(ServerEvent::Error {
                        code: error_codes::REQUEST_FAILED.to_string(),
                        message,
                    });
                    return;
                }
            };

            match SkillManager::deactivate(session_id, &name, &available, state.storage.as_ref())
                .await
            {
                Ok(()) => {
                    let _ = tx.send(ServerEvent::SkillDeactivated { name });
                }
                Err(SkillError::AgentLevelCannotDeactivate(n)) => {
                    let _ = tx.send(ServerEvent::Error {
                        code: error_codes::REQUEST_FAILED.to_string(),
                        message: format!("Cannot deactivate agent-level skill '{n}'"),
                    });
                }
                Err(e) => {
                    tracing::error!(%session_id, skill = %name, error = ?e, "skill deactivation error");
                    let _ = tx.send(ServerEvent::Error {
                        code: error_codes::REQUEST_FAILED.to_string(),
                        message: "skill deactivation failed".to_string(),
                    });
                }
            }
        }

        ClientEvent::ApprovalDecision {
            approval_id,
            decision,
            scope,
            alternative,
            reason,
            allow_after_all,
        } => {
            // The shared wire contract deserialises the identifier as a UUID,
            // so malformed values are rejected before dispatch.
            let approval_uuid = approval_id;

            // Step 2: Validate that the decision string is one of the two legal values.
            if decision != "approved" && decision != "rejected" {
                let _ = tx.send(ServerEvent::ApprovalDecisionError {
                    approval_id: approval_uuid,
                    error: "invalid_decision".to_string(),
                    message: format!(
                        "decision must be \"approved\" or \"rejected\", got \"{decision}\"."
                    ),
                    current_state: None,
                });
                return;
            }

            // Step 3: Look up the approval record in storage.
            let approval = match state.storage.get_approval(approval_uuid).await {
                Ok(Some(a)) => a,
                Ok(None) => {
                    let _ = tx.send(ServerEvent::ApprovalDecisionError {
                        approval_id: approval_uuid,
                        error: "not_found".to_string(),
                        message: "No approval request found with that ID.".to_string(),
                        current_state: None,
                    });
                    return;
                }
                Err(e) => {
                    tracing::error!(%session_id, %approval_uuid, err = %e, "storage error looking up approval");
                    let _ = tx.send(ServerEvent::Error {
                        code: error_codes::REQUEST_FAILED.to_string(),
                        message: "Failed to look up approval request.".to_string(),
                    });
                    return;
                }
            };

            let Ok(decision_value) = ApprovalDecisionValue::from_str(&decision) else {
                tracing::error!(%session_id, %approval_uuid, decision = %decision, "invalid approval decision after validation");
                let _ = tx.send(ServerEvent::Error {
                    code: error_codes::REQUEST_FAILED.to_string(),
                    message: "Failed to record approval decision.".to_string(),
                });
                return;
            };
            if let Err(error) = crate::approval_scope::decide_approval_with_reopen(
                state,
                &approval,
                swage_agent::ApprovalDecision {
                    alternative,
                    decision: decision_value,
                    scope,
                    reason: reason.clone(),
                },
                allow_after_all,
            )
            .await
            {
                // An answer the question does not take leaves it open.
                if error.code() == swage_protocol::client::error::ErrorCode::ValidationError {
                    let _ = tx.send(ServerEvent::Error {
                        code: error_codes::REQUEST_FAILED.to_string(),
                        message: error.message().to_string(),
                    });
                    return;
                }
                if error.code() != swage_protocol::client::error::ErrorCode::Conflict {
                    tracing::error!(%approval_uuid, %error, "failed to record approval decision");
                    let _ = tx.send(ServerEvent::Error {
                        code: error_codes::REQUEST_FAILED.to_string(),
                        message: "Failed to record approval decision.".to_string(),
                    });
                    return;
                }
                let current_state = match state.storage.get_approval(approval_uuid).await {
                    Ok(approval) => approval.map(|approval| approval.state.to_string()),
                    Err(storage_error) => {
                        tracing::error!(%approval_uuid, %storage_error, "failed to read approval outcome");
                        let _ = tx.send(ServerEvent::Error {
                            code: error_codes::REQUEST_FAILED.to_string(),
                            message: "Failed to look up approval request.".to_string(),
                        });
                        return;
                    }
                };
                let _ = tx.send(ServerEvent::ApprovalDecisionError {
                    approval_id: approval_uuid,
                    error: "already_decided".to_string(),
                    message: error.message().to_string(),
                    current_state,
                });
                return;
            }

            // Step 6: Broadcast confirmation to the client.
            let _ = tx.send(ServerEvent::ApprovalConfirmed {
                approval_id: approval_uuid,
                decision,
                reason,
            });
        }

        // The view's answer to the gateway's heartbeat asks for nothing:
        // being heard is its whole effect.
        ClientEvent::Heartbeat => {}
    }
}

/// Map a `GatewayError` to a (code, message) pair suitable for a client Error event.
pub(crate) fn classify_gateway_error(err: &swage_core::GatewayError) -> (String, String) {
    use swage_core::GatewayError;
    match err {
        GatewayError::TurnInProgress { .. } => {
            (error_codes::TURN_IN_PROGRESS.to_string(), err.to_string())
        }
        GatewayError::Provider(_) => (error_codes::PROVIDER_ERROR.to_string(), err.to_string()),
        GatewayError::ConfigError(_) => (error_codes::INVALID_CONFIG.to_string(), err.to_string()),
        _ => (error_codes::INTERNAL_ERROR.to_string(), err.to_string()),
    }
}

pub(super) fn normalise_selected_model_id(selected_model_id: Option<String>) -> Option<String> {
    selected_model_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
