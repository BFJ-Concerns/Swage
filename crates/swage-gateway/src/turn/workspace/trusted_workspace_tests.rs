use swage_core::ScopeLocation;
use swage_storage::model::NewWorkspaceAttachment;

use super::*;

use crate::test_support::MockStorage;
use crate::turn::agent_workspace_from_policy;

#[tokio::test]
async fn a_restored_folder_is_used_without_reopening_settings() {
    let storage: Arc<dyn swage_storage::store::Storage> = Arc::new(MockStorage::new());
    let topic = Uuid::new_v4();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().canonicalize().unwrap().join("work");
    let attachment = storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: topic,
            label: "Work".into(),
            path: path.to_str().unwrap().into(),
            permissions: vec!["read".into()],
            is_trusted: true,
        })
        .await
        .unwrap();
    // Whatever the listing last recorded, the folder is looked at.
    storage
        .set_workspace_missing_state(attachment.id, true)
        .await
        .unwrap();
    assert!(
        !summarise_trusted_workspace_permissions(&storage, topic)
            .await
            .has_read
    );
    std::fs::create_dir(&path).unwrap();
    let restored = summarise_trusted_workspace_permissions(&storage, topic).await;
    assert!(restored.has_read);
    assert!(!restored.has_write);
}

/// The root of a turn whose folder has gone is the session's scratch folder,
/// and nothing is made where the folder was, though nothing has recorded it
/// as missing.
#[tokio::test]
async fn a_folder_that_has_gone_is_reported_missing_and_not_made_again() {
    let storage: Arc<dyn swage_storage::store::Storage> = Arc::new(MockStorage::new());
    let topic = Uuid::new_v4();
    let root = tempfile::tempdir().unwrap();
    let gone = root.path().join("project");
    let kept = root.path().join("reference");
    std::fs::create_dir(&kept).unwrap();
    let mut ids = Vec::new();
    for (label, path) in [("Project", &gone), ("Reference", &kept)] {
        let attachment = storage
            .create_workspace_attachment(NewWorkspaceAttachment {
                topic_id: topic,
                label: label.into(),
                path: path.to_string_lossy().into_owned(),
                permissions: vec!["read".into(), "write".into()],
                is_trusted: true,
            })
            .await
            .unwrap();
        assert!(!attachment.is_missing);
        ids.push(attachment.id);
    }

    let policy = load_trusted_workspace_policy(&storage, topic, Some(ids[0])).await;
    assert_eq!(
        policy.missing,
        [MissingWorkspace {
            label: "Project".into(),
            path: gone.clone(),
            leads_to: None,
            is_working_folder: true,
        }]
    );
    let data = root.path().join("data");
    let (working, allowed) =
        agent_workspace_from_policy(&data, &policy, &ScopeLocation::General, Uuid::new_v4());
    assert!(
        working.starts_with(&data) && working.is_dir(),
        "{working:?}"
    );
    assert_eq!(allowed, [working, kept]);
    assert!(!gone.exists(), "a turn made the missing folder again");
}

#[tokio::test]
async fn workspace_summary_is_empty_when_no_attachments_exist() {
    let storage: Arc<dyn swage_storage::store::Storage> = Arc::new(MockStorage::new());
    let topic_id = Uuid::new_v4();

    let summary = summarise_trusted_workspace_permissions(&storage, topic_id).await;

    assert!(!summary.has_read);
    assert!(!summary.has_write);
}

#[tokio::test]
async fn workspace_summary_ignores_untrusted_attachments() {
    let folder = tempfile::tempdir().unwrap();
    let storage: Arc<dyn swage_storage::store::Storage> = Arc::new(MockStorage::new());
    let topic_id = Uuid::new_v4();
    storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id,
            label: "untrusted".into(),
            path: folder.path().to_string_lossy().into_owned(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: false,
        })
        .await
        .unwrap();

    let summary = summarise_trusted_workspace_permissions(&storage, topic_id).await;

    assert!(
        !summary.has_read,
        "untrusted attachment must not grant read"
    );
    assert!(
        !summary.has_write,
        "untrusted attachment must not grant write"
    );
}

#[tokio::test]
async fn workspace_summary_combines_grants_across_trusted_attachments() {
    let second = tempfile::tempdir().unwrap();
    let folder = tempfile::tempdir().unwrap();
    let storage: Arc<dyn swage_storage::store::Storage> = Arc::new(MockStorage::new());
    let topic_id = Uuid::new_v4();
    storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id,
            label: "read-only".into(),
            path: folder.path().to_string_lossy().into_owned(),
            permissions: vec!["read".into()],
            is_trusted: true,
        })
        .await
        .unwrap();
    storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id,
            label: "write-only".into(),
            path: second.path().to_string_lossy().into_owned(),
            permissions: vec!["write".into()],
            is_trusted: true,
        })
        .await
        .unwrap();

    let summary = summarise_trusted_workspace_permissions(&storage, topic_id).await;

    assert!(summary.has_read);
    assert!(summary.has_write);
}

