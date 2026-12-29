use std::time::Duration;

use async_trait::async_trait;
use swage_core::StreamChunk;
use swage_hook::{Hook, HookRegistration};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewThread, ThreadState};
use swage_storage::store::{ApprovalStore, SessionStore, ThreadStore, TopicStore, TurnStore};
use tokio::sync::Notify;

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    EmptyPendingProvider, INTERRUPTED_PARTIAL, MockStorage, MultiRoundMockProvider,
    PendingFinalRoundProvider, PendingProvider, make_state_with_tool_provider,
    make_state_with_tools,
};

struct PausingPostToolHook {
    reached: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Hook for PausingPostToolHook {
    fn name(&self) -> &str {
        "pause-post-tool"
    }

    async fn execute(&self, event: &HookEvent) -> HookOutcome {
        if matches!(event, HookEvent::PostToolUse { .. }) {
            self.reached.notify_one();
            self.release.notified().await;
        }
        HookOutcome::Continue
    }
}

struct ApprovePreToolHook;

#[async_trait]
impl Hook for ApprovePreToolHook {
    fn name(&self) -> &str {
        "approve-pre-tool"
    }

    async fn execute(&self, event: &HookEvent) -> HookOutcome {
        if matches!(event, HookEvent::PreToolUse { .. }) {
            HookOutcome::RequestApproval {
                prompt: "Approve the test tool".to_string(),
                context: None,
                timeout: None,
            }
        } else {
            HookOutcome::Continue
        }
    }
}

#[tokio::test]
async fn cancelled_turn_stores_partial_and_marks_cancelled() {
    let storage = Arc::new(MockStorage::new());

    let topic = storage.general_scope().await.expect("create default topic");

    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session");
    let session_id = session.id;

    ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create default thread");

    let state = Arc::new(AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(PendingProvider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    ));

    let (tx, mut rx) = mpsc::unbounded_channel();

    let state_clone = Arc::clone(&state);
    let handle = tokio::spawn(async move {
        process_turn(
            &state_clone,
            session_id,
            None,
            "Hi".to_string(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });

    loop {
        match rx.recv().await.expect("partial token should be emitted") {
            ServerEvent::Token { content } => {
                assert_eq!(content, INTERRUPTED_PARTIAL);
                break;
            }
            _ => continue,
        }
    }

    cancel_turn(&state, session_id)
        .await
        .expect("cancel should succeed");

    handle
        .await
        .expect("task should not panic")
        .expect("process_turn ok");

    let events: Vec<ServerEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::Cancelled { .. })),
        "expected Cancelled event"
    );

    // Verify turn is Interrupted in storage.
    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let thread_id = threads[0].id;
    let turns = state.storage.list_turns_by_thread(thread_id).await.unwrap();
    assert_eq!(turns[0].state, TurnState::Cancelled);
    assert_eq!(
        turns[0].assistant_response.as_deref(),
        Some(INTERRUPTED_PARTIAL)
    );

    let conversation = crate::service::ConversationService::new(
        Arc::clone(&state.storage),
        Arc::clone(&state.topic_store),
    )
    .get_conversation(session_id)
    .await
    .expect("reload-shaped conversation read should succeed");
    assert_eq!(conversation.messages.len(), 2, "user and partial assistant");
    assert_eq!(conversation.messages[1].role, "assistant");
    assert_eq!(conversation.messages[1].content, INTERRUPTED_PARTIAL);
    assert_eq!(
        conversation.messages[1].turn_state,
        Some(swage_protocol::client::conversation::TurnState::Cancelled)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_reports_interruption_live_and_in_the_reloaded_conversation() {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session_id = storage
        .create_session(new_session(topic.id))
        .await
        .unwrap()
        .id;
    ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(PendingProvider),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let running_state = state.clone();
    let handle = tokio::spawn(async move {
        process_turn(
            &running_state,
            session_id,
            None,
            "Hi",
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !matches!(
            rx.recv().await.expect("turn event"),
            ServerEvent::Token { .. }
        ) {}
    })
    .await
    .unwrap();
    crate::shutdown::shutdown_active_turns(&state).await;
    handle.await.unwrap().unwrap();

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ServerEvent::Cancelled { .. }))
    );
    let live_reason = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::Error { code, message } if code == "gateway_shutdown" => {
                Some(message.as_str())
            }
            _ => None,
        })
        .unwrap();
    let conversation = crate::service::ConversationService::new(storage.clone(), storage.clone())
        .get_conversation(session_id)
        .await
        .unwrap();
    let partial = conversation.messages.last().unwrap();
    assert_eq!(partial.content, INTERRUPTED_PARTIAL);
    assert_eq!(
        partial.turn_state,
        Some(swage_protocol::client::conversation::TurnState::Interrupted)
    );
    assert_eq!(partial.failure_message.as_deref(), Some(live_reason));
    let turn = storage
        .get_turn(partial.turn_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(turn.failure_message.as_deref(), Some(live_reason));
}

