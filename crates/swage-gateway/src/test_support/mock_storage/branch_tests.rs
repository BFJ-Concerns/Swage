//! The mock store branches a thread as the SQLite store does, so a gateway
//! test over the mock reads the turns, tool calls and attachments a branch
//! would have in the product.

use swage_core::Role;
use swage_storage::SqliteStorage;
use swage_storage::model::{NewMessage, NewThread, NewToolCall, NewTurn, TurnState};
use swage_storage::store::{
    MessageStore, SessionStore, ThreadStore, ToolCallStore, TopicStore, TurnStore,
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

/// A branch turn's state, reply, and tool calls with their results.
#[derive(Debug, PartialEq)]
struct BranchTurn {
    state: TurnState,
    reply: Option<String>,
    calls: Vec<(String, Option<String>)>,
}

trait BranchStore: SessionStore + ThreadStore + TurnStore + MessageStore + ToolCallStore {}
impl<S: SessionStore + ThreadStore + TurnStore + MessageStore + ToolCallStore> BranchStore for S {}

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
    let turns = storage
        .list_turns_by_thread(branch.child_thread_id)
        .await
        .unwrap();
    let mut messages = storage
        .list_messages_by_thread(branch.child_thread_id)
        .await
        .unwrap();
    messages.sort_by_key(|message| message.position);
    let mut turn_contents = Vec::new();
    for turn in &turns {
        let calls = storage
            .list_tool_calls_by_turn(turn.id)
            .await
            .unwrap()
            .into_iter()
            .map(|call| (call.call_id, call.result))
            .collect();
        turn_contents.push(BranchTurn {
            state: turn.state.clone(),
            reply: turn.assistant_response.clone(),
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

/// Branch at each cut both stores are asked for, and return what each
/// branch holds.
async fn cuts(storage: &dyn BranchStore, topic_id: Uuid) -> Vec<BranchContents> {
    let mut branches = Vec::new();
    for (message, before) in [(1, false), (2, false), (3, true)] {
        let (thread_id, messages) = two_turns(storage, topic_id).await;
        branches.push(branch_contents(storage, thread_id, messages[message], before).await);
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
}
