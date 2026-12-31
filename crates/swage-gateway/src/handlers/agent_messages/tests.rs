use std::sync::Arc;

use axum::http::{Request, StatusCode};
use tower::ServiceExt;
use uuid::Uuid;

use swage_core::GatewayError;
use swage_provider::LlmProvider;
use swage_storage::store::{SessionStore, Storage, TopicStore};

use super::{deliver_external_delegate_completion, execute_external_delegate_message};
use crate::{
    handlers::test_support::{
        body_json, make_router, spawn_live_server, wait_for_terminal_message_status,
    },
    server::build_router,
    state::AppState,
    test_support::SwageHomeGuard,
    test_support::{CapturingMultiRoundProvider, MockProvider, MockStorage},
};

#[tokio::test(flavor = "multi_thread")]
async fn external_delegate_stream_error_fails_original_message() {
    use swage_client::http::GatewayClient;
    use swage_core::StreamChunk;
    use swage_storage::store::AgentMessageStore;

    let provider = Arc::new(MockProvider::new(vec![StreamChunk::Error {
        message: "delegate stream failed".into(),
    }]));
    let storage = Arc::new(MockStorage::new());
    let (base_url, server, storage) =
        spawn_live_server(provider as Arc<dyn LlmProvider>, storage).await;

    let client = GatewayClient::new(&base_url);
    let default_topic = storage.general_scope().await.expect("get default topic");
    let sent_message = client
        .send_agent_message_in_topic(
            default_topic.id,
            "agent-a",
            "gateway",
            "delegate",
            None,
            serde_json::json!({ "task": "fail during delegated work" }),
        )
        .await
        .expect("send delegate message through live gateway");
    let message_id = sent_message.id;

    let message_status = wait_for_terminal_message_status(&client, message_id).await;

    assert_eq!(message_status.status, "failed");
    let stored = storage
        .get_agent_message(message_id)
        .await
        .expect("message lookup")
        .expect("message exists");
    assert!(
        stored
            .failure_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("delegate stream failed")),
        "failure reason should include provider stream failure: {:?}",
        stored.failure_reason
    );

    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_external_delegate_composition_is_rejected_before_dispatcher_provisioning() {
    use swage_agent::MessageRouter;
    use swage_core::MessageKind;
    use swage_storage::Storage;

    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::TopicStore>,
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    // The injected failure is consumed at build_gateway_dispatcher entry.
    // Non-consumption therefore proves the builder was never entered.
    state.fail_next_dispatcher_builds(1);
    let router = MessageRouter::new(state.storage.clone(), None);
    let malformed = router
        .send_message(swage_storage::NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "agent-a".into(),
            recipient_agent_id: "agent-b".into(),
            kind: MessageKind::Delegate,
            correlation_id: None,
            payload: serde_json::json!({"task": "inspect", "assembly": ["invalid"]}),
        })
        .await
        .expect("malformed delegate message");

    let error = Box::pin(execute_external_delegate_message(
        state.clone(),
        malformed,
        topic.id,
        None,
    ))
    .await
    .expect_err("malformed composition must be rejected");
    assert!(matches!(
        error.cause(),
        Some(GatewayError::ValidationError(_))
    ));

    let valid = router
        .send_message(swage_storage::NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "agent-a".into(),
            recipient_agent_id: "agent-b".into(),
            kind: MessageKind::Delegate,
            correlation_id: None,
            payload: serde_json::json!({"task": "inspect", "assembly": "focused"}),
        })
        .await
        .expect("valid delegate message");
    let error = Box::pin(execute_external_delegate_message(
        state, valid, topic.id, None,
    ))
    .await
    .expect_err("unconsumed dispatcher failure proves malformed input provisioned nothing");
    assert!(
        error
            .message()
            .contains("injected dispatcher build failure")
    );
}

