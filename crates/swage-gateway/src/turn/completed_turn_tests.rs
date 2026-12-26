use swage_agent::fixtures::TraceRecorder;
use swage_core::{FinishReason, StreamChunk};
use swage_storage::store::SessionStore;

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    MockStorage, SwageHomeGuard, make_state_with_capturing_tools, make_state_with_session,
    make_state_with_storage, make_state_with_tools,
};

/// A turn tells every session list that its session changed when it begins
/// and again when it settles, on the work-surface broadcast — so a recent
/// list refetches as the state changes, never on a timer.
#[tokio::test]
async fn a_turn_signals_session_lists_when_it_begins_and_when_it_settles() {
    let _home = SwageHomeGuard::isolate();
    let (state, session_id) = make_state_with_session(vec![StreamChunk::Done {
        finish_reason: None,
    }])
    .await;
    let state = state.with_test_sandbox();
    let mut signals = state.broadcast.subscribe();

    Box::pin(process_turn(
        &state,
        session_id,
        None,
        "Hello",
        mpsc::unbounded_channel().0,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    ))
    .await
    .expect("the turn completes");

    let mut session_signals = 0;
    while let Ok(event) = signals.try_recv() {
        if let ServerEvent::SessionUpdated {
            session_id: signalled,
        } = event
        {
            assert_eq!(signalled, session_id);
            session_signals += 1;
        }
    }
    assert_eq!(
        session_signals, 3,
        "signals when the turn begins, records its input and settles"
    );
}

#[tokio::test]
async fn default_turn_persists_sandboxed_boundary() {
    let _home = SwageHomeGuard::isolate();
    let (state, session_id) = make_state_with_session(vec![StreamChunk::Done {
        finish_reason: None,
    }])
    .await;
    // Exercise the sandbox path the default selects without depending on
    // bubblewrap being available on the test machine.
    let state = state.with_test_sandbox();

    Box::pin(process_turn(
        &state,
        session_id,
        None,
        "Hello",
        mpsc::unbounded_channel().0,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    ))
    .await
    .expect("a default turn should complete");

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
    assert_eq!(
        turn.execution_isolation,
        Some(swage_storage::TurnIsolation::Isolated),
        "the turn must persist the boundary selected from default configuration"
    );
    assert_eq!(turn.state, TurnState::Completed);
}

#[tokio::test]
async fn full_turn_stores_messages_and_completes() {
    let chunks = vec![
        StreamChunk::Delta {
            content: "Hello".to_string(),
        },
        StreamChunk::Delta {
            content: ", world".to_string(),
        },
        StreamChunk::Delta {
            content: "!".to_string(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (state, session_id) = make_state_with_session(chunks).await;
    let (tx, mut rx) = mpsc::unbounded_channel();

    Box::pin(process_turn(
        &state,
        session_id,
        None,
        "Hi".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    ))
    .await
    .expect("turn should complete without error");

    let events: Vec<ServerEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

    let token_contents: Vec<String> = events
        .iter()
        .filter_map(|e| {
            if let ServerEvent::Token { content } = e {
                Some(content.clone())
            } else {
                None
            }
        })
        .collect();

    assert_eq!(token_contents, ["Hello", ", world", "!"]);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::TurnComplete { .. }))
    );

    // Get thread_id and verify messages stored in the DB.
    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let thread_id = threads[0].id;

    let messages = state
        .storage
        .list_messages_by_thread(thread_id)
        .await
        .unwrap();
    assert_eq!(messages.len(), 2, "user message + assistant message");
    assert_eq!(messages[0].role, Role::User);
    assert_eq!(messages[0].content, "Hi");
    assert_eq!(messages[1].role, Role::Assistant);
    assert_eq!(messages[1].content, "Hello, world!");

    // Verify the turn was marked Completed.
    let turns = state.storage.list_turns_by_thread(thread_id).await.unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].state, TurnState::Completed);
}

#[tokio::test]
async fn a_turn_on_an_archived_session_returns_it_to_the_recent_list() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_storage(
        vec![StreamChunk::Done {
            finish_reason: None,
        }],
        Arc::clone(&storage),
    )
    .await;
    // Archive it the way the sweep would: every session, none exempt.
    let archived = storage
        .archive_inactive_sessions(chrono::Utc::now() + chrono::Duration::days(1), &[])
        .await
        .expect("archive");
    assert_eq!(archived, vec![session_id]);

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Back again".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let session = storage
        .get_session(session_id)
        .await
        .expect("get session")
        .expect("session exists");
    assert_eq!(
        session.archived_at, None,
        "a turn is active execution: it unarchives"
    );
}

#[tokio::test]
async fn closing_account_fallback_reaches_the_live_and_reloaded_conversation() {
    use swage_agent::closing_account::{CLOSING_ACCOUNT_REQUEST, ENDED_WITHOUT_ACCOUNT};

    let (state, session_id, captured) = make_state_with_capturing_tools(vec![
        vec![
            StreamChunk::Delta {
                content: "I will use echo.".into(),
            },
            StreamChunk::ToolUse {
                call_id: "closing-account-tool".into(),
                name: "echo".into(),
                arguments: serde_json::json!({"text": "echoed"}),
            },
        ],
        vec![StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        }],
        vec![StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        }],
    ])
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let subscription = Arc::new(Mutex::new(SubscriptionState::new(true)));
    process_turn(&state, session_id, None, "Use echo", tx, subscription, None)
        .await
        .unwrap();
    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    let completed = events
        .iter()
        .position(|event| matches!(event, ServerEvent::TurnComplete { .. }))
        .unwrap();
    let ServerEvent::TurnComplete { turn_id, .. } = &events[completed] else {
        unreachable!()
    };
    let live: String = events[..completed]
        .iter()
        .filter_map(|event| match event {
            ServerEvent::Token { content } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(live, format!("I will use echo.\n\n{ENDED_WITHOUT_ACCOUNT}"));

    {
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[2].messages.last().unwrap().text_content(),
            CLOSING_ACCOUNT_REQUEST
        );
    }
    let turn = state.storage.get_turn(*turn_id).await.unwrap().unwrap();
    assert_eq!(turn.assistant_response.as_deref(), Some(live.as_str()));
    let conversation =
        crate::service::ConversationService::new(state.storage.clone(), state.topic_store.clone())
            .get_conversation(session_id)
            .await
            .unwrap();
    let reply = conversation.messages.last().unwrap();
    assert_eq!(reply.content, live);
    assert_eq!(
        reply.tool_calls().next().unwrap().call_id,
        "closing-account-tool"
    );
}

