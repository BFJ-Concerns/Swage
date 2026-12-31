use super::*;
use crate::fixtures::append_message;
use crate::model::{
    AppendMessage, HelperFailures, NewAgentMessage, NewToolCall, NewTurn, QueuedTurnOptions,
    ResultInAnswer,
};
use crate::request_input::{DelegationOffer, InputOffer, InputOrigin, InputReceipt, ReceivedBy};
use crate::store::{AgentMessageStore, ToolCallStore};
use serde_json::json;
use swage_core::{MessageKind, MessageStatus};

async fn turn(
    storage: &SqliteStorage,
    thread: Uuid,
    state: TurnState,
    parent: Option<Uuid>,
) -> Uuid {
    storage
        .create_turn(NewTurn {
            thread_id: thread,
            agent_id: "gateway".into(),
            state,
            user_input: None,
            parent_turn_id: parent,
        })
        .await
        .unwrap()
        .id
}

async fn result(storage: &SqliteStorage, payload: serde_json::Value) -> Uuid {
    let message = |kind, correlation_id, payload| NewAgentMessage {
        topic_id: None,
        lifetime_secs: if kind == MessageKind::Result { 0 } else { 3600 },
        sender_agent_id: "helper".into(),
        recipient_agent_id: "gateway".into(),
        kind,
        correlation_id,
        payload,
    };
    let task = storage
        .create_agent_message(message(
            MessageKind::Delegate,
            None,
            json!({"task": "look"}),
        ))
        .await
        .unwrap()
        .id;
    storage
        .create_agent_message(message(MessageKind::Result, Some(task), payload))
        .await
        .unwrap()
        .id
}

async fn status(storage: &SqliteStorage, id: Uuid) -> MessageStatus {
    storage.get_agent_message(id).await.unwrap().unwrap().status
}

/// A program that cannot say what its model read has still been handed the
/// result: the turn's record shows it, once, and nothing gives it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_handed_to_a_program_is_recorded_once_in_the_turn_it_reached() {
    let (storage, _, thread) = session_and_thread_in(SqliteStorage::in_memory().unwrap()).await;
    let running = turn(&storage, thread, TurnState::Processing, None).await;
    let id = result(&storage, json!({"response": "found it"})).await;
    let offer = InputOffer {
        turn_id: running,
        round: 1,
        position: 0,
        origin: InputOrigin::Delegation { message_id: id },
    };
    storage
        .offer_delegation_results(vec![DelegationOffer {
            offer: offer.clone(),
            rendered_content: "The helper found it".into(),
            framed_content: "framed".into(),
        }])
        .await
        .unwrap();
    let receipt = InputReceipt {
        offer,
        request: ReceivedBy::SentToProgram {
            program: "Codex".into(),
            after_call_position: None,
        },
    };
    for _ in 0..2 {
        storage
            .confirm_program_steering(receipt.clone())
            .await
            .unwrap();
    }
    let rows = storage.list_messages_by_thread(thread).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].turn_id, Some(running));
    assert_eq!(rows[0].origin, MessageOrigin::Delegation);
    assert_eq!(rows[0].content, "The helper found it");
    assert_eq!(
        storage.steering_receipts(&[running]).await.unwrap(),
        [receipt]
    );
    assert_eq!(status(&storage, id).await, MessageStatus::Delivered);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_result_sets_its_conversation_going_once_and_never_for_stopped_work() {
    let (storage, session, thread) =
        session_and_thread_in(SqliteStorage::in_memory().unwrap()).await;
    let going_on_from = |turn: Uuid| NewQueuedTurnInput {
        origin: MessageOrigin::Delegation,
        turn_options: Some(QueuedTurnOptions {
            resume_turns: vec![turn],
            ..Default::default()
        }),
        ..queued(session, thread, "the result")
    };
    let sent_by = turn(&storage, thread, TurnState::Completed, None).await;
    let first = result(&storage, json!({"response": "one"})).await;
    let taken = storage
        .enqueue_helper_result(first, going_on_from(sent_by))
        .await
        .unwrap();
    assert_eq!(taken.len(), 1);
    assert_eq!(status(&storage, first).await, MessageStatus::Delivered);
    let again = storage
        .enqueue_helper_result(first, going_on_from(sent_by))
        .await
        .unwrap();
    assert!(again.is_empty());
    let recorded = storage
        .append_helper_result(first, append_message(thread, Role::User, "the result"))
        .await
        .unwrap();
    assert!(recorded.is_none());

    let stopped = turn(&storage, thread, TurnState::Cancelled, None).await;
    let late = result(&storage, json!({"response": "two"})).await;
    let started = storage
        .enqueue_helper_result(late, going_on_from(stopped))
        .await
        .unwrap();
    assert!(started.is_empty());
    assert_eq!(status(&storage, late).await, MessageStatus::Pending);
    let waiting = storage.list_queued_turn_inputs(session).await.unwrap();
    assert_eq!(waiting.len(), 1);
}