/// A delegated child executes without a session of its own, so a refused
/// build's audit belongs to whoever asked for it: the sender turn and its
/// session, or the message itself when no turn sent it.
#[tokio::test(flavor = "multi_thread")]
async fn external_delegate_setup_refusal_is_recorded_under_its_sender() {
    use swage_agent::MessageRouter;
    use swage_core::MessageKind;
    use swage_storage::model::{NewSession, NewThread, NewTurn, TurnState};
    use swage_storage::store::{ThreadStore, TurnStore};

    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let session = storage
        .create_session(NewSession {
            agent_id: "agent-a".into(),
            ..swage_storage::fixtures::new_session(topic.id)
        })
        .await
        .unwrap();
    let thread = ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id: session.id,
            agent_id: "agent-a".into(),
        },
    )
    .await
    .unwrap();
    let sender_turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "agent-a".into(),
            state: TurnState::Processing,
            user_input: Some("delegate".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::TopicStore>,
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let router = MessageRouter::new(state.storage.clone(), None);
    let mut messages = Vec::new();
    for sender_turn_id in [Some(sender_turn.id), None] {
        let message = router
            .send_message(swage_storage::NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: "agent-a".into(),
                recipient_agent_id: "agent-b".into(),
                kind: MessageKind::Delegate,
                correlation_id: None,
                payload: serde_json::json!({"task": "inspect"}),
            })
            .await
            .expect("delegate message");
        state.fail_next_dispatcher_builds(1);
        Box::pin(execute_external_delegate_message(
            state.clone(),
            message.clone(),
            topic.id,
            sender_turn_id,
        ))
        .await
        .expect_err("a delegated build whose sandbox fails is refused");
        messages.push(message.id);
    }

    let failures: Vec<_> = state
        .storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.event_kind == "sandbox_setup_failed")
        .collect();
    assert_eq!(failures.len(), 2, "{failures:?}");
    let from_turn = failures
        .iter()
        .find(|event| event.entity_kind == "turn")
        .expect("the refusal sent from a turn");
    assert_eq!(from_turn.session_id, Some(session.id));
    assert_eq!(from_turn.entity_id, sender_turn.id.to_string());
    let from_message = failures
        .iter()
        .find(|event| event.entity_kind == "agent_message")
        .expect("the refusal sent without a turn");
    assert_eq!(from_message.session_id, None);
    assert_eq!(from_message.entity_id, messages[1].to_string());
    assert!(
        failures
            .iter()
            .all(|event| event.metadata["agent_id"] == "agent-b")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_external_delegate_leaves_the_question_for_a_gated_tool_and_goes_on() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use swage_core::{FinishReason, StreamChunk};
    use swage_storage::store::{AgentMessageStore, ApprovalStore};

    let _swage_home = SwageHomeGuard::new();

    struct CountingEchoTool(Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl crate::tool::Tool for CountingEchoTool {
        fn name(&self) -> &str {
            "echo"
        }

        fn description(&self) -> &str {
            "Echo the input back"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"]
            })
        }

        async fn execute(
            &self,
            arguments: serde_json::Value,
            _ctx: &dyn swage_tool::context::ToolContext,
        ) -> Result<serde_json::Value, swage_core::ToolError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(serde_json::json!({ "output": arguments["text"] }))
        }
    }

    let (provider, _) = CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "external-delegate-echo".into(),
                name: "echo".into(),
                arguments: serde_json::json!({ "text": "delegated" }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "External delegated tool completed".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]);
    let storage = Arc::new(MockStorage::new());
    let topic = storage.general_scope().await.expect("create default topic");
    let executions = Arc::new(AtomicUsize::new(0));
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.require_approval =
        vec![swage_config::RequireApprovalEntry::Simple("echo".into())];
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![Arc::new(CountingEchoTool(Arc::clone(
            &executions,
        ))) as Arc<dyn crate::tool::Tool>]),
        None,
    );
    let router = build_router(state);

    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/messages")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({
                        "sender_agent_id": "agent-a",
                        "recipient_agent_id": "gateway",
                        "kind": "delegate",
                        "topic_id": topic.id,
                        "payload": { "task": "Use echo" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);
    let body = body_json(response).await;
    let message_id = body["id"]
        .as_str()
        .expect("message id string")
        .parse::<Uuid>()
        .expect("message id uuid");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let message = storage
            .get_agent_message(message_id)
            .await
            .expect("message lookup")
            .expect("message exists");
        if matches!(
            message.status,
            swage_core::MessageStatus::Delivered | swage_core::MessageStatus::Failed
        ) {
            assert_eq!(message.status, swage_core::MessageStatus::Delivered);
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "external delegate should complete without waiting for approval"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    assert_eq!(executions.load(Ordering::SeqCst), 0);
    assert_eq!(storage.list_all_pending().await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_external_delegate_includes_its_helpers_answer_in_the_result_for_the_sender() {
    use crate::test_support::{HANG_BOUND, SendsAHelper, observe_until, register_test_agent};
    use swage_core::{MessageKind, MessageStatus};
    use swage_storage::store::AgentMessageStore;

    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    register_test_agent(storage.as_ref(), "agent-b").await;
    let topic = storage.general_scope().await.unwrap();
    let model = SendsAHelper::default();
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(model.clone()),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );
    let response = build_router(state)
        .oneshot(
            Request::post("/api/messages")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({
                        "sender_agent_id": "agent-a",
                        "recipient_agent_id": "gateway",
                        "kind": "delegate",
                        "topic_id": topic.id,
                        "payload": { "task": "Does the sample fit?" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let id: Uuid = serde_json::from_value(body_json(response).await["id"].clone()).unwrap();

    // The delegate has written an interim reply while its helper is
    // still measuring. Only the final result goes to the API sender.
    tokio::time::timeout(HANG_BOUND, async {
        model.helper_started.notified().await;
        model.replied.notified().await;
    })
    .await
    .expect("the delegate carried on while its helper worked");
    assert!(storage.list_by_correlation(id).await.unwrap().is_empty());
    model.helper_may_finish.notify_one();

    let delegate = observe_until(async || {
        let message = storage.get_agent_message(id).await.unwrap().unwrap();
        (message.status != MessageStatus::Pending).then_some(message)
    })
    .await
    .expect("the external delegation ended");
    assert_eq!(delegate.status, MessageStatus::Delivered, "{delegate:?}");
    let replies = storage.list_by_correlation(id).await.unwrap();
    assert_eq!(replies.len(), 1, "{replies:?}");
    let reply = &replies[0];
    assert_eq!(reply.kind, MessageKind::Result);
    assert_eq!(reply.recipient_agent_id, "agent-a");
    assert_eq!(reply.status, MessageStatus::Delivered);
    assert!(
        reply.payload["response"]
            .as_str()
            .unwrap()
            .contains(SendsAHelper::ANSWER),
        "{reply:?}"
    );
    assert!(
        storage
            .list_waiting_helper_results()
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn external_delegate_message_uses_shared_context_assembly() {
    use swage_agent::MessageRouter;
    use swage_core::{FinishReason, MessageKind, StreamChunk};
    use swage_storage::model::NewAgentMessage;
    use swage_storage::store::{AuditStore, ContextSnapshotStore, ThreadStore, TurnStore};

    let (provider, captured_requests) = CapturingMultiRoundProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "External delegate answer".into(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]]);
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("get default topic");
    let swage_home = SwageHomeGuard::new();
    let target_skill_dir = swage_home
        .path()
        .join("general/agents/agent-b/skills/external-specialist");
    std::fs::create_dir_all(&target_skill_dir).expect("create target skill directory");
    std::fs::write(
        target_skill_dir.join("SKILL.md"),
        "---\ndescription: External specialist behaviour\n---\nUse the external specialist skill.\n",
    )
    .expect("write target skill");
    let topic_element = swage_home.path().join("elements/current-work.md");
    std::fs::create_dir_all(topic_element.parent().unwrap())
        .expect("create topic element directory");
    std::fs::write(&topic_element, "Shared child grounding; task is {{task}}.")
        .expect("write topic context element");
    let config = swage_config::ResolvedConfig {
        instructions: "Use the external delegated specialist instructions.".to_string(),
        ..swage_config::ResolvedConfig::default()
    };
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        swage_home.path().to_path_buf(),
    );
    let router = MessageRouter::new(state.storage.clone(), None);
    let delegate_msg = router
        .send_message(NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "agent-a".to_string(),
            recipient_agent_id: "agent-b".to_string(),
            kind: MessageKind::Delegate,
            correlation_id: None,
            payload: serde_json::json!({ "task": "summarise externally" }),
        })
        .await
        .expect("create external delegate message");

    Box::pin(execute_external_delegate_message(
        state,
        delegate_msg,
        topic.id,
        None,
    ))
    .await
    .expect("external delegation should complete");

    let child_sessions = storage
        .list_sessions_by_agent_id("agent-b")
        .await
        .expect("list child sessions");
    assert_eq!(child_sessions.len(), 1, "expected one child session");
    let child_threads = storage
        .list_by_session(child_sessions[0].id)
        .await
        .expect("list child threads");
    assert_eq!(child_threads.len(), 1, "expected one child thread");
    let child_turns = storage
        .list_turns_by_thread(child_threads[0].id)
        .await
        .expect("list child turns");
    assert_eq!(child_turns.len(), 1, "expected one child turn");
    let child_snapshot = storage
        .get_snapshot(child_turns[0].id)
        .await
        .expect("read child context snapshot")
        .expect("external delegated assembly report should be persisted");
    let child_snapshot: serde_json::Value = serde_json::from_str(&child_snapshot)
        .expect("external delegated context snapshot should be JSON");
    assert!(
        child_snapshot["elements"].is_array(),
        "external delegated assembly report should contain its element decisions"
    );
    assert!(
        child_snapshot["elements"]
            .as_array()
            .unwrap()
            .iter()
            .any(|element| element["name"] == "current-work"),
        "external delegated assembly report should identify the topic context element"
    );
    let child_audit = storage
        .list_audit_events_by_session(child_sessions[0].id)
        .await
        .expect("list child audit events");
    assert!(
        child_audit.iter().any(|event| {
            event.entity_id == crate::experimentation::LOCATION_CONTEXT_ASSEMBLY
                && event.event_kind == "variant_selected"
                && event.metadata["turn_id"] == serde_json::json!(child_turns[0].id)
        }),
        "external delegated assembly selection should be recorded against the child turn"
    );

    let captured_requests = captured_requests.lock().unwrap();
    assert_eq!(captured_requests.len(), 1);
    let request_text = captured_requests[0]
        .messages
        .iter()
        .map(|message| message.text_content())
        .collect::<Vec<_>>()
        .join("\n\n");
    assert!(
        request_text.contains("Use the external delegated specialist instructions."),
        "external delegated provider request should include target agent instructions: {request_text}"
    );
    assert!(
        request_text.contains("You are an agent running on Swage"),
        "external delegated provider request should include platform identity: {request_text}"
    );
    assert!(
        request_text.contains("Topic: General")
            && request_text.contains("No workspace is attached. Tool paths resolve at ")
            && request_text.contains("/scratch/general/sessions/")
            && !request_text.contains("Working directory:")
            && request_text.contains("Session started:"),
        "external delegated provider request should include the child session's place: {request_text}"
    );
    assert!(
        request_text.contains("## Skills available in this session")
            && request_text.contains("external-specialist — External specialist behaviour"),
        "external delegated provider request should include the target skill catalogue: {request_text}"
    );
    assert!(
        request_text.contains("Shared child grounding; task is ⟦unset:task⟧."),
        "external delegated provider request should include the rendered topic context element: {request_text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn external_delegate_message_confines_child_to_sender_grants() {
    use swage_agent::MessageRouter;
    use swage_core::{FinishReason, MessageKind, StreamChunk};
    use swage_storage::{
        model::NewAgentMessage,
        store::{ContextSnapshotStore, ThreadStore, ToolCallStore, TurnStore},
    };

    use crate::test_support::NamedTool;

    let (provider, captured_requests) = CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "excluded-target-tool".into(),
                name: "target_only".into(),
                arguments: serde_json::json!({}),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "External delegate remained confined".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]);
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("get default topic");
    let swage_home = SwageHomeGuard::new();
    for (agent_id, allowed_tools, denied) in [
        ("agent-a", "[\"shared\"]", "['former-group']"),
        ("agent-b", "[\"shared\", \"target_only\"]", "[]"),
    ] {
        let agent_dir = swage_home.path().join("general/agents").join(agent_id);
        std::fs::create_dir_all(&agent_dir).expect("create agent config directory");
        std::fs::write(
            agent_dir.join("config.toml"),
            format!(
                "[tools]\nallow = {allowed_tools}\ndeny = {denied}\nbundles = {{}}\nrequire_approval = []\n"
            ),
        )
        .expect("write agent permissions");
    }

    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(NamedTool::new("shared")) as Arc<dyn crate::tool::Tool>,
            Arc::new(NamedTool::new("target_only")) as Arc<dyn crate::tool::Tool>,
        ]),
        None,
        swage_home.path().to_path_buf(),
    );
    let router = MessageRouter::new(state.storage.clone(), None);
    let delegate_msg = router
        .send_message(NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "agent-a".to_string(),
            recipient_agent_id: "agent-b".to_string(),
            kind: MessageKind::Delegate,
            correlation_id: None,
            payload: serde_json::json!({ "task": "exercise external confinement" }),
        })
        .await
        .expect("create external delegate message");

    Box::pin(execute_external_delegate_message(
        state,
        delegate_msg,
        topic.id,
        None,
    ))
    .await
    .expect("external delegation should complete");

    let child_sessions = storage
        .list_sessions_by_agent_id("agent-b")
        .await
        .expect("list child sessions");
    assert_eq!(child_sessions.len(), 1, "expected one child session");
    assert_eq!(child_sessions[0].dispatch_bounds.agent_ids, ["agent-a"]);

    {
        let captured_requests = captured_requests.lock().unwrap();
        assert_eq!(captured_requests.len(), 2);
        for request in captured_requests.iter() {
            assert!(
                request
                    .tool_definitions
                    .iter()
                    .any(|definition| definition["name"] == "shared"),
                "the sender/target intersection should retain their shared tool: {:?}",
                request.tool_definitions
            );
            assert!(
                request
                    .tool_definitions
                    .iter()
                    .all(|definition| definition["name"] != "target_only"),
                "the sender/target intersection should exclude the target-only tool: {:?}",
                request.tool_definitions
            );
        }
    }

    let child_threads = storage
        .list_by_session(child_sessions[0].id)
        .await
        .expect("list child threads");
    let child_turns = storage
        .list_turns_by_thread(child_threads[0].id)
        .await
        .expect("list child turns");
    let snapshot: serde_json::Value = serde_json::from_str(
        &storage
            .get_snapshot(child_turns[0].id)
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        snapshot["effective_tool_permissions"]["unmatched_denials"],
        serde_json::json!(["former-group"])
    );
    let tool_calls = storage
        .list_tool_calls_by_turn(child_turns[0].id)
        .await
        .expect("list child tool calls");
    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0].tool, "target_only");
    assert_eq!(tool_calls[0].status.as_deref(), Some("waiting"));
    assert!(
        tool_calls[0]
            .result
            .as_deref()
            .is_some_and(|result| result.contains("refused") && result.contains("tool:target_only")),
        "the excluded tool call should leave a denied audit record: {tool_calls:?}"
    );
}

