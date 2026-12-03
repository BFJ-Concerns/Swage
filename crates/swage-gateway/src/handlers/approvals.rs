//! Approval requests (`/api/approvals`): listing the pending ones and
//! deciding one.

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
};
use uuid::Uuid;

use swage_agent::approval::ApprovalDecisionValue;

use crate::{
    error::{ApiError, Json, Path},
    state::AppState,
};

pub use swage_protocol::hosting::{
    ApprovalDecisionRequest, ApprovalListQuery, ApprovalListResponse, ApprovalSummary,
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

    let approvals = crate::question::with_protected_confirmations(
        &state,
        approvals,
        None,
        query.agent_id.as_deref(),
    )
    .map_err(|error| ApiError::internal(error.to_string()))?;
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

/// The two valid approval outcomes.
///
/// Used for both REST and WebSocket decision paths. Parsed from the request
/// string early so invalid values surface as 422 before any side-effects.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ApprovalOutcome {
    Approved,
    Rejected,
}

impl ApprovalOutcome {
    /// Parse a decision string, returning `None` for unrecognised values.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "approved" => Some(Self::Approved),
            "rejected" => Some(Self::Rejected),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Rejected => "rejected",
        }
    }
}

/// `POST /api/approvals/:id` — decide on a pending approval.
///
/// Routes through the same approval channel mechanism as WebSocket decisions.
/// Returns 200 on success, 404 if the approval doesn't exist, 409 if already decided.
pub async fn decide_approval(
    operator: Option<crate::access_gate::operator::OperatorAuthority>,
    State(state): State<AppState>,
    Path(approval_id): Path<Uuid>,
    Json(req): Json<ApprovalDecisionRequest>,
) -> Result<impl IntoResponse, ApiError> {
    use swage_agent::ApprovalDecision;

    // Validate the decision string early — before any side effects.
    let outcome = match req.decision {
        ApprovalDecisionValue::Approved => ApprovalOutcome::Approved,
        ApprovalDecisionValue::Rejected => ApprovalOutcome::Rejected,
    };

    let approval = crate::question::approval_for_decision(&state, approval_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("approval", approval_id))?;
    let decision = ApprovalDecision {
        decision: req.decision,
        scope: req.scope,
        reason: req.reason.clone(),
    };
    crate::approval_scope::decide_approval(operator.as_ref(), &state, &approval, decision).await?;
    Ok((
        StatusCode::OK,
        Json(serde_json::json!({
            "approval_id": approval_id, "decision": outcome.as_str(),
        })),
    ))
}
