use std::sync::Arc;

use swage_storage::model::NewWorkspaceAttachment;
use uuid::Uuid;

use super::*;

use crate::test_support::MockStorage;
use crate::turn::{TrustedWorkspacePath, load_trusted_workspace_policy};

fn guidance_workspace(path: &std::path::Path, is_trusted: bool) -> TrustedWorkspacePath {
    TrustedWorkspacePath {
        path: path.to_path_buf(),
        is_trusted,
        can_read: true,
        can_write: false,
    }
}

/// Operator guidance reads the config root's AGENTS.md first, then a trusted
/// workspace's — global before workspace, each rule naming its source file.
#[test]
fn operator_guidance_reads_global_before_trusted_workspace() {
    let config_root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(config_root.path().join("AGENTS.md"), "GLOBAL GUIDANCE").unwrap();
    std::fs::write(workspace.path().join("AGENTS.md"), "WORKSPACE GUIDANCE").unwrap();

    let policy = TrustedWorkspacePolicy {
        read_only_limits: Vec::new(),
        remembered_locations: Vec::new(),
        active_workspace: Some(guidance_workspace(workspace.path(), true)),
        ..Default::default()
    };

    let rules = operator_guidance_rules(Some(config_root.path()), &policy);
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[0].content, "GLOBAL GUIDANCE");
    assert_eq!(rules[0].source_level, HierarchyLevel::Global);
    assert_eq!(rules[0].file_path, config_root.path().join("AGENTS.md"));
    assert_eq!(rules[1].content, "WORKSPACE GUIDANCE");
    assert_eq!(rules[1].source_level, HierarchyLevel::Topic);
    assert_eq!(rules[1].file_path, workspace.path().join("AGENTS.md"));
}

/// An untrusted workspace contributes nothing, even when its AGENTS.md
/// exists and the attachment is readable.
#[test]
fn operator_guidance_ignores_untrusted_workspace() {
    let config_root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(config_root.path().join("AGENTS.md"), "GLOBAL GUIDANCE").unwrap();
    std::fs::write(workspace.path().join("AGENTS.md"), "MUST NOT APPEAR").unwrap();

    let policy = TrustedWorkspacePolicy {
        read_only_limits: Vec::new(),
        remembered_locations: Vec::new(),
        active_workspace: Some(guidance_workspace(workspace.path(), false)),
        ..Default::default()
    };

    let rules = operator_guidance_rules(Some(config_root.path()), &policy);
    assert_eq!(
        rules.len(),
        1,
        "untrusted workspace must contribute nothing"
    );
    assert_eq!(rules[0].content, "GLOBAL GUIDANCE");
}

/// Absent guidance files are not an error: roots without AGENTS.md simply
/// contribute no rules, and a missing config root contributes nothing.
#[test]
fn operator_guidance_absent_files_contribute_nothing() {
    let config_root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();

    let policy = TrustedWorkspacePolicy {
        read_only_limits: Vec::new(),
        remembered_locations: Vec::new(),
        active_workspace: Some(guidance_workspace(workspace.path(), true)),
        ..Default::default()
    };

    assert!(operator_guidance_rules(Some(config_root.path()), &policy).is_empty());
    assert!(operator_guidance_rules(None, &policy).is_empty());
}

/// Trusted attachment grants contribute alongside the active workspace,
/// deduplicated by path, active workspace first.
#[test]
fn operator_guidance_includes_trusted_attachments_once() {
    let active = tempfile::tempdir().unwrap();
    let attachment = tempfile::tempdir().unwrap();
    std::fs::write(active.path().join("AGENTS.md"), "ACTIVE").unwrap();
    std::fs::write(attachment.path().join("AGENTS.md"), "ATTACHED").unwrap();

    let policy = TrustedWorkspacePolicy {
        read_only_limits: Vec::new(),
        remembered_locations: Vec::new(),
        active_workspace: Some(guidance_workspace(active.path(), true)),
        attachments: vec![
            guidance_workspace(active.path(), true),
            guidance_workspace(attachment.path(), true),
        ],
        ..Default::default()
    };

    let rules = operator_guidance_rules(None, &policy);
    let contents: Vec<&str> = rules.iter().map(|rule| rule.content.as_str()).collect();
    assert_eq!(contents, vec!["ACTIVE", "ATTACHED"]);
}

/// The trust gate holds through the real policy loader, not just
/// hand-built policy literals: two stored attachments differing only in
/// their trust bit produce guidance for the trusted one and nothing for
/// the untrusted one.
#[tokio::test]
async fn operator_guidance_honours_trust_from_stored_attachments() {
    let storage: Arc<dyn swage_storage::store::Storage> = Arc::new(MockStorage::new());
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("AGENTS.md"), "STORED GUIDANCE").unwrap();

    let mut rules_by_trust = Vec::new();
    for is_trusted in [false, true] {
        let topic_id = Uuid::new_v4();
        let attachment = storage
            .create_workspace_attachment(NewWorkspaceAttachment {
                topic_id,
                label: "workspace".into(),
                path: workspace.path().display().to_string(),
                permissions: vec!["read".into()],
                is_trusted,
            })
            .await
            .unwrap();

        let policy = load_trusted_workspace_policy(&storage, topic_id, Some(attachment.id)).await;
        rules_by_trust.push(operator_guidance_rules(None, &policy));
    }

    assert!(
        rules_by_trust[0].is_empty(),
        "an untrusted stored attachment must contribute no guidance"
    );
    assert_eq!(
        rules_by_trust[1].len(),
        1,
        "a trusted stored attachment must contribute its guidance"
    );
    assert_eq!(rules_by_trust[1][0].content, "STORED GUIDANCE");
}
