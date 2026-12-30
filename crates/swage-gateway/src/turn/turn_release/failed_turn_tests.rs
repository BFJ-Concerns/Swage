use std::sync::Arc;

use async_trait::async_trait;
use swage_core::{
    ChatMessage, DispatchContextComposition, MessageStatus, Role, ScopeLocation, StreamChunk,
};
use swage_hook::{Hook, HookEvent, HookOutcome, HookRegistration, HookRegistry};
use swage_protocol::client::turn::MessageAttachment;
use swage_storage::model::NewAgentMessage;
use swage_storage::store::{AgentMessageStore, ThreadStore, TurnStore};
use swage_tool::session_policy::TurnAttendance;
use swage_tool::tool::Tool;
use tokio::sync::{Mutex, mpsc};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    CapturingMultiRoundProvider, MockStorage, SwageHomeGuard, codex_turn_config, echo_tool,
    make_state_with_capturing_tools, make_state_with_config_and_storage,
    make_state_with_provider_and_root, make_state_with_session, make_state_with_storage,
    make_state_with_storage_and_root, make_state_with_tools,
};
use crate::turn::{TurnInput, process_person_turn, process_turn, process_turn_with_composition};

struct BlockInboundHook;

#[async_trait]
impl Hook for BlockInboundHook {
    fn name(&self) -> &str {
        "block-inbound"
    }

    async fn execute(&self, _event: &HookEvent) -> HookOutcome {
        HookOutcome::Block("blocked by test hook".to_string())
    }
}

struct BlockAfterResponseHook;

#[async_trait]
impl Hook for BlockAfterResponseHook {
    fn name(&self) -> &str {
        "block-after-response"
    }

    async fn execute(&self, event: &HookEvent) -> HookOutcome {
        if matches!(event, HookEvent::AfterResponse { .. }) {
            HookOutcome::Block("final response blocked by test hook".into())
        } else {
            HookOutcome::Continue
        }
    }
}

struct ModifyInboundHook;

#[async_trait]
impl Hook for ModifyInboundHook {
    fn name(&self) -> &str {
        "modify-inbound"
    }

    async fn execute(&self, event: &HookEvent) -> HookOutcome {
        match event {
            HookEvent::BeforeInbound { content } => {
                HookOutcome::ContinueModified(Box::new(HookEvent::BeforeInbound {
                    content: format!("{content} modified"),
                }))
            }
            _ => HookOutcome::Continue,
        }
    }
}

