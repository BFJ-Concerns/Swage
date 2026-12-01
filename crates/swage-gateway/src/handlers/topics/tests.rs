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
