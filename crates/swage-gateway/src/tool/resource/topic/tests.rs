//! A topic created, changed, given a folder and deleted by an agent, as
//! the sidebar and the topic's settings page do it.

use serde_json::{Value, json};
use swage_core::{PermissionDeniedReason, ToolError};
use swage_protocol::client::permission::PermissionPreset;
use swage_tool::{
    permission::{PermissionCheckResult, PermissionConfig},
    session_policy::{CallEffect, SessionPolicy, TurnAttendance},
};

use super::super::tests::{context, resource_tool, sqlite_state_with_session};

#[test]
fn an_operation_that_goes_past_the_sandbox_admits() {
    let tool = resource_tool("topic");
    let cases = [
        (json!({"operation": "list_topics"}), CallEffect::Observe),
        (json!({"operation": "create_topic"}), CallEffect::Act),
        (json!({"operation": "list_directories"}), CallEffect::Admit),
        (
            json!({"operation": "list_directories", "explain": true}),
            CallEffect::Observe,
        ),
        (
            json!({"operation": "detach_topic_workspace"}),
            CallEffect::Act,
        ),
        (
            json!({"operation": "attach_topic_workspace"}),
            CallEffect::Admit,
        ),
        (
            json!({"operation": "update_topic_workspace_trust"}),
            CallEffect::Admit,
        ),
        (
            json!({"operation": "relink_topic_workspace"}),
            CallEffect::Admit,
        ),
    ];
    for (call, effect) in cases {
        assert_eq!(tool.effect(&call), effect, "{call}");
    }
}

