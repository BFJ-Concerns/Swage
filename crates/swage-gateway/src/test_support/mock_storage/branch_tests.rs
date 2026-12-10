//! The mock store branches a thread as the SQLite store does, so a gateway
//! test over the mock reads the turns, tool calls and attachments a branch
//! would have in the product.

use swage_core::{CompactToolReplay, Role, tool_result_reference};
use swage_storage::SqliteStorage;
use swage_storage::model::{
    NewMessage, NewThread, NewToolCall, NewTurn, ToolCallRecord, TurnState,
};
use swage_storage::store::{
    MessageStore, ProviderRoundStore, SessionStore, ThreadStore, ToolCallStore, TopicStore,
    TurnStore, started_call_settlement,
};
use uuid::Uuid;

use super::MockStorage;

/// What a branch holds, in terms both stores can be compared on.
#[derive(Debug, PartialEq)]
struct BranchContents {
    /// Each message's role, text, attachments, and the index of the branch
    /// turn it belongs to.
    messages: Vec<(Role, String, Vec<serde_json::Value>, Option<usize>)>,
    turns: Vec<BranchTurn>,
}

/// A branch turn as both stores can be compared on it: its outcome, the
/// request and reply it keeps, its step-failure notices, its provider round
/// text and reasoning count, and its tool calls with their results and
/// model replays (the copied turn and call record IDs made comparable).
#[derive(Debug, PartialEq)]
struct BranchTurn {
    state: TurnState,
    request: Option<String>,
    reply: Option<String>,
    notices: Vec<String>,
    round_text: Vec<String>,
    reasoning: usize,
    calls: Vec<BranchCall>,
}

#[derive(Debug, PartialEq)]
struct BranchCall {
    call_id: String,
    result: Option<String>,
    replay: Option<String>,
    status: Option<String>,
    duration_ms: Option<i64>,
    execution: Option<swage_protocol::client::conversation::ToolExecution>,
}

trait BranchStore:
    SessionStore + ThreadStore + TurnStore + MessageStore + ToolCallStore + ProviderRoundStore
{
}
impl<S> BranchStore for S where
    S: SessionStore + ThreadStore + TurnStore + MessageStore + ToolCallStore + ProviderRoundStore
{
}

