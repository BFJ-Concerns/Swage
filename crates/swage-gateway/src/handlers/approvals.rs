//! Approval requests (`/api/approvals`): listing the pending ones and
//! deciding one.

use axum::extract::{Query, State};
use uuid::Uuid;

use swage_agent::approval::ApprovalDecisionValue;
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

/// `GET /api/approvals` — list pending approval requests.
///
/// Optionally filtered by agent_id. Returns all pending approvals visible
/// to the caller.
pub async fn list_approvals(
    State(state): State<AppState>,
    Query(query): Query<ApprovalListQuery>,
) -> Result<Json<ApprovalListResponse>, ApiError> {
    let approvals = if let Some(ref agent_id) = query.agent_id {
        state.storage.list_pending_by_agent(agent_id).await
    } else {
        state.storage.list_all_pending().await
    }
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let summaries = crate::question::deadline::pending_questions(&state, approvals)
        .await?
        .into_iter()
        .map(summary)
        .collect();

    Ok(Json(ApprovalListResponse {
        approvals: summaries,
    }))
}

/// A stored question as the lists of questions give it.
pub(crate) fn summary(question: ApprovalRequest) -> ApprovalSummary {
    ApprovalSummary {
        id: question.id,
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

/// `POST /api/approvals/:id` — decide on a pending approval.
///
/// Routes through the same approval channel mechanism as WebSocket decisions.
/// Returns 200 on success, 404 if the approval doesn't exist, 409 if already decided.
///
/// An agent answering in the person's place ([`crate::stand_in`]) is
/// answered 409 for a question its own work raised, and for allowing a
/// conversation's switch to unrestricted. Its answer is
/// recorded as its own, and where it is remembered, at any scope the
/// question offers, it is kept with the agent's own work left out, so it
/// never answers the agent's own later questions.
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
    stand_in::refuse_own_work(&state, &caller, approval.session_id).await?;
    let leaves_out = stand_in::work_left_out(&state, &caller).await?;
    let allows = req.decision == ApprovalDecisionValue::Approved;
    crate::permission_preset::refuse_agents_switch(&caller, &approval, allows)?;
    let decision = ApprovalDecision {
        decision: req.decision,
        scope: req.scope,
        reason: req.reason.clone(),
    };
    // An answer remembered beyond the session that asked outlasts it.
    let outlasts = allows
        && matches!(
            req.scope,
            swage_protocol::client::question::AnswerScope::Topic
                | swage_protocol::client::question::AnswerScope::Everywhere
        );
    stand_in::to_its_end(async move {
        crate::approval_scope::decide_approval(&state, &approval, decision, &leaves_out).await?;
        stand_in::record(
            &state,
            &caller,
            stand_in::Act {
                session_id: approval.session_id,
                outlasts_session: outlasts,
                entity_kind: "approval",
                entity_id: approval_id.to_string(),
                action: "answer_pending_question",
                summary: format!(
                    "{} {} a question {} asked",
                    caller.author(),
                    if allows { "allowed" } else { "refused" },
                    approval.agent_id
                ),
                detail: serde_json::json!({
                    "asking_session_id": approval.session_id,
                    "decision": req.decision,
                    "scope": req.scope,
                    "reason": req.reason,
                    "leaves_out": leaves_out,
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
