use super::*;
use crate::fixtures::append_message;
use crate::model::{
    AppendMessage, HelperFailures, NewAgentMessage, NewToolCall, NewTurn, QueuedTurnOptions,
    ResultInAnswer,
};
use crate::request_input::{DelegationOffer, InputOffer, InputOrigin, InputReceipt, ReceivedBy};
use crate::store::{AgentMessageStore, ApprovalStore, ToolCallStore};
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
    child_result(storage, json!({"task": "look"}), payload).await
}

async fn child_result(
    storage: &SqliteStorage,
    task: serde_json::Value,
    payload: serde_json::Value,
) -> Uuid {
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
        .create_agent_message(message(MessageKind::Delegate, None, task))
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
            refused: None,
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
        .enqueue_helper_result(first, None, going_on_from(sent_by))
        .await
        .unwrap();
    assert_eq!(taken.len(), 1);
    assert_eq!(status(&storage, first).await, MessageStatus::Delivered);
    let again = storage
        .enqueue_helper_result(first, None, going_on_from(sent_by))
        .await
        .unwrap();
    assert!(again.is_empty());
    let recorded = storage
        .append_helper_result(
            first,
            None,
            append_message(thread, Role::User, "the result"),
        )
        .await
        .unwrap();
    assert!(recorded.is_none());

    let stopped = turn(&storage, thread, TurnState::Cancelled, None).await;
    let late = result(&storage, json!({"response": "two"})).await;
    let started = storage
        .enqueue_helper_result(late, None, going_on_from(stopped))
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

    // One that fails after another sent with it got something done is part of
    // what was done, not a first failure.
    let mixed = parent().await;
    helper_of(mixed, json!({"response": "done"})).await;
    helper_of(mixed, failed()).await;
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
            "parent_thread_id": parent,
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

/// A branch knows a helper by what its own history holds: a result delivered
/// before the message it was branched at, and none that came to the other
/// thread after.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_knows_the_helpers_whose_results_it_was_branched_with() {
    let (storage, _, first) = session_and_thread_in(SqliteStorage::in_memory().unwrap()).await;
    let delivered = async |parent: Uuid, name: &str| {
        let payload = json!({"parent_thread_id": parent, "child_name": name});
        let id = result(&storage, payload).await;
        storage
            .update_agent_message_status(id, MessageStatus::Delivered, None)
            .await
            .unwrap();
        id
    };
    let branched = async |from: Uuid| {
        let message = storage
            .append_message(append_message(from, Role::User, "and then?"))
            .await
            .unwrap();
        storage
            .create_branch(from, message.id, false)
            .await
            .unwrap()
            .child_thread_id
    };
    let known = async |thread: Uuid, helper: &str| {
        storage
            .last_helper_result(thread, helper)
            .await
            .unwrap()
            .map(|result| result.id)
    };

    let early = delivered(first, "scout").await;
    let second = branched(first).await;
    let late = delivered(first, "scout").await;
    let waiting = json!({"parent_thread_id": first, "child_name": "gauge"});
    let waiting = result(&storage, waiting).await;
    let third = branched(second).await;
    let own = delivered(third, "scout").await;

    assert_eq!(known(first, "scout").await, Some(late));
    assert_eq!(known(second, "scout").await, Some(early));
    assert_eq!(known(third, "scout").await, Some(own));
    assert_eq!(known(first, "gauge").await, Some(waiting));
    assert_eq!(known(second, "gauge").await, None);
    let fourth = branched(second).await;
    assert_eq!(known(fourth, "scout").await, Some(early));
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
                .in_answer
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

/// The program can hold an unsent candidate across a permission question.
/// A wait can still take it. Neither an old candidate nor a fresh poll can
/// then send it, even before the wait's answer is recorded.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_can_take_a_result_until_the_program_starts_sending_it() {
    let (storage, _, thread) = session_and_thread_in(SqliteStorage::in_memory().unwrap()).await;
    let running = turn(&storage, thread, TurnState::Processing, None).await;
    let id = result(&storage, json!({"response": "found it"})).await;
    let offer = InputOffer {
        turn_id: running,
        round: 1,
        position: 0,
        origin: InputOrigin::Delegation { message_id: id },
    };
    let poll = async || {
        storage
            .offer_delegation_results(vec![DelegationOffer {
                offer: offer.clone(),
                rendered_content: "found it".into(),
                framed_content: "framed".into(),
                refused: None,
            }])
            .await
            .unwrap();
    };
    poll().await;
    let first = call(&storage, running, "first", None).await;
    let give = async |call| {
        storage
            .give_results_in_answer(call, as_they_are(&[id]))
            .await
            .unwrap()
    };
    assert_eq!(give(first).await.in_answer, [id]);
    assert!(!storage.begin_sending_result(&offer).await.unwrap());
    poll().await;
    assert!(!storage.begin_sending_result(&offer).await.unwrap());
    settle(&storage, first, "cancelled").await;
    assert_eq!(waiting(&storage).await, [id]);

    poll().await;
    assert!(storage.begin_sending_result(&offer).await.unwrap());
    let second = call(&storage, running, "second", None).await;
    let answer = give(second).await;
    assert!(answer.in_answer.is_empty());
    assert_eq!(answer.in_conversation, [id]);
    settle(&storage, second, "success").await;
    // No receipt before the turn ended. A later wait can still give it.
    storage
        .update_turn_state(running, TurnState::Completed)
        .await
        .unwrap();
    let next = turn(&storage, thread, TurnState::Processing, None).await;
    let last = call(&storage, next, "last", None).await;
    assert_eq!(give(last).await.in_answer, [id]);
    settle(&storage, last, "success").await;
    assert_eq!(status(&storage, id).await, MessageStatus::Delivered);
}

