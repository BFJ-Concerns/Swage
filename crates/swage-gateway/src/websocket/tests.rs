use std::sync::Arc;

use swage_provider::LlmProvider;
use swage_storage::model::Session;

use super::*;
use crate::test_support::{HANG_BOUND, MockProvider, MockStorage};

// -----------------------------------------------------------------------
// Event serialisation / deserialisation round-trips
// -----------------------------------------------------------------------

#[test]
fn client_event_send_message_deserialises() {
    let json = r#"{"type": "send_message", "content": "hello"}"#;
    let event: ClientEvent = serde_json::from_str(json).unwrap();
    assert!(matches!(event, ClientEvent::SendMessage { content, .. } if content == "hello"));
}

#[test]
fn server_event_token_serialises() {
    let event = ServerEvent::Token {
        content: "hi".to_string(),
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "token");
    assert_eq!(json["content"], "hi");
}

#[test]
fn server_event_turn_complete_serialises() {
    let id = Uuid::new_v4();
    let event = ServerEvent::TurnComplete {
        incomplete_reason: None,
        turn_id: id,
        input_tokens: None,
        output_tokens: None,
        cost_microcents: None,
        structured_output: None,
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "turn_complete");
    assert_eq!(json["turn_id"], id.to_string());
    // Optional fields should be absent when None.
    assert!(json.get("input_tokens").is_none());
    assert!(json.get("output_tokens").is_none());
    assert!(json.get("cost_microcents").is_none());
    assert!(json.get("structured_output").is_none());
}

#[test]
fn server_event_turn_complete_with_usage_serialises() {
    let id = Uuid::new_v4();
    let event = ServerEvent::TurnComplete {
        incomplete_reason: None,
        turn_id: id,
        input_tokens: Some(100),
        output_tokens: Some(50),
        cost_microcents: Some(1500),
        structured_output: None,
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "turn_complete");
    assert_eq!(json["turn_id"], id.to_string());
    assert_eq!(json["input_tokens"], 100);
    assert_eq!(json["output_tokens"], 50);
    assert_eq!(json["cost_microcents"], 1500);
}

#[test]
fn server_event_error_serialises() {
    let event = ServerEvent::Error {
        code: "provider_error".to_string(),
        message: "overloaded".to_string(),
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "error");
    assert_eq!(json["code"], "provider_error");
    assert_eq!(json["message"], "overloaded");
}

#[test]
fn server_event_cancelled_serialises() {
    let event = ServerEvent::Cancelled {
        turn_id: Uuid::new_v4(),
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "cancelled");
}

#[test]
fn server_event_tool_start_serialises() {
    let event = ServerEvent::ToolStart {
        call_id: "toolu_01abc".to_string(),
        tool: "shell".to_string(),
        arguments: serde_json::json!({"command": "ls -la"}),
        parent_call_id: None,
        summary: None,
        began_ms_ago: None,
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "tool_start");
    assert_eq!(json["call_id"], "toolu_01abc");
    assert_eq!(json["tool"], "shell");
    assert_eq!(json["arguments"]["command"], "ls -la");
}

#[test]
fn server_event_tool_start_omits_parent_call_id_when_none() {
    let event = ServerEvent::ToolStart {
        call_id: "toolu_native".to_string(),
        tool: "shell".to_string(),
        arguments: serde_json::json!({}),
        parent_call_id: None,
        summary: None,
        began_ms_ago: None,
    };
    let json = serde_json::to_value(&event).unwrap();
    // parent_call_id must be absent entirely, not serialised as null,
    // so existing clients that don't handle nesting remain unaffected.
    assert!(
        !json.as_object().unwrap().contains_key("parent_call_id"),
        "parent_call_id should be absent when None, got: {json}"
    );
}

#[test]
fn server_event_tool_start_includes_parent_call_id_when_some() {
    let event = ServerEvent::ToolStart {
        call_id: "sub_01".to_string(),
        tool: "shell".to_string(),
        arguments: serde_json::json!({}),
        parent_call_id: Some("py_call_01".to_string()),
        summary: None,
        began_ms_ago: None,
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["parent_call_id"], "py_call_01");
}

#[test]
fn server_event_tool_end_serialises() {
    let event = ServerEvent::ToolEnd {
        admitted_as: None,
        execution: None,
        call_id: "toolu_01abc".to_string(),
        tool: "shell".to_string(),
        result: serde_json::json!("file1\nfile2\nfile3"),
        status: "success".to_string(),
        duration_ms: 142,
        truncated: false,
        total_bytes: Some(25),
        parent_call_id: None,
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "tool_end");
    assert_eq!(json["call_id"], "toolu_01abc");
    assert_eq!(json["tool"], "shell");
    assert_eq!(json["result"], "file1\nfile2\nfile3");
    assert_eq!(json["status"], "success");
    assert_eq!(json["duration_ms"], 142);
    assert_eq!(json["truncated"], false);
    assert_eq!(json["total_bytes"], 25);
}

#[test]
fn server_event_tool_end_omits_parent_call_id_when_none() {
    let event = ServerEvent::ToolEnd {
        admitted_as: None,
        execution: None,
        call_id: "toolu_native".to_string(),
        tool: "shell".to_string(),
        result: serde_json::json!("ok"),
        status: "success".to_string(),
        duration_ms: 10,
        truncated: false,
        total_bytes: None,
        parent_call_id: None,
    };
    let json = serde_json::to_value(&event).unwrap();
    assert!(
        !json.as_object().unwrap().contains_key("parent_call_id"),
        "parent_call_id should be absent when None"
    );
}

#[test]
fn server_event_tool_end_includes_parent_call_id_when_some() {
    let event = ServerEvent::ToolEnd {
        admitted_as: None,
        execution: None,
        call_id: "sub_01".to_string(),
        tool: "shell".to_string(),
        result: serde_json::json!("output"),
        status: "success".to_string(),
        duration_ms: 5,
        truncated: false,
        total_bytes: None,
        parent_call_id: Some("py_call_01".to_string()),
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["parent_call_id"], "py_call_01");
}

#[test]
fn server_event_tool_end_serialises_without_total_bytes() {
    let event = ServerEvent::ToolEnd {
        admitted_as: None,
        execution: None,
        call_id: "toolu_02".to_string(),
        tool: "file_read".to_string(),
        result: serde_json::json!({"content": "hello"}),
        status: "success".to_string(),
        duration_ms: 5,
        truncated: false,
        total_bytes: None,
        parent_call_id: None,
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "tool_end");
    assert!(json["total_bytes"].is_null());
    // Structured result (object) serialises correctly.
    assert_eq!(json["result"]["content"], "hello");
}

#[test]
fn server_event_tool_end_truncated() {
    let event = ServerEvent::ToolEnd {
        admitted_as: None,
        execution: None,
        call_id: "toolu_03".to_string(),
        tool: "shell".to_string(),
        result: serde_json::json!("partial output..."),
        status: "success".to_string(),
        duration_ms: 30_000,
        truncated: true,
        total_bytes: Some(1_048_576),
        parent_call_id: None,
    };
    let json = serde_json::to_value(&event).unwrap();
    assert!(json["truncated"].as_bool().unwrap());
    assert_eq!(json["total_bytes"], 1_048_576);
}

// -----------------------------------------------------------------------
// Observability event serialisation / deserialisation (ogpt)
// -----------------------------------------------------------------------

