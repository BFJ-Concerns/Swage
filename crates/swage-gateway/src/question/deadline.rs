//! Project durable session-question deadlines onto the existing approval surface.

use swage_protocol::client::question::{QuestionOwner, QuestionSubject};
use swage_storage::model::{ApprovalRequest, SessionQuestionResult};
use uuid::Uuid;

use crate::{error::ApiError, state::AppState};

/// Which questions to offer on a pending view. Reconnect and recovery use
/// the same deadline as a live timer or an answer. Only session-owned
/// questions survive the loss of a waiter.
pub(crate) async fn pending_questions(
    state: &AppState,
    candidates: Vec<ApprovalRequest>,
) -> Result<Vec<ApprovalRequest>, ApiError> {
    let mut pending = Vec::with_capacity(candidates.len());
    for question in candidates {
        if let QuestionOwner::Session(session_id) = question.owner {
            match refresh(state, session_id, &question)
                .await
                .map_err(|error| ApiError::internal(error.to_string()))?
            {
                SessionQuestionResult::ExpiredNow => {
                    announce_expiry(state, session_id, &question).await;
                    continue;
                }
                SessionQuestionResult::Closed => continue,
                SessionQuestionResult::InTime(()) => {}
            }
        }
        pending.push(question);
    }
    Ok(pending)
}

/// Publish a committed ExpiredNow from a timer, decision or pending view.
pub(crate) async fn announce_expiry(
    state: &AppState,
    session_id: Uuid,
    question: &ApprovalRequest,
) {
    state
        .send_to_session(
            session_id,
            &crate::websocket::ServerEvent::ApprovalExpired {
                approval_id: question.id,
                timeout_policy: question.timeout_policy.to_string(),
            },
        )
        .await;
    crate::service::announce_session_updated(&state.broadcast, session_id);
}

/// Wake a pending question at its persisted deadline. The transaction also
/// checks the deadline when a client reads or answers before this task runs.
pub(crate) fn arm(state: &AppState, question: &ApprovalRequest) {
    let (QuestionOwner::Session(session_id), Some(at)) = (&question.owner, question.timeout_at)
    else {
        return;
    };
    let (state, question, session_id) = (state.clone(), question.clone(), *session_id);
    let mut signals = state.broadcast.subscribe();
    tokio::spawn(async move {
        loop {
            let remaining = (at - chrono::Utc::now()).to_std().unwrap_or_default();
            tokio::select! {
                () = state.shutdown_signal.cancelled() => return,
                () = tokio::time::sleep(remaining) => {}
                signal = signals.recv() => match signal {
                    Ok(crate::websocket::ServerEvent::SessionUpdated { session_id: updated }) if updated == session_id => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    Ok(_) => continue,
                }
            }
            match refresh(&state, session_id, &question).await {
                Ok(SessionQuestionResult::ExpiredNow) => {
                    announce_expiry(&state, session_id, &question).await
                }
                Ok(SessionQuestionResult::Closed) => {}
                Ok(SessionQuestionResult::InTime(())) => continue,
                Err(error) => {
                    tracing::warn!(approval_id = %question.id, %error, "could not settle the question deadline")
                }
            }
            return;
        }
    });
}

async fn refresh(
    state: &AppState,
    session: Uuid,
    question: &ApprovalRequest,
) -> Result<SessionQuestionResult<()>, swage_core::StorageError> {
    if let Some(policy) = &state.operator_policy
        && question.subject == QuestionSubject::Unrestricted
    {
        return Ok(policy.database.refresh(session, question.id)?);
    }
    state
        .storage
        .refresh_session_question(session, question.id)
        .await
}

pub(crate) async fn restore_timers(state: &AppState) -> Result<(), swage_core::StorageError> {
    if let Some(policy) = &state.operator_policy {
        for question in policy.database.pending_issued(None)? {
            super::update_issued_state(
                state,
                question.id,
                swage_storage::ApprovalState::Expired,
                Some("the gateway restarted before the question was answered"),
            )
            .await?;
        }
    }
    for question in super::pending(state, None, None).await? {
        arm(state, &question);
    }
    Ok(())
}
