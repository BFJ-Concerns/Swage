//! Project durable session-question deadlines onto the existing approval surface.

use swage_protocol::client::question::QuestionOwner;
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
            match settle(state, session_id, &question)
                .await
                .map_err(|error| ApiError::internal(error.to_string()))?
            {
                SessionQuestionResult::ExpiredNow | SessionQuestionResult::Closed => continue,
                SessionQuestionResult::InTime(()) => {}
            }
        }
        pending.push(question);
    }
    Ok(pending)
}

/// Close `question` if its time is up, and finish what follows from that. The
/// caller that finds it so may be a page that is closed meanwhile, so it goes
/// on without one.
async fn settle(
    state: &AppState,
    session_id: Uuid,
    question: &ApprovalRequest,
) -> Result<SessionQuestionResult<()>, swage_core::GatewayError> {
    let (state, question) = (state.clone(), question.clone());
    tokio::spawn(async move {
        let found = state
            .storage
            .refresh_session_question(session_id, question.id)
            .await?;
        if found == SessionQuestionResult::ExpiredNow {
            announce_expiry(&state, session_id, &question).await;
        }
        Ok(found)
    })
    .await
    .map_err(|error| swage_core::GatewayError::RuntimeError(error.to_string()))?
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
    super::waiting::follow_up(state, question.id).await;
}

/// Take `question` off every view: it was closed with no answer because
/// another takes its place.
pub(crate) async fn announce_closed(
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
            match settle(&state, session_id, &question).await {
                Ok(SessionQuestionResult::ExpiredNow | SessionQuestionResult::Closed) => {}
                Ok(SessionQuestionResult::InTime(())) => continue,
                Err(error) => {
                    tracing::warn!(approval_id = %question.id, %error, "could not settle the question deadline")
                }
            }
            return;
        }
    });
}

/// Start the timers of the open questions as the gateway starts, and do what
/// the answers to settled ones still call for, once each change the last
/// gateway left without a question has been undone.
pub(crate) async fn restore_timers(state: &AppState) -> Result<(), swage_core::StorageError> {
    crate::agent_questions::restore(state).await?;
    let due = state.storage.questions_to_follow_up().await?;
    let following = state.clone();
    tokio::spawn(async move {
        for stayed in super::keep_change::undo_what_nobody_can_answer(&following).await {
            tracing::warn!("a change nobody was asked about stays: {stayed}");
        }
        super::validity::reconcile_on_startup(&following).await;
        for question in due {
            super::waiting::follow_up(&following, question.id).await;
        }
    });
    for question in state.storage.list_all_pending().await? {
        arm(state, &question);
    }
    Ok(())
}
