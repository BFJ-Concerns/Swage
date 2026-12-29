use swage_protocol::client::question::{QuestionPlace, QuestionSubject, RememberedFor};

use super::*;

use crate::test_support::WorkingDirReadTool;
use crate::tool::ToolDispatcher;
use crate::turn::test_support::{answers_at, location_question, tool_question};

fn registered_remote_host(
    capabilities: Vec<String>,
    workspace_roots: Vec<std::path::PathBuf>,
) -> crate::device::RegisteredDevice {
    crate::device::RegisteredDevice {
        device_id: "device-a".into(),
        label: None,
        kind: crate::device::DeviceKind::AttachedDevice,
        shared_token_secret_ref: Some("secret://device/device-a".into()),
        workspace_root: workspace_roots
            .first()
            .cloned()
            .unwrap_or_else(|| std::path::PathBuf::from("/tmp")),
        workspace_roots,
        capabilities,
        registered_at: chrono::Utc::now(),
    }
}

#[test]
fn gateway_advertisement_filter_hides_tools_absent_from_remote_host_capabilities() {
    let workspace = tempfile::TempDir::new().expect("workspace");
    let agent_config = AgentConfig::new("agent")
        .with_workspace(workspace.path(), vec![workspace.path().to_path_buf()]);
    let host = registered_remote_host(
        vec!["other_tool".into()],
        vec![workspace.path().to_path_buf()],
    );
    let filter = build_gateway_advertisement_filter(Some(&host), &agent_config)
        .expect("remote host should produce an advertisement filter");

    assert!(
        !filter(&WorkingDirReadTool),
        "tools the selected remote host cannot execute must not be advertised"
    );
}

#[test]
fn gateway_advertisement_filter_keeps_remote_capability_with_matching_workspace() {
    let workspace = tempfile::TempDir::new().expect("workspace");
    let agent_config = AgentConfig::new("agent")
        .with_workspace(workspace.path(), vec![workspace.path().to_path_buf()]);
    let host = registered_remote_host(
        vec!["working_dir_read".into()],
        vec![workspace.path().to_path_buf()],
    );
    let filter = build_gateway_advertisement_filter(Some(&host), &agent_config)
        .expect("remote host should produce an advertisement filter");

    assert!(
        filter(&WorkingDirReadTool),
        "remote-capable tools inside the host workspace should remain advertised"
    );
}

// -----------------------------------------------------------------------
// Workspace permission gate
// -----------------------------------------------------------------------

/// Convenience for invoking the private build_permission_config from tests
/// without having to repeat the full ResolvedConfig wiring.
fn build_permission_config_for_test(config: &swage_config::ResolvedConfig) -> PermissionConfig {
    build_permission_config(
        config,
        config,
        &crate::question::SessionAnswers::default(),
        &swage_tool::registry::ToolRegistry::new(),
        &Default::default(),
    )
}

/// A shell waits for a yes under each name a person may have asked with for
/// the work it does, by itself or in a bundle.
#[test]
fn a_review_asked_for_before_the_shells_that_look_holds_for_them() {
    for (ask, reads_waits, lists_waits) in [
        ("file_list", true, true),
        ("file_search", true, false),
        ("file_read", true, false),
        ("listing", true, true),
        ("shell_list_only", true, true),
        ("shell_read_only", true, false),
        ("file_write", false, false),
    ] {
        let mut config = swage_config::ResolvedConfig::default();
        let permissions = &mut config.runtime.tools.permissions;
        permissions.allow = ["file_list", "file_search", "file_read"]
            .map(str::to_owned)
            .into();
        permissions.bundles = [("listing".into(), vec!["file_list".into()])].into();
        permissions.require_approval = vec![swage_config::model::RequireApprovalEntry::Simple(
            ask.into(),
        )];
        let permissions = build_permission_config_for_test(&config);
        let waits = |tool| {
            matches!(
                swage_tool::permission::check_permission(&permissions, tool),
                Ok(swage_tool::permission::PermissionCheckResult::RequiresApproval { .. })
            )
        };
        assert_eq!(
            (waits("shell_read_only"), waits("shell_list_only")),
            (reads_waits, lists_waits),
            "asked about {ask}"
        );
    }
}

