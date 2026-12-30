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
use swage_context::orientation::{AvailableSkill, available_skill_list};
use swage_context::tokeniser::{TiktokenTokeniser, Tokeniser};
use swage_protocol::client::context::ToolDefinitionReport;
use swage_tool::dispatch::{ToolDispatcher, ToolSelection};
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
    sources: ToolSelection,
    tools: Vec<Value>,
    skills: Vec<AvailableSkill>,
}

impl Catalogue {
    /// Pass the effective skills from available_skills_for_agent.
    pub(crate) async fn current(
        dispatcher: &ToolDispatcher,
        mut skills: Vec<AvailableSkill>,
    ) -> Self {
        let sources = dispatcher.discoverable_tools().await;
        let tools = sources.definitions();
        if !tools.iter().any(|tool| tool["name"] == SKILL_ACTIVATE_TOOL) {
            skills.clear();
        }
        Self {
            sources,
            tools,
            skills,
        }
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
        let definitions = self.sources.select(|name| whole.contains(name));
        let listed = self
            .entries()
            .filter(|entry| match entry {
                Entry::Tool(tool) => !tool["name"]
                    .as_str()
                    .is_some_and(|name| whole.contains(name)),
                Entry::Skill(_) => true,
            })
            .collect();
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
    pub definitions: ToolSelection,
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

    pub(super) fn portable(self, dispatcher: ToolDispatcher) -> ToolDispatcher {
        let route = dispatcher
            .registry()
            .call_route()
            .expect("discovery was installed");
        let route = json!({
            "name": route.name,
            "description": route.description,
            "parameters": route.input_schema,
        });
        dispatcher.with_fixed_definitions(self.definitions, route)
    }
}

mod help;
mod readers;

pub(crate) use readers::{explain_call_error, register};
use swage_context::tool_discovery::{
    self as words, CALL_TOOL, HELP_TOOL, Kind, Listed, SEARCH_TOOL,
};

fn context_window(config: &swage_config::ResolvedConfig) -> usize {
    config
        .models
        .default_model()
        .and_then(|model| model.context_window_in_force())
        .map_or(32768, |limit| limit.value as usize)
}

fn listing_budget(window: usize) -> usize {
    (window / 20).clamp(256, 1500)
}

impl Policy {
    /// Even without the discovery tools, orientation can list skills the
    /// person can load. Bound that list too, including for a child without
    /// a dispatcher. Active skills and the catalogue used by calls are separate.
    pub(super) fn opening_skills(
        self,
        mut skills: Vec<AvailableSkill>,
        listing: Option<&str>,
        offered: &swage_tool::registry::OfferedTools,
        config: &swage_config::ResolvedConfig,
        tokeniser: &dyn Tokeniser,
    ) -> Vec<AvailableSkill> {
        if listing.is_some() {
            return Vec::new();
        }
        if matches!(self, Self::Discover) {
            let budget = listing_budget(context_window(config));
            let can_activate = offered.is_offered(SKILL_ACTIVATE_TOOL);
            let fits = |n| {
                tokeniser.count_text(&available_skill_list(&skills[..n], can_activate)) <= budget
            };
            if !skills.is_empty() && !fits(skills.len()) {
                skills.truncate(fitting_count(skills.len() - 1, fits));
            }
        }
        skills
    }
}

/// Short lists cost less than teaching the model to use three more tools.
/// Keep an already small offer intact, including a specialist's own tools.
pub(super) async fn prepare(
    dispatcher: ToolDispatcher,
    policy: Policy,
    config: &swage_config::ResolvedConfig,
    standing: Option<&StandingOpening>,
    skills: &[AvailableSkill],
    tokeniser: &TiktokenTokeniser,
) -> (ToolDispatcher, Option<String>) {
    let full = |dispatcher: ToolDispatcher| {
        (
            dispatcher.without_advertising(&[SEARCH_TOOL, HELP_TOOL]),
            None,
        )
    };
    if matches!(policy, Policy::InFull) || dispatcher.registry().call_route().is_none() {
        return full(dispatcher);
    }
    let catalogue = Catalogue::current(&dispatcher, skills.to_vec()).await;
    let window = context_window(config);
    let standing = standing.filter(|opening| {
        opening.for_model(config) && opening.sent_tool_names().contains(CALL_TOOL)
    });
    let Some(plan) = catalogue.plan(
        standing,
        tokeniser,
        window,
        DiscoveryTools {
            search: SEARCH_TOOL,
            describe: HELP_TOOL,
        },
        choose,
    ) else {
        return full(dispatcher);
    };
    let budget = listing_budget(window);
    // A short skills list alone need not introduce three tools or change
    // how the session learns about a tool added to its full set later.
    if plan.listed.is_empty()
        || (standing.is_none()
            && plan
                .listed
                .iter()
                .all(|entry| matches!(entry, Entry::Skill(_)))
            && tokeniser.count_text(&available_skill_list(skills, true)) <= budget)
    {
        return full(dispatcher);
    }
    let listing = plan
        .listing(tokeniser, budget, |entries, budget| {
            render(entries, tokeniser, budget)
        })
        .expect("the listing always fits with both groups omitted");
    (plan.portable(dispatcher), Some(listing))
}

fn choose(sizes: &[ToolDefinitionReport], window: usize) -> BTreeSet<String> {
    use swage_tool::permission::{LISTING_SHELL, READ_ONLY_SHELL};
    // These are the tools an agent often needs without being asked for
    // them. Keep space for the listing, the person's message and the reply.
    let mut remaining = (window / 5).min(5750);
    // A specialist's entire set can cost less than the common tools.
    // Keep it intact even if none of its tools are on the priority list.
    let ordinary = sizes
        .iter()
        .filter(|tool| !matches!(tool.name.as_str(), SEARCH_TOOL | HELP_TOOL));
    if ordinary.clone().map(|tool| tool.token_count).sum::<usize>() <= remaining {
        return ordinary.map(|tool| tool.name.clone()).collect();
    }
    let mut chosen = BTreeSet::new();
    for name in [
        SKILL_ACTIVATE_TOOL,
        "memory_save",
        "delegate",
        "file_read",
        "shell",
        READ_ONLY_SHELL,
        LISTING_SHELL,
        "knowledge_search",
        "web_search",
        "url_fetch",
        "file_edit",
        "file_write",
        "python_execute",
        "memory_read",
        "browser_navigate",
        "browser_snapshot",
    ] {
        if let Some(tool) = sizes.iter().find(|tool| tool.name == name)
            && (tool.token_count <= remaining || name == SKILL_ACTIVATE_TOOL)
        {
            chosen.insert(name.to_owned());
            remaining = remaining.saturating_sub(tool.token_count);
        }
    }
    chosen
}

/// Keep whole words where possible. A long word or a script with no
/// spaces must still fit. Never split a UTF-8 character.
fn brief(text: &str, limit: usize) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    let Some((end, _)) = line.char_indices().nth(limit) else {
        return line.to_owned();
    };
    let prefix = &line[..end];
    let end = prefix
        .rfind(char::is_whitespace)
        .filter(|i| *i > end / 2)
        .unwrap_or(end);
    format!("{}…", &prefix[..end])
}