/// A child's failure is the waiting delegate's answer. A call that is
/// taken back before giving it must leave that failure for the conversation.
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_delegate_gives_its_childs_error_only_when_it_answers() {
    let (storage, _, thread) = session_and_thread_in(SqliteStorage::in_memory().unwrap()).await;
    let running = turn(&storage, thread, TurnState::Processing, None).await;
    for (ending, expected) in [
        ("error", MessageStatus::Delivered),
        ("cancelled", MessageStatus::Pending),
    ] {
        let delegate = call(&storage, running, ending, None).await;
        let id = child_result(
            &storage,
            json!({"task":"look", "wait_call_id":delegate}),
            json!({"error":"no reply"}),
        )
        .await;
        assert!(waiting(&storage).await.is_empty());
        settle(&storage, delegate, ending).await;
        assert_eq!(status(&storage, id).await, expected);
    }
}

/// The input that sets `session` going again with a helper's result.
fn going_on(session: Uuid, thread: Uuid, sent_by: Uuid) -> NewQueuedTurnInput {
    NewQueuedTurnInput {
        origin: MessageOrigin::Delegation,
        turn_options: Some(QueuedTurnOptions {
            resume_turns: vec![sent_by],
            delivered: true,
            ..Default::default()
        }),
        ..queued(session, thread, "the result")
    }
}

/// A conversation stopped while only its helpers were at work starts nothing
/// with what they bring back, before or after a restart: the turn that sent
/// them had finished, and is not itself what was stopped. What the person
/// asks for afterwards goes on as ever.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_conversation_is_not_set_going_by_a_helper_it_had_sent() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("store.db");
    let (storage, session, thread) =
        session_and_thread_in(SqliteStorage::open(&file).unwrap()).await;
    let sent_by = turn(&storage, thread, TurnState::Completed, None).await;
    let queued_already = result(&storage, json!({"response": "one"})).await;
    let taken = storage
        .enqueue_helper_result(queued_already, None, going_on(session, thread, sent_by))
        .await
        .unwrap();
    assert_eq!(taken.len(), 1);
    storage
        .enqueue_turn_input(queued(session, thread, "And in inches?"))
        .await
        .unwrap();
    storage
        .record_conversation_stopped(session, "stopped by the person", chrono::Utc::now())
        .await
        .unwrap();
    drop(storage);

    let storage = SqliteStorage::open(&file).unwrap();
    assert_eq!(
        storage.sessions_with_queue_to_run().await.unwrap(),
        Vec::<Uuid>::new(),
        "a restart leaves the work stopped"
    );
    let late = result(&storage, json!({"response": "two"})).await;
    let started = storage
        .enqueue_helper_result(late, None, going_on(session, thread, sent_by))
        .await
        .unwrap();
    assert!(started.is_empty());
    assert_eq!(status(&storage, late).await, MessageStatus::Pending);

    // What had been queued is not lost with the start it would have made.
    let stopped = storage.take_stopped_continuations().await.unwrap();
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].queued_id, queued_already);
    let rows = storage.list_messages_by_thread(thread).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].content, "the result");
    assert!(rows[0].delivered);

    // The person's own message waited: it does not drain on its own, and runs
    // with their next.
    assert!(
        storage
            .drain_queued_turn_inputs(session, "gateway")
            .await
            .unwrap()
            .is_none(),
        "a message queued before Stop waits until the person sends another"
    );
    let next = queued(session, thread, "Go on, then");
    storage.enqueue_turn_input(next).await.unwrap();
    assert_eq!(
        storage.sessions_with_queue_to_run().await.unwrap(),
        [session]
    );
    let run = storage
        .drain_queued_turn_inputs(session, "gateway")
        .await
        .unwrap()
        .expect("the messages run");
    assert_eq!(
        run.turn.user_input.as_deref(),
        Some("And in inches?\n\nGo on, then")
    );
    storage
        .update_turn_state(run.turn.id, TurnState::Completed)
        .await
        .unwrap();
    let asked_for_since = result(&storage, json!({"response": "three"})).await;
    let started = storage
        .enqueue_helper_result(
            asked_for_since,
            None,
            going_on(session, thread, run.turn.id),
        )
        .await
        .unwrap();
    assert_eq!(started.len(), 1);
}

