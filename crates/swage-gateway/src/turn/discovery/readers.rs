//! Search and help execute under the calling session. The call route only
//! decodes a name and arguments. It never dispatches a second call.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_context::orientation::AvailableSkill;
use swage_context::tool_discovery::{self as words, CALL_TOOL, HELP_TOOL, Kind, SEARCH_TOOL};
use swage_core::{ToolDefinition, ToolError};
use swage_protocol::client::conversation::ToolInvocation;
use swage_tool::{
    context::ToolContext,
    dispatch::ToolDispatcher,
    registry::{CallRoute, ToolRegistry},
    session_policy::CallEffect,
    tool::{AboutOtherTools, Tool},
};

use super::{Catalogue, Entry, brief};

pub(crate) fn register(
    registry: &mut ToolRegistry,
    view: Arc<ToolDispatcher>,
) -> Result<(), ToolError> {
    registry.set_call_route(CallRoute {
        definition: ToolDefinition {
            name: CALL_TOOL.into(),
            description: words::CALL_DESCRIPTION.into(),
            input_schema: words::call_parameters(),
        },
        decode,
    })?;
    registry.register_builtin(Arc::new(Reader {
        name: HELP_TOOL,
        view: view.clone(),
    }))?;
    register_search(registry, view)
}

pub(crate) fn register_search(
    registry: &mut ToolRegistry,
    view: Arc<ToolDispatcher>,
) -> Result<(), ToolError> {
    registry.register_builtin(Arc::new(Reader {
        name: SEARCH_TOOL,
        view,
    }))
}

fn invalid(name: &str, message: impl Into<String>) -> ToolError {
    ToolError::InvalidParameters {
        name: name.into(),
        message: message.into(),
    }
}

fn bare(name: &str) -> &str {
    name.strip_prefix("mcp__session__").unwrap_or(name)
}

fn decode(params: &Value) -> Result<ToolInvocation, ToolError> {
    let name = bare(params["tool"].as_str().unwrap_or_default().trim());
    if name.is_empty() || name == CALL_TOOL {
        return Err(invalid(CALL_TOOL, words::CALL_NEEDS_TOOL));
    }
    let arguments = match &params["arguments"] {
        Value::Null => Some(json!({})),
        Value::String(text) => serde_json::from_str(text).ok(),
        value => Some(value.clone()),
    }
    .filter(Value::is_object)
    .ok_or_else(|| invalid(CALL_TOOL, words::arguments_unreadable(name)))?;
    Ok(ToolInvocation {
        tool: name.into(),
        arguments,
    })
}

struct Reader {
    name: &'static str,
    // Built before installing the two readers, so there is no cycle.
    // Shares the turn's live access and device filter.
    view: Arc<ToolDispatcher>,
}

#[async_trait]
impl Tool for Reader {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        if self.name == SEARCH_TOOL {
            words::SEARCH_DESCRIPTION
        } else {
            words::HELP_DESCRIPTION
        }
    }
    fn parameters(&self) -> Value {
        if self.name == SEARCH_TOOL {
            words::search_parameters()
        } else {
            words::help_parameters()
        }
    }
    fn requires_device_execution(&self) -> bool {
        true
    }
    fn effect(&self, _: &Value) -> CallEffect {
        CallEffect::Observe
    }
    fn about_other_tools(&self) -> &[AboutOtherTools] {
        if self.name == SEARCH_TOOL {
            &[
                AboutOtherTools {
                    tools: &[HELP_TOOL, CALL_TOOL],
                    text: words::SEARCH_READS_AND_CALLS,
                },
                AboutOtherTools {
                    tools: &[super::SKILL_ACTIVATE_TOOL],
                    text: words::SEARCH_LOADS_SKILLS,
                },
            ]
        } else {
            &[]
        }
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let state = crate::tool::require_gateway_state(
            ctx,
            self.name,
            "Tool discovery requires a gateway session.",
        )?;
        let catalogue = current(&self.view, state, ctx, self.name).await?;
        if self.name == SEARCH_TOOL {
            Ok(catalogue.search(&params))
        } else {
            let name = bare(params["tool"].as_str().unwrap_or_default().trim());
            let tool = catalogue
                .tools
                .iter()
                .find(|tool| tool["name"] == name)
                .ok_or_else(|| invalid(HELP_TOOL, catalogue.missing(name)))?;
            super::help::describe(&self.view, tool, &params).await
        }
    }
}

impl Entry<'_> {
    pub(super) fn fields(&self) -> (Kind, &str, &str) {
        match self {
            Self::Tool(tool) => (
                Kind::Tool,
                tool["name"].as_str().expect("registered name"),
                tool["description"]
                    .as_str()
                    .expect("registered description"),
            ),
            Self::Skill(skill) => (Kind::Skill, &skill.name, &skill.trigger),
        }
    }
}

