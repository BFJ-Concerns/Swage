//! Settling the turn's tool dispatcher against the isolation it can
//! actually get.
//!
//! Placed here because it has one responsibility a reader can hold without
//! the coordinator: the turn runs at a known isolation or not at all. The
//! dispatcher is built sandboxed when the configuration asks for it; when
//! the sandbox cannot be built, an attended turn that needs one asks the
//! person (turn/sandbox_approval.rs) about running unsandboxed. An
//! unattended turn fails without asking. Every degradation is audited
//! before the dispatcher is handed back, and a failed audit fails the turn.
//! The coordinator decides how a turn with a settled dispatcher proceeds.

use super::{
    AgentConfig, AppState, BuildAuditOwner, BuildScopes, CancellationToken, GatewayDispatcherBuild,
    GatewayDispatcherRequest, GatewayError, SandboxDegradationApproval,
    SandboxDegradationApprovalRequest, ServerEvent, TurnAttendance, TurnState, Uuid,
    build_gateway_dispatcher, mpsc, record_build_audit, record_failed_state,
    record_failed_turn_on_error, record_sandbox_setup_failure, record_terminal_state,
    record_turn_isolation, request_sandbox_degradation_approval, shutdown_sandbox_guard,
};
use std::sync::Arc;

/// What the coordinator resolved for building the turn's dispatcher.
pub(super) struct DispatcherSettlement<'a> {
    pub(super) admission: Arc<crate::session_authority::Admission>,
    pub(super) tool_surface: super::dispatcher::SessionToolSurface,
    pub(super) config: &'a swage_config::ResolvedConfig,
    pub(super) agent_config: &'a AgentConfig,
    pub(super) session_metadata: Option<&'a serde_json::Value>,
    pub(super) topic_id: Uuid,
    pub(super) active_workspace_attachment_id: Option<Uuid>,
    pub(super) ws_tx: &'a mpsc::UnboundedSender<ServerEvent>,
    pub(super) session_id: Uuid,
    pub(super) prepared_turn_id: Uuid,
    pub(super) agent_id: &'a str,
    pub(super) attendance: TurnAttendance,
    pub(super) cancel_token: &'a CancellationToken,
    pub(super) call_hook: Option<Arc<dyn swage_tool::dispatch::ToolCallHook>>,
    pub(super) handed_on: Option<super::HandedOn>,
}

/// How the dispatcher settled: built at an isolation the turn may run at,
/// or the turn ended while waiting for a decision.
pub(super) enum SettledDispatcher {
    Ready(Box<GatewayDispatcherBuild>),
    Ended,
}