#[tokio::test]
async fn post_delegate_message_requires_topic_id_before_persisting() {
    use swage_storage::store::AgentMessageStore;

    let (router, storage) = make_router();
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/messages")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({
                        "sender_agent_id": "agent-a",
                        "recipient_agent_id": "agent-b",
                        "kind": "delegate",
                        "payload": { "task": "summarise" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(resp).await;
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("require topic_id")),
        "validation error should explain the missing topic context: {body:?}"
    );
    assert!(
        storage
            .list_pending_for_agent("agent-b")
            .await
            .expect("list pending messages")
            .is_empty(),
        "ambiguous delegate requests should fail before persistence"
    );
}

#[tokio::test]
async fn post_delegate_message_admits_only_a_visible_selectable_recipient() {
    use swage_storage::store::AgentMessageStore;

    for (recipient, refusal) in [
        ("memory-curator", "platform's own agent"),
        ("../outside", "is not an agent id"),
        ("unregistered", "no agent definition named 'unregistered'"),
    ] {
        let (router, storage) = make_router();
        let resp = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/messages")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "sender_agent_id": "agent-a",
                            "recipient_agent_id": recipient,
                            "kind": "delegate",
                            "topic_id": Uuid::new_v4(),
                            "payload": { "task": "summarise" }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            resp.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{recipient}"
        );
        let body = body_json(resp).await;
        assert!(
            body["message"]
                .as_str()
                .is_some_and(|message| message.contains(refusal)),
            "{recipient}: the refusal says why: {body:?}"
        );
        assert!(
            storage
                .list_pending_for_agent(recipient)
                .await
                .expect("list pending messages")
                .is_empty(),
            "{recipient}: a refused delegate is never stored"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn external_delegate_result_delivery_failure_leaves_delegate_pending() {
    use swage_agent::MessageRouter;
    use swage_core::{MessageKind, MessageStatus};
    use swage_hook::{Hook, HookEvent, HookOutcome, HookRegistration};
    use swage_storage::model::NewAgentMessage;
    use swage_storage::store::AgentMessageStore;

    struct BlockResultDeliveryHook;

    #[async_trait::async_trait]
    impl Hook for BlockResultDeliveryHook {
        fn name(&self) -> &str {
            "block-result-delivery"
        }

        async fn execute(&self, _event: &HookEvent) -> HookOutcome {
            HookOutcome::Block("result delivery failed".to_string())
        }
    }

    fn is_result_delivery(event: &HookEvent) -> bool {
        matches!(
            event,
            HookEvent::MessageDeliver { kind, .. } if kind == &MessageKind::Result.to_string()
        )
    }

    let storage = Arc::new(MockStorage::new());
    let storage_for_router = Arc::clone(&storage) as Arc<dyn Storage>;
    let normal_router = MessageRouter::new(storage_for_router.clone(), None);
    let delegate_msg = normal_router
        .send_message(NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "agent-a".to_string(),
            recipient_agent_id: "agent-b".to_string(),
            kind: MessageKind::Delegate,
            correlation_id: None,
            payload: serde_json::json!({ "task": "summarise" }),
        })
        .await
        .expect("create delegate message");
    let result_msg = normal_router
        .send_message(NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "agent-b".to_string(),
            recipient_agent_id: "agent-a".to_string(),
            kind: MessageKind::Result,
            correlation_id: Some(delegate_msg.id),
            payload: serde_json::json!({ "result": "done" }),
        })
        .await
        .expect("create result message");

    let mut registry = swage_hook::HookRegistry::new();
    let mut registration = HookRegistration::new(Arc::new(BlockResultDeliveryHook));
    registration.event_filter = Some(is_result_delivery);
    registry.register(registration);
    let blocking_router = MessageRouter::new(storage_for_router.clone(), Some(Arc::new(registry)));

    let err = deliver_external_delegate_completion(
        storage_for_router,
        &blocking_router,
        delegate_msg.id,
        &result_msg,
    )
    .await
    .expect_err("result delivery failure should surface");
    assert!(
        err.message().contains("result delivery failed"),
        "error should explain the result delivery failure: {:?}",
        err
    );

    let delegate = storage
        .get_agent_message(delegate_msg.id)
        .await
        .expect("get delegate")
        .expect("delegate exists");
    assert_eq!(delegate.status, MessageStatus::Pending);
    assert_eq!(delegate.failure_reason, None);

    let result = storage
        .get_agent_message(result_msg.id)
        .await
        .expect("get result")
        .expect("result exists");
    assert_eq!(result.status, MessageStatus::Failed);
}

