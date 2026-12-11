use std::{str::FromStr, sync::Arc};

use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

use swage_agent::approval::ApprovalDecisionValue;
use swage_core::GatewayError;

use crate::{state::AppState, subscription::SubscriptionState, turn};

use super::{ClientEvent, ServerEvent, error_codes};

/// Discover skills available to a session.
///
/// Resolves the Swage root, looks up the session's topic slug and agent id,
/// builds the config hierarchy, and delegates to [`crate::skill::SkillManager`].
/// Infrastructure failures are returned to the caller so slash-command and
/// explicit activation flows can surface the real problem instead of treating
/// the outage as an empty skill catalogue.
pub(crate) async fn discover_available_for_session(
    state: &AppState,
    session_id: Uuid,
) -> Result<Vec<swage_config::skill::SkillDefinition>, String> {
    // Fetch session to get topic_id and agent_id.
    let session = match state.storage.get_session(session_id).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return Err(format!(
                "skill discovery failed: session {session_id} was not found"
            ));
        }
        Err(e) => {
            return Err(format!(
                "skill discovery failed while loading session {session_id}: {e}"
            ));
        }
    };

    let root = skill_root_for_session(session_id).unwrap_or_else(|| state.config_root.clone());
    crate::skill::discover_available_for_topic(
        state,
        session.topic_id,
        Some(&session.agent_id),
        &root,
    )
    .await
    .map_err(|error| format!("skill discovery failed for session {session_id}: {error}"))
}

#[cfg(test)]
fn skill_root_for_session(session_id: Uuid) -> Option<std::path::PathBuf> {
    crate::skill::TEST_SKILL_ROOTS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&session_id)
        .cloned()
}

#[cfg(not(test))]
fn skill_root_for_session(_session_id: Uuid) -> Option<std::path::PathBuf> {
    None
}