fn render(entries: &[Entry<'_>], tokeniser: &dyn Tokeniser, budget: usize) -> String {
    let mut tools = Vec::new();
    let mut skills = Vec::new();
    for entry in entries {
        let (kind, name, text) = entry.fields();
        let group = if kind == Kind::Tool {
            &mut tools
        } else {
            &mut skills
        };
        group.push((name, brief(text, 72)));
    }
    // Keep names before spending the remaining space on descriptions.
    // Measure the final framing too. Search still sees the entire catalogue.
    let total = entries.len();
    let show = |count: usize| {
        let described = count.saturating_sub(total);
        let included = count.min(total);
        // Skills need their trigger to be recognisable. Give their
        // descriptions room before expanding the tool names.
        let mut described_tools = Vec::new();
        let mut described_skills = Vec::new();
        let mut named_tools = Vec::new();
        let mut named_skills = Vec::new();
        let tool_count = tools.len().min(included);
        let skill_count = included - tool_count;
        for (i, (name, text)) in tools.iter().take(tool_count).enumerate() {
            if i < described.saturating_sub(skill_count) {
                described_tools.push((*name, text.as_str()));
            } else {
                named_tools.push(*name);
            }
        }
        for (i, (name, text)) in skills.iter().take(skill_count).enumerate() {
            if i < described {
                described_skills.push((*name, text.as_str()));
            } else {
                named_skills.push(*name);
            }
        }
        words::listing(
            &Listed {
                described: &described_tools,
                named: &named_tools,
                omitted: tools.len() - tool_count,
            },
            &Listed {
                described: &described_skills,
                named: &named_skills,
                omitted: skills.len() - skill_count,
            },
        )
        .expect("at least one tool or skill")
    };
    show(fitting_count(2 * total, |n| {
        tokeniser.count_text(&show(n)) <= budget
    }))
}

fn fitting_count(mut high: usize, fits: impl Fn(usize) -> bool) -> usize {
    let mut low = 0;
    while low < high {
        let mid = (low + high).div_ceil(2);
        if fits(mid) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    low
}
