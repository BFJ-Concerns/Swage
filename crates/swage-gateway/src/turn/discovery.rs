//! One choice for ordinary and delegated turns. Select alongside the
//! opening policy. InFull keeps the existing path. For Discover, register
//! search and description as ordinary tools and install the call route
//! before deriving the nested registries. Build the catalogue after binding
//! scoped tools and before orientation and opening::settle.
//!
//! Search and description rebuild the view at the call, so a cached opening
//! never grants access to a description. Loading instructions remains a call
//! of skill_activate.
//!
//! Only the bounded listing belongs in orientation, as a kept part in place
//! of the available-skills list. Changes then travel on the message. Leave
//! active skills and the tools used to establish reach alone.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use swage_context::orientation::AvailableSkill;
use swage_context::tokeniser::{TiktokenTokeniser, Tokeniser};
use swage_protocol::client::context::ToolDefinitionReport;
use swage_tool::dispatch::ToolDispatcher;
use uuid::Uuid;

use super::opening::StandingOpening;
use crate::experimentation::{self, LOCATION_TOOL_OFFER};
use crate::tool::skill_activate::SKILL_ACTIVATE_TOOL;

#[derive(Clone, Copy)]
pub(super) enum Policy {
    Discover,
    /// Keep the dispatcher's usual definitions and orientation's skill list.
    InFull,
}

pub(super) async fn select_policy(
    state: &crate::state::AppState,
    config: &swage_config::model::ExperimentationConfig,
    session: Uuid,
    turn: Uuid,
) -> Result<Policy, experimentation::VariantSelectionError> {
    experimentation::select_session_value(
        state,
        config,
        LOCATION_TOOL_OFFER,
        experimentation::only_once_configured(
            config,
            LOCATION_TOOL_OFFER,
            &[("discover", Policy::Discover), ("in-full", Policy::InFull)],
        ),
        session,
        Some(turn),
    )
    .await
}

/// A tool and a skill may have the same name. Only tools have call schemas.
pub(crate) enum Entry<'a> {
    Tool(&'a Value),
    Skill(&'a AvailableSkill),
}

pub(crate) struct Catalogue {
    tools: Vec<Value>,
    skills: Vec<AvailableSkill>,
}

impl Catalogue {
    /// Pass the effective skills from available_skills_for_agent.
    pub(crate) async fn current(
        dispatcher: &ToolDispatcher,
        mut skills: Vec<AvailableSkill>,
    ) -> Self {
        let tools = dispatcher.discoverable_definitions().await;
        if !tools.iter().any(|tool| tool["name"] == SKILL_ACTIVATE_TOOL) {
            skills.clear();
        }
        Self { tools, skills }
    }

    /// The complete input to search and to lookup by kind and exact name,
    /// even when only a fraction of it fits in the opening.
    pub(crate) fn entries(&self) -> impl Iterator<Item = Entry<'_>> {
        self.tools
            .iter()
            .map(Entry::Tool)
            .chain(self.skills.iter().map(Entry::Skill))
    }

    /// Choose once, from measured definitions regardless of origin. The
    /// chooser can return every name for a short list. Pass the standing
    /// opening only for the same provider and model. Keep the full offer
    /// where the agent lacks the tools to use a shorter one.
    pub(super) fn plan(
        &self,
        standing: Option<&StandingOpening>,
        tokeniser: &TiktokenTokeniser,
        window: usize,
        discovery: DiscoveryTools<'_>,
        choose: impl FnOnce(&[ToolDefinitionReport], usize) -> BTreeSet<String>,
    ) -> Option<Plan<'_>> {
        let controls = [discovery.search, discovery.describe];
        if !controls
            .iter()
            .all(|name| self.tools.iter().any(|tool| tool["name"] == *name))
        {
            return None;
        }
        let mut whole = standing
            .map(StandingOpening::sent_tool_names)
            .unwrap_or_else(|| {
                choose(
                    &super::tool_definition_sizes(&self.tools, tokeniser),
                    window,
                )
            });
        whole.extend(controls.map(str::to_owned));
        let mut definitions = Vec::new();
        let mut listed = Vec::new();
        for entry in self.entries() {
            match entry {
                Entry::Tool(tool)
                    if tool["name"]
                        .as_str()
                        .is_some_and(|name| whole.contains(name)) =>
                {
                    definitions.push(tool);
                }
                _ => listed.push(entry),
            }
        }
        Some(Plan {
            definitions,
            listed,
        })
    }
}

/// Names from the registered tools. Neither operation executes a result.
pub(super) struct DiscoveryTools<'a> {
    pub search: &'a str,
    pub describe: &'a str,
}

/// Project this partition once before opening::settle. A native provider
/// can carry the listed tools' schemas separately in its request adapter.
/// Skills stay local whichever way a provider handles tools.
pub(super) struct Plan<'a> {
    pub definitions: Vec<&'a Value>,
    pub listed: Vec<Entry<'a>>,
}

impl Plan<'_> {
    /// Bound the final text, including framing. Shortening it never removes
    /// an entry from search. The renderer owns grouping and wording.
    pub(super) fn listing(
        &self,
        tokeniser: &dyn Tokeniser,
        budget: usize,
        render: impl FnOnce(&[Entry<'_>], usize) -> String,
    ) -> Result<String, usize> {
        let text = render(&self.listed, budget);
        let size = tokeniser.count_text(&text);
        if size > budget { Err(size) } else { Ok(text) }
    }

    pub(super) fn portable(
        self,
        dispatcher: ToolDispatcher,
    ) -> Result<ToolDispatcher, swage_core::GatewayError> {
        let route = dispatcher.registry().call_route().ok_or_else(|| {
            swage_core::GatewayError::ConfigError("Tool discovery needs a call route".into())
        })?;
        let mut definitions: Vec<_> = self.definitions.into_iter().cloned().collect();
        definitions.push(json!({
            "name": route.name,
            "description": route.description,
            "parameters": route.input_schema,
        }));
        definitions.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        Ok(dispatcher.with_fixed_definitions(definitions))
    }
}
