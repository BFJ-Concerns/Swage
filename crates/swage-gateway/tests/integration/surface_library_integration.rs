#![allow(clippy::unwrap_used)]

//! The surface library over HTTP: a session's surface is saved with a
//! description and tags, added to other sessions with content only within
//! its origin topic, designated a topic default that opens in that topic's
//! new sessions, and catalogued without its content. The seeded rows are
//! shown to persist on a database file, as a restarted gateway would find
//! them.

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use swage_gateway::server::build_router;
use swage_gateway::service::ConversationService;
use swage_gateway::state::AppState;
use swage_protocol::client::websocket::ServerEvent;
use swage_storage::SqliteStorage;
use swage_storage::store::{AuditStore, SurfaceStore};

fn router_over(storage: Arc<SqliteStorage>) -> Router {
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(StubProvider),
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    build_router(state)
}

fn make_test_router() -> (Router, Arc<SqliteStorage>) {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    (router_over(Arc::clone(&storage)), storage)
}

/// A provider that panics if called — these tests exercise HTTP and storage.
struct StubProvider;

#[async_trait::async_trait]
impl swage_provider::LlmProvider for StubProvider {
    fn model_id(&self) -> &str {
        "stub"
    }

    async fn complete(
        &self,
        _request: swage_core::CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        unimplemented!("not used in surface library tests")
    }

    async fn complete_with_tools(
        &self,
        _request: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
        unimplemented!("not used in surface library tests")
    }

    fn stream(
        &self,
        _request: swage_core::CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        unimplemented!("not used in surface library tests")
    }
}

