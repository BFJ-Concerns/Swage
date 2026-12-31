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
    pub(crate) async fn current(dispatcher: &ToolDispatcher, skills: Vec<AvailableSkill>) -> Self {
        let sources = dispatcher.discoverable_tools().await;
        let tools = sources.definitions();
        Self {
            sources,
            tools,
            skills,
        }
    }

    // Search can also find skills the person can load. Only point
    // the agent at the loader if it can make the call itself.
    fn can_activate(&self) -> bool {
        self.tools
            .iter()
            .any(|tool| tool["name"] == SKILL_ACTIVATE_TOOL)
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
        let can_activate = self.can_activate();
        let listed = self
            .entries()
            .filter(|entry| match entry {
                Entry::Tool(tool) => !tool["name"]
                    .as_str()
                    .is_some_and(|name| whole.contains(name)),
                Entry::Skill(_) => can_activate,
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

pub(crate) use readers::{close_names, explain_call_error, register, register_search};
use swage_context::tool_discovery::{
    self as words, CALL_TOOL, HELP_TOOL, Kind, Listed, SEARCH_TOOL, SkillAccess,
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

pub(crate) enum Listing {
    Tools(String),
    Skills(String),
}

impl Policy {
    /// With every tool sent whole, a long skill list still needs a way
    /// to reach the rest, including for a child without a dispatcher.
    pub(super) fn skill_listing(
        self,
        skills: &[AvailableSkill],
        offered: &BTreeSet<String>,
        config: &swage_config::ResolvedConfig,
        tokeniser: &dyn Tokeniser,
    ) -> Option<Listing> {
        if matches!(self, Self::InFull) || skills.is_empty() {
            return None;
        }
        let budget = listing_budget(context_window(config));
        let can_activate = offered.contains(SKILL_ACTIVATE_TOOL);
        if tokeniser.count_text(&available_skill_list(skills, can_activate)) <= budget {
            return None;
        }
        let access = if !can_activate {
            SkillAccess::OperatorLoads
        } else if offered.contains(SEARCH_TOOL) {
            SkillAccess::LoadsAndSearches
        } else {
            SkillAccess::Loads
        };
        let entries = skills.iter().map(Entry::Skill).collect::<Vec<_>>();
        Some(Listing::Skills(render(
            &entries,
            tokeniser,
            budget,
            |_, skills| words::skill_listing(skills, access),
        )))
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
) -> (ToolDispatcher, Option<Listing>) {
    let full = |dispatcher: ToolDispatcher| {
        let offered = dispatcher.offered_tools();
        let listing = policy.skill_listing(skills, &offered, config, tokeniser);
        let dispatcher = if listing.is_some() && offered.contains(SKILL_ACTIVATE_TOOL) {
            dispatcher.without_advertising(&[HELP_TOOL])
        } else {
            dispatcher.without_advertising(&[SEARCH_TOOL, HELP_TOOL])
        };
        (dispatcher, listing)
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
            render(entries, tokeniser, budget, words::listing)
        })
        .expect("the listing always fits with both groups omitted");
    (plan.portable(dispatcher), Some(Listing::Tools(listing)))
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
        crate::agent_questions::words::TOOL,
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

const TRIGGER_CHARS: usize = 72;

fn render(
    entries: &[Entry<'_>],
    tokeniser: &dyn Tokeniser,
    budget: usize,
    format: impl Fn(&Listed<'_>, &Listed<'_>) -> Option<String>,
) -> String {
    let mut tools = Vec::new();
    let mut skills = Vec::new();
    for entry in entries {
        let (kind, name, text) = entry.fields();
        let group = if kind == Kind::Tool {
            &mut tools
        } else {
            &mut skills
        };
        group.push((name, brief(text, TRIGGER_CHARS)));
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
        format(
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

/// Positions count from one, in the same effective order as the opening.
/// Include the continuation in the measurement since the reply stays in history.
pub(crate) fn skill_page(
    skills: &[swage_config::skill::SkillDefinition],
    from: usize,
    config: &swage_config::ResolvedConfig,
) -> Value {
    let tokeniser = super::assembly_tokeniser(config);
    let budget = listing_budget(context_window(config));
    let rest = skills.get(from - 1..).unwrap_or_default();
    let page = |count: usize, limit| {
        let entries = rest[..count]
            .iter()
            .map(|skill| {
                json!({
                    "name": skill.name, "description": brief(&skill.description, limit),
                })
            })
            .collect::<Vec<_>>();
        let remaining = rest.len() - count;
        let mut result = json!({"skills": entries, "remaining": remaining});
        if remaining > 0 {
            result["next"] = json!({"list_from": from + count});
        }
        result
    };
    let fits = |count, limit| tokeniser.count_text(&page(count, limit).to_string()) <= budget;
    let count = fitting_count(rest.len().min(budget), |n| fits(n, TRIGGER_CHARS));
    if count == 0 && !rest.is_empty() {
        // A single long name and a trigger expensive to encode. Keep the
        // exact name and advance even in the smallest window.
        return page(1, fitting_count(TRIGGER_CHARS, |limit| fits(1, limit)));
    }
    page(count, TRIGGER_CHARS)
}
