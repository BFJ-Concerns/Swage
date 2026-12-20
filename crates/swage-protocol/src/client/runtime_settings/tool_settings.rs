//! The parts of `[tools]`: Python execution, web search, the browser, and the
//! permission rules whose fields sit at the top of the `[tools]` table.

use super::save::declare_section;
use crate::client::settings::RequireApprovalEntry;
use crate::client::settings_section::{SettingsProblem, settings_choice};
use std::collections::BTreeMap;

/// The most identical failing calls `tools.max_identical_failures` may allow.
pub const MAX_IDENTICAL_FAILURES: u32 = 100;

settings_choice! {
    /// The backends supported by web search.
    #[derive(Default)]
    #[schemars(inline)]
    pub enum SearchBackend {
        #[default]
        SearxNg => "searxng",
    }
}

settings_choice! {
    /// Where Python-backed features find their interpreter.
    #[derive(Default)]
    pub enum PythonRuntimePolicy {
        #[default]
        BundledThenSystem => "bundled_then_system",
    }
}

settings_choice! {
    /// Which browser actions keep a screenshot.
    #[derive(Default)]
    pub enum BrowserScreenshotPolicy {
        Off => "off",
        #[default]
        Actions => "actions",
        All => "all",
    }
}

fn default_python_max_workers() -> usize {
    std::thread::available_parallelism()
        .map(|parallelism| parallelism.get().min(8))
        .unwrap_or(1)
        .max(1)
}

/// Each named count must be at least one.
fn positive(fields: &[(&str, u64)]) -> Vec<SettingsProblem> {
    fields
        .iter()
        .filter(|(_, value)| *value == 0)
        .map(|(field, value)| SettingsProblem {
            field: (*field).into(),
            message: format!("{field} must be at least 1, got {value}"),
        })
        .collect()
}

/// Every entry must name something.
fn blank_entries(field: &str, label: &str, values: &[String]) -> Option<SettingsProblem> {
    values
        .iter()
        .any(|value| value.trim().is_empty())
        .then(|| SettingsProblem {
            field: field.into(),
            message: format!("{label} must not contain empty entries"),
        })
}

crate::settings_section! {
    /// Child-process Python execution, shared by python-backed features.
    section "tools.python_execute" as PythonExecuteToolConfig / PartialPythonExecuteToolConfig {
        /// Whether Python execution is offered at all.
        enabled: bool = true,
        /// Seconds one execution may run.
        #[ts(type = "number")]
        timeout_secs: u64 = 300,
        /// Seconds a worker may take to start.
        #[ts(type = "number")]
        startup_timeout_secs: u64 = 10,
        /// Seconds an idle worker is kept.
        #[ts(type = "number")]
        idle_ttl_secs: u64 = 60,
        /// Workers kept started and waiting.
        #[ts(type = "number")]
        warm_target: usize = 1,
        /// Most workers at once. Unset, the machine's parallelism up to eight.
        #[ts(type = "number")]
        max_workers: usize = default_python_max_workers(),
        /// Where the interpreter is found.
        runtime_policy: PythonRuntimePolicy = PythonRuntimePolicy::BundledThenSystem,
        /// An interpreter to use in place of the one the policy finds.
        #[schemars(extend("x-settings-host-reach" = true))]
        runtime_path: Option<String> = None,
    }
    problems(section) {
        let mut problems = positive(&[
            ("timeout_secs", section.timeout_secs),
            ("startup_timeout_secs", section.startup_timeout_secs),
            ("idle_ttl_secs", section.idle_ttl_secs),
            ("warm_target", section.warm_target as u64),
            ("max_workers", section.max_workers as u64),
        ]);
        if section.runtime_path.as_deref().is_some_and(|path| path.trim().is_empty()) {
            problems.push(SettingsProblem {
                field: "runtime_path".into(),
                message: "a Python runtime path must not be blank; leave it unset to use the policy".into(),
            });
        }
        problems
    }
}

crate::settings_section! {
    /// The web search backend. Unset, web search is off.
    section "tools.search" as SearchProviderConfig / PartialSearchProviderConfig {
        /// Which search backend answers.
        #[ts(inline)]
        provider_type: SearchBackend = SearchBackend::default() => {
            label: "Search provider",
            levels: [Global, Topic, Agent],
        },
        /// The backend's endpoint, such as http://localhost:8080.
        #[schemars(extend("x-settings-address" = true))]
        base_url: String = String::new(),
    }
    problems(section) {
        let mut problems = Vec::new();
        if section.base_url.trim().is_empty() {
            problems.push(SettingsProblem {
                field: "base_url".into(),
                message: "web search needs the search provider's base URL".into(),
            });
        }
        problems
    }
}

