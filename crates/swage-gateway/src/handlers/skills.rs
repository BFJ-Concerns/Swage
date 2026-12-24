//! The skills a topic and agent resolve to (`/api/skills`), and which of
//! them are switched on (`/api/skills/{name}/switch`).

use axum::extract::{Query, State};

use swage_core::GatewayError;
use swage_protocol::client::skill::{
    SkillItem, SkillListQuery, SkillListResponse, SkillSwitchRequest, SkillSwitchResponse,
};

use crate::{
    config_change::RouteCaller,
    error::{ApiError, Json, Path},
    state::AppState,
};

/// `GET /api/skills` — list skills available for a topic/agent combination.
///
/// Resolves skills from the Swage config hierarchy (global → topic → agent),
/// applying override rules when the same skill name appears at multiple levels.
/// Returns 200 with `{ skills: [...] }`, sorted agent-first then alphabetically.
///
/// Returns 404 if `topic_id` does not correspond to a known topic.
/// Returns 400 if `topic_id` is not a valid UUID (axum `Query` extractor
/// enforces this automatically). Without a `topic_id`, lists the general
/// scope's skills, including the global and agent layers. With
/// `every_agent`, the skills only an agent's own directory in the scope
/// holds are listed too, each naming its agents.
///
/// Returns 422 if `agent_id` is not an agent id: it names a directory the
/// skills are read from.
///
/// When the Swage config root directory does not exist (e.g. on a fresh
/// install or in a test environment without `SWAGE_HOME`), returns an empty
/// skills list rather than an error.
pub async fn list_skills(
    State(state): State<AppState>,
    Query(params): Query<SkillListQuery>,
) -> Result<Json<SkillListResponse>, ApiError> {
    use swage_config::HierarchyLevel;

    // A workflow worker with no definition runs under a reserved id, which
    // is no agent's: its conversation lists the scope's skills alone.
    let agent_id = params
        .agent_id
        .as_deref()
        .filter(|agent_id| *agent_id != swage_config::RESERVED_WORKFLOW_AGENT_ID);
    if let Some(agent_id) = agent_id {
        crate::skill::validate_agent_scope_id(agent_id)?;
    }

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

    let skills = crate::skill::discover_every_skill_for_scope(&root, &topic.location(), agent_id);
    let agents_own = if params.every_agent {
        crate::skill::skills_only_agents_hold(&root, &topic.location(), &skills)
    } else {
        Vec::new()
    };
    let switches = state.skill_switches.current();

    let mut skill_items: Vec<SkillItem> = skills
        .into_iter()
        .map(|skill| (skill, Vec::new()))
        .chain(agents_own)
        .map(|(s, agents)| {
            let switched_on = switches.is_on(&s);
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
                switched_on,
                agents,
            }
        })
        .collect();
    // An agent's own come first, and a stable sort keeps the rest in order.
    skill_items.sort_by_key(|skill| !skill.always_active);

    Ok(Json(SkillListResponse {
        skills: skill_items,
    }))
}

/// `PUT /api/skills/{name}/switch` — switch a skill on or off for the
/// install. The name is one a topic, an agent or the general scope
/// resolves a skill to; any other is not found.
pub async fn switch_skill(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(name): Path<String>,
    Json(request): Json<SkillSwitchRequest>,
) -> Result<Json<SkillSwitchResponse>, ApiError> {
    let skill = crate::skill::find_skill_by_name(&state, &name)
        .await
        .map_err(|error| ApiError::from(GatewayError::Storage(error)))?
        .ok_or_else(|| ApiError::not_found_str("skill", &name))?;
    state
        .skill_switches
        .set(&skill, request.switched_on, caller.config_change())
        .await?;
    Ok(Json(SkillSwitchResponse {
        name: skill.name,
        switched_on: request.switched_on,
    }))
}