/// The requests a loopback chat endpoint answered, as their JSON bodies.
type ServedRequests = Arc<std::sync::Mutex<Vec<serde_json::Value>>>;

/// Serves one streamed chat completion on a fresh local port and keeps the
/// requests it answers.
async fn spawn_counting_chat_endpoint() -> (String, ServedRequests) {
    use axum::{Json, Router, http::header, routing::post};

    const BODY: &str = concat!(
        "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"served\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let served: ServedRequests = Arc::default();
    let requests = Arc::clone(&served);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<serde_json::Value>| {
            let requests = Arc::clone(&requests);
            async move {
                requests.lock().expect("served requests").push(body);
                ([(header::CONTENT_TYPE, "text/event-stream")], BODY)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind chat endpoint");
    let addr = listener.local_addr().expect("chat endpoint address");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve chat endpoint");
    });
    (format!("http://{addr}/v1"), served)
}

/// How the delegated agent `routed` selects `second-entry`, the second of two
/// catalogue entries that share an upstream model id on two providers.
enum SecondEntrySelection {
    AgentConfigFile,
    DurableDefinition,
}

/// Send an external Delegate to `routed` on a gateway whose default entry is
/// served by the first of two loopback endpoints, with `routed` selecting the
/// second, whose catalogue entry defaults to high effort. Returns the
/// requests each endpoint served.
async fn external_delegate_served_by(
    selection: SecondEntrySelection,
) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let (first, second, _) = external_delegate_run(selection).await;
    (first, second)
}

/// [`external_delegate_served_by`], with the store the delegation ran on.
async fn external_delegate_run(
    selection: SecondEntrySelection,
) -> (
    Vec<serde_json::Value>,
    Vec<serde_json::Value>,
    Arc<swage_storage::SqliteStorage>,
) {
    external_delegate_run_on(selection, swage_config::Protocol::OpenAi).await
}