crate::settings_section! {
    /// The gateway-hosted browser.
    section "tools.browser" as BrowserToolConfig / PartialBrowserToolConfig {
        /// The browser executable. Unset, the gateway looks for one.
        #[schemars(extend("x-settings-host-reach" = true))]
        binary_path: Option<String> = None,
        /// Seconds an idle page is kept open.
        #[ts(type = "number")]
        page_idle_secs: u64 = 300,
        /// Seconds an idle browser process is kept running.
        #[ts(type = "number")]
        process_idle_secs: u64 = 600,
        /// Most bytes of a page snapshot returned to the model.
        #[ts(type = "number")]
        max_snapshot_bytes: usize = 40_000,
        /// Which actions keep a screenshot.
        screenshots: BrowserScreenshotPolicy = BrowserScreenshotPolicy::Actions,
        /// Hosts the browser may reach beyond the defaults, private and
        /// loopback addresses included.
        #[schemars(extend("x-settings-host-reach" = true))]
        allow_hosts: Vec<String> = Vec::new(),
    }
}

/// The bundles every install starts with: tool groups granted or denied as one.
///
/// A Settings save writes every bundle into `config.toml`, the shipped ones
/// included, so a bundle changed here would stay as a release shipped it on
/// an install upgraded from that release. Changing a bundle a release has
/// shipped adds what it shipped it as to [`SHIPPED_EARLIER_IN_THIS_LINE`].
fn default_tool_bundles() -> BTreeMap<String, Vec<String>> {
    let bundle = |name: &str, tools: &[&str]| {
        (
            name.to_string(),
            tools.iter().map(|tool| tool.to_string()).collect(),
        )
    };
    BTreeMap::from([
        bundle("browsing", &["browser_navigate", "browser_snapshot"]),
        bundle("browser_actions", &["browser_act"]),
        // The schedule tools as one grantable unit: a user can allow (or deny)
        // an agent's standing-schedule powers without touching the rest of its
        // permissions.
        bundle("scheduling", &["schedule", "wake_me_later"]),
        bundle("session-authoring", &["session_values", "session_effort"]),
        // Authoring the durable definitions — the agents a person can pick
        // and the task contracts a child runs under — as one grantable
        // power, so an agent can be kept from reshaping who runs with what.
        bundle(
            "definition-authoring",
            &["agent_definition", "task_definition"],
        ),
        bundle(
            "configuration",
            &[
                "agent_definition",
                "model_provider",
                "topic",
                "security_settings",
                "settings",
                "skill",
                "channel",
                "turn_graph",
            ],
        ),
        // Knowledge-base access at registry grain: reading the topic's
        // gathered evidence and writing captures into it are separate powers,
        // so gathering workers can hold write without every reader gaining it.
        // Surfaces at the same grain: reading the session's work surfaces,
        // writing on them, and reaching the shared library are separate
        // powers.
        bundle("surfaces-read", &["surface_read", "surface_library"]),
        bundle("surfaces-write", &["surface_write"]),
        bundle("knowledge-read", &["knowledge_search", "knowledge_orient"]),
        bundle("knowledge-write", &["knowledge_record"]),
        bundle("knowledge-curation", &["knowledge_curate"]),
        bundle("knowledge-citation", &["knowledge_cite"]),
        bundle(
            "knowledge-orientation-curation",
            &["knowledge_curate_orientation"],
        ),
        bundle("materials-read", &["material_read"]),
        // The changes the agent a person is talking to makes to their
        // memory when it means to; a session nobody is talking to is never
        // offered them, whatever it is granted.
        bundle(
            "memory-authoring",
            &["memory_save", "memory_edit", "memory_delete"],
        ),
    ])
}

/// Each form a release of this line (0.0.x) shipped a bundle in that this
/// build ships otherwise: the bundle's name and the tools it held.
const SHIPPED_EARLIER_IN_THIS_LINE: &[(&str, &[&str])] = &[
    // 0.0.2 to 0.0.5.
    (
        "configuration",
        &[
            "agent_definition",
            "model_provider",
            "topic",
            "security_settings",
            "session_permission_preset",
        ],
    ),
    // 0.0.6 to 0.0.8.
    (
        "configuration",
        &[
            "agent_definition",
            "model_provider",
            "topic",
            "security_settings",
        ],
    ),
    // 0.0.2 to 0.0.7.
    ("session-authoring", &["session_values"]),
];

