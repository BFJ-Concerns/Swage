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
            match state
                .storage
                .refresh_session_question(session_id, question.id)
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
