//! The one approval a turn raises for itself: permission to run with
//! degraded isolation when the sandbox the configuration asked for cannot be
//! built. Raised only on an attended turn — an unattended one refuses the
//! fallback outright (the coordinator's decision, made before this is
//! reached) — it is an ordinary question row whose subject is running
//! without the sandbox, so the client sees it through the same
//! `ApprovalRequired` event and answers it through the same decision route
//! as a tool approval. The turn rests in `AwaitingApproval`
//! while the person decides and returns to `Processing` on any decision that
//! lets it continue; a timeout follows the configured timeout policy and a
//! cancelled wait leaves the turn interrupted.
//!
//! Every write here is a constitutive record (record_durability.rs): the
//! approval row, its decision, and the turn's state transitions are the
//! work, so each propagates its storage error with `?` and the turn fails
//! loudly — never a warn-and-continue.

use super::{
    AppState, ApprovalState, ApprovalTimeoutPolicy, CancellationToken, GatewayError,
    NewApprovalRequest, ServerEvent, TurnState, Uuid, mpsc,
};
use swage_protocol::client::question::QuestionSubject;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SandboxDegradationApproval {
    Approved,
    Rejected,
    /// Nobody answered before the question's timer ran out, and its timeout
    /// policy ends the turn as a refusal would — but nobody refused.
    Expired,
    /// The person sent another message before answering; the turn ends cleanly
    /// without running unsandboxed and without interrupting as a timeout.
    Superseded,
    Interrupted,
    Shutdown,
    Cancelled,
}

pub(super) struct SandboxDegradationApprovalRequest<'a> {
    pub(super) config: &'a swage_config::ResolvedConfig,
    pub(super) ws_tx: &'a mpsc::UnboundedSender<ServerEvent>,
    pub(super) session_id: Uuid,
    pub(super) turn_id: Uuid,
    pub(super) agent_id: &'a str,
    pub(super) prompt: String,
    pub(super) context: serde_json::Value,
    pub(super) cancel_token: &'a CancellationToken,
    /// The limits the turn's work came with, where another run handed it on.
    pub(super) handed_on: Option<&'a super::HandedOn>,
}