/// A bundle that shares a replaced tool's name keeps both its own members and
/// the replacement tool, in allow rules and in approval rules.
#[test]
fn a_bundle_named_for_a_replaced_tool_keeps_its_members_and_the_replacement() {
    let tools: std::collections::BTreeSet<String> = [
        "web_search",
        "shell_read_only",
        "shell_list_only",
        "file_read",
    ]
    .map(str::to_owned)
    .into();
    for (bundle_name, replacement, reads_waits) in [
        ("file_search", "shell_read_only", true),
        ("file_list", "shell_list_only", true),
    ] {
        let mut config = swage_config::ResolvedConfig::default();
        let permissions = &mut config.runtime.tools.permissions;
        permissions.allow = vec![bundle_name.into()];
        permissions.bundles = [(bundle_name.into(), vec!["web_search".into()])].into();
        permissions.require_approval =
            vec![swage_config::model::RequireApprovalEntry::WithOptions(
                swage_config::model::RequireApprovalOptions {
                    tool: bundle_name.into(),
                    timeout: Some(23),
                    timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Interrupt),
                },
            )];
        let built = build_permission_config(
            &config,
            &config,
            &crate::question::SessionAnswers::default(),
            &swage_tool::registry::ToolRegistry::new(),
            &tools,
        );
        for tool in ["web_search", replacement] {
            assert_eq!(
                swage_tool::permission::check_permission(&built, tool).unwrap(),
                swage_tool::permission::PermissionCheckResult::RequiresApproval {
                    timeout_secs: Some(23),
                    timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Interrupt),
                },
                "bundle {bundle_name} -> {tool}"
            );
        }
        if reads_waits && replacement != "shell_read_only" {
            // Even without allowing shell_read_only, its review entry keeps the
            // bundle's wait and expiry when shell_list_only is reviewed.
            assert!(
                built
                    .require_approval
                    .iter()
                    .any(|entry| entry.tool_name == "shell_read_only"
                        && entry.timeout_secs == Some(23)
                        && entry.timeout_policy
                            == Some(swage_core::ApprovalTimeoutPolicy::Interrupt)),
                "bundle {bundle_name} should keep shell_read_only review: {:?}",
                built.require_approval
            );
        }
    }
}

/// Remembering a yes for one tool leaves a shell gated by the same rule asking
/// with the person's wait and expiry, while answering the shell lifts only it.
#[test]
fn remembered_yes_applies_to_each_tool_and_looking_shell_separately() {
    use crate::tool::looking_shell::{LookingShellTool, Sees};

    let place = QuestionPlace {
        session_id: Uuid::new_v4(),
        topic_id: None,
        ..Default::default()
    };
    let tool_cfg = swage_config::ToolConfig::default();
    let dispatcher = ToolDispatcher::allow_all([
        Arc::new(crate::tool::file_read::FileReadTool {
            max_output_bytes: 4096,
        }) as Arc<dyn Tool>,
        Arc::new(LookingShellTool::new(Sees::Contents, &tool_cfg)),
        Arc::new(LookingShellTool::new(Sees::Names, &tool_cfg)),
    ]);
    let registry = dispatcher.registry();
    let tool_names: std::collections::BTreeSet<String> =
        registry.list().into_iter().map(str::to_owned).collect();

    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.allow = vec!["file_read".into()];
    config.runtime.tools.permissions.require_approval =
        vec![swage_config::model::RequireApprovalEntry::WithOptions(
            swage_config::model::RequireApprovalOptions {
                tool: "file_read".into(),
                timeout: Some(42),
                timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Interrupt),
            },
        )];
    let expected_review = swage_tool::permission::PermissionCheckResult::RequiresApproval {
        timeout_secs: Some(42),
        timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Interrupt),
    };

    // Answering file_read leaves shell_read_only asking with the same timer.
    let answered_file_read = build_permission_config(
        &config,
        &config,
        &answers_at(
            &place,
            tool_question("file_read"),
            RememberedFor::Everywhere,
        ),
        registry,
        &tool_names,
    );
    assert_eq!(
        swage_tool::permission::check_permission(&answered_file_read, "file_read").unwrap(),
        swage_tool::permission::PermissionCheckResult::Allowed
    );
    assert_eq!(
        swage_tool::permission::check_permission(&answered_file_read, "shell_read_only").unwrap(),
        expected_review
    );

    // Answering shell_read_only lifts shell_read_only and leaves file_read asking.
    let answered_shell = build_permission_config(
        &config,
        &config,
        &answers_at(
            &place,
            tool_question("shell_read_only"),
            RememberedFor::Everywhere,
        ),
        registry,
        &tool_names,
    );
    assert_eq!(
        swage_tool::permission::check_permission(&answered_shell, "shell_read_only").unwrap(),
        swage_tool::permission::PermissionCheckResult::Allowed
    );
    assert_eq!(
        swage_tool::permission::check_permission(&answered_shell, "file_read").unwrap(),
        expected_review
    );

    // Answering shell_list_only under a file_list review leaves shell_read_only asking.
    let mut list_config = swage_config::ResolvedConfig::default();
    list_config.runtime.tools.permissions.allow = vec!["file_read".into()];
    list_config.runtime.tools.permissions.require_approval =
        vec![swage_config::model::RequireApprovalEntry::WithOptions(
            swage_config::model::RequireApprovalOptions {
                tool: "file_list".into(),
                timeout: Some(19),
                timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Interrupt),
            },
        )];
    let answered_list = build_permission_config(
        &list_config,
        &list_config,
        &answers_at(
            &place,
            tool_question("shell_list_only"),
            RememberedFor::Everywhere,
        ),
        registry,
        &tool_names,
    );
    assert_eq!(
        swage_tool::permission::check_permission(&answered_list, "shell_list_only").unwrap(),
        swage_tool::permission::PermissionCheckResult::Allowed
    );
    assert_eq!(
        swage_tool::permission::check_permission(&answered_list, "shell_read_only").unwrap(),
        swage_tool::permission::PermissionCheckResult::RequiresApproval {
            timeout_secs: Some(19),
            timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Interrupt),
        }
    );
}