#[tokio::test]
async fn failed_codex_attempt_recording_releases_the_prepared_turn() {
    let _guard = SwageHomeGuard::isolate();
    let storage = Arc::new(MockStorage::new());
    storage.fail_workflow_attempt_writes();
    let (state, session_id) =
        make_state_with_config_and_storage(Vec::new(), codex_turn_config(), Arc::clone(&storage))
            .await;

    let error = process_turn_with_composition(
        &state,
        session_id,
        None,
        TurnInput::from("refuse before provider execution"),
        Some(crate::turn_queue::TurnEventReader::new(
            mpsc::unbounded_channel().0,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        TurnAttendance::Attended,
        DispatchContextComposition::default(),
        Some(Uuid::new_v4()),
    )
    .await
    .expect_err("a failed attempt record must refuse the Codex turn");

    assert!(
        error
            .to_string()
            .contains("failed to record agent call attempt")
    );
    let turn = storage
        .list_turns_by_thread(
            storage
                .list_by_session(session_id)
                .await
                .expect("list session threads")[0]
                .id,
        )
        .await
        .expect("list prepared turn")
        .pop()
        .expect("prepared turn exists");
    assert_eq!(turn.state, TurnState::Failed);
    assert!(
        state.occupied_sessions().await.is_empty(),
        "a refused Codex turn must not remain active"
    );
}

#[tokio::test]
async fn failed_ordinary_attempt_recording_releases_the_prepared_turn() {
    let _guard = SwageHomeGuard::isolate();
    let storage = Arc::new(MockStorage::new());
    storage.fail_workflow_attempt_writes();
    let (state, session_id) = make_state_with_config_and_storage(
        Vec::new(),
        swage_config::ResolvedConfig::default(),
        Arc::clone(&storage),
    )
    .await;

    let error = process_turn_with_composition(
        &state,
        session_id,
        None,
        TurnInput::from("refuse before provider execution"),
        Some(crate::turn_queue::TurnEventReader::new(
            mpsc::unbounded_channel().0,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        TurnAttendance::Attended,
        DispatchContextComposition::default(),
        Some(Uuid::new_v4()),
    )
    .await
    .expect_err("a failed attempt record must refuse the ordinary provider turn");

    assert!(
        error
            .to_string()
            .contains("failed to record agent call attempt")
    );
    let turn = storage
        .list_turns_by_thread(
            storage
                .list_by_session(session_id)
                .await
                .expect("list session threads")[0]
                .id,
        )
        .await
        .expect("list prepared turn")
        .pop()
        .expect("prepared turn exists");
    assert_eq!(turn.state, TurnState::Failed);
    assert!(
        state.occupied_sessions().await.is_empty(),
        "a refused ordinary provider turn must not remain active"
    );
}

#[tokio::test]
async fn provider_error_marks_turn_failed() {
    let (state, session_id) = make_state_with_session(vec![StreamChunk::Error {
        message: "provider overloaded".to_string(),
    }])
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();

    process_turn(
        &state,
        session_id,
        None,
        "Hi".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("error is surfaced via event, not Err return");

    let events: Vec<ServerEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let thread_id = threads[0].id;
    let turns = state.storage.list_turns_by_thread(thread_id).await.unwrap();
    assert_eq!(turns[0].state, TurnState::Failed);
    assert!(events.iter().any(|e| matches!(
        e,
        ServerEvent::TurnFailed { turn_id, code, provider_failure: Some(failure), .. }
            if *turn_id == turns[0].id && code == "agent_error" && failure.cause == "provider overloaded"
    )));
}

#[tokio::test]
async fn provider_failure_keeps_partial_response_with_its_tool_calls() {
    let (state, session_id, _) = make_state_with_capturing_tools(vec![
        vec![
            StreamChunk::Delta {
                content: "Starting. ".into(),
            },
            StreamChunk::ToolUse {
                call_id: "effect-before-failure".into(),
                name: "echo".into(),
                arguments: serde_json::json!({"text": "echoed"}),
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "Partial reply".into(),
            },
            StreamChunk::Error {
                message: "provider disconnected".into(),
            },
        ],
    ])
    .await;
    let mut config = state.active_config();
    config.set_default_model_id("partial-response-model".to_owned());
    state.replace_runtime(
        crate::test_support::with_mock_provider_entries(config),
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![Arc::new(echo_tool()) as Arc<dyn Tool>]),
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Use echo",
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();
    let reply = read_failed_reply(&state, session_id, &mut rx).await;
    assert_eq!(reply.content, "Starting. Partial reply");
    assert_eq!(
        reply.tool_calls().next().unwrap().call_id,
        "effect-before-failure"
    );
    let failure = reply.failure_message.unwrap();
    assert!(failure.contains("partial-response-model"));
    assert!(failure.contains("provider disconnected"));
}

#[tokio::test]
async fn after_response_block_keeps_only_the_streamed_reply_and_tool_calls() {
    for retry_text in [None, Some(r#"{"answer": "Echoed."}"#)] {
        let mut rounds = vec![
            vec![
                StreamChunk::Delta {
                    content: "I will use echo.".into(),
                },
                StreamChunk::ToolUse {
                    call_id: "echo-before-block".into(),
                    name: "echo".into(),
                    arguments: serde_json::json!({"text": "echoed"}),
                },
            ],
            vec![],
            vec![],
        ];
        let schema = retry_text.map(|content| {
            rounds.push(vec![StreamChunk::Delta {
                content: content.into(),
            }]);
            serde_json::json!({"type": "object", "required": ["answer"]})
        });
        let (mut state, session_id) = make_state_with_tools(rounds).await;
        let mut hook_registry = HookRegistry::new();
        hook_registry.register(HookRegistration::new(Arc::new(BlockAfterResponseHook)));
        state.hook_registry = Some(Arc::new(hook_registry));

        let (tx, mut rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session_id,
            None,
            "Use echo",
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            schema,
        )
        .await
        .unwrap();

        let reply = read_failed_reply(&state, session_id, &mut rx).await;
        assert_eq!(
            reply.content,
            format!("I will use echo.{}", retry_text.unwrap_or_default())
        );
        assert_eq!(
            reply.tool_calls().next().unwrap().call_id,
            "echo-before-block"
        );
        assert!(
            reply
                .failure_message
                .unwrap()
                .contains("final response blocked")
        );
    }
}

async fn read_failed_reply(
    state: &AppState,
    session_id: Uuid,
    rx: &mut mpsc::UnboundedReceiver<ServerEvent>,
) -> swage_protocol::client::conversation::MessageView {
    let mut live_reply = String::new();
    let mut live_failure = None;
    while let Ok(event) = rx.try_recv() {
        match event {
            ServerEvent::Token { content } => live_reply.push_str(&content),
            ServerEvent::Error { code, message }
            | ServerEvent::TurnFailed { code, message, .. }
                if code == "agent_error" =>
            {
                assert!(
                    live_failure.replace(message).is_none(),
                    "one terminal error"
                );
            }
            ServerEvent::OutputSchemaFailed {
                failure_message, ..
            } => {
                assert!(
                    live_failure.replace(failure_message).is_none(),
                    "one terminal error"
                );
            }
            ServerEvent::TurnComplete { .. } => panic!("the failed turn must not complete"),
            _ => {}
        }
    }
    let response = crate::handlers::conversations::get_conversation(
        axum::extract::State(state.clone()),
        crate::config_change::RouteCaller::PERSON,
        crate::error::Path(session_id),
    )
    .await
    .unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let conversation: swage_protocol::client::conversation::ConversationDetail =
        serde_json::from_slice(&body).unwrap();
    let mut replies = conversation
        .messages
        .into_iter()
        .filter(|message| message.role == "assistant");
    let reply = replies
        .next()
        .expect("reload should include the partial reply");
    assert!(replies.next().is_none(), "one assistant reply");
    assert_eq!(reply.content, live_reply);
    assert_eq!(
        reply.failure_message.as_deref(),
        Some(live_failure.as_deref().unwrap())
    );
    assert_eq!(
        reply.turn_state,
        Some(swage_protocol::client::conversation::TurnState::Failed)
    );
    let turn = state
        .storage
        .get_turn(reply.turn_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        turn.assistant_response.as_deref(),
        Some(live_reply.as_str())
    );
    reply
}

#[tokio::test]
async fn blocked_inbound_hook_marks_turn_failed_and_clears_active_turn() {
    let (mut state, session_id) = make_state_with_session(vec![]).await;
    let mut hook_registry = HookRegistry::new();
    hook_registry.register(HookRegistration::new(Arc::new(BlockInboundHook)));
    state.hook_registry = Some(Arc::new(hook_registry));

    let (tx, _rx) = mpsc::unbounded_channel();
    let result = process_turn(
        &state,
        session_id,
        None,
        "blocked message".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await;

    assert!(
        matches!(result, Err(GatewayError::ConfigError(ref message)) if message.contains("blocked by test hook")),
        "expected blocked inbound hook error, got: {result:?}"
    );
    assert!(
        !state.session_is_occupied(session_id).await,
        "blocked inbound hook must not leave its session held"
    );

    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let thread_id = threads[0].id;
    let turns = state.storage.list_turns_by_thread(thread_id).await.unwrap();
    assert_eq!(turns.len(), 1, "expected placeholder turn to be created");
    assert_eq!(turns[0].state, TurnState::Failed);
}

#[tokio::test]
async fn terminal_write_failure_retains_ownership_until_settlement() {
    let storage = Arc::new(MockStorage::new());
    storage.fail_turn_state_writes();
    let (mut state, session_id) = make_state_with_storage(vec![], storage.clone()).await;
    let mut hook_registry = HookRegistry::new();
    hook_registry.register(HookRegistration::new(Arc::new(BlockInboundHook)));
    state.hook_registry = Some(Arc::new(hook_registry));

    let (tx, _rx) = mpsc::unbounded_channel();
    let error = process_turn(
        &state,
        session_id,
        None,
        "blocked message".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect_err("the injected terminal-state write must fail");

    assert!(
        error
            .to_string()
            .contains("injected turn state write failure")
    );
    assert!(state.session_is_occupied(session_id).await);
    storage.allow_turn_state_writes();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while state.session_is_occupied(session_id).await {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("settlement should release the restored store's turn");
    let thread = state
        .storage
        .list_by_session(session_id)
        .await
        .unwrap()
        .remove(0);
    let turn = state
        .storage
        .list_turns_by_thread(thread.id)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(turn.state, TurnState::Failed);
    assert!(
        turn.failure_message
            .unwrap()
            .contains("BeforeInbound hook blocked")
    );
}

async fn assert_subsequent_turn_is_not_blocked(state: &AppState, session_id: Uuid) {
    let (tx, _rx) = mpsc::unbounded_channel();
    let result = process_turn(
        state,
        session_id,
        None,
        "retry message".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await;

    assert!(
        !matches!(result, Err(GatewayError::TurnInProgress { .. })),
        "terminal cleanup must allow a subsequent turn to start, got: {result:?}"
    );
}

#[tokio::test]
async fn inbound_audit_write_failure_clears_active_turn() {
    let storage = Arc::new(MockStorage::new());
    storage.fail_inbound_audit_writes();
    let (mut state, session_id) = make_state_with_storage(vec![], storage).await;
    let mut hook_registry = HookRegistry::new();
    hook_registry.register(HookRegistration::new(Arc::new(ModifyInboundHook)));
    state.hook_registry = Some(Arc::new(hook_registry));

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "message".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect_err("the injected inbound-audit write must fail");

    assert!(
        !state.session_is_occupied(session_id).await,
        "inbound-audit persistence failure must release the turn guard"
    );
    let thread = state
        .storage
        .list_by_session(session_id)
        .await
        .unwrap()
        .remove(0);
    let turns = state.storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(turns[0].state, TurnState::Failed);
    assert_subsequent_turn_is_not_blocked(&state, session_id).await;
}

#[tokio::test]
async fn initial_message_write_failure_clears_active_turn() {
    let storage = Arc::new(MockStorage::new());
    storage.fail_append_message_at(1);
    let (state, session_id) = make_state_with_storage(vec![], storage).await;

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "message".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect_err("the injected user-message write must fail");

    assert!(
        !state.session_is_occupied(session_id).await,
        "user-message persistence failure must release the turn guard"
    );
    let thread = state
        .storage
        .list_by_session(session_id)
        .await
        .unwrap()
        .remove(0);
    let turns = state.storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(turns[0].state, TurnState::Failed);
    assert_subsequent_turn_is_not_blocked(&state, session_id).await;
}

#[tokio::test]
async fn delegated_result_delivery_failure_clears_active_turn() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_storage(vec![], Arc::clone(&storage)).await;
    let result = storage
        .create_agent_message(NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "researcher".into(),
            recipient_agent_id: "gateway".into(),
            kind: swage_core::MessageKind::Result,
            correlation_id: Some(Uuid::new_v4()),
            payload: serde_json::json!({"response": "delegated answer"}),
        })
        .await
        .expect("pending delegated result");
    storage.fail_append_message_at(2);

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "message".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect_err("the injected delegated-result append must fail");

    let thread = storage.list_by_session(session_id).await.unwrap().remove(0);
    let turns = storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(turns[0].state, TurnState::Failed);
    assert_eq!(
        storage
            .get_agent_message(result.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        MessageStatus::Pending,
        "a result whose append failed must remain available for redelivery"
    );
    assert_subsequent_turn_is_not_blocked(&state, session_id).await;
}

#[tokio::test]
async fn history_rebuild_failure_clears_active_turn() {
    let storage = Arc::new(MockStorage::new());
    storage.fail_message_lists();
    let (state, session_id) = make_state_with_storage(vec![], storage).await;

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "message".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect_err("the injected history read must fail");

    assert!(
        !state.session_is_occupied(session_id).await,
        "history rebuild failure must release the turn guard"
    );
    let thread = state
        .storage
        .list_by_session(session_id)
        .await
        .unwrap()
        .remove(0);
    let turns = state.storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(turns[0].state, TurnState::Failed);
    assert_subsequent_turn_is_not_blocked(&state, session_id).await;
}

#[tokio::test]
async fn session_variable_read_failure_clears_active_turn() {
    let storage = Arc::new(MockStorage::new());
    storage.fail_session_variable_lists();
    let (state, session_id) = make_state_with_storage(vec![], storage).await;

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "message".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect_err("the injected session variable read must fail");

    assert!(
        !state.session_is_occupied(session_id).await,
        "session variable read failure must release the turn guard"
    );
    let thread = state
        .storage
        .list_by_session(session_id)
        .await
        .unwrap()
        .remove(0);
    let turns = state.storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(turns[0].state, TurnState::Failed);
    assert_subsequent_turn_is_not_blocked(&state, session_id).await;
}

#[tokio::test]
async fn failed_construction_is_only_announced_after_storage_recovers() {
    let storage = Arc::new(MockStorage::new());
    storage.fail_turn_state_writes();
    let (state, session_id) = make_state_with_storage(Vec::new(), Arc::clone(&storage)).await;
    let thread = crate::thread_selection::resolve_thread_for_session(
        state.storage.as_ref(),
        session_id,
        None,
    )
    .await
    .unwrap();
    let (listener, mut events) = mpsc::unbounded_channel();
    state.listen_to_session(session_id, listener).await;
    let input = TurnInput::text("invalid configuration");
    let Ok((turn, owner)) =
        crate::turn::claim_person_turn(&state, session_id, Some(thread.id), &input).await
    else {
        panic!("the submitted turn should be admitted")
    };
    let id = turn.id;
    let result = crate::turn::process_turn_with_existing_turn(
        &state,
        session_id,
        Some(thread.id),
        input,
        None,
        Some(serde_json::json!({"type":17})),
        None,
        None,
        crate::turn::TurnAuthority::Owned(owner),
        TurnAttendance::Attended,
    )
    .await;
    assert!(result.is_err());
    assert_eq!(
        storage.get_turn(id).await.unwrap().unwrap().state,
        TurnState::Pending
    );
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event,
            ServerEvent::Error { .. } | ServerEvent::TurnFailed { .. }
        ))
    );
    storage.allow_turn_state_writes();
    tokio::time::timeout(crate::test_support::HANG_BOUND, async {
        loop {
            if let ServerEvent::TurnFailed { message, .. } = events.recv().await.unwrap() {
                let recorded = storage.get_turn(id).await.unwrap().unwrap();
                assert_eq!(recorded.state, TurnState::Failed);
                assert_eq!(recorded.failure_message.as_deref(), Some(message.as_str()));
                assert!(!message.contains("injected"));
                break;
            }
        }
    })
    .await
    .expect("the view sees the failure after recovery");
}

#[tokio::test]
async fn failed_agent_build_marks_turn_failed_and_leaves_thread_usable() {
    let chunks = vec![
        StreamChunk::Delta {
            content: "Recovered".to_string(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (state, session_id) = make_state_with_session(chunks).await;
    let (tx, mut rx) = mpsc::unbounded_channel();

    let malformed_schema = serde_json::json!({"type": 17});
    let error = process_turn(
        &state,
        session_id,
        None,
        "First attempt".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        Some(malformed_schema),
    )
    .await
    .expect_err("malformed output schema must fail agent construction");
    assert!(error.to_string().contains("agent construction failed"));
    assert!(matches!(
        crate::test_support::next_after_the_request(&mut rx).await,
        Some(ServerEvent::Error { code, .. }) if code == "agent_construction_error"
    ));
    assert!(
        !state.session_is_occupied(session_id).await,
        "failed construction must release the in-memory turn guard"
    );

    let thread = state
        .storage
        .list_by_session(session_id)
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let turns = state.storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].state, TurnState::Failed);

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        Some(thread.id),
        "Second attempt".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("the same thread must accept a later valid turn");

    let turns = state.storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].state, TurnState::Failed);
    assert_eq!(turns[1].state, TurnState::Completed);
}

/// A request the gateway could not construct is a failed turn like any
/// other: the explanation the person saw live is the one the turn keeps.
#[tokio::test]
async fn a_request_construction_failure_keeps_its_explanation_on_the_turn() {
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    let (tx, mut rx) = mpsc::unbounded_channel();

    let _ = process_turn(
        &state,
        session_id,
        None,
        "First attempt".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        Some(serde_json::json!({"type": 17})),
    )
    .await
    .expect_err("malformed output schema must fail agent construction");
    let Some(ServerEvent::Error { code, message }) =
        crate::test_support::next_after_the_request(&mut rx).await
    else {
        panic!("the failure must reach the person live");
    };
    assert_eq!(code, "agent_construction_error");

    let thread = state
        .storage
        .list_by_session(session_id)
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let turns = state.storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(turns[0].state, TurnState::Failed);
    assert_eq!(
        turns[0].failure_message.as_deref(),
        Some(message.as_str()),
        "the turn must keep the explanation the person saw"
    );
}

#[tokio::test]
async fn settlement_schema_exhaustion_keeps_streamed_reply_and_reason_in_history() {
    let mut rounds = vec![vec![
        StreamChunk::Delta {
            content: "I will use echo. ".into(),
        },
        StreamChunk::ToolUse {
            call_id: "echo-before-schema-failure".into(),
            name: "echo".into(),
            arguments: serde_json::json!({"text": "echoed"}),
        },
    ]];
    rounds.extend(
        ["bad one ", "bad two ", "bad three ", "bad four"].map(|content| {
            vec![StreamChunk::Delta {
                content: content.into(),
            }]
        }),
    );
    let (state, session_id) = make_state_with_tools(rounds).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Return JSON",
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        Some(serde_json::json!({"type":"object", "required":["answer"]})),
    )
    .await
    .unwrap();

    let reply = read_failed_reply(&state, session_id, &mut rx).await;
    assert_eq!(
        reply.content,
        "I will use echo. bad one bad two bad three bad four"
    );
    let calls: Vec<_> = reply.tool_calls().collect();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].call_id, "echo-before-schema-failure");
    let reason = reply
        .failure_message
        .expect("schema exhaustion must persist its reason");
    assert_eq!(
        reason,
        "Structured output validation failed after 4 attempts: no JSON found in response"
    );
    let poll = crate::handlers::turns::get_turn(
        axum::extract::State(state.clone()),
        crate::error::Path(reply.turn_id.unwrap()),
    )
    .await
    .unwrap();
    let body = axum::body::to_bytes(poll.into_body(), usize::MAX)
        .await
        .unwrap();
    let poll: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(poll["failure_message"], reason);
}

/// The client that sent a refused request learns what it became — the message
/// as recorded, with its turn and cause — since no live event names a turn
/// that ended before any reply.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_request_tells_its_client_what_was_recorded() {
    let root = tempfile::tempdir().unwrap();
    let (state, session_id) = make_state_with_storage_and_root(
        vec![],
        Arc::new(MockStorage::new()),
        Some(root.path().to_path_buf()),
    )
    .await;
    let agent_dir = ScopeLocation::General.agent_dir(root.path(), "gateway");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(agent_dir.join("config.toml"), "not valid toml =").unwrap();
    let (listener, mut events) = mpsc::unbounded_channel();
    state.listen_to_session(session_id, listener).await;
    let client_id = Uuid::new_v4();

    let error = process_person_turn(
        &state,
        session_id,
        None,
        TurnInput::text("Hello").with_client_id(Some(client_id)),
    )
    .await
    .expect_err("an unreadable agent configuration refuses the turn");

    let settled = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            ServerEvent::RequestRecorded {
                session_id: settled_session,
                message,
            } => Some((settled_session, message.client_id, message)),
            _ => None,
        })
        .expect("the client learns what its request became");
    assert_eq!((settled.0, settled.1), (session_id, Some(client_id)));
    assert_eq!(settled.2.content, "Hello");
    assert!(settled.2.turn_id.is_some());
    assert_eq!(settled.2.failure_message, Some(error.to_string()));
}