#[tokio::test]
async fn workspace_summary_only_aggregates_target_topic() {
    let folder = tempfile::tempdir().unwrap();
    let storage: Arc<dyn swage_storage::store::Storage> = Arc::new(MockStorage::new());
    let target_topic = Uuid::new_v4();
    let other_topic = Uuid::new_v4();
    storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: other_topic,
            label: "other".into(),
            path: folder.path().to_string_lossy().into_owned(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        })
        .await
        .unwrap();

    let summary = summarise_trusted_workspace_permissions(&storage, target_topic).await;

    assert!(!summary.has_read);
    assert!(!summary.has_write);
}

#[tokio::test]
async fn active_workspace_file_access_tracks_trust_and_revocation() {
    use crate::tool::Tool;
    let storage: Arc<dyn swage_storage::store::Storage> = Arc::new(MockStorage::new());
    let workspace = tempfile::tempdir().unwrap();
    let config_root = tempfile::tempdir().unwrap();
    let file = workspace.path().join("private.txt");
    std::fs::write(&file, "workspace-only-content").unwrap();
    let topic_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    let attachment = storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id,
            label: "workspace".into(),
            path: workspace.path().display().to_string(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: false,
        })
        .await
        .unwrap();
    storage
        .set_topic_default_workspace(topic_id, Some(attachment.id))
        .await
        .unwrap();

    for is_trusted in [false, true, false] {
        let stored = storage
            .set_workspace_trust(attachment.id, is_trusted)
            .await
            .unwrap();
        assert_eq!(stored.permissions, vec!["read", "write"]);
        for selected in [None, Some(attachment.id)] {
            let policy = load_trusted_workspace_policy(&storage, topic_id, selected).await;
            let (root, paths) = agent_workspace_from_policy(
                config_root.path(),
                &policy,
                &ScopeLocation::General,
                session_id,
            );
            let mut context =
                swage_tool::context::MockToolContext::new("reader", session_id.to_string());
            context.working_directory = root;
            context.allowed_paths = paths;
            let result = crate::tool::file_read::FileReadTool {
                max_output_bytes: 1024,
            }
            .execute(serde_json::json!({"path": file}), &context)
            .await;
            if is_trusted {
                assert!(
                    result
                        .unwrap()
                        .to_string()
                        .contains("workspace-only-content")
                );
            } else {
                assert!(
                    matches!(
                        result,
                        Err(swage_core::ToolError::RequiresLocationApproval { .. })
                    ),
                    "untrusted default or selected workspace must not grant file access: {result:?}"
                );
                assert!(policy.active_workspace.is_none());
            }
        }
    }
}

/// A folder replaced by a link, or reached through one put above it, grants
/// nothing where the link leads, and the folder put back is used again.
#[cfg(unix)]
#[tokio::test]
async fn a_folder_replaced_by_a_link_grants_nothing_where_it_leads() {
    use std::os::unix::fs::symlink;

    let storage: Arc<dyn swage_storage::store::Storage> = Arc::new(MockStorage::new());
    let topic = Uuid::new_v4();
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let work = root.join("work");
    let project = work.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(root.join("private/project")).unwrap();
    let id = storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: topic,
            label: "Project".into(),
            path: project.to_string_lossy().into_owned(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        })
        .await
        .unwrap()
        .id;
    let policy = || load_trusted_workspace_policy(&storage, topic, Some(id));
    let leads_to = |place: PathBuf| {
        [MissingWorkspace {
            label: "Project".into(),
            path: project.clone(),
            leads_to: Some(place),
            is_working_folder: true,
        }]
    };
    assert!(policy().await.permissions.has_write);

    let aside = root.join("aside");
    std::fs::rename(&project, &aside).unwrap();
    symlink(root.join("private"), &project).unwrap();
    let replaced = policy().await;
    assert_eq!(replaced.missing, leads_to(root.join("private")));
    assert_eq!(replaced.active_workspace, None);
    assert_eq!(replaced.permissions, WorkspacePermissionSummary::default());

    std::fs::remove_file(&project).unwrap();
    std::fs::rename(&aside, &project).unwrap();
    assert!(policy().await.missing.is_empty());

    std::fs::rename(&work, &aside).unwrap();
    symlink(root.join("private"), &work).unwrap();
    let above = policy().await;
    assert_eq!(above.missing, leads_to(root.join("private/project")));
    assert_eq!(above.active_workspace, None);
}