/// A Stop that comes as a turn takes up a helper's result, before the turn has
/// begun, leaves the result with that turn. Put back in the queue it would
/// start the same work again.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_whose_turn_is_stopped_as_it_starts_does_not_start_another() {
    let (storage, session, thread) =
        session_and_thread_in(SqliteStorage::in_memory().unwrap()).await;
    let sent_by = turn(&storage, thread, TurnState::Completed, None).await;
    let id = result(&storage, json!({"response": "one"})).await;
    storage
        .enqueue_helper_result(id, None, going_on(session, thread, sent_by))
        .await
        .unwrap();
    let run = storage
        .drain_queued_turn_inputs(session, "gateway")
        .await
        .unwrap()
        .expect("the result starts a turn");
    let restored = storage.restore_unadmitted_queue(run.turn.id).await.unwrap();
    assert!(restored.is_none());
    storage
        .update_turn_state(run.turn.id, TurnState::Cancelled)
        .await
        .unwrap();
    assert!(
        storage
            .list_queued_turn_inputs(session)
            .await
            .unwrap()
            .is_empty()
    );
    let rows = storage.list_messages_by_thread(thread).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].content, "the result");
    assert_eq!(rows[0].history, crate::model::MessageHistory::Replay);
}

/// A result that a hook kept from the agent leaves the mailbox in the write
/// that tells the agent so, whichever way it is told, and says why there.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_kept_from_the_agent_is_taken_out_with_the_notice_that_says_so() {
    let (storage, session, thread) =
        session_and_thread_in(SqliteStorage::in_memory().unwrap()).await;
    let why = || Some("quarantined".to_owned());
    let running = turn(&storage, thread, TurnState::Processing, None).await;

    let offered = result(&storage, json!({"response": "secret plans"})).await;
    let offer = InputOffer {
        turn_id: running,
        round: 1,
        position: 0,
        origin: InputOrigin::Delegation {
            message_id: offered,
        },
    };
    storage
        .offer_delegation_results(vec![DelegationOffer {
            offer: offer.clone(),
            rendered_content: "It was blocked (quarantined).".into(),
            framed_content: "framed".into(),
            refused: why(),
        }])
        .await
        .unwrap();
    assert_eq!(status(&storage, offered).await, MessageStatus::Pending);
    storage
        .confirm_program_steering(InputReceipt {
            offer,
            request: ReceivedBy::SentToProgram {
                program: "Codex".into(),
                after_call_position: None,
            },
        })
        .await
        .unwrap();

    let recorded = result(&storage, json!({"response": "secret plans"})).await;
    let notice = append_message(thread, Role::User, "It was blocked (quarantined).");
    storage
        .append_helper_result(recorded, why(), notice)
        .await
        .unwrap()
        .expect("the notice is recorded");

    let starts = result(&storage, json!({"response": "secret plans"})).await;
    let started = storage
        .enqueue_helper_result(starts, why(), going_on(session, thread, running))
        .await
        .unwrap();
    assert_eq!(started.len(), 1);

    for id in [offered, recorded, starts] {
        let result = storage.get_agent_message(id).await.unwrap().unwrap();
        assert_eq!(result.status, MessageStatus::Failed);
        assert_eq!(result.failure_reason.as_deref(), Some("quarantined"));
        assert!(result.delivered_at.is_none());
    }
    let told = storage.list_messages_by_thread(thread).await.unwrap();
    assert_eq!(told.len(), 2, "{told:?}");
}

