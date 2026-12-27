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
    /// e.g. `"filesystem" → ["file_read", "file_write", "file_list", "file_search"]`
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

/// The tools a wildcard never grants: each takes a deliberate grant, by its
/// name or by a bundle that holds it. Both the live check and intersections
/// of worker grants use this list so narrowing cannot add authority.
///
/// - `security_settings` changes the security checks themselves.
/// - `turn_graph` can remove a plugin's veto hook, or replace the step that
///   judges a request the session's grants do not cover.
/// - `settings` saves the tool allow and deny lists and the bundles, and
///   chooses the model that judges such a request.
/// - `channel` issues the code that links a messaging account, which can
///   then talk to an agent as the person does.
/// - Each tool through which an agent stands in for the person in another
///   session ([`crate::configuration::STAND_INS`]).
/// - `secret` replaces the value of a credential the install sends and
///   revokes or restores one, so it chooses whose account a service is used
///   on and what a plugin or tool may read.
pub const EXPLICIT_GRANT_TOOLS: &[&str] = &[
    crate::configuration::SECURITY_SETTINGS.kind(),
    crate::configuration::TURN_GRAPH.kind(),
    crate::configuration::SETTINGS.kind(),
    crate::configuration::CHANNEL.kind(),
    crate::configuration::CONVERSATION_TURN.kind(),
    crate::configuration::PENDING_QUESTION.kind(),
    crate::configuration::SECRET.kind(),
    crate::configuration::WORKFLOW_QUESTION.kind(),
];

pub fn allows_name(
    allow: &[String],
    tool_name: &str,
    bundle_contains: impl Fn(&str) -> bool,
) -> bool {
    allow.iter().any(|entry| {
        if entry == "*" {
            !EXPLICIT_GRANT_TOOLS.contains(&tool_name)
        } else {
            entry == tool_name || bundle_contains(entry)
        }
    })
}

/// Whether a deny list withholds a tool, by its name, by a bundle or by a glob pattern
/// that matches it.
pub fn denies_name(
    deny: &[String],
    tool_name: &str,
    bundle_contains: impl Fn(&str) -> bool,
) -> bool {
    deny.iter().any(|entry| {
        entry == tool_name
            || bundle_contains(entry)
            || (entry.contains(['*', '?', '['])
                && glob::Pattern::new(entry).is_ok_and(|pattern| pattern.matches(tool_name)))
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
    let in_bundle = |entry: &str| {
        config
            .bundles
            .get(entry)
            .is_some_and(|members| members.iter().any(|name| name == tool_name))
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
        // Direct tool name match.
        if entry.tool_name == tool_name {
            return Ok(PermissionCheckResult::RequiresApproval {
                timeout_secs: entry.timeout_secs,
                timeout_policy: entry.timeout_policy.clone(),
            });
        }
        // Bundle expansion: the entry's tool_name may be a bundle label.
        if let Some(bundle_tools) = config.bundles.get(&entry.tool_name)
            && bundle_tools.iter().any(|t| t == tool_name)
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
    fn a_tool_that_can_loosen_what_holds_an_agent_back_requires_a_named_grant() {
        for name in ["security_settings", "turn_graph", "settings", "channel"] {
            a_named_grant_is_required_and_denials_honoured(name);
        }
        let wildcard = PermissionConfig {
            allow: vec!["*".into()],
            ..Default::default()
        };
        assert!(check_permission(&wildcard, "skill").is_ok());
    }

    fn a_named_grant_is_required_and_denials_honoured(name: &str) {
        let mut permissions = PermissionConfig {
            allow: vec!["*".into()],
            ..Default::default()
        };
        assert!(check_permission(&permissions, name).is_err());
        permissions.allow.push(name.into());
        assert!(check_permission(&permissions, name).is_ok());
        permissions.allow = vec!["configuration".into()];
        permissions
            .bundles
            .insert("configuration".into(), vec![name.into()]);
        assert!(check_permission(&permissions, name).is_ok());
        permissions.deny.push(name.into());
        assert!(check_permission(&permissions, name).is_err());
    }

    #[test]
    fn standing_in_for_the_person_takes_a_grant_made_by_name() {
        for resource in crate::configuration::STAND_INS {
            let name = resource.kind();
            assert!(super::EXPLICIT_GRANT_TOOLS.contains(&name), "{name}");
            let mut permissions = PermissionConfig {
                allow: vec!["*".into()],
                ..Default::default()
            };
            assert!(check_permission(&permissions, name).is_err(), "{name}");
            permissions.allow.push(name.into());
            assert!(check_permission(&permissions, name).is_ok(), "{name}");
        }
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
            vec!["file_read".into(), "file_write".into(), "file_list".into()],
        );
        let cfg = PermissionConfig {
            allow: vec!["filesystem".into()],
            deny: vec![],
            bundles,
            require_approval: vec![],
        };
        assert!(check_permission(&cfg, "file_read").is_ok());
        assert!(check_permission(&cfg, "file_write").is_ok());
        assert!(check_permission(&cfg, "file_list").is_ok());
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
}