/// Build the turn's tool dispatcher at an isolation the turn may run at.
/// An attended turn with any limits asks to run unsandboxed after a failed
/// sandbox build. Other failed builds block the turn.
/// Every degradation is audited before the dispatcher is handed back.
pub(super) async fn settle_turn_dispatcher(
    state: &AppState,
    settlement: DispatcherSettlement<'_>,
) -> Result<SettledDispatcher, GatewayError> {
    let DispatcherSettlement {
        admission,
        tool_surface,
        config,
        agent_config,
        session_metadata,
        topic_id,
        active_workspace_attachment_id,
        ws_tx,
        session_id,
        prepared_turn_id,
        agent_id,
        attendance,
        cancel_token,
        call_hook,
        handed_on,
    } = settlement;
    let execution_context = match attendance {
        TurnAttendance::Attended => "interactive turn",
        TurnAttendance::Unattended => "unattended turn",
    };
    let dispatcher_build = match build_gateway_dispatcher(
        state,
        GatewayDispatcherRequest {
            place: Some(&agent_config.question_place),
            admission: Some(Arc::clone(&admission)),
            tool_surface: Some(tool_surface.clone()),
            browser: None,
            config,
            agent_config,
            session_metadata,
            topic_id: Some(topic_id),
            active_workspace_attachment_id,
            ws_tx: ws_tx.clone(),
            session_id: Some(session_id),
            turn_id: Some(prepared_turn_id),
            call_hook: call_hook.clone(),
            conversation_position: None,
            handed_on: handed_on.clone(),
        },
    )
    .await
    {
        Ok(build) => build,
        Err(error)
            if attendance == TurnAttendance::Attended
                && super::session_policy(config).requests_sandbox() =>
        {
            if let Err(audit_error) = record_sandbox_setup_failure(
                state,
                &error,
                execution_context,
                BuildAuditOwner::turn(Some(session_id), prepared_turn_id),
                &agent_config.agent_id,
            )
            .await
            {
                record_failed_state(
                    state,
                    session_id,
                    prepared_turn_id,
                    &audit_error.to_string(),
                )
                .await?;
                return Err(audit_error);
            }
            let approval = record_failed_turn_on_error(
                state,
                session_id,
                prepared_turn_id,
                request_sandbox_degradation_approval(
                    state,
                    SandboxDegradationApprovalRequest {
                        config,
                        ws_tx,
                        session_id,
                        turn_id: prepared_turn_id,
                        agent_id,
                        prompt: unsandboxed_question(state, &error),
                        context: serde_json::json!({
                            "degradation": "unsandboxed_execution",
                            "error": error.to_string(),
                        }),
                        cancel_token,
                        handed_on: handed_on.as_ref(),
                    },
                )
                .await,
            )
            .await?;
            match approval {
                SandboxDegradationApproval::Approved => {
                    // The approval wait temporarily marks the placeholder as
                    // Processing. Agent::process_turn_streaming takes over
                    // existing placeholders only while they are Pending.
                    record_failed_turn_on_error(
                        state,
                        session_id,
                        prepared_turn_id,
                        state
                            .storage
                            .update_turn_state(prepared_turn_id, TurnState::Pending)
                            .await
                            .map_err(GatewayError::from),
                    )
                    .await?;
                }
                outcome @ (SandboxDegradationApproval::Rejected
                | SandboxDegradationApproval::Expired) => {
                    let why = match outcome {
                        SandboxDegradationApproval::Expired => {
                            "the question whether to run without it expired unanswered"
                        }
                        _ => "running without the sandbox was declined",
                    };
                    record_failed_state(
                        state,
                        session_id,
                        prepared_turn_id,
                        &format!(
                            "Sandbox setup failed and {why}; the turn was not executed: {error}"
                        ),
                    )
                    .await?;
                    return Err(GatewayError::WebSocketError(format!(
                        "sandbox setup failed and {why}: {error}"
                    )));
                }
                SandboxDegradationApproval::Superseded => {
                    // The person sent another message before deciding whether
                    // to run without the sandbox. End this waiting turn cleanly
                    // without running unsandboxed and without failing or
                    // interrupting, so the queued message proceeds immediately.
                    record_terminal_state(
                        state,
                        session_id,
                        prepared_turn_id,
                        TurnState::Completed,
                        None,
                    )
                    .await?;
                    if let Some(turn) = state.storage.get_turn(prepared_turn_id).await? {
                        let event = match turn.state {
                            TurnState::Completed => Some(ServerEvent::TurnComplete {
                                turn_id: prepared_turn_id,
                                incomplete_reason: None,
                                input_tokens: None,
                                output_tokens: None,
                                cost_microcents: None,
                                structured_output: None,
                            }),
                            TurnState::Cancelled => Some(ServerEvent::Cancelled {
                                turn_id: prepared_turn_id,
                            }),
                            TurnState::Interrupted => {
                                let message = turn.failure_message.unwrap_or_else(|| {
                                    crate::shutdown::TURN_SHUTDOWN_REASON.into()
                                });
                                Some(ServerEvent::TurnInterrupted {
                                    turn_id: prepared_turn_id,
                                    code: "gateway_shutdown".into(),
                                    message,
                                })
                            }
                            _ => None,
                        };
                        if let Some(event) = event {
                            let _ = ws_tx.send(event);
                        }
                    }
                    return Ok(SettledDispatcher::Ended);
                }
                outcome @ (SandboxDegradationApproval::Interrupted
                | SandboxDegradationApproval::Shutdown
                | SandboxDegradationApproval::Cancelled) => {
                    let timeout_reason =
                        "Turn interrupted because approval to run without the sandbox timed out.";
                    let shutdown = matches!(outcome, SandboxDegradationApproval::Shutdown)
                        || state.shutdown_signal.is_cancelled();
                    let (ending, reason) =
                        if matches!(outcome, SandboxDegradationApproval::Cancelled) {
                            (TurnState::Cancelled, None)
                        } else if shutdown {
                            (
                                TurnState::Interrupted,
                                Some(crate::shutdown::TURN_SHUTDOWN_REASON),
                            )
                        } else {
                            (TurnState::Interrupted, Some(timeout_reason))
                        };
                    record_terminal_state(state, session_id, prepared_turn_id, ending, reason)
                        .await?;
                    let recorded = state.storage.get_turn(prepared_turn_id).await?;
                    if let Some(turn) = recorded {
                        let event = match turn.state {
                            TurnState::Interrupted => {
                                let shutdown = shutdown
                                    || turn.failure_message.as_deref()
                                        == Some(crate::shutdown::TURN_SHUTDOWN_REASON);
                                let (code, fallback) = if shutdown {
                                    ("gateway_shutdown", crate::shutdown::TURN_SHUTDOWN_REASON)
                                } else {
                                    ("approval_timeout", timeout_reason)
                                };
                                let message =
                                    turn.failure_message.unwrap_or_else(|| fallback.into());
                                state
                                    .storage
                                    .record_turn_failure_message(prepared_turn_id, &message)
                                    .await?;
                                Some(ServerEvent::TurnInterrupted {
                                    turn_id: prepared_turn_id,
                                    code: code.into(),
                                    message,
                                })
                            }
                            TurnState::Cancelled => Some(ServerEvent::Cancelled {
                                turn_id: prepared_turn_id,
                            }),
                            _ => None,
                        };
                        if let Some(event) = event {
                            let _ = ws_tx.send(event);
                        }
                    }
                    return Ok(SettledDispatcher::Ended);
                }
            }

            let mut unsandboxed_config = config.clone();
            unsandboxed_config.sandbox.allow_degraded_execution = true;
            record_failed_turn_on_error(
                state,
                session_id,
                prepared_turn_id,
                build_gateway_dispatcher(
                    state,
                    GatewayDispatcherRequest {
                        place: Some(&agent_config.question_place),
                        admission: Some(Arc::clone(&admission)),
                        tool_surface: Some(tool_surface.clone()),
                        browser: None,
                        config: &unsandboxed_config,
                        agent_config,
                        session_metadata,
                        topic_id: Some(topic_id),
                        active_workspace_attachment_id,
                        ws_tx: ws_tx.clone(),
                        session_id: Some(session_id),
                        turn_id: Some(prepared_turn_id),
                        call_hook: call_hook.clone(),
                        conversation_position: None,
                        handed_on,
                    },
                )
                .await
                .map_err(|fallback_error| GatewayError::WebSocketError(fallback_error.to_string())),
            )
            .await?
        }
        Err(error) => {
            let message = match state.host_sandbox().ways_out() {
                Some(ways_out) => {
                    format!("Sandbox setup failed; the turn was not executed: {error}. {ways_out}")
                }
                None => format!("Sandbox setup failed; the turn was not executed: {error}"),
            };

            if record_failed_state(state, session_id, prepared_turn_id, &message).await?
                == TurnState::Failed
            {
                let _ = ws_tx.send(ServerEvent::Error {
                    code: "sandbox_unavailable".into(),
                    message: message.clone(),
                });
            }
            record_sandbox_setup_failure(
                state,
                &error,
                execution_context,
                BuildAuditOwner::turn(Some(session_id), prepared_turn_id),
                &agent_config.agent_id,
            )
            .await?;
            return Err(GatewayError::WebSocketError(format!(
                "sandbox setup failed; execution was blocked: {error}"
            )));
        }
    };
    if let Err(error) = record_build_audit(
        state,
        &dispatcher_build.isolation,
        execution_context,
        BuildAuditOwner::turn(Some(session_id), prepared_turn_id),
        BuildScopes {
            topic_id: Some(topic_id),
            agent_id: &agent_config.agent_id,
        },
    )
    .await
    {
        shutdown_sandbox_guard(
            &dispatcher_build.sandbox_guard,
            "failed to shut down sandbox after degradation audit failure",
        )
        .await;
        record_failed_state(state, session_id, prepared_turn_id, &error.to_string()).await?;
        return Err(error);
    }
    // The turn's own statement of where it runs, written before anything
    // runs there: like the degradation audit, constitutive of the record.
    if let Err(error) =
        record_turn_isolation(state, &dispatcher_build.isolation, prepared_turn_id).await
    {
        shutdown_sandbox_guard(
            &dispatcher_build.sandbox_guard,
            "failed to shut down sandbox after isolation record failure",
        )
        .await;
        record_failed_state(state, session_id, prepared_turn_id, &error.to_string()).await?;
        return Err(error);
    }
    Ok(SettledDispatcher::Ready(Box::new(dispatcher_build)))
}

/// The question an attended turn puts when its sandbox cannot be built. On a
/// machine that cannot sandbox at all it names what stops it and the ways
/// out that end the question; otherwise this turn's failure. Either way an
/// approval is remembered for the session (a refusal is not): it lets later
/// turns there whose sandbox cannot start run without it, unasked, and the
/// question says so — no more, since a turn whose sandbox starts runs in it.
fn unsandboxed_question(state: &AppState, error: &swage_core::SandboxError) -> String {
    let host = state.host_sandbox();
    match (host.unavailable_detail(), host.ways_out()) {
        (Some(detail), Some(ways_out)) => format!(
            "This machine cannot run the sandbox: {detail}. Run this turn without sandbox isolation? If you allow it, later turns in this session also run without it when their sandbox cannot start, without asking again. {ways_out}"
        ),
        _ => format!(
            "The sandbox could not start for this turn: {error}. Run this turn without sandbox isolation? If you allow it, later turns in this session also run without it when their sandbox cannot start, without asking again."
        ),
    }
}

#[cfg(test)]
mod isolation_tests;
