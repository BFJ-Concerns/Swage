//! A topic created, changed, given a folder and deleted by an agent, as
//! the sidebar and the topic's settings page do it.

use serde_json::{Value, json};
use swage_core::{PermissionDeniedReason, ToolError};
use swage_protocol::client::permission::PermissionPreset;
use swage_tool::{
    permission::{PermissionCheckResult, PermissionConfig},
    session_policy::{CallEffect, SessionPolicy, TurnAttendance, TurnCallPolicy},
};

use super::super::tests::{
    context, resource_tool, sqlite_state_with_session, told_to_read_settings_again,
};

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
        .find(|event| event.metadata["action"] == "update_topic")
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
    assert_eq!(
        attached["is_default"], true,
        "a topic's first folder is its default, whoever attaches it: {attached}"
    );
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

#[test]
fn choosing_the_agent_new_conversations_start_as_admits() {
    assert_eq!(
        resource_tool("topic").effect(&json!({"operation": "set_default_agent"})),
        CallEffect::Admit
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_chooses_the_agent_new_conversations_start_as() {
    let (state, session_id, _home) = super::super::tests::sqlite_state().await;
    assert_eq!(state.active_config().default_agent, None);

    resource_tool("topic")
        .execute(
            json!({
                "operation": "set_default_agent",
                "body": {"topic_id": null, "agent_id": "assistant"},
            }),
            &context(&state, session_id),
        )
        .await
        .expect("the installation's starting agent is chosen");

    assert!(state.active_config().default_agent.is_some());
    let recorded = super::super::tests::changes_by(&state, "topic").await;
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0].entity_kind, "agent_definition");
    assert_eq!(recorded[0].session_id, Some(session_id));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_chooses_another_topics_own_agent_by_its_name() {
    let (state, session_id, _home) = super::super::tests::sqlite_state().await;
    let tool = resource_tool("topic");
    let context = context(&state, session_id);
    let call = |call: Value| {
        let tool = tool.clone();
        let context = context.clone();
        async move { tool.execute(call, &context).await }
    };
    let topic_id = call(json!({"operation": "create_topic", "body": {"name": "Garden"}}))
        .await
        .expect("a topic")["id"]
        .as_str()
        .expect("an id")
        .to_owned();
    state
        .storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            id: "plot-keeper".into(),
            topic_id: Some(topic_id.parse().unwrap()),
            display_name: "Plot Keeper".into(),
            description: String::new(),
            instructions: "Keep the plots.".into(),
            model_id: None,
            light_work: false,
            tool_permissions: None,
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();

    // The topic's own agent is found by the name the person gives it, from
    // a conversation outside that topic.
    let offered = call(json!({
        "operation": "list_topic_agent_definitions",
        "path": {"topic_id": topic_id},
    }))
    .await
    .expect("the topic's agents");
    let id = offered["definitions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["display_name"] == "Plot Keeper")
        .expect("the topic's own agent is listed")["id"]
        .clone();

    call(json!({
        "operation": "set_default_agent",
        "body": {"topic_id": topic_id, "agent_id": id},
    }))
    .await
    .expect("the topic's starting agent is chosen");

    let read = call(json!({
        "operation": "list_topic_agent_definitions",
        "path": {"topic_id": topic_id},
    }))
    .await
    .expect("the topic's agents");
    assert_eq!(read["default_agent"], id, "{read}");
    assert!(
        read["definitions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|agent| agent["id"] == id && agent["is_default"] == true),
        "{read}"
    );
}

/// The Settings index and the Sessions list's topic filter read the topics
/// again on the gateway's settings signal, and a topic's own page its
/// folders, so each change an agent makes there has to send it.
#[tokio::test(flavor = "multi_thread")]
async fn each_change_an_agent_makes_to_the_topics_is_told_to_the_views_open_on_them() {
    let (state, session_id) = sqlite_state_with_session().await;
    let tool = resource_tool("topic");
    let context = context(&state, session_id);
    let call = |call: Value| {
        let tool = tool.clone();
        let context = context.clone();
        async move { tool.execute(call, &context).await }
    };
    let mut events = state.broadcast.subscribe();

    let created = call(json!({"operation": "create_topic", "body": {"name": "Atlas"}}))
        .await
        .expect("a topic is created");
    let topic_id = created["id"].as_str().expect("an id").to_owned();
    assert!(
        told_to_read_settings_again(&mut events),
        "a view listing the topics is told of the new one"
    );

    let folder = tempfile::TempDir::new().unwrap();
    let attached = call(json!({
        "operation": "attach_topic_workspace",
        "path": {"id": topic_id},
        "body": {"path": folder.path(), "permissions": ["read"]},
    }))
    .await
    .expect("the folder is attached");
    assert!(
        told_to_read_settings_again(&mut events),
        "the topic's page is told of its new folder"
    );
    call(json!({
        "operation": "detach_topic_workspace",
        "path": {"topic_id": topic_id, "workspace_id": attached["id"]},
    }))
    .await
    .expect("the folder is detached");
    assert!(
        told_to_read_settings_again(&mut events),
        "the topic's page is told its folder has gone"
    );

    call(json!({"operation": "list_topics"}))
        .await
        .expect("the topics");
    assert!(
        !told_to_read_settings_again(&mut events),
        "a reading changes nothing, and tells no view to read again"
    );

    call(json!({"operation": "delete_topic", "path": {"id": topic_id}}))
        .await
        .expect("the topic is deleted");
    assert!(
        told_to_read_settings_again(&mut events),
        "a view listing the topics is told one has gone"
    );
}

/// The person is asked about the path a call gives, so an agent gives a
/// folder's own: one that leads somewhere else is refused before anyone is
/// asked, naming where, and by the change itself if a link comes meanwhile.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_names_the_folder_itself_and_not_a_link_to_it() {
    let (state, session_id) = sqlite_state_with_session().await;
    let context = context(&state, session_id);
    let root = tempfile::TempDir::new().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (folder, link) = (root.join("private"), root.join("seedlings"));
    std::fs::create_dir(&folder).unwrap();
    std::os::unix::fs::symlink(&folder, &link).unwrap();
    let topic_id = state.topic_store.general_scope().await.unwrap().id;
    let attach = |path: &std::path::Path| {
        json!({
            "operation": "attach_topic_workspace",
            "path": {"id": topic_id},
            "body": {"path": path},
        })
    };
    let names_the_place = |message: &str| {
        assert!(
            message.contains(&format!("leads to '{}'", folder.display())),
            "{message}"
        );
    };

    let refused = super::super::refusal_of_a_linked_folder("topic", &attach(&link));
    names_the_place(&refused.expect("refused with nobody asked"));
    assert_eq!(
        super::super::refusal_of_a_linked_folder("topic", &attach(&folder)),
        None
    );
    let tool = resource_tool("topic");
    let error = tool
        .execute(attach(&link), &context)
        .await
        .expect_err("the change refuses it too");
    names_the_place(&error.to_string());
    let attached = tool
        .execute(attach(&folder), &context)
        .await
        .expect("the folder itself is attached");

    // What the agent reads of the topic says where the folder leads now.
    let elsewhere = root.join("elsewhere");
    std::fs::rename(&folder, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &folder).unwrap();
    let listed = tool
        .execute(
            json!({"operation": "list_topic_workspaces", "path": {"id": topic_id}}),
            &context,
        )
        .await
        .unwrap();
    assert_eq!(listed["workspaces"][0]["id"], attached["id"]);
    assert_eq!(listed["workspaces"][0]["is_missing"], true);
    assert_eq!(listed["workspaces"][0]["leads_to"], json!(elsewhere));

    // A person may still name a folder by a link of their own.
    let theirs = crate::service::WorkspaceAttachmentService::from_state(state.clone())
        .attach_workspace(
            topic_id,
            crate::service::CreateWorkspaceAttachmentRequest {
                path: link.to_string_lossy().into_owned(),
                label: None,
                set_as_default: false,
                active_session_id: None,
                permissions: vec![],
            },
        )
        .await
        .expect("the person's own link is followed");
    assert_eq!(theirs.path, elsewhere.to_string_lossy());
}

/// Approving the call is how the person accepts, from an agent, the place a
/// folder's path now leads to. A turn nobody attends passes that review by
/// itself, so it is refused the place, by a relink or as a folder of its own.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_place_a_folder_leads_to_waits_for_somebody_to_accept_it() {
    let (state, session_id) = sqlite_state_with_session().await;
    let root = tempfile::TempDir::new().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (folder, private) = (root.join("seedlings"), root.join("private"));
    let other = root.join("other");
    for path in [&folder, &private, &other] {
        std::fs::create_dir(path).unwrap();
    }
    let topic_id = state.topic_store.general_scope().await.unwrap().id;
    let tool = resource_tool("topic");
    let call = |attendance, call: Value| {
        let context = context(&state, session_id).with_call_policy(Some(TurnCallPolicy {
            session: SessionPolicy {
                preset: PermissionPreset::Workspace,
                sandbox_enabled: true,
                skip_questions: false,
                allow_unanswered_unattended: false,
            },
            attendance,
            sandboxed: true,
        }));
        let tool = tool.clone();
        async move { tool.execute(call, &context).await }
    };
    let attach = |path: &std::path::Path| {
        json!({
            "operation": "attach_topic_workspace",
            "path": {"id": topic_id},
            "body": {"path": path},
        })
    };
    let attached = call(TurnAttendance::Unattended, attach(&folder))
        .await
        .expect("a folder no path has been made to lead to");
    std::fs::remove_dir(&folder).unwrap();
    std::os::unix::fs::symlink(&private, &folder).unwrap();
    let relink = |path: &std::path::Path| {
        json!({
            "operation": "relink_topic_workspace",
            "path": {"topic_id": topic_id, "workspace_id": attached["id"]},
            "body": {"path": path},
        })
    };

    for refused in [relink(&private), relink(&other), attach(&private)] {
        let error = call(TurnAttendance::Unattended, refused.clone())
            .await
            .expect_err("nobody is there to accept it")
            .to_string();
        assert!(
            error.contains(&format!("now leads to '{}'", private.display())),
            "{refused}: {error}"
        );
    }
    call(TurnAttendance::Unattended, attach(&other))
        .await
        .expect("another folder is attached as before");
    let relinked = call(TurnAttendance::Attended, relink(&private))
        .await
        .expect("a call the person was asked about");
    assert_eq!(relinked["path"], json!(private));
    assert_eq!(relinked["is_missing"], false);
}
