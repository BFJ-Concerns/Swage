//! Permission resolver — per-agent allow/deny enforcement for tool access.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use swage_core::{ApprovalTimeoutPolicy, PermissionDeniedReason, ToolError};

use crate::operation;

// ---------------------------------------------------------------------------
// RequireApprovalEntry
// ---------------------------------------------------------------------------

/// An entry in the `require_approval` list, specifying a tool (or bundle)
/// that requires human approval before execution.
///
/// A `tool_name` of a bundle label expands to all constituent tools, the same
/// way bundle names work in the `allow` list. The per-entry `timeout_secs` and
/// `timeout_policy` override the agent-level HITL configuration for that tool.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RequireApprovalEntry {
    /// Tool name or bundle label that requires approval.
    pub tool_name: String,

    /// Timeout override in seconds. `None` means use the agent-level config.
    pub timeout_secs: Option<u64>,

    /// What to do when the approval request times out. `None` falls back to
    /// the agent-level policy (default: Reject).
    pub timeout_policy: Option<ApprovalTimeoutPolicy>,
}

// ---------------------------------------------------------------------------
// PermissionCheckResult
// ---------------------------------------------------------------------------

/// Outcome of a successful permission check (tool not denied).
///
/// Callers that receive `RequiresApproval` must gate execution on human
/// approval before proceeding. The dispatcher signals this to the agent via
/// `ToolError::RequiresApproval` (wired in the dispatch pipeline), which
/// suspends the turn.
#[derive(Debug, Clone, PartialEq)]
pub enum PermissionCheckResult {
    /// Tool is permitted unconditionally — proceed with execution.
    Allowed,
    /// Tool is permitted but requires a human approval gate before execution.
    RequiresApproval {
        /// Per-entry timeout override; `None` defers to the agent-level config.
        timeout_secs: Option<u64>,
        /// Per-entry timeout policy override; `None` defers to agent-level config.
        timeout_policy: Option<ApprovalTimeoutPolicy>,
    },
}

impl PermissionCheckResult {
    /// Demand a review without losing a configured timer.
    pub(crate) fn requiring_review(self) -> Self {
        match self {
            Self::Allowed => Self::RequiresApproval {
                timeout_secs: None,
                timeout_policy: None,
            },
            review => review,
        }
    }
}

// ---------------------------------------------------------------------------
// PermissionConfig
// ---------------------------------------------------------------------------

/// Per-agent tool permission configuration.
///
/// Controls which tools an agent may invoke. The resolution order is strict —
/// see [`check_permission`] for full semantics.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PermissionConfig {
    /// Tool names or `"*"` (wildcard) that this agent is permitted to invoke.
    /// A bundle name here expands to all tools in the bundle.
    pub allow: Vec<String>,

    /// Tool names, bundles or glob patterns denied even when an `allow` or
    /// `require_approval` entry matches.
    pub deny: Vec<String>,

    /// Named bundles mapping a group label to a list of tool names.
    ///
    /// e.g. `"filesystem" → ["file_read", "file_write", "file_edit"]`
    ///
    /// A bundle name in any list expands to its
    /// constituent tools at resolution time.
    pub bundles: HashMap<String, Vec<String>>,

    /// Granted tools that require human approval before execution. An entry
    /// gates a tool only after `allow` grants it; it never grants access by
    /// itself. Bundle names here expand just like in `allow`.
    #[serde(default)]
    pub require_approval: Vec<RequireApprovalEntry>,

    /// Whether `require_approval` already lists every tool gated by a rule,
    /// including looking shells gated through another tool's work. When true,
    /// removing one tool's entry after a remembered answer never lifts or
    /// keeps another tool's review.
    #[serde(default)]
    pub resolved_approvals: bool,
}

// ---------------------------------------------------------------------------
// check_permission
// ---------------------------------------------------------------------------

/// The shell that reads files and changes none.
pub const READ_ONLY_SHELL: &str = "shell_read_only";

/// The shell that lists files and does not read them.
pub const LISTING_SHELL: &str = "shell_list_only";

/// The shells that only look, ordered from wider to narrower.
pub const LOOKING_SHELLS: [&str; 2] = [READ_ONLY_SHELL, LISTING_SHELL];