/// Swage may be closed for longer than a message between agents is kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_waits_for_its_conversation_however_long_that_takes() {
    let (storage, _, thread) = session_and_thread_in(SqliteStorage::in_memory().unwrap()).await;
    let waiting = result(
        &storage,
        json!({"response": "done", "parent_thread_id": thread}),
    )
    .await;
    let unaddressed = result(&storage, json!({"response": "done"})).await;
    assert_eq!(storage.expire_due_messages().await.unwrap(), 1);
    assert_eq!(status(&storage, unaddressed).await, MessageStatus::Failed);
    let left: Vec<_> = storage
        .list_waiting_helper_results()
        .await
        .unwrap()
        .into_iter()
        .map(|result| result.id)
        .collect();
    assert_eq!(left, [waiting]);
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_in_a_row_end_with_a_success_or_the_persons_next_message() {
    let (storage, session, thread) =
        session_and_thread_in(SqliteStorage::in_memory().unwrap()).await;
    let helper_of = async |parent: Uuid, mut payload: serde_json::Value| {
        let child_thread = ThreadStore::create(
            &storage,
            NewThread {
                session_id: session,
                agent_id: "helper".into(),
            },
        )
        .await
        .unwrap();
        let child = turn(&storage, child_thread.id, TurnState::Failed, Some(parent)).await;
        payload["parent_thread_id"] = json!(thread);
        payload["child_turn_id"] = json!(child);
        result(&storage, payload).await;
    };
    let failed = || json!({"error": "no such file"});
    let parent = async || turn(&storage, thread, TurnState::Completed, None).await;
    let count = async || storage.helper_failures_in_a_row(thread).await.unwrap();

    helper_of(parent().await, failed()).await;
    helper_of(parent().await, json!({"response": "done"})).await;
    assert_eq!(count().await, HelperFailures::default());

    // Two sent together, then one more; one that was stopped is no failure.
    let both = parent().await;
    helper_of(both, failed()).await;
    helper_of(both, failed()).await;
    helper_of(parent().await, json!({"error": "stopped", "stopped": true})).await;
    helper_of(parent().await, failed()).await;
    assert_eq!(
        count().await,
        HelperFailures {
            helpers: 3,
            turns: 2
        }
    );

    storage
        .append_message(AppendMessage {
            origin: MessageOrigin::User,
            ..append_message(thread, Role::User, "try the other folder")
        })
        .await
        .unwrap();
    assert_eq!(count().await, HelperFailures::default());
}

/// A name that has been given to a second task answers with that one, and a
/// helper of another conversation is never taken for this one's.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_is_known_by_its_last_result_in_its_own_conversation() {
    let storage = SqliteStorage::in_memory().unwrap();
    let (here, elsewhere, child) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let gave = async |parent: Uuid, response: &str| {
        let payload = json!({
            "response": response,
            "parent_session_id": parent,
            "child_session_id": child,
            "child_name": "scout",
        });
        result(&storage, payload).await
    };
    gave(here, "first").await;
    let last = gave(here, "second").await;
    let other = gave(elsewhere, "other").await;

    let known = async |parent: Uuid, helper: &str| {
        storage
            .last_helper_result(parent, helper)
            .await
            .unwrap()
            .map(|result| result.id)
    };
    assert_eq!(known(here, "scout").await, Some(last));
    assert_eq!(known(here, &child.to_string()).await, Some(last));
    assert_eq!(known(elsewhere, "scout").await, Some(other));
    assert_eq!(known(here, "nobody").await, None);
}

async fn call(storage: &SqliteStorage, turn_id: Uuid, id: &str, parent: Option<&str>) -> Uuid {
    storage
        .create_tool_call(NewToolCall {
            execution: None,
            turn_id,
            agent_id: "gateway".into(),
            call_id: id.into(),
            tool: "delegate_wait".into(),
            arguments: "{}".into(),
            result: None,
            model_result: None,
            status: None,
            duration_ms: None,
            truncated: false,
            total_bytes: None,
            provider_round: 0,
            position: 0,
            parent_call_id: parent.map(str::to_owned),
            display_summary: None,
        })
        .await
        .unwrap()
        .id
}