/// The person can answer after a restart what a turn was waiting on as the
/// gateway stopped, and the work goes on from their answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_that_waited_as_the_gateway_stopped_goes_on_from_the_answer() {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let session_id = session.id;
    let thread = ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id,
            agent_id: session.agent_id,
        },
    )
    .await
    .unwrap();
    let gateway = |rounds| {
        AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(MultiRoundMockProvider::new(rounds)),
            crate::test_support::sandboxed_turn_config(),
            crate::tool::ToolDispatcher::allow_all(vec![
                Arc::new(crate::test_support::echo_tool()) as Arc<dyn crate::tool::Tool>,
            ]),
            None,
        )
    };
    let mut state = gateway(vec![vec![
        StreamChunk::ToolUse {
            call_id: "asks".into(),
            name: "echo".into(),
            arguments: serde_json::json!({ "text": "gated" }),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]]);
    let mut hooks = HookRegistry::new();
    hooks.register(HookRegistration::new(Arc::new(ApprovePreToolHook)));
    state.hook_registry = Some(Arc::new(hooks));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let running = state.clone();
    let turn = tokio::spawn(async move {
        process_turn(
            &running,
            session_id,
            None,
            "Use the gated tool",
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });
    let asked = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let ServerEvent::ApprovalRequired { approval_id, .. } =
                rx.recv().await.expect("the person is asked")
            {
                break approval_id;
            }
        }
    })
    .await
    .unwrap();
    crate::shutdown::shutdown_active_turns(&state).await;
    turn.await.unwrap().unwrap();
    let question = storage.get_approval(asked).await.unwrap().unwrap();
    assert_eq!(question.state, swage_storage::ApprovalState::Pending);

    let restarted = gateway(vec![vec![
        StreamChunk::Delta {
            content: "Went on.".into(),
        },
        StreamChunk::Done {
            finish_reason: Some(swage_core::FinishReason::Stop),
        },
    ]]);
    crate::question::in_words::answer(&restarted, session_id, None, "yes", None)
        .await
        .unwrap()
        .expect("the question takes the answer");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let turns = storage.list_turns_by_thread(thread.id).await.unwrap();
            if turns.iter().any(|turn| {
                turn.state == swage_storage::TurnState::Completed
                    && turn.assistant_response.as_deref() == Some("Went on.")
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the work goes on from the answer");
}

/// Shutdown does not end a turn ahead of its reply: when the store refuses
/// the turn's own ending, the turn is never read as a clean interruption
/// without the reply it lost, but as a turn whose record is incomplete.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_turn_whose_reply_cannot_be_kept_says_its_record_is_incomplete() {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session_id = storage
        .create_session(new_session(topic.id))
        .await
        .unwrap()
        .id;
    let thread_id = ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap()
    .id;
    storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER refuse_reply BEFORE INSERT ON messages
                 WHEN NEW.role = 'assistant'
                 BEGIN SELECT RAISE(FAIL, 'reply write failure'); END;",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(PendingProvider),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let running_state = state.clone();
    let handle = tokio::spawn(async move {
        process_turn(
            &running_state,
            session_id,
            None,
            "Hi",
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !matches!(
            rx.recv().await.expect("turn event"),
            ServerEvent::Token { .. }
        ) {}
    })
    .await
    .unwrap();
    crate::shutdown::shutdown_active_turns(&state).await;
    let _ = handle.await.unwrap();

    let turn = storage.list_turns_by_thread(thread_id).await.unwrap()[0].clone();
    assert_ne!(turn.state, TurnState::Interrupted, "{turn:?}");
    assert_eq!(turn.assistant_response, None);
    assert!(
        turn.failure_message
            .as_deref()
            .is_some_and(|reason| reason.contains("reply write failure")),
        "{turn:?}"
    );
}

#[tokio::test]
async fn cancelled_turn_without_partial_stores_no_assistant_response() {
    let storage = Arc::new(MockStorage::new());
    let topic = storage.general_scope().await.expect("create default topic");
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session");
    let session_id = session.id;

    ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create default thread");

    let stream_polled = Arc::new(Notify::new());
    let state = Arc::new(AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(EmptyPendingProvider {
            stream_polled: Arc::clone(&stream_polled),
        }) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    ));
    let (tx, _rx) = mpsc::unbounded_channel();
    let state_clone = Arc::clone(&state);
    let handle = tokio::spawn(async move {
        process_turn(
            &state_clone,
            session_id,
            None,
            "Hi".to_string(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });

    stream_polled.notified().await;
    cancel_turn(&state, session_id)
        .await
        .expect("cancel should succeed");
    handle
        .await
        .expect("task should not panic")
        .expect("process_turn ok");

    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let turns = state
        .storage
        .list_turns_by_thread(threads[0].id)
        .await
        .unwrap();
    assert_eq!(turns[0].state, TurnState::Cancelled);
    assert_eq!(turns[0].assistant_response, None);

    let conversation = crate::service::ConversationService::new(
        Arc::clone(&state.storage),
        Arc::clone(&state.topic_store),
    )
    .get_conversation(session_id)
    .await
    .expect("reload-shaped conversation read should succeed");
    assert_eq!(conversation.messages.len(), 1, "only the user message");
    assert_eq!(conversation.messages[0].role, "user");
}

const COMPLETED_ROUND_PARTIAL: &str = "Text shown before the tool calls.";

const LATER_ROUND_PARTIAL: &str = " Text shown during the next response.";

#[tokio::test]
async fn cancelled_before_next_tool_persists_completed_round_text() {
    let rounds = vec![vec![
        StreamChunk::Delta {
            content: COMPLETED_ROUND_PARTIAL.into(),
        },
        StreamChunk::ToolUse {
            call_id: "first".into(),
            name: "echo".into(),
            arguments: serde_json::json!({ "text": "first" }),
        },
        StreamChunk::ToolUse {
            call_id: "second".into(),
            name: "echo".into(),
            arguments: serde_json::json!({ "text": "second" }),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]];
    let (mut state, session_id) = make_state_with_tools(rounds).await;
    let hook_reached = Arc::new(Notify::new());
    let hook_release = Arc::new(Notify::new());
    let mut hook_registry = HookRegistry::new();
    hook_registry.register(HookRegistration::new(Arc::new(PausingPostToolHook {
        reached: Arc::clone(&hook_reached),
        release: Arc::clone(&hook_release),
    })));
    state.hook_registry = Some(Arc::new(hook_registry));
    let state = Arc::new(state);

    let (tx, _rx) = mpsc::unbounded_channel();
    let state_for_turn = Arc::clone(&state);
    let turn_task = tokio::spawn(async move {
        process_turn(
            &state_for_turn,
            session_id,
            None,
            "Use both tools".to_string(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });

    hook_reached.notified().await;
    cancel_turn(&state, session_id)
        .await
        .expect("cancel should succeed while the first tool's post-hook is open");
    hook_release.notify_one();
    turn_task
        .await
        .expect("turn task should not panic")
        .expect("cancelled turn should settle cleanly");

    let conversation = crate::service::ConversationService::new(
        Arc::clone(&state.storage),
        Arc::clone(&state.topic_store),
    )
    .get_conversation(session_id)
    .await
    .expect("reload-shaped conversation read should succeed");
    assert_eq!(conversation.messages.len(), 2, "user and partial assistant");
    assert_eq!(conversation.messages[1].role, "assistant");
    assert_eq!(conversation.messages[1].content, COMPLETED_ROUND_PARTIAL);
    assert_eq!(
        conversation.messages[1].turn_state,
        Some(swage_protocol::client::conversation::TurnState::Cancelled)
    );
}

#[tokio::test]
async fn cancelled_before_next_round_persists_completed_round_text() {
    let rounds = vec![vec![
        StreamChunk::Delta {
            content: COMPLETED_ROUND_PARTIAL.into(),
        },
        StreamChunk::ToolUse {
            call_id: "first".into(),
            name: "echo".into(),
            arguments: serde_json::json!({ "text": "first" }),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]];
    let (mut state, session_id) = make_state_with_tools(rounds).await;
    let hook_reached = Arc::new(Notify::new());
    let hook_release = Arc::new(Notify::new());
    let mut hook_registry = HookRegistry::new();
    hook_registry.register(HookRegistration::new(Arc::new(PausingPostToolHook {
        reached: Arc::clone(&hook_reached),
        release: Arc::clone(&hook_release),
    })));
    state.hook_registry = Some(Arc::new(hook_registry));
    let state = Arc::new(state);

    let (tx, _rx) = mpsc::unbounded_channel();
    let state_for_turn = Arc::clone(&state);
    let turn_task = tokio::spawn(async move {
        process_turn(
            &state_for_turn,
            session_id,
            None,
            "Use one tool".to_string(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });

    hook_reached.notified().await;
    cancel_turn(&state, session_id)
        .await
        .expect("cancel should succeed after the first round's tool completes");
    hook_release.notify_one();
    turn_task
        .await
        .expect("turn task should not panic")
        .expect("cancelled turn should settle cleanly");

    let conversation = crate::service::ConversationService::new(
        Arc::clone(&state.storage),
        Arc::clone(&state.topic_store),
    )
    .get_conversation(session_id)
    .await
    .expect("reload-shaped conversation read should succeed");
    assert_eq!(conversation.messages.len(), 2, "user and partial assistant");
    assert_eq!(conversation.messages[1].role, "assistant");
    assert_eq!(conversation.messages[1].content, COMPLETED_ROUND_PARTIAL);
    assert_eq!(
        conversation.messages[1].turn_state,
        Some(swage_protocol::client::conversation::TurnState::Cancelled)
    );
}

#[tokio::test]
async fn cancelled_during_later_stream_persists_all_accumulated_text() {
    let provider = Arc::new(PendingFinalRoundProvider::new(vec![
        vec![
            StreamChunk::Delta {
                content: COMPLETED_ROUND_PARTIAL.into(),
            },
            StreamChunk::ToolUse {
                call_id: "first".into(),
                name: "echo".into(),
                arguments: serde_json::json!({ "text": "first" }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![StreamChunk::Delta {
            content: LATER_ROUND_PARTIAL.into(),
        }],
    ]));
    let (state, session_id) = make_state_with_tool_provider(provider).await;
    let state = Arc::new(state);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let state_for_turn = Arc::clone(&state);
    let turn_task = tokio::spawn(async move {
        process_turn(
            &state_for_turn,
            session_id,
            None,
            "Use one tool, then continue".to_string(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });

    loop {
        if matches!(
            rx.recv().await.expect("later-round token should be emitted"),
            ServerEvent::Token { content } if content == LATER_ROUND_PARTIAL
        ) {
            break;
        }
    }
    cancel_turn(&state, session_id)
        .await
        .expect("cancel should succeed while the later provider stream is open");
    turn_task
        .await
        .expect("turn task should not panic")
        .expect("cancelled turn should settle cleanly");

    let expected = format!("{COMPLETED_ROUND_PARTIAL}{LATER_ROUND_PARTIAL}");
    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let turns = state
        .storage
        .list_turns_by_thread(threads[0].id)
        .await
        .unwrap();
    assert_eq!(turns[0].state, TurnState::Cancelled);
    assert_eq!(
        turns[0].assistant_response.as_deref(),
        Some(expected.as_str())
    );

    let conversation = crate::service::ConversationService::new(
        Arc::clone(&state.storage),
        Arc::clone(&state.topic_store),
    )
    .get_conversation(session_id)
    .await
    .expect("reload-shaped conversation read should succeed");
    assert_eq!(conversation.messages.len(), 2, "user and partial assistant");
    assert_eq!(conversation.messages[1].role, "assistant");
    assert_eq!(conversation.messages[1].content, expected);
    assert_eq!(
        conversation.messages[1].turn_state,
        Some(swage_protocol::client::conversation::TurnState::Cancelled)
    );
    let thread = ThreadStore::get(&*state.storage, threads[0].id)
        .await
        .expect("thread lookup should succeed")
        .expect("thread should exist");
    assert_eq!(thread.state, ThreadState::Idle);
}

#[tokio::test]
async fn cancelled_hook_approval_persists_completed_round_text() {
    let rounds = vec![vec![
        StreamChunk::Delta {
            content: COMPLETED_ROUND_PARTIAL.into(),
        },
        StreamChunk::ToolUse {
            call_id: "approval".into(),
            name: "echo".into(),
            arguments: serde_json::json!({ "text": "gated" }),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]];
    let (mut state, session_id) = make_state_with_tools(rounds).await;
    let mut hook_registry = HookRegistry::new();
    hook_registry.register(HookRegistration::new(Arc::new(ApprovePreToolHook)));
    state.hook_registry = Some(Arc::new(hook_registry));
    let state = Arc::new(state);

    let (tx, mut rx) = mpsc::unbounded_channel();
    let state_for_turn = Arc::clone(&state);
    let turn_task = tokio::spawn(async move {
        process_turn(
            &state_for_turn,
            session_id,
            None,
            "Use the gated tool".to_string(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });

    let approval_id = loop {
        if let ServerEvent::ApprovalRequired { approval_id, .. } =
            rx.recv().await.expect("approval event should be emitted")
        {
            break approval_id;
        }
    };
    cancel_turn(&state, session_id)
        .await
        .expect("cancel should succeed while hook approval is open");
    turn_task
        .await
        .expect("turn task should not panic")
        .expect("cancelled turn should settle cleanly");

    let question = state
        .storage
        .get_approval(approval_id)
        .await
        .unwrap()
        .expect("the question stays on record");
    assert_eq!(
        (question.state, question.decision_reason.as_deref()),
        (
            swage_storage::ApprovalState::Expired,
            Some(super::STOPPED_BY_PERSON)
        ),
        "a question the person ended with Stop is recorded as stopped by them"
    );

    let conversation = crate::service::ConversationService::new(
        Arc::clone(&state.storage),
        Arc::clone(&state.topic_store),
    )
    .get_conversation(session_id)
    .await
    .expect("reload-shaped conversation read should succeed");
    assert_eq!(conversation.messages.len(), 2, "user and partial assistant");
    assert_eq!(conversation.messages[1].role, "assistant");
    assert_eq!(conversation.messages[1].content, COMPLETED_ROUND_PARTIAL);
    assert_eq!(
        conversation.messages[1].turn_state,
        Some(swage_protocol::client::conversation::TurnState::Cancelled)
    );
}

struct BlockingMockTool {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait::async_trait]
impl crate::tool::Tool for BlockingMockTool {
    fn name(&self) -> &str {
        "block"
    }
    fn description(&self) -> &str {
        "Block until the test releases execution"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": true
        })
    }
    async fn execute(
        &self,
        _arguments: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        self.started.notify_waiters();
        self.release.notified().await;
        Ok(serde_json::json!({"output": "released"}))
    }
}

#[tokio::test]
async fn cancelled_during_tool_dispatch_persists_partial_without_waiting() {
    let round_1 = vec![
        StreamChunk::Delta {
            content: COMPLETED_ROUND_PARTIAL.into(),
        },
        StreamChunk::ToolUse {
            call_id: "call_block".into(),
            name: "block".into(),
            arguments: serde_json::json!({}),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];

    let storage = Arc::new(MockStorage::new());
    let topic = storage.general_scope().await.expect("create default topic");
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session");
    let session_id = session.id;

    ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create default thread");

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MultiRoundMockProvider::new(vec![round_1])) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![Arc::new(BlockingMockTool {
            started: started.clone(),
            release: release.clone(),
        }) as Arc<dyn crate::tool::Tool>]),
        None,
    );

    let (tx, mut rx) = mpsc::unbounded_channel();
    let state = Arc::new(state);
    let worker_state = state.clone();
    let handle = tokio::spawn(async move {
        process_turn(
            &worker_state,
            session_id,
            None,
            "Run block".to_string(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });

    started.notified().await;
    cancel_turn(&state, session_id)
        .await
        .expect("cancel should succeed while tool is running");

    handle
        .await
        .expect("task should not panic")
        .expect("process_turn ok");

    let events: Vec<ServerEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::Cancelled { .. })),
        "expected Cancelled event, got: {events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            ServerEvent::ToolEnd { tool, call_id, status, .. }
            if tool == "block" && call_id == "call_block" && status == "cancelled"
        )),
        "expected cancelled ToolEnd event, got: {events:?}"
    );

    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let thread_id = threads[0].id;
    let turns = state.storage.list_turns_by_thread(thread_id).await.unwrap();
    let calls = state
        .storage
        .list_tool_calls_by_turn(turns[0].id)
        .await
        .unwrap();
    assert_eq!(
        calls[0].status.as_deref(),
        Some("cancelled"),
        "stored call status"
    );
    let replay = super::history::rebuild_thread_history_messages(&*state.storage, thread_id)
        .await
        .unwrap();
    assert!(replay.iter().filter_map(ChatMessage::tool_replay).flatten().any(|part| matches!(part, swage_core::ToolReplayPart::ToolResult { content, .. } if content.contains("cancelled") && !content.contains("did not report"))), "next context must retain cancellation: {replay:?}");
    let readback = crate::service::ConversationService::new(
        Arc::clone(&state.storage),
        Arc::clone(&state.topic_store),
    )
    .get_conversation(session_id)
    .await
    .unwrap();
    assert!(
        readback
            .messages
            .iter()
            .flat_map(|m| m.tool_calls())
            .any(|c| c.status.as_deref() == Some("cancelled")),
        "conversation must retain cancelled status: {readback:?}"
    );
    println!("storage, conversation call readback and next-context cancellation assertions passed");
    assert_eq!(
        turns[0].state.to_string(),
        "cancelled",
        "Stop must cancel the turn"
    );
    let recorded = serde_json::to_value(&calls[0]).unwrap();
    assert_eq!(recorded["execution"]["outcome"], "cancelled");
    assert_eq!(recorded["execution"]["stage"], "started");
    assert_eq!(recorded["execution"]["completion"], "unknown");

    assert_eq!(
        turns[0].assistant_response.as_deref(),
        Some(COMPLETED_ROUND_PARTIAL)
    );

    let conversation = crate::service::ConversationService::new(
        Arc::clone(&state.storage),
        Arc::clone(&state.topic_store),
    )
    .get_conversation(session_id)
    .await
    .expect("reload-shaped conversation read should succeed");
    assert_eq!(conversation.messages.len(), 2, "user and partial assistant");
    assert_eq!(conversation.messages[1].role, "assistant");
    assert_eq!(conversation.messages[1].content, COMPLETED_ROUND_PARTIAL);
    assert_eq!(
        serde_json::to_value(conversation.messages[1].turn_state).unwrap(),
        serde_json::json!("cancelled")
    );

    let thread = ThreadStore::get(&*state.storage, thread_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(thread.state, ThreadState::Idle);

    release.notify_waiters();
}

#[tokio::test]
async fn cancelled_dispatch_with_failed_record_remains_cancelled_and_keeps_cause() {
    let round_1 = vec![
        StreamChunk::Delta {
            content: COMPLETED_ROUND_PARTIAL.into(),
        },
        StreamChunk::ToolUse {
            call_id: "call_block".into(),
            name: "block".into(),
            arguments: serde_json::json!({}),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];

    let storage = Arc::new(MockStorage::new());
    let topic = storage.general_scope().await.expect("create default topic");
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session");
    let session_id = session.id;

    ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create default thread");

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MultiRoundMockProvider::new(vec![round_1])) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![Arc::new(BlockingMockTool {
            started: started.clone(),
            release: release.clone(),
        }) as Arc<dyn crate::tool::Tool>]),
        None,
    );

    let (tx, mut rx) = mpsc::unbounded_channel();
    let state = Arc::new(state);
    let worker_state = state.clone();
    let handle = tokio::spawn(async move {
        process_turn(
            &worker_state,
            session_id,
            None,
            "Run block".to_string(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });

    started.notified().await;
    storage.fail_tool_call_settlement();
    cancel_turn(&state, session_id)
        .await
        .expect("cancel should succeed while tool is running");

    handle
        .await
        .expect("task should not panic")
        .expect("process_turn ok");

    let events: Vec<ServerEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::Cancelled { .. })),
        "expected Cancelled event, got: {events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            ServerEvent::ToolEnd { tool, call_id, status, .. }
            if tool == "block" && call_id == "call_block" && status == "cancelled"
        )),
        "expected cancelled ToolEnd event, got: {events:?}"
    );

    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let thread_id = threads[0].id;
    let turns = state.storage.list_turns_by_thread(thread_id).await.unwrap();
    assert_eq!(
        turns[0].state,
        TurnState::Cancelled,
        "record failure must not replace the stopped turn state"
    );
    assert!(events.iter().any(|event| matches!(event, ServerEvent::Error { message, .. } if message.contains("tool-call settlement refused"))), "record failure must reach the client: {events:?}");
    assert!(
        turns[0]
            .failure_message
            .as_ref()
            .is_some_and(|reason| events.iter().any(
                |event| matches!(event, ServerEvent::Error { message, .. } if message == reason)
            )),
        "the stored failure cause must be one the client actually received: {:?}",
        turns[0].failure_message
    );
    release.notify_waiters();
}
