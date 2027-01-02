use super::*;
use crate::fixtures::append_message;
use crate::model::{AppendMessage, MessageHistory, NewTurn, QueuedTurnOptions};
use crate::request_input::{InputOffer, InputOrigin, InputReceipt, ReceivedBy};
use crate::store::{ContextSnapshotStore, ProviderRoundStore};
use serde_json::{Value, json};
use swage_core::{ChatMessage, ContentPart};

async fn running(storage: &SqliteStorage, thread_id: Uuid) -> Uuid {
    storage
        .create_turn(NewTurn {
            thread_id,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: Some("start".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap()
        .id
}

fn correction(session: Uuid, thread: Uuid, turn: Uuid, text: &str) -> NewQueuedTurnInput {
    NewQueuedTurnInput {
        turn_options: Some(QueuedTurnOptions {
            steer_turn_id: Some(turn),
            ..Default::default()
        }),
        client_id: Some(Uuid::new_v4()),
        ..queued(session, thread, text)
    }
}

fn offer(turn_id: Uuid, queued_id: Uuid, round: usize, position: usize) -> InputOffer {
    InputOffer {
        turn_id,
        round,
        position,
        origin: InputOrigin::Person { queued_id },
    }
}

async fn snapshot(storage: &SqliteStorage, turn: Uuid, value: Value) {
    storage
        .store_snapshot(turn, &value.to_string())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn generic_needs_both_the_exact_message_and_a_response_in_either_order() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("queue.db");
    let (storage, session, thread) =
        session_and_thread_in(SqliteStorage::open(&path).unwrap()).await;
    let turn = running(&storage, thread).await;
    let mut input = correction(session, thread, turn, "use this picture");
    input
        .attachments
        .push(json!({"kind":"image_url","url":"https://example.org/a.png"}));
    let first = storage.enqueue_turn_input(input).await.unwrap();
    let second = storage
        .enqueue_turn_input(correction(session, thread, turn, "next"))
        .await
        .unwrap();
    let offers = vec![offer(turn, first.id, 1, 0), offer(turn, second.id, 2, 0)];
    storage.offer_steering(offers.clone()).await.unwrap();
    for round in 1..=2 {
        storage
            .open_provider_round(
                turn,
                round,
                chrono::Utc::now(),
                json!({"outcome":"outstanding"}),
            )
            .await
            .unwrap();
    }
    let image = ChatMessage::recorded_parts(
        first.id,
        first.created_at,
        Role::User,
        vec![
            ContentPart::Text {
                text: first.content.clone(),
            },
            ContentPart::ImageUrl {
                url: "https://example.org/a.png".into(),
            },
        ],
    );
    let generic = |round: usize, message: &ChatMessage| {
        json!({"provider_visible":{"requests":[
            {"round":round,"request":{"provider":"generic","body":{"messages":[message]}}}
        ]}})
    };
    snapshot(&storage, turn, generic(1, &image)).await;
    assert!(storage.steering_receipts(&[turn]).await.unwrap().is_empty());
    drop(storage);
    let storage = SqliteStorage::open(&path).unwrap();
    for round in 1..=2 {
        storage
            .settle_provider_round(
                turn,
                round,
                chrono::Utc::now(),
                json!({"outcome":"responded"}),
            )
            .await
            .unwrap();
    }
    let pending = storage.list_queued_turn_inputs(session).await.unwrap();
    assert_eq!(pending, std::slice::from_ref(&second));
    let row = storage.get_message(first.id).await.unwrap().unwrap();
    assert_eq!(row.created_at, first.created_at);
    assert_eq!(row.client_id, first.client_id);
    assert_eq!(row.attachments, first.attachments);
    assert_eq!(row.content, first.content);
    assert_eq!(row.turn_id, Some(turn));
    assert_eq!(row.role, Role::User);
    assert!(!row.delivered);
    assert_eq!(row.history, MessageHistory::Replay);
    snapshot(
        &storage,
        turn,
        generic(2, &ChatMessage::new(Role::User, "next")),
    )
    .await;
    assert_eq!(
        storage.list_queued_turn_inputs(session).await.unwrap(),
        std::slice::from_ref(&second)
    );
    let message = ChatMessage::recorded_parts(
        second.id,
        second.created_at,
        Role::User,
        vec![ContentPart::Text {
            text: second.content,
        }],
    );
    snapshot(&storage, turn, generic(2, &message)).await;
    drop(storage);
    let reopened = SqliteStorage::open(&path).unwrap();
    assert!(
        reopened
            .list_queued_turn_inputs(session)
            .await
            .unwrap()
            .is_empty()
    );
    let receipts = reopened.steering_receipts(&[turn]).await.unwrap();
    assert_eq!(
        receipts,
        offers
            .into_iter()
            .map(|offer| InputReceipt {
                offer,
                request: ReceivedBy::Generic
            })
            .collect::<Vec<_>>()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrapper_leaving_only_earlier_words_does_not_take_a_correction() {
    let (storage, session, thread) = session_and_thread().await;
    let turn = running(&storage, thread).await;
    let input = storage
        .enqueue_turn_input(correction(session, thread, turn, "again"))
        .await
        .unwrap();
    let first = offer(turn, input.id, 2, 5);
    let later = offer(turn, input.id, 3, 8);
    storage
        .offer_steering(vec![first, later.clone()])
        .await
        .unwrap();
    let request = |text: &str| {
        json!({"provider":"openai","protocol":"chat_completions","body":{
        "messages":[{"role":"user","content":"again"},{"role":"assistant","content":"again"},
        {"role":"tool","content":"again"},{"role":"user","content":text}]}})
    };
    let whole = request("one more thing\n\nagain");
    snapshot(
        &storage,
        turn,
        json!({"provider_visible":{"requests":[{"round":2,"request":whole}]}}),
    )
    .await;
    let failed = json!({"id":"failed","round":2,"outcome":"failed","request":whole});
    let changed =
        json!({"id":"changed","round":2,"outcome":"succeeded","request":request("one more thing")});
    snapshot(
        &storage,
        turn,
        json!({"provider_attempts":[failed,changed]}),
    )
    .await;
    assert_eq!(
        storage.list_queued_turn_inputs(session).await.unwrap(),
        std::slice::from_ref(&input)
    );
    for round in [2, 3] {
        storage
            .record_provider_round_reply(
                turn,
                round,
                format!("round {round}"),
                None,
                Vec::new(),
                Vec::new(),
            )
            .await
            .unwrap();
    }
    let reply = storage
        .append_message(AppendMessage {
            turn_id: Some(turn),
            ..append_message(thread, Role::Assistant, "done")
        })
        .await
        .unwrap();
    storage
        .update_turn_state(turn, TurnState::Completed)
        .await
        .unwrap();
    let report = json!({"provider_attempts":[failed,changed,
        {"id":"partial","round":3,"outcome":"interrupted","contributed_output":true,"request":whole},
        {"id":"retry","round":3,"outcome":"succeeded","request":whole}
    ]});
    snapshot(&storage, turn, report.clone()).await;
    snapshot(&storage, turn, report).await;
    assert_eq!(
        storage.steering_receipts(&[turn]).await.unwrap(),
        [InputReceipt {
            offer: later,
            request: ReceivedBy::Attempt {
                id: "partial".into()
            }
        }]
    );
    let messages = storage.list_messages_by_thread(thread).await.unwrap();
    assert_eq!(
        messages.iter().map(|m| m.id).collect::<Vec<_>>(),
        [input.id, reply.id]
    );
    let branch = storage
        .create_branch(thread, input.id, false)
        .await
        .unwrap();
    let copied = storage
        .list_messages_by_thread(branch.child_thread_id)
        .await
        .unwrap();
    let rounds = storage
        .list_provider_round_text(copied[0].turn_id.unwrap())
        .await
        .unwrap();
    assert_eq!(rounds.iter().map(|r| r.round).collect::<Vec<_>>(), [2]);
    assert!(
        storage
            .drain_queued_turn_inputs(session, "gateway")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_receipt_write_leaves_the_message_for_one_ordinary_drain() {
    let (storage, session, thread) = session_and_thread().await;
    let turn = running(&storage, thread).await;
    let input = storage
        .enqueue_turn_input(correction(session, thread, turn, "later"))
        .await
        .unwrap();
    let candidate = offer(turn, input.id, 1, 0);
    storage
        .offer_steering(vec![candidate.clone()])
        .await
        .unwrap();
    let receipt = InputReceipt {
        offer: candidate,
        request: ReceivedBy::Program {
            request_id: "response".into(),
            sequence: 1,
            after_call_position: None,
        },
    };
    storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER refuse_take BEFORE DELETE ON turn_queue
         BEGIN SELECT RAISE(ABORT, 'could not remove input'); END;",
            )
        })
        .await
        .unwrap();
    assert!(
        storage
            .confirm_program_steering(receipt.clone())
            .await
            .is_err()
    );
    assert!(storage.get_message(input.id).await.unwrap().is_none());
    assert!(storage.steering_receipts(&[turn]).await.unwrap().is_empty());
    storage
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER refuse_take"))
        .await
        .unwrap();
    storage
        .update_turn_state(turn, TurnState::Interrupted)
        .await
        .unwrap();
    let drained = storage
        .drain_queued_turn_inputs(session, "gateway")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(drained.inputs, [input]);
    storage.confirm_program_steering(receipt).await.unwrap();
    assert!(storage.steering_receipts(&[turn]).await.unwrap().is_empty());
    assert_eq!(
        storage.list_messages_by_thread(thread).await.unwrap().len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_native_request_must_include_the_whole_picture_beside_the_text() {
    let (storage, session, thread) = session_and_thread().await;
    let turn = running(&storage, thread).await;
    let url = "data:image/png;base64,YWJj";
    let requests = [
        json!({"protocol":"chat_completions","body":{"messages":[{"role":"user","content":[
            {"type":"text","text":"look"},{"type":"image_url","image_url":{"url":url}}
        ]}]}}),
        json!({"protocol":"responses","body":{"input":[{"type":"message","role":"user","content":[
            {"type":"input_text","text":"look"},{"type":"input_image","image_url":url}
        ]}]}}),
        json!({"protocol":"messages","body":{"messages":[{"role":"user","content":[
            {"type":"tool_result","content":"other"},{"type":"text","text":"look","cache_control":{"type":"ephemeral"}},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"YWJj"}}
        ]}]}}),
        json!({"protocol":"generate_content","body":{"contents":[{"role":"user","parts":[
            {"functionResponse":{"response":{}}},{"text":"look"},{"inlineData":{"mimeType":"image/png","data":"YWJj"}}
        ]}]}}),
    ];
    for (index, request) in requests.into_iter().enumerate() {
        let round = index + 1;
        let mut input = correction(session, thread, turn, "look");
        input
            .attachments
            .push(json!({"kind":"image_url","url":url}));
        let input = storage.enqueue_turn_input(input).await.unwrap();
        storage
            .offer_steering(vec![offer(turn, input.id, round, 2)])
            .await
            .unwrap();
        snapshot(
            &storage,
            turn,
            json!({"provider_visible":{"requests":[{"round":round,"request":request}]}}),
        )
        .await;
        let report = json!({"provider_attempts":[{"id":"attempt","round":round,"outcome":"succeeded","request":request}]});
        storage
            .store_snapshot(turn, &report.to_string().replace("YWJj", "Zm9v"))
            .await
            .unwrap();
        assert!(storage.get_message(input.id).await.unwrap().is_none());
        snapshot(&storage, turn, report).await;
        assert!(storage.get_message(input.id).await.unwrap().is_some());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_receipt_only_takes_its_own_offer_and_follows_the_message_on_a_branch() {
    let (storage, session, thread) = session_and_thread().await;
    let turn = running(&storage, thread).await;
    let sibling = ThreadStore::create(
        &storage,
        NewThread {
            session_id: session,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let inputs = storage
        .enqueue_turn_inputs(vec![
            queued(session, thread, "wait"),
            correction(session, sibling.id, turn, "another thread"),
            correction(session, thread, Uuid::new_v4(), "another turn"),
            correction(session, thread, turn, "first"),
            correction(session, thread, turn, "second"),
            correction(session, thread, turn, "never offered"),
        ])
        .await
        .unwrap();
    let confirmed = |i: usize| InputReceipt {
        offer: offer(turn, inputs[i].id, 1, 0),
        request: ReceivedBy::Program {
            request_id: format!("request-{i}"),
            sequence: i,
            after_call_position: Some(2),
        },
    };
    storage
        .offer_steering((0..5).map(|i| confirmed(i).offer).collect())
        .await
        .unwrap();
    for i in [0, 1, 2, 4, 3, 3, 5] {
        storage
            .confirm_program_steering(confirmed(i))
            .await
            .unwrap();
    }
    assert_eq!(
        storage.steering_receipts(&[turn]).await.unwrap(),
        [confirmed(3), confirmed(4)]
    );
    let messages = storage.list_messages_by_thread(thread).await.unwrap();
    assert_eq!(
        messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    let pending = storage.list_queued_turn_inputs(session).await.unwrap();
    assert_eq!(
        pending
            .iter()
            .map(|q| q.content.as_str())
            .collect::<Vec<_>>(),
        ["wait", "another thread", "another turn", "never offered"]
    );
    let branch = storage
        .create_branch(thread, messages[0].id, false)
        .await
        .unwrap();
    let copied = storage
        .list_messages_by_thread(branch.child_thread_id)
        .await
        .unwrap();
    assert_eq!(copied.len(), 1);
    assert_ne!(copied[0].id, messages[0].id);
    let child = copied[0].turn_id.unwrap();
    assert_eq!(
        storage.steering_receipts(&[child]).await.unwrap(),
        [InputReceipt {
            offer: offer(child, copied[0].id, 1, 0),
            request: confirmed(3).request,
        }]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn editing_the_first_steer_keeps_the_work_before_it_during_and_after_the_turn() {
    use crate::model::NewToolCall;
    use crate::store::ToolCallStore;

    let (storage, session, thread) = session_and_thread().await;
    let turn = running(&storage, thread).await;
    storage
        .append_message(AppendMessage {
            turn_id: Some(turn),
            ..append_message(thread, Role::User, "Measure it")
        })
        .await
        .unwrap();
    let input = storage
        .enqueue_turn_input(correction(session, thread, turn, "Use millimetres"))
        .await
        .unwrap();
    let candidate = offer(turn, input.id, 2, 3);
    storage.offer_steering(vec![candidate]).await.unwrap();
    // The person sent the correction before the measurement came back.
    for (round, name) in [(1, "measure"), (2, "convert")] {
        storage
            .record_provider_round_reply(turn, i64::from(round), name.into(), None, vec![], vec![])
            .await
            .unwrap();
        storage
            .create_tool_call(NewToolCall {
                turn_id: turn,
                agent_id: "gateway".into(),
                call_id: name.into(),
                tool: name.into(),
                arguments: "{}".into(),
                result: Some("32".into()),
                model_result: Some(swage_core::compact_tool_result_for_model("32", false)),
                status: Some("success".into()),
                duration_ms: Some(1),
                truncated: false,
                total_bytes: None,
                provider_round: round,
                position: 0,
                parent_call_id: None,
                display_summary: None,
                execution: None,
            })
            .await
            .unwrap();
    }
    let request = json!({"provider":"openai","protocol":"chat_completions","body":{
        "messages":[{"role":"user","content":input.content}]}});
    snapshot(
        &storage,
        turn,
        json!({"provider_attempts":[{
            "id":"second","round":2,"outcome":"succeeded","request":request
        }]}),
    )
    .await;

    for completed in [false, true] {
        if completed {
            storage
                .update_turn_state(turn, TurnState::Completed)
                .await
                .unwrap();
        }
        let branch = storage.create_branch(thread, input.id, true).await.unwrap();
        let rows = storage
            .list_messages_by_thread(branch.child_thread_id)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].content, "Measure it");
        let prefix = rows[0]
            .turn_id
            .expect("turn with the completed measurement");
        let calls = storage.list_tool_calls_by_turn(prefix).await.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].call_id, "measure");
        assert_eq!(calls[0].result.as_deref(), Some("32"));
        let rounds = storage.list_provider_round_text(prefix).await.unwrap();
        assert_eq!(rounds.iter().map(|r| r.round).collect::<Vec<_>>(), [1]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_correction_is_taken_by_the_request_that_carried_it_when_requests_are_written_singly() {
    use crate::{ReportEntry, ReportList, ReportUpdate};

    // A provider that reports its attempts, and one that reports none.
    for reports_attempts in [true, false] {
        let (storage, session, thread) = session_and_thread().await;
        let turn = running(&storage, thread).await;
        let input = storage
            .enqueue_turn_input(correction(session, thread, turn, "look again"))
            .await
            .unwrap();
        let offered = offer(turn, input.id, 2, 0);
        storage.offer_steering(vec![offered.clone()]).await.unwrap();
        snapshot(&storage, turn, json!({})).await;
        let write = async |list, position, value| {
            storage
                .update_snapshot(
                    turn,
                    ReportUpdate {
                        entries: vec![ReportEntry {
                            list,
                            position,
                            value,
                        }],
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        };
        let body = |text: &str| {
            json!({"provider":"openai","protocol":"chat_completions",
                   "body":{"messages":[{"role":"user","content":text}]}})
        };
        let attempt = |round: usize, outcome: &str, text: &str| json!({"id":format!("a{round}"),"round":round,"outcome":outcome,"request":body(text)});
        let untaken = async || {
            let queued = storage.list_queued_turn_inputs(session).await.unwrap();
            queued == std::slice::from_ref(&input)
        };
        let taken_by = if reports_attempts {
            write(ReportList::Attempts, 0, attempt(1, "succeeded", "start")).await;
            let preview = json!({"round":2,"request":body("look again")});
            write(ReportList::Requests, 0, preview).await;
            write(ReportList::Attempts, 1, attempt(2, "running", "look again")).await;
            assert!(untaken().await);
            write(
                ReportList::Attempts,
                1,
                attempt(2, "succeeded", "look again"),
            )
            .await;
            ReceivedBy::Attempt { id: "a2".into() }
        } else {
            let message = ChatMessage::recorded_parts(
                input.id,
                input.created_at,
                Role::User,
                vec![ContentPart::Text {
                    text: input.content.clone(),
                }],
            );
            storage
                .open_provider_round(turn, 2, Utc::now(), json!({"outcome":"outstanding"}))
                .await
                .unwrap();
            let request = json!({"provider":"generic","body":{"messages":[message]}});
            write(
                ReportList::Requests,
                0,
                json!({"round":2,"request":request}),
            )
            .await;
            assert!(untaken().await);
            storage
                .settle_provider_round(turn, 2, Utc::now(), json!({"outcome":"responded"}))
                .await
                .unwrap();
            ReceivedBy::Generic
        };
        assert_eq!(
            storage.steering_receipts(&[turn]).await.unwrap(),
            [InputReceipt {
                offer: offered,
                request: taken_by
            }]
        );
        assert!(!untaken().await);
    }
}

/// The person's message lets a waiting agent go on until the agent has read
/// it. One that was in a request was read by whatever the reply to it asks,
/// though nothing may show so yet. An installed program is handed a message
/// before its model sees it.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_waits_once_the_message_before_it_was_in_a_request() {
    use crate::agent_questions::{AgentQuestionStore, Change, Edit};
    use swage_protocol::client::agent_question::QuestionWording;

    for (offered, in_program, waits) in [
        (false, false, false),
        (true, false, true),
        (true, true, false),
    ] {
        let (storage, session, thread) =
            session_and_thread_in(SqliteStorage::in_memory().unwrap()).await;
        let turn = running(&storage, thread).await;
        if in_program {
            let program = crate::NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: Some(session),
                entity_kind: "turn".into(),
                entity_id: turn.to_string(),
                event_kind: crate::INSTALLED_PROGRAM_TURN_EVENT.into(),
                summary: "The turn runs in an installed program".into(),
                metadata: json!({}),
            };
            crate::AuditStore::create_audit_event(&storage, program)
                .await
                .unwrap();
        }
        let mut input = correction(session, thread, turn, "Paint the old one");
        input.turn_options = Some(QueuedTurnOptions {
            steer_turn_id: Some(turn),
            ..QueuedTurnOptions::message_instead()
        });
        let message = storage.enqueue_turn_input(input).await.unwrap();
        if offered {
            let in_request = vec![offer(turn, message.id, 1, 0)];
            storage.offer_steering(in_request).await.unwrap();
        }
        let ask = Change::Edit {
            turn,
            hold: true,
            edits: vec![Edit::Ask {
                wording: QuestionWording {
                    question: "Which colour?".into(),
                    suggestions: Vec::new(),
                    multiple: false,
                },
                wait: true,
            }],
            route: Default::default(),
            minutes: None,
        };
        let asked = storage.change_agent_questions(ask).await.unwrap().unwrap();
        assert_eq!(
            asked[0].holds_call(),
            waits,
            "offered: {offered}, in a program: {in_program}"
        );
    }
}