async fn settle(storage: &SqliteStorage, call: Uuid, status: &str) {
    storage
        .update_tool_call_result(call, "{}", "{}", status, 1, false, None, None, None)
        .await
        .unwrap();
}

async fn waiting(storage: &SqliteStorage) -> Vec<Uuid> {
    let waiting = storage.list_pending_for_agent("gateway").await.unwrap();
    waiting
        .into_iter()
        .filter(|message| message.kind == MessageKind::Result)
        .map(|result| result.id)
        .collect()
}

fn as_they_are(results: &[Uuid]) -> Vec<ResultInAnswer> {
    let given = |id: &Uuid| ResultInAnswer {
        message_id: *id,
        refused: None,
    };
    results.iter().map(given).collect()
}

/// A result that a call gives is nobody else's while the call runs, and has
/// reached the agent only once the call's success is recorded. However else the
/// call ends, the result waits as it did.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_leaves_the_mailbox_with_the_answer_that_gives_it() {
    let (storage, _, thread) = session_and_thread_in(SqliteStorage::in_memory().unwrap()).await;
    let running = turn(&storage, thread, TurnState::Processing, None).await;
    let id = result(&storage, json!({"response": "found it"})).await;

    for ending in ["error", "cancelled"] {
        let cut_short = call(&storage, running, ending, None).await;
        let beside = call(&storage, running, "beside", None).await;
        let give = async |call| {
            storage
                .give_results_in_answer(call, as_they_are(&[id]))
                .await
                .unwrap()
        };
        assert_eq!(give(cut_short).await, [id]);
        assert!(give(beside).await.is_empty());
        assert!(waiting(&storage).await.is_empty());
        assert_eq!(status(&storage, id).await, MessageStatus::Pending);
        settle(&storage, cut_short, ending).await;
        assert_eq!(waiting(&storage).await, [id]);
        settle(&storage, beside, "success").await;
        assert_eq!(waiting(&storage).await, [id]);
        assert!(give(cut_short).await.is_empty(), "the call has ended");
    }

    // Swage closed during the call, and has ended its turn since.
    let lost = call(&storage, running, "lost", None).await;
    storage
        .give_results_in_answer(lost, as_they_are(&[id]))
        .await
        .unwrap();
    storage
        .update_turn_state(running, TurnState::Failed)
        .await
        .unwrap();
    assert_eq!(waiting(&storage).await, [id]);

    let running = turn(&storage, thread, TurnState::Processing, None).await;
    let refused = result(&storage, json!({"response": "secret"})).await;
    let answers = call(&storage, running, "answers", None).await;
    let mut given = as_they_are(&[id, refused]);
    given[1].refused = Some("quarantined".into());
    storage
        .give_results_in_answer(answers, given)
        .await
        .unwrap();
    settle(&storage, answers, "success").await;
    assert_eq!(status(&storage, id).await, MessageStatus::Delivered);
    let kept = storage.get_agent_message(refused).await.unwrap().unwrap();
    assert_eq!(kept.status, MessageStatus::Failed);
    assert_eq!(kept.failure_reason.as_deref(), Some("quarantined"));
}

/// What a program was given by a call of its own reaches the agent with the
/// program's answer, and not where the program fails first.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_given_to_a_program_goes_with_the_programs_answer() {
    let (storage, _, thread) = session_and_thread_in(SqliteStorage::in_memory().unwrap()).await;
    let running = turn(&storage, thread, TurnState::Processing, None).await;
    let id = result(&storage, json!({"response": "found it"})).await;
    for (program, ending, left) in [("first", "error", vec![id]), ("second", "success", vec![])] {
        let runs = call(&storage, running, program, None).await;
        let own = call(&storage, running, "nested", Some(program)).await;
        storage
            .give_results_in_answer(own, as_they_are(&[id]))
            .await
            .unwrap();
        settle(&storage, own, "success").await;
        assert_eq!(status(&storage, id).await, MessageStatus::Pending);
        assert!(waiting(&storage).await.is_empty());
        settle(&storage, runs, ending).await;
        assert_eq!(waiting(&storage).await, left);
    }
    assert_eq!(status(&storage, id).await, MessageStatus::Delivered);
}