async fn http_json(
    router: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let has_body = body.is_some();
    let req_body = match body {
        Some(json) => Body::from(serde_json::to_string(&json).unwrap()),
        None => Body::empty(),
    };
    let mut builder = Request::builder().method(method).uri(uri);
    if has_body {
        builder = builder.header("content-type", "application/json");
    }
    let resp = router
        .clone()
        .oneshot(builder.body(req_body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn make_topic(router: &Router, name: &str) -> String {
    let (status, topic) =
        http_json(router, "POST", "/api/topics", Some(json!({ "name": name }))).await;
    assert!(status.is_success(), "topic create: {topic}");
    topic["id"].as_str().unwrap().to_string()
}

async fn make_session(router: &Router, topic_id: Option<&str>) -> String {
    let uri = match topic_id {
        Some(topic_id) => format!("/api/topics/{topic_id}/sessions"),
        None => "/api/conversations".to_string(),
    };
    let (status, session) = http_json(router, "POST", &uri, None).await;
    assert_eq!(status, StatusCode::CREATED, "session create: {session}");
    session["id"].as_str().unwrap().to_string()
}

/// A surface with two populated modules, the shape every save here copies.
async fn make_populated_surface(router: &Router, session_id: &str) -> String {
    let (status, surface) = http_json(
        router,
        "POST",
        &format!("/api/sessions/{session_id}/surfaces"),
        Some(json!({ "title": "Standup" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "surface create: {surface}");
    let surface_id = surface["id"].as_str().unwrap().to_string();
    for source in ["## Yesterday: shipped the gateway", "## Blockers: none"] {
        let (status, module) = http_json(
            router,
            "POST",
            &format!("/api/surfaces/{surface_id}/modules"),
            Some(json!({ "source": source })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "module write: {module}");
    }
    surface_id
}

async fn save(router: &Router, surface_id: &str, tags: &[&str]) -> String {
    let (status, entry) = http_json(
        router,
        "POST",
        &format!("/api/surfaces/{surface_id}/save"),
        Some(json!({
            "name": "Standup",
            "description": "Daily standup notes — use at the start of a working day.",
            "tags": tags,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "save: {entry}");
    entry["id"].as_str().unwrap().to_string()
}

async fn sources_of(router: &Router, surface_id: &str) -> Vec<String> {
    let (status, surface) =
        http_json(router, "GET", &format!("/api/surfaces/{surface_id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    surface["modules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|module| module["source"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_surface_is_the_sessions_own_and_another_session_in_the_topic_does_not_see_it() {
    let (router, _storage) = make_test_router();
    let topic_id = make_topic(&router, "Ownership").await;
    let owner = make_session(&router, Some(&topic_id)).await;
    let neighbour = make_session(&router, Some(&topic_id)).await;
    let surface_id = make_populated_surface(&router, &owner).await;

    let (status, mine) = http_json(
        &router,
        "GET",
        &format!("/api/sessions/{owner}/surfaces"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(mine["surfaces"].as_array().unwrap().len(), 1);
    assert_eq!(mine["surfaces"][0]["id"], surface_id);
    let (_, theirs) = http_json(
        &router,
        "GET",
        &format!("/api/sessions/{neighbour}/surfaces"),
        None,
    )
    .await;
    assert_eq!(
        theirs["surfaces"],
        json!([]),
        "a surface is listed for its session alone"
    );
    let (_, read) = http_json(&router, "GET", &format!("/api/surfaces/{surface_id}"), None).await;
    assert_eq!(read["session_id"], owner);
    assert!(read["library_entry_id"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_surface_keeps_its_content_within_its_topic_and_its_shape_beyond() {
    let (router, _storage) = make_test_router();
    let topic_id = make_topic(&router, "Origin").await;
    let other_topic = make_topic(&router, "Elsewhere").await;
    let origin = make_session(&router, Some(&topic_id)).await;
    let surface_id = make_populated_surface(&router, &origin).await;
    let entry_id = save(&router, &surface_id, &["standup"]).await;

    // Saving opened nothing: the origin session still has one surface.
    let (_, listed) = http_json(
        &router,
        "GET",
        &format!("/api/sessions/{origin}/surfaces"),
        None,
    )
    .await;
    assert_eq!(listed["surfaces"].as_array().unwrap().len(), 1);

    let add = |session: String| {
        let router = router.clone();
        let entry_id = entry_id.clone();
        async move {
            let (status, surface) = http_json(
                &router,
                "POST",
                &format!("/api/sessions/{session}/surfaces"),
                Some(json!({ "title": "Monday", "library_entry_id": entry_id })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "add: {surface}");
            assert_eq!(surface["library_entry_id"], entry_id);
            assert!(surface["seeded_at"].is_string());
            surface["id"].as_str().unwrap().to_string()
        }
    };
    let in_topic = add(make_session(&router, Some(&topic_id)).await).await;
    let in_other = add(make_session(&router, Some(&other_topic)).await).await;
    let in_general = add(make_session(&router, None).await).await;

    assert_eq!(
        sources_of(&router, &in_topic).await,
        vec!["## Yesterday: shipped the gateway", "## Blockers: none"],
        "within the origin topic the populated content is retained"
    );
    assert_eq!(
        sources_of(&router, &in_other).await,
        vec!["", ""],
        "another topic receives the shape and supplies its own data"
    );
    assert_eq!(sources_of(&router, &in_general).await, vec!["", ""]);
}

#[tokio::test(flavor = "multi_thread")]
async fn library_catalogue_detail_and_save_audit_record_the_origin() {
    let (router, storage) = make_test_router();
    let topic = make_topic(&router, "Origin").await;
    for topic in [Some(topic.as_str()), None] {
        let session = make_session(&router, topic).await;
        let surface = make_populated_surface(&router, &session).await;
        let entry_id = save(&router, &surface, &["standup"]).await;

        let (status, catalogue) = http_json(&router, "GET", "/api/surface-library", None).await;
        assert_eq!(status, StatusCode::OK);
        let summary = catalogue["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == entry_id)
            .unwrap();
        let (status, detail) = http_json(
            &router,
            "GET",
            &format!("/api/surface-library/{entry_id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        for projection in [summary, &detail] {
            assert_eq!(
                projection.get("origin_topic_id"),
                topic.map(Value::from).as_ref()
            );
            assert_eq!(projection["origin_topic_deleted"], false);
        }

        let events = storage.list_audit_events().await.unwrap();
        let event = events
            .iter()
            .find(|event| {
                event.event_kind == "surface_saved_to_library" && event.entity_id == entry_id
            })
            .expect("save records the returned library entry");
        assert_eq!(event.metadata["surface_id"], surface);
        assert_eq!(event.metadata["author"], "user");
        assert_eq!(event.metadata["name"], detail["name"]);
        assert_eq!(event.metadata["description"], detail["description"]);
        assert_eq!(event.metadata["tags"], detail["tags"]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_catalogue_lists_descriptions_and_tags_and_narrows_by_tag_without_content() {
    let (router, _storage) = make_test_router();
    let topic_id = make_topic(&router, "Catalogue").await;
    let session = make_session(&router, Some(&topic_id)).await;
    let standup = make_populated_surface(&router, &session).await;
    save(&router, &standup, &["standup", "daily"]).await;
    let (_, retro) = http_json(
        &router,
        "POST",
        &format!("/api/sessions/{session}/surfaces"),
        Some(json!({ "title": "Retro" })),
    )
    .await;
    let retro_id = retro["id"].as_str().unwrap();
    let (status, _) = http_json(
        &router,
        "POST",
        &format!("/api/surfaces/{retro_id}/save"),
        Some(json!({
            "name": "Retro",
            "description": "A retrospective board — use at the end of a sprint.",
            "tags": ["sprint"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, whole) = http_json(&router, "GET", "/api/surface-library", None).await;
    assert_eq!(status, StatusCode::OK);
    let entries = whole["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let text = whole.to_string();
    assert!(text.contains("use at the start of a working day"));
    assert!(text.contains("use at the end of a sprint"));
    assert!(
        !text.contains("shipped the gateway"),
        "the catalogue carries no module content"
    );
    assert_eq!(
        entries
            .iter()
            .filter(|e| e["origin_topic_id"] == topic_id)
            .count(),
        2
    );

    let (_, narrowed) = http_json(&router, "GET", "/api/surface-library?tag=sprint", None).await;
    assert_eq!(narrowed["entries"].as_array().unwrap().len(), 1);
    assert_eq!(narrowed["entries"][0]["name"], "Retro");

    let (status, _) = http_json(
        &router,
        "POST",
        &format!("/api/surfaces/{retro_id}/save"),
        Some(json!({ "name": "Nameless", "description": "   " })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a save needs a description"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_topic_default_opens_in_its_new_sessions_and_persists_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("swage.db");
    let (router, storage) = {
        let storage = Arc::new(SqliteStorage::open(&db_path).unwrap());
        (router_over(Arc::clone(&storage)), storage)
    };
    let topic_id = make_topic(&router, "Defaults").await;
    let other_topic = make_topic(&router, "Other").await;
    let session = make_session(&router, Some(&topic_id)).await;
    let surface_id = make_populated_surface(&router, &session).await;
    let entry_id = save(&router, &surface_id, &[]).await;

    let (status, defaults) = http_json(
        &router,
        "POST",
        &format!("/api/topics/{topic_id}/default-surfaces"),
        Some(json!({ "library_entry_id": entry_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "designate: {defaults}");
    assert_eq!(defaults["entries"][0]["id"], entry_id);

    let fresh = make_session(&router, Some(&topic_id)).await;
    let elsewhere = make_session(&router, Some(&other_topic)).await;
    let (_, opened) = http_json(
        &router,
        "GET",
        &format!("/api/sessions/{fresh}/surfaces"),
        None,
    )
    .await;
    assert_eq!(
        opened["surfaces"].as_array().unwrap().len(),
        1,
        "the new session opens with the default"
    );
    assert_eq!(opened["surfaces"][0]["title"], "Standup");
    let opened_id = opened["surfaces"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(
        sources_of(&router, &opened_id).await,
        vec!["## Yesterday: shipped the gateway", "## Blockers: none"]
    );
    let (_, none) = http_json(
        &router,
        "GET",
        &format!("/api/sessions/{elsewhere}/surfaces"),
        None,
    )
    .await;
    assert_eq!(
        none["surfaces"],
        json!([]),
        "a session in another topic did not receive it"
    );

    // The rows are durable: a connection opened after the writer is gone
    // finds them, as a restarted gateway would.
    drop(router);
    drop(storage);
    let reopened = SqliteStorage::open(&db_path).unwrap();
    let modules = reopened
        .list_surface_modules(opened_id.parse().unwrap())
        .await
        .unwrap();
    assert_eq!(modules.len(), 2);
    assert_eq!(
        reopened
            .list_topic_default_entries(topic_id.parse().unwrap())
            .await
            .unwrap()
            .len(),
        1
    );

    let (router, _) = {
        let storage = Arc::new(SqliteStorage::open(&db_path).unwrap());
        (router_over(Arc::clone(&storage)), storage)
    };
    let (status, _) = http_json(
        &router,
        "DELETE",
        &format!("/api/topics/{topic_id}/default-surfaces/{entry_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let later = make_session(&router, Some(&topic_id)).await;
    let (_, none) = http_json(
        &router,
        "GET",
        &format!("/api/sessions/{later}/surfaces"),
        None,
    )
    .await;
    assert_eq!(
        none["surfaces"],
        json!([]),
        "a withdrawn default opens nowhere"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn seeded_and_manual_surfaces_record_their_actual_modules() {
    let (router, storage) = make_test_router();
    let topic_id = make_topic(&router, "Audit").await;
    let owner = make_session(&router, Some(&topic_id)).await;
    let surface_id = make_populated_surface(&router, &owner).await;
    let entry_id = save(&router, &surface_id, &[]).await;
    let (status, _) = http_json(
        &router,
        "POST",
        &format!("/api/topics/{topic_id}/default-surfaces"),
        Some(json!({ "library_entry_id": entry_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let session = make_session(&router, Some(&topic_id)).await;
    let (status, manual) = http_json(
        &router,
        "POST",
        &format!("/api/sessions/{session}/surfaces"),
        Some(json!({ "title": "Added", "library_entry_id": entry_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, opened) = http_json(
        &router,
        "GET",
        &format!("/api/sessions/{session}/surfaces"),
        None,
    )
    .await;
    let seeded_id = opened["surfaces"][0]["id"].as_str().unwrap();
    let events = storage
        .list_audit_events_by_session(session.parse().unwrap())
        .await
        .unwrap();
    for id in [seeded_id, manual["id"].as_str().unwrap()] {
        let matches = events
            .iter()
            .filter(|event| event.event_kind == "surface_created" && event.entity_id == id)
            .collect::<Vec<_>>();
        assert_eq!(
            matches.len(),
            1,
            "each surface has exactly one creation event"
        );
        let event = matches[0];
        assert_eq!(event.metadata["seeded_from"]["library_entry_id"], entry_id);
        assert_eq!(event.metadata["seeded_from"]["seeding"], "with_content");
        assert_eq!(
            event.metadata["modules"],
            json!([
                { "kind": "document", "position": 0, "source": "## Yesterday: shipped the gateway" },
                { "kind": "document", "position": 1, "source": "## Blockers: none" }
            ])
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_save_audit_leaves_no_library_entry() {
    let (router, storage) = make_test_router();
    let topic_id = make_topic(&router, "Atomic save").await;
    let session = make_session(&router, Some(&topic_id)).await;
    let surface_id = make_populated_surface(&router, &session).await;
    storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER reject_save_audit BEFORE INSERT ON audit_events
         WHEN NEW.event_kind = 'surface_saved_to_library'
         BEGIN SELECT RAISE(ABORT, 'forced audit failure'); END;",
            )
        })
        .await
        .unwrap();

    let (status, _) = http_json(
        &router,
        "POST",
        &format!("/api/surfaces/{surface_id}/save"),
        Some(json!({ "name": "Failed", "description": "Must not persist" })),
    )
    .await;
    assert!(!status.is_success(), "the audit insert must fail the save");
    assert!(
        storage.list_library_entries().await.unwrap().is_empty(),
        "the entry rolls back with its rejected audit event"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_seeded_surface_announces_the_same_refetch_signal_as_a_manual_add() {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(StubProvider),
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let broadcast = state.broadcast.clone();
    let router = build_router(state);
    let topic_id = make_topic(&router, "Signals").await;
    let owner = make_session(&router, Some(&topic_id)).await;
    let surface_id = make_populated_surface(&router, &owner).await;
    let entry_id = save(&router, &surface_id, &[]).await;
    let (status, _) = http_json(
        &router,
        "POST",
        &format!("/api/topics/{topic_id}/default-surfaces"),
        Some(json!({ "library_entry_id": entry_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mut signals = broadcast.subscribe();
    let mut surface_updates = std::iter::from_fn(|| signals.try_recv().ok())
        .filter(|event| matches!(event, ServerEvent::SurfaceUpdated { .. }));

    let session = make_session(&router, Some(&topic_id)).await;
    let (_, opened) = http_json(
        &router,
        "GET",
        &format!("/api/sessions/{session}/surfaces"),
        None,
    )
    .await;
    let seeded_id = opened["surfaces"][0]["id"].as_str().unwrap();
    let signal = surface_updates
        .next()
        .expect("default seeding broadcasts a refetch");
    assert_eq!(
        serde_json::to_value(signal).unwrap(),
        json!({
            "type": "surface_updated", "surface_id": seeded_id
        })
    );

    let (_, manual) = http_json(
        &router,
        "POST",
        &format!("/api/sessions/{session}/surfaces"),
        Some(json!({ "title": "Manual" })),
    )
    .await;
    let signal = surface_updates
        .next()
        .expect("manual creation broadcasts a refetch");
    assert_eq!(
        serde_json::to_value(signal).unwrap(),
        json!({
            "type": "surface_updated", "surface_id": manual["id"]
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn automated_sessions_do_not_open_topic_defaults() {
    let (router, storage) = make_test_router();
    let topic_id = make_topic(&router, "People only").await;
    let owner = make_session(&router, Some(&topic_id)).await;
    let surface_id = make_populated_surface(&router, &owner).await;
    let entry_id = save(&router, &surface_id, &[]).await;
    let (status, _) = http_json(
        &router,
        "POST",
        &format!("/api/topics/{topic_id}/default-surfaces"),
        Some(json!({ "library_entry_id": entry_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let service = ConversationService::new(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
    );
    let automated = service
        .create_session_in_topic_for_agent(
            topic_id.parse().unwrap(),
            "gateway",
            swage_storage::SessionOrigin::ScheduleRun {
                schedule_id: uuid::Uuid::new_v4(),
            },
            None,
        )
        .await
        .unwrap();
    assert!(
        storage
            .list_surfaces_by_session(automated.id)
            .await
            .unwrap()
            .is_empty(),
        "a scheduled session has no person's default surfaces"
    );
}

/// An entry's tags, name and description are changed in place: the entry
/// keeps its id, what it saved and where it was saved from, the catalogue
/// shows the change to every open page, and the record says who made it
/// and what the entry had before.
#[tokio::test(flavor = "multi_thread")]
async fn an_entry_is_retagged_and_renamed_in_place_and_the_record_keeps_what_it_had() {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(StubProvider),
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let broadcast = state.broadcast.clone();
    let router = build_router(state);
    let topic_id = make_topic(&router, "Retag").await;
    let session = make_session(&router, Some(&topic_id)).await;
    let surface_id = make_populated_surface(&router, &session).await;
    let entry_id = save(&router, &surface_id, &["standup"]).await;
    let uri = format!("/api/surface-library/{entry_id}");
    let mut signals = broadcast.subscribe();
    let (_, as_saved) = http_json(&router, "GET", "/api/surface-library", None).await;
    let saved_at = as_saved["entries"][0]["created_at"].clone();
    assert!(saved_at.is_string(), "the catalogue says when it was saved");

    let (status, retagged) = http_json(
        &router,
        "PUT",
        &uri,
        Some(json!({ "tags": ["  Ops ", "ops", "Daily"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "retag: {retagged}");
    assert_eq!(retagged["id"], entry_id, "the entry is changed, not copied");
    assert_eq!(
        retagged["tags"],
        json!(["ops", "daily"]),
        "tags take the one canonical form"
    );
    assert_eq!(retagged["name"], "Standup", "a field left out stays");
    assert_eq!(
        retagged["modules"].as_array().unwrap().len(),
        2,
        "what was saved stays saved"
    );
    assert!(
        std::iter::from_fn(|| signals.try_recv().ok()).any(|event| matches!(
            event,
            ServerEvent::LibraryUpdated { entry_id: changed } if changed.to_string() == entry_id
        )),
        "open catalogues are told to read again"
    );
    let (_, catalogue) = http_json(&router, "GET", "/api/surface-library", None).await;
    let entries = catalogue["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "no second entry was made");
    assert_eq!(entries[0]["tags"], json!(["ops", "daily"]));
    assert_eq!(
        entries[0]["created_at"], saved_at,
        "a change to its tags leaves the day it was saved"
    );
    let (_, by_tag) = http_json(&router, "GET", "/api/surface-library?tag=standup", None).await;
    assert_eq!(
        by_tag["entries"],
        json!([]),
        "the old tag no longer finds it"
    );

    let (status, renamed) = http_json(
        &router,
        "PUT",
        &uri,
        Some(json!({ "name": " Morning standup ", "description": "Notes for the morning call." })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "rename: {renamed}");
    assert_eq!(renamed["name"], "Morning standup");
    assert_eq!(renamed["description"], "Notes for the morning call.");
    assert_eq!(renamed["tags"], json!(["ops", "daily"]));
    assert_eq!(
        renamed["created_at"], saved_at,
        "so does a change to its name"
    );

    let events = storage.list_audit_events().await.unwrap();
    let changes: Vec<_> = events
        .iter()
        .filter(|event| event.event_kind == "surface_library_entry_updated")
        .collect();
    assert_eq!(changes.len(), 2);
    let retag = changes
        .iter()
        .find(|event| event.metadata["prior"]["tags"] == json!(["standup"]))
        .expect("the retag records the tags the entry had");
    assert_eq!(retag.entity_id, entry_id);
    assert_eq!(retag.metadata["author"], "user");
    assert_eq!(retag.metadata["tags"], json!(["ops", "daily"]));
    let rename = changes
        .iter()
        .find(|event| {
            event.metadata["prior"]["name"] == "Standup"
                && event.metadata["name"] == "Morning standup"
        })
        .expect("the rename records the name the entry had");
    assert_eq!(
        rename.metadata["description"],
        "Notes for the morning call."
    );

    // Asking for what the entry already has changes and records nothing.
    let (status, same) = http_json(
        &router,
        "PUT",
        &uri,
        Some(json!({ "tags": ["OPS", "daily"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(same["updated_at"], renamed["updated_at"]);
    let after = storage.list_audit_events().await.unwrap();
    assert_eq!(
        after
            .iter()
            .filter(|event| event.event_kind == "surface_library_entry_updated")
            .count(),
        2
    );

    // Two editors start with ops and daily. Neither has seen the other's edit.
    for (body, expected) in [
        (
            json!({"add_tags": ["North"]}),
            json!(["ops", "daily", "north"]),
        ),
        (
            json!({"add_tags": [" Plans ", "plans", "daily"], "remove_tags": [" OPS "]}),
            json!(["daily", "north", "plans"]),
        ),
    ] {
        let (status, result) = http_json(&router, "PUT", &uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(result["tags"], expected);
    }
    let (_, catalogue) = http_json(&router, "GET", "/api/surface-library", None).await;
    assert_eq!(
        catalogue["entries"][0]["tags"],
        json!(["daily", "north", "plans"])
    );

    for (body, what) in [
        (
            json!({"tags": [], "add_tags": ["new"]}),
            "one way to edit tags",
        ),
        (json!({ "name": "   " }), "a name"),
        (json!({ "description": "" }), "a description"),
    ] {
        let (status, _) = http_json(&router, "PUT", &uri, Some(body)).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "an entry keeps {what}"
        );
    }
    let (status, _) = http_json(
        &router,
        "PUT",
        &format!("/api/surface-library/{}", uuid::Uuid::new_v4()),
        Some(json!({ "tags": ["ops"] })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "no such entry");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_to_an_entry_that_cannot_be_recorded_is_not_made() {
    let (router, storage) = make_test_router();
    let topic_id = make_topic(&router, "Atomic change").await;
    let session = make_session(&router, Some(&topic_id)).await;
    let surface_id = make_populated_surface(&router, &session).await;
    let entry_id = save(&router, &surface_id, &["standup"]).await;
    storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER reject_change_audit BEFORE INSERT ON audit_events
         WHEN NEW.event_kind = 'surface_library_entry_updated'
         BEGIN SELECT RAISE(ABORT, 'forced audit failure'); END;",
            )
        })
        .await
        .unwrap();

    let (status, _) = http_json(
        &router,
        "PUT",
        &format!("/api/surface-library/{entry_id}"),
        Some(json!({ "tags": ["ops"] })),
    )
    .await;
    assert!(
        !status.is_success(),
        "the audit insert must fail the change"
    );
    let entry = storage
        .get_library_entry(entry_id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        entry.tags,
        vec!["standup"],
        "the tags roll back with their rejected audit event"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_library_entry_leaves_the_surfaces_added_from_it() {
    let (router, _storage) = make_test_router();
    let topic_id = make_topic(&router, "Removal").await;
    let session = make_session(&router, Some(&topic_id)).await;
    let surface_id = make_populated_surface(&router, &session).await;
    let entry_id = save(&router, &surface_id, &[]).await;
    let (_, added) = http_json(
        &router,
        "POST",
        &format!("/api/sessions/{session}/surfaces"),
        Some(json!({ "title": "Copy", "library_entry_id": entry_id })),
    )
    .await;
    let added_id = added["id"].as_str().unwrap();

    let (status, _) = http_json(
        &router,
        "DELETE",
        &format!("/api/surface-library/{entry_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = http_json(
        &router,
        "GET",
        &format!("/api/surface-library/{entry_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, survivor) = http_json(&router, "GET", &format!("/api/surfaces/{added_id}"), None).await;
    assert_eq!(survivor["modules"].as_array().unwrap().len(), 2);
    assert!(
        survivor["library_entry_id"].is_null(),
        "the origin link clears; the surface stays"
    );
    assert_eq!(survivor["seeded_from_name"], "Standup");
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_an_origin_topic_preserves_the_library_and_other_topics_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("swage.db");
    let (router, storage) = {
        let storage = Arc::new(SqliteStorage::open(&db_path).unwrap());
        (router_over(Arc::clone(&storage)), storage)
    };
    let origin_topic = make_topic(&router, "Origin").await;
    let destination_topic = make_topic(&router, "Destination").await;
    let origin_session = make_session(&router, Some(&origin_topic)).await;
    let original = make_populated_surface(&router, &origin_session).await;
    let entry_id = save(&router, &original, &[]).await;
    let (status, _) = http_json(
        &router,
        "POST",
        &format!("/api/topics/{destination_topic}/default-surfaces"),
        Some(json!({ "library_entry_id": entry_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = http_json(
        &router,
        "DELETE",
        &format!("/api/topics/{origin_topic}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    drop(router);
    drop(storage);

    let storage = Arc::new(SqliteStorage::open(&db_path).unwrap());
    let router = router_over(storage);
    let (status, catalogue) = http_json(&router, "GET", "/api/surface-library", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        catalogue["entries"].as_array().unwrap().len(),
        1,
        "the entry survives topic deletion"
    );
    assert_eq!(catalogue["entries"][0]["id"], entry_id);
    assert_eq!(catalogue["entries"][0]["origin_topic_id"], origin_topic);
    assert_eq!(catalogue["entries"][0]["origin_topic_deleted"], true);
    let (_, entry) = http_json(
        &router,
        "GET",
        &format!("/api/surface-library/{entry_id}"),
        None,
    )
    .await;
    assert_eq!(entry["origin_topic_deleted"], true);
    assert_eq!(entry["modules"].as_array().unwrap().len(), 2);

    let destination_session = make_session(&router, Some(&destination_topic)).await;
    let (_, opened) = http_json(
        &router,
        "GET",
        &format!("/api/sessions/{destination_session}/surfaces"),
        None,
    )
    .await;
    assert_eq!(
        opened["surfaces"].as_array().unwrap().len(),
        1,
        "the destination default survives"
    );
    let default_id = opened["surfaces"][0]["id"].as_str().unwrap();
    assert_eq!(sources_of(&router, default_id).await, vec!["", ""]);

    let general_session = make_session(&router, None).await;
    let (status, general_surface) = http_json(
        &router,
        "POST",
        &format!("/api/sessions/{general_session}/surfaces"),
        Some(json!({ "title": "General copy", "library_entry_id": entry_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        sources_of(&router, general_surface["id"].as_str().unwrap()).await,
        vec!["", ""],
        "a deleted origin is never the general scope"
    );
}

/// The agent's discovery path through the tool itself: the catalogue is the
/// whole library with the entries carrying one of the session's topic tags
/// first, as the topic's Tags setting says; a list narrowed to one tag says
/// how many entries it left out; no listing carries module content; and
/// `add` seeds the chosen entry into the calling session through the same
/// content rule as the HTTP path.
#[tokio::test(flavor = "multi_thread")]
async fn the_library_tool_lists_topic_tagged_entries_first_and_adds_by_choice() {
    use serde_json::json;
    use swage_gateway::tool::Tool;
    use swage_gateway::tool_executor::GatewayToolContext;
    use swage_storage::store::{Storage, TopicStore};
    use swage_tool::context::MockToolContext;

    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(StubProvider),
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let router = build_router(state.clone());
    let ops = make_topic(&router, "Ops").await;
    let research = make_topic(&router, "Research").await;
    http_json(
        &router,
        "PUT",
        &format!("/api/topics/{ops}"),
        Some(json!({ "tags": ["ops"] })),
    )
    .await;
    let ops_session = make_session(&router, Some(&ops)).await;
    let research_session = make_session(&router, Some(&research)).await;
    let general_session = make_session(&router, None).await;
    // Two entries: one tagged ops (from the ops topic), one tagged sprint.
    let status_board = make_populated_surface(&router, &ops_session).await;
    let ops_entry = save(&router, &status_board, &["ops"]).await;
    let (_, retro) = http_json(
        &router,
        "POST",
        &format!("/api/sessions/{research_session}/surfaces"),
        Some(json!({ "title": "Retro" })),
    )
    .await;
    let (_, sprint_entry) = http_json(
        &router,
        "POST",
        &format!("/api/surfaces/{}/save", retro["id"].as_str().unwrap()),
        Some(json!({ "name": "Retro", "description": "End-of-sprint retrospective.", "tags": ["sprint"] })),
    )
    .await;

    let tool = swage_gateway::tool::surface::SurfaceLibraryTool;
    let ctx_for = |session: &str| {
        let base = MockToolContext::new("gateway", session.to_string());
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        (base, ws_tx)
    };

    let names = |listing: &serde_json::Value| -> Vec<String> {
        listing["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["name"].as_str().unwrap().to_string())
            .collect()
    };

    // The ops session is shown every entry, the one carrying its topic's tag
    // first though it was saved before the other.
    let (base, ws_tx) = ctx_for(&ops_session);
    let ctx = GatewayToolContext::new(&base, ws_tx, Arc::clone(&storage) as Arc<dyn Storage>)
        .with_app_state(Some(state.clone()));
    let listing = tool.execute(json!({}), &ctx).await.expect("catalogue");
    assert_eq!(listing["topic_tags"], json!(["ops"]));
    assert_eq!(names(&listing), vec!["Standup", "Retro"]);
    assert_eq!(listing["entries"][0]["carries_topic_tag"], true);
    assert_eq!(listing["entries"][1]["carries_topic_tag"], false);
    assert_eq!(
        listing["entries_not_shown"], 0,
        "the whole library is listed"
    );
    assert!(
        !listing.to_string().contains("shipped the gateway"),
        "the catalogue carries no content"
    );
    // One tag's entries alone, with the number left out beside them.
    let by_tag = tool
        .execute(json!({ "tag": " Sprint " }), &ctx)
        .await
        .expect("by tag");
    assert_eq!(names(&by_tag), vec!["Retro"]);
    assert_eq!(by_tag["entries"][0]["carries_topic_tag"], false);
    assert_eq!(
        by_tag["entries_not_shown"], 1,
        "the agent is told the list is not the library"
    );
    let no_such_tag = tool
        .execute(json!({ "tag": "finance" }), &ctx)
        .await
        .expect("a tag no entry carries");
    assert!(names(&no_such_tag).is_empty());
    assert_eq!(no_such_tag["entries_not_shown"], 2);

    let dispatch = swage_gateway::tool::ToolDispatcher::allow_all([Arc::new(
        swage_gateway::tool::surface::SurfaceLibraryTool,
    ) as Arc<dyn Tool>]);
    for (query, expected) in [
        (json!({}), &listing),
        (json!({"tag": " Sprint "}), &by_tag),
        (json!({"tag": "finance"}), &no_such_tag),
    ] {
        let result = dispatch
            .dispatch(
                "surface",
                json!({"operation":"list_library", "query":query}),
                &ctx,
                "gateway",
            )
            .await
            .expect("saved catalogue call")
            .result;
        assert_eq!(names(&result), names(expected));
        assert_eq!(result["entries_not_shown"], expected["entries_not_shown"]);
        assert!(!result.to_string().contains("shipped the gateway"));
    }
    let (_, person) = http_json(&router, "GET", "/api/surface-library", None).await;
    assert_eq!(names(&person), vec!["Retro", "Standup"]);

    // A session in a topic with no tags, and one in no topic, are shown the
    // library with nothing put first.
    for session in [&research_session, &general_session] {
        let (base, ws_tx) = ctx_for(session);
        let ctx = GatewayToolContext::new(&base, ws_tx, Arc::clone(&storage) as Arc<dyn Storage>)
            .with_app_state(Some(state.clone()));
        let listing = tool.execute(json!({}), &ctx).await.expect("catalogue");
        let other = dispatch
            .dispatch(
                "surface",
                json!({"operation":"list_library"}),
                &ctx,
                "gateway",
            )
            .await
            .unwrap()
            .result;
        assert_eq!(names(&other), names(&person));
        assert_eq!(other["entries_not_shown"], 0);
        assert_eq!(listing["topic_tags"], json!([]));
        assert_eq!(listing["entries"].as_array().unwrap().len(), 2);
        assert_eq!(listing["entries_not_shown"], 0);
        assert!(
            listing["entries"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["carries_topic_tag"] == false)
        );
    }

    // Adding by choice: the research session adds the ops entry and receives
    // the shape only; the ops session adds it and receives the content.
    let (base, ws_tx) = ctx_for(&research_session);
    let ctx_research =
        GatewayToolContext::new(&base, ws_tx, Arc::clone(&storage) as Arc<dyn Storage>)
            .with_app_state(Some(state.clone()));
    let added = tool
        .execute(
            json!({ "add": ops_entry, "title": "Ops board here" }),
            &ctx_research,
        )
        .await
        .expect("add");
    assert_eq!(added["session_id"], research_session);
    assert_eq!(added["library_entry_id"], ops_entry);
    let sources: Vec<&str> = added["modules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["source"].as_str().unwrap())
        .collect();
    assert_eq!(
        sources,
        vec!["", ""],
        "another topic's session receives the shape"
    );
    let added_home = tool
        .execute(json!({ "add": ops_entry }), &ctx)
        .await
        .expect("add at home");
    assert_eq!(
        added_home["title"], "Standup",
        "the title defaults to the entry's name"
    );
    let sources: Vec<&str> = added_home["modules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["source"].as_str().unwrap())
        .collect();
    assert_eq!(
        sources,
        vec!["## Yesterday: shipped the gateway", "## Blockers: none"]
    );
    let _ = sprint_entry;
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_copy_mode_survives_reopen_and_library_removal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("surfaces.db");
    let storage = Arc::new(SqliteStorage::open(&path).unwrap());
    let router = router_over(Arc::clone(&storage));
    let topic = make_topic(&router, "Origin").await;
    let origin = make_session(&router, Some(&topic)).await;
    let original = make_populated_surface(&router, &origin).await;
    let entry = save(&router, &original, &[]).await;
    let general = make_session(&router, None).await;
    let mut copies = Vec::new();
    for (session, shape_only) in [(&origin, false), (&general, true)] {
        let (status, copy) = http_json(
            &router,
            "POST",
            &format!("/api/sessions/{session}/surfaces"),
            Some(json!({"title": "Copy", "library_entry_id": entry})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(copy["shape_only"], shape_only);
        copies.push((copy["id"].as_str().unwrap().to_string(), shape_only));
    }
    http_json(
        &router,
        "DELETE",
        &format!("/api/surface-library/{entry}"),
        None,
    )
    .await;
    drop(router);
    drop(storage);
    let router = router_over(Arc::new(SqliteStorage::open(&path).unwrap()));
    for (id, shape_only) in copies {
        let (_, copy) = http_json(&router, "GET", &format!("/api/surfaces/{id}"), None).await;
        assert_eq!(copy["shape_only"], shape_only);
        assert_eq!(
            copy["modules"][0]["source"].as_str().unwrap().is_empty(),
            shape_only
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_http_rename_and_resolution_reach_the_record() {
    let (router, storage) = make_test_router();
    let session = make_session(&router, None).await;
    let id = make_populated_surface(&router, &session).await;
    let (status, renamed) = http_json(
        &router,
        "POST",
        &format!("/api/surfaces/{id}"),
        Some(json!({"title": "Boreal"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(renamed["title"], "Boreal");
    let module = &renamed["modules"][0]["id"];
    let (_, note) = http_json(
        &router,
        "POST",
        &format!("/api/surfaces/{id}/annotations"),
        Some(json!({"module_id": module, "body": "Accepted", "tags": []})),
    )
    .await;
    let note_id = note["id"].as_str().unwrap();
    let (status, resolved) = http_json(
        &router,
        "POST",
        &format!("/api/surfaces/{id}/annotations/{note_id}/resolve"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(resolved["resolved_at"].is_string());
    let (_, read) = http_json(&router, "GET", &format!("/api/surfaces/{id}"), None).await;
    assert_eq!(
        read["modules"][0]["annotations"][0]["resolved_at"],
        resolved["resolved_at"]
    );
    let events = storage.list_audit_events().await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.event_kind == "surface_renamed" && e.metadata["author"] == "user")
    );
    assert!(
        events.iter().any(
            |e| e.event_kind == "surface_annotation_resolved" && e.metadata["author"] == "user"
        )
    );
}
