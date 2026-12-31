//! Questions about the work have their own endpoint. A response here is
//! never parsed as an approval, even when its entire text is "allow".

use axum::extract::{Query, State};
use swage_core::GatewayError;
use swage_protocol::client::agent_question::{
    AgentQuestion, AgentQuestions, AgentQuestionsQuery, RespondToQuestion,
};
use swage_storage::agent_questions::{Change, Refused, Scope};
use uuid::Uuid;

use crate::{
    config_change::RouteCaller,
    error::{ApiError, Json, Path},
    state::AppState,
};

pub async fn list(
    State(state): State<AppState>,
    Query(query): Query<AgentQuestionsQuery>,
) -> Result<Json<AgentQuestions>, ApiError> {
    let rows = state
        .storage
        .agent_questions(query.thread_id.map_or(Scope::Open, Scope::Thread))
        .await
        .map_err(GatewayError::from)?;
    Ok(Json(AgentQuestions {
        questions: rows.into_iter().map(|row| row.view).collect(),
    }))
}

pub async fn respond(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
    Json(response): Json<RespondToQuestion>,
) -> Result<Json<AgentQuestion>, ApiError> {
    if caller.agent().is_some() {
        return Err(ApiError::conflict(
            "An agent cannot answer a question that was put to the person: the answer has to \
             be theirs. Nothing was recorded, and the question stays open for them."
                .into(),
        ));
    }
    let known = state
        .storage
        .agent_questions(Scope::One(id))
        .await
        .map_err(GatewayError::from)?;
    if known.is_empty() {
        return Err(ApiError::not_found("question", id));
    }
    let row = state
        .storage
        .change_agent_questions(Change::Respond {
            id,
            response,
            source: None,
        })
        .await
        .map_err(GatewayError::from)?
        .map_err(|why| match why {
            Refused::Closed => {
                ApiError::conflict("This question has closed. You can still send a message.".into())
            }
            Refused::UnknownVersion => {
                ApiError::conflict("This question has changed. Check it before answering.".into())
            }
            Refused::Invalid | Refused::Edit { .. } => {
                ApiError::validation("Choose an answer or write your own.".into())
            }
        })?
        .pop()
        .ok_or_else(|| ApiError::not_found("question", id))?;
    crate::agent_questions::publish(&state, &row).await?;
    Ok(Json(row.view))
}