#[test]
fn client_event_subscribe_deserialises() {
    let json = r#"{"type": "subscribe", "channels": ["context", "tools"]}"#;
    let event: ClientEvent = serde_json::from_str(json).unwrap();
    match event {
        ClientEvent::Subscribe { channels } => {
            assert_eq!(channels, vec!["context", "tools"]);
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn client_event_subscribe_empty_channels_deserialises() {
    let json = r#"{"type": "subscribe", "channels": []}"#;
    let event: ClientEvent = serde_json::from_str(json).unwrap();
    assert!(matches!(event, ClientEvent::Subscribe { channels } if channels.is_empty()));
}

#[test]
fn client_event_unsubscribe_deserialises() {
    let json = r#"{"type": "unsubscribe", "channels": ["tools"]}"#;
    let event: ClientEvent = serde_json::from_str(json).unwrap();
    match event {
        ClientEvent::Unsubscribe { channels } => {
            assert_eq!(channels, vec!["tools"]);
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn server_event_context_assembled_serialises() {
    let turn_id = Uuid::new_v4();
    let report = swage_protocol::client::context::AssemblyReport {
        total_tokens: 512,
        ..Default::default()
    };
    let event = ServerEvent::ContextAssembled { turn_id, report };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "context_assembled");
    assert_eq!(json["turn_id"], turn_id.to_string());
    assert_eq!(json["report"]["assembly_name"], "default");
    assert_eq!(json["report"]["total_tokens"], 512);
}

#[test]
fn server_event_context_assembled_round_trips() {
    let turn_id = Uuid::new_v4();
    let report = swage_protocol::client::context::AssemblyReport {
        assembly_name: "custom".into(),
        errors: vec![swage_protocol::client::context::AssemblyError {
            assembly_name: "custom".into(),
            error_kind: "timeout".into(),
            message: "timed out".into(),
            fallback_used: "default".into(),
        }],
        ..Default::default()
    };
    let event = ServerEvent::ContextAssembled { turn_id, report };
    let serialised = serde_json::to_string(&event).unwrap();
    // Verify type tag is present in the raw JSON string.
    assert!(
        serialised.contains(r#""type":"context_assembled""#),
        "expected context_assembled type tag, got: {serialised}",
    );
}

#[test]
fn server_event_shutdown_serialises() {
    let event = ServerEvent::Shutdown {
        reason: "idle timeout".to_string(),
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "shutdown");
    assert_eq!(json["reason"], "idle timeout");
}

#[test]
fn server_event_shutdown_round_trips() {
    let event = ServerEvent::Shutdown {
        reason: "admin request".to_string(),
    };
    let serialised = serde_json::to_string(&event).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&serialised).unwrap();
    assert_eq!(parsed["type"], "shutdown");
    assert_eq!(parsed["reason"], "admin request");
}

// -----------------------------------------------------------------------
// Skill event serialisation / deserialisation
// -----------------------------------------------------------------------

#[test]
fn client_event_activate_skill_deserialises() {
    let json = r#"{"type": "activate_skill", "name": "code-review"}"#;
    let event: ClientEvent = serde_json::from_str(json).unwrap();
    assert!(matches!(event, ClientEvent::ActivateSkill { name } if name == "code-review"));
}

#[test]
fn client_event_deactivate_skill_deserialises() {
    let json = r#"{"type": "deactivate_skill", "name": "code-review"}"#;
    let event: ClientEvent = serde_json::from_str(json).unwrap();
    assert!(matches!(event, ClientEvent::DeactivateSkill { name } if name == "code-review"));
}

#[test]
fn server_event_skill_activated_serialises() {
    let event = ServerEvent::SkillActivated {
        name: "code-review".to_string(),
        display_name: "Code Review".to_string(),
        description: "Reviews code for quality issues".to_string(),
        token_count: 512,
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "skill_activated");
    assert_eq!(json["name"], "code-review");
    assert_eq!(json["display_name"], "Code Review");
    assert_eq!(json["description"], "Reviews code for quality issues");
    assert_eq!(json["token_count"], 512);
}

#[test]
fn server_event_skill_already_active_serialises() {
    let event = ServerEvent::SkillAlreadyActive {
        name: "code-review".to_string(),
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "skill_already_active");
    assert_eq!(json["name"], "code-review");
}

#[test]
fn server_event_skill_deactivated_serialises() {
    let event = ServerEvent::SkillDeactivated {
        name: "code-review".to_string(),
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "skill_deactivated");
    assert_eq!(json["name"], "code-review");
}

// -----------------------------------------------------------------------
// Skill dispatch tests
// -----------------------------------------------------------------------

#[tokio::test]
async fn activate_skill_with_missing_session_surfaces_discovery_error() {
    let state = make_empty_state();
    let session_id = Uuid::new_v4();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ServerEvent>();
    let sub = Arc::new(Mutex::new(crate::subscription::SubscriptionState::new(
        false,
    )));

    let json = r#"{"type":"activate_skill","name":"ghost-skill"}"#;
    dispatch_client_message(json, &state, session_id, tx, sub).await;

    let event = rx.recv().await.expect("should receive an event");
    match event {
        ServerEvent::Error { code, message } => {
            assert_eq!(code, error_codes::REQUEST_FAILED);
            assert!(message.contains("skill discovery failed"));
            assert!(message.contains("session"));
        }
        other => panic!("expected Error event, got: {other:?}"),
    }
}

#[tokio::test]
async fn slash_command_with_missing_session_surfaces_discovery_error() {
    let state = make_empty_state();
    let session_id = Uuid::new_v4();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ServerEvent>();
    let sub = Arc::new(Mutex::new(crate::subscription::SubscriptionState::new(
        false,
    )));

    let json = r#"{"type":"send_message","content":"/code-review"}"#;
    dispatch_client_message(json, &state, session_id, tx, sub).await;

    let event = rx.recv().await.expect("should receive an event");
    match event {
        ServerEvent::MessageRefused { code, message, .. } => {
            assert_eq!(code, error_codes::INTERNAL_ERROR);
            assert!(message.contains("skill discovery failed"));
            assert!(message.contains("session"));
        }
        other => panic!("expected the send refused, got: {other:?}"),
    }
}

async fn sqlite_session(root: &std::path::Path) -> (AppState, Uuid) {
    use swage_storage::store::{SessionStore, Storage, TopicStore};
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let session_id = session.id;
    let state = AppState::new_with_config_root(
        storage.clone() as Arc<dyn Storage>,
        storage as Arc<dyn TopicStore>,
        Arc::new(MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.to_path_buf(),
    );
    (state, session_id)
}

#[tokio::test(flavor = "multi_thread")]
async fn inline_skills_load_once_in_message_order_and_preserve_the_request() {
    let root = tempfile::tempdir().unwrap();
    let (state, session) = sqlite_session(root.path()).await;
    state.skill_switches.switch_unrecorded(&[("email", true)]);
    let request = "Use /unknown and /research, then /email. Repeat /research";
    let names = message_skill_names(&state, session, request).await.unwrap();
    assert_eq!(names, ["research", "email"]);
    assert!(
        state
            .storage
            .list_active_skills(session)
            .await
            .unwrap()
            .is_empty(),
        "naming a skill activates nothing until the message's turn"
    );
    let events = activate_named_skills(&state, session, &names)
        .await
        .unwrap();
    assert!(matches!(&events[..], [
        ServerEvent::SkillActivated { name: first, .. },
        ServerEvent::SkillActivated { name: second, .. },
    ] if first == "research" && second == "email"));
    let opening = "/research\n/email\n\n    /notes example";
    assert_eq!(
        message_skill_names(&state, session, opening).await.unwrap(),
        ["research", "email"]
    );
}

/// ActivateSkill for an unknown skill name sends a skill_not_found error event.
///
/// The mock storage has no skill root on disk, so discover_available returns
/// an empty set, causing SkillManager::activate to return NotFound.
#[tokio::test(flavor = "current_thread")]
async fn activate_skill_event_for_unknown_skill_sends_not_found_error() {
    let (state, session_id) = make_state_with_session().await;
    let _skill_root = crate::skill::TestSkillRootGuard::empty(session_id);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ServerEvent>();
    let sub = Arc::new(Mutex::new(crate::subscription::SubscriptionState::new(
        false,
    )));

    let json = r#"{"type":"activate_skill","name":"ghost-skill"}"#;
    dispatch_client_message(json, &state, session_id, tx, sub).await;

    let event = rx.recv().await.expect("should receive an event");
    match event {
        ServerEvent::Error { code, .. } => {
            assert_eq!(
                code, "skill_not_found",
                "expected skill_not_found error code"
            );
        }
        other => panic!("expected Error event, got: {other:?}"),
    }
}

/// DeactivateSkill for a skill not in available (and not in storage) sends SkillDeactivated.
///
/// Since the skill is not in the available set there's no agent-level check,
/// and storage.deactivate_skill is a no-op that returns Ok(false) → success.
#[tokio::test(flavor = "current_thread")]
async fn deactivate_skill_event_sends_skill_deactivated() {
    let (state, session_id) = make_state_with_session().await;
    let _skill_root = crate::skill::TestSkillRootGuard::empty(session_id);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ServerEvent>();
    let sub = Arc::new(Mutex::new(crate::subscription::SubscriptionState::new(
        false,
    )));

    let json = r#"{"type":"deactivate_skill","name":"code-review"}"#;
    dispatch_client_message(json, &state, session_id, tx, sub).await;

    let event = rx.recv().await.expect("should receive an event");
    assert!(
        matches!(event, ServerEvent::SkillDeactivated { name } if name == "code-review"),
        "expected SkillDeactivated event",
    );
}

/// A plain (non-slash) SendMessage still dispatches normally — no skill events.
#[tokio::test]
async fn plain_send_message_does_not_emit_skill_event() {
    let (state, session_id) = crate::test_support::make_state_with_session(vec![]).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ServerEvent>();
    state.listen_to_session(session_id, tx.clone()).await;
    let sub = Arc::new(Mutex::new(crate::subscription::SubscriptionState::new(
        false,
    )));

    let json = r#"{"type":"send_message","content":"hello world"}"#;
    dispatch_client_message(json, &state, session_id, tx, sub).await;

    tokio::time::timeout(HANG_BOUND, async {
        while let Some(event) = rx.recv().await {
            match event {
                ServerEvent::SkillActivated { .. } | ServerEvent::SkillAlreadyActive { .. } => {
                    panic!("unexpected skill event for plain message: {event:?}");
                }
                ServerEvent::TurnStarted { .. } => return,
                _ => {}
            }
        }
        panic!("the connection ended before the plain message started a turn");
    })
    .await
    .expect("the plain message starts a turn");
}

// -----------------------------------------------------------------------
// Precondition tests (tested directly to avoid WebSocket upgrade ceremony)
//
// axum's WebSocketUpgrade extractor validates the actual TCP connection
// in integration scenarios; for unit testing the precondition logic we
// call check_upgrade_preconditions directly instead.
// -----------------------------------------------------------------------

/// Build an AppState with no sessions.
fn make_empty_state() -> AppState {
    let storage = Arc::new(MockStorage::new());
    let storage_arc: Arc<dyn swage_storage::store::Storage> =
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>;
    let topic_store: Arc<dyn swage_storage::store::TopicStore> =
        storage as Arc<dyn swage_storage::store::TopicStore>;
    AppState::for_test(
        storage_arc,
        topic_store,
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    )
}

/// Build an AppState with a pre-inserted session.
async fn make_state_with_session() -> (AppState, Uuid) {
    let (state, session_id, _) = make_state_with_session_and_storage().await;
    (state, session_id)
}

async fn make_state_with_session_and_storage() -> (AppState, Uuid, Arc<MockStorage>) {
    use swage_storage::store::TopicStore;

    let storage = Arc::new(MockStorage::new());
    let session_id = Uuid::new_v4();

    let topic = storage.general_scope().await.expect("create default topic");

    storage.db.lock().await.sessions.insert(
        session_id,
        Session {
            id: session_id,
            ..swage_storage::fixtures::session(topic.id)
        },
    );

    let storage_arc: Arc<dyn swage_storage::store::Storage> =
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>;
    let topic_store: Arc<dyn swage_storage::store::TopicStore> =
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>;
    let state = AppState::for_test(
        storage_arc,
        topic_store,
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    (state, session_id, storage)
}

#[tokio::test]
async fn preconditions_reject_non_existent_conversation() {
    let state = make_empty_state();
    let missing_id = Uuid::new_v4();

    let response = check_upgrade_preconditions(&state, missing_id)
        .await
        .expect("should return Some rejection");

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn preconditions_pass_for_valid_unconnected_session() {
    let (state, session_id) = make_state_with_session().await;

    let result = check_upgrade_preconditions(&state, session_id).await;
    assert!(result.is_none(), "valid session should pass preconditions");
}

// -----------------------------------------------------------------------
// Schema validation events
// -----------------------------------------------------------------------

#[test]
fn schema_validation_error_serialises() {
    let err = SchemaValidationError {
        path: "/properties/name".to_string(),
        message: "required property missing".to_string(),
    };
    let json = serde_json::to_value(&err).unwrap();
    assert_eq!(json["path"], "/properties/name");
    assert_eq!(json["message"], "required property missing");
}

#[test]
fn turn_complete_with_structured_output_serialises() {
    let id = Uuid::new_v4();
    let event = ServerEvent::TurnComplete {
        incomplete_reason: None,
        turn_id: id,
        input_tokens: None,
        output_tokens: None,
        cost_microcents: None,
        structured_output: Some(serde_json::json!({"x": 1})),
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "turn_complete");
    assert_eq!(json["structured_output"]["x"], 1);
}

#[test]
fn message_appended_serialises_the_recorded_view() {
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let event = ServerEvent::MessageAppended {
        session_id,
        message: swage_protocol::client::conversation::MessageView {
            steer_turn_id: None,
            workflow_run_id: None,
            id: message_id,
            position: 0,
            client_id: None,
            thread_id: Uuid::new_v4(),
            turn_id: None,
            role: "user".into(),
            origin: swage_storage::MessageOrigin::Schedule,
            content: "Summarise the inbox".into(),
            submitted_content: None,
            steering_sent_to: None,
            attachments: Vec::new(),
            timestamp: chrono::Utc::now(),
            turn_state: None,
            parts: vec![swage_protocol::client::conversation::MessagePart::Text {
                text: "Summarise the inbox".into(),
            }],
            failure_message: None,
            provider_failure: None,
            refused_because: None,
            step_failure_notices: Vec::new(),
        },
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "message_appended");
    assert_eq!(json["session_id"], session_id.to_string());
    assert_eq!(json["message"]["id"], message_id.to_string());
    assert_eq!(json["message"]["origin"], "schedule");
    assert_eq!(json["message"]["role"], "user");
}

#[test]
fn a_recorded_message_reaches_only_its_own_conversation() {
    let mine = Uuid::new_v4();
    let event = ServerEvent::MessageAppended {
        session_id: mine,
        message: swage_protocol::client::conversation::MessageView {
            steer_turn_id: None,
            workflow_run_id: None,
            id: Uuid::new_v4(),
            position: 0,
            client_id: None,
            thread_id: Uuid::new_v4(),
            turn_id: None,
            role: "user".into(),
            origin: swage_storage::MessageOrigin::Platform,
            content: "Memory updated".into(),
            submitted_content: None,
            steering_sent_to: None,
            attachments: Vec::new(),
            timestamp: chrono::Utc::now(),
            turn_state: None,
            parts: vec![swage_protocol::client::conversation::MessagePart::Text {
                text: "Memory updated".into(),
            }],
            failure_message: None,
            provider_failure: None,
            refused_because: None,
            step_failure_notices: Vec::new(),
        },
    };
    assert!(super::connection::broadcast_event_matches_session(
        mine, &event
    ));
    assert!(!super::connection::broadcast_event_matches_session(
        Uuid::new_v4(),
        &event
    ));
}

#[test]
fn turn_complete_without_structured_output_omits_field() {
    let id = Uuid::new_v4();
    let event = ServerEvent::TurnComplete {
        incomplete_reason: None,
        turn_id: id,
        input_tokens: None,
        output_tokens: None,
        cost_microcents: None,
        structured_output: None,
    };
    let json = serde_json::to_value(&event).unwrap();
    assert!(
        !json.as_object().unwrap().contains_key("structured_output"),
        "structured_output should be absent when None, got: {json}",
    );
}

#[test]
fn output_schema_retry_serialises() {
    let turn_id = Uuid::new_v4();
    let event = ServerEvent::OutputSchemaRetry {
        turn_id,
        attempt: 1,
        max_retries: 3,
        errors: vec![SchemaValidationError {
            path: "/name".to_string(),
            message: "required".to_string(),
        }],
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "output_schema_retry");
    assert_eq!(json["turn_id"], turn_id.to_string());
    assert_eq!(json["attempt"], 1);
    assert_eq!(json["max_retries"], 3);
    assert_eq!(json["errors"][0]["path"], "/name");
    assert_eq!(json["errors"][0]["message"], "required");
}

#[test]
fn provider_retry_started_serialises() {
    let turn_id = Uuid::new_v4();
    let event = ServerEvent::ProviderRetryStarted {
        turn_id,
        attempt: 2,
        max_retries: 3,
        provider: "anthropic".to_string(),
        wait_ms: 4_000,
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "provider_retry_started");
    assert_eq!(json["turn_id"], turn_id.to_string());
    assert_eq!(json["attempt"], 2);
    assert_eq!(json["max_retries"], 3);
    assert_eq!(json["provider"], "anthropic");
    assert_eq!(json["wait_ms"], 4_000);
}

#[test]
fn provider_retry_settled_serialises() {
    let turn_id = Uuid::new_v4();
    let event = ServerEvent::ProviderRetrySettled {
        turn_id,
        attempt: 2,
        max_retries: 3,
        provider: "anthropic".to_string(),
        success: true,
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "provider_retry_settled");
    assert_eq!(json["success"], true);
}

#[test]
fn output_schema_failed_serialises() {
    let turn_id = Uuid::new_v4();
    let event = ServerEvent::OutputSchemaFailed {
        failure_message: "required name".into(),
        turn_id,
        attempts: 3,
        errors: vec![SchemaValidationError {
            path: "/name".to_string(),
            message: "required".to_string(),
        }],
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "output_schema_failed");
    assert_eq!(json["turn_id"], turn_id.to_string());
    assert_eq!(json["attempts"], 3);
    assert_eq!(json["errors"][0]["path"], "/name");
    assert_eq!(json["errors"][0]["message"], "required");
}

#[test]
fn output_schema_retry_empty_errors_serialises() {
    // Retry with no specific validation errors (e.g. parse failure).
    let turn_id = Uuid::new_v4();
    let event = ServerEvent::OutputSchemaRetry {
        turn_id,
        attempt: 2,
        max_retries: 3,
        errors: vec![],
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "output_schema_retry");
    assert_eq!(json["errors"], serde_json::json!([]));
}

// -----------------------------------------------------------------------
// ApprovalDecision client event deserialisation
// -----------------------------------------------------------------------

#[test]
fn client_event_approval_decision_approved_deserialises() {
    let expected_id = Uuid::new_v4();
    let json = format!(
        r#"{{"type": "approval_decision", "approval_id": "{expected_id}", "decision": "approved"}}"#
    );
    let event: ClientEvent = serde_json::from_str(&json).unwrap();
    match event {
        ClientEvent::ApprovalDecision {
            alternative: None,
            approval_id,
            decision,
            scope,
            reason,
            allow_after_all,
        } => {
            assert_eq!(approval_id, expected_id);
            assert_eq!(decision, "approved");
            assert_eq!(scope, swage_agent::approval::AnswerScope::Once);
            assert!(reason.is_none(), "reason should be None when absent");
            assert!(!allow_after_all);
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn client_event_approval_decision_rejected_with_reason_deserialises() {
    let expected_id = Uuid::new_v4();
    let json = format!(
        r#"{{"type": "approval_decision", "approval_id": "{expected_id}", "decision": "rejected", "reason": "too risky"}}"#
    );
    let event: ClientEvent = serde_json::from_str(&json).unwrap();
    match event {
        ClientEvent::ApprovalDecision {
            alternative: None,
            approval_id,
            decision,
            scope,
            reason,
            allow_after_all,
        } => {
            assert_eq!(approval_id, expected_id);
            assert_eq!(decision, "rejected");
            assert_eq!(scope, swage_agent::approval::AnswerScope::Once);
            assert_eq!(reason.as_deref(), Some("too risky"));
            assert!(!allow_after_all);
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

// -----------------------------------------------------------------------
// Approval event serialisation
// -----------------------------------------------------------------------

#[test]
fn server_event_approval_required_serialises() {
    let approval_id = Uuid::new_v4();
    let turn_id = Uuid::new_v4();
    let event = ServerEvent::ApprovalRequired {
        once_duration: None,
        alternatives: Vec::new(),
        approval_id,
        owner: swage_protocol::client::question::QuestionOwner::Turn(turn_id),
        agent_id: "gateway".to_string(),
        subject: swage_protocol::client::question::QuestionSubject::ToolCall {
            tool: "shell".to_string(),
            action: None,
        },
        offered: vec![
            swage_protocol::client::question::AnswerScope::Once,
            swage_protocol::client::question::AnswerScope::Session,
        ],
        tool_name: Some("shell".to_string()),
        tool_arguments: Some(serde_json::json!({"command": "rm -rf /"})),
        prompt: "Allow shell execution?".to_string(),
        context: Some(serde_json::json!({"risk": "high"})),
        timeout_at: Some("2026-01-01T00:00:00Z".to_string()),
        timeout_policy: "reject".to_string(),
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "approval_required");
    assert_eq!(json["approval_id"], approval_id.to_string());
    assert_eq!(json["turn_id"], turn_id.to_string());
    assert_eq!(json["agent_id"], "gateway");
    assert_eq!(
        json["subject"],
        serde_json::json!({"kind": "tool_call", "tool": "shell"})
    );
    assert_eq!(json["offered"], serde_json::json!(["once", "session"]));
    assert_eq!(json["tool_name"], "shell");
    assert_eq!(json["tool_arguments"]["command"], "rm -rf /");
    assert_eq!(json["prompt"], "Allow shell execution?");
    assert_eq!(json["context"]["risk"], "high");
    assert_eq!(json["timeout_at"], "2026-01-01T00:00:00Z");
    assert_eq!(json["timeout_policy"], "reject");
}

#[test]
fn server_event_approval_required_omits_optional_fields_when_none() {
    let event = ServerEvent::ApprovalRequired {
        once_duration: None,
        alternatives: Vec::new(),
        approval_id: Uuid::new_v4(),
        owner: swage_protocol::client::question::QuestionOwner::Turn(Uuid::new_v4()),
        agent_id: "gateway".to_string(),
        subject: swage_protocol::client::question::QuestionSubject::Unsandboxed,
        offered: vec![swage_protocol::client::question::AnswerScope::Session],
        tool_name: None,
        tool_arguments: None,
        prompt: "Proceed?".to_string(),
        context: None,
        timeout_at: Some("2026-01-01T00:00:00Z".to_string()),
        timeout_policy: "interrupt".to_string(),
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "approval_required");
    let obj = json.as_object().unwrap();
    assert!(
        !obj.contains_key("tool_name"),
        "tool_name should be absent when None"
    );
    assert!(
        !obj.contains_key("tool_arguments"),
        "tool_arguments should be absent when None"
    );
    assert!(
        !obj.contains_key("context"),
        "context should be absent when None"
    );
}

#[test]
fn server_event_approval_confirmed_serialises() {
    let event = ServerEvent::ApprovalConfirmed {
        approval_id: Uuid::new_v4(),
        decision: "approved".to_string(),
        reason: Some("looks safe".to_string()),
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "approval_confirmed");
    assert_eq!(json["decision"], "approved");
    assert_eq!(json["reason"], "looks safe");
}

#[test]
fn server_event_approval_confirmed_omits_reason_when_none() {
    let event = ServerEvent::ApprovalConfirmed {
        approval_id: Uuid::new_v4(),
        decision: "rejected".to_string(),
        reason: None,
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "approval_confirmed");
    assert!(
        !json.as_object().unwrap().contains_key("reason"),
        "reason should be absent when None"
    );
}

#[test]
fn server_event_approval_expired_serialises() {
    let event = ServerEvent::ApprovalExpired {
        approval_id: Uuid::new_v4(),
        timeout_policy: "reject".to_string(),
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "approval_expired");
    assert_eq!(json["timeout_policy"], "reject");
}

#[test]
fn server_event_approval_decision_error_serialises() {
    let event = ServerEvent::ApprovalDecisionError {
        approval_id: Uuid::new_v4(),
        error: "already_decided".to_string(),
        message: "Approval was already resolved.".to_string(),
        current_state: Some("approved".to_string()),
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "approval_decision_error");
    assert_eq!(json["error"], "already_decided");
    assert_eq!(json["message"], "Approval was already resolved.");
    assert_eq!(json["current_state"], "approved");
}

#[test]
fn server_event_approval_decision_error_omits_current_state_when_none() {
    let event = ServerEvent::ApprovalDecisionError {
        approval_id: Uuid::new_v4(),
        error: "not_found".to_string(),
        message: "Approval request not found.".to_string(),
        current_state: None,
    };
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "approval_decision_error");
    assert!(
        !json.as_object().unwrap().contains_key("current_state"),
        "current_state should be absent when None"
    );
}

// -----------------------------------------------------------------------
// dispatch_client_message — ApprovalDecision handler
// -----------------------------------------------------------------------

#[tokio::test]
async fn approval_decision_invalid_uuid_sends_error() {
    let state = make_empty_state();
    let session_id = Uuid::new_v4();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sub = Arc::new(Mutex::new(crate::subscription::SubscriptionState::new(
        false,
    )));

    let json = r#"{"type":"approval_decision","approval_id":"not-a-uuid","decision":"approved"}"#;
    dispatch_client_message(json, &state, session_id, tx, sub).await;

    let event = rx.recv().await.expect("should receive an error event");
    match event {
        ServerEvent::Error { code, message } => {
            assert_eq!(code, "request_failed");
            assert!(message.contains("invalid event"));
        }
        other => panic!("expected Error, got {other:?}"),
    }
}

#[tokio::test]
async fn approval_decision_invalid_value_sends_error() {
    let state = make_empty_state();
    let session_id = Uuid::new_v4();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sub = Arc::new(Mutex::new(crate::subscription::SubscriptionState::new(
        false,
    )));

    let id = Uuid::new_v4();
    let json = format!(r#"{{"type":"approval_decision","approval_id":"{id}","decision":"maybe"}}"#);
    dispatch_client_message(&json, &state, session_id, tx, sub).await;

    let event = rx.recv().await.expect("should receive an error event");
    match event {
        ServerEvent::ApprovalDecisionError { error, .. } => {
            assert_eq!(error, "invalid_decision");
        }
        other => panic!("expected ApprovalDecisionError, got {other:?}"),
    }
}

#[tokio::test]
async fn approval_decision_not_found_sends_error() {
    let state = make_empty_state();
    let session_id = Uuid::new_v4();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sub = Arc::new(Mutex::new(crate::subscription::SubscriptionState::new(
        false,
    )));

    let id = Uuid::new_v4();
    let json =
        format!(r#"{{"type":"approval_decision","approval_id":"{id}","decision":"approved"}}"#);
    dispatch_client_message(&json, &state, session_id, tx, sub).await;

    let event = rx.recv().await.expect("should receive an error event");
    match event {
        ServerEvent::ApprovalDecisionError {
            error, approval_id, ..
        } => {
            assert_eq!(error, "not_found");
            assert_eq!(approval_id, id);
        }
        other => panic!("expected ApprovalDecisionError, got {other:?}"),
    }
}

#[tokio::test]
async fn approval_decision_already_decided_sends_error() {
    use swage_storage::{ApprovalState, NewApprovalRequest};

    let state = make_empty_state();
    let session_id = Uuid::new_v4();

    // Create a pending approval and immediately mark it approved.
    let approval = state
        .storage
        .create_approval(NewApprovalRequest {
            alternatives: Vec::new(),
            owner: swage_protocol::client::question::QuestionOwner::Turn(Uuid::new_v4()),
            agent_id: "gateway".to_string(),
            subject: swage_protocol::client::question::QuestionSubject::ToolCall {
                tool: "shell".to_string(),
                action: None,
            },
            offered: vec![swage_protocol::client::question::AnswerScope::Once],
            tool_name: Some("shell".to_string()),
            tool_arguments: None,
            hook_name: None,
            prompt: "Allow shell?".to_string(),
            context: None,
            timeout_at: Some(chrono::Utc::now()),
            timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
            place: None,
        })
        .await
        .expect("create approval");

    // Pre-decide the approval so the handler sees it as already resolved.
    state
        .storage
        .update_approval_state(approval.id, ApprovalState::Approved, None)
        .await
        .expect("update state");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let sub = Arc::new(Mutex::new(crate::subscription::SubscriptionState::new(
        false,
    )));
    let json = format!(
        r#"{{"type":"approval_decision","approval_id":"{}","decision":"rejected"}}"#,
        approval.id
    );
    dispatch_client_message(&json, &state, session_id, tx, sub).await;

    let event = rx.recv().await.expect("should receive error event");
    match event {
        ServerEvent::ApprovalDecisionError {
            error,
            current_state,
            ..
        } => {
            assert_eq!(error, "already_decided");
            assert!(
                current_state.is_some(),
                "current_state should reflect the existing state"
            );
        }
        other => panic!("expected ApprovalDecisionError, got {other:?}"),
    }
}

#[tokio::test]
async fn approval_decision_after_expiry_reports_expired_instead_of_confirmed() {
    use swage_storage::NewApprovalRequest;

    let state = make_empty_state();
    let session_id = Uuid::new_v4();

    // Create a pending approval.
    let approval = state
        .storage
        .create_approval(NewApprovalRequest {
            alternatives: Vec::new(),
            owner: swage_protocol::client::question::QuestionOwner::Turn(Uuid::new_v4()),
            agent_id: "gateway".to_string(),
            subject: swage_protocol::client::question::QuestionSubject::ToolCall {
                tool: "write_file".to_string(),
                action: None,
            },
            offered: vec![swage_protocol::client::question::AnswerScope::Once],
            tool_name: Some("write_file".to_string()),
            tool_arguments: None,
            hook_name: None,
            prompt: "Write to /tmp?".to_string(),
            context: None,
            timeout_at: Some(chrono::Utc::now()),
            timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
            place: None,
        })
        .await
        .expect("create approval");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let sub = Arc::new(Mutex::new(crate::subscription::SubscriptionState::new(
        false,
    )));
    let json = format!(
        r#"{{"type":"approval_decision","approval_id":"{}","decision":"approved","reason":"Looks safe"}}"#,
        approval.id
    );
    dispatch_client_message(&json, &state, session_id, tx, sub).await;

    let event = rx.recv().await.expect("should receive decision error");
    match event {
        ServerEvent::ApprovalDecisionError {
            approval_id,
            current_state,
            message,
            ..
        } => {
            assert_eq!(approval_id, approval.id);
            assert_eq!(current_state.as_deref(), Some("expired"));
            assert!(message.contains("retry"));
        }
        other => panic!("late decision must report expiry, got {other:?}"),
    }
}

#[tokio::test]
async fn approval_decision_after_expiry_drops_the_waiting_channel() {
    use swage_storage::NewApprovalRequest;

    let state = make_empty_state();
    let session_id = Uuid::new_v4();

    // Create a pending approval.
    let approval = state
        .storage
        .create_approval(NewApprovalRequest {
            alternatives: Vec::new(),
            owner: swage_protocol::client::question::QuestionOwner::Turn(Uuid::new_v4()),
            agent_id: "gateway".to_string(),
            subject: swage_protocol::client::question::QuestionSubject::ToolCall {
                tool: "deploy".to_string(),
                action: None,
            },
            offered: vec![swage_protocol::client::question::AnswerScope::Once],
            tool_name: Some("deploy".to_string()),
            tool_arguments: None,
            hook_name: None,
            prompt: "Deploy to prod?".to_string(),
            context: None,
            timeout_at: Some(chrono::Utc::now()),
            timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
            place: None,
        })
        .await
        .expect("create approval");

    // Register a oneshot channel so the handler can notify a waiting agent.
    let (oneshot_tx, oneshot_rx) = tokio::sync::oneshot::channel::<swage_agent::ApprovalDecision>();
    state
        .approval_channels
        .lock()
        .unwrap()
        .insert(approval.id, oneshot_tx.into());

    let (tx, _rx) = mpsc::unbounded_channel();
    let sub = Arc::new(Mutex::new(crate::subscription::SubscriptionState::new(
        false,
    )));
    let json = format!(
        r#"{{"type":"approval_decision","approval_id":"{}","decision":"rejected","reason":"Too risky"}}"#,
        approval.id
    );
    dispatch_client_message(&json, &state, session_id, tx, sub).await;

    assert!(
        oneshot_rx.await.is_err(),
        "an expired decision must not reach the waiting call"
    );
    assert_eq!(
        state
            .storage
            .get_approval(approval.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        swage_storage::ApprovalState::Expired
    );
}

#[tokio::test]
async fn connecting_to_an_archived_conversation_returns_it_to_the_recent_list() {
    use swage_storage::SessionStore;

    let (state, session_id, storage) = make_state_with_session_and_storage().await;
    let archived = storage
        .archive_inactive_sessions(chrono::Utc::now() + chrono::Duration::days(1), &[])
        .await
        .expect("archive");
    assert_eq!(archived, vec![session_id]);

    let rejection = check_upgrade_preconditions(&state, session_id).await;

    assert!(
        rejection.is_none(),
        "an archived conversation is still connectable"
    );
    let session = storage
        .get_session(session_id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(
        session.archived_at, None,
        "resuming unarchives before the first turn"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_send_to_an_idle_session_runs_behind_input_a_stop_left_queued() {
    let (state, session_id) = crate::test_support::make_state_with_session(vec![
        swage_core::StreamChunk::Delta {
            content: "Both answered.".into(),
        },
        swage_core::StreamChunk::Done {
            finish_reason: Some(swage_core::FinishReason::Stop),
        },
    ])
    .await;
    let thread = crate::thread_selection::resolve_thread_for_session(
        state.storage.as_ref(),
        session_id,
        None,
    )
    .await
    .unwrap();
    // Input queued behind a turn that was then stopped: the queue stands and
    // the session is idle.
    state
        .occupy_session(session_id, tokio_util::sync::CancellationToken::new())
        .await;
    crate::turn_queue::queue_input(
        &state,
        session_id,
        thread.id,
        crate::turn::TurnInput::text("left standing"),
        None,
    )
    .await
    .unwrap();
    state.vacate_session(session_id).await;

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    dispatch_client_message(
        &serde_json::json!({"type": "send_message", "content": "sent after"}).to_string(),
        &state,
        session_id,
        tx,
        Arc::new(tokio::sync::Mutex::new(
            crate::subscription::SubscriptionState::new(false),
        )),
    )
    .await;

    let messages = tokio::time::timeout(HANG_BOUND, async {
        loop {
            let messages = state
                .storage
                .list_messages_by_thread(thread.id)
                .await
                .unwrap();
            if messages.len() == 3 {
                break messages;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the queue and the new send run as one turn");
    assert_eq!(
        messages
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>(),
        vec!["left standing", "sent after", "Both answered."],
        "the standing input runs first, in arrival order"
    );
    assert!(
        messages
            .iter()
            .all(|message| message.turn_id == messages[0].turn_id),
        "one turn takes the standing input and the new send"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_websocket_send_preserves_its_client_id() {
    let (state, session_id) = crate::test_support::make_state_with_session(vec![]).await;
    crate::automated_turn::create_placeholder_turn(&state, session_id, "gateway", "busy")
        .await
        .unwrap();
    state
        .occupy_session(session_id, tokio_util::sync::CancellationToken::new())
        .await;
    let (listener, mut session_events) = tokio::sync::mpsc::unbounded_channel();
    state.listen_to_session(session_id, listener).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let client_id = Uuid::new_v4();
    dispatch_client_message(
        &serde_json::json!({"type": "send_message", "content": "ping", "client_id": client_id})
            .to_string(),
        &state,
        session_id,
        tx,
        Arc::new(tokio::sync::Mutex::new(
            crate::subscription::SubscriptionState::new(false),
        )),
    )
    .await;
    let event = tokio::time::timeout(HANG_BOUND, async {
        loop {
            let event = session_events.recv().await.unwrap();
            if matches!(event, ServerEvent::MessageQueued { .. }) {
                break event;
            }
        }
    })
    .await
    .unwrap();
    let json = serde_json::to_value(event).unwrap();
    assert_eq!(
        json["queued"]["client_id"],
        client_id.to_string(),
        "a queued acknowledgement must identify its client send"
    );
}

/// A socket mounted over the mock store connects and is re-sent the
/// question its own session left open, and not another session's.
#[tokio::test(flavor = "multi_thread")]
async fn a_socket_over_the_mock_store_is_re_sent_its_sessions_open_question() {
    use axum::routing::get;
    use futures::StreamExt;
    use swage_protocol::client::question::{AnswerScope, QuestionOwner, QuestionSubject};
    use swage_storage::NewApprovalRequest;
    use tokio::time::timeout;

    let (state, session_id, _storage) = make_state_with_session_and_storage().await;
    let question = |owner: Uuid, prompt: &str| NewApprovalRequest {
        alternatives: Vec::new(),
        owner: QuestionOwner::Session(owner),
        agent_id: "gateway".to_string(),
        subject: QuestionSubject::ToolCall {
            tool: "shell".to_string(),
            action: None,
        },
        offered: vec![AnswerScope::Once],
        tool_name: Some("shell".to_string()),
        tool_arguments: None,
        hook_name: None,
        prompt: prompt.to_string(),
        context: None,
        timeout_at: None,
        timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
        place: None,
    };
    state
        .storage
        .create_approval(question(Uuid::new_v4(), "Another session's question"))
        .await
        .unwrap();
    let own = state
        .storage
        .create_approval(question(session_id, "Allow shell?"))
        .await
        .unwrap();
    // The replay is asynchronous and has no end frame. Check the entire
    // pending set here so an extra question after ours cannot go unnoticed.
    let pending = state
        .storage
        .list_pending_by_session(session_id)
        .await
        .unwrap();
    assert_eq!(
        pending.iter().map(|request| request.id).collect::<Vec<_>>(),
        [own.id]
    );
    let router = axum::Router::new()
        .route("/ws/{id}", get(super::ws_handler))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{address}/ws/{session_id}"))
            .await
            .unwrap();
    let asked = timeout(HANG_BOUND, async {
        loop {
            let frame = socket
                .next()
                .await
                .expect("the socket ended before replaying the question")
                .expect("receive a replay frame");
            assert!(
                !frame.is_close(),
                "socket closed before the question: {frame:?}"
            );
            if let tokio_tungstenite::tungstenite::Message::Text(text) = frame
                && let ServerEvent::ApprovalRequired { approval_id, .. } =
                    serde_json::from_str(&text).expect("a gateway event")
            {
                break approval_id;
            }
        }
    })
    .await
    .expect("the socket did not replay the open question");
    assert_eq!(asked, own.id);
    let _ = socket.close(None).await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn resuming_a_session_updates_open_recent_lists_over_the_socket() {
    use axum::routing::get;
    use futures::StreamExt;
    use swage_protocol::client::conversation::{RecentSessionsResponse, RecentSessionsSource};
    use swage_storage::store::{SessionStore, Storage, TopicStore};
    use tokio::time::timeout;

    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session_id = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap()
        .id;
    storage
        .archive_inactive_sessions(chrono::Utc::now() + chrono::Duration::days(1), &[])
        .await
        .unwrap();

    let state = AppState::new_with_config_root(
        storage.clone() as Arc<dyn Storage>,
        storage as Arc<dyn TopicStore>,
        Arc::new(MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    let router = axum::Router::new()
        .route("/api/work-surface/ws", get(super::work_surface_ws_handler))
        .route(
            "/api/sessions",
            get(crate::handlers::conversations::list_recent_sessions),
        )
        .route("/api/conversations/{id}/ws", get(super::ws_handler))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let list_url = format!("http://{address}/api/sessions");
    let client = reqwest::Client::new();
    let read_list = || async {
        client
            .get(&list_url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<RecentSessionsResponse>()
            .await
            .unwrap()
    };
    let (mut signals, _) =
        tokio_tungstenite::connect_async(format!("ws://{address}/api/work-surface/ws"))
            .await
            .unwrap();
    assert!(read_list().await.entries.is_empty());

    let (mut conversation, _) = tokio_tungstenite::connect_async(format!(
        "ws://{address}/api/conversations/{session_id}/ws"
    ))
    .await
    .unwrap();
    let frame = timeout(HANG_BOUND, signals.next())
        .await
        .expect("the list receives a signal without polling")
        .expect("the work surface closed before the session update")
        .unwrap();
    let event: ServerEvent = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert!(matches!(event, ServerEvent::SessionUpdated { session_id: id } if id == session_id));
    let list = read_list().await;
    assert!(matches!(
        list.entries.as_slice(),
        [entry] if matches!(&entry.source, RecentSessionsSource::Conversation { session } if session.id == session_id)
    ));
    conversation.close(None).await.unwrap();
    signals.close(None).await.unwrap();
    server.abort();
}

/// A session's running-state change is a work-surface signal for session
/// lists and belongs to no conversation socket: the list refetches, the
/// conversation already has its own stream.
#[test]
fn session_updated_is_a_list_signal_and_not_a_conversation_event() {
    let event = ServerEvent::SessionUpdated {
        session_id: Uuid::new_v4(),
    };
    assert!(super::work_surface::work_surface_signal(&event).is_some());
    assert!(!super::connection::broadcast_event_matches_session(
        Uuid::new_v4(),
        &event
    ));
}

/// A message that waits takes its model as the conversation's at once, and
/// with it returns a chosen effort that model does not take to the model's
/// default; an effort it takes stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_queued_model_choice_clears_only_an_effort_the_model_does_not_take() {
    let mut config = crate::test_support::sandboxed_turn_config();
    for (key, levels) in [
        (
            "low-and-high",
            vec![swage_core::Effort::Low, swage_core::Effort::High],
        ),
        (
            "up-to-max",
            vec![swage_core::Effort::High, swage_core::Effort::Max],
        ),
    ] {
        config.models.entries.insert(
            key.to_string(),
            swage_config::ModelEndpointConfig {
                model_id: format!("{key}-wire"),
                capabilities: swage_config::ModelCapabilitiesConfig {
                    effort: Some(swage_core::EffortCapability::Levels {
                        levels,
                        can_disable: false,
                    }),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
    }
    let (state, session_id) = crate::test_support::make_state_with_config(
        vec![],
        crate::test_support::with_mock_provider_entries(config),
    )
    .await;
    state
        .storage
        .set_session_metadata_key(session_id, "effort", serde_json::json!("max"))
        .await
        .unwrap();
    crate::automated_turn::create_placeholder_turn(&state, session_id, "gateway", "busy")
        .await
        .unwrap();
    state
        .occupy_session(session_id, tokio_util::sync::CancellationToken::new())
        .await;
    let (listener, mut session_events) = tokio::sync::mpsc::unbounded_channel();
    state.listen_to_session(session_id, listener).await;
    let mut efforts = Vec::new();
    // The last message names the model the conversation already has, after
    // an effort it does not take is chosen again: nothing changes, as when
    // the message runs at once.
    for (model, choose_max) in [
        ("up-to-max", false),
        ("low-and-high", false),
        ("low-and-high", true),
    ] {
        if choose_max {
            state
                .storage
                .set_session_metadata_key(session_id, "effort", serde_json::json!("max"))
                .await
                .unwrap();
        }
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        dispatch_client_message(
            &serde_json::json!({
                "type": "send_message",
                "content": "carry on",
                "selected_model_id": model,
            })
            .to_string(),
            &state,
            session_id,
            tx,
            Arc::new(tokio::sync::Mutex::new(
                crate::subscription::SubscriptionState::new(false),
            )),
        )
        .await;
        tokio::time::timeout(HANG_BOUND, async {
            while !matches!(
                session_events.recv().await.unwrap(),
                ServerEvent::MessageQueued { .. }
            ) {}
        })
        .await
        .unwrap();
        let session = state
            .storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap();
        efforts.push(session.metadata.unwrap_or_default().get("effort").cloned());
    }
    assert_eq!(
        efforts,
        vec![
            Some(serde_json::json!("max")),
            None,
            Some(serde_json::json!("max"))
        ]
    );
}

/// Messages that wait while a turn runs each keep the model chosen with
/// them: a later message's choice does not move an earlier one.
#[tokio::test(flavor = "multi_thread")]
async fn queued_websocket_sends_keep_their_own_model_choices() {
    let mut config = crate::test_support::sandboxed_turn_config();
    for key in ["first-model", "second-model"] {
        config.models.entries.insert(
            key.to_string(),
            swage_config::ModelEndpointConfig {
                model_id: format!("{key}-wire"),
                ..Default::default()
            },
        );
    }
    let (state, session_id) = crate::test_support::make_state_with_config(
        vec![],
        crate::test_support::with_mock_provider_entries(config),
    )
    .await;
    crate::automated_turn::create_placeholder_turn(&state, session_id, "gateway", "busy")
        .await
        .unwrap();
    state
        .occupy_session(session_id, tokio_util::sync::CancellationToken::new())
        .await;
    let (listener, mut session_events) = tokio::sync::mpsc::unbounded_channel();
    state.listen_to_session(session_id, listener).await;
    for (content, model) in [("one", "first-model"), ("two", "second-model")] {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        dispatch_client_message(
            &serde_json::json!({
                "type": "send_message",
                "content": content,
                "selected_model_id": model,
            })
            .to_string(),
            &state,
            session_id,
            tx,
            Arc::new(tokio::sync::Mutex::new(
                crate::subscription::SubscriptionState::new(false),
            )),
        )
        .await;
        tokio::time::timeout(HANG_BOUND, async {
            while !matches!(
                session_events.recv().await.unwrap(),
                ServerEvent::MessageQueued { .. }
            ) {}
        })
        .await
        .unwrap();
    }
    let queued = state
        .storage
        .list_queued_turn_inputs(session_id)
        .await
        .unwrap();
    assert_eq!(
        queued
            .iter()
            .map(|input| (input.content.as_str(), input.requested_model.as_deref()))
            .collect::<Vec<_>>(),
        vec![("one", Some("first-model")), ("two", Some("second-model"))]
    );
}

/// The model goes with the message it was sent with. Where the message could
/// not be kept, the conversation has the model it had.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_that_could_not_be_queued_leaves_the_conversations_model() {
    use swage_storage::{SessionStore, TopicStore};
    let mut config = crate::test_support::sandboxed_turn_config();
    config.models.entries.insert(
        "second-model".into(),
        swage_config::ModelEndpointConfig {
            model_id: "second-wire".into(),
            ..Default::default()
        },
    );
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let general = storage.general_scope().await.unwrap();
    let session = storage.create_session(swage_storage::fixtures::new_session(general.id));
    let session_id = session.await.unwrap().id;
    swage_storage::ThreadStore::create(
        storage.as_ref(),
        swage_storage::model::NewThread {
            session_id,
            agent_id: "gateway".to_owned(),
        },
    )
    .await
    .unwrap();
    let state = crate::state::AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        crate::test_support::with_mock_provider_entries(config),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    crate::automated_turn::create_placeholder_turn(&state, session_id, "gateway", "busy")
        .await
        .unwrap();
    state.occupy_session(session_id, Default::default()).await;
    let model = async || {
        let session = storage.get_session(session_id).await;
        session.unwrap().unwrap().selected_model_id
    };
    let before = model().await;
    for kept in [false, true] {
        let allowed = if kept {
            "DROP TRIGGER refuses"
        } else {
            "CREATE TRIGGER refuses BEFORE INSERT ON turn_queue
             BEGIN SELECT RAISE(ABORT, 'the disk is full'); END"
        };
        let changed = storage.with_conn(move |conn| conn.execute_batch(allowed));
        changed.await.unwrap();
        let (tx, mut refused) = tokio::sync::mpsc::unbounded_channel();
        let message = serde_json::json!({
            "type": "send_message",
            "content": "one",
            "selected_model_id": "second-model",
        });
        dispatch_client_message(
            &message.to_string(),
            &state,
            session_id,
            tx,
            Arc::new(tokio::sync::Mutex::new(
                crate::subscription::SubscriptionState::new(false),
            )),
        )
        .await;
        let why: Vec<_> = std::iter::from_fn(|| refused.try_recv().ok())
            .filter_map(|event| match event {
                ServerEvent::MessageRefused { message, .. } => Some(message),
                _ => None,
            })
            .collect();
        if kept {
            assert!(why.is_empty(), "{why:?}");
        } else {
            assert!(why[0].contains("the disk is full"), "{why:?}");
        }
        let expected = if kept {
            Some("second-model".to_owned())
        } else {
            before.clone()
        };
        assert_eq!(model().await, expected);
    }
}

#[tokio::test]
async fn send_message_during_shutdown_is_refused_with_client_id_and_creates_no_turn() {
    let (state, session_id) = crate::test_support::make_state_with_config(
        vec![],
        crate::test_support::with_mock_provider_entries(swage_config::ResolvedConfig::default()),
    )
    .await;
    state
        .turn_shutdown_started
        .store(true, std::sync::atomic::Ordering::Release);
    let client_id = Uuid::new_v4();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    dispatch_client_message(
        &serde_json::json!({
            "type": "send_message",
            "client_id": client_id,
            "content": "sent during shutdown",
        })
        .to_string(),
        &state,
        session_id,
        tx,
        Arc::new(tokio::sync::Mutex::new(
            crate::subscription::SubscriptionState::new(false),
        )),
    )
    .await;
    let event = rx.recv().await.expect("expected refusal event");
    match event {
        ServerEvent::MessageRefused {
            client_id: got_id,
            code,
            message,
        } => {
            assert_eq!(got_id, Some(client_id));
            assert_eq!(code, error_codes::REQUEST_FAILED);
            assert!(message.contains("shutting down"), "{message}");
        }
        other => panic!("expected MessageRefused, got {other:?}"),
    }
    let threads = state.storage.list_by_session(session_id).await.unwrap();
    for thread in threads {
        assert!(
            state
                .storage
                .list_turns_by_thread(thread.id)
                .await
                .unwrap()
                .is_empty(),
            "no turn may be created once shutdown has begun"
        );
    }
}