/// Tools that are gone, each with the one that does its work now. A rule a
/// person wrote with the old name holds for the new one.
const REPLACED: &[(&str, &str)] = &[
    ("file_list", LISTING_SHELL),
    ("file_search", READ_ONLY_SHELL),
];

/// Tools whose grant brings the shells that look: whoever works with files
/// can find them.
const FILE_TOOLS: &[&str] = &["file_read", "file_write", "file_edit"];

/// Tools brought along by `delegate` so an agent that launches helpers can
/// also wait for or stop them.
const DELEGATE_CONTROL_TOOLS: &[&str] = &[
    crate::delegate::DELEGATE_WAIT_TOOL_NAME,
    crate::delegate::DELEGATE_STOP_TOOL_NAME,
];

/// Tools whose grant brings companion tools via [`brings`].
const BRINGER_TOOLS: &[&str] = &["file_read", "file_write", "file_edit", "delegate"];

/// The tool that `name` in a rule means now.
pub fn current_name(name: &str) -> &str {
    REPLACED
        .iter()
        .find(|(old, _)| *old == name)
        .map_or(name, |(_, new)| new)
}

/// Whether `name` is not that of a tool that is gone.
pub fn is_current_name(name: &str) -> bool {
    current_name(name) == name
}

/// The tools a configured `name` reaches: a bundle's label reaches its
/// members (translated to current names), and if `name` itself names a tool —
/// directly or as a replaced tool such as `file_search` or `file_list` — it
/// reaches that tool as well.
pub fn expands_name(
    name: &str,
    bundle_members: Option<&[String]>,
    is_tool: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut reached = Vec::new();
    let own = current_name(name);
    let include_own = bundle_members.is_none()
        || is_tool(own)
        || operation::grants().any(|grant| grant.names().any(|alias| alias == own));
    for member in bundle_members
        .unwrap_or_default()
        .iter()
        .map(String::as_str)
        .chain(include_own.then_some(own))
    {
        let member = current_name(member);
        for key in operation::keys(member) {
            if !reached.iter().any(|existing| existing == key) {
                reached.push(key.to_owned());
            }
        }
    }
    reached
}

/// The names of the tools that `tool` replaced.
fn old_names_of(tool: &str) -> impl Iterator<Item = &str> {
    REPLACED
        .iter()
        .filter(move |(_, new)| *new == tool)
        .map(|(old, _)| *old)
}

/// Joining tools must not give an existing denial pattern new reach.
/// Only whole-tool replacements carry patterns across names.
fn pattern_names(tool: &str) -> impl Iterator<Item = &str> {
    std::iter::once(tool).chain(old_names_of(tool))
}

/// Exact rules and literal bundle members can also name a joined tool.
fn names_of(tool: &str) -> impl Iterator<Item = &str> {
    pattern_names(tool).chain(
        operation::grant(tool)
            .into_iter()
            .flat_map(|grant| grant.aliases.iter().copied()),
    )
}

/// The tools whose work `tool` does besides, under another rule's name.
fn also_does(tool: &str) -> &'static [&'static str] {
    if tool == READ_ONLY_SHELL {
        &["file_read", "file_list"]
    } else {
        &[]
    }
}

/// The tools that a grant of `tool` brings with it.
pub fn brings(tool: &str) -> &'static [&'static str] {
    if FILE_TOOLS.contains(&tool) {
        &[READ_ONLY_SHELL, LISTING_SHELL]
    } else if tool == crate::delegate::DELEGATE_TOOL_NAME {
        DELEGATE_CONTROL_TOOLS
    } else {
        &[]
    }
}

/// Whether an allow list names a tool, by its name, by a wildcard or by a
/// bundle that holds it. `bundle_contains` says whether the bundle an entry
/// names holds a tool. [`grants`] says whether an agent has it.
fn allows_name(
    allow: &[String],
    tool_name: &str,
    bundle_contains: impl Fn(&str, &str) -> bool,
) -> bool {
    if operation::named_only(tool_name) {
        return allow
            .iter()
            .any(|entry| entry == tool_name || bundle_contains(entry, tool_name));
    }
    allow.iter().any(|entry| {
        entry == "*"
            || names_of(tool_name).any(|name| entry == name || bundle_contains(entry, name))
    })
}

