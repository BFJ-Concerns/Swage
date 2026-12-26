use std::sync::Arc;

use axum::http::{Request, StatusCode};
use tower::ServiceExt;
use uuid::Uuid;

use swage_storage::store::TopicStore;

use crate::handlers::test_support::{body_json, make_router};

// -----------------------------------------------------------------------
// POST /api/topics
// -----------------------------------------------------------------------

#[tokio::test]
async fn post_spaces_returns_201_with_json() {
    let (router, _) = make_router();
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/topics")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"name":"My Topic"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    assert!(body["id"].is_string(), "response should have a string id");
    assert!(body["slug"].is_string(), "response should have a slug");
    assert_eq!(body["name"].as_str().unwrap(), "My Topic");
}

#[tokio::test]
async fn post_spaces_empty_name_returns_422() {
    let (router, _) = make_router();
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/topics")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"name":""}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn post_spaces_duplicate_name_returns_409() {
    let (router, _) = make_router();

    // First creation succeeds.
    router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/topics")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"name":"Dup"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    // Second with same name must conflict.
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/topics")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"name":"Dup"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

// -----------------------------------------------------------------------
// GET /api/topics
// -----------------------------------------------------------------------

#[tokio::test]
async fn get_spaces_returns_200_with_list() {
    let (router, _) = make_router();
    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/topics")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    // At least the seeded default topic.
    assert!(body["topics"].is_array());
}

#[tokio::test(flavor = "multi_thread")]
async fn topic_list_reports_settings_and_isolates_attachment_failures() {
    use serde_json::json;
    use swage_storage::{NewTopic, TopicSlug, store::WorkspaceAttachmentStore};

    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("topics.db");
    let storage = Arc::new(swage_storage::SqliteStorage::open(&db).unwrap());
    let topic = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "Research".into(),
            slug: TopicSlug::new("research").unwrap(),
        },
    )
    .await
    .unwrap();
    let topic_dir = topic.location().data_dir(root.path());
    std::fs::create_dir_all(&topic_dir).unwrap();
    std::fs::write(
        topic_dir.join("config.toml"),
        "permission_preset = \"read_only\"\n[sandbox]\nenabled = false\nnetwork = \"none\"\n",
    )
    .unwrap();
    let inherited = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "Writing".into(),
            slug: TopicSlug::new("writing").unwrap(),
        },
    )
    .await
    .unwrap();
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.require_approval =
        vec![swage_config::model::RequireApprovalEntry::Simple(
            "shell".into(),
        )];
    let state = crate::state::AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    let workspace = tempfile::tempdir().unwrap();
    let attachment = crate::service::WorkspaceAttachmentService::from_state(state.clone())
        .attach_workspace(
            topic.id,
            crate::service::CreateWorkspaceAttachmentRequest {
                path: workspace.path().to_str().unwrap().into(),
                label: Some("Source".into()),
                set_as_default: true,
                active_session_id: None,
                permissions: vec!["read".into()],
            },
        )
        .await
        .unwrap();
    workspace.close().unwrap();

    let available = tempfile::tempdir().unwrap();
    let attachments = crate::service::WorkspaceAttachmentService::from_state(state.clone());
    let present = attachments
        .attach_workspace(
            topic.id,
            crate::service::CreateWorkspaceAttachmentRequest {
                path: available.path().to_str().unwrap().into(),
                label: Some("Notes".into()),
                set_as_default: false,
                active_session_id: None,
                permissions: vec!["read".into(), "write".into()],
            },
        )
        .await
        .unwrap();
    attachments
        .set_trust(
            topic.id,
            present.id,
            crate::service::UpdateWorkspaceTrustRequest { is_trusted: false },
        )
        .await
        .unwrap();

    #[cfg(unix)]
    let unreadable = {
        let path = root.path().join("unchecked");
        std::fs::create_dir(&path).unwrap();
        let attachment = attachments
            .attach_workspace(
                topic.id,
                crate::service::CreateWorkspaceAttachmentRequest {
                    path: path.to_str().unwrap().into(),
                    label: Some("Unchecked".into()),
                    set_as_default: false,
                    active_session_id: None,
                    permissions: vec!["read".into()],
                },
            )
            .await
            .unwrap();
        std::fs::remove_dir(&path).unwrap();
        std::os::unix::fs::symlink(&path, &path).unwrap();
        attachment
    };

    let router = crate::server::build_router(state);
    let get = |path: String| {
        let router = router.clone();
        async move {
            let response = router
                .oneshot(Request::get(path).body(axum::body::Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            body_json(response).await
        }
    };
    let list = get("/api/topics".into()).await;
    let topics = list["topics"].as_array().unwrap();
    assert_eq!(topics.len(), 2);
    let entry = topics
        .iter()
        .find(|entry| entry["id"] == json!(topic.id))
        .unwrap();
    let workspaces = entry["workspaces"].as_array().unwrap();
    let workspace_entry = |id| {
        workspaces
            .iter()
            .find(|workspace| workspace["id"] == json!(id))
            .unwrap()
    };
    let workspace = workspace_entry(attachment.id);
    assert_eq!(workspace["id"], json!(attachment.id));
    assert_eq!(workspace["is_missing"], true);
    assert_eq!(workspace["is_default"], true);
    assert_eq!(workspace["is_trusted"], true);
    assert_eq!(workspace["permissions"], json!(["read"]));
    assert!(workspace.get("path_error").is_none());
    assert!(
        !storage
            .get_workspace_attachment(attachment.id)
            .await
            .unwrap()
            .unwrap()
            .is_missing
    );
    let workspace = workspace_entry(present.id);
    assert_eq!(workspace["is_missing"], false);
    assert_eq!(workspace["is_default"], false);
    assert_eq!(workspace["is_trusted"], false);
    assert_eq!(workspace["permissions"], json!(["read", "write"]));
    #[cfg(unix)]
    {
        let workspace = workspace_entry(unreadable.id);
        assert_eq!(workspace["is_missing"], true);
        assert!(workspace["path_error"].is_string());
    }
    let settings = get(format!("/api/topics/{}/settings/security", topic.id)).await;
    assert_eq!(entry["security"], settings);
    let effective = &entry["security"]["effective"];
    assert_eq!(effective["sandbox_enabled"], false);
    assert_eq!(effective["sandbox_network"], "none");
    // What releases to 0.2.0 wrote for a session that reads without acting.
    assert_eq!(effective["permission_preset"], "workspace");
    assert_eq!(effective["ask_before_changes"], true);
    assert_eq!(effective["require_approval"].as_array().unwrap().len(), 1);

    let other = topics
        .iter()
        .find(|entry| entry["id"] == json!(inherited.id))
        .unwrap();
    assert_eq!(other["workspaces"], json!([]));
    assert_eq!(other["security"]["effective"]["sandbox_enabled"], true);
    assert_eq!(
        other["security"]["effective"]["permission_preset"],
        "workspace"
    );
    assert_eq!(
        other["security"]["effective"]["require_approval"],
        effective["require_approval"]
    );

    std::fs::write(topic_dir.join("config.toml"), "[sandbox").unwrap();
    let list = get("/api/topics".into()).await;
    let topics = list["topics"].as_array().unwrap();
    let entry = topics
        .iter()
        .find(|entry| entry["id"] == json!(topic.id))
        .unwrap();
    assert_eq!(entry["workspaces"].as_array().unwrap(), workspaces);
    assert!(entry.get("security").is_none());
    assert!(entry["security_error"].is_string());
    assert!(entry["configuration_error"].is_string());
    assert_eq!(
        entry.get("effective_default_model"),
        Some(&serde_json::Value::Null)
    );
    let other = topics
        .iter()
        .find(|entry| entry["id"] == json!(inherited.id))
        .unwrap();
    assert!(other["security"].is_object());

    std::fs::remove_file(topic_dir.join("config.toml")).unwrap();
    std::fs::write(root.path().join("config.toml"), "[sandbox").unwrap();
    let list = get("/api/topics".into()).await;
    let entry = list["topics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == json!(topic.id))
        .unwrap();
    assert!(entry["security_error"].is_string());
    assert!(entry.get("configuration_error").is_none());
    std::fs::remove_file(root.path().join("config.toml")).unwrap();

    // A stored attachment whose permissions no longer decode breaks only its topic.
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE workspace_attachments SET permissions_json = ?1 WHERE id = ?2",
            rusqlite::params!["invalid", attachment.id.to_string()],
        )
        .unwrap();
    let list = get("/api/topics".into()).await;
    let topics = list["topics"].as_array().unwrap();
    assert_eq!(topics.len(), 2);
    let entry = topics
        .iter()
        .find(|entry| entry["id"] == json!(topic.id))
        .unwrap();
    assert!(entry.get("workspaces").is_none());
    assert!(entry["workspaces_error"].is_string());
    assert!(entry["security"].is_object());
    assert!(entry.get("configuration_error").is_none());
    let other = topics
        .iter()
        .find(|entry| entry["id"] == json!(inherited.id))
        .unwrap();
    assert_eq!(other["workspaces"], json!([]));
    assert!(other.get("workspaces_error").is_none());
    assert!(other["security"].is_object());
}

/// An agent's listing of the topics carries no topic's security checks,
/// whatever it is granted: those are `security_settings`'s to read, under
/// that grant and its review, which a listing would otherwise go around.
#[tokio::test(flavor = "multi_thread")]
async fn an_agents_topic_listing_leaves_security_checks_to_security_settings() {
    use serde_json::{Value, json};
    use swage_config::model::RequireApprovalEntry;
    use swage_core::StreamChunk;
    use swage_storage::{
        NewThread, NewTopic, TopicSlug,
        fixtures::new_session,
        store::{SessionStore, ThreadStore, ToolCallStore, TurnStore},
    };
    use tokio::sync::{Mutex, mpsc};

    for (allow, deny, review, can_read) in [
        (vec!["configuration"], vec![], false, true),
        (vec!["topic"], vec![], false, false),
        (
            vec!["configuration"],
            vec!["security_settings"],
            false,
            false,
        ),
        (vec!["configuration"], vec![], true, false),
    ] {
        let root = crate::test_support::SwageHomeGuard::new();
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let general = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(new_session(general.id))
            .await
            .unwrap();
        let thread = ThreadStore::create(
            storage.as_ref(),
            NewThread {
                session_id: session.id,
                agent_id: session.agent_id.clone(),
            },
        )
        .await
        .unwrap();
        for (name, broken) in [("healthy", false), ("broken", true)] {
            let topic = TopicStore::create(
                storage.as_ref(),
                NewTopic {
                    name: name.into(),
                    slug: TopicSlug::new(name).unwrap(),
                },
            )
            .await
            .unwrap();
            if broken {
                let directory = topic.location().data_dir(root.path());
                std::fs::create_dir_all(&directory).unwrap();
                std::fs::write(directory.join("config.toml"), "[sandbox").unwrap();
            }
        }
        let mut requests = vec![StreamChunk::ToolUse {
            call_id: "list".into(),
            name: "topic".into(),
            arguments: json!({"operation": "list_topics"}),
        }];
        if can_read {
            requests.push(StreamChunk::ToolUse {
                call_id: "current".into(),
                name: "security_settings".into(),
                arguments: json!({"action": "read", "scope": "topic"}),
            });
        }
        requests.push(StreamChunk::Done {
            finish_reason: None,
        });
        let provider = Arc::new(crate::test_support::MultiRoundMockProvider::new(vec![
            requests,
            vec![
                StreamChunk::Delta {
                    content: "Listed topics.".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ],
        ]));
        let mut config = swage_config::ResolvedConfig::default();
        let permissions = &mut config.runtime.tools.permissions;
        permissions.allow = allow.into_iter().map(String::from).collect();
        permissions.deny = deny.into_iter().map(String::from).collect();
        permissions.require_approval = if review {
            vec![RequireApprovalEntry::Simple("security_settings".into())]
        } else {
            vec![]
        };
        let dispatcher =
            crate::startup::build_tool_dispatcher_with_browser(&config, storage.clone(), false);
        let state = crate::state::AppState::new_with_config_root(
            storage.clone(),
            storage.clone(),
            provider,
            config,
            dispatcher,
            None,
            root.path().to_path_buf(),
        )
        .with_test_sandbox();
        let (tx, _rx) = mpsc::unbounded_channel();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            crate::turn::process_turn(
                &state,
                session.id,
                None,
                "List topics.",
                tx,
                Arc::new(Mutex::new(crate::subscription::SubscriptionState::new(
                    true,
                ))),
                None,
            ),
        )
        .await
        .unwrap()
        .unwrap();

        let turns = storage.list_turns_by_thread(thread.id).await.unwrap();
        let calls = storage.list_tool_calls_by_turn(turns[0].id).await.unwrap();
        let call = calls.iter().find(|call| call.call_id == "list").unwrap();
        assert_eq!(call.status.as_deref(), Some("success"));
        let result: Value = serde_json::from_str(call.result.as_deref().unwrap()).unwrap();
        let topics = result["topics"].as_array().unwrap();
        assert_eq!(topics.len(), 2);
        assert_eq!(result["general"]["id"], json!(general.id));
        if can_read {
            let current = calls.iter().find(|call| call.call_id == "current").unwrap();
            assert_eq!(current.status.as_deref(), Some("success"));
            let reading: Value = serde_json::from_str(current.result.as_deref().unwrap()).unwrap();
            assert!(reading["effective"].is_object(), "{reading}");
        }
        for topic in topics.iter().chain([&result["general"]]) {
            let broken = topic["slug"] == "broken";
            assert!(topic.get("security").is_none(), "{topic}");
            assert!(topic.get("security_error").is_none(), "{topic}");
            assert_eq!(topic.get("configuration_error").is_some(), broken);
            assert_eq!(topic["workspaces"], json!([]));
        }
    }
}

// -----------------------------------------------------------------------
// GET /api/topics/:id
// -----------------------------------------------------------------------

#[tokio::test]
async fn get_topic_by_id_returns_200() {
    let (router, _) = make_router();

    let create_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/topics")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"name":"Fetched"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let created = body_json(create_resp).await;
    let id = created["id"].as_str().unwrap();

    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/topics/{id}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["id"].as_str().unwrap(), id);
}

