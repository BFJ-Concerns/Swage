use swage_core::Role;
use uuid::Uuid;

use crate::fixtures::{new_message, new_session};
use crate::{
    ContextSnapshotStore, ConversationStretch, MessageStore, NewMessage, NewThread, NewToolCall,
    NewTurn, SessionStore, SqliteStorage, ThreadStore, ToolCallStore, TopicStore, TurnState,
    TurnStore,
};

async fn conversation() -> (SqliteStorage, Uuid, Uuid) {
    let store = SqliteStorage::in_memory().unwrap();
    let topic = store.general_scope().await.unwrap();
    let session = store.create_session(new_session(topic.id)).await.unwrap();
    let thread = ThreadStore::create(
        &store,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id,
        },
    )
    .await
    .unwrap();
    let turn = store
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: thread.agent_id,
            state: TurnState::Completed,
            user_input: Some("start".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    (store, thread.id, turn.id)
}

async fn message(store: &SqliteStorage, thread: Uuid, turn: Uuid, position: i32) -> Uuid {
    let role = if position == 0 {
        Role::User
    } else {
        Role::Assistant
    };
    store
        .create_message(NewMessage {
            turn_id: Some(turn),
            ..new_message(thread, role, format!("message {position}"), position)
        })
        .await
        .unwrap()
        .id
}