/// A plugin's tool joins the registry only once a delegated agent's turn has
/// begun, after the approvals its calls meet are settled.
#[test]
fn an_approval_covers_a_tool_no_registry_holds_yet_whose_name_a_bundle_shares() {
    let mut config = swage_config::ResolvedConfig::default();
    let permissions = &mut config.runtime.tools.permissions;
    permissions.bundles = [("read_prefs".into(), vec!["file_read".into()])].into();
    permissions.require_approval = vec![swage_config::model::RequireApprovalEntry::Simple(
        "read_prefs".into(),
    )];
    let permissions = build_permission_config(
        &config,
        &config,
        &crate::question::SessionAnswers::default(),
        &swage_tool::registry::ToolRegistry::new(),
        &["read_prefs".to_owned()].into(),
    );
    for tool in ["read_prefs", "file_read"] {
        assert!(
            matches!(
                swage_tool::permission::check_permission(&permissions, tool),
                Ok(swage_tool::permission::PermissionCheckResult::RequiresApproval { .. })
            ),
            "{tool}"
        );
    }
}

/// A tool asked about one action at a time, as a tool acting on a page is.
struct PageActTool;

#[async_trait::async_trait]
impl Tool for PageActTool {
    fn name(&self) -> &str {
        "page_act"
    }
    fn description(&self) -> &str {
        "Acts on the page."
    }
    fn approval_action_argument(&self) -> Option<&str> {
        Some("action")
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {"action": {"enum": ["click", "type"]}},
            "required": ["action"]
        })
    }
    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        Ok(serde_json::Value::Null)
    }
}

#[test]
fn a_tool_asked_about_by_action_keeps_its_review_whatever_is_remembered_under_its_name() {
    let place = QuestionPlace {
        session_id: Uuid::new_v4(),
        topic_id: None,
        ..Default::default()
    };
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.require_approval =
        vec![swage_config::model::RequireApprovalEntry::Simple(
            "page_act".into(),
        )];
    let mut tools = swage_tool::registry::ToolRegistry::new();
    tools.register(Arc::new(PageActTool)).expect("registered");
    let reviews_with = |subject| {
        build_permission_config(
            &config,
            &config,
            &answers_at(&place, subject, RememberedFor::Everywhere),
            &tools,
            &Default::default(),
        )
        .require_approval
        .len()
    };

    // An answer for the whole tool lifts nothing: no call of this tool is
    // asked about as a whole.
    assert_eq!(reviews_with(tool_question("page_act")), 1);
    // Nor does an answer for one action, before a call names its action:
    // the call's own subject is weighed where the call is held.
    assert_eq!(
        reviews_with(QuestionSubject::ToolCall {
            tool: "page_act".into(),
            action: Some("click".into()),
        }),
        1
    );
}