/// Whether an allow list gives an agent a tool: it names the tool, or one that
/// brings it. A tool that `deny` names brings nothing.
pub fn grants(
    allow: &[String],
    deny: &[String],
    tool_name: &str,
    bundle_contains: impl Fn(&str, &str) -> bool,
) -> bool {
    allows_name(allow, tool_name, &bundle_contains)
        || BRINGER_TOOLS.iter().any(|tool| {
            brings(tool).contains(&tool_name)
                && allows_name(allow, tool, &bundle_contains)
                && !denies_name(deny, tool, &bundle_contains)
        })
}

/// Whether a deny list names a tool, by its name, by a bundle or by a glob
/// pattern that matches it. [`withholds`] says whether an agent is without it.
pub fn denies_name(
    deny: &[String],
    tool_name: &str,
    bundle_contains: impl Fn(&str, &str) -> bool,
) -> bool {
    deny.iter().any(|entry| {
        names_of(tool_name).any(|name| entry == name || bundle_contains(entry, name))
            || (entry.contains(['*', '?', '['])
                && glob::Pattern::new(entry).is_ok_and(|pattern| {
                    pattern_names(tool_name).any(|name| pattern.matches(name))
                }))
    })
}

/// Whether a deny list keeps `tool_name` from an agent with this allow list.
///
/// A denied tool is withheld whatever grants it. So is a tool that does the
/// work of a denied one, or denying `file_read` would leave an agent a shell
/// that reads files — including under `*`. The exception is an agent whose
/// rules explicitly name the tool itself or the tool it replaced (`file_search`
/// or `shell_read_only`).
pub fn withholds(
    allow: &[String],
    deny: &[String],
    tool_name: &str,
    bundle_contains: impl Fn(&str, &str) -> bool,
) -> bool {
    let explicitly_allowed = || {
        allow.iter().any(|entry| {
            names_of(tool_name).any(|name| entry == name || bundle_contains(entry, name))
        })
    };
    denies_name(deny, tool_name, &bundle_contains)
        || (also_does(tool_name)
            .iter()
            .any(|name| denies_name(deny, name, &bundle_contains))
            && !explicitly_allowed())
        || (DELEGATE_CONTROL_TOOLS.contains(&tool_name)
            && denies_name(deny, crate::delegate::DELEGATE_TOOL_NAME, &bundle_contains)
            && !explicitly_allowed())
}

/// Whether `tool_name` is permitted by `allow`, `deny` and `bundle_contains`:
/// granted and not withheld.
pub fn permits(
    allow: &[String],
    deny: &[String],
    tool_name: &str,
    bundle_contains: impl Fn(&str, &str) -> bool,
) -> bool {
    !withholds(allow, deny, tool_name, &bundle_contains)
        && grants(allow, deny, tool_name, &bundle_contains)
}

/// The approval rule gating `tool_name` under `require_approval`, if any.
///
/// A rule naming `tool_name` (or an old name it replaced, directly or via a
/// bundle) takes precedence over one naming a tool whose work `tool_name` also
/// does. Pass `include_also_does = false` when `require_approval` has already
/// been expanded per tool.
pub fn approval_rule<'a>(
    require_approval: &'a [RequireApprovalEntry],
    tool_name: &str,
    bundle_contains: impl Fn(&str, &str) -> bool,
    include_also_does: bool,
) -> Option<&'a RequireApprovalEntry> {
    if let Some(direct) = require_approval.iter().find(|entry| {
        names_of(tool_name)
            .any(|name| entry.tool_name == name || bundle_contains(&entry.tool_name, name))
    }) {
        return Some(direct);
    }
    if !include_also_does {
        return None;
    }
    require_approval.iter().find(|entry| {
        also_does(tool_name)
            .iter()
            .flat_map(|name| [*name, current_name(name)])
            .any(|name| entry.tool_name == name || bundle_contains(&entry.tool_name, name))
    })
}

