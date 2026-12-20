//! Approval requests (`/api/approvals`): listing the pending ones and
//! deciding one.

use axum::extract::{Query, State};
use uuid::Uuid;

use swage_agent::approval::ApprovalDecisionValue;
use swage_protocol::client::question::AnswerScope;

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

/// `POST /api/approvals/:id` — decide on a pending approval.
///
/// Routes through the same approval channel mechanism as WebSocket decisions.
/// Returns 200 on success, 404 if the approval doesn't exist, 409 if already decided.
///
/// An agent answering in the person's place ([`crate::stand_in`]) is
/// answered 409 for a question its own work raised, and for an allowing
/// answer remembered widely enough to cover its own later questions. Its
/// answer is recorded as its own, and where it is remembered it is kept
/// with the agent's own work left out.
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
    if allows {
        refuse_scope_over_own_work(&state, &caller, &approval, req.scope).await?;
    }
    let decision = ApprovalDecision {
        decision: req.decision,
        scope: req.scope,
        reason: req.reason.clone(),
    };
    crate::approval_scope::decide_approval(&state, &approval, decision, &leaves_out).await?;
    stand_in::record(
        &state,
        &caller,
        stand_in::Act {
            session_id: approval.session_id,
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
                "decision": req.decision,
                "scope": req.scope,
                "reason": req.reason,
            }),
        },
    )
    .await?;
    Ok(Json(ApprovalDecisionResponse {
        approval_id,
        decision: req.decision,
    }))
}

/// Refuse an agent an allowing answer remembered beyond the session that
/// asked, where what it is remembered for takes in the agent's own session:
/// its topic's sessions, or every session. Such an answer would also answer
/// the agent's own later questions.
async fn refuse_scope_over_own_work(
    state: &AppState,
    caller: &RouteCaller,
    approval: &swage_storage::ApprovalRequest,
    scope: AnswerScope,
) -> Result<(), ApiError> {
    let Some(own) = caller.session_id() else {
        return Ok(());
    };
    let covers_own = match scope {
        AnswerScope::Once | AnswerScope::Session => false,
        AnswerScope::Everywhere => true,
        AnswerScope::Topic => {
            let topic_of = async |session_id: Option<Uuid>| -> Result<Option<Uuid>, ApiError> {
                let Some(session_id) = session_id else {
                    return Ok(None);
                };
                Ok(state
                    .storage
                    .get_session(session_id)
                    .await
                    .map_err(|error| ApiError::internal(error.to_string()))?
                    .map(|session| session.topic_id))
            };
            let asked_in = topic_of(approval.session_id).await?;
            asked_in.is_none() || asked_in == topic_of(Some(own)).await?
        }
    };
    if covers_own {
        return Err(stand_in::not_for_own_work());
    }
    Ok(())
}