/// A request admitted and then failed by its provider ends without a reply
/// as well: its client learns the recorded message, turn and cause.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_its_provider_failed_tells_its_client_what_was_recorded() {
    let (state, session_id) = make_state_with_session(vec![StreamChunk::Error {
        message: "provider overloaded".to_string(),
    }])
    .await;
    let (listener, mut events) = mpsc::unbounded_channel();
    state.listen_to_session(session_id, listener).await;
    let client_id = Uuid::new_v4();

    process_person_turn(
        &state,
        session_id,
        None,
        TurnInput::text("Hello").with_client_id(Some(client_id)),
    )
    .await
    .expect("the provider's failure ends the turn, not the request");

    let message = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            ServerEvent::RequestRecorded { message, .. }
                if message.client_id == Some(client_id) =>
            {
                Some(message)
            }
            _ => None,
        })
        .last()
        .expect("the client learns what its request became");
    assert_eq!(message.content, "Hello");
    assert!(message.turn_id.is_some());
    assert!(
        message
            .failure_message
            .as_deref()
            .is_some_and(|cause| cause.contains("provider overloaded")),
        "{:?}",
        message.failure_message
    );
}

/// A person's message refused at admission — here by an agent configuration
/// file that cannot be read — reads after a reload as it did live: the
/// message stays in the conversation with its picture, and its turn carries
/// the cause.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_refused_at_admission_keeps_the_message_and_its_cause() {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_storage_and_root(
        vec![],
        Arc::clone(&storage),
        Some(root.path().to_path_buf()),
    )
    .await;
    let agent_dir = ScopeLocation::General.agent_dir(root.path(), "gateway");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(agent_dir.join("config.toml"), "not valid toml =").unwrap();

    let (listener, mut events) = mpsc::unbounded_channel();
    state.listen_to_session(session_id, listener).await;
    let picture = MessageAttachment::ImageUrl {
        url: "data:image/png;base64,aGVsbG8=".into(),
    };
    let client_id = Uuid::new_v4();
    let error = process_person_turn(
        &state,
        session_id,
        None,
        TurnInput::with_attachments("Hello", vec![picture.clone()]).with_client_id(Some(client_id)),
    )
    .await
    .expect_err("an unreadable agent configuration refuses the turn");
    let announced = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            ServerEvent::RequestRecorded { message, .. }
                if message.client_id == Some(client_id) =>
            {
                Some(message)
            }
            _ => None,
        })
        .expect("the view hears that its message is kept");
    assert_eq!(announced.attachments, vec![picture.clone()]);

    let thread = crate::thread_selection::resolve_thread_for_session(
        state.storage.as_ref(),
        session_id,
        None,
    )
    .await
    .unwrap();
    let messages = state
        .storage
        .list_messages_by_thread(thread.id)
        .await
        .unwrap();
    assert_eq!(messages.len(), 1, "the person's message is kept");
    let view = crate::service::recorded_message_view(state.storage.as_ref(), messages[0].clone())
        .await
        .unwrap();
    assert_eq!(view.role, "user");
    assert_eq!(view.content, "Hello");
    assert_eq!(view.attachments, vec![picture]);
    assert_eq!(
        view.turn_state,
        Some(swage_protocol::client::conversation::TurnState::Failed)
    );
    assert_eq!(view.failure_message, Some(error.to_string()));
    assert!(state.occupied_sessions().await.is_empty());

    // Once the file is mended, the next turn's request leaves the refused
    // input out: it never passed admission or the inbound hooks.
    std::fs::remove_file(agent_dir.join("config.toml")).unwrap();
    let (provider, captured) = CapturingMultiRoundProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "Hi".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]]);
    let (state, _) = make_state_with_provider_and_root(
        Arc::new(provider),
        Arc::clone(&storage),
        Some(root.path().to_path_buf()),
    )
    .await;
    process_person_turn(&state, session_id, None, TurnInput::text("Again"))
        .await
        .expect("the mended configuration admits the next turn");
    let requests = captured.lock().unwrap();
    let sent: Vec<String> = requests[0]
        .messages
        .iter()
        .filter(|message| message.role() == Role::User)
        .map(ChatMessage::text_content)
        .collect();
    assert!(sent.iter().any(|text| text.contains("Again")), "{sent:?}");
    assert!(!sent.iter().any(|text| text.contains("Hello")), "{sent:?}");
    assert!(
        !requests[0]
            .messages
            .iter()
            .any(|message| message.carries_images()),
        "the refused picture is no part of the next request"
    );
}

