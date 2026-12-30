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
pub(crate) fn restore_approval_waiter(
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

/// How long an answer waits for whatever has a question in hand to be done
/// with it: another answer being stored, or the turn letting go of it.
const IN_HAND_FOR: std::time::Duration = std::time::Duration::from_secs(2);

/// `approval` as it stands now. A page can have read it before the turn that
/// asked let go of it, and an answer is given to whoever has it now, so one
/// that is changing hands is waited for.
async fn as_it_stands(
    state: &AppState,
    approval: &ApprovalRequest,
) -> Result<ApprovalRequest, ApiError> {
    let give_up = tokio::time::Instant::now() + IN_HAND_FOR;
    loop {
        // Read before the question is, since whoever has it in hand lets go
        // only once the store says what became of it.
        let in_hand = state
            .approval_channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&approval.id)
            .is_some_and(|slot| slot.sender.is_none());
        let now = state
            .storage
            .get_approval(approval.id)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?
            .ok_or_else(|| ApiError::not_found("approval", approval.id))?;
        if !in_hand
            || now.state != swage_storage::ApprovalState::Pending
            || now.owner != approval.owner
            || tokio::time::Instant::now() >= give_up
        {
            return Ok(now);
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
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
        alternative: None,
        decision,
        scope: AnswerScope::Once,
        reason: (ending == Ending::NotReturned)
            .then(|| "The person finished, but the page stopped answering and closed.".into()),
    };
    settle(state, question, decision, false, None).await?;
    Ok(())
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

/// Answer a question as the person decides, or as an agent refuses it.
/// No yes answers one that asks the person to use an agent's page: that they
/// have done so is told by their handing it back ([`end_sign_in`]).
#[cfg(test)]
pub(crate) async fn decide_approval(
    state: &AppState,
    approval: &ApprovalRequest,
    decision: swage_agent::ApprovalDecision,
) -> Result<(), ApiError> {
    decide_approval_with_reopen(state, approval, decision, false).await
}

/// Answer a question, reopening a refused or expired one only when the caller
/// explicitly asks to allow it after all (`allow_after_all`).
pub(crate) async fn decide_approval_with_reopen(
    state: &AppState,
    approval: &ApprovalRequest,
    decision: swage_agent::ApprovalDecision,
    allow_after_all: bool,
) -> Result<(), ApiError> {
    decide_approval_outcome(state, approval, decision, allow_after_all).await?;
    Ok(())
}

/// Like [`decide_approval_with_reopen`], returning for a refused `KeepChange`
/// whether anything actually went back (`Some(true)`) or whether the person's
/// later choice stayed (`Some(false)`).
pub(crate) async fn decide_approval_outcome(
    state: &AppState,
    approval: &ApprovalRequest,
    decision: swage_agent::ApprovalDecision,
    allow_after_all: bool,
) -> Result<Option<bool>, ApiError> {
    decide_approval_outcome_discarding(state, approval, decision, allow_after_all, None).await
}

/// Like [`decide_approval_outcome`], recording the answering chat and consuming its inbox message in the
/// same SQLite transaction as the committed approval decision so a crash can
/// never replay an accepted chat answer.
pub(crate) async fn decide_approval_outcome_discarding(
    state: &AppState,
    approval: &ApprovalRequest,
    decision: swage_agent::ApprovalDecision,
    allow_after_all: bool,
    answer_source: Option<swage_storage::model::ChatAnswerSource>,
) -> Result<Option<bool>, ApiError> {
    if decision.is_approved() && matches!(approval.subject, QuestionSubject::SignIn { .. }) {
        return Err(ApiError::validation(HAND_THE_PAGE_BACK.into()));
    }
    settle(state, approval, decision, allow_after_all, answer_source).await
}

/// Storage settlement owns the decision. Delivery and retained scope follow
/// only a successful pending-to-decided write, on both client routes.
///
/// An allowing answer reaches here only from the person: an agent may refuse
/// a question and never allow one (`crate::handlers::approvals`).
async fn settle(
    state: &AppState,
    approval: &ApprovalRequest,
    decision: swage_agent::ApprovalDecision,
    allow_after_all: bool,
    answer_source: Option<swage_storage::model::ChatAnswerSource>,
) -> Result<Option<bool>, ApiError> {
    use swage_storage::ApprovalState;

    // Allowing after all requires an explicit change-of-mind signal from the
    // caller. A delayed click on an open card that settled meanwhile never
    // counts as allowing after all.
    let approval = &as_it_stands(state, approval).await?;
    if approval.state != ApprovalState::Pending
        && !(allow_after_all
            && decision.is_approved()
            && crate::question::waiting::allowable_after_all(approval))
    {
        return Err(ApiError::conflict(format!(
            "approval request is {}; retry the operation",
            approval.state
        )));
    }
    if approval.state != ApprovalState::Pending {
        return crate::question::waiting::decide_discarding(
            state,
            approval,
            decision,
            allow_after_all,
            answer_source,
        )
        .await;
    }
    let waiting_turn = match approval.owner {
        QuestionOwner::Turn(id) => Some(id),
        QuestionOwner::ReplyAction(_) => None,
        // A session's question has no live waiter: the answer itself makes
        // the change it asked about, or records its refusal.
        QuestionOwner::Session(_)
            if approval.subject
                != swage_protocol::client::question::QuestionSubject::Unrestricted =>
        {
            return crate::question::waiting::decide_discarding(
                state,
                approval,
                decision,
                allow_after_all,
                answer_source,
            )
            .await;
        }
        QuestionOwner::Session(_) => {
            crate::permission_preset::decide(state, approval, decision).await?;
            return Ok(None);
        }
    };
    // The waiter is claimed first, so that an answer to a question whose
    // time has run out expires it whatever the answer's scope.
    let sender = claim_approval_waiter(state, approval, waiting_turn).await?;
    let selected = match crate::question::offered_subject(approval, &decision) {
        Ok(subject) => subject,
        Err(error) => {
            restore_approval_waiter(state, approval, sender);
            return Err(error);
        }
    };
    // Count at the answer, before writing anything. The same count travels
    // with the waiting call and guards any longer-lived grant.
    let login = if decision.is_approved() {
        match crate::question::login_at_answer(state, &approval.subject).await {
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
        match crate::question::answers_to_remember(state, approval, selected, decision.scope).await
        {
            // A turn waits on one thing at a time. Only durable questions
            // can ask for a set of grants together.
            Ok(mut keep) if keep.len() <= 1 => (keep.pop(), None),
            Ok(_) => {
                restore_approval_waiter(state, approval, sender);
                return Err(ApiError::validation(
                    "Only one permission can be granted here.".into(),
                ));
            }
            Err(error) => (None, Some(error)),
        }
    } else {
        (None, None)
    };
    let keeping = keep.is_some();
    let kept_for_siblings = keep.clone();
    // The answer and the scope it was given with are one write, so that a
    // gateway stopping here never leaves a yes with its scope forgotten.
    let written = match keep {
        Some(answer) => {
            state
                .storage
                .approve_and_remember_discarding(
                    approval.id,
                    decision.reason.as_deref(),
                    decision.alternative,
                    answer,
                    login,
                    answer_source.clone(),
                )
                .await
        }
        None => state
            .storage
            .update_approval_state_discarding(
                approval.id,
                outcome,
                decision.reason.as_deref(),
                answer_source.clone(),
            )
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
        // The gateway is stopping, and has left the question open for later.
        if current.state == ApprovalState::Pending && current.owner != approval.owner {
            return crate::question::waiting::decide_discarding(
                state,
                &current,
                decision,
                allow_after_all,
                answer_source,
            )
            .await;
        }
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
    // A yes that could not be kept covers only the waiting call. The
    // turn also caches the delivered answer for its later calls.
    let mut decision = decision;
    if decision.is_approved() && !kept {
        decision.scope = AnswerScope::Once;
        decision.alternative = None;
    }
    sender.send(decision).map_err(|_| {
        ApiError::conflict("approval request expired; retry the operation".to_string())
    })?;
    if kept && let Some(remembered) = kept_for_siblings {
        Box::pin(crate::question::validity::settle_covered_open_questions(
            state,
            Some(approval.id),
            &[remembered],
        ))
        .await;
    }
    if let Some(error) = unkept {
        return Err(error);
    }
    if keeping && !kept {
        return Err(ApiError::conflict(
            "The login changed. The answer was not kept.".into(),
        ));
    }
    Ok(None)
}

/// Settle a live turn or reply-action waiter whose pending question is already
/// covered by a newly remembered answer, waking its waiting work immediately.
pub(crate) async fn settle_covered_waiter(
    state: &AppState,
    approval: &ApprovalRequest,
    scope: AnswerScope,
) -> Result<(), ApiError> {
    let waiting_turn = match approval.owner {
        QuestionOwner::Turn(id) => Some(id),
        QuestionOwner::ReplyAction(_) => None,
        QuestionOwner::Session(_) => return Ok(()),
    };
    let sender = claim_approval_waiter(state, approval, waiting_turn).await?;
    let reason = Some("covered by a remembered answer".to_owned());
    let settled = match state
        .storage
        .update_approval_state(
            approval.id,
            swage_storage::ApprovalState::Approved,
            reason.as_deref(),
        )
        .await
    {
        Ok(settled) => settled,
        Err(error) => {
            restore_approval_waiter(state, approval, sender);
            return Err(ApiError::internal(error.to_string()));
        }
    };
    if !settled {
        return Ok(());
    }
    state.sandbox_grants.changed();
    let decision = swage_agent::ApprovalDecision {
        decision: ApprovalDecisionValue::Approved,
        scope,
        reason,
        alternative: None,
    };
    let _ = sender.send(decision);
    Ok(())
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
