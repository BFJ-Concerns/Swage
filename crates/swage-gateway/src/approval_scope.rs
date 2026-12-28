use swage_agent::approval::ApprovalDecisionValue;
use swage_protocol::client::question::{AnswerScope, QuestionOwner, QuestionSubject};
use swage_storage::model::ApprovalRequest;

use crate::{browser::person::Ending, error::ApiError, state::AppState};

/// Validate and claim a waiting call in one map operation. A claimed slot
/// remains present until the agent finishes its gate, so a competing decision
/// cannot mistake an in-flight decision for an abandoned gate.
async fn claim_approval_waiter(
    state: &AppState,
    approval: &ApprovalRequest,
    waiting_turn: Option<uuid::Uuid>,
) -> Result<tokio::sync::oneshot::Sender<swage_agent::ApprovalDecision>, ApiError> {
    use swage_storage::TurnState;
    let turn = match waiting_turn {
        Some(id) => state
            .storage
            .get_turn(id)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?,
        None => None,
    };
    let owner_waiting = waiting_turn.is_none()
        || turn
            .as_ref()
            .is_some_and(|turn| turn.state == TurnState::AwaitingApproval);
    let abandoned_waiter = {
        let mut channels = state
            .approval_channels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let slot = channels.get_mut(&approval.id);
        if slot.as_ref().is_some_and(|slot| slot.sender.is_none()) {
            return Err(ApiError::conflict(
                "approval request is already decided".to_string(),
            ));
        }
        let has_waiter = slot.as_ref().is_some_and(|slot| {
            slot.sender
                .as_ref()
                .is_some_and(|sender| !sender.is_closed())
        });
        if approval
            .timeout_at
            .is_none_or(|deadline| deadline > chrono::Utc::now())
            && has_waiter
            && owner_waiting
        {
            return Ok(slot
                .and_then(|slot| slot.sender.take())
                .expect("live waiter"));
        }
        // Keep the sender alive until expiry and turn settlement finish.
        channels.remove(&approval.id)
    };
    let live = abandoned_waiter.as_ref().is_some_and(|slot| {
        slot.sender
            .as_ref()
            .is_some_and(|sender| !sender.is_closed())
    });
    // A live gate owns timeout policy and turn continuation. Dropping its
    // sender wakes it only after the expiry row is durable.
    expire_approval(state, approval, if live { None } else { turn }).await?;
    drop(abandoned_waiter);
    Err(ApiError::conflict(if timed_out(approval) {
        "approval request expired; retry the operation".to_string()
    } else {
        "nothing is waiting for an answer to this question any more".to_string()
    }))
}

/// Whether the question's timer has run out. A question with no timer
/// never times out; one settled as expired without that was abandoned —
/// its turn ended, or the gateway restarted, while it was open.
fn timed_out(approval: &ApprovalRequest) -> bool {
    approval
        .timeout_at
        .is_some_and(|deadline| deadline <= chrono::Utc::now())
}

/// Put a claimed waiter back in its slot, so a later decision can claim it.
fn restore_approval_waiter(
    state: &AppState,
    approval: &ApprovalRequest,
    sender: tokio::sync::oneshot::Sender<swage_agent::ApprovalDecision>,
) {
    if let Some(slot) = state
        .approval_channels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(&approval.id)
    {
        slot.sender = Some(sender);
    }
}

/// Said to whoever answers yes to a question that only handing the page back
/// answers.
const HAND_THE_PAGE_BACK: &str = "Opening the page and handing it back is what answers this. Open \
     the page, take the step there, then hand it back to the agent.";

/// Settle the question in which an agent asked the person to use its page, by
/// what became of the page.
pub(crate) async fn end_sign_in(
    state: &AppState,
    question: &ApprovalRequest,
    ending: Ending,
) -> Result<(), ApiError> {
    let decision = match ending {
        // The person finished even where the page stopped answering.
        Ending::HandedBack | Ending::NotReturned => ApprovalDecisionValue::Approved,
        Ending::Finished | Ending::NotFinished => ApprovalDecisionValue::Rejected,
        // Leaving a page alone is no answer.
        Ending::LeftUnused => {
            return leave_unanswered(state, question, "the page was closed after going unused")
                .await;
        }
    };
    let decision = swage_agent::ApprovalDecision {
        decision,
        scope: AnswerScope::Once,
        reason: (ending == Ending::NotReturned)
            .then(|| "The person finished, but the page stopped answering and closed.".into()),
    };
    settle(state, question, decision, &[]).await
}