/// The same test command can pass after a repair and fail again on later work.
#[derive(Default)]
struct Check {
    attempts: std::sync::atomic::AtomicUsize,
    passes: &'static [usize],
}

#[async_trait]
impl Tool for Check {
    fn name(&self) -> &str {
        "failing_check"
    }

    fn description(&self) -> &str {
        "Runs a check."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {"same": {"type": "string"}}})
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        let attempt = self
            .attempts
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        if self.passes.contains(&attempt) {
            return Ok(serde_json::json!({"passed":true}));
        }
        Err(swage_core::ToolError::ExecutionFailed {
            name: self.name().into(),
            message: "the check failed".into(),
        })
    }
}

/// What a turn that asks for `tool` four times with the same arguments,
/// and then would reply, leaves behind under the bound `limit`.
struct RepeatedCalls {
    state: TurnState,
    provider_rounds: usize,
    reply: Option<swage_protocol::client::conversation::MessageView>,
}

async fn repeat_the_same_call(
    tool: &str,
    attendance: TurnAttendance,
    limit: usize,
    tools: Vec<Arc<dyn Tool>>,
) -> RepeatedCalls {
    repeat_a_call(
        tool,
        attendance,
        limit,
        tools,
        |_| serde_json::json!({"same":"arguments"}),
    )
    .await
}