#[test]
fn a_tool_allowed_for_a_topic_is_asked_about_in_every_other_topic() {
    let matching_topic_id = Uuid::new_v4();
    let tool: Arc<dyn Tool> = Arc::new(crate::tool::file_write::FileWriteTool);
    let dispatcher = ToolDispatcher::allow_all([tool]);
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.require_approval =
        vec![swage_config::model::RequireApprovalEntry::Simple(
            "file_write".into(),
        )];
    let remembered_for = RememberedFor::Topic {
        topic_id: matching_topic_id,
    };
    let permissions_at = |topic_id: Option<Uuid>| {
        let place = QuestionPlace {
            session_id: Uuid::new_v4(),
            topic_id,
            ..Default::default()
        };
        build_permission_config(
            &config,
            &config,
            &answers_at(&place, tool_question("file_write"), remembered_for.clone()),
            dispatcher.registry(),
            &Default::default(),
        )
    };

    assert!(
        permissions_at(Some(matching_topic_id))
            .require_approval
            .is_empty()
    );
    assert_eq!(
        permissions_at(Some(Uuid::new_v4())).require_approval.len(),
        1
    );
    assert_eq!(permissions_at(None).require_approval.len(), 1);
}

#[test]
fn a_tool_allowed_for_a_session_is_asked_about_in_every_other_session() {
    let granting_session_id = Uuid::new_v4();
    let tool: Arc<dyn Tool> = Arc::new(crate::tool::file_write::FileWriteTool);
    let dispatcher = ToolDispatcher::allow_all([tool]);
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.require_approval =
        vec![swage_config::model::RequireApprovalEntry::Simple(
            "file_write".into(),
        )];
    let remembered_for = RememberedFor::Session {
        session_id: granting_session_id,
    };
    let permissions_in = |session_id: Uuid| {
        let place = QuestionPlace {
            session_id,
            topic_id: None,
            ..Default::default()
        };
        build_permission_config(
            &config,
            &config,
            &answers_at(&place, tool_question("file_write"), remembered_for.clone()),
            dispatcher.registry(),
            &Default::default(),
        )
    };

    assert!(
        permissions_in(granting_session_id)
            .require_approval
            .is_empty()
    );
    assert_eq!(permissions_in(Uuid::new_v4()).require_approval.len(), 1);
}

#[test]
fn allowing_a_location_leaves_every_tool_gate_in_place() {
    let place = QuestionPlace {
        session_id: Uuid::new_v4(),
        topic_id: None,
        ..Default::default()
    };
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.require_approval =
        vec![swage_config::model::RequireApprovalEntry::Simple(
            "shell".into(),
        )];

    let permissions = build_permission_config(
        &config,
        &config,
        &answers_at(
            &place,
            location_question(std::path::Path::new("/srv/data"), LocationAccess::Read),
            RememberedFor::Everywhere,
        ),
        &swage_tool::registry::ToolRegistry::new(),
        &Default::default(),
    );

    assert_eq!(permissions.require_approval.len(), 1);
}

#[test]
fn permission_config_inherits_global_defaults_when_workspace_grants_are_missing() {
    let config = swage_config::ResolvedConfig::default();
    let policy = build_permission_config_for_test(&config);

    assert!(
        policy.deny.is_empty(),
        "missing topic workspace grants must inherit global permissions rather than denying"
    );
}

#[test]
fn permission_config_does_not_duplicate_already_denied_tools() {
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.deny = vec!["file_write".into()];

    let policy = build_permission_config_for_test(&config);

    let file_write_count = policy
        .deny
        .iter()
        .filter(|entry| entry.as_str() == "file_write")
        .count();
    assert_eq!(file_write_count, 1, "file_write should appear once in deny");
}
