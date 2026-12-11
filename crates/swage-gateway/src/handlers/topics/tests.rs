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
async fn topic_list_reports_settings_and_attachments_through_http_and_the_tool() {
    use serde_json::json;
    use swage_storage::{NewTopic, TopicSlug};
    use swage_tool::{context::MockToolContext, tool::Tool};

    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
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

    let context = crate::tool_executor::GatewayToolContext::new(
        &MockToolContext::new("gateway", Uuid::new_v4().to_string()),
        tokio::sync::mpsc::unbounded_channel().0,
        storage,
    )
    .with_app_state(Some(state.clone()));
    let tool = crate::tool::topic::TopicTool;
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
    assert_eq!(
        list,
        tool.execute(json!({"action": "list"}), &context)
            .await
            .unwrap()
    );
    let topics = list["topics"].as_array().unwrap();
    assert_eq!(topics.len(), 2);
    let entry = topics
        .iter()
        .find(|entry| entry["id"] == json!(topic.id))
        .unwrap();
    let workspaces = get(format!("/api/topics/{}/workspaces", topic.id)).await;
    assert_eq!(entry["workspaces"], workspaces["workspaces"]);
    let workspace = &entry["workspaces"][0];
    assert_eq!(workspace["id"], json!(attachment.id));
    assert_eq!(workspace["is_missing"], true);
    assert_eq!(workspace["is_default"], true);
    assert_eq!(workspace["is_trusted"], true);
    assert_eq!(workspace["permissions"], json!(["read"]));
    let settings = get(format!("/api/topics/{}/settings/security", topic.id)).await;
    assert_eq!(entry["security"], settings);
    let effective = &entry["security"]["effective"];
    assert_eq!(effective["sandbox_enabled"], false);
    assert_eq!(effective["sandbox_network"], "none");
    assert_eq!(effective["permission_preset"], "read_only");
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
    assert_eq!(entry["workspaces"], workspaces["workspaces"]);
    assert!(entry.get("security").is_none());
    assert!(entry["security_error"].is_string());
    assert!(entry["configuration_error"].is_string());
    let other = topics
        .iter()
        .find(|entry| entry["id"] == json!(inherited.id))
        .unwrap();
    assert!(other["security"].is_object());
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
async fn delete_topic_returns_204() {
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

    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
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