/// As `repeat_the_same_call`, with round `n`'s arguments `arguments(n)`.
async fn repeat_a_call(
    tool: &str,
    attendance: TurnAttendance,
    limit: usize,
    tools: Vec<Arc<dyn Tool>>,
    arguments: impl Fn(usize) -> serde_json::Value,
) -> RepeatedCalls {
    let _home = SwageHomeGuard::new();
    let rounds = (0..4)
        .map(|n| {
            vec![
                StreamChunk::Delta {
                    content: format!("Trying the tool ({n}). "),
                },
                StreamChunk::ToolUse {
                    call_id: format!("failure-{n}"),
                    name: tool.into(),
                    arguments: arguments(n),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ]
        })
        .chain(std::iter::once(vec![
            StreamChunk::Delta {
                content: "finished despite failures".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]))
        .collect();
    let (provider, captured) = CapturingMultiRoundProvider::new(rounds);
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::new(provider),
        storage.clone(),
        Some(_home.path().to_path_buf()),
    )
    .await;
    let mut config = state.active_config();
    config.runtime.tools.max_identical_failures = u32::try_from(limit).unwrap();
    std::fs::write(
        _home.path().join("config.toml"),
        toml::to_string(&swage_config::PartialConfig::from(config)).unwrap(),
    )
    .unwrap();
    let config = swage_config::load_resolved_config_from(
        _home.path(),
        &swage_core::ScopeLocation::General,
        "default",
    )
    .unwrap();
    state.replace_runtime(
        config,
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(tools),
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let _ = process_turn_with_composition(
        &state,
        session_id,
        None,
        "Try the call".to_string(),
        Some(crate::turn_queue::TurnEventReader::new(
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        attendance,
        DispatchContextComposition::default(),
        None,
    )
    .await;
    let thread = storage.list_by_session(session_id).await.unwrap().remove(0);
    let turn = storage
        .list_turns_by_thread(thread.id)
        .await
        .unwrap()
        .remove(0);
    let reply = if turn.state == TurnState::Failed {
        Some(read_failed_reply(&state, session_id, &mut rx).await)
    } else {
        None
    };
    let provider_rounds = captured.lock().unwrap().len();
    RepeatedCalls {
        state: turn.state,
        provider_rounds,
        reply,
    }
}

fn assert_ended_at_bound(outcome: &RepeatedCalls, limit: usize, says: &str) {
    assert_eq!(
        outcome.state,
        TurnState::Failed,
        "the same failing call must end the turn at {limit}"
    );
    assert_eq!(
        outcome.provider_rounds, limit,
        "no further provider round after the bound"
    );
    let reply = outcome.reply.as_ref().expect("a failed turn's reply");
    assert!(reply.content.starts_with("Trying the tool (0). "));
    let failure = reply.failure_message.as_deref().unwrap();
    assert!(failure.contains(says), "{failure}");
    assert_eq!(reply.tool_calls().count(), limit);
    for (n, call) in reply.tool_calls().enumerate() {
        assert_eq!(call.call_id, format!("failure-{n}"));
        assert_eq!(call.status.as_deref(), Some("error"));
    }
}

/// The failure names what the last call answered, not only that it failed.
fn assert_last_result_shown(outcome: &RepeatedCalls, result: &str) {
    let reply = outcome.reply.as_ref().expect("a failed turn's reply");
    let failure = reply.failure_message.as_deref().unwrap();
    let (_, last) = failure
        .split_once("The last ")
        .unwrap_or_else(|| panic!("no last result in {failure}"));
    assert!(last.contains(result), "{failure}");
}

#[tokio::test]
async fn settlement_identical_failure_bound_ends_unattended_turn_with_cause() {
    for limit in [1, 2] {
        let outcome = repeat_the_same_call(
            "unavailable_tool",
            TurnAttendance::Unattended,
            limit,
            vec![],
        )
        .await;
        assert_ended_at_bound(&outcome, limit, "`unavailable_tool` was refused");
        assert_last_result_shown(&outcome, "`unavailable_tool` is not available");
    }
}

#[tokio::test]
async fn a_passing_check_gives_an_unattended_agent_fresh_attempts() {
    let outcome = repeat_the_same_call(
        "failing_check",
        TurnAttendance::Unattended,
        3,
        vec![Arc::new(Check {
            passes: &[3],
            ..Default::default()
        })],
    )
    .await;
    assert_eq!(outcome.state, TurnState::Completed);
    assert_eq!(outcome.provider_rounds, 5);
}

#[tokio::test]
async fn alternating_broken_commands_still_ends_an_unattended_turn() {
    let outcome = repeat_a_call(
        "failing_check",
        TurnAttendance::Unattended,
        2,
        vec![Arc::new(Check::default())],
        |n| serde_json::json!({"same": if n % 2 == 0 { "first" } else { "second" }}),
    )
    .await;
    assert_ended_at_bound(&outcome, 3, "failed twice");
}

#[tokio::test]
async fn an_unattended_turn_ends_when_a_call_that_ran_keeps_failing() {
    let outcome = repeat_the_same_call(
        "failing_check",
        TurnAttendance::Unattended,
        2,
        vec![Arc::new(Check::default())],
    )
    .await;
    assert_ended_at_bound(
        &outcome,
        2,
        "Stopped after `failing_check` failed twice with the same arguments. The last call's result: ",
    );
    assert_last_result_shown(&outcome, "the check failed");
}

/// A person watching a turn cannot tell a model correcting a refused call
/// from one that will never stop, so an attended turn ends at the same
/// bound when the same call keeps being refused without running, and says
/// what was refused.
#[tokio::test]
async fn an_attended_turn_ends_when_the_same_call_keeps_being_refused() {
    for limit in [1, 3] {
        let outcome =
            repeat_the_same_call("unavailable_tool", TurnAttendance::Attended, limit, vec![]).await;
        let times = if limit == 1 { "once" } else { "3 times" };
        assert_ended_at_bound(
            &outcome,
            limit,
            &format!(
                "Stopped after `unavailable_tool` was refused {times} for the same arguments without running. The last refusal: "
            ),
        );
        assert_last_result_shown(&outcome, "`unavailable_tool` is not available");
    }
}

/// Arguments whose keys arrive in another order, at the top or inside a
/// nested object, are the same arguments, so the turn ends at the bound
/// however the model orders them.
#[tokio::test]
async fn the_same_arguments_in_another_key_order_count_as_the_same_call() {
    let outcome = repeat_a_call(
        "unavailable_tool",
        TurnAttendance::Attended,
        3,
        vec![],
        |n| {
            if n % 2 == 0 {
                serde_json::json!({"path": "stock.txt", "start_line": 1, "window": {"from": 1, "to": 2}})
            } else {
                serde_json::json!({"window": {"to": 2, "from": 1}, "start_line": 1, "path": "stock.txt"})
            }
        },
    )
    .await;
    assert_ended_at_bound(
        &outcome,
        3,
        "Stopped after `unavailable_tool` was refused 3 times for the same arguments",
    );
}

/// A call that ran and failed may fairly be run again once the work it
/// checks has changed, and a person is there to stop it, so an attended
/// turn goes on past the bound.
#[tokio::test]
async fn an_attended_turn_goes_on_when_a_call_that_ran_keeps_failing() {
    let outcome = repeat_the_same_call(
        "failing_check",
        TurnAttendance::Attended,
        2,
        vec![Arc::new(Check::default())],
    )
    .await;
    assert_eq!(outcome.state, TurnState::Completed);
    assert_eq!(
        outcome.provider_rounds, 5,
        "every round the provider offered"
    );
}

/// Every failed state the store was given carried its reason as it was
/// written, and the session's one turn ended failed.
async fn assert_failed_with_its_reason(storage: &MockStorage, session_id: Uuid) {
    let thread = storage.list_by_session(session_id).await.unwrap().remove(0);
    let turns = storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(turns[0].state, TurnState::Failed);
    assert!(
        turns[0].failure_message.is_some(),
        "the turn keeps its cause"
    );
    for write in storage.terminal_writes() {
        assert!(
            write.state != TurnState::Failed || write.failure_message.is_some(),
            "a turn was failed before its reason was recorded"
        );
    }
}

fn streamed_reply() -> Vec<StreamChunk> {
    vec![
        StreamChunk::Delta {
            content: "An answer".to_string(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]
}

/// A storage write the agent cannot make ends its turn with that error as
/// the cause.
#[tokio::test]
async fn a_reply_the_agent_cannot_record_fails_its_turn_with_the_cause() {
    let storage = Arc::new(MockStorage::new());
    storage.fail_append_message_at(2);
    let (state, session_id) = make_state_with_storage(streamed_reply(), Arc::clone(&storage)).await;
    let (tx, _rx) = mpsc::unbounded_channel();
    let _ = process_turn(
        &state,
        session_id,
        None,
        "message".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await;

    assert_failed_with_its_reason(&storage, session_id).await;
}

/// A turn whose audit record is lost, and whose loss cannot be recorded
/// either, is failed with that account as its reason.
#[tokio::test]
async fn a_turn_whose_record_is_lost_is_failed_with_why() {
    let storage = Arc::new(MockStorage::new());
    storage.fail_snapshot_writes();
    storage.fail_audit_writes();
    let (state, session_id) = make_state_with_storage(streamed_reply(), Arc::clone(&storage)).await;
    let (tx, _rx) = mpsc::unbounded_channel();
    let _ = process_turn(
        &state,
        session_id,
        None,
        "message".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await;

    assert_failed_with_its_reason(&storage, session_id).await;
}

/// No reader of the store found a turn of the session failed without why:
/// a failure whose reason could not be kept leaves the turn unfailed.
async fn assert_never_failed_without_why(storage: &MockStorage, session_id: Uuid) {
    for write in storage.terminal_writes() {
        assert!(
            write.state != TurnState::Failed || write.failure_message.is_some(),
            "a turn was failed before its reason was recorded"
        );
    }
    let thread = storage.list_by_session(session_id).await.unwrap().remove(0);
    for turn in storage.list_turns_by_thread(thread.id).await.unwrap() {
        assert!(
            turn.state != TurnState::Failed || turn.failure_message.is_some(),
            "a turn reads failed without why"
        );
    }
}

/// A provider failure whose reason the store refuses to keep does not
/// leave the turn reading failed without why.
#[tokio::test]
async fn a_provider_failure_whose_reason_cannot_be_kept_is_not_read_as_failed() {
    let storage = Arc::new(MockStorage::new());
    storage.fail_failure_message_writes();
    let (state, session_id) = make_state_with_storage(
        vec![StreamChunk::Error {
            message: "provider refused".to_string(),
        }],
        Arc::clone(&storage),
    )
    .await;
    let (tx, _rx) = mpsc::unbounded_channel();
    let _ = process_turn(
        &state,
        session_id,
        None,
        "Hi".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await;

    assert_never_failed_without_why(&storage, session_id).await;
}

/// A turn refused at admission whose reason the store refuses to keep does
/// not leave the turn reading failed without why.
#[tokio::test]
async fn an_admission_refusal_whose_reason_cannot_be_kept_is_not_read_as_failed() {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(MockStorage::new());
    storage.fail_failure_message_writes();
    let (state, session_id) = make_state_with_storage_and_root(
        vec![],
        Arc::clone(&storage),
        Some(root.path().to_path_buf()),
    )
    .await;
    let agent_dir = ScopeLocation::General.agent_dir(root.path(), "gateway");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(agent_dir.join("config.toml"), "not valid toml =").unwrap();

    let _ = process_person_turn(&state, session_id, None, TurnInput::text("Hello")).await;

    assert_never_failed_without_why(&storage, session_id).await;
}

/// A brief nobody typed, a delegated task or a schedule's, reads as running
/// in a view that is open on it until that view is told how its turn ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_brief_is_sent_again_to_the_views_showing_it() {
    for origin in [
        swage_storage::MessageOrigin::Delegation,
        swage_storage::MessageOrigin::Schedule,
    ] {
        let (state, session_id) = make_state_with_session(vec![]).await;
        let thread = crate::thread_selection::resolve_thread_for_session(
            state.storage.as_ref(),
            session_id,
            None,
        )
        .await
        .unwrap();
        let turn_id = crate::automated_turn::create_placeholder_turn(
            &state,
            session_id,
            "gateway",
            "Look into it",
        )
        .await
        .unwrap();
        state
            .storage
            .append_message_with_history(
                swage_storage::model::AppendMessage {
                    client_id: None,
                    thread_id: thread.id,
                    attachments: Vec::new(),
                    turn_id: Some(turn_id),
                    role: Role::User,
                    origin,
                    delivered: false,
                    content: "Look into it".into(),
                    agent_id: "gateway".into(),
                },
                swage_storage::MessageHistory::TranscriptOnly,
            )
            .await
            .unwrap();
        state
            .storage
            .update_turn_state(turn_id, TurnState::Cancelled)
            .await
            .unwrap();
        let (listener, mut events) = mpsc::unbounded_channel();
        state.listen_to_session(session_id, listener).await;

        publish_recorded_ending(&state, session_id, turn_id, true).await;

        let message = std::iter::from_fn(|| events.try_recv().ok())
            .find_map(|event| match event {
                ServerEvent::MessageAppended { message, .. } => Some(message),
                _ => None,
            })
            .expect("the open view learns that the turn was stopped");
        assert_eq!(message.origin, origin);
        assert_eq!(
            message.turn_state,
            Some(swage_protocol::client::conversation::TurnState::Cancelled)
        );
    }
}
