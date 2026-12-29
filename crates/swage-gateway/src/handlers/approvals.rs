//! Approval requests (`/api/approvals`): listing the pending ones and
//! deciding one.

use axum::extract::{Query, State};
use uuid::Uuid;

use swage_agent::approval::ApprovalDecisionValue;
use swage_protocol::client::question::QuestionSubject;
use swage_storage::model::ApprovalRequest;

use crate::{
    config_change::RouteCaller,
    error::{ApiError, Json, Path},
    stand_in,
    state::AppState,
};

pub use swage_protocol::hosting::{
    ApprovalDecisionRequest, ApprovalDecisionResponse, ApprovalListQuery, ApprovalListResponse,
    ApprovalSummary,
};

/// `GET /api/approvals` — list the questions that wait for an answer, or, for
/// `refused_in` and `refused_to_schedules`, the settled ones of a session or
/// of every schedule that can still be allowed.
///
/// Optionally filtered by agent_id.
pub async fn list_approvals(
    State(state): State<AppState>,
    Query(query): Query<ApprovalListQuery>,
) -> Result<Json<ApprovalListResponse>, ApiError> {
    let storage = |error: swage_core::StorageError| ApiError::internal(error.to_string());
    let approvals = if let Some(session_id) = query.refused_in {
        let mut refused = state
            .storage
            .list_session_approvals(session_id)
            .await
            .map_err(storage)?;
        refused.retain(|question| {
            query
                .agent_id
                .as_ref()
                .is_none_or(|agent_id| question.agent_id == *agent_id)
                && crate::question::waiting::allowable_after_all(question)
        });
        refused
    } else if query.refused_to_schedules == Some(true) {
        crate::question::for_schedule::refused(&state)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?
    } else {
        let pending = match query.agent_id {
            Some(ref agent_id) => state.storage.list_pending_by_agent(agent_id).await,
            None => state.storage.list_all_pending().await,
        }
        .map_err(storage)?;
        crate::question::deadline::pending_questions(&state, pending).await?
    };

    let summaries = approvals.into_iter().map(summary).collect();

    Ok(Json(ApprovalListResponse {
        approvals: summaries,
    }))
}

/// A stored question as the lists of questions give it.
pub(crate) fn summary(question: ApprovalRequest) -> ApprovalSummary {
    let tool_call_id = question.tool_call_id().map(str::to_owned);
    let place = question.place.as_ref();
    ApprovalSummary {
        id: question.id,
        asked_in_turn: question
            .owner
            .turn_id()
            .or_else(|| place.and_then(|place| place.turn_id)),
        tool_call_id,
        schedule_id: place.and_then(|place| place.schedule_id),
        owner: question.owner,
        conversation_id: question.session_id,
        agent_id: question.agent_id,
        subject: question.subject,
        offered: question.offered,
        tool_name: question.tool_name,
        tool_arguments: question.tool_arguments,
        prompt: question.prompt,
        timeout_at: question.timeout_at.map(|at| at.to_rfc3339()),
    }
}

/// What an agent is told when it tries to allow a waiting question, matched to
/// how the person actually answers that kind of question.
fn only_the_person_allows(subject: &QuestionSubject) -> &'static str {
    match subject {
        QuestionSubject::SignIn { .. } => {
            "Only the person can take this step themselves, and nothing has changed. Tell them \
             what it asks, and to open the page from the question in the conversation that asked \
             or in Activity in Swage, or say \"not now\" — saying \"allow\" changes nothing."
        }
        QuestionSubject::Unrestricted => {
            "Only the person can confirm switching to No limits, and nothing has changed. Tell \
             them to confirm it in that conversation's Permissions control in Swage — this one \
             cannot be answered in words."
        }
        QuestionSubject::KeepChange { .. } => {
            "Only the person can choose to keep this change, and it has not been settled. Tell \
             them what it asks, and that they answer with its buttons in Swage, or with \"keep \
             it\" or \"put it back\" as a message of its own in the conversation that asked or \
             in a linked chat that received it."
        }
        QuestionSubject::ToolCall { .. }
        | QuestionSubject::Skill { .. }
        | QuestionSubject::Location { .. }
        | QuestionSubject::Site { .. }
        | QuestionSubject::Secret { .. }
        | QuestionSubject::Resource { .. }
        | QuestionSubject::ScheduleNeeds { .. }
        | QuestionSubject::Unsandboxed => {
            "Only the person can allow this, and it has not been allowed. Tell them what it \
             asks, and that they allow it with its buttons in Swage, or with \"allow\" as a \
             message of its own in the conversation that asked or in a linked chat that \
             received it."
        }
    }
}

/// `POST /api/approvals/:id` — decide on a pending approval.
///
/// Routes through the same approval channel mechanism as WebSocket decisions.
/// Returns 200 on success, 404 if the approval doesn't exist, 409 if already decided.
///
/// A question is Swage's to put and the person's to allow, so an agent that
/// allows one is answered 409, whoever's work asked it. It may refuse one, at
/// the person's word, and that is recorded as its own act.
pub async fn decide_approval(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(approval_id): Path<Uuid>,
    Json(req): Json<ApprovalDecisionRequest>,
) -> Result<Json<ApprovalDecisionResponse>, ApiError> {
    use swage_agent::ApprovalDecision;

    let approval = state
        .storage
        .get_approval(approval_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("approval", approval_id))?;
    let allows = req.decision == ApprovalDecisionValue::Approved;
    if allows && caller.agent().is_some() {
        return Err(ApiError::conflict(
            only_the_person_allows(&approval.subject).into(),
        ));
    }
    let decision = ApprovalDecision {
        decision: req.decision,
        scope: req.scope,
        reason: req.reason.clone(),
    };
    stand_in::to_its_end(async move {
        crate::approval_scope::decide_approval_with_reopen(
            &state,
            &approval,
            decision,
            req.allow_after_all,
        )
        .await?;
        stand_in::record(
            &state,
            &caller,
            stand_in::Act {
                session_id: approval.session_id,
                outlasts_session: false,
                entity_kind: "approval",
                entity_id: approval_id.to_string(),
                action: "answer_pending_question",
                summary: format!(
                    "{} refused a question {} asked",
                    caller.author(),
                    approval.agent_id
                ),
                detail: serde_json::json!({
                    "asking_session_id": approval.session_id,
                    "decision": req.decision,
                    "reason": req.reason,
                }),
            },
        )
        .await?;
        Ok(Json(ApprovalDecisionResponse {
            approval_id,
            decision: req.decision,
        }))
    })
    .await
}
