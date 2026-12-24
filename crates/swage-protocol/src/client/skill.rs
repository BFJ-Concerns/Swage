//! Effective skill catalogue exposed to Swage clients.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct SkillItem {
    /// Stable synthetic identifier for a shipped skill in this topic.
    pub id: Option<Uuid>,
    pub name: String,
    pub display_name: Option<String>,
    pub description: String,
    /// Resolved hierarchy level: `agent`, `topic`, or `global`.
    pub level: String,
    pub tools: Vec<String>,
    pub always_active: bool,
    /// True when the definition is compiled into Swage rather than authored.
    pub shipped: bool,
    /// Whether the skill is switched on for the install. A skill switched
    /// off is listed here and nowhere else: no turn is offered it, and it
    /// has no slash command.
    pub switched_on: bool,
    /// The agents whose own directories hold the skill, where nothing
    /// else in the scope does: it is offered to them alone. Empty for any
    /// other skill.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub agents: Vec<String>,
}

/// Which scope's skills to list.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct SkillListQuery {
    /// The topic whose hierarchy to resolve skills against; absent resolves
    /// the general scope.
    pub topic_id: Option<Uuid>,
    /// An agent whose own skills to include, from its directory's `skills/`.
    pub agent_id: Option<String>,
    /// Include as well each skill that only an agent's own directory in the
    /// scope holds, naming those agents in its `agents`.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub every_agent: bool,
}

/// Switch a skill on or off for the install.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct SkillSwitchRequest {
    /// True switches the skill on, false off.
    pub switched_on: bool,
}

/// A skill's switch as it now stands.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
pub struct SkillSwitchResponse {
    pub name: String,
    pub switched_on: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct SkillListResponse {
    pub skills: Vec<SkillItem>,
}
