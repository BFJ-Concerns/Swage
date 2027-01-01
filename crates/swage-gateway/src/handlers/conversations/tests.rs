use axum::http::{Request, StatusCode};
use tower::ServiceExt;
use uuid::Uuid;

use swage_storage::store::{MessageStore, SessionStore, TopicStore};

use crate::handlers::test_support::{body_json, make_router, make_router_with_provider_and_config};

fn router_with_test_model() -> (
    axum::Router,
    std::sync::Arc<crate::test_support::MockStorage>,
) {
    use crate::test_support::{MockProvider, MockStorage, sandboxed_turn_config};
    use std::sync::Arc;
    let mut config = sandboxed_turn_config();
    config
        .models
        .entries
        .insert("test-model".into(), Default::default());
    make_router_with_provider_and_config(
        Arc::new(MockProvider::new(vec![])),
        Arc::new(MockStorage::new()),
        config,
    )
}

#[tokio::test]
async fn post_conversations_returns_201_with_json() {
    let (router, _storage) = make_router();

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    assert!(body["id"].is_string(), "response should have a string id");
    // A conversation created without a topic runs in the general scope
    // and carries no topic on the wire.
    assert!(body.get("topic_id").is_none(), "{body}");
    assert!(body["created_at"].is_string());
    assert!(body["last_activity"].is_string());
}

#[tokio::test]
async fn post_conversations_rejects_unknown_request_fields() {
    let (router, _storage) = make_router();

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"topic_id":"not-a-target"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    // An extractor rejection answers in the wire error contract's shape,
    // exactly as a handler's own refusal would.
    let body = body_json(resp).await;
    assert_eq!(body["code"], "validation_error");
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("topic_id")),
        "rejection should name the unknown field: {body}"
    );
}

#[tokio::test]
async fn post_conversations_accepts_documented_request_fields() {
    let (router, _storage) = router_with_test_model();

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    r#"{"selected_model_id":"test-model","agent_id":"gateway"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    assert_eq!(body["selected_model_id"], "test-model");
}

#[tokio::test]
async fn post_conversations_rejects_unknown_effort_before_writes() {
    let (router, storage) = make_router();

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"effort":"extreme"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let db = storage.db.lock().await;
    assert!(db.sessions.is_empty());
    assert!(db.threads.is_empty());
}

#[tokio::test]
async fn get_conversations_returns_200_with_array() {
    let (router, _) = make_router();

    // Create two conversations first.
    router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/conversations")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let list = body["conversations"].as_array().unwrap();
    assert_eq!(list.len(), 2);
}

