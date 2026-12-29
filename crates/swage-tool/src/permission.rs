//! Permission resolver — per-agent allow/deny enforcement for tool access.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use swage_core::{ApprovalTimeoutPolicy, PermissionDeniedReason, ToolError};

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
}

// ---------------------------------------------------------------------------
// check_permission
// ---------------------------------------------------------------------------

/// The shell that reads files and changes none.
pub const READ_ONLY_SHELL: &str = "shell_read_only";

/// Tools that are gone, each with the one that does its work now. A rule a
/// person wrote with the old name holds for the new one.
const REPLACED: &[(&str, &str)] = &[
    ("file_list", READ_ONLY_SHELL),
    ("file_search", READ_ONLY_SHELL),
];

/// Tools whose grant brings the read-only shell: whoever works with files can
/// find them.
const FILE_TOOLS: &[&str] = &["file_read", "file_write", "file_edit"];

/// The tool that `name` in a rule means now.
pub fn current_name(name: &str) -> &str {
    REPLACED
        .iter()
        .find(|(old, _)| *old == name)
        .map_or(name, |(_, new)| new)
}

/// The names that stand for `tool` in a rule: its own, and those of the tools
/// it replaced.
fn names_of(tool: &str) -> impl Iterator<Item = &str> {
    std::iter::once(tool).chain(
        REPLACED
            .iter()
            .filter(move |(_, new)| *new == tool)
            .map(|(old, _)| *old),
    )
}

/// The tools whose grant brings `tool` with it.
fn brought_by(tool: &str) -> &'static [&'static str] {
    if tool == READ_ONLY_SHELL {
        FILE_TOOLS
    } else {
        &[]
    }
}

/// The names that hold `tool` back in a rule: those that stand for it, and
/// for the read-only shell the tool that reads files, since a shell would
/// otherwise read what that one may not.
fn held_back_by(tool: &str) -> impl Iterator<Item = &str> {
    names_of(tool).chain((tool == READ_ONLY_SHELL).then_some("file_read"))
}

/// The tool that a grant of `tool` brings with it.
pub fn brings(tool: &str) -> Option<&'static str> {
    FILE_TOOLS.contains(&tool).then_some(READ_ONLY_SHELL)
}

/// Whether an allow list grants a tool: by its name, by a wildcard, by a
/// bundle that holds it, or with a tool that brings it. `bundle_contains`
/// says whether the bundle an entry names holds a tool.
pub fn allows_name(
    allow: &[String],
    tool_name: &str,
    bundle_contains: impl Fn(&str, &str) -> bool,
) -> bool {
    allow.iter().any(|entry| {
        entry == "*"
            || names_of(tool_name)
                .chain(brought_by(tool_name).iter().copied())
                .any(|name| entry == name || bundle_contains(entry, name))
    })
}