/// Parse and dispatch a raw text frame from the client.
///
/// Subscribe/Unsubscribe update per-connection [`SubscriptionState`].
/// SendMessage intercepts slash commands before spawning a turn.
/// ActivateSkill and DeactivateSkill delegate to [`crate::skill::SkillManager`].
/// Run a person's message as a turn on its own task. A message that finds a
/// turn already running is not an error to the person: it is queued for the
/// next turn and announced as queued.
fn spawn_person_turn(
    state: &AppState,
    session_id: Uuid,
    thread_id: Option<Uuid>,
    mut input: turn::TurnInput,
    tx: mpsc::UnboundedSender<ServerEvent>,
) {
    let state = state.clone();
    tokio::spawn(async move {
        // A send that fails before it has a turn is that send's failure: it
        // goes to the client that sent it, which keeps what was typed, and
        // any running turn carries on.
        let client_id = input.client_id;
        let send_failed = |error: GatewayError| {
            let _ = tx.send(ServerEvent::MessageRefused {
                client_id,
                code: error_codes::REQUEST_FAILED.to_string(),
                message: error.to_string(),
            });
        };
        let found_holding =
            match turn::claim_person_turn(&state, session_id, thread_id, &input).await {
                Ok((turn, owner)) => {
                    // How the turn ends reaches the views open on the session
                    // as the turn hands the session on.
                    let _ = turn::run_person_turn(
                        &state,
                        session_id,
                        turn,
                        owner,
                        input,
                        Arc::new(Mutex::new(SubscriptionState::for_session_relay())),
                    )
                    .await;
                    return;
                }
                Err(turn::PersonTurnRefusal::Held { turn_id }) => Some(turn_id),
                Err(turn::PersonTurnRefusal::Queued) => None,
                Err(turn::PersonTurnRefusal::Failed(error)) => return send_failed(error),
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
        // A message that waits takes its choice of model now, as the
        // conversation's, and waits holding the key it was sent for, so a
        // later message's choice does not move it.
        if let Some(choice) = input.model_choice.take() {
            match select_conversation_model(&state, session_id, &choice).await {
                Ok(key) => input.model_choice = Some(key),
                Err(error) => return send_failed(error),
            }
        }
        if let Err(error) =
            crate::turn_queue::queue_input(&state, session_id, thread.id, input, found_holding)
                .await
        {
            send_failed(error);
        }
    });
}

pub(crate) async fn dispatch_client_message(
    text: &str,
    state: &AppState,
    session_id: Uuid,
    tx: mpsc::UnboundedSender<ServerEvent>,
    subscription: Arc<Mutex<SubscriptionState>>,
) {
    use crate::skill::{SkillActivationResult, SkillError, SkillManager, SlashCommandResult};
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
            client_id,
            content,
            attachments,
            thread_id,
            selected_model_id,
        } => {
            let model_choice = normalise_selected_model_id(selected_model_id);

            // Check for a slash command before deciding whether to spawn a turn.
            match crate::skill::parse_slash_command(&content) {
                SlashCommandResult::SkillActivation {
                    skill_name,
                    remaining_text,
                } => {
                    let available = match discover_available_for_session(state, session_id).await {
                        Ok(available) => available,
                        Err(message) => {
                            tracing::warn!(%session_id, %message, "skill discovery failed");
                            let _ = tx.send(ServerEvent::Error {
                                code: error_codes::INTERNAL_ERROR.to_string(),
                                message,
                            });
                            return;
                        }
                    };
                    let is_known = available.iter().any(|s| s.name == skill_name);

                    if is_known {
                        // Activate the skill and forward any trailing text as a turn.
                        let config = state.active_config();
                        let tok = TiktokenTokeniser::new(config.default_model_id());
                        match SkillManager::activate(
                            session_id,
                            &skill_name,
                            &available,
                            state.storage.as_ref(),
                            &tok,
                        )
                        .await
                        {
                            Ok(SkillActivationResult::Activated {
                                name,
                                display_name,
                                description,
                                token_count,
                            }) => {
                                let _ = tx.send(ServerEvent::SkillActivated {
                                    name,
                                    display_name,
                                    description,
                                    token_count,
                                });
                            }
                            Ok(SkillActivationResult::AlreadyActive) => {
                                let _ = tx.send(ServerEvent::SkillAlreadyActive {
                                    name: skill_name.clone(),
                                });
                            }
                            Err(SkillError::NotFound(n)) => {
                                tracing::warn!(%session_id, skill = %skill_name, "slash command skill not found");
                                let _ = tx.send(ServerEvent::Error {
                                    code: error_codes::SKILL_NOT_FOUND.to_string(),
                                    message: format!("skill '{n}' not found"),
                                });
                                return;
                            }
                            Err(e) => {
                                tracing::warn!(%session_id, skill = %skill_name, error = ?e, "slash command skill activation failed");
                                let _ = tx.send(ServerEvent::Error {
                                    code: error_codes::INTERNAL_ERROR.to_string(),
                                    message: "skill activation failed".to_string(),
                                });
                                return;
                            }
                        }

                        // Start a turn after activation. Trailing text remains the user message;
                        // a bare command is itself the message so it is persisted and settles
                        // through the same terminal event path as every other submission.
                        let turn_content = remaining_text.unwrap_or(content);
                        spawn_person_turn(
                            state,
                            session_id,
                            thread_id,
                            turn::TurnInput::with_attachments(turn_content, attachments)
                                .with_client_id(client_id)
                                .with_model_choice(model_choice.clone()),
                            tx.clone(),
                        );
                    } else {
                        // Unknown skill — pass the original message through unchanged.
                        spawn_person_turn(
                            state,
                            session_id,
                            thread_id,
                            turn::TurnInput::with_attachments(content, attachments)
                                .with_client_id(client_id)
                                .with_model_choice(model_choice.clone()),
                            tx.clone(),
                        );
                    }
                }
                SlashCommandResult::NotACommand => {
                    // Regular message — spawn the turn as normal.
                    spawn_person_turn(
                        state,
                        session_id,
                        thread_id,
                        turn::TurnInput::with_attachments(content, attachments)
                            .with_client_id(client_id)
                            .with_model_choice(model_choice.clone()),
                        tx.clone(),
                    );
                }
            }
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
                Ok(SkillActivationResult::Activated {
                    name,
                    display_name,
                    description,
                    token_count,
                }) => {
                    let _ = tx.send(ServerEvent::SkillActivated {
                        name,
                        display_name,
                        description,
                        token_count,
                    });
                }
                Ok(SkillActivationResult::AlreadyActive) => {
                    let _ = tx.send(ServerEvent::SkillAlreadyActive { name });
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
            reason,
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
            if let Err(error) = crate::approval_scope::decide_approval(
                state,
                &approval,
                swage_agent::ApprovalDecision {
                    decision: decision_value,
                    scope,
                    reason: reason.clone(),
                },
            )
            .await
            {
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

/// Make `model` the conversation's model, as the catalogue its next turn
/// is admitted under offers it by that key.
async fn select_conversation_model(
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
    state
        .storage
        .set_session_selected_model(session_id, Some(key.clone()))
        .await?;
    crate::service::announce_session_updated(&state.broadcast, session_id);
    Ok(key)
}

pub(super) fn normalise_selected_model_id(selected_model_id: Option<String>) -> Option<String> {
    selected_model_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
