use std::sync::Arc;

use swage_core::{ChatMessage, Role, StreamChunk, ToolReplayPart};
use swage_storage::model::TurnState;
use tokio::sync::Mutex;

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    CapturingMultiRoundProvider, MultiRoundMockProvider, SwageHomeGuard, echo_tool,
    make_state_with_capturing_tools, make_state_with_tool_provider_and_storage,
    make_state_with_tools,
};
use crate::turn::process_turn;

// -----------------------------------------------------------------------
// Tool execution loop tests
// -----------------------------------------------------------------------

#[tokio::test]
async fn tool_call_sends_tool_start_and_tool_end_events() {
    let round_1 = vec![
        StreamChunk::ToolUse {
            call_id: "call_1".into(),
            name: "echo".into(),
            arguments: serde_json::json!({ "text": "hello" }),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let round_2 = vec![
        StreamChunk::Delta {
            content: "The tool said: hello".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];

    let (state, session_id) = make_state_with_tools(vec![round_1, round_2]).await;
    let (tx, mut rx) = mpsc::unbounded_channel();

    process_turn(
        &state,
        session_id,
        None,
        "Use echo".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let events: Vec<ServerEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

    assert!(
        events.iter().any(|e| matches!(
            e,
            ServerEvent::ToolStart { tool, call_id, .. }
            if tool == "echo" && call_id == "call_1"
        )),
        "expected ToolStart event, got: {events:?}"
    );

    assert!(
        events.iter().any(|e| matches!(
            e,
            ServerEvent::ToolEnd { tool, call_id, status, .. }
            if tool == "echo" && call_id == "call_1" && status == "success"
        )),
        "expected ToolEnd event, got: {events:?}"
    );

    assert!(
        events.iter().any(|e| matches!(
            e,
            ServerEvent::Token { content } if content.contains("hello")
        )),
        "expected token with 'hello', got: {events:?}"
    );

    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::TurnComplete { .. }))
    );
}

#[tokio::test]
async fn tool_call_stores_tool_call_record() {
    let round_1 = vec![
        StreamChunk::ToolUse {
            call_id: "call_store".into(),
            name: "echo".into(),
            arguments: serde_json::json!({ "text": "stored" }),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let round_2 = vec![
        StreamChunk::Delta {
            content: "done".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];

    let (state, session_id) = make_state_with_tools(vec![round_1, round_2]).await;
    let (tx, _rx) = mpsc::unbounded_channel();

    process_turn(
        &state,
        session_id,
        None,
        "Store this".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let thread_id = threads[0].id;
    let turns = state.storage.list_turns_by_thread(thread_id).await.unwrap();
    let tool_calls = state
        .storage
        .list_tool_calls_by_turn(turns[0].id)
        .await
        .unwrap();
    assert_eq!(tool_calls.len(), 1, "expected 1 tool call record");
    assert_eq!(tool_calls[0].call_id, "call_store");
    assert_eq!(tool_calls[0].tool, "echo");
    assert!(
        tool_calls[0].result.is_some(),
        "tool call should have a result"
    );
    // The agent serialises the full ToolOutput.result JSON as the stored string.
    assert_eq!(
        tool_calls[0].result.as_deref(),
        Some("{\"output\":\"stored\"}")
    );
}

#[tokio::test]
async fn unknown_tool_returns_error_to_model() {
    let round_1 = vec![
        StreamChunk::ToolUse {
            call_id: "call_unknown".into(),
            name: "nonexistent_tool".into(),
            arguments: serde_json::json!({}),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let round_2 = vec![
        StreamChunk::Delta {
            content: "Sorry, that tool doesn't exist.".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];

    let (state, session_id) = make_state_with_tools(vec![round_1, round_2]).await;
    let (tx, mut rx) = mpsc::unbounded_channel();

    process_turn(
        &state,
        session_id,
        None,
        "Use unknown".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should still complete");

    let events: Vec<ServerEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

    assert!(
        events.iter().any(|e| matches!(
            e,
            ServerEvent::ToolEnd { status, .. } if status == "error"
        )),
        "expected ToolEnd with error status, got: {events:?}"
    );

    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::TurnComplete { .. }))
    );
}

#[tokio::test]
async fn multi_round_tool_calling() {
    let round_1 = vec![
        StreamChunk::ToolUse {
            call_id: "c1".into(),
            name: "echo".into(),
            arguments: serde_json::json!({ "text": "first" }),
        },
        StreamChunk::ToolUse {
            call_id: "c2".into(),
            name: "echo".into(),
            arguments: serde_json::json!({ "text": "second" }),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let round_2 = vec![
        StreamChunk::ToolUse {
            call_id: "c3".into(),
            name: "echo".into(),
            arguments: serde_json::json!({ "text": "third" }),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let round_3 = vec![
        StreamChunk::Delta {
            content: "All done".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];

    let (state, session_id) = make_state_with_tools(vec![round_1, round_2, round_3]).await;
    let (tx, mut rx) = mpsc::unbounded_channel();

    process_turn(
        &state,
        session_id,
        None,
        "Multi-round".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let events: Vec<ServerEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

    let tool_start_count = events
        .iter()
        .filter(|e| matches!(e, ServerEvent::ToolStart { .. }))
        .count();
    let tool_end_count = events
        .iter()
        .filter(|e| matches!(e, ServerEvent::ToolEnd { .. }))
        .count();
    assert_eq!(tool_start_count, 3, "expected 3 ToolStart events");
    assert_eq!(tool_end_count, 3, "expected 3 ToolEnd events");

    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let thread_id = threads[0].id;
    let turns = state.storage.list_turns_by_thread(thread_id).await.unwrap();
    let tool_calls = state
        .storage
        .list_tool_calls_by_turn(turns[0].id)
        .await
        .unwrap();
    assert_eq!(tool_calls.len(), 3, "expected 3 tool call records");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::TurnComplete { .. }))
    );
}

#[tokio::test]
async fn second_tool_round_request_keeps_structured_tool_messages() {
    let _swage_home = SwageHomeGuard::isolate();
    let round_1 = vec![
        StreamChunk::ToolUse {
            call_id: "c1".into(),
            name: "echo".into(),
            arguments: serde_json::json!({ "text": "first" }),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let round_2 = vec![
        StreamChunk::Delta {
            content: "done".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];

    let (state, session_id, captured) =
        make_state_with_capturing_tools(vec![round_1, round_2]).await;
    let (tx, _rx) = mpsc::unbounded_channel();

    process_turn(
        &state,
        session_id,
        None,
        "Use echo".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 2, "expected two provider requests");

    let second = &requests[1];
    // Orientation, working norms and the memory index stand before the
    // user's turn, the tool call, and its result.
    assert_eq!(second.messages.len(), 6);
    assert_eq!(second.messages[0].role(), Role::System);
    assert_eq!(second.messages[1].role(), Role::System);
    assert_eq!(second.messages[2].role(), Role::System);
    assert_eq!(second.messages[3].role(), Role::User);
    assert_eq!(second.messages[4].role(), Role::Assistant);
    assert_eq!(second.messages[5].role(), Role::User);
    assert!(
        second.messages.iter().any(|message| {
            message.role() == Role::System
                && message
                    .text_content()
                    .contains("You are an agent running on Swage")
        }),
        "second request should retain orientation"
    );
    assert!(
        second.messages.iter().any(|message| {
            message.role() == Role::System && message.text_content().contains("## Working norms")
        }),
        "second request should retain the working norms"
    );
    let assistant_replay = second
        .messages
        .iter()
        .find(|message| {
            message.role() == Role::Assistant
                && message.tool_replay().is_some_and(|replay| {
                    replay.iter().any(|part| {
                        matches!(
                            part,
                            ToolReplayPart::ToolCall { call_id, name, arguments }
                                if call_id == "c1" && name == "echo"
                                    && arguments == &serde_json::json!({ "text": "first" })
                        )
                    })
                })
        })
        .expect("assistant tool-use message should retain the structured echo call");
    assert_eq!(
        assistant_replay
            .tool_replay()
            .expect("assistant replay")
            .iter()
            .filter(
                |part| matches!(part, ToolReplayPart::ToolCall { call_id, .. } if call_id == "c1")
            )
            .count(),
        1,
        "the structured tool call must be replayed exactly once"
    );
    let user_replay = second
        .messages
        .iter()
        .find(|message| {
            message.role() == Role::User
                && message.tool_replay().is_some_and(|replay| {
                    replay.iter().any(|part| {
                        matches!(
                            part,
                            ToolReplayPart::ToolResult { call_id, is_error, .. }
                                if call_id == "c1" && !is_error
                        )
                    })
                })
        })
        .expect("user tool-result message should retain the structured echo result");
    assert_eq!(
        user_replay
            .tool_replay()
            .expect("tool-result replay")
            .iter()
            .filter(
                |part| matches!(part, ToolReplayPart::ToolResult { call_id, .. } if call_id == "c1")
            )
            .count(),
        1,
        "the structured tool result must be replayed exactly once"
    );
}

/// Reasoning text a provider streams beside its reply is recorded, and never
/// sent back to the model as its own words, whatever the model is set to
/// have sent back: only reasoning in the provider's own form goes back.
#[tokio::test]
async fn streamed_reasoning_text_is_never_sent_back_as_the_models_words() {
    let round_1 = vec![
        StreamChunk::Reasoning {
            content: "Private provider reasoning".into(),
            details: Some(serde_json::json!({ "source": "test" })),
        },
        StreamChunk::ToolUse {
            call_id: "c1".into(),
            name: "echo".into(),
            arguments: serde_json::json!({ "text": "first" }),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let round_2 = vec![
        StreamChunk::Delta {
            content: "done".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];

    let (state, session_id, captured) =
        make_state_with_capturing_tools(vec![round_1, round_2]).await;
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "reasoner".to_string();
    config.models.entries = [(
        "reasoner".to_string(),
        swage_config::ModelEndpointConfig {
            provider_id: "mock".to_string(),
            model_id: "mock-reasoning".to_string(),
            capabilities: swage_config::ModelCapabilitiesConfig {
                reasoning_replay: Some(swage_core::ReasoningReplay::EveryRequest),
                ..Default::default()
            },
            ..Default::default()
        },
    )]
    .into_iter()
    .collect();
    state.replace_runtime(
        crate::test_support::with_mock_provider_entries(config),
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>
        ]),
    );
    let (tx, _rx) = mpsc::unbounded_channel();

    process_turn(
        &state,
        session_id,
        None,
        "Use echo".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 2, "expected two provider requests");
    let assistant_replay = requests[1]
        .messages
        .iter()
        .find(|message| message.role() == Role::Assistant && message.tool_replay().is_some())
        .and_then(|message| message.tool_replay())
        .expect("the tool round is replayed");
    assert!(
        assistant_replay
            .iter()
            .all(|part| matches!(part, swage_core::ToolReplayPart::ToolCall { .. })),
        "{assistant_replay:?}"
    );
    assert!(
        !requests[1]
            .messages
            .iter()
            .any(
                |message| swage_core::render_message_for_model_context(message)
                    .contains("Private provider reasoning")
            ),
        "reasoning text must not reach the model as its own words"
    );
}

#[tokio::test]
async fn approval_resumption_keeps_structured_tool_messages() {
    // Another test's topic context element would otherwise reach this turn
    // through the process-wide swage home, adding a sixth message.
    let _home = crate::test_support::SwageHomeGuard::isolate();
    let round_1 = vec![
        StreamChunk::ToolUse {
            call_id: "c1".into(),
            name: "echo".into(),
            arguments: serde_json::json!({ "text": "first" }),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let round_2 = vec![
        StreamChunk::Delta {
            content: "done".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];

    let (state, session_id, captured) =
        make_state_with_capturing_tools(vec![round_1, round_2]).await;
    let mut runtime_config = state.active_config();
    runtime_config.runtime.tools.permissions.require_approval =
        vec![swage_config::model::RequireApprovalEntry::Simple(
            "echo".into(),
        )];
    state.replace_runtime(
        runtime_config,
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>
        ]),
    );

    let subscription = Arc::new(Mutex::new(SubscriptionState::new(true)));
    let (tx, _rx) = mpsc::unbounded_channel();
    let approval_channels = Arc::clone(&state.approval_channels);

    let turn_task = tokio::spawn(async move {
        process_turn(
            &state,
            session_id,
            None,
            "Use echo".to_string(),
            tx,
            subscription,
            None,
        )
        .await
    });

    let approval_sender = loop {
        let maybe_sender = {
            let mut locked = approval_channels.lock().unwrap();
            let approval_id = locked.keys().next().copied();
            approval_id.and_then(|id| locked.remove(&id))
        };
        if let Some(sender) = maybe_sender {
            break sender;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };

    approval_sender
        .send(swage_agent::ApprovalDecision {
            alternative: None,
            decision: swage_agent::approval::ApprovalDecisionValue::Approved,
            scope: swage_agent::approval::AnswerScope::Once,
            reason: None,
        })
        .expect("approval decision should be delivered");

    turn_task
        .await
        .expect("turn task should finish")
        .expect("turn should complete");

    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 2, "expected two provider requests");

    let second = &requests[1];
    assert!(
        second.messages.len() >= 5,
        "resumed request needs its context and the user/tool replay"
    );
    assert_eq!(second.messages[0].role(), Role::System);
    assert_eq!(second.messages[1].role(), Role::System);
    let replay_start = second.messages.len() - 3;
    assert!(
        second.messages[..replay_start]
            .iter()
            .all(|message| message.role() == Role::System),
        "only system context may precede the resumed user/tool replay"
    );
    assert_eq!(second.messages[replay_start].role(), Role::User);
    assert_eq!(second.messages[replay_start + 1].role(), Role::Assistant);
    assert_eq!(second.messages[replay_start + 2].role(), Role::User);
    assert!(
        second.messages.iter().any(|message| {
            message.role() == Role::System
                && message
                    .text_content()
                    .contains("You are an agent running on Swage")
        }),
        "resumed request should retain orientation"
    );
    assert!(
        second.messages.iter().any(|message| {
            message.role() == Role::System && message.text_content().contains("## Working norms")
        }),
        "resumed request should retain the working norms"
    );
    let assistant_replays = second
        .messages
        .iter()
        .filter(|message| {
            message.role() == Role::Assistant
                && message.tool_replay().is_some_and(|replay| {
                    replay.iter().any(|part| {
                        matches!(
                            part,
                            ToolReplayPart::ToolCall { call_id, name, arguments }
                                if call_id == "c1" && name == "echo"
                                    && arguments == &serde_json::json!({ "text": "first" })
                        )
                    })
                })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        assistant_replays.len(),
        1,
        "the structured assistant tool call must appear in exactly one replay message"
    );
    let assistant_replay = assistant_replays[0];
    assert_eq!(
        assistant_replay
            .tool_replay()
            .expect("assistant replay after approval")
            .iter()
            .filter(
                |part| matches!(part, ToolReplayPart::ToolCall { call_id, .. } if call_id == "c1")
            )
            .count(),
        1,
        "the approved tool call must be replayed exactly once"
    );
    let user_replays = second
        .messages
        .iter()
        .filter(|message| {
            message.role() == Role::User
                && message.tool_replay().is_some_and(|replay| {
                    replay.iter().any(|part| {
                        matches!(
                            part,
                            ToolReplayPart::ToolResult { call_id, is_error, .. }
                                if call_id == "c1" && !is_error
                        )
                    })
                })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        user_replays.len(),
        1,
        "the structured tool result must appear in exactly one replay message"
    );
    let user_replay = user_replays[0];
    assert_eq!(
        user_replay
            .tool_replay()
            .expect("tool-result replay after approval")
            .iter()
            .filter(
                |part| matches!(part, ToolReplayPart::ToolResult { call_id, .. } if call_id == "c1")
            )
            .count(),
        1,
        "the approved tool result must be replayed exactly once"
    );
}

/// One echo call followed by a closing text round, for the record-failure tests.
fn echo_then_reply_rounds() -> Vec<Vec<StreamChunk>> {
    vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "call_1".into(),
                name: "echo".into(),
                arguments: serde_json::json!({ "text": "hello" }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "done".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]
}

async fn run_echo_turn(state: &AppState, session_id: Uuid) -> Vec<ServerEvent> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let _ = process_turn(
        state,
        session_id,
        None,
        "Use echo".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await;
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

/// A tool call whose settlement cannot be written has failed: the live
/// consumer sees it end as an error naming the record failure, never as the
/// success the execution alone reported.
#[tokio::test]
async fn a_failed_tool_call_settlement_ends_the_call_as_an_error_for_the_client() {
    let mut rounds = echo_then_reply_rounds();
    rounds.push(vec![
        StreamChunk::Delta {
            content: "follow-up".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]);
    let (provider, captured) = CapturingMultiRoundProvider::new(rounds);
    let (state, session_id, storage) =
        make_state_with_tool_provider_and_storage(Arc::new(provider)).await;
    storage.fail_tool_call_settlement();

    let events = run_echo_turn(&state, session_id).await;

    let ends: Vec<(&str, String)> = events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::ToolEnd {
                call_id,
                status,
                result,
                ..
            } if call_id == "call_1" => Some((status.as_str(), result.to_string())),
            _ => None,
        })
        .collect();
    assert_eq!(
        ends.len(),
        1,
        "exactly one ToolEnd for the call: {events:?}"
    );
    assert_eq!(
        ends[0].0, "error",
        "a call with no settled record failed: {ends:?}"
    );
    assert!(
        ends[0].1.contains("record could not be settled"),
        "the ToolEnd names the record failure: {ends:?}"
    );
    {
        let requests = captured.lock().unwrap();
        let next = requests
            .get(1)
            .expect("provider continuation after the tool");
        let results: Vec<_> = next
            .messages
            .iter()
            .filter_map(ChatMessage::tool_replay)
            .flatten()
            .filter_map(|part| match part {
                ToolReplayPart::ToolResult { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            results
                .iter()
                .any(|result| result.contains("record could not be settled")),
            "model received record failure: {results:?}"
        );
        assert!(
            !results.iter().any(|result| result.contains("hello")),
            "model must not receive the executed output: {results:?}"
        );
    }
    let turn = storage
        .db
        .lock()
        .await
        .turns
        .values()
        .next()
        .unwrap()
        .clone();
    assert_eq!(
        turn.state,
        TurnState::Failed,
        "settlement loss must fail the turn"
    );

    run_echo_turn(&state, session_id).await;
    {
        let requests = captured.lock().unwrap();
        let next_turn = requests.get(2).expect("next turn provider request");
        let next_turn_parts: Vec<_> = next_turn
            .messages
            .iter()
            .filter_map(ChatMessage::tool_replay)
            .flatten()
            .collect();
        assert!(
            next_turn_parts.iter().any(
                |part| matches!(part, ToolReplayPart::ToolCall { call_id, .. } if call_id == "call_1")
            ),
            "next turn provider must see the call: {next_turn_parts:?}"
        );
        assert!(next_turn_parts.iter().any(|part| matches!(part, ToolReplayPart::ToolResult { call_id, content, .. } if call_id == "call_1" && content.contains(swage_storage::store::INTERRUPTED_TOOL_RESULT))), "next turn provider must see the unknown outcome: {next_turn_parts:?}");
    }

    let thread_id = turn.thread_id;
    let replay = crate::turn::history::rebuild_thread_history_messages(&*storage, thread_id)
        .await
        .unwrap();
    let replay_parts: Vec<_> = replay
        .iter()
        .filter_map(ChatMessage::tool_replay)
        .flatten()
        .collect();
    assert!(
        replay_parts.iter().any(
            |part| matches!(part, ToolReplayPart::ToolCall { call_id, .. } if call_id == "call_1")
        ),
        "next turn must see the call: {replay_parts:?}"
    );
    assert!(replay_parts.iter().any(|part| matches!(part, ToolReplayPart::ToolResult { call_id, content, .. } if call_id == "call_1" && content.contains(swage_storage::store::INTERRUPTED_TOOL_RESULT))), "next turn must see unknown outcome: {replay_parts:?}");
}

/// A tool call whose started row cannot be written is refused: it never
/// runs, and the client sees it end as an error naming the record failure.
#[tokio::test]
async fn a_failed_tool_call_create_refuses_the_dispatch_for_the_client() {
    let (state, session_id, storage) = make_state_with_tool_provider_and_storage(Arc::new(
        MultiRoundMockProvider::new(echo_then_reply_rounds()),
    ))
    .await;
    storage.fail_tool_call_creates();

    let events = run_echo_turn(&state, session_id).await;

    assert!(
        !events.iter().any(|event| matches!(
            event,
            ServerEvent::ToolStart { call_id, .. } if call_id == "call_1"
        )),
        "a refused call must not start: {events:?}"
    );
    let ends: Vec<(&str, String)> = events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::ToolEnd {
                call_id,
                status,
                result,
                ..
            } if call_id == "call_1" => Some((status.as_str(), result.to_string())),
            _ => None,
        })
        .collect();
    assert_eq!(
        ends.len(),
        1,
        "exactly one ToolEnd for the call: {events:?}"
    );
    assert_eq!(ends[0].0, "error");
    assert!(
        ends[0].1.contains("record could not be written"),
        "the ToolEnd names the record failure: {ends:?}"
    );
}

/// The provider is still writing a third search when the first two
/// finish. It gave both completed searches the same id.
#[tokio::test]
async fn overlapping_searches_leave_only_the_unfinished_preview_live_and_on_join() {
    use crate::automated_turn::{create_placeholder_turn, run_placeholder_turn};
    use crate::test_support::{
        HANG_BOUND, PendingFinalRoundProvider, make_state_with_tool_provider,
    };
    use serde_json::{Value, json};
    use tokio::sync::Notify;

    struct Search([Notify; 2]);

    #[async_trait::async_trait]
    impl swage_tool::tool::Tool for Search {
        fn name(&self) -> &str {
            "search"
        }
        fn description(&self) -> &str {
            "Search by number."
        }
        fn parameters(&self) -> Value {
            json!({"type":"object"})
        }
        fn fixed_effect(&self) -> swage_tool::session_policy::CallEffect {
            swage_tool::session_policy::CallEffect::Observe
        }
        async fn execute(
            &self,
            args: Value,
            ctx: &dyn swage_tool::context::ToolContext,
        ) -> Result<Value, swage_core::ToolError> {
            let query = args["query"].as_u64().unwrap() as usize;
            ctx.call_progress()
                .unwrap()
                .report(format!("Searching {query}"));
            self.0[query].notified().await;
            Ok(json!({"found":query}))
        }
    }

    let preview = |index| StreamChunk::ToolPreparing {
        index,
        name: Some("search".into()),
        arguments: "{".into(),
    };
    let search = |index, query, earlier| StreamChunk::ToolUseAt {
        index,
        earlier,
        call: swage_core::ToolCall {
            call_id: "same".into(),
            name: "search".into(),
            arguments: json!({"query":query}),
        },
    };
    let provider = PendingFinalRoundProvider::new(vec![vec![
        preview(3),
        preview(5),
        preview(6),
        search(5, 1, vec![(3, "search".into())]),
        search(3, 0, vec![]),
    ]]);
    let (state, session_id) = make_state_with_tool_provider(Arc::new(provider)).await;
    let tool = Arc::new(Search(Default::default()));
    state.replace_tool_dispatcher(crate::tool::ToolDispatcher::allow_all([
        tool.clone() as Arc<dyn crate::tool::Tool>
    ]));
    let channels = || vec!["tools".to_string(), "tool_arguments".to_string()];
    let (tx, mut live) = mpsc::unbounded_channel();
    state.attach_view(session_id, tx, channels()).await;
    let turn_id = create_placeholder_turn(&state, session_id, "gateway", "Search")
        .await
        .unwrap();
    let running = tokio::spawn({
        let state = state.clone();
        async move { run_placeholder_turn(&state, session_id, "Search", turn_id).await }
    });

    let mut starts = Vec::new();
    let mut preparing = std::collections::BTreeSet::new();
    while starts.len() < 2 {
        let frame = tokio::time::timeout(HANG_BOUND, live.recv())
            .await
            .unwrap()
            .unwrap();
        match &frame {
            ServerEvent::ToolPreparing { index, .. } => {
                preparing.insert(*index);
            }
            ServerEvent::ToolPreparationEnded { index: Some(index) } => {
                assert!(preparing.remove(index));
            }
            ServerEvent::ToolStart {
                call_id, arguments, ..
            } => {
                let query = arguments["query"].as_u64().unwrap() as usize;
                assert!(!preparing.contains(&[3, 5][query]));
                starts.push((call_id.clone(), query));
            }
            _ => {}
        }
    }
    assert_ne!(starts[0].0, starts[1].0);
    assert_eq!(preparing.into_iter().collect::<Vec<_>>(), [6]);
    for (id, query) in starts {
        tool.0[query].notify_one();
        loop {
            let frame = tokio::time::timeout(HANG_BOUND, live.recv())
                .await
                .unwrap()
                .unwrap();
            if let ServerEvent::ToolEnd {
                call_id, result, ..
            } = frame
            {
                assert_eq!(call_id, id);
                assert_eq!(result["found"], query);
                break;
            }
        }
        let (view, mut joined) = mpsc::unbounded_channel();
        state.attach_view(session_id, view, channels()).await;
        let replay = std::iter::from_fn(|| joined.try_recv().ok()).collect::<Vec<_>>();
        assert!(replay.iter().any(|e| matches!(e, ServerEvent::ToolEnd { call_id, result, .. } if *call_id == id && result["found"] == query)));
        assert_eq!(
            replay
                .iter()
                .filter_map(|e| match e {
                    ServerEvent::ToolPreparing { index, .. } => Some(*index),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [6]
        );
        assert!(replay.iter().any(|e| matches!(e, ServerEvent::ToolArguments { index: 6, replace: true, content } if content == "{")));
        assert!(
            !replay
                .iter()
                .any(|e| matches!(e, ServerEvent::ToolArguments { index: 3 | 5, .. }))
        );
    }
    crate::turn::cancel_turn(&state, session_id).await.unwrap();
    let _ = running.await.unwrap();
}

#[tokio::test]
async fn a_refusal_without_a_start_ends_only_its_own_preview() {
    use crate::automated_turn::{create_placeholder_turn, run_placeholder_turn};
    use crate::test_support::{HANG_BOUND, PendingFinalRoundProvider};

    let preview = |index| StreamChunk::ToolPreparing {
        index,
        name: Some("echo".into()),
        arguments: "{".into(),
    };
    let provider = PendingFinalRoundProvider::new(vec![vec![
        preview(0),
        preview(1),
        StreamChunk::ToolUse {
            call_id: "refused".into(),
            name: "echo".into(),
            arguments: serde_json::json!({"text":"first"}),
        },
    ]]);
    let (state, session_id, storage) =
        make_state_with_tool_provider_and_storage(Arc::new(provider)).await;
    storage.fail_tool_call_creates();
    let (tx, mut live) = mpsc::unbounded_channel();
    state
        .attach_view(session_id, tx, vec!["tools".into()])
        .await;
    let turn_id = create_placeholder_turn(&state, session_id, "gateway", "Echo")
        .await
        .unwrap();
    let running = tokio::spawn({
        let state = state.clone();
        async move { run_placeholder_turn(&state, session_id, "Echo", turn_id).await }
    });
    let mut ended = Vec::new();
    loop {
        match tokio::time::timeout(HANG_BOUND, live.recv())
            .await
            .unwrap()
            .unwrap()
        {
            ServerEvent::ToolStart { .. } => panic!("a refused call started"),
            ServerEvent::ToolPreparationEnded { index } => ended.push(index),
            ServerEvent::ToolEnd { .. } => break,
            _ => {}
        }
    }
    assert_eq!(ended, [Some(0)]);
    let (tx, mut joined) = mpsc::unbounded_channel();
    state
        .attach_view(session_id, tx, vec!["tools".into()])
        .await;
    let preparing = std::iter::from_fn(|| joined.try_recv().ok())
        .filter_map(|event| match event {
            ServerEvent::ToolPreparing { index, .. } => Some(index),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(preparing, [1]);
    crate::turn::cancel_turn(&state, session_id).await.unwrap();
    let _ = running.await.unwrap();
}