impl Catalogue {
    fn search(&self, params: &Value) -> Value {
        let query = params["query"].as_str().unwrap_or_default();
        let kind = match params["kind"].as_str() {
            Some("skill") => Some(Kind::Skill),
            Some("tool") => Some(Kind::Tool),
            _ => None,
        };
        let lower = query.trim().to_lowercase();
        let terms: Vec<_> = lower.split_whitespace().collect();
        let mut hits = Vec::new();
        for entry in self.entries() {
            let (found, name, description) = entry.fields();
            if kind.is_some_and(|kind| kind != found) {
                continue;
            }
            let key = name.to_lowercase();
            let text = description.to_lowercase();
            if !terms
                .iter()
                .all(|term| key.contains(term) || text.contains(term))
            {
                continue;
            }
            let score = (
                key == lower,
                key.contains(&lower),
                terms.iter().filter(|term| key.contains(**term)).count(),
            );
            hits.push((
                std::cmp::Reverse(score),
                name.to_owned(),
                found,
                brief(description, 160),
            ));
        }
        hits.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        const LIMIT: usize = 10;
        let more = hits.len().saturating_sub(LIMIT);
        let matches: Vec<_> = hits
            .into_iter()
            .take(LIMIT)
            .map(|(_, name, kind, description)| {
                json!({
                    "kind":kind.name(), "name":name, "description":description
                })
            })
            .collect();
        let mut result = json!({"matches":matches});
        if matches.is_empty() {
            result["note"] = json!(words::no_matches(query, kind));
        } else if more != 0 {
            result["more"] = json!(words::more_matches(more));
        }
        result
    }

    pub(super) fn missing(&self, name: &str) -> String {
        if self.can_activate() && self.skills.iter().any(|skill| skill.name == name) {
            return words::skill_is_no_tool(name);
        }
        let names = self.tools.iter().filter_map(|tool| tool["name"].as_str());
        words::no_such_tool(name, &close_names(name, names))
    }
}

pub(crate) fn close_names<'a>(
    name: &str,
    candidates: impl Iterator<Item = &'a str>,
) -> Vec<&'a str> {
    let mut close: Vec<_> = candidates
        .map(|candidate| {
            let prefix = candidate
                .chars()
                .zip(name.chars())
                .take_while(|(a, b)| a == b)
                .count();
            (prefix, candidate)
        })
        .filter(|(n, _)| *n >= 2)
        .collect();
    close.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
    close.into_iter().take(3).map(|(_, name)| name).collect()
}

async fn current(
    view: &ToolDispatcher,
    state: &crate::state::AppState,
    ctx: &dyn ToolContext,
    reader: &str,
) -> Result<Catalogue, ToolError> {
    let session = ctx
        .session_id()
        .parse()
        .map_err(|_| invalid(reader, "Missing session id"))?;
    let skills = crate::skill::discover_available_for_session(state, session)
        .await
        .map_err(|message| ToolError::ExecutionFailed {
            name: reader.into(),
            message,
        })?
        .into_iter()
        .map(|skill| AvailableSkill {
            name: skill.name,
            trigger: skill.description,
        })
        .collect();
    Ok(Catalogue::current(view, skills).await)
}

pub(crate) async fn explain_call_error(
    view: &ToolDispatcher,
    state: &crate::state::AppState,
    ctx: &dyn ToolContext,
    error: &mut ToolError,
) {
    match error {
        ToolError::NotFound { name } => {
            if let Ok(catalogue) = current(view, state, ctx, CALL_TOOL).await {
                *error = invalid(name, catalogue.missing(name));
            }
        }
        ToolError::InvalidParameters { name, message }
            if !matches!(name.as_str(), SEARCH_TOOL | HELP_TOOL | CALL_TOOL) =>
        {
            if !message.ends_with(['.', '?', '!']) {
                message.push('.');
            }
            message.push(' ');
            message.push_str(&words::arguments_are_in_help(name));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_context::tokeniser::{TiktokenTokeniser, Tokeniser};

    #[test]
    fn overflowing_the_opening_does_not_lose_a_tool_or_a_skill() {
        let catalogue = Catalogue {
            sources: Default::default(),
            tools: (0..400)
                .map(|i| json!({"name":format!("tool_{i}"), "description":"A long description ".repeat(80)}))
                .collect(),
            skills: vec![AvailableSkill {
                name: "correspondence".into(),
                trigger: "Read incoming messages".into(),
            }],
        };
        let tokeniser = TiktokenTokeniser::new("local");
        let opening = super::super::render(
            &catalogue.entries().collect::<Vec<_>>(),
            &tokeniser,
            256,
            words::listing,
        );
        assert!(tokeniser.count_text(&opening) <= 256);
        assert!(!opening.contains("tool_399"));
        for (kind, query, expected) in [
            ("tool", "description tool_399", "tool_399"),
            ("skill", "messages incoming", "correspondence"),
        ] {
            let result = catalogue.search(&json!({"query":query,"kind":kind}));
            assert_eq!(result["matches"][0]["name"], expected);
        }
    }
}