#[tokio::test]
async fn get_conversation_by_id_returns_200_with_messages() {
    let (router, _) = make_router();

    // Create a conversation.
    let create_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let create_body = body_json(create_resp).await;
    let id = create_body["id"].as_str().unwrap();

    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/conversations/{id}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["id"].as_str().unwrap(), id);
    assert!(body["messages"].is_array());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_thread_comes_with_its_masked_compactions() {
    use crate::config_change::AgentCaller;
    use swage_core::Role;
    use swage_storage::model::{ConversationStretch, NewMessage, NewThread, NewTurn, TurnState};

    let (state, session_id) = crate::test_support::sqlite_state_with_session().await;
    let thread = state
        .storage
        .create(NewThread {
            session_id,
            agent_id: "gateway".into(),
        })
        .await
        .unwrap();
    let turn = state
        .storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".into(),
            state: TurnState::Completed,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    // Taken up again, and stopped before it wrote a message.
    let again = state
        .storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let mut messages = Vec::new();
    for (position, (role, content)) in [
        (Role::User, "Original request"),
        (Role::Assistant, "First reply"),
        (Role::User, "Continue"),
    ]
    .into_iter()
    .enumerate()
    {
        let row = state
            .storage
            .create_message(NewMessage {
                turn_id: Some(turn.id),
                ..swage_storage::fixtures::new_message(thread.id, role, content, position as i32)
            })
            .await
            .unwrap();
        messages.push(row.id);
    }
    for sequence in 1..=3 {
        state
            .storage
            .save_stretch(ConversationStretch {
                thread_id: thread.id,
                sequence,
                turn_id: if sequence == 3 { again.id } else { turn.id },
                round: sequence + 1,
                covered: vec![messages[sequence - 1]],
                follows: None,
                verbatim: false,
                summary: format!("Summary {sequence} private-value"),
                account: (sequence == 2).then(|| "Joint account private-value".into()),
                reason: "Length limit private-value".into(),
            })
            .await
            .unwrap();
    }
    // The secret was registered after both summaries were written.
    state
        .storage
        .registered_secret_values()
        .replace(vec!["private-value".into()]);
    let router = crate::server::build_router(state);
    let read = async |uri: String, agent: bool| {
        let mut request = Request::builder().uri(uri);
        if agent {
            request = request.extension(AgentCaller {
                tool: "conversation",
                session_id,
                agent_id: "gateway".into(),
                turn_id: Some(turn.id),
                access: None,
                reply_control: None,
            });
        }
        let response = router
            .clone()
            .oneshot(request.body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        body_json(response).await
    };
    let path = format!("/api/threads/{}", thread.id);
    for uri in [format!("/api/conversations/{session_id}"), path.clone()] {
        let detail = read(uri.clone(), false).await;
        assert_eq!(detail["messages"][0]["content"], "Original request");
        assert!(!detail.to_string().contains("private-value"));
        let records = detail["compactions"].as_array().unwrap();
        assert_eq!(records.len(), 3);
        assert_eq!(records[2]["after_message_id"], messages[2].to_string());
        assert!(records[1].get("after_message_id").is_none());
        assert_eq!(records[0]["summary"], "Summary 1 [REDACTED_SECRET]");
        assert!(records[0].get("account").is_none());
        assert_eq!(records[1]["turn_id"], turn.id.to_string());
        assert_eq!(records[1]["round"], 3);
        assert_eq!(records[1]["reason"], "Length limit [REDACTED_SECRET]");
        assert_eq!(records[1]["account"], "Joint account [REDACTED_SECRET]");
        assert!(records[1].get("covered").is_none());
        let agent = read(uri, true).await;
        assert_eq!(agent["messages"], detail["messages"]);
        assert_eq!(agent["compactions"], detail["compactions"]);
    }
    let focus = read(format!("{path}?around_message_id={}", messages[0]), false).await;
    assert!(focus.get("compactions").is_none());
}

#[tokio::test]
async fn get_non_existent_conversation_returns_404() {
    let (router, _) = make_router();
    let missing = Uuid::new_v4();

    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/conversations/{missing}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body = body_json(resp).await;
    assert_eq!(body["code"].as_str().unwrap(), "not_found");
}

#[tokio::test]
async fn deleting_a_conversation_answers_with_what_it_did() {
    let (router, _) = make_router();

    let create_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let create_body = body_json(create_resp).await;
    let id = create_body["id"].as_str().unwrap();

    let del_resp = router
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/conversations/{id}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(del_resp.status(), StatusCode::OK);
    let deletion = body_json(del_resp).await;
    assert_eq!(deletion["stopped_work"], false, "{deletion}");
    assert_eq!(
        deletion["folders_kept"],
        serde_json::json!([]),
        "{deletion}"
    );
}

#[tokio::test]
async fn get_topic_sessions_returns_200_with_array() {
    let (router, storage) = make_router();

    // Create a named topic directly in storage.
    let topic = storage
        .create(swage_storage::model::NewTopic {
            name: "my-topic".into(),
            slug: "my-topic".into(),
        })
        .await
        .unwrap();

    // Add two sessions to that topic.
    storage
        .create_session(swage_storage::model::NewSession {
            ..swage_storage::fixtures::new_session(topic.id)
        })
        .await
        .unwrap();
    storage
        .create_session(swage_storage::model::NewSession {
            ..swage_storage::fixtures::new_session(topic.id)
        })
        .await
        .unwrap();

    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/topics/{}/sessions", topic.id))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    // Gateway wraps sessions in a "conversations" key (frontend-compatible).
    let list = body["conversations"].as_array().unwrap();
    assert_eq!(list.len(), 2);
}

#[tokio::test]
async fn get_topic_sessions_scopes_to_topic() {
    let (router, storage) = make_router();

    let topic_a = storage
        .create(swage_storage::model::NewTopic {
            name: "topic-a".into(),
            slug: "topic-a".into(),
        })
        .await
        .unwrap();
    let topic_b = storage
        .create(swage_storage::model::NewTopic {
            name: "topic-b".into(),
            slug: "topic-b".into(),
        })
        .await
        .unwrap();

    // One session in A, two in B.
    storage
        .create_session(swage_storage::model::NewSession {
            ..swage_storage::fixtures::new_session(topic_a.id)
        })
        .await
        .unwrap();
    storage
        .create_session(swage_storage::model::NewSession {
            ..swage_storage::fixtures::new_session(topic_b.id)
        })
        .await
        .unwrap();
    storage
        .create_session(swage_storage::model::NewSession {
            ..swage_storage::fixtures::new_session(topic_b.id)
        })
        .await
        .unwrap();

    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/topics/{}/sessions", topic_a.id))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let body = body_json(resp).await;
    let list = body["conversations"].as_array().unwrap();
    // Only sessions belonging to topic A.
    assert_eq!(list.len(), 1);
}

#[tokio::test]
async fn get_topic_sessions_returns_404_for_unknown_topic() {
    let (router, _) = make_router();
    let missing = Uuid::new_v4();

    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/topics/{missing}/sessions"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body = body_json(resp).await;
    assert_eq!(body["code"].as_str().unwrap(), "not_found");
}

#[tokio::test]
async fn post_topic_sessions_returns_201_with_json() {
    let (router, storage) = make_router();

    let topic = storage
        .create(swage_storage::model::NewTopic {
            name: "my-topic".into(),
            slug: "my-topic".into(),
        })
        .await
        .unwrap();

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/topics/{}/sessions", topic.id))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    assert!(body["id"].is_string());
    // Session should be associated with the specified topic.
    assert_eq!(body["topic_id"].as_str().unwrap(), topic.id.to_string());
}

#[tokio::test]
async fn post_topic_sessions_rejects_unknown_request_fields() {
    let (router, storage) = make_router();
    let topic = storage
        .create(swage_storage::model::NewTopic {
            name: "strict-request-topic".into(),
            slug: "strict-request-topic".into(),
        })
        .await
        .unwrap();

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/topics/{}/sessions", topic.id))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"topic_id":"not-a-target"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    // An extractor rejection answers in the wire error contract's shape,
    // exactly as a handler's own refusal would.
    let body = body_json(resp).await;
    assert_eq!(body["code"], "validation_error");
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("topic_id")),
        "rejection should name the unknown field: {body}"
    );
}