/// Swage can close after a helper's result has left the queue and before the
/// agent has taken it in. The result goes back, for the next start to begin
/// with. Where the work was stopped it starts nothing, and the conversation
/// has it for when the person writes.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_no_turn_took_in_goes_back_in_the_queue() {
    for stopped in [false, true] {
        let (storage, session, thread) =
            session_and_thread_in(SqliteStorage::in_memory().unwrap()).await;
        let sent_by = turn(&storage, thread, TurnState::Completed, None).await;
        let id = result(&storage, json!({"response": "one"})).await;
        storage
            .enqueue_helper_result(id, None, going_on(session, thread, sent_by))
            .await
            .unwrap();
        let begun = storage
            .drain_queued_turn_inputs(session, "gateway")
            .await
            .unwrap()
            .expect("a turn begins with the result");
        if stopped {
            storage
                .record_conversation_stopped(session, "stopped by the person", Utc::now())
                .await
                .unwrap();
        }
        storage
            .update_turn_state(begun.turn.id, TurnState::Interrupted)
            .await
            .unwrap();
        storage
            .settle_queued_input(begun.turn.id, crate::model::QueuedInputAdmission::Unreached)
            .await
            .unwrap();

        let rows = storage.list_messages_by_thread(thread).await.unwrap();
        let to_run = storage.sessions_with_queue_to_run().await.unwrap();
        if stopped {
            assert!(to_run.is_empty());
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].history, crate::model::MessageHistory::Replay);
            continue;
        }
        assert!(rows.is_empty(), "{rows:?}");
        assert_eq!(to_run, [session]);
        let again = storage
            .drain_queued_turn_inputs(session, "gateway")
            .await
            .unwrap()
            .expect("the next turn begins with it");
        assert_eq!(again.messages.len(), 1);
        assert_eq!(again.messages[0].content, "the result");
        assert!(again.messages[0].delivered);
    }
}

/// A turn that Swage closed on ends as stopped where the person had stopped
/// it, or the work it was done for. An earlier Stop is no Stop of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_swage_closed_on_ends_as_stopped_with_the_work_it_was_for() {
    let (storage, session, thread) =
        session_and_thread_in(SqliteStorage::in_memory().unwrap()).await;
    let sent_by = turn(&storage, thread, TurnState::Completed, None).await;
    let elsewhere = storage
        .get_session(session)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let helpers = storage
        .create_session(new_session(elsewhere))
        .await
        .unwrap()
        .id;
    let helpers_thread = ThreadStore::create(
        &storage,
        NewThread {
            session_id: helpers,
            agent_id: "helper".into(),
        },
    )
    .await
    .unwrap()
    .id;
    let helper = turn(
        &storage,
        helpers_thread,
        TurnState::Processing,
        Some(sent_by),
    )
    .await;
    let stop = async |at| {
        storage
            .record_conversation_stopped(session, "stopped by the person", at)
            .await
            .unwrap();
        let stopped = storage.end_stopped_turn(helpers_thread, helper).await;
        let helper = storage.get_turn(helper).await.unwrap().unwrap();
        (stopped.unwrap(), helper.state)
    };
    let earlier = Utc::now() - chrono::Duration::hours(1);
    assert_eq!(stop(earlier).await, (false, TurnState::Processing));
    assert_eq!(stop(Utc::now()).await, (true, TurnState::Cancelled));
}