/// End a sign-in question without attributing an answer to the person.
pub(crate) async fn leave_unanswered(
    state: &AppState,
    question: &ApprovalRequest,
    reason: &str,
) -> Result<(), ApiError> {
    let waiting_turn = match question.owner {
        QuestionOwner::Turn(turn) => Some(turn),
        QuestionOwner::ReplyAction(_) => None,
        QuestionOwner::Session(_) => {
            return Err(ApiError::conflict(
                "no call is waiting for this page".into(),
            ));
        }
    };
    let waiter = claim_approval_waiter(state, question, waiting_turn).await?;
    let expired = state
        .storage
        .update_approval_state(
            question.id,
            swage_storage::ApprovalState::Expired,
            Some(reason),
        )
        .await;
    if let Err(error) = expired {
        restore_approval_waiter(state, question, waiter);
        return Err(ApiError::internal(error.to_string()));
    }
    // The caller takes a waiter dropped unanswered for one whose time ran out.
    drop(waiter);
    Ok(())
}

/// Answer a question as the person, or an agent in their place, decides.
/// No yes answers one that asks the person to use an agent's page: that they
/// have done so is told by their handing it back ([`end_sign_in`]).
pub(crate) async fn decide_approval(
    state: &AppState,
    approval: &ApprovalRequest,
    decision: swage_agent::ApprovalDecision,
    leaves_out: &[uuid::Uuid],
) -> Result<(), ApiError> {
    if decision.is_approved() && matches!(approval.subject, QuestionSubject::SignIn { .. }) {
        return Err(ApiError::validation(HAND_THE_PAGE_BACK.into()));
    }
    settle(state, approval, decision, leaves_out).await
}

/// Storage settlement owns the decision. Delivery and retained scope follow
/// only a successful pending-to-decided write, on both client routes.
///
/// `leaves_out` is the work an allowing answer does not apply to where it
/// is remembered: empty for the person's own answer, and the answering
/// agent's lineage where an agent answers in their place
/// ([`crate::stand_in::work_left_out`]).
async fn settle(
    state: &AppState,
    approval: &ApprovalRequest,
    decision: swage_agent::ApprovalDecision,
    leaves_out: &[uuid::Uuid],
) -> Result<(), ApiError> {
    use swage_storage::ApprovalState;

    if approval.state != ApprovalState::Pending {
        return Err(ApiError::conflict(format!(
            "approval request is {}; retry the operation",
            approval.state
        )));
    }
    let offers_scope = !decision.is_approved() || approval.offered.contains(&decision.scope);
    let refused_scope = || {
        ApiError::validation("this question does not offer an answer with that scope".to_string())
    };
    let waiting_turn = match approval.owner {
        QuestionOwner::Turn(id) => Some(id),
        QuestionOwner::ReplyAction(_) => None,
        // A session's question has no live waiter: the answer itself makes
        // the change it asked about, or records its refusal.
        QuestionOwner::Session(_) => {
            return crate::permission_preset::decide(state, approval, decision, leaves_out).await;
        }
    };
    // The waiter is claimed first, so that an answer to a question whose
    // time has run out expires it whatever the answer's scope.
    let sender = claim_approval_waiter(state, approval, waiting_turn).await?;
    // An allowing answer is given with one of the scopes the question was
    // raised with. Any other is refused before the decision settles, with
    // the waiter put back, so the question stays open for an answer it does
    // offer.
    if !offers_scope {
        restore_approval_waiter(state, approval, sender);
        return Err(refused_scope());
    }
    // Count at the answer, before writing anything. The same count travels
    // with the waiting call and guards any longer-lived grant.
    let login = if decision.is_approved() {
        match login_at_answer(state, &approval.subject).await {
            Ok(login) => login,
            Err(error) => {
                restore_approval_waiter(state, approval, sender);
                return Err(error);
            }
        }
    } else {
        None
    };
    let outcome = match decision.decision {
        ApprovalDecisionValue::Approved => ApprovalState::Approved,
        ApprovalDecisionValue::Rejected => ApprovalState::Rejected,
    };
    // An answer that cannot be kept still settles the question it was given
    // to, for the one call that waits.
    let (keep, unkept) = if decision.is_approved() {
        match crate::question::answer_to_keep(state, approval, decision.scope, leaves_out).await {
            Ok(keep) => (keep, None),
            Err(error) => (None, Some(error)),
        }
    } else {
        (None, None)
    };
    let keeping = keep.is_some();
    // The answer and the scope it was given with are one write, so that a
    // gateway stopping here never leaves a yes with its scope forgotten.
    let written = match keep {
        Some(answer) => {
            state
                .storage
                .approve_and_remember(approval.id, decision.reason.as_deref(), answer, login)
                .await
        }
        None => state
            .storage
            .update_approval_state(approval.id, outcome, decision.reason.as_deref())
            .await
            .map(|settled| settled.then_some(false)),
    };
    let settled = match written {
        Ok(settled) => settled,
        Err(error) => {
            // Keep the receiver open after a failed write. A competing client
            // still sees a claimed slot until the sender is restored.
            restore_approval_waiter(state, approval, sender);
            return Err(ApiError::internal(error.to_string()));
        }
    };
    let Some(kept) = settled else {
        let current = state
            .storage
            .get_approval(approval.id)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?
            .ok_or_else(|| ApiError::not_found("approval", approval.id))?;
        return Err(ApiError::conflict(format!(
            "approval request is {}; retry the operation",
            current.state
        )));
    };
    if let Some((_, marks)) = login
        && let Some(waiter) = state
            .approval_channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&approval.id)
    {
        let _ = waiter.login_marks.set(marks);
    }
    // A remembered location is a grant the turn's sandbox is derived from.
    // The sandbox hears of it before the gate does, so that the call it
    // allows already runs under it.
    if kept {
        state.sandbox_grants.changed();
    }
    sender.send(decision).map_err(|_| {
        ApiError::conflict("approval request expired; retry the operation".to_string())
    })?;
    if let Some(error) = unkept {
        return Err(error);
    }
    if keeping && !kept {
        return Err(ApiError::conflict(
            "The login changed. The answer was not kept.".into(),
        ));
    }
    Ok(())
}