/// Check whether `tool_name` is permitted by `config`.
///
/// Returns `Ok(PermissionCheckResult)` if the tool is allowed (with or without
/// a required approval gate), or `Err(ToolError::PermissionDenied)` with the
/// appropriate [`PermissionDeniedReason`] if denied.
///
/// Resolution rules (applied in strict order):
///
/// 1. **Deny wins**: a name, bundle or glob pattern that [`withholds`]
///    `tool_name` returns `ExplicitlyDenied`.
/// 2. **Establish grant**: wildcard, direct, and bundle-expanded `allow`
///    entries grant the tool, as does one for a tool that brings it
///    ([`grants`]). If none match, return `NotAllowed`.
/// 3. **Require-approval**: if the granted tool matches any `require_approval`
///    entry (directly or via bundle expansion), or — for unexpanded configs —
///    does the work of one that does, return `RequiresApproval`.
/// 4. **Allow**: return `Allowed`.
pub fn check_permission(
    config: &PermissionConfig,
    tool_name: &str,
) -> Result<PermissionCheckResult, ToolError> {
    let in_bundle = |entry: &str, tool: &str| {
        config
            .bundles
            .get(entry)
            .is_some_and(|members| members.iter().any(|name| name == tool))
    };
    if withholds(&config.allow, &config.deny, tool_name, in_bundle) {
        return Err(ToolError::PermissionDenied {
            name: tool_name.to_string(),
            reason: PermissionDeniedReason::ExplicitlyDenied,
        });
    }

    let granted = grants(&config.allow, &config.deny, tool_name, in_bundle);
    if !granted {
        return Err(ToolError::PermissionDenied {
            name: tool_name.to_string(),
            reason: PermissionDeniedReason::NotAllowed,
        });
    }

    // Rule 3: require_approval — direct match takes precedence over a rule on
    // another tool whose work `tool_name` also does.
    if let Some(entry) = approval_rule(
        &config.require_approval,
        tool_name,
        in_bundle,
        !config.resolved_approvals,
    ) {
        return Ok(PermissionCheckResult::RequiresApproval {
            timeout_secs: entry.timeout_secs,
            timeout_policy: entry.timeout_policy.clone(),
        });
    }

    // Rule 4: granted and not gated.
    Ok(PermissionCheckResult::Allowed)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use swage_core::{PermissionDeniedReason, ToolError};

    use super::{PermissionCheckResult, PermissionConfig, RequireApprovalEntry, check_permission};

    // -- Default-deny ---------------------------------------------------------

    #[test]
    fn empty_config_denies_all() {
        let cfg = PermissionConfig::default();
        let err = check_permission(&cfg, "shell").unwrap_err();
        match err {
            ToolError::PermissionDenied { name, reason } => {
                assert_eq!(name, "shell");
                assert_eq!(reason, PermissionDeniedReason::NotAllowed);
            }
            other => panic!("expected PermissionDenied, got: {other:?}"),
        }
    }

    #[test]
    fn unlisted_tool_not_allowed_reason() {
        let cfg = PermissionConfig {
            allow: vec!["file_read".into()],
            deny: vec![],
            bundles: HashMap::new(),
            require_approval: vec![],
            ..Default::default()
        };
        let err = check_permission(&cfg, "shell").unwrap_err();
        match err {
            ToolError::PermissionDenied { name, reason } => {
                assert_eq!(name, "shell");
                assert_eq!(reason, PermissionDeniedReason::NotAllowed);
            }
            other => panic!("expected PermissionDenied, got: {other:?}"),
        }
    }

    // -- Direct allow ---------------------------------------------------------

    #[test]
    fn direct_allow_permits_tool() {
        let cfg = PermissionConfig {
            allow: vec!["shell".into()],
            deny: vec![],
            bundles: HashMap::new(),
            require_approval: vec![],
            ..Default::default()
        };
        assert!(check_permission(&cfg, "shell").is_ok());
    }

    // -- Wildcard -------------------------------------------------------------

    #[test]
    fn wildcard_grants_ordinary_tools() {
        let cfg = PermissionConfig {
            allow: vec!["*".into()],
            deny: vec![],
            bundles: HashMap::new(),
            require_approval: vec![],
            ..Default::default()
        };
        assert!(check_permission(&cfg, "shell").is_ok());
        assert!(check_permission(&cfg, "web_search").is_ok());
        assert!(check_permission(&cfg, "anything_at_all").is_ok());
    }

    #[test]
    fn a_wildcard_omits_cross_topic_workflow_access_and_respects_denials() {
        let mut permissions = PermissionConfig {
            allow: vec!["*".into()],
            ..Default::default()
        };
        for resource in crate::configuration::RESOURCES {
            let name = resource.kind();
            assert_eq!(
                check_permission(&permissions, name).is_ok(),
                !matches!(name, "workflow" | "workflow_question"),
                "{name}"
            );
        }
        permissions.deny.push("security_settings".into());
        assert!(check_permission(&permissions, "security_settings").is_err());
    }

    #[test]
    fn denied_bundles_withhold_their_members_even_under_a_wildcard() {
        let config = PermissionConfig {
            allow: vec!["*".into()],
            deny: vec!["local".into()],
            bundles: [("local".into(), vec!["shell".into()])].into(),
            ..Default::default()
        };
        assert!(check_permission(&config, "shell").is_err());
    }

    #[test]
    fn deny_patterns_override_grants_and_approvals() {
        let permissions = PermissionConfig {
            allow: vec!["*".into()],
            deny: vec!["sh*".into()],
            require_approval: vec![RequireApprovalEntry {
                tool_name: "shell".into(),
                ..Default::default()
            }],
            ..Default::default()
        };

        assert!(matches!(
            check_permission(&permissions, "shell"),
            Err(ToolError::PermissionDenied {
                reason: PermissionDeniedReason::ExplicitlyDenied,
                ..
            })
        ));
        assert_eq!(
            check_permission(&permissions, "file_read").unwrap(),
            PermissionCheckResult::Allowed
        );
    }

    #[test]
    fn wildcard_with_deny_blocks_specific_tool() {
        let cfg = PermissionConfig {
            allow: vec!["*".into()],
            deny: vec!["shell".into()],
            bundles: HashMap::new(),
            require_approval: vec![],
            ..Default::default()
        };
        let err = check_permission(&cfg, "shell").unwrap_err();
        match err {
            ToolError::PermissionDenied { reason, .. } => {
                assert_eq!(reason, PermissionDeniedReason::ExplicitlyDenied);
            }
            other => panic!("expected PermissionDenied, got: {other:?}"),
        }
        // Other tools still allowed.
        assert!(check_permission(&cfg, "file_read").is_ok());
    }

    // -- Explicit deny --------------------------------------------------------

    #[test]
    fn deny_overrides_direct_allow() {
        let cfg = PermissionConfig {
            allow: vec!["shell".into()],
            deny: vec!["shell".into()],
            bundles: HashMap::new(),
            require_approval: vec![],
            ..Default::default()
        };
        let err = check_permission(&cfg, "shell").unwrap_err();
        match err {
            ToolError::PermissionDenied { reason, .. } => {
                assert_eq!(reason, PermissionDeniedReason::ExplicitlyDenied);
            }
            other => panic!("expected PermissionDenied, got: {other:?}"),
        }
    }

    // -- Bundle expansion -----------------------------------------------------

    #[test]
    fn bundle_allow_expands_to_member_tools() {
        let mut bundles = HashMap::new();
        bundles.insert(
            "filesystem".into(),
            vec!["file_read".into(), "file_write".into(), "url_fetch".into()],
        );
        let cfg = PermissionConfig {
            allow: vec!["filesystem".into()],
            deny: vec![],
            bundles,
            require_approval: vec![],
            ..Default::default()
        };
        assert!(check_permission(&cfg, "file_read").is_ok());
        assert!(check_permission(&cfg, "file_write").is_ok());
        assert!(check_permission(&cfg, "url_fetch").is_ok());
        // Tool outside the bundle must still be denied.
        assert!(check_permission(&cfg, "shell").is_err());
    }

    #[test]
    fn deny_overrides_bundle_allow() {
        let mut bundles = HashMap::new();
        bundles.insert(
            "filesystem".into(),
            vec!["file_read".into(), "file_write".into()],
        );
        let cfg = PermissionConfig {
            allow: vec!["filesystem".into()],
            deny: vec!["file_write".into()],
            bundles,
            require_approval: vec![],
            ..Default::default()
        };
        // file_read is in bundle and not denied.
        assert!(check_permission(&cfg, "file_read").is_ok());
        // file_write is in bundle but explicitly denied.
        let err = check_permission(&cfg, "file_write").unwrap_err();
        match err {
            ToolError::PermissionDenied { name, reason } => {
                assert_eq!(name, "file_write");
                assert_eq!(reason, PermissionDeniedReason::ExplicitlyDenied);
            }
            other => panic!("expected PermissionDenied, got: {other:?}"),
        }
    }

    // -- RequireApproval entries -------------------------------------------

    #[test]
    fn require_approval_without_allow_does_not_grant_tool() {
        let cfg = PermissionConfig {
            allow: vec![],
            deny: vec![],
            bundles: HashMap::new(),
            require_approval: vec![RequireApprovalEntry {
                tool_name: "shell".into(),
                timeout_secs: None,
                timeout_policy: None,
            }],
            ..Default::default()
        };
        assert!(matches!(
            check_permission(&cfg, "shell"),
            Err(ToolError::PermissionDenied {
                reason: PermissionDeniedReason::NotAllowed,
                ..
            })
        ));
    }

    #[test]
    fn require_approval_carries_timeout_secs() {
        let cfg = PermissionConfig {
            allow: vec!["shell".into()],
            deny: vec![],
            bundles: HashMap::new(),
            require_approval: vec![RequireApprovalEntry {
                tool_name: "shell".into(),
                timeout_secs: Some(120),
                timeout_policy: None,
            }],
            ..Default::default()
        };
        let result = check_permission(&cfg, "shell").unwrap();
        match result {
            PermissionCheckResult::RequiresApproval { timeout_secs, .. } => {
                assert_eq!(timeout_secs, Some(120));
            }
            other @ PermissionCheckResult::Allowed => {
                panic!("expected RequiresApproval, got: {other:?}");
            }
        }
    }

    #[test]
    fn require_approval_carries_timeout_policy() {
        use swage_core::ApprovalTimeoutPolicy;
        let cfg = PermissionConfig {
            allow: vec!["shell".into()],
            deny: vec![],
            bundles: HashMap::new(),
            require_approval: vec![RequireApprovalEntry {
                tool_name: "shell".into(),
                timeout_secs: None,
                timeout_policy: Some(ApprovalTimeoutPolicy::Interrupt),
            }],
            ..Default::default()
        };
        let result = check_permission(&cfg, "shell").unwrap();
        match result {
            PermissionCheckResult::RequiresApproval { timeout_policy, .. } => {
                assert_eq!(timeout_policy, Some(ApprovalTimeoutPolicy::Interrupt));
            }
            other @ PermissionCheckResult::Allowed => {
                panic!("expected RequiresApproval, got: {other:?}");
            }
        }
    }

    #[test]
    fn deny_overrides_require_approval() {
        // A tool listed in both deny and require_approval is denied — deny wins.
        let cfg = PermissionConfig {
            allow: vec!["shell".into()],
            deny: vec!["shell".into()],
            bundles: HashMap::new(),
            require_approval: vec![RequireApprovalEntry {
                tool_name: "shell".into(),
                timeout_secs: None,
                timeout_policy: None,
            }],
            ..Default::default()
        };
        let err = check_permission(&cfg, "shell").unwrap_err();
        match err {
            ToolError::PermissionDenied { reason, .. } => {
                assert_eq!(reason, PermissionDeniedReason::ExplicitlyDenied);
            }
            other => panic!("expected ExplicitlyDenied, got: {other:?}"),
        }
    }

    #[test]
    fn require_approval_bundle_expands_to_member_tools() {
        // Naming a bundle in require_approval expands to all its member tools.
        let mut bundles = HashMap::new();
        bundles.insert(
            "filesystem".into(),
            vec!["file_read".into(), "file_write".into()],
        );
        let cfg = PermissionConfig {
            allow: vec!["filesystem".into()],
            deny: vec![],
            bundles,
            require_approval: vec![RequireApprovalEntry {
                tool_name: "filesystem".into(),
                timeout_secs: Some(60),
                timeout_policy: None,
            }],
            ..Default::default()
        };
        let r1 = check_permission(&cfg, "file_read").unwrap();
        let r2 = check_permission(&cfg, "file_write").unwrap();
        assert!(matches!(
            r1,
            PermissionCheckResult::RequiresApproval {
                timeout_secs: Some(60),
                ..
            }
        ));
        assert!(matches!(
            r2,
            PermissionCheckResult::RequiresApproval {
                timeout_secs: Some(60),
                ..
            }
        ));
        // Tools outside the bundle are still denied.
        assert!(check_permission(&cfg, "shell").is_err());
    }

    // -- Tools that are gone, and tools that come with others -----------------

    fn rules(allow: &[&str], deny: &[&str], ask: &[&str]) -> PermissionConfig {
        let names = |list: &[&str]| list.iter().map(|name| (*name).to_owned()).collect();
        PermissionConfig {
            allow: names(allow),
            deny: names(deny),
            require_approval: ask
                .iter()
                .map(|name| RequireApprovalEntry {
                    tool_name: (*name).to_owned(),
                    timeout_secs: Some(9),
                    timeout_policy: None,
                })
                .collect(),
            // One of each old name, as a person may have grouped them.
            bundles: [
                ("listing".into(), vec!["file_list".into()]),
                ("searching".into(), vec!["file_search".into()]),
            ]
            .into(),
            ..Default::default()
        }
    }

    /// Whether an agent under the rules can list files, and search in them.
    fn lists_and_searches(rules: &PermissionConfig) -> (bool, bool) {
        let has = |tool| check_permission(rules, tool).is_ok();
        let searches = has("shell_read_only");
        (searches || has("shell_list_only"), searches)
    }

    /// The tools that listed and searched folders are gone. What an agent was
    /// allowed and denied by their names, it can and cannot do still.
    #[test]
    fn an_agent_keeps_the_looking_it_had_under_the_old_names() {
        for (allow, deny, expected) in [
            (vec!["file_list"], vec![], (true, false)),
            (vec!["file_search"], vec![], (true, true)),
            (vec!["listing"], vec![], (true, false)),
            (vec!["searching"], vec![], (true, true)),
            // A denial of one leaves the other.
            (vec!["file_list"], vec!["file_search"], (true, false)),
            (vec!["file_list"], vec!["file_read"], (true, false)),
            (vec!["file_search"], vec!["file_list"], (true, true)),
            (vec!["file_search"], vec!["file_read"], (true, true)),
            (vec!["searching"], vec!["file_read"], (true, true)),
            (
                vec!["file_list", "file_search"],
                vec!["file_search"],
                (true, false),
            ),
            (
                vec!["file_list", "file_search"],
                vec!["file_list"],
                (true, true),
            ),
            (vec!["*"], vec!["file_search"], (true, false)),
            (vec!["*"], vec!["searching"], (true, false)),
            (vec!["*"], vec!["file_list"], (false, false)),
            (vec!["*"], vec!["file_read"], (true, false)),
            (vec!["*", "file_search"], vec!["file_read"], (true, true)),
            (
                vec!["*", "shell_read_only"],
                vec!["file_read"],
                (true, true),
            ),
            (vec!["*", "searching"], vec!["file_read"], (true, true)),
            (vec!["shell_read_only"], vec!["file_read"], (true, true)),
            (vec!["*", "file_search"], vec!["file_list"], (true, true)),
            (
                vec!["*", "shell_read_only"],
                vec!["file_list"],
                (true, true),
            ),
            // And of both, or of the one it had, leaves neither.
            (vec!["*"], vec!["file_*"], (false, false)),
            (vec!["*"], vec!["listing", "searching"], (false, false)),
            (vec!["file_list"], vec!["file_list"], (false, false)),
            (vec!["file_search"], vec!["file_search"], (false, false)),
        ] {
            let rules = rules(&allow, &deny, &[]);
            assert_eq!(
                lists_and_searches(&rules),
                expected,
                "{allow:?} without {deny:?}"
            );
        }
    }

    #[test]
    fn a_review_asked_for_by_an_old_name_still_happens() {
        for (allow, ask, tool, waits) in [
            ("file_list", "file_list", "shell_list_only", true),
            ("file_search", "file_search", "shell_read_only", true),
            ("*", "searching", "shell_read_only", true),
            ("*", "listing", "shell_list_only", true),
            // What does the work of the tool the person is asked about waits
            // as that one does.
            ("file_search", "file_read", "shell_read_only", true),
            ("file_search", "file_list", "shell_read_only", true),
            ("file_list", "file_search", "shell_list_only", false),
            ("file_list", "file_read", "shell_list_only", false),
        ] {
            let checked = check_permission(&rules(&[allow], &[], &[ask]), tool).unwrap();
            let expected = if waits {
                PermissionCheckResult::RequiresApproval {
                    timeout_secs: Some(9),
                    timeout_policy: None,
                }
            } else {
                PermissionCheckResult::Allowed
            };
            assert_eq!(checked, expected, "{tool}, asking about {ask}");
        }
    }

    #[test]
    fn an_agent_that_works_with_files_has_a_shell_to_find_them_with() {
        for tool in ["file_read", "file_write", "file_edit"] {
            for (deny, expected) in [
                (vec![], (true, true)),
                // It is no way round what the person denied the agent.
                (vec!["file_search"], (true, false)),
                (vec!["file_list"], (false, false)),
                (vec!["shell_*"], (false, false)),
            ] {
                let rules = rules(&[tool], &deny, &[]);
                assert_eq!(
                    lists_and_searches(&rules),
                    expected,
                    "{tool} without {deny:?}"
                );
                assert!(check_permission(&rules, "shell").is_err(), "{tool}");
            }
            assert_eq!(
                lists_and_searches(&rules(&[tool], &[tool], &[])),
                (false, false),
                "{tool}, which the agent is denied, brings nothing"
            );
            assert!(matches!(
                check_permission(&rules(&[tool], &[], &["file_read"]), "shell_read_only").unwrap(),
                PermissionCheckResult::RequiresApproval { .. }
            ));
        }
        for (allow, deny, expected) in [
            (vec!["file_write"], vec!["file_read"], (true, false)),
            (
                vec!["file_read", "file_edit"],
                vec!["file_read"],
                (true, false),
            ),
            (vec!["url_fetch"], vec![], (false, false)),
        ] {
            assert_eq!(
                lists_and_searches(&rules(&allow, &deny, &[])),
                expected,
                "{allow:?} without {deny:?}"
            );
        }
    }

    #[test]
    fn an_agent_allowed_delegate_has_helper_control_tools_without_extra_approval() {
        // Allowing `delegate` brings both `delegate_wait` and `delegate_stop`.
        let allowed = rules(&["delegate"], &[], &[]);
        assert_eq!(
            check_permission(&allowed, "delegate_wait").unwrap(),
            PermissionCheckResult::Allowed
        );
        assert_eq!(
            check_permission(&allowed, "delegate_stop").unwrap(),
            PermissionCheckResult::Allowed
        );

        // Requiring approval on `delegate` gates starting a helper, not
        // waiting on or stopping one already started.
        let gated = rules(&["delegate"], &[], &["delegate"]);
        assert!(matches!(
            check_permission(&gated, "delegate").unwrap(),
            PermissionCheckResult::RequiresApproval { .. }
        ));
        assert_eq!(
            check_permission(&gated, "delegate_wait").unwrap(),
            PermissionCheckResult::Allowed
        );
        assert_eq!(
            check_permission(&gated, "delegate_stop").unwrap(),
            PermissionCheckResult::Allowed
        );

        // Denying `delegate` withholds helper controls even under `*`.
        let denied = rules(&["*"], &["delegate"], &[]);
        assert!(check_permission(&denied, "delegate_wait").is_err());
        assert!(check_permission(&denied, "delegate_stop").is_err());

        // Without `delegate`, neither control tool is granted.
        let unrelated = rules(&["file_read"], &[], &[]);
        assert!(check_permission(&unrelated, "delegate_wait").is_err());
        assert!(check_permission(&unrelated, "delegate_stop").is_err());
    }
}