/// Stopping a single turn holds messages queued before that Stop, across a
/// restart as well as live, until the person sends another. A turn Stop marked
/// `hold_queue = false` (Interrupt-and-send, or a helper that had not claimed
/// its conversation) leaves the queue free to run.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_stop_holds_its_conversations_queue_unless_left_open() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("store.db");
    let (storage, session, thread) =
        session_and_thread_in(SqliteStorage::open(&file).unwrap()).await;
    let running = turn(&storage, thread, TurnState::Processing, None).await;
    storage
        .enqueue_turn_input(queued(session, thread, "Also weigh it."))
        .await
        .unwrap();
    storage
        .record_turn_stop(running, "stopped by the person", Utc::now(), true)
        .await
        .unwrap();
    storage
        .update_turn_state(running, TurnState::Cancelled)
        .await
        .unwrap();
    drop(storage);

    let storage = SqliteStorage::open(&file).unwrap();
    assert!(
        storage
            .sessions_with_queue_to_run()
            .await
            .unwrap()
            .is_empty(),
        "a restart keeps the waiting message held after a turn Stop"
    );
    assert!(
        storage
            .drain_queued_turn_inputs(session, "gateway")
            .await
            .unwrap()
            .is_none(),
        "the held message does not drain before the person writes again"
    );

    storage
        .enqueue_turn_input(queued(session, thread, "Now weigh it."))
        .await
        .unwrap();
    assert_eq!(
        storage.sessions_with_queue_to_run().await.unwrap(),
        [session]
    );
    let drained = storage
        .drain_queued_turn_inputs(session, "gateway")
        .await
        .unwrap()
        .expect("a post-Stop message runs both");
    assert_eq!(
        drained.turn.user_input.as_deref(),
        Some("Also weigh it.\n\nNow weigh it.")
    );
    storage
        .update_turn_state(drained.turn.id, TurnState::Completed)
        .await
        .unwrap();

    // A turn Stop that does not hold the queue (Interrupt-and-send, or a
    // helper that had not claimed the conversation) leaves queued work free.
    let interrupted = turn(&storage, thread, TurnState::Processing, None).await;
    storage
        .enqueue_turn_input(queued(session, thread, "Do this instead."))
        .await
        .unwrap();
    storage
        .record_turn_stop(interrupted, "stopped by the person", Utc::now(), false)
        .await
        .unwrap();
    storage
        .update_turn_state(interrupted, TurnState::Cancelled)
        .await
        .unwrap();
    assert_eq!(
        storage.sessions_with_queue_to_run().await.unwrap(),
        [session]
    );
    let drained = storage
        .drain_queued_turn_inputs(session, "gateway")
        .await
        .unwrap()
        .expect("the replacement message drains at once");
    assert_eq!(drained.turn.user_input.as_deref(), Some("Do this instead."));
}