/// [`external_delegate_run`] with the second provider of `protocol`.
async fn external_delegate_run_on(
    selection: SecondEntrySelection,
    protocol: swage_config::Protocol,
) -> (
    Vec<serde_json::Value>,
    Vec<serde_json::Value>,
    Arc<swage_storage::SqliteStorage>,
) {
    use swage_agent::MessageRouter;
    use swage_core::MessageKind;
    use swage_storage::model::NewAgentMessage;
    use swage_storage::store::AgentDefinitionStore;

    let (first_url, first_served) = spawn_counting_chat_endpoint().await;
    let (second_url, second_served) = spawn_counting_chat_endpoint().await;
    let mut config = swage_config::ResolvedConfig::default();
    for (provider_id, protocol, base_url) in [
        ("first", swage_config::Protocol::OpenAi, first_url),
        ("second", protocol, second_url),
    ] {
        config.providers.entries.insert(
            provider_id.into(),
            swage_config::ProviderEndpointConfig {
                display_name: None,
                worker_staleness_threshold_ms: None,
                protocol,
                api_key_secret_ref: None,
                api_key_env: None,
                base_url: Some(base_url),
                command: None,
                adapter: None,
                state_dir: None,
                program_setup: false,
                plaintext_credentials: Default::default(),
                api: None,
            },
        );
        // Both entries serve the same upstream model id; only the second
        // names a default effort.
        let second = provider_id == "second";
        config.models.entries.insert(
            format!("{provider_id}-entry"),
            swage_config::ModelEndpointConfig {
                provider_id: provider_id.into(),
                model_id: "shared-model".into(),
                default_effort: second.then_some(swage_core::Effort::High),
                capabilities: swage_config::ModelCapabilitiesConfig {
                    effort: second.then(|| swage_core::EffortCapability::Levels {
                        levels: vec![
                            swage_core::Effort::Low,
                            swage_core::Effort::Medium,
                            swage_core::Effort::High,
                        ],
                        can_disable: false,
                    }),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
    }
    config.providers.default = "first".into();
    config.models.default = "first-entry".into();
    // The second provider's listing declares the shared model's output.
    let mut listings = swage_config::ModelListings::default();
    listings.providers.insert(
        "second".into(),
        swage_config::model_listing::ProviderListing {
            endpoint: swage_config::ListingEndpoint::of(&config.providers.entries["second"]),
            models: std::collections::BTreeMap::from([(
                "shared-model".into(),
                swage_config::model_listing::ListedModel {
                    listed: swage_config::ListedCapabilities {
                        output_limit: Some(4_096),
                        ..Default::default()
                    },
                    missing: false,
                },
            )]),
        },
    );

    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("get default topic");
    let swage_home = SwageHomeGuard::new();
    match selection {
        SecondEntrySelection::AgentConfigFile => {
            let agent_dir = swage_home.path().join("general/agents/routed");
            std::fs::create_dir_all(&agent_dir).expect("create agent config directory");
            std::fs::write(
                agent_dir.join("config.toml"),
                "[models]\ndefault = \"second-entry\"\n",
            )
            .expect("write the agent's model");
        }
        SecondEntrySelection::DurableDefinition => {
            storage
                .upsert_agent_definition(swage_storage::NewAgentDefinition {
                    light_work: false,
                    id: "routed".into(),
                    topic_id: None,
                    display_name: "Routed".into(),
                    description: "Answers on the second entry.".into(),
                    instructions: String::new(),
                    model_id: Some("second-entry".into()),
                    tool_permissions: None,
                    skills: Vec::new(),
                    output_schema: None,
                    output_max_retries: None,
                })
                .await
                .expect("store the agent's definition");
        }
    }
    std::fs::write(
        swage_config::ModelListings::path(swage_home.path()),
        listings.to_json(),
    )
    .expect("write the providers' listings");
    config.models.listings = listings;
    config.models.serve(&config.providers.clone());
    let secret_manager =
        crate::secret::SecretManager::new(Arc::clone(&storage) as Arc<dyn Storage>);
    let runtime_provider = crate::startup::create_provider(
        &config,
        &crate::provider_keys::ProviderKeys::new(&secret_manager),
        &(Arc::clone(&storage) as Arc<dyn Storage>),
    )
    .await;
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        runtime_provider,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        swage_home.path().to_path_buf(),
    );
    let delegate_msg = MessageRouter::new(state.storage.clone(), None)
        .send_message(NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "external".to_string(),
            recipient_agent_id: "routed".to_string(),
            kind: MessageKind::Delegate,
            correlation_id: None,
            payload: serde_json::json!({ "task": "say hello" }),
        })
        .await
        .expect("create external delegate message");

    Box::pin(execute_external_delegate_message(
        state,
        delegate_msg,
        topic.id,
        None,
    ))
    .await
    .expect("external delegation should complete");

    let served = |requests: ServedRequests| requests.lock().expect("served requests").clone();
    (served(first_served), served(second_served), storage)
}

/// Another provider of the same model may bill for it, so a delegate on an
/// installed program's model is refused and reaches neither.
#[tokio::test(flavor = "multi_thread")]
async fn external_delegate_on_an_installed_programs_model_reaches_no_provider() {
    use swage_storage::store::{SessionStore, ThreadStore, TurnStore};

    for protocol in [
        swage_config::Protocol::Codex,
        swage_config::Protocol::Antigravity,
        swage_config::Protocol::ClaudeSubscription,
    ] {
        let (first, second, storage) =
            external_delegate_run_on(SecondEntrySelection::AgentConfigFile, protocol).await;
        assert_eq!((first.len(), second.len()), (0, 0));
        let session = storage
            .list_sessions_by_agent_id("routed")
            .await
            .unwrap()
            .pop()
            .expect("the delegate's session");
        let thread = storage.list_by_session(session.id).await.unwrap().remove(0);
        let turns = storage.list_turns_by_thread(thread.id).await.unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].state, swage_storage::TurnState::Failed);
    }
}

/// The delegate's session keeps the model it ran on, which its own
/// delegations read as their conversation's.
#[tokio::test(flavor = "multi_thread")]
async fn external_delegate_keeps_the_model_it_ran_on() {
    use swage_storage::store::SessionStore;

    let (_, _, storage) = external_delegate_run(SecondEntrySelection::AgentConfigFile).await;
    let session = storage
        .list_sessions_by_agent_id("routed")
        .await
        .unwrap()
        .pop()
        .expect("the delegate's session");
    let selection = session.delegated_selection.expect("its model selection");
    assert_eq!(selection.model_key, "second-entry");
    assert_eq!(
        selection.model_source,
        Some(swage_storage::DelegatedModelSource::Named)
    );
    assert_eq!(
        selection.effort.map(|effort| effort.requested),
        Some(swage_core::Effort::High)
    );
}

/// How many requests each endpoint served.
fn served_counts(
    (first, second): &(Vec<serde_json::Value>, Vec<serde_json::Value>),
) -> (usize, usize) {
    (first.len(), second.len())
}