#[tokio::test]
async fn get_topic_nonexistent_returns_404() {
    let (router, _) = make_router();
    let missing = Uuid::new_v4();
    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/topics/{missing}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

// -----------------------------------------------------------------------
// PUT /api/topics/:id
// -----------------------------------------------------------------------

#[tokio::test]
async fn put_topic_returns_200_with_updated_fields() {
    let (router, _) = make_router();

    let create_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/topics")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"name":"Original"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let created = body_json(create_resp).await;
    let id = created["id"].as_str().unwrap();

    let resp = router
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/topics/{id}"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"name":"Renamed"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["name"].as_str().unwrap(), "Renamed");
}

#[tokio::test]
async fn put_topic_nonexistent_returns_404() {
    let (router, _) = make_router();
    let missing = Uuid::new_v4();
    let resp = router
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/topics/{missing}"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"name":"X"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

// -----------------------------------------------------------------------
// DELETE /api/topics/:id
// -----------------------------------------------------------------------

#[tokio::test]
async fn deleting_a_topic_answers_with_what_it_did() {
    let (router, _) = make_router();

    let create_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/topics")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"name":"Deletable"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let created = body_json(create_resp).await;
    let id = created["id"].as_str().unwrap();

    let resp = router
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/topics/{id}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let deletion = body_json(resp).await;
    assert_eq!(deletion["conversations_deleted"], 0, "{deletion}");
    assert_eq!(
        deletion["conversations_stopped"],
        serde_json::json!([]),
        "{deletion}"
    );
}

#[tokio::test]
async fn delete_general_scope_returns_409() {
    use crate::service::TopicService;

    let (router, storage) = make_router();
    // The general scope is not a topic the API can delete.
    let svc = TopicService::new(
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        std::path::PathBuf::from(".swage"),
    );
    let general = svc.topic_store.general_scope().await.unwrap();
    let id = general.id;

    let resp = router
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/topics/{id}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CONFLICT);
}