/// An ancestor Stop holds waiting messages in every delegated helper it ended
/// regardless of depth, without holding sibling branches, unrelated turns in a
/// helper's conversation, or work started after a prior Stop.
#[tokio::test(flavor = "multi_thread")]
async fn an_ancestor_stop_holds_its_ended_helpers_queue_without_touching_unrelated_work() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("store.db");
    let (storage, top, top_thread) =
        session_and_thread_in(SqliteStorage::open(&file).unwrap()).await;
    let topic = storage.get_session(top).await.unwrap().unwrap().topic_id;
    let new_conv = async |storage: &SqliteStorage, agent: &str| {
        let session = storage.create_session(new_session(topic)).await.unwrap().id;
        let thread = ThreadStore::create(
            storage,
            NewThread {
                session_id: session,
                agent_id: agent.into(),
            },
        )
        .await
        .unwrap()
        .id;
        (session, thread)
    };
    let (mid, mid_thread) = new_conv(&storage, "helper").await;
    let (deep, deep_thread) = new_conv(&storage, "helper").await;
    let (sibling, sibling_thread) = new_conv(&storage, "helper").await;

    // 1. Stop on `mid_t1` holds `deep` across reopen without touching `sibling`.
    let top_t1 = turn(&storage, top_thread, TurnState::Processing, None).await;
    let mid_t1 = turn(&storage, mid_thread, TurnState::Processing, Some(top_t1)).await;
    let deep_t1 = turn(&storage, deep_thread, TurnState::Processing, Some(mid_t1)).await;
    let sib_t1 = turn(
        &storage,
        sibling_thread,
        TurnState::Processing,
        Some(top_t1),
    )
    .await;
    storage
        .enqueue_turn_input(queued(deep, deep_thread, "Also weigh it."))
        .await
        .unwrap();
    storage
        .enqueue_turn_input(queued(sibling, sibling_thread, "Keep measuring."))
        .await
        .unwrap();
    storage
        .record_turn_stop(mid_t1, "stopped by the person", Utc::now(), true)
        .await
        .unwrap();
    storage
        .update_turn_state(mid_t1, TurnState::Cancelled)
        .await
        .unwrap();
    storage
        .update_turn_state(deep_t1, TurnState::Cancelled)
        .await
        .unwrap();
    storage
        .update_turn_state(sib_t1, TurnState::Completed)
        .await
        .unwrap();
    drop(storage);

    let storage = SqliteStorage::open(&file).unwrap();
    let runnable = storage.sessions_with_queue_to_run().await.unwrap();
    assert!(
        !runnable.contains(&deep),
        "nested helper waiting message stays held after intermediate Stop"
    );
    assert!(
        runnable.contains(&sibling),
        "independent sibling branch is unaffected by Stop on another helper"
    );
    assert!(
        storage
            .drain_queued_turn_inputs(deep, "helper")
            .await
            .unwrap()
            .is_none()
    );
    let sib_run = storage
        .drain_queued_turn_inputs(sibling, "helper")
        .await
        .unwrap()
        .expect("sibling drains cleanly");
    assert_eq!(sib_run.turn.user_input.as_deref(), Some("Keep measuring."));
    storage
        .update_turn_state(sib_run.turn.id, TurnState::Completed)
        .await
        .unwrap();

    // A post-Stop message releases the held message in `deep` once.
    storage
        .enqueue_turn_input(queued(deep, deep_thread, "Now weigh it."))
        .await
        .unwrap();
    let deep_run = storage
        .drain_queued_turn_inputs(deep, "helper")
        .await
        .unwrap()
        .expect("post-Stop message releases both");
    assert_eq!(
        deep_run.turn.user_input.as_deref(),
        Some("Also weigh it.\n\nNow weigh it.")
    );
    storage
        .update_turn_state(deep_run.turn.id, TurnState::Completed)
        .await
        .unwrap();

    // 2. Unrelated work in `mid` after `mid_t1` already ended is NOT held by a
    // later Stop on `top`.
    let mid_own = turn(&storage, mid_thread, TurnState::Processing, None).await;
    storage
        .enqueue_turn_input(queued(mid, mid_thread, "My own follow-up."))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    storage
        .record_conversation_stopped(top, "stopped by the person", Utc::now())
        .await
        .unwrap();
    storage
        .update_turn_state(top_t1, TurnState::Cancelled)
        .await
        .unwrap();
    storage
        .update_turn_state(mid_own, TurnState::Completed)
        .await
        .unwrap();
    assert!(
        storage
            .sessions_with_queue_to_run()
            .await
            .unwrap()
            .contains(&mid),
        "a later Stop on top does not hold unrelated work in a previously used helper"
    );
    let mid_own_next = storage
        .drain_queued_turn_inputs(mid, "helper")
        .await
        .unwrap()
        .expect("unrelated work drains");
    assert_eq!(
        mid_own_next.turn.user_input.as_deref(),
        Some("My own follow-up.")
    );
    storage
        .update_turn_state(mid_own_next.turn.id, TurnState::Completed)
        .await
        .unwrap();

    // 3. A prior Stop on `top` does not suppress later work sent from a new
    // turn on `top`.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let top_t2 = turn(&storage, top_thread, TurnState::Processing, None).await;
    let (fresh, fresh_thread) = new_conv(&storage, "helper").await;
    let fresh_t = turn(&storage, fresh_thread, TurnState::Processing, Some(top_t2)).await;
    storage
        .enqueue_turn_input(queued(fresh, fresh_thread, "After prior stop."))
        .await
        .unwrap();
    assert!(
        !storage
            .end_stopped_turn(fresh_thread, fresh_t)
            .await
            .unwrap(),
        "a prior Stop on top does not end a helper of a later turn"
    );
    storage
        .update_turn_state(fresh_t, TurnState::Completed)
        .await
        .unwrap();
    assert!(
        storage
            .sessions_with_queue_to_run()
            .await
            .unwrap()
            .contains(&fresh),
        "a prior Stop on top does not hold later work"
    );
}