impl ToolPermissionConfig {
    /// Give each bundle a configuration holds exactly as a release of this
    /// line shipped it the tools this build ships it with. A bundle saved that
    /// way was left as shipped, a Settings save having written it, so an
    /// upgraded install grants through it what a fresh one does. A bundle
    /// the person changed holds other tools and is kept as they set it.
    pub fn carry_shipped_bundles(&mut self) {
        let shipped = default_tool_bundles();
        for (name, before) in SHIPPED_EARLIER_IN_THIS_LINE {
            let Some(held) = self.bundles.get_mut(*name) else {
                continue;
            };
            let mut held_tools: Vec<&str> = held.iter().map(String::as_str).collect();
            held_tools.sort_unstable();
            held_tools.dedup();
            let mut released: Vec<&str> = before.to_vec();
            released.sort_unstable();
            if held_tools == released
                && let Some(now) = shipped.get(*name)
            {
                held.clone_from(now);
            }
        }
    }
}

declare_section! {
    /// Which tools an agent may call and which granted tools ask for review.
    /// The session's preset decides what asks at the workspace boundary.
    ///
    /// `allow` and `deny` replace an inherited list; `bundles` merge by
    /// name. The same shape narrows an agent or task definition's grants,
    /// where a missing `require_approval` asks about nothing.
    section tools as ToolPermissionConfig / PartialToolPermissionConfig {
        /// Tool names, bundle names, or `*` for every tool.
        allow: Vec<String> = vec!["*".into()],
        /// Tool names or patterns withheld even when allowed.
        deny: Vec<String> = Vec::new(),
        /// Bundle name to the tool names it stands for.
        bundles: BTreeMap<String, Vec<String>> = default_tool_bundles(),
    }
    problems(section) {
        let mut problems: Vec<SettingsProblem> = [
            blank_entries("allow", "tool allow rules", &section.allow),
            blank_entries("deny", "tool deny rules", &section.deny),
        ]
        .into_iter()
        .flatten()
        .collect();
        if section.bundles.keys().any(|name| name.trim().is_empty()) {
            problems.push(SettingsProblem {
                field: "bundles".into(),
                message: "tool bundle names must not be empty".into(),
            });
        }
        problems.extend(section.bundles.iter().filter_map(|(name, tools)| {
            blank_entries(&format!("bundles.{name}"), "a tool bundle", tools)
        }));
        problems
    }
    scoped_security {
        /// Tools that ask a person before each call: a tool name, or a table
        /// with `tool` and its own `timeout` and `timeout_policy`.
        #[serde(default)]
        #[ts(optional, as = "Option<_>")]
        require_approval: Vec<RequireApprovalEntry> = Vec::new(),
    } update ToolPermissionUpdate / PartialToolPermissionUpdate
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundles_of(saved: &[(&str, &[&str])]) -> ToolPermissionConfig {
        ToolPermissionConfig {
            bundles: saved
                .iter()
                .map(|(name, tools)| {
                    (
                        (*name).to_owned(),
                        tools.iter().map(|tool| (*tool).to_owned()).collect(),
                    )
                })
                .collect(),
            ..ToolPermissionConfig::default()
        }
    }

    #[test]
    fn a_bundle_saved_as_a_release_shipped_it_takes_what_this_build_ships() {
        let shipped = default_tool_bundles();
        for form in SHIPPED_EARLIER_IN_THIS_LINE {
            let mut saved = bundles_of(std::slice::from_ref(form));
            saved.carry_shipped_bundles();
            assert_eq!(saved.bundles[form.0], shipped[form.0], "{form:?}");
        }
        assert!(
            shipped["configuration"]
                .iter()
                .any(|tool| tool == "settings")
        );
    }

    #[test]
    fn a_bundle_the_person_changed_is_kept_as_they_set_it() {
        let mut saved = bundles_of(&[
            ("configuration", &["topic", "security_settings"]),
            ("session-authoring", &["session_values", "schedule"]),
        ]);
        let before = saved.bundles.clone();
        saved.carry_shipped_bundles();
        assert_eq!(saved.bundles, before);
    }

    #[test]
    fn each_earlier_form_is_of_a_bundle_still_shipped_and_shipped_otherwise() {
        let shipped = default_tool_bundles();
        for (name, before) in SHIPPED_EARLIER_IN_THIS_LINE {
            let now = shipped
                .get(*name)
                .unwrap_or_else(|| panic!("{name} is still shipped"));
            assert_ne!(now.as_slice(), *before, "{name} is shipped otherwise");
        }
    }
}