#[tokio::test]
async fn text_only_turn_still_works_with_tool_registry() {
    let (state, session_id) = make_state_with_tools(vec![vec![
        StreamChunk::Delta {
            content: "Just text".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]])
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();

    process_turn(
        &state,
        session_id,
        None,
        "Hello".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let events: Vec<ServerEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::Token { content } if content == "Just text"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::TurnComplete { .. }))
    );

    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ServerEvent::ToolStart { .. }))
    );
}

// -----------------------------------------------------------------------
// Turn ID correlation span test
// -----------------------------------------------------------------------

/// The `process_turn` function creates a tracing span named "turn" carrying
/// `turn_id` and `session_id` fields so that all log entries within the turn
/// are correlated by the same identifiers.
#[tokio::test]
async fn process_turn_creates_correlation_span() {
    let recorder = TraceRecorder::default();
    recorder
        .capture(async {
            let chunks = vec![
                StreamChunk::Delta {
                    content: "ok".to_string(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ];
            let (state, session_id) = make_state_with_session(chunks).await;
            let (tx, _rx) = mpsc::unbounded_channel();

            process_turn(
                &state,
                session_id,
                None,
                "test".to_string(),
                tx,
                Arc::new(Mutex::new(SubscriptionState::new(true))),
                None,
            )
            .await
            .expect("turn should complete");
        })
        .await;

    let spans = recorder.spans();
    let turn = spans
        .iter()
        .find(|span| span.name() == "turn")
        .unwrap_or_else(|| {
            panic!("expected a 'turn' span during process_turn; saw spans: {spans:?}")
        });
    assert!(turn.fields().field("turn_id").is_some());
    assert!(turn.fields().field("session_id").is_some());
}

/// A provider whose call cannot even be made, as one whose HTTP client could
/// not be built once did: its stream panics before it yields anything.
struct ProviderThatPanics;

#[async_trait::async_trait]
impl swage_provider::LlmProvider for ProviderThatPanics {
    fn model_id(&self) -> &str {
        "mock-model"
    }

    async fn complete(
        &self,
        _request: swage_core::CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        panic!("no certificate store")
    }

    async fn complete_with_tools(
        &self,
        _request: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
        panic!("no certificate store")
    }

    fn stream(
        &self,
        _request: swage_core::CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        panic!("no certificate store")
    }
}

/// A turn whose provider call stops on a panic ends as failed, keeps the
/// panic's words as its reason, and tells the person so — never an empty
/// reply recorded as completed.
#[tokio::test]
async fn a_turn_whose_provider_call_panics_ends_as_failed_and_says_why() {
    let _home = SwageHomeGuard::isolate();
    let (state, session_id) = crate::test_support::make_state_with_provider_and_root(
        Arc::new(ProviderThatPanics),
        Arc::new(MockStorage::new()),
        None,
    )
    .await;
    let state = state.with_test_sandbox();
    let (tx, mut rx) = mpsc::unbounded_channel();

    let _ = Box::pin(process_turn(
        &state,
        session_id,
        None,
        "Hello",
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    ))
    .await;

    let thread = swage_storage::store::ThreadStore::list_by_session(&*state.storage, session_id)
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
            .as_deref()
            .is_some_and(|reason| reason.contains("no certificate store")),
        "the turn keeps the cause: {:?}",
        turn.failure_message
    );
    let told = std::iter::from_fn(|| rx.try_recv().ok()).any(|event| {
        matches!(event, ServerEvent::Error { message, .. } if message.contains("no certificate store"))
    });
    assert!(told, "the person is told why the turn failed");
}

/// The frame that polls the turn coordinator lies beneath everything a turn
/// does before its runtime starts, and an unoptimised build gives it a slot
/// for every future it awaits. A whole turn runs within half the 2 MiB stack
/// a runtime worker has, leaving the other half to what it calls.
#[test]
fn a_turn_runs_within_half_a_workers_stack() {
    const HALF_A_WORKERS_STACK: usize = 1024 * 1024;
    std::thread::Builder::new()
        .stack_size(HALF_A_WORKERS_STACK)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime for the turn")
                .block_on(async {
                    let _home = SwageHomeGuard::isolate();
                    let (state, session_id) = make_state_with_session(vec![StreamChunk::Done {
                        finish_reason: None,
                    }])
                    .await;
                    let state = state.with_test_sandbox();
                    Box::pin(process_turn(
                        &state,
                        session_id,
                        None,
                        "Hello",
                        mpsc::unbounded_channel().0,
                        Arc::new(Mutex::new(SubscriptionState::new(true))),
                        None,
                    ))
                    .await
                    .expect("the turn completes");
                });
        })
        .expect("a thread for the turn")
        .join()
        .expect("the turn ran within the stack");
}
