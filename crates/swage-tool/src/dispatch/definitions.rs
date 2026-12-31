//! Access decides which tools and arguments may be described. Only then
//! does the list on a particular request decide their cross-references.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::tool::Tool;

/// Definitions in registry order, before trimming references to neighbours.
#[derive(Default)]
pub struct ToolSelection {
    pub(super) tools: Vec<SelectedTool>,
}

#[derive(Clone)]
pub(super) struct SelectedTool {
    pub tool: Arc<dyn Tool>,
    pub description: String,
    pub parameters: Value,
    // A reference can require just one operation of a joined tool.
    pub grants: Vec<String>,
}

impl ToolSelection {
    /// A standing opening can narrow this turn's selection, never enlarge it.
    pub fn select(&self, include: impl Fn(&str) -> bool) -> Self {
        Self {
            tools: self
                .tools
                .iter()
                .filter(|entry| include(entry.tool.name()))
                .cloned()
                .collect(),
        }
    }

    pub fn definitions(&self) -> Vec<Value> {
        self.beside(|_| false)
    }

    pub(super) fn beside(&self, also_listed: impl Fn(&str) -> bool) -> Vec<Value> {
        let listed = |name: &str| {
            also_listed(name) || self.tools.iter().any(|entry| entry.tool.name() == name)
        };
        self.tools
            .iter()
            .map(|entry| {
                let SelectedTool {
                    tool,
                    description,
                    parameters,
                    ..
                } = entry;
                let mut description = description.clone();
                let mut parameters = parameters.clone();
                for stretch in tool.about_other_tools() {
                    if !stretch.tools.iter().all(|name| {
                        listed(name)
                            || self
                                .tools
                                .iter()
                                .any(|entry| entry.grants.iter().any(|key| key == name))
                    }) {
                        description = description.replacen(stretch.text, "", 1);
                    }
                }
                crate::run_access::explain_needs_once(tool.as_ref(), &mut parameters, listed);
                json!({
                    "name": tool.name(),
                    "description": description,
                    "parameters": parameters,
                })
            })
            .collect()
    }
}
