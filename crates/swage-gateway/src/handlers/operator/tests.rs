use axum::http::{Request, StatusCode};
use tower::ServiceExt;
use uuid::Uuid;

use swage_storage::store::{SessionStore, TopicStore};

use crate::handlers::test_support::{body_json, make_router};

/// The audit record is read by session, entity and kind, through the
/// API, in pages — never by querying storage.
#[tokio::test(flavor = "multi_thread")]
async fn the_audit_surface_lists_events_by_session_entity_and_kind_in_pages() {
    use swage_storage::model::{NewAuditEvent, NewSession};
    use swage_storage::store::AuditStore;

    let (router, storage) = make_router();
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(NewSession {
            ..swage_storage::fixtures::new_session(topic.id)
        })
        .await
        .unwrap();
    let event = |id: &str, session_id: Option<Uuid>, entity_kind: &str, kind: &str| NewAuditEvent {
        id: id.into(),
        session_id,
        entity_kind: entity_kind.into(),
        entity_id: "x".into(),
        event_kind: kind.into(),
        summary: format!("{kind} on {entity_kind}"),
        metadata: serde_json::json!({ "id": id }),
    };
    for new in [
        event("a1", Some(session.id), "turn", "state_transition"),
        event("a2", Some(session.id), "surface", "surface_module_written"),
        event("a3", None, "settings", "configuration_change"),
    ] {
        storage.create_audit_event(new).await.unwrap();
    }
    let get = |uri: String| {
        let router = router.clone();
        async move {
            let resp = router
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(uri)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            body_json(resp).await
        }
    };
    let ids = |body: &serde_json::Value| {
        body["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };

    let by_session = get(format!(
        "/api/operator/audit-events?session_id={}",
        session.id
    ))
    .await;
    assert_eq!(
        ids(&by_session),
        vec!["a2", "a1"],
        "newest first, the session's only"
    );
    assert_eq!(by_session["events"][0]["entity_kind"], "surface");
    assert_eq!(by_session["events"][0]["metadata"]["id"], "a2");

    let by_kind = get("/api/operator/audit-events?event_kind=configuration_change".into()).await;
    assert_eq!(ids(&by_kind), vec!["a3"]);
    assert!(
        by_kind["next_cursor"].is_null(),
        "a page that ends the record has no cursor"
    );

    let page = get("/api/operator/audit-events?limit=2".into()).await;
    assert_eq!(ids(&page), vec!["a3", "a2"]);
    let cursor = &page["next_cursor"];
    assert!(cursor.is_object(), "a full page hands back a cursor");
    let older = get(format!(
        "/api/operator/audit-events?limit=2&before={}&before_id={}",
        urlencoded(cursor["created_at"].as_str().unwrap()),
        cursor["id"].as_str().unwrap()
    ))
    .await;
    assert_eq!(ids(&older), vec!["a1"]);

    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/operator/audit-events?limit=0")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "a page needs a size: the refusal is a validation error"
    );
}

fn urlencoded(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace('+', "%2B")
        .replace(':', "%3A")
}

#[tokio::test]
async fn operator_history_reconstructs_only_configuration_and_experiment_records_newest_first() {
    use swage_storage::model::{NewAuditEvent, NewSession, NewTurn, TurnState};
    use swage_storage::store::{AuditStore, ContextSnapshotStore, TurnStore};

    let (router, storage) = make_router();
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(NewSession {
            agent_id: "operator".into(),
            ..swage_storage::fixtures::new_session(topic.id)
        })
        .await
        .unwrap();
    let thread = swage_storage::ThreadStore::create(
        storage.as_ref(),
        swage_storage::model::NewThread {
            session_id: session.id,
            agent_id: "operator".into(),
        },
    )
    .await
    .unwrap();
    let turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "operator".into(),
            state: TurnState::Completed,
            user_input: Some("inspect history".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();

    storage
        .create_audit_event(NewAuditEvent {
            id: "config-1".into(),
            session_id: Some(session.id),
            entity_kind: "provider".into(),
            entity_id: "openai".into(),
            event_kind: "configuration_change".into(),
            summary: "updated provider".into(),
            metadata: serde_json::json!({
                "action": "updated",
                "source": "settings_ui",
                "prior_state": {"model": "old", "api_key": "[REDACTED]"},
                "new_state": {"model": "new", "api_key": "[REDACTED]"},
                "changes": [{"path": ["model"], "label": "Model", "prior": "old", "new": "new"}]
            }),
        })
        .await
        .unwrap();
    storage
        .create_audit_event(NewAuditEvent {
            id: "config-2".into(),
            session_id: None,
            entity_kind: "schedule".into(),
            entity_id: "daily".into(),
            event_kind: "configuration_change".into(),
            summary: "created schedule".into(),
            metadata: serde_json::json!({
                "action": "created",
                "source": "operator_http",
                "prior_state": null,
                "new_state": {"message": "Daily report", "status": "active"},
                "changes": []
            }),
        })
        .await
        .unwrap();
    storage
        .create_audit_event(NewAuditEvent {
            id: "ignored".into(),
            session_id: Some(session.id),
            entity_kind: "turn".into(),
            entity_id: turn.id.to_string(),
            event_kind: "turn_completed".into(),
            summary: "completed".into(),
            metadata: serde_json::json!({"secret": "must not leak"}),
        })
        .await
        .unwrap();
    storage
        .create_audit_event(NewAuditEvent {
            id: "variant-1".into(),
            session_id: Some(session.id),
            entity_kind: "experiment_location".into(),
            entity_id: "context_assembly".into(),
            event_kind: "variant_selected".into(),
            summary: "selected variant".into(),
            metadata: serde_json::json!({
                "variant": "compact",
                "reason": "drawn",
                "turn_id": turn.id
            }),
        })
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    storage
        .create_audit_event(NewAuditEvent {
            id: "variant-2".into(),
            session_id: Some(session.id),
            entity_kind: "experiment_location".into(),
            entity_id: "task_prompt".into(),
            event_kind: "variant_selected".into(),
            summary: "selected task prompt variant".into(),
            metadata: serde_json::json!({
                "variant": "focused",
                "reason": "drawn",
                "turn_id": turn.id
            }),
        })
        .await
        .unwrap();
    let report = swage_protocol::client::context::AssemblyReport {
        assembly_name: "balanced".into(),
        total_tokens: 321,
        ..Default::default()
    };
    storage
        .store_snapshot(turn.id, &serde_json::to_string(&report).unwrap())
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    let later_turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "operator".into(),
            state: TurnState::Completed,
            user_input: Some("inspect newer history".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let later_report = swage_protocol::client::context::AssemblyReport {
        assembly_name: "focused".into(),
        total_tokens: 123,
        ..Default::default()
    };
    storage
        .store_snapshot(
            later_turn.id,
            &serde_json::to_string(&later_report).unwrap(),
        )
        .await
        .unwrap();

    let response = router
        .oneshot(
            Request::builder()
                .uri("/api/operator/history")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    let changes = body["configuration_changes"].as_array().unwrap();
    assert_eq!(
        changes.len(),
        2,
        "unrelated audit events must be filtered out"
    );
    assert_eq!(changes[0]["resource_kind"], "schedule", "newest first");
    assert_eq!(changes[0]["prior_state"], serde_json::Value::Null);
    assert_eq!(changes[0]["new_state"]["message"], "Daily report");
    assert_eq!(changes[1]["resource_kind"], "provider");
    assert_eq!(changes[1]["resource_id"], "openai");
    assert_eq!(changes[1]["action"], "updated");
    assert_eq!(changes[1]["source"], "settings_ui");
    assert_eq!(changes[1]["session_id"], session.id.to_string());
    assert_eq!(changes[1]["prior_state"]["model"], "old");
    assert_eq!(changes[1]["new_state"]["model"], "new");
    assert_eq!(changes[1]["changes"][0]["label"], "Model");
    assert_eq!(changes[1]["prior_state"]["api_key"], "[REDACTED]");
    assert!(!body.to_string().contains("must not leak"));

    let variants = body["variant_selections"].as_array().unwrap();
    assert_eq!(variants.len(), 2);
    assert_eq!(variants[0]["variant"], "focused", "newest first");
    assert_eq!(variants[0]["reason"], "drawn");
    assert_eq!(variants[1]["turn_id"], turn.id.to_string());
    let assemblies = body["assembly_reports"].as_array().unwrap();
    assert_eq!(assemblies.len(), 2);
    assert_eq!(
        assemblies[0]["turn_id"],
        later_turn.id.to_string(),
        "newest first"
    );
    assert_eq!(assemblies[0]["assembly_name"], "focused");
    assert_eq!(assemblies[1]["turn_id"], turn.id.to_string());
    assert_eq!(assemblies[1]["assembly_name"], "balanced");
    assert!(assemblies[0].get("report").is_none());
    assert_eq!(storage.last_snapshot_list_limit(), 100);
}

/// The model calls a session caused are read through the API: its own and
/// a delegated agent's together, with the calls of no session apart.
#[tokio::test(flavor = "multi_thread")]
async fn the_model_calls_route_lists_a_sessions_calls_and_those_of_no_session() {
    use swage_storage::model::{NewAuditEvent, NewSession, SessionOrigin};
    use swage_storage::store::AuditStore;

    let (router, storage) = make_router();
    let topic = storage.general_scope().await.unwrap();
    let conversation = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let delegated = storage
        .create_session(NewSession {
            origin: SessionOrigin::Delegation {
                parent_session_id: conversation.id,
            },
            ..swage_storage::fixtures::new_session(topic.id)
        })
        .await
        .unwrap();
    let completion = |id: &str, session_id: Option<Uuid>, purpose: &str| NewAuditEvent {
        id: id.into(),
        session_id,
        entity_kind: "completion".into(),
        entity_id: id.into(),
        event_kind: "completion".into(),
        summary: format!("completion {id}"),
        metadata: serde_json::json!({ "purpose": purpose, "content": "what the call returned" }),
    };
    let call = |purpose: &str| swage_storage::NewModelCall {
        purpose: Some(purpose.into()),
        input_tokens: Some(100),
        output_tokens: Some(10),
        cache_read_tokens: Some(80),
        cache_write_tokens: Some(20),
        cache_verdict: Some(swage_protocol::hosting::PromptCacheVerdict::Served),
        ..swage_storage::fixtures::new_model_call("fixture-model", "finished")
    };
    for (id, session, purpose) in [
        ("c1", Some(conversation.id), "reply"),
        ("c2", Some(delegated.id), "reply"),
        ("c3", Some(conversation.id), "conversation_summary"),
        ("c4", None, "schedule_check"),
    ] {
        storage
            .record_model_call(
                completion(id, session, purpose),
                call(purpose),
                None,
                Vec::new(),
            )
            .await
            .unwrap();
    }
    let get = |uri: String| {
        let router = router.clone();
        async move {
            router
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(uri)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        }
    };
    let ids = |body: &serde_json::Value| {
        body["calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|call| call["id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };

    let resp = get(format!(
        "/api/operator/model-calls?session_id={}",
        conversation.id
    ))
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let caused = body_json(resp).await;
    assert_eq!(ids(&caused), vec!["c3", "c2", "c1"]);
    assert_eq!(caused["calls"][0]["purpose"], "conversation_summary");
    assert_eq!(caused["calls"][1]["session_id"], delegated.id.to_string());
    assert_eq!(caused["calls"][1]["cache_read_tokens"], 80);
    assert_eq!(caused["calls"][1]["cache_verdict"], "served");
    assert!(
        caused["calls"][0].get("content").is_none(),
        "the list holds none of what a call returned"
    );
    assert_eq!(caused["totals"]["calls"], 3);
    assert_eq!(caused["totals"]["input_tokens"], 300);
    assert_eq!(caused["totals"]["cache_read_tokens"], 240);
    assert_eq!(caused["sessions"][0]["id"], conversation.id.to_string());
    assert_eq!(caused["sessions"][1]["id"], delegated.id.to_string());
    assert_eq!(caused["sessions"][1]["origin"]["kind"], "delegation");
    assert_eq!(caused["program_turns"], serde_json::json!([]));

    let resp = get("/api/operator/model-calls".into()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let of_none = body_json(resp).await;
    assert_eq!(ids(&of_none), vec!["c4"]);
    assert_eq!(of_none["calls"][0]["purpose"], "schedule_check");
    assert!(of_none["calls"][0]["session_id"].is_null());

    let resp = get(format!(
        "/api/operator/model-calls?session_id={}",
        Uuid::new_v4()
    ))
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::NOT_FOUND,
        "a session that is not stored has no list"
    );
    let resp = get("/api/operator/model-calls?limit=0".into()).await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
}