pub(super) async fn request_sandbox_degradation_approval(
    state: &AppState,
    request: SandboxDegradationApprovalRequest<'_>,
) -> Result<SandboxDegradationApproval, GatewayError> {
    let SandboxDegradationApprovalRequest {
        config,
        ws_tx,
        session_id,
        turn_id,
        agent_id,
        prompt,
        context,
        cancel_token,
        handed_on,
    } = request;
    let subject = QuestionSubject::Unsandboxed;
    // A question with no timer waits until it is answered or the turn is
    // stopped. A timer too long to end on a date is no timer.
    let timer = swage_config::QuestionTimers::timer_for(&config.runtime.hitl, subject.kind())
        .and_then(|timer| {
            let deadline = chrono::Utc::now()
                .checked_add_signed(chrono::Duration::from_std(timer.after).ok()?)?;
            Some((timer, deadline))
        });
    let timeout_at = timer.as_ref().map(|(_, deadline)| *deadline);
    let timeout_policy = timer
        .as_ref()
        .map(|(timer, _)| timer.policy.clone())
        .unwrap_or_default();

    // The person has already chosen this for the session: the question is
    // not put again.
    if crate::question::SessionAnswers::load(state, session_id)
        .await
        .within(handed_on)
        .cover(&subject)
    {
        return Ok(SandboxDegradationApproval::Approved);
    }
    let offered =
        subject.offered_scopes(&crate::question::question_place(state, session_id).await?);
    // Registered, and the turn put to waiting, before the question is stored:
    // whoever reads it may answer at once, and an answer that finds nobody
    // waiting expires it.
    let approval_id = Uuid::new_v4();
    let (decision_tx, decision_rx) = tokio::sync::oneshot::channel();
    let _registration = super::dispatcher::build_approval_registrar(
        state.approval_channels.clone(),
    )(approval_id, decision_tx);
    state
        .storage
        .update_turn_state(turn_id, TurnState::AwaitingApproval)
        .await?;
    let approval = state
        .storage
        .create_approval_as(
            approval_id,
            NewApprovalRequest {
                alternatives: Vec::new(),
                owner: swage_protocol::client::question::QuestionOwner::Turn(turn_id),
                agent_id: agent_id.to_owned(),
                subject: subject.clone(),
                offered: offered.clone(),
                tool_name: None,
                tool_arguments: None,
                hook_name: Some("sandbox_degradation".to_string()),
                prompt: prompt.clone(),
                context: Some(context.clone()),
                timeout_at,
                timeout_policy: timeout_policy.clone(),
                place: None,
            },
        )
        .await?;

    let _ = ws_tx.send(ServerEvent::ApprovalRequired {
        approval_id: approval.id,
        owner: swage_protocol::client::question::QuestionOwner::Turn(turn_id),
        agent_id: agent_id.to_owned(),
        subject,
        alternatives: approval.alternatives.clone(),
        offered,
        tool_name: None,
        tool_arguments: None,
        prompt,
        context: Some(context),
        timeout_at: timeout_at.map(|at| at.to_rfc3339()),
        timeout_policy: timeout_policy.to_string(),
    });
    crate::service::announce_session_updated(&state.broadcast, session_id);
    crate::question::chats::tell_of(state, approval.id);

    enum ApprovalWait {
        Decision(swage_agent::ApprovalDecision),
        LetGo,
        Timeout,
        Cancelled,
    }

    let wait_result = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => ApprovalWait::Cancelled,
        decision = decision_rx => match decision {
            Ok(decision) => ApprovalWait::Decision(decision),
            Err(_) => ApprovalWait::LetGo,
        },
        _ = async {
            match &timer {
                Some((timer, _)) => tokio::time::sleep(timer.after).await,
                None => std::future::pending().await,
            }
        } => ApprovalWait::Timeout,
    };

    let superseded = matches!(wait_result, ApprovalWait::LetGo | ApprovalWait::Timeout)
        && state
            .storage
            .get_approval(approval.id)
            .await?
            .is_some_and(|record| {
                record.state == ApprovalState::Expired
                    && record.decision_reason.as_deref()
                        == Some(swage_agent::approval::SUPERSEDED_BY_MESSAGE)
            });
    let outcome = if superseded {
        SandboxDegradationApproval::Superseded
    } else {
        match wait_result {
            ApprovalWait::Decision(decision) if decision.is_approved() => {
                state
                    .storage
                    .update_approval_state(
                        approval.id,
                        ApprovalState::Approved,
                        decision.reason.as_deref(),
                    )
                    .await?;
                let _ = ws_tx.send(ServerEvent::ApprovalConfirmed {
                    approval_id: approval.id,
                    decision: "approved".to_string(),
                    reason: decision.reason,
                });
                crate::service::announce_session_updated(&state.broadcast, session_id);
                SandboxDegradationApproval::Approved
            }
            ApprovalWait::Decision(decision) => {
                state
                    .storage
                    .update_approval_state(
                        approval.id,
                        ApprovalState::Rejected,
                        decision.reason.as_deref(),
                    )
                    .await?;
                let _ = ws_tx.send(ServerEvent::ApprovalConfirmed {
                    approval_id: approval.id,
                    decision: "rejected".to_string(),
                    reason: decision.reason,
                });
                crate::service::announce_session_updated(&state.broadcast, session_id);
                SandboxDegradationApproval::Rejected
            }
            ApprovalWait::Timeout | ApprovalWait::LetGo => {
                state
                    .storage
                    .update_approval_state(
                        approval.id,
                        ApprovalState::Expired,
                        Some("approval timed out"),
                    )
                    .await?;
                let _ = ws_tx.send(ServerEvent::ApprovalExpired {
                    approval_id: approval.id,
                    timeout_policy: timeout_policy.to_string(),
                });
                crate::service::announce_session_updated(&state.broadcast, session_id);
                match timeout_policy {
                    ApprovalTimeoutPolicy::Reject => SandboxDegradationApproval::Expired,
                    ApprovalTimeoutPolicy::Interrupt => SandboxDegradationApproval::Interrupted,
                }
            }
            ApprovalWait::Cancelled => {
                let stopped = state
                    .turn_ownership
                    .session(session_id)
                    .stop_reason(turn_id)
                    .await;
                let shutting_down = stopped.is_none()
                    && state
                        .turn_shutdown_started
                        .load(std::sync::atomic::Ordering::Acquire);
                let (outcome, reason) = if shutting_down {
                    (
                        SandboxDegradationApproval::Shutdown,
                        crate::shutdown::TURN_SHUTDOWN_REASON.into(),
                    )
                } else {
                    (
                        SandboxDegradationApproval::Cancelled,
                        stopped.unwrap_or("turn cancelled".into()),
                    )
                };
                state
                    .storage
                    .update_approval_state(approval.id, ApprovalState::Expired, Some(&reason))
                    .await?;
                outcome
            }
        }
    };

    if !matches!(
        outcome,
        SandboxDegradationApproval::Interrupted
            | SandboxDegradationApproval::Shutdown
            | SandboxDegradationApproval::Cancelled
    ) {
        state
            .storage
            .update_turn_state(turn_id, TurnState::Processing)
            .await?;
    }
    Ok(outcome)
}

#[cfg(test)]
mod degradation_approval_tests;