/// Two completed turns, each asking, calling a tool and replying; the first
/// request carries an attachment. Returns the thread and its message ids in
/// order.
async fn two_turns(storage: &dyn BranchStore, topic_id: Uuid) -> (Uuid, Vec<Uuid>) {
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic_id))
        .await
        .unwrap();
    let thread = ThreadStore::create(
        storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let mut messages = Vec::new();
    for (index, name) in ["first", "second"].into_iter().enumerate() {
        let position = i32::try_from(index * 2).unwrap();
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: session.agent_id.clone(),
                state: TurnState::Completed,
                user_input: Some(format!("{name} request")),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let request = storage
            .create_message(NewMessage {
                turn_id: Some(turn.id),
                agent_id: session.agent_id.clone(),
                attachments: if index == 0 {
                    vec![serde_json::json!({"name": "notes.md"})]
                } else {
                    Vec::new()
                },
                ..swage_storage::fixtures::new_message(
                    thread.id,
                    Role::User,
                    format!("{name} request"),
                    position,
                )
            })
            .await
            .unwrap();
        let call = storage
            .create_tool_call(NewToolCall {
                execution: None,
                turn_id: turn.id,
                agent_id: session.agent_id.clone(),
                call_id: format!("{name}-call"),
                tool: "file_read".into(),
                arguments: "{}".into(),
                result: None,
                model_result: None,
                status: None,
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: 1,
                position: 0,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .unwrap();
        storage
            .update_tool_call_result(
                call.id,
                &format!("{name} result"),
                &format!("{name} result"),
                "success",
                1,
                false,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let reply = storage
            .create_message(NewMessage {
                turn_id: Some(turn.id),
                agent_id: session.agent_id.clone(),
                ..swage_storage::fixtures::new_message(
                    thread.id,
                    Role::Assistant,
                    format!("{name} reply"),
                    position + 1,
                )
            })
            .await
            .unwrap();
        messages.extend([request.id, reply.id]);
    }
    (thread.id, messages)
}

/// Check that a compact replay points at its copied call before making the
/// generated IDs comparable across stores. Keep the account and payload.
fn comparable_replay(stored: &str, call: &ToolCallRecord) -> String {
    let (account, envelope) = match stored.rsplit_once('\n') {
        Some((account, envelope)) => (Some(account), envelope),
        None => (None, stored),
    };
    let Ok(mut replay) = serde_json::from_str::<CompactToolReplay>(envelope) else {
        return stored.to_owned();
    };
    let reference = tool_result_reference(&call.turn_id.to_string(), &call.call_id, Some(call.id));
    assert_eq!(
        replay.full_result_ref.as_deref(),
        Some(reference.as_str()),
        "replay for copied call {}",
        call.call_id
    );
    replay.full_result_ref = Some(format!("tool_call:<turn>:{}:<record>:result", call.call_id));
    let envelope = replay.to_stable_json();
    match account {
        Some(account) => format!("{account}\n{envelope}"),
        None => envelope,
    }
}

async fn branch_contents(
    storage: &dyn BranchStore,
    thread_id: Uuid,
    message_id: Uuid,
    before: bool,
) -> BranchContents {
    let branch = storage
        .create_branch(thread_id, message_id, before)
        .await
        .unwrap();
    contents(storage, branch.child_thread_id).await
}

async fn contents(storage: &dyn BranchStore, thread_id: Uuid) -> BranchContents {
    let turns = storage.list_turns_by_thread(thread_id).await.unwrap();
    let mut messages = storage.list_messages_by_thread(thread_id).await.unwrap();
    messages.sort_by_key(|message| message.position);
    let mut turn_contents = Vec::new();
    for turn in &turns {
        let calls = storage
            .list_tool_calls_by_turn(turn.id)
            .await
            .unwrap()
            .into_iter()
            .map(|call| {
                let replay = call
                    .model_result
                    .as_deref()
                    .map(|replay| comparable_replay(replay, &call));
                BranchCall {
                    call_id: call.call_id,
                    result: call.result,
                    replay,
                    status: call.status,
                    duration_ms: call.duration_ms,
                    execution: call.execution,
                }
            })
            .collect();
        let round_text = storage
            .list_provider_round_text(turn.id)
            .await
            .unwrap()
            .into_iter()
            .map(|kept| kept.text)
            .collect();
        let reasoning = storage
            .list_provider_round_reasoning(turn.id)
            .await
            .unwrap()
            .len();
        turn_contents.push(BranchTurn {
            state: turn.state.clone(),
            request: turn.user_input.clone(),
            reply: turn.assistant_response.clone(),
            notices: turn
                .step_failure_notices
                .iter()
                .map(ToString::to_string)
                .collect(),
            round_text,
            reasoning,
            calls,
        });
    }
    BranchContents {
        messages: messages
            .into_iter()
            .map(|message| {
                let turn = message
                    .turn_id
                    .map(|id| turns.iter().position(|turn| turn.id == id).unwrap());
                (message.role, message.content, message.attachments, turn)
            })
            .collect(),
        turns: turn_contents,
    }
}

/// One completed turn that answered a batch of two requests in two replies,
/// recording work between them and after the last: a call made with its
/// result, a provider round with reasoning, a step-failure notice, a call
/// settled later, and a further round and notice after the final reply.
/// Returns the thread and its message ids in order.
async fn batched_turn(storage: &dyn BranchStore, topic_id: Uuid) -> (Uuid, Vec<Uuid>) {
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic_id))
        .await
        .unwrap();
    let thread = ThreadStore::create(
        storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: session.agent_id.clone(),
            state: TurnState::Completed,
            user_input: Some("first\n\nsecond".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let message = |role, content: &str, position| NewMessage {
        turn_id: Some(turn.id),
        agent_id: session.agent_id.clone(),
        ..swage_storage::fixtures::new_message(thread.id, role, content, position)
    };
    let tool_call = |call_id: &str, result: Option<String>| NewToolCall {
        execution: None,
        turn_id: turn.id,
        agent_id: session.agent_id.clone(),
        call_id: call_id.into(),
        tool: "file_read".into(),
        arguments: "{}".into(),
        model_result: result.as_ref().map(|result| {
            swage_core::compact_tool_result_for_model_with_reference(
                result,
                false,
                tool_result_reference(&turn.id.to_string(), call_id, None),
            )
        }),
        status: result.as_ref().map(|_| "success".to_owned()),
        result,
        duration_ms: None,
        truncated: false,
        total_bytes: None,
        provider_round: 1,
        position: 0,
        parent_call_id: None,
        display_summary: None,
    };
    let mut messages = Vec::new();
    for (role, content, position) in [(Role::User, "first", 0), (Role::User, "second", 1)] {
        messages.push(
            storage
                .create_message(message(role, content, position))
                .await
                .unwrap()
                .id,
        );
    }
    storage
        .create_tool_call(tool_call("made-with-result", Some("read at once".into())))
        .await
        .unwrap();
    storage
        .record_provider_round_reply(turn.id, 1, "Looking.".into(), vec![native_reasoning()])
        .await
        .unwrap();
    storage
        .append_step_failure_notice(turn.id, "the first check failed")
        .await
        .unwrap();
    messages.push(
        storage
            .create_message(message(Role::Assistant, "interim", 2))
            .await
            .unwrap()
            .id,
    );
    let later = storage
        .create_tool_call(tool_call("settled-later", None))
        .await
        .unwrap();
    storage
        .update_tool_call_result(
            later.id,
            "read later",
            &swage_core::compact_tool_result_for_model("read later", false),
            "success",
            1,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    messages.push(
        storage
            .create_message(message(Role::Assistant, "final", 3))
            .await
            .unwrap()
            .id,
    );
    storage
        .record_provider_round_reply(turn.id, 2, "After.".into(), vec![native_reasoning()])
        .await
        .unwrap();
    storage
        .append_step_failure_notice(turn.id, "a later check failed")
        .await
        .unwrap();
    (thread.id, messages)
}

/// A turn with a running call, a reply and, for an incomplete turn, two
/// delivered notices. The source call can settle after the reply or remain
/// open. Returns the thread, turn, and reply or notice anchors in order.
async fn ended_turn(
    storage: &dyn BranchStore,
    topic_id: Uuid,
    state: TurnState,
    settle_source_call: bool,
) -> (Uuid, Uuid, Vec<Uuid>) {
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic_id))
        .await
        .unwrap();
    let thread = ThreadStore::create(
        storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: session.agent_id.clone(),
            state: TurnState::Processing,
            user_input: Some("ask".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    storage
        .create_tool_call(NewToolCall {
            execution: None,
            turn_id: turn.id,
            agent_id: session.agent_id.clone(),
            call_id: "running".into(),
            tool: "file_read".into(),
            arguments: "{}".into(),
            result: None,
            model_result: None,
            status: None,
            duration_ms: None,
            truncated: false,
            total_bytes: None,
            provider_round: 0,
            position: 0,
            parent_call_id: None,
            display_summary: None,
        })
        .await
        .unwrap();
    let reply = storage
        .create_message(NewMessage {
            turn_id: Some(turn.id),
            agent_id: session.agent_id.clone(),
            ..swage_storage::fixtures::new_message(thread.id, Role::Assistant, "partial", 0)
        })
        .await
        .unwrap();
    let mut anchors = vec![reply.id];
    if state == TurnState::Incomplete {
        for (index, text) in ["The reply stopped early.", "Output token limit reached."]
            .into_iter()
            .enumerate()
        {
            let notice = storage
                .create_message(NewMessage {
                    turn_id: Some(turn.id),
                    agent_id: session.agent_id.clone(),
                    origin: swage_storage::MessageOrigin::Platform,
                    delivered: true,
                    ..swage_storage::fixtures::new_message(
                        thread.id,
                        Role::User,
                        text,
                        i32::try_from(index + 1).unwrap(),
                    )
                })
                .await
                .unwrap();
            anchors.push(notice.id);
        }
    }
    if settle_source_call {
        let (result, status) = started_call_settlement(&state);
        storage
            .settle_started_tool_calls(turn.id, result, status)
            .await
            .unwrap();
    }
    storage.update_response(turn.id, "partial").await.unwrap();
    storage.update_turn_state(turn.id, state).await.unwrap();
    (thread.id, turn.id, anchors)
}

fn native_reasoning() -> swage_core::NativeReasoning {
    swage_core::NativeReasoning {
        format: swage_core::NativeReasoningFormat::AnthropicMessages,
        provider: "house".into(),
        model: "claude-test".into(),
        item: serde_json::json!({"type": "thinking", "thinking": "", "signature": "sig"}),
    }
}

/// Branch at each cut both stores are asked for, and return what each
/// branch holds.
async fn cuts(storage: &dyn BranchStore, topic_id: Uuid) -> Vec<BranchContents> {
    let mut branches = Vec::new();
    for (message, before) in [(1, false), (2, false), (3, true), (3, false)] {
        let (thread_id, messages) = two_turns(storage, topic_id).await;
        branches.push(branch_contents(storage, thread_id, messages[message], before).await);
    }
    for message in 0..4 {
        let (thread_id, messages) = batched_turn(storage, topic_id).await;
        branches.push(branch_contents(storage, thread_id, messages[message], false).await);
    }
    branches
}

#[tokio::test(flavor = "multi_thread")]
async fn the_mock_branches_a_thread_as_sqlite_does() {
    let sqlite = SqliteStorage::in_memory().unwrap();
    let sqlite_topic = sqlite.general_scope().await.unwrap();
    let mock = MockStorage::new();
    let mock_topic = mock.general_scope().await.unwrap();

    let expected = cuts(&sqlite, sqlite_topic.id).await;
    let branched = cuts(&mock, mock_topic.id).await;

    assert_eq!(branched, expected);
    // The cut after the first reply keeps the first turn whole and none of
    // the second's work; the cut at the second request keeps that turn as a
    // prefix without the tool call it made after the request.
    assert_eq!(expected[0].turns.len(), 1);
    assert_eq!(expected[0].messages[0].2.len(), 1);
    assert_eq!(expected[1].turns.len(), 2);
    assert_eq!(expected[1].turns[1].state, TurnState::BranchPrefix);
    assert!(expected[1].turns[1].calls.is_empty());
    // A cut after the last reply of a turn that did nothing more keeps it.
    assert_eq!(expected[3].turns[1].state, TurnState::Completed);
    // A cut inside the batch keeps only the request before it.
    assert_eq!(expected[4].turns[0].request.as_deref(), Some("first"));
    // At the interim reply the work recorded by then is kept, and nothing
    // after it.
    let interim = &expected[6].turns[0];
    assert_eq!(interim.state, TurnState::BranchPrefix);
    assert_eq!(interim.round_text, ["Looking."]);
    assert_eq!(interim.reasoning, 1);
    assert_eq!(interim.notices, ["the first check failed"]);
    assert_eq!(interim.calls.len(), 1);
    assert!(interim.calls[0].result.is_some());
    // Work recorded after the final reply makes even that cut a prefix.
    let last = &expected[7].turns[0];
    assert_eq!(last.state, TurnState::BranchPrefix);
    assert_eq!(last.notices, ["the first check failed"]);
    assert_eq!(last.round_text, ["Looking."]);
    assert_eq!(last.calls.len(), 2);
    // A copied call's replay points at the branch's copy of the call.
    let replay = last.calls[0].replay.as_deref().unwrap();
    let replay: CompactToolReplay = serde_json::from_str(replay).unwrap();
    assert_eq!(
        replay.full_result_ref.as_deref(),
        Some("tool_call:<turn>:made-with-result:<record>:result")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_mock_copies_ending_and_call_settlement_as_sqlite_does() {
    let sqlite = SqliteStorage::in_memory().unwrap();
    let mock = MockStorage::new();
    let sqlite_topic = sqlite.general_scope().await.unwrap().id;
    let mock_topic = mock.general_scope().await.unwrap().id;

    for state in [
        TurnState::Completed,
        TurnState::Refused,
        TurnState::Incomplete,
        TurnState::Interrupted,
        TurnState::Failed,
        TurnState::Cancelled,
    ] {
        for settle_source_call in [false, true] {
            let (sqlite_thread, sqlite_turn, sqlite_anchors) =
                ended_turn(&sqlite, sqlite_topic, state.clone(), settle_source_call).await;
            let (mock_thread, mock_turn, mock_anchors) =
                ended_turn(&mock, mock_topic, state.clone(), settle_source_call).await;
            for (index, (&sqlite_anchor, &mock_anchor)) in
                sqlite_anchors.iter().zip(&mock_anchors).enumerate()
            {
                for (before, held) in [(false, false), (false, true), (true, false)] {
                    let sqlite_branch = sqlite
                        .create_branch_beside(
                            sqlite_thread,
                            sqlite_anchor,
                            before,
                            held.then_some(sqlite_turn),
                        )
                        .await
                        .unwrap();
                    let mock_branch = mock
                        .create_branch_beside(
                            mock_thread,
                            mock_anchor,
                            before,
                            held.then_some(mock_turn),
                        )
                        .await
                        .unwrap();
                    let expected = contents(&sqlite, sqlite_branch.child_thread_id).await;
                    let actual = contents(&mock, mock_branch.child_thread_id).await;
                    assert_eq!(
                        actual, expected,
                        "{state}, source settled {settle_source_call}, anchor {index}, before {before}, held {held}"
                    );
                    if !before && !held {
                        let turn = &actual.turns[0];
                        let (result, status) = started_call_settlement(&state);
                        assert_eq!(turn.state, state);
                        assert_eq!(actual.messages.len(), mock_anchors.len());
                        assert_eq!(turn.calls[0].status.as_deref(), Some(status));
                        assert_eq!(turn.calls[0].result.as_deref(), Some(result));
                    } else if before && index == 0 {
                        assert!(actual.turns.is_empty());
                    } else {
                        assert_eq!(actual.turns[0].state, TurnState::BranchPrefix);
                        assert!(actual.turns[0].calls[0].status.is_none());
                    }
                }
            }
            let source_call = mock
                .list_tool_calls_by_turn(mock_turn)
                .await
                .unwrap()
                .remove(0);
            assert_eq!(source_call.status.is_some(), settle_source_call);
        }
    }
}
