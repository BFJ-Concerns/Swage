//! Memory (`/api/memory`): the pages of a scope, one page whole, and the
//! instruction route that changes memory through its curator.

use axum::extract::{Query, State};
use swage_protocol::client::memory::{MemoryPageQuery, MemoryScopeQuery};
use uuid::Uuid;

use crate::{
    error::{ApiError, Json},
    state::AppState,
};

fn memory_scope_selector(
    topic_id: Option<Uuid>,
) -> swage_protocol::client::memory::MemoryScopeSelector {
    match topic_id {
        Some(topic_id) => swage_protocol::client::memory::MemoryScopeSelector::Topic { topic_id },
        None => swage_protocol::client::memory::MemoryScopeSelector::General,
    }
}

/// `GET /api/memory/pages?topic_id=` — every page of one scope, as the
/// index lists them.
pub async fn list_memory_pages(
    State(state): State<AppState>,
    Query(query): Query<MemoryScopeQuery>,
) -> Result<Json<swage_protocol::client::memory::MemoryPageListResponse>, ApiError> {
    let scope = memory_scope_selector(query.topic_id);
    let (_, location) = crate::memory_curation::topic_for_scope(&state, &scope).await?;
    let memory_scope = if location.is_general() {
        crate::memory::MemoryScope::General
    } else {
        crate::memory::MemoryScope::Topic
    };
    let pages = crate::memory::list_entries(&state.config_root, &location, memory_scope)
        .await
        .map_err(|error| ApiError::internal(format!("memory could not be listed: {error}")))?
        .into_iter()
        .map(|line| swage_protocol::client::memory::MemoryPageSummary {
            reference: line.reference.to_string(),
            summary: line.summary,
        })
        .collect();
    Ok(Json(
        swage_protocol::client::memory::MemoryPageListResponse { scope, pages },
    ))
}

/// `GET /api/memory/page?reference=&topic_id=` — one page, whole.
pub async fn get_memory_page(
    State(state): State<AppState>,
    Query(query): Query<MemoryPageQuery>,
) -> Result<Json<swage_protocol::client::memory::MemoryPageResponse>, ApiError> {
    let scope = memory_scope_selector(query.topic_id);
    let (_, location) = crate::memory_curation::topic_for_scope(&state, &scope).await?;
    let reference = crate::memory::MemoryReference::parse(&query.reference)
        .map_err(|error| ApiError::validation(error.to_string()))?;
    let entry_location = crate::memory::scope_location_for(&reference, &location)
        .map_err(|error| ApiError::validation(error.to_string()))?;
    let entry = crate::memory::read_entry(&state.config_root, &entry_location, &reference)
        .await
        .map_err(|error| ApiError::internal(format!("memory could not be read: {error}")))?
        .ok_or_else(|| ApiError::not_found_str("memory page", &reference.to_string()))?;
    Ok(Json(swage_protocol::client::memory::MemoryPageResponse {
        reference: reference.to_string(),
        summary: entry.summary,
        body: entry.body,
    }))
}

/// `POST /api/memory/instructions` — change memory by instructing the
/// curator; the response shows every page it changed, whole.
pub async fn apply_memory_instruction(
    State(state): State<AppState>,
    Json(request): Json<swage_protocol::client::memory::MemoryInstructionRequest>,
) -> Result<Json<swage_protocol::client::memory::MemoryInstructionResponse>, ApiError> {
    let (topic_id, location) =
        crate::memory_curation::topic_for_scope(&state, &request.scope).await?;
    let plan = crate::turn_graph::steps::StepFailurePlan::validate(
        state.turn_graph.served(Some(topic_id)).await,
        request.on_step_failure,
    )
    .map_err(ApiError::validation)?;
    let pass = crate::memory_curation::apply_instruction_with_plan(
        &state,
        topic_id,
        &request.instruction,
        plan,
    )
    .await?;
    let turn = state
        .storage
        .get_turn(pass.turn_id)
        .await
        .map_err(swage_core::GatewayError::from)?
        .ok_or_else(|| ApiError::internal("the curator's turn is missing".into()))?;
    let mut pages_changed = Vec::with_capacity(pass.entries_written.len());
    for reference in &pass.entries_written {
        let entry_location = crate::memory::scope_location_for(reference, &location)
            .map_err(|error| ApiError::validation(error.to_string()))?;
        if let Some(entry) =
            crate::memory::read_entry(&state.config_root, &entry_location, reference)
                .await
                .map_err(|error| ApiError::internal(format!("memory could not be read: {error}")))?
        {
            pages_changed.push(swage_protocol::client::memory::MemoryPageResponse {
                reference: reference.to_string(),
                summary: entry.summary,
                body: entry.body,
            });
        }
    }
    Ok(Json(
        swage_protocol::client::memory::MemoryInstructionResponse {
            reply: pass.reply,
            step_failure_notices: turn.step_failure_notices,
            pages_changed,
            curator_session_id: pass.curator_session_id,
            turn_id: pass.turn_id,
        },
    ))
}