#[tokio::test]
async fn post_topic_sessions_accepts_documented_request_fields() {
    let (router, storage) = router_with_test_model();
    let topic = storage
        .create(swage_storage::model::NewTopic {
            name: "documented-fields-topic".into(),
            slug: "documented-fields-topic".into(),
        })
        .await
        .unwrap();

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/topics/{}/sessions", topic.id))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    r#"{"selected_model_id":"test-model","agent_id":"gateway"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    assert_eq!(body["topic_id"], topic.id.to_string());
    assert_eq!(body["selected_model_id"], "test-model");
}

#[tokio::test]
async fn post_topic_sessions_returns_404_for_unknown_topic() {
    let (router, _) = make_router();
    let missing = Uuid::new_v4();

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/topics/{missing}/sessions"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body = body_json(resp).await;
    assert_eq!(body["code"].as_str().unwrap(), "not_found");
}

#[tokio::test]
async fn post_conversation_branches_creates_independent_thread_copy() {
    let (router, storage) = make_router();

    let create_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let create_body = body_json(create_resp).await;
    let session_id: Uuid = create_body["id"].as_str().unwrap().parse().unwrap();

    let threads = swage_storage::ThreadStore::list_by_session(storage.as_ref(), session_id)
        .await
        .unwrap();
    let parent_thread_id = threads[0].id;
    let first = storage
        .create_message(swage_storage::fixtures::new_message(
            parent_thread_id,
            swage_core::Role::User,
            "hello",
            0,
        ))
        .await
        .unwrap();
    storage
        .create_message(swage_storage::fixtures::new_message(
            parent_thread_id,
            swage_core::Role::Assistant,
            "draft",
            1,
        ))
        .await
        .unwrap();

    let branch_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/conversations/{session_id}/branches"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({
                        "thread_id": parent_thread_id,
                        "from_message_id": first.id,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(branch_resp.status(), StatusCode::CREATED);
    let branch_body = body_json(branch_resp).await;
    let child_thread_id: Uuid = branch_body["child_thread_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    storage
        .create_message(swage_storage::fixtures::new_message(
            parent_thread_id,
            swage_core::Role::User,
            "parent continues",
            2,
        ))
        .await
        .unwrap();

    let thread_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/threads/{child_thread_id}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(thread_resp.status(), StatusCode::OK);
    let thread_body = body_json(thread_resp).await;
    let branch_messages = thread_body["messages"].as_array().unwrap();
    assert_eq!(branch_messages.len(), 1);
    assert_eq!(branch_messages[0]["content"], "hello");

    let branches_resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/conversations/{session_id}/branches"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(branches_resp.status(), StatusCode::OK);
    let branches_body = body_json(branches_resp).await;
    let branches = branches_body["branches"].as_array().unwrap();
    assert_eq!(branches.len(), 1);
    assert_eq!(branches[0]["child_thread_id"], child_thread_id.to_string());
    assert_eq!(branches[0]["state"], "idle");
    assert_eq!(branches[0]["branched_from_preview"], "hello");
}

#[tokio::test]
async fn delete_non_existent_conversation_returns_404() {
    let (router, _) = make_router();
    let missing = Uuid::new_v4();

    let resp = router
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/conversations/{missing}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body = body_json(resp).await;
    assert_eq!(body["code"].as_str().unwrap(), "not_found");
}