/// Whether a deny list withholds a tool, by its name, by a bundle or by a glob
/// pattern that matches it.
pub fn denies_name(
    deny: &[String],
    tool_name: &str,
    bundle_contains: impl Fn(&str, &str) -> bool,
) -> bool {
    deny.iter().any(|entry| {
        let pattern = entry
            .contains(['*', '?', '['])
            .then(|| glob::Pattern::new(entry).ok())
            .flatten();
        held_back_by(tool_name).any(|name| {
            entry == name
                || bundle_contains(entry, name)
                || pattern
                    .as_ref()
                    .is_some_and(|pattern| pattern.matches(name))
        })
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
/// 1. **Deny wins**: a name, bundle or glob pattern matching `tool_name` returns
///    `ExplicitlyDenied`.
/// 2. **Establish grant**: wildcard, direct, and bundle-expanded `allow`
///    entries grant the tool. If none match, return `NotAllowed`.
/// 3. **Require-approval**: if the granted tool matches any `require_approval`
///    entry (directly or via bundle expansion), return `RequiresApproval`.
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
    if denies_name(&config.deny, tool_name, in_bundle) {
        return Err(ToolError::PermissionDenied {
            name: tool_name.to_string(),
            reason: PermissionDeniedReason::ExplicitlyDenied,
        });
    }

    let granted = allows_name(&config.allow, tool_name, in_bundle);
    if !granted {
        return Err(ToolError::PermissionDenied {
            name: tool_name.to_string(),
            reason: PermissionDeniedReason::NotAllowed,
        });
    }

    // Rule 3: require_approval — check direct match and bundle expansion.
    for entry in &config.require_approval {
        if held_back_by(tool_name)
            .any(|name| entry.tool_name == name || in_bundle(&entry.tool_name, name))
        {
            return Ok(PermissionCheckResult::RequiresApproval {
                timeout_secs: entry.timeout_secs,
                timeout_policy: entry.timeout_policy.clone(),
            });
        }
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
        };
        assert!(check_permission(&cfg, "shell").is_ok());
        assert!(check_permission(&cfg, "web_search").is_ok());
        assert!(check_permission(&cfg, "anything_at_all").is_ok());
    }

    #[test]
    fn a_wildcard_reaches_every_tool_and_a_denial_still_withholds_one() {
        let mut permissions = PermissionConfig {
            allow: vec!["*".into()],
            ..Default::default()
        };
        for resource in crate::configuration::RESOURCES {
            assert!(check_permission(&permissions, resource.kind()).is_ok());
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

    /// The tools that listed and searched folders are gone. Whatever an agent
    /// or an installation says of them by name holds for the read-only shell.
    #[test]
    fn a_rule_written_with_a_name_that_is_gone_holds_for_what_replaced_it() {
        for old in ["file_list", "file_search"] {
            let mut rules = PermissionConfig {
                allow: vec![old.into()],
                ..Default::default()
            };
            assert_eq!(
                check_permission(&rules, "shell_read_only").unwrap(),
                PermissionCheckResult::Allowed
            );
            assert!(check_permission(&rules, "shell").is_err(), "{old}");

            rules.require_approval = vec![RequireApprovalEntry {
                tool_name: old.into(),
                timeout_secs: Some(9),
                timeout_policy: None,
            }];
            assert_eq!(
                check_permission(&rules, "shell_read_only").unwrap(),
                PermissionCheckResult::RequiresApproval {
                    timeout_secs: Some(9),
                    timeout_policy: None,
                }
            );

            for denied in [old, "file_*"] {
                rules.allow = vec!["*".into()];
                rules.deny = vec![denied.into()];
                assert!(
                    check_permission(&rules, "shell_read_only").is_err(),
                    "{denied}"
                );
            }

            rules.allow = vec!["looking".into()];
            rules.deny = Vec::new();
            rules.bundles = [("looking".into(), vec![old.into()])].into();
            assert!(check_permission(&rules, "shell_read_only").is_ok());
        }
    }

    #[test]
    fn an_agent_that_works_with_files_has_a_shell_to_find_them_with() {
        for tool in ["file_read", "file_write", "file_edit"] {
            let mut rules = PermissionConfig {
                allow: vec![tool.into()],
                ..Default::default()
            };
            assert!(
                check_permission(&rules, "shell_read_only").is_ok(),
                "{tool}"
            );
            assert!(check_permission(&rules, "shell").is_err(), "{tool}");
            // Nothing that keeps an agent from reading files, or has it ask
            // first, is got round by that shell.
            for denied in ["shell_*", "file_read"] {
                rules.deny = vec![denied.into()];
                assert!(
                    check_permission(&rules, "shell_read_only").is_err(),
                    "{tool} {denied}"
                );
            }
            rules.deny.clear();
            rules.require_approval = vec![RequireApprovalEntry {
                tool_name: "file_read".into(),
                timeout_secs: None,
                timeout_policy: None,
            }];
            assert!(matches!(
                check_permission(&rules, "shell_read_only").unwrap(),
                PermissionCheckResult::RequiresApproval { .. }
            ));
        }
        let without_files = PermissionConfig {
            allow: vec!["url_fetch".into()],
            ..Default::default()
        };
        assert!(check_permission(&without_files, "shell_read_only").is_err());
    }
}
