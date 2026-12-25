//! Approval requests (`/api/approvals`): listing the pending ones and
//! deciding one.

use axum::extract::{Query, State};
use uuid::Uuid;

use swage_agent::approval::ApprovalDecisionValue;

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
/// `refused_in`, the settled ones of a session that can still be allowed.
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
    } else {
        let pending = match query.agent_id {
            Some(ref agent_id) => state.storage.list_pending_by_agent(agent_id).await,
            None => state.storage.list_all_pending().await,
        }
        .map_err(storage)?;
        crate::question::deadline::pending_questions(&state, pending).await?
    };

    let summaries = approvals
        .into_iter()
        .map(|a| ApprovalSummary {
            id: a.id,
            owner: a.owner,
            agent_id: a.agent_id,
            subject: a.subject,
            offered: a.offered,
            tool_name: a.tool_name,
            tool_arguments: a.tool_arguments,
            prompt: a.prompt,
            timeout_at: a.timeout_at.map(|at| at.to_rfc3339()),
        })
        .collect();

    Ok(Json(ApprovalListResponse {
        approvals: summaries,
    }))
}

const ONLY_THE_PERSON_ALLOWS: &str = "Only the person can allow this, and it has not been \
     allowed. Tell them what it asks, and that they allow it with its buttons, or with \"allow\" \
     as a message of its own in the conversation that asked.";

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
        return Err(ApiError::conflict(ONLY_THE_PERSON_ALLOWS.into()));
    }
    let decision = ApprovalDecision {
        decision: req.decision,
        scope: req.scope,
        reason: req.reason.clone(),
    };
    stand_in::to_its_end(async move {
        crate::approval_scope::decide_approval(&state, &approval, decision).await?;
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
