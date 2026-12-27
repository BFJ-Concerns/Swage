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
        /// loopback addresses included. Swage's own address is refused
        /// whatever is listed here.
        #[schemars(extend("x-settings-host-reach" = true))]
        allow_hosts: Vec<String> = Vec::new(),
    }
}

/// The bundles every install starts with: tool groups granted or denied as one.
fn default_tool_bundles() -> BTreeMap<String, Vec<String>> {
    let bundle = |name: &str, tools: &[&str]| {
        (
            name.to_string(),
            tools.iter().map(|tool| tool.to_string()).collect(),
        )
    };
    BTreeMap::from([
        bundle(
            "browsing",
            &["browser_navigate", "browser_snapshot", "browser_hand_over"],
        ),
        bundle("browser_actions", &["browser_act"]),
        // Asking for logins and seeing which there are, for an agent allowed
        // some tools and not all.
        bundle("logins", &["login"]),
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
        /// Tool names, bundles or patterns withheld even when allowed.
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