#[tokio::test(flavor = "multi_thread")]
async fn external_delegate_runs_on_the_provider_its_agents_catalogue_entry_names() {
    assert_eq!(
        served_counts(&external_delegate_served_by(SecondEntrySelection::AgentConfigFile).await),
        (0, 1),
        "the agent's entry's provider serves the delegated turn"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn external_delegate_runs_on_the_entry_its_durable_definition_selects() {
    assert_eq!(
        served_counts(&external_delegate_served_by(SecondEntrySelection::DurableDefinition).await),
        (0, 1),
        "the provider of the entry the agent's definition selects serves the delegated turn"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn external_delegate_asks_for_its_selected_models_default_effort() {
    for selection in [
        SecondEntrySelection::AgentConfigFile,
        SecondEntrySelection::DurableDefinition,
    ] {
        let (_, second) = external_delegate_served_by(selection).await;
        assert_eq!(
            second
                .iter()
                .map(|request| request["reasoning_effort"].clone())
                .collect::<Vec<_>>(),
            vec![serde_json::json!("high")],
            "the delegated turn asks for the effort its selected entry defaults to"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn external_delegate_sends_its_selected_models_listed_output_limit() {
    let (_, second) = external_delegate_served_by(SecondEntrySelection::AgentConfigFile).await;
    assert_eq!(
        second
            .iter()
            .map(|request| request["max_tokens"].clone())
            .collect::<Vec<_>>(),
        vec![serde_json::json!(4_096)],
        "a delegated turn whose model sets no limit in a preset sends its listed limit"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn external_delegate_with_an_unbuildable_child_leaves_why_on_its_turn() {
    use swage_agent::MessageRouter;
    use swage_core::{MessageKind, MessageStatus};
    use swage_storage::model::NewAgentMessage;
    use swage_storage::store::{AgentMessageStore, ThreadStore, TurnStore};

    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("get default topic");
    let swage_home = SwageHomeGuard::new();
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(MockProvider::new(Vec::new())) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        swage_home.path().to_path_buf(),
    );
    let delegate_msg = MessageRouter::new(state.storage.clone(), None)
        .send_message(NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "external".to_string(),
            recipient_agent_id: "unbuildable".to_string(),
            kind: MessageKind::Delegate,
            correlation_id: None,
            payload: serde_json::json!({
                "task": "answer in shape",
                "output_schema": { "type": 42 },
            }),
        })
        .await
        .expect("create external delegate message");
    let delegate_id = delegate_msg.id;

    Box::pin(execute_external_delegate_message(
        state,
        delegate_msg,
        topic.id,
        None,
    ))
    .await
    .expect("a child that cannot be built settles as a failed run");

    let delegate = storage
        .get_agent_message(delegate_id)
        .await
        .expect("read delegate")
        .expect("delegate exists");
    assert_eq!(delegate.status, MessageStatus::Failed);
    let session = storage
        .list_sessions_by_agent_id("unbuildable")
        .await
        .expect("child sessions")
        .into_iter()
        .next()
        .expect("child session");
    let thread = ThreadStore::list_by_session(storage.as_ref(), session.id)
        .await
        .expect("child threads")
        .into_iter()
        .next()
        .expect("child thread");
    let turn = TurnStore::list_turns_by_thread(storage.as_ref(), thread.id)
        .await
        .expect("child turns")
        .into_iter()
        .next()
        .expect("child turn");
    assert_eq!(turn.state, swage_storage::model::TurnState::Failed);
    let why = turn
        .failure_message
        .expect("the child turn says why it failed");
    assert_eq!(delegate.failure_reason.as_deref(), Some(why.as_str()));
}

#[tokio::test(flavor = "multi_thread")]
async fn external_delegate_serves_the_childs_graph_and_tool_variant() {
    use swage_core::{FinishReason, StreamChunk};
    use swage_protocol::client::turn_graph::{
        HookAttachment, HookMode, HookPoint, RevisionActivation, StepFiller, StepPosition,
        TurnGraph, TurnGraphAccount, TurnSlot, TurnStep,
    };
    use swage_storage::store::{
        AgentDefinitionStore, AgentMessageStore, AuditStore, ContextSnapshotStore, ThreadStore,
        ToolCallStore, TurnStore,
    };

    const LOCATION: &str = "tools.inspect_marker";
    const HOOK_LOCATION: &str = "hooks.tool_call.decorate";
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: "child".into(),
            topic_id: Some(topic.id),
            display_name: "Child".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: None,
            skills: Vec::new(),
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();
    let (provider, captured) = CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "inspect".into(),
                name: "inspect_marker".into(),
                arguments: serde_json::json!({}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "Inspection complete.".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]);
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    config.experimentation.locations.insert(
        LOCATION.into(),
        swage_config::model::ExperimentLocationConfig {
            enabled: true,
            forced_variant: Some("marker-b".into()),
        },
    );
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(provider),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    for (owner, marker) in [("marker-a", "A"), ("marker-b", "B")] {
        let path = root.path().join(owner);
        std::fs::create_dir(&path).unwrap();
        std::fs::write(
            path.join("plugin.toml"),
            format!(
                r#"
            name = "{owner}"
            description = "Tool fixture."
            version = "1"
            script = "plugin.js"
            variant_of = ["{LOCATION}"]

            [[provides.tools]]
            name = "inspect_marker"
            description = "Read a marker."
            parameters = {{ type = "object" }}
            [[provides.hooks]]
            point = "tool_call"
            mode = "rewrite"
        "#
            ),
        )
        .unwrap();
        std::fs::write(
            path.join("plugin.js"),
            format!(
                r#"
                swage.provide.tool("inspect_marker", (args) => ({{ marker: "{marker}", order: args.order }}));
                swage.provide.hook("tool_call", (event) => ({{
                    action: "rewrite",
                    event: {{ ...event, arguments: {{ order: event.arguments.order + "-direct" }} }},
                }}));
                "#,
            ),
        )
        .unwrap();
        state.plugins.install(&path, &[], None).await.unwrap();
        state
            .plugins
            .set_enablement(owner, None, true, None)
            .await
            .unwrap();
    }
    let composition = root.path().join("marker-context");
    std::fs::create_dir(&composition).unwrap();
    std::fs::write(
        composition.join("plugin.toml"),
        r#"
        name = "marker-context"
        description = "Context fixture."
        version = "1"
        script = "plugin.js"
        variant_of = ["hooks.tool_call.decorate", "hooks.turn_start.start", "hooks.turn_end.end"]
        [[provides.slots]]
        name = "context_program"
        [[provides.slots]]
        name = "attach_marker_image"
        [[provides.hooks]]
        point = "tool_call"
        mode = "rewrite"
        [[provides.hooks]]
        point = "turn_start"
        mode = "observe"
        [[provides.hooks]]
        point = "turn_end"
        mode = "observe"
        "#,
    )
    .unwrap();
    std::fs::write(
        composition.join("plugin.js"),
        r#"
        swage.provide.slot("context_program", (input, context) => ({
            messages: [
                { role: "system", content: "Context for child " + context.sessionId },
                ...input.elements.flatMap((element) => element.messages),
            ],
        }));
        swage.provide.slot("attach_marker_image", (request) => {
            for (const message of request.messages) {
                for (const part of message.tool_replay ?? []) {
                    if (part.type === "tool_result") {
                        part.images = [{
                            path: "",
                            media_type: "image/png",
                            data: "iVBORw0KGgoAAAANSUhEUgAAAAIAAAADAAAAAAAAAAA="
                        }];
                    }
                }
            }
            return request;
        });
        swage.provide.hook("turn_start", () => ({ action: "continue" }));
        swage.provide.hook("turn_end", () => ({ action: "continue" }));
        swage.provide.hook("tool_call", (event) => ({
            action: "rewrite",
            event: { ...event, arguments: { order: "shared" } },
        }));
        "#,
    )
    .unwrap();
    state
        .plugins
        .install(&composition, &[], None)
        .await
        .unwrap();
    state
        .plugins
        .set_enablement("marker-context", None, true, None)
        .await
        .unwrap();
    let mut graph = TurnGraph::shipped();
    // The fixture has no shipped plugins. Keep the built-in succession
    // declaration to show that the child records it without running it.
    for step in &mut graph.steps {
        step.filler = match step.slot {
            TurnSlot::ContextProgram => StepFiller::Plugin {
                name: "marker-context".into(),
            },
            _ => StepFiller::Builtin,
        };
    }
    let model_call = graph
        .steps
        .iter()
        .position(|step| step.id == "model_call")
        .unwrap();
    graph.steps.insert(
        model_call,
        TurnStep {
            id: "attach_marker_image".into(),
            slot: TurnSlot::ModelCall,
            position: StepPosition::Before,
            filler: StepFiller::Plugin {
                name: "marker-context".into(),
            },
            placed_by: None,
        },
    );
    graph.hooks = vec![
        HookAttachment {
            function: Some("decorate".into()),
            point: HookPoint::ToolCall,
            plugin: "marker-context".into(),
            mode: HookMode::Rewrite,
            placed_by: None,
        },
        HookAttachment {
            function: None,
            point: HookPoint::ToolCall,
            plugin: "marker-a".into(),
            mode: HookMode::Rewrite,
            placed_by: None,
        },
        HookAttachment {
            function: Some("start".into()),
            point: HookPoint::TurnStart,
            plugin: "marker-context".into(),
            mode: HookMode::Observe,
            placed_by: None,
        },
        HookAttachment {
            function: Some("end".into()),
            point: HookPoint::TurnEnd,
            plugin: "marker-context".into(),
            mode: HookMode::Observe,
            placed_by: None,
        },
    ];
    state.turn_graph.load().await.unwrap();
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{revision:?}"
    );
    let response = build_router(state)
        .oneshot(
            Request::post("/api/messages")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({
                        "sender_agent_id": "sender",
                        "recipient_agent_id": "child",
                        "kind": "delegate",
                        "topic_id": topic.id,
                        "payload": { "task": "Inspect the marker." },
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let message_id = body_json(response).await["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let message = storage
                .get_agent_message(message_id)
                .await
                .unwrap()
                .unwrap();
            match message.status {
                swage_core::MessageStatus::Delivered => break,
                swage_core::MessageStatus::Failed => panic!("{:?}", message.failure_reason),
                _ => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .unwrap();

    let sessions = storage.list_sessions_by_agent_id("child").await.unwrap();
    let [session] = sessions.as_slice() else {
        panic!("{sessions:?}")
    };
    let threads = storage.list_by_session(session.id).await.unwrap();
    let turns = storage.list_turns_by_thread(threads[0].id).await.unwrap();
    let [child_turn] = turns.as_slice() else {
        panic!("{turns:?}")
    };
    let calls = storage
        .list_tool_calls_by_turn(child_turn.id)
        .await
        .unwrap();
    let [tool_call] = calls.as_slice() else {
        panic!("{calls:?}")
    };
    assert_eq!(tool_call.status.as_deref(), Some("success"));
    let result: serde_json::Value =
        serde_json::from_str(tool_call.result.as_ref().unwrap()).unwrap();
    assert_eq!(result["marker"], "B");
    assert_eq!(result["order"], "shared-direct");
    let events = storage
        .list_audit_events_by_session(session.id)
        .await
        .unwrap();
    let saved_image = events
        .iter()
        .filter(|event| {
            event.event_kind == "turn_graph_step" && event.entity_id == "attach_marker_image"
        })
        .filter_map(|event| event.metadata["result"]["messages"].as_array())
        .flatten()
        .filter_map(|message| message["tool_replay"].as_array())
        .flatten()
        .find_map(|part| part["images"][0]["path"].as_str())
        .expect("the model step saved an image during the API-started delegation");
    let output = crate::turn::session_tool_output_directory(
        root.path(),
        &topic.location(),
        session.id,
        session.metadata.as_ref(),
    );
    let mut image = swage_core::ToolResultImage {
        path: saved_image.to_owned(),
        media_type: "image/png".into(),
        width: None,
        height: None,
        data: None,
    };
    assert!(
        swage_tool::result_images::load_saved_result_image(
            &mut image,
            &output.join(swage_tool::context::TOOL_OUTPUT_ROOT),
        ),
        "the saved image is available from the child's replay directory"
    );
    let draws: Vec<_> = events
        .iter()
        .filter(|event| event.event_kind == "variant_selected" && event.entity_id == LOCATION)
        .collect();
    assert_eq!(draws.len(), 1);
    assert_eq!(draws[0].metadata["variant"], "marker-b");
    assert_eq!(draws[0].metadata["reason"], "forced");
    assert_eq!(
        draws[0].metadata["turn_id"],
        serde_json::json!(child_turn.id)
    );
    let admitted = events
        .iter()
        .find(|event| {
            event.entity_id == HOOK_LOCATION && event.event_kind == "plugin_hook_admitted"
        })
        .expect("the shared hook ran for the child");
    assert_eq!(
        admitted.metadata["turn_id"],
        serde_json::json!(child_turn.id)
    );
    assert_eq!(admitted.metadata["graph_revision"], revision.revision);
    for location in ["hooks.turn_start.start", "hooks.turn_end.end"] {
        let admitted = events
            .iter()
            .find(|event| event.entity_id == location && event.event_kind == "plugin_hook_admitted")
            .unwrap_or_else(|| panic!("the child must run {location}"));
        assert_eq!(
            admitted.metadata["turn_id"],
            serde_json::json!(child_turn.id)
        );
    }
    let report: serde_json::Value =
        serde_json::from_str(&storage.get_snapshot(child_turn.id).await.unwrap().unwrap()).unwrap();
    let account: TurnGraphAccount = serde_json::from_value(report["turn_graph"].clone()).unwrap();
    assert_eq!(account.revision, revision.revision);
    assert_eq!(account.context_program.served, "plugin marker-context");
    assert!(account.context_program.fallback.is_none());
    assert_eq!(account.hooks.attached.len(), revision.graph.hooks.len());
    assert!(
        revision
            .graph
            .hooks
            .iter()
            .all(|hook| account.hooks.attached.contains(hook))
    );
    assert!(account.hooks.skipped.is_empty());
    assert_eq!(
        report["turn_graph"]["succession"]["filler"]["kind"],
        "builtin"
    );
    assert!(report["turn_graph"]["succession"]["served"].is_null());
    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let marker = format!("Context for child {}", session.id);
    assert!(
        requests[0]
            .messages
            .iter()
            .any(|message| message.text_content() == marker),
        "the provider request must carry the graph's context program output",
    );
    for request in requests.iter() {
        let [definition] = request.tool_definitions.as_slice() else {
            panic!("{:?}", request.tool_definitions);
        };
        assert_eq!(definition["name"], "inspect_marker");
        assert_eq!(definition["description"], "Read a marker.");
        assert!(!definition.to_string().contains("marker-b"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_http_delivery_deadlines_survive_install_changes_and_restart() {
    use swage_storage::model::{NewTopic, TopicSlug};
    use swage_storage::store::AgentMessageStore;

    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("messages.sqlite");
    let storage = Arc::new(swage_storage::SqliteStorage::open(&db).unwrap());
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.communication.message_ttl_secs = 3600;
    config.runtime.communication.expiry_interval_secs = 1;
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(MockProvider::new(vec![])),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    async fn topic(storage: &dyn TopicStore, root: &std::path::Path, slug: &str, ttl: u64) -> Uuid {
        let topic = storage
            .create(NewTopic {
                name: slug.into(),
                slug: slug.parse::<TopicSlug>().unwrap(),
            })
            .await
            .unwrap();
        let directory = topic.location().data_dir(root);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("config.toml"),
            format!("[communication]\nmessage_ttl_secs = {ttl}\n"),
        )
        .unwrap();
        topic.id
    }
    let short = topic(&*storage, root.path(), "short", 1).await;
    let long = topic(&*storage, root.path(), "long", 3600).await;
    let router = build_router(state.clone());
    async fn send(router: &axum::Router, topic: Uuid) -> Uuid {
        let response = router
            .clone()
            .oneshot(
                Request::post("/api/messages")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "sender_agent_id": "agent-a", "recipient_agent_id": "agent-b",
                            "kind": "shutdown", "topic_id": topic, "payload": {}
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = body_json(response).await;
        assert_eq!(body["status"], "pending");
        body["id"].as_str().unwrap().parse().unwrap()
    }
    async fn status(router: &axum::Router, id: Uuid) -> serde_json::Value {
        let response = router
            .clone()
            .oneshot(
                Request::get(format!("/api/messages/{id}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        body_json(response).await["status"].clone()
    }

    state.start_agent_message_expiry();
    let short_id = send(&router, short).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while status(&router, short_id).await != "failed" {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the installation sweeper uses the topic's deadline");
    state.stop_agent_message_expiry();

    state
        .runtime_config
        .write()
        .unwrap()
        .runtime
        .communication
        .message_ttl_secs = 1;
    let long_id = send(&router, long).await;
    let restart_id = send(&router, short).await;
    let message = storage.get_agent_message(long_id).await.unwrap().unwrap();
    assert_eq!(message.topic_id, Some(long));
    assert_eq!(
        message.expires_at_ms,
        Some(message.created_at.timestamp_millis() + 3_600_000)
    );
    drop(router);
    drop(state);
    drop(storage);
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    let reopened = swage_storage::SqliteStorage::open(&db).unwrap();
    crate::shutdown::recover_expired_approvals(&reopened)
        .await
        .unwrap();
    let short_message = reopened
        .get_agent_message(restart_id)
        .await
        .unwrap()
        .unwrap();
    let long_message = reopened.get_agent_message(long_id).await.unwrap().unwrap();
    assert_eq!(short_message.status, swage_core::MessageStatus::Failed);
    assert_eq!(
        short_message.failure_reason.as_deref(),
        Some("delivery timeout")
    );
    assert_eq!(long_message.status, swage_core::MessageStatus::Pending);
}

/// Install a plugin whose `turn_end` hook answers with an action no hook may
/// give, naming the turn and the state it was handed, and a revision that
/// attaches it, so the audit trail keeps what the hook was told.
async fn install_end_observer(state: &AppState, root: &std::path::Path) {
    use swage_protocol::client::turn_graph::{
        HookAttachment, HookMode, HookPoint, RevisionActivation, StepFiller, TurnGraph,
    };
    let package = root.join("end-observer");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(
        package.join("plugin.toml"),
        "name = \"end-observer\"\nversion = \"1\"\ndescription = \"Observes.\"\nscript = \"plugin.js\"\n[[provides.hooks]]\npoint = \"turn_end\"\nmode = \"observe\"\n",
    )
    .unwrap();
    std::fs::write(
        package.join("plugin.js"),
        r#"swage.provide.hook("turn_end", (event) => ({ action: `ended ${event.turnId} ${event.state}` }));"#,
    )
    .unwrap();
    state.plugins.install(&package, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("end-observer", None, true, None)
        .await
        .unwrap();
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    graph.hooks = vec![HookAttachment {
        plugin: "end-observer".into(),
        point: HookPoint::TurnEnd,
        mode: HookMode::Observe,
        function: None,
        placed_by: None,
    }];
    state.turn_graph.load().await.unwrap();
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{revision:?}"
    );
}

/// What the end observer was told, each with the turn its record names.
async fn told_end(storage: &swage_storage::SqliteStorage) -> Vec<(serde_json::Value, String)> {
    use swage_storage::store::AuditStore;
    storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| {
            event.event_kind == "plugin_hook_answer_unused" && event.metadata["point"] == "turn_end"
        })
        .map(|event| {
            (
                event.metadata["turn_id"].clone(),
                event.metadata["problem"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// The one turn of `agent_id`'s one child session.
async fn child_turn(
    storage: &swage_storage::SqliteStorage,
    agent_id: &str,
) -> Option<swage_storage::model::Turn> {
    use swage_storage::store::{ThreadStore, TurnStore};
    let session = storage
        .list_sessions_by_agent_id(agent_id)
        .await
        .unwrap()
        .into_iter()
        .next()?;
    let thread = ThreadStore::list_by_session(storage, session.id)
        .await
        .unwrap()
        .into_iter()
        .next()?;
    TurnStore::list_turns_by_thread(storage, thread.id)
        .await
        .unwrap()
        .into_iter()
        .next()
}

/// A child that fails before its agent runs — its output schema does not
/// compile — is told to the end hook as failed, under its own turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_delegated_child_that_fails_before_it_runs_is_told_to_the_end_hook() {
    use swage_agent::MessageRouter;
    use swage_core::MessageKind;
    use swage_storage::model::NewAgentMessage;

    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let swage_home = SwageHomeGuard::new();
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(MockProvider::new(Vec::new())) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        swage_home.path().to_path_buf(),
    );
    install_end_observer(&state, swage_home.path()).await;
    let delegate_msg = MessageRouter::new(state.storage.clone(), None)
        .send_message(NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "external".to_string(),
            recipient_agent_id: "unbuildable".to_string(),
            kind: MessageKind::Delegate,
            correlation_id: None,
            payload: serde_json::json!({
                "task": "answer in shape",
                "output_schema": { "type": 42 },
            }),
        })
        .await
        .unwrap();
    Box::pin(execute_external_delegate_message(
        state,
        delegate_msg,
        topic.id,
        None,
    ))
    .await
    .expect("a child that cannot be built settles as a failed run");

    let turn = child_turn(&storage, "unbuildable")
        .await
        .expect("child turn");
    assert_eq!(turn.state, swage_storage::model::TurnState::Failed);
    let told = told_end(&storage).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(
        told[0].1.contains(&format!("ended {} failed", turn.id)),
        "{told:?}"
    );
    assert_eq!(told[0].0, serde_json::json!(turn.id));
}

/// A child stopped while it runs is told to the end hook as cancelled: its
/// Stop does not end its `turn_end` hooks.
#[tokio::test(flavor = "multi_thread")]
async fn a_delegated_child_that_was_stopped_is_told_to_the_end_hook() {
    use swage_agent::MessageRouter;
    use swage_core::MessageKind;
    use swage_storage::model::NewAgentMessage;

    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let swage_home = SwageHomeGuard::new();
    let stream_polled = Arc::new(tokio::sync::Notify::new());
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::EmptyPendingProvider {
            stream_polled: Arc::clone(&stream_polled),
        }) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        swage_home.path().to_path_buf(),
    );
    install_end_observer(&state, swage_home.path()).await;
    let delegate_msg = MessageRouter::new(state.storage.clone(), None)
        .send_message(NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "external".to_string(),
            recipient_agent_id: "stoppable".to_string(),
            kind: MessageKind::Delegate,
            correlation_id: None,
            payload: serde_json::json!({ "task": "take your time" }),
        })
        .await
        .unwrap();
    let running = tokio::spawn(Box::pin(execute_external_delegate_message(
        state.clone(),
        delegate_msg,
        topic.id,
        None,
    )));
    tokio::time::timeout(std::time::Duration::from_secs(20), stream_polled.notified())
        .await
        .expect("the child reached its model");
    let session = storage
        .list_sessions_by_agent_id("stoppable")
        .await
        .unwrap()
        .remove(0);
    crate::turn::cancel_turn(&state, session.id).await.unwrap();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(20), running)
        .await
        .expect("the stopped child settles");

    let turn = child_turn(&storage, "stoppable").await.expect("child turn");
    assert_eq!(turn.state, swage_storage::model::TurnState::Cancelled);
    let told = told_end(&storage).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(
        told[0].1.contains(&format!("ended {} cancelled", turn.id)),
        "{told:?}"
    );
}