fn stretch(
    thread_id: Uuid,
    turn_id: Uuid,
    sequence: usize,
    covered: Vec<Uuid>,
) -> ConversationStretch {
    ConversationStretch {
        thread_id,
        turn_id,
        sequence,
        covered,
        round: sequence + 1,
        summary: format!("summary {sequence}"),
        account: None,
        reason: "window".into(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stretches_append_once_in_order_and_only_within_their_thread() {
    let (store, thread, turn) = conversation().await;
    let one = message(&store, thread, turn, 0).await;
    let two = message(&store, thread, turn, 1).await;
    let sibling = ThreadStore::create(
        &store,
        NewThread {
            session_id: ThreadStore::get(&store, thread)
                .await
                .unwrap()
                .unwrap()
                .session_id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let foreign = store
        .create_message(new_message(sibling.id, Role::User, "elsewhere", 0))
        .await
        .unwrap();
    let first = stretch(thread, turn, 1, vec![one]);
    let second = stretch(thread, turn, 2, vec![two]);
    for invalid in [
        second.clone(),
        stretch(sibling.id, turn, 1, vec![foreign.id]),
        stretch(thread, turn, 1, vec![one, foreign.id]),
        stretch(thread, turn, 1, vec![one, one]),
    ] {
        assert!(store.save_stretch(invalid).await.is_err());
    }
    store.save_stretch(first.clone()).await.unwrap();
    assert!(store.save_stretch(first.clone()).await.is_err());
    assert!(
        store
            .save_stretch(stretch(thread, turn, 2, vec![one]))
            .await
            .is_err()
    );
    assert!(
        store
            .save_stretch_account(thread, 1, "early".into())
            .await
            .is_err()
    );
    store.save_stretch(second.clone()).await.unwrap();
    assert!(
        store
            .save_stretch_account(sibling.id, 2, "elsewhere".into())
            .await
            .is_err()
    );
    let (left, right) = tokio::join!(
        store.save_stretch_account(thread, 2, "joint".into()),
        store.save_stretch_account(thread, 2, "joint".into()),
    );
    assert_ne!(left.is_ok(), right.is_ok());
    assert!(
        store
            .save_stretch_account(thread, 2, "rewrite".into())
            .await
            .is_err()
    );
    assert!(
        store
            .conversation_stretches(sibling.id)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.conversation_stretches(thread).await.unwrap(),
        [
            first,
            ConversationStretch {
                account: Some("joint".into()),
                ..second
            }
        ]
    );
    ThreadStore::delete(&store, thread).await.unwrap();
    assert!(
        store
            .conversation_stretches(thread)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn masking_survives_removal_and_covers_secrets_registered_after_the_write() {
    let (store, thread, turn) = conversation().await;
    store.secret_values.replace(vec!["first-value".into()]);
    for sequence in 1..=3 {
        let id = message(&store, thread, turn, sequence as i32 - 1).await;
        store
            .save_stretch(ConversationStretch {
                summary: "first-value later-value".into(),
                reason: "first-value later-value".into(),
                account: (sequence == 3).then(|| "first-value later-value".into()),
                ..stretch(thread, turn, sequence, vec![id])
            })
            .await
            .unwrap();
    }
    store
        .save_stretch_account(thread, 2, "first-value later-value".into())
        .await
        .unwrap();
    store.secret_values.replace(vec!["later-value".into()]);
    let masked = "[REDACTED_SECRET] [REDACTED_SECRET]";
    let entries = store.conversation_stretches(thread).await.unwrap();
    assert_eq!(entries.len(), 3);
    for entry in entries {
        assert_eq!(entry.summary, masked);
        assert_eq!(entry.reason, masked);
        assert_eq!(
            entry.account.as_deref(),
            (entry.sequence > 1).then_some(masked)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn branches_keep_the_summary_and_account_as_of_their_separate_writes() {
    let (store, thread, turn) = conversation().await;
    let request = message(&store, thread, turn, 0).await;
    let call = store
        .create_tool_call(NewToolCall {
            turn_id: turn,
            agent_id: "gateway".into(),
            call_id: "call_1".into(),
            tool: "lookup".into(),
            arguments: "{}".into(),
            result: Some("found".into()),
            model_result: Some("found".into()),
            status: Some("success".into()),
            execution: None,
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
    store
        .save_stretch(stretch(thread, turn, 1, vec![request, call.id]))
        .await
        .unwrap();
    let reply = message(&store, thread, turn, 1).await;
    store
        .save_stretch(stretch(thread, turn, 2, vec![reply]))
        .await
        .unwrap();
    let middle = message(&store, thread, turn, 2).await;
    store
        .save_stretch_account(thread, 2, "both".into())
        .await
        .unwrap();
    let last = message(&store, thread, turn, 3).await;
    let branch = async |parent, anchor, before| {
        store
            .create_branch(parent, anchor, before)
            .await
            .unwrap()
            .child_thread_id
    };
    let full = branch(thread, last, false).await;
    let copied = store.list_messages_by_thread(full).await.unwrap();
    let copied_turn = copied[0].turn_id.unwrap();
    let copied_call = store.list_tool_calls_by_turn(copied_turn).await.unwrap()[0].id;
    assert_ne!(copied_turn, turn);
    assert_ne!(copied_call, call.id);
    assert_ne!(copied[0].id, request);
    assert_eq!(
        store.conversation_stretches(full).await.unwrap(),
        [
            stretch(full, copied_turn, 1, vec![copied[0].id, copied_call]),
            ConversationStretch {
                account: Some("both".into()),
                ..stretch(full, copied_turn, 2, vec![copied[1].id])
            }
        ]
    );
    assert_eq!(
        store
            .conversation_position(full, None, None)
            .await
            .unwrap()
            .prior_compacted_turns,
        1
    );
    for (parent, anchor) in [(thread, middle), (full, copied[2].id)] {
        let child = branch(parent, anchor, true).await;
        let entries = store.conversation_stretches(child).await.unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].account, None);
    }
    for before in [true, false] {
        let at_reply = branch(thread, reply, before).await;
        assert_eq!(
            store.conversation_stretches(at_reply).await.unwrap().len(),
            1
        );
    }
    let at_request = branch(thread, request, false).await;
    assert!(
        store
            .conversation_stretches(at_request)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_without_a_message_keeps_its_summary_and_the_chain_after_it() {
    let (store, thread, first) = conversation().await;
    let request = message(&store, thread, first, 0).await;
    let retry = store
        .create_turn(NewTurn {
            thread_id: thread,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    store
        .save_stretch(stretch(thread, retry.id, 1, vec![request]))
        .await
        .unwrap();
    store
        .update_turn_state(retry.id, TurnState::Cancelled)
        .await
        .unwrap();
    let next = store
        .create_turn(NewTurn {
            thread_id: thread,
            agent_id: "gateway".into(),
            state: TurnState::Completed,
            user_input: Some("continue".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let second = message(&store, thread, next.id, 1).await;
    store
        .save_stretch(stretch(thread, next.id, 2, vec![second]))
        .await
        .unwrap();
    store
        .save_stretch_account(thread, 2, "both".into())
        .await
        .unwrap();
    let mut anchor = message(&store, thread, next.id, 2).await;
    store
        .save_stretch(stretch(thread, next.id, 3, vec![anchor]))
        .await
        .unwrap();

    let mut parent = thread;
    for _ in 0..2 {
        let child = store
            .create_branch(parent, anchor, false)
            .await
            .unwrap()
            .child_thread_id;
        let rows = store.list_messages_by_thread(child).await.unwrap();
        assert_eq!(rows.len(), 3);
        let turns = store.list_turn_ids_in_written_order(child).await.unwrap();
        assert_eq!(turns.len(), 3);
        assert_eq!(rows[0].turn_id, Some(turns[0]));
        assert_eq!(rows[1].turn_id, Some(turns[2]));
        assert_eq!(
            store.conversation_stretches(child).await.unwrap(),
            [
                stretch(child, turns[1], 1, vec![rows[0].id]),
                ConversationStretch {
                    account: Some("both".into()),
                    ..stretch(child, turns[2], 2, vec![rows[1].id])
                }
            ]
        );
        parent = child;
        anchor = rows[2].id;
    }
}
