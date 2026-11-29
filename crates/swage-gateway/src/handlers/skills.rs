//! The skills a topic and agent resolve to (`/api/skills`).

use axum::extract::{Query, State};
use serde::Deserialize;
use uuid::Uuid;

use swage_core::GatewayError;
use swage_protocol::client::skill::{SkillItem, SkillListResponse};

use crate::{
    error::{ApiError, Json},
    state::AppState,
};

/// Query parameters for `GET /api/skills`.
#[derive(Debug, Deserialize)]
pub struct SkillsQueryParams {
    /// The topic whose hierarchy to resolve skills against; absent resolves
    /// the general scope, which has no topic layer.
    pub topic_id: Option<Uuid>,
    /// Agent ID to include agent-level skills. When provided, the agent's
    /// directory is searched for a `skills/` folder.
    pub agent_id: Option<String>,
}

/// `GET /api/skills` — list skills available for a topic/agent combination.
///
/// Resolves skills from the Swage config hierarchy (global → topic → agent),
/// applying override rules when the same skill name appears at multiple levels.
/// Returns 200 with `{ skills: [...] }`, sorted agent-first then alphabetically.
///
/// Returns 404 if `topic_id` does not correspond to a known topic.
/// Returns 400 if `topic_id` is not a valid UUID (axum `Query` extractor
/// enforces this automatically). Without a `topic_id`, lists the general
/// scope's skills: the global layer and the agent's own.
///
/// When the Swage config root directory does not exist (e.g. on a fresh
/// install or in a test environment without `SWAGE_HOME`), returns an empty
/// skills list rather than an error.
pub async fn list_skills(
    State(state): State<AppState>,
    Query(params): Query<SkillsQueryParams>,
) -> Result<Json<SkillListResponse>, ApiError> {
    use swage_config::HierarchyLevel;

    // Verify the topic exists — return 404 for unknown IDs. No topic means
    // the general scope.
    let topic = match params.topic_id {
        Some(topic_id) => state
            .topic_store
            .get(topic_id)
            .await
            .map_err(|e| ApiError::from(GatewayError::Storage(e)))?
            .ok_or(ApiError::from(GatewayError::TopicNotFound { id: topic_id }))?,
        None => state
            .topic_store
            .general_scope()
            .await
            .map_err(|e| ApiError::from(GatewayError::Storage(e)))?,
    };

    // Skill discovery is best-effort beneath the root retained by this gateway.
    let root = state.config_root.clone();

    let skills = crate::skill::discover_available_for_scope(
        &root,
        &topic.location(),
        params.agent_id.as_deref(),
    );

    let skill_items: Vec<SkillItem> = skills
        .into_iter()
        .map(|s| {
            let always_active = s.level == HierarchyLevel::Agent;
            let level = match s.level {
                HierarchyLevel::Agent => "agent",
                HierarchyLevel::Topic => "topic",
                HierarchyLevel::Global => "global",
            };
            SkillItem {
                id: s.shipped.then(|| {
                    let shipped = crate::shipped_skills::find_by_name(&s.name)
                        .expect("shipped definition has a catalogue entry");
                    crate::shipped_skills::id(topic.id, shipped.name)
                }),
                name: s.name,
                display_name: s.display_name,
                description: s.description,
                level: level.to_string(),
                tools: s.tools,
                always_active,
                shipped: s.shipped,
            }
        })
        .collect();

    Ok(Json(SkillListResponse {
        skills: skill_items,
    }))
}