#[test]
fn listing_folders_is_asked_about_and_refused_in_a_read_only_session() {
    let tool = resource_tool("topic");
    let grants = PermissionConfig {
        allow: vec!["topic".into()],
        ..PermissionConfig::default()
    };
    let check = |preset, call: Value| {
        SessionPolicy {
            preset,
            sandbox_enabled: true,
            skip_questions: false,
            allow_unanswered_unattended: false,
        }
        .check_call(
            &grants,
            tool.as_ref(),
            &call,
            TurnAttendance::Attended,
            true,
            |_| false,
        )
    };
    let listing = json!({"operation": "list_directories"});
    assert!(matches!(
        check(PermissionPreset::Workspace, listing.clone()),
        Ok(PermissionCheckResult::RequiresApproval { .. })
    ));
    assert!(matches!(
        check(PermissionPreset::ReadOnly, listing),
        Err(ToolError::PermissionDenied {
            reason: PermissionDeniedReason::ReadOnlySession,
            ..
        })
    ));
    assert!(matches!(
        check(
            PermissionPreset::ReadOnly,
            json!({"operation": "list_directories", "explain": true}),
        ),
        Ok(PermissionCheckResult::Allowed)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_creates_renames_gives_a_folder_to_and_deletes_a_topic() {
    let (state, session_id) = sqlite_state_with_session().await;
    let tool = resource_tool("topic");
    let context = context(&state, session_id);
    let call = |call: Value| {
        let tool = tool.clone();
        let context = context.clone();
        async move { tool.execute(call, &context).await }
    };

    let created = call(json!({"operation": "create_topic", "body": {"name": "Garden"}}))
        .await
        .expect("a topic is created");
    let topic_id = created["id"].as_str().expect("an id").to_owned();

    let renamed = call(json!({
        "operation": "update_topic",
        "path": {"id": topic_id},
        "body": {"name": "Allotment"},
    }))
    .await
    .expect("the topic is renamed");
    assert_eq!(renamed["name"], "Allotment");
    assert_eq!(renamed["slug"], created["slug"], "a rename keeps the slug");
    let events = state.storage.list_audit_events().await.unwrap();
    let rename = events
        .iter()
        .find(|event| event.entity_kind == "topic" && event.event_kind == "configuration_change")
        .expect("the rename is recorded");
    assert_eq!(rename.session_id, Some(session_id), "{rename:?}");

    let parent = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(parent.path().join("seedlings")).unwrap();
    let found = call(json!({
        "operation": "list_directories",
        "query": {"path": parent.path().join("gone"), "nearest": true},
    }))
    .await
    .expect("the folders are listed");
    assert_eq!(found["directories"], json!(["seedlings"]));
    let folder = std::path::Path::new(found["path"].as_str().unwrap())
        .join(found["directories"][0].as_str().unwrap());
    let attached = call(json!({
        "operation": "attach_topic_workspace",
        "path": {"id": topic_id},
        "body": {"path": folder, "permissions": ["read"]},
    }))
    .await
    .expect("the folder is attached");
    let listed = call(json!({"operation": "list_topic_workspaces", "path": {"id": topic_id}}))
        .await
        .expect("the topic's folders");
    assert_eq!(listed["workspaces"][0]["id"], attached["id"]);
    let workspace_id = attached["id"].as_str().expect("an id").to_owned();
    let moved = tempfile::TempDir::new().unwrap();
    call(json!({
        "operation": "update_topic_workspace_trust",
        "path": {"topic_id": topic_id, "workspace_id": workspace_id},
        "body": {"is_trusted": false},
    }))
    .await
    .expect("the folder is no longer trusted");
    call(json!({
        "operation": "relink_topic_workspace",
        "path": {"topic_id": topic_id, "workspace_id": workspace_id},
        "body": {"path": moved.path()},
    }))
    .await
    .expect("the folder is relinked");
    call(json!({
        "operation": "detach_topic_workspace",
        "path": {"topic_id": topic_id, "workspace_id": workspace_id},
    }))
    .await
    .expect("the folder is detached");
    let events = state.storage.list_audit_events().await.unwrap();
    let mut folder_changes: Vec<_> = events
        .iter()
        .filter(|event| event.entity_kind == "workspace_attachment")
        .map(|event| {
            assert_eq!(event.session_id, Some(session_id), "{event:?}");
            assert_eq!(event.metadata["source"], "topic", "{event:?}");
            event.metadata["action"].as_str().unwrap().to_owned()
        })
        .collect();
    folder_changes.sort();
    assert_eq!(
        folder_changes,
        [
            "attach_workspace",
            "detach_workspace",
            "relink_workspace",
            "set_workspace_trust"
        ],
        "each change to the folder is recorded as the agent's"
    );

    // What the sidebar lists shows the new name, and no topic's security
    // checks, which an agent reads with `security_settings` alone.
    let topics = call(json!({"operation": "list_topics"}))
        .await
        .expect("the topics");
    let entry = topics["topics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|topic| topic["id"] == topic_id.as_str())
        .expect("the new topic is listed");
    assert_eq!(entry["name"], "Allotment");
    assert!(entry.get("security").is_none_or(Value::is_null), "{entry}");
    assert!(
        entry.get("security_error").is_none_or(Value::is_null),
        "{entry}"
    );

    call(json!({"operation": "delete_topic", "path": {"id": topic_id}}))
        .await
        .expect("the topic is deleted");
    assert!(
        state
            .topic_store
            .get(topic_id.parse().unwrap())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_delete_the_topic_its_own_session_is_in() {
    let (state, session_id) = sqlite_state_with_session().await;
    let tool = resource_tool("topic");
    let context = context(&state, session_id);
    let created = tool
        .execute(
            json!({"operation": "create_topic", "body": {"name": "Home"}}),
            &context,
        )
        .await
        .expect("a topic is created");
    let topic_id: uuid::Uuid = created["id"].as_str().unwrap().parse().unwrap();
    let inside = state
        .storage
        .create_session(swage_storage::fixtures::new_session(topic_id))
        .await
        .unwrap();

    let error = tool
        .execute(
            json!({"operation": "delete_topic", "path": {"id": topic_id}}),
            &super::super::tests::context(&state, inside.id),
        )
        .await
        .expect_err("its own topic");
    assert!(
        matches!(&error, ToolError::BeforeExecution { .. }),
        "{error:?}"
    );
    assert!(error.to_string().contains("in that topic"), "{error}");
    assert!(state.topic_store.get(topic_id).await.unwrap().is_some());
}