async fn login_at_answer(
    state: &AppState,
    subject: &swage_protocol::client::question::QuestionSubject,
) -> Result<Option<(uuid::Uuid, u32)>, ApiError> {
    use swage_protocol::client::question::QuestionSubject;
    use swage_protocol::client::resource::ResourceItem;

    let id = match subject {
        QuestionSubject::Secret { secret_id, .. } => *secret_id,
        QuestionSubject::Resource { resource } => match resource.item {
            ResourceItem::Login { id: Some(id), .. } => id,
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    let record = state
        .storage
        .get_secret(id)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .ok_or_else(|| ApiError::not_found("login", id))?;
    Ok(Some((id, record.times_marked)))
}

/// Unactionable gates may expire only a pending row.
pub(crate) async fn expire_approval(
    state: &AppState,
    approval: &ApprovalRequest,
    turn: Option<swage_storage::Turn>,
) -> Result<(), ApiError> {
    use swage_storage::{ApprovalState, TurnState};
    let (reason, tool_call_ending) = if timed_out(approval) {
        (
            "approval timed out",
            "Tool call expired: approval timed out; retry the operation",
        )
    } else {
        (
            "nothing was waiting for this answer any more",
            "Tool call expired: nothing was waiting for its approval any more; retry the operation",
        )
    };
    let expired = state
        .storage
        .update_approval_state(approval.id, ApprovalState::Expired, Some(reason))
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
    if !expired {
        let current = state
            .storage
            .get_approval(approval.id)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?
            .ok_or_else(|| ApiError::not_found("approval", approval.id))?;
        return Err(ApiError::conflict(format!(
            "approval request is {}; retry the operation",
            current.state
        )));
    }
    if let Some(turn) = turn
        && turn.state == TurnState::AwaitingApproval
    {
        state
            .storage
            .settle_started_tool_calls(turn.id, tool_call_ending, "expired")
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?;
        state
            .storage
            .end_turn_with_reason(turn.id, TurnState::Interrupted, reason)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?;
        if state
            .storage
            .get(turn.thread_id)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?
            .is_some_and(|thread| thread.state != swage_storage::ThreadState::Idle)
        {
            state
                .storage
                .update_state(turn.thread_id, swage_storage::ThreadState::Idle)
                .await
                .map_err(|error| ApiError::internal(error.to_string()))?;
        }
    }
    Ok(())
}
