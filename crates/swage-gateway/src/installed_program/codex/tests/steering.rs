//! Follow a correction from the queue through the App Server and back to
//! the conversation. A turn can end at any point in that exchange.

use super::*;
use swage_agent::request_input::{Arrival, InputOffer, InputOrigin, ReceivedBy, RequestInputs};
use swage_core::ContentPart;
use swage_storage::{
    ApprovalState, ApprovalStore, MessageOrigin, MessageStore, NewQueuedTurnInput,
    QueuedTurnOptions, SqliteStorage, TurnQueueStore,
};

const IMAGE: &str = "https://example.org/map.png";

struct Corrections {
    storage: Arc<SqliteStorage>,
    ids: Vec<Uuid>,
    polled: AtomicBool,
    wait_for_question: bool,
}

#[async_trait]
impl RequestInputs for Corrections {
    async fn pending(
        &self,
        execution: &TurnExecutionContext,
        _: usize,
        _: &[ChatMessage],
    ) -> Result<Vec<Arrival>, AgentError> {
        if self.wait_for_question && self.storage.list_approvals().await?.is_empty() {
            return Ok(Vec::new());
        }
        if !self.polled.swap(true, Ordering::Relaxed) {
            for &id in &self.ids {
                self.storage
                    .enqueue_reserved_turn_input(
                        id,
                        NewQueuedTurnInput {
                            session_id: execution.session_id,
                            thread_id: execution.thread_id,
                            turn_options: Some(QueuedTurnOptions {
                                steer_turn_id: Some(execution.turn_id),
                                ..Default::default()
                            }),
                            attended: true,
                            own_turn: false,
                            client_id: None,
                            requested_model: None,
                            skill_names: vec![],
                            origin: MessageOrigin::User,
                            content: "yes".into(),
                            attachments: vec![json!({"kind":"image_url","url":IMAGE})],
                            delivery_targets: vec![],
                            channel_message_ids: vec![],
                            schedule_run_id: None,
                            limits_handed_on: None,
                        },
                    )
                    .await?;
            }
        }
        let mut arrivals = Vec::new();
        for row in self
            .storage
            .list_queued_turn_inputs(execution.session_id)
            .await?
        {
            let arrival = Arrival::new(
                InputOrigin::Person { queued_id: row.id },
                row.created_at,
                vec![
                    ContentPart::Text { text: row.content },
                    ContentPart::ImageUrl {
                        url: IMAGE.to_owned(),
                    },
                ],
            );
            // A still-pending row can be seen more than once.
            arrivals.extend([arrival.clone(), arrival]);
        }
        Ok(arrivals)
    }

    async fn offered(&self, offers: Vec<InputOffer>) -> Result<(), AgentError> {
        self.storage.offer_steering(offers).await?;
        Ok(())
    }
}

fn user_item(id: &str, text: &str) -> Value {
    let mut content = vec![json!({"type":"text","text":text,"text_elements":[]})];
    if id != "opening" {
        content.push(json!({"type":"image","fileId":"uploaded-map"}));
    }
    json!({"jsonrpc":"2.0","method":"item/completed","params":{"completedAtMs":1,"item":{
        "id":id, "type":"userMessage","clientId":"$client_user_message_id",
        "content":content
    }}})
}

fn response(id: &str) -> Value {
    json!({"jsonrpc":"2.0","method":"rawResponse/completed","params":{"responseId":id}})
}

fn steer(id: Uuid, then: Vec<Value>) -> Value {
    let mut events =
        vec![json!({"jsonrpc":"2.0","id":"$request_id","result":{"turnId":"fake-turn"}})];
    events.extend(then);
    json!({"receive":{"method":"turn/steer","params":{
        "threadId":"fake-thread","expectedTurnId":"fake-turn","clientUserMessageId":id,
        "input":[{"type":"text","text":"yes"},{"type":"image","url":IMAGE}]
    }},"send":events})
}

async fn run(
    ids: Vec<Uuid>,
    steps: Vec<Value>,
    wait_for_question: bool,
) -> (Ran<SqliteStorage>, Arc<Corrections>) {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let source = Arc::new(Corrections {
        storage: storage.clone(),
        ids,
        polled: AtomicBool::new(false),
        wait_for_question,
    });
    let mut scenario = vec![opening()];
    scenario.extend(steps);
    scenario.push(commands_stopped("fake-thread"));
    let mut scripted = Scripted::new(json!({"steps":scenario}));
    if wait_for_question {
        scripted.dispatcher = attended_workspace(asked_about());
    }
    let ran = scripted.run_on(storage, Some(source.clone())).await;
    assert_eq!(
        ran.result.as_ref().expect("Codex finishes").response,
        "done"
    );
    (ran, source)
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_message_in_the_answered_request_leaves_the_queue() {
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let mut end = vec![
        failed_command("build"),
        user_item("correction", "yes"),
        user_item("correction", "yes"),
        response("answer"),
        response("answer"),
    ];
    end.extend(successful_turn_notifications());
    let (ran, _) = run(
        vec![first, second],
        vec![
            turn_sending([
                user_item("opening", "scripted turn"),
                response("initial"),
                started_command("build"),
            ]),
            steer(first, vec![]),
            steer(second, end),
        ],
        false,
    )
    .await;
    let receipts = ran.storage.steering_receipts(&[ran.turn_id]).await.unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].offer.origin.message_id(), second);
    assert_eq!(receipts[0].offer.round, 1);
    assert_eq!(
        receipts[0].request,
        ReceivedBy::Program {
            request_id: "answer".into(),
            sequence: 2,
            after_call_position: Some(0),
        }
    );
    let row = ran.storage.get_message(second).await.unwrap().unwrap();
    assert_eq!(row.turn_id, Some(ran.turn_id));
    assert_eq!(row.content, "yes");
    assert_eq!(row.attachments, [json!({"kind":"image_url","url":IMAGE})]);
    let session = ran.owner.session_id();
    let waiting = ran.storage.list_queued_turn_inputs(session).await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].id, first);
    // Codex may remember the first message despite never echoing its id.
    assert!(
        ran.storage
            .get_program_conversation(row.thread_id)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn acceptance_or_an_unrelated_response_leaves_the_message_pending() {
    let id = Uuid::new_v4();
    let mut unrelated = response("other");
    unrelated["params"]["turnId"] = json!("another-turn");
    let mut wrong = user_item("different", "yes");
    wrong["params"]["turnId"] = json!("another-turn");
    let mut end = vec![
        wrong,
        user_item("changed", "no"),
        response("before"),
        user_item("correct", "yes"),
        unrelated,
        response("before"),
    ];
    end.extend(successful_turn_notifications());
    let (ran, _) = run(
        vec![id],
        vec![
            turn_sending([user_item("opening", "scripted turn")]),
            steer(id, end),
        ],
        false,
    )
    .await;
    assert!(
        ran.storage
            .steering_receipts(&[ran.turn_id])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(ran.storage.get_message(id).await.unwrap().is_none());
    let turn = ran.storage.get_turn(ran.turn_id).await.unwrap().unwrap();
    assert!(
        ran.storage
            .get_program_conversation(turn.thread_id)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_codex_that_drops_client_ids_is_not_offered_steering() {
    let mut start = user_item("opening", "scripted turn");
    start["params"]["item"]["clientId"] = Value::Null;
    let mut events = vec![start, json!({"wait_ms":30})];
    events.extend(successful_turn_notifications());
    let (_, source) = run(vec![Uuid::new_v4()], vec![turn_sending(events)], false).await;
    assert!(!source.polled.load(Ordering::Relaxed));
}

#[tokio::test(flavor = "multi_thread")]
async fn yes_during_an_approval_goes_only_to_the_agent() {
    let id = Uuid::new_v4();
    let (ran, _) = run(
        vec![id],
        vec![
            turn_sending([
                user_item("opening", "scripted turn"),
                command_request("permission", "make"),
            ]),
            steer(id, successful_turn_notifications()),
        ],
        true,
    )
    .await;
    let questions = ran.storage.list_approvals().await.unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].state, ApprovalState::Expired);
    assert!(ran.frames.iter().all(|f| f["id"] != "permission"));
    let waiting = ran
        .storage
        .list_queued_turn_inputs(ran.owner.session_id())
        .await
        .unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].id, id);
}

/// Ends a helper of the turn as Codex first takes messages, and gives its
/// result by the way every program is given one.
struct HelperEnds {
    storage: Arc<SqliteStorage>,
    results: Arc<crate::turn::steering::HelperResults>,
    ended: AtomicBool,
}

#[async_trait]
impl RequestInputs for HelperEnds {
    async fn pending(
        &self,
        execution: &TurnExecutionContext,
        round: usize,
        messages: &[ChatMessage],
    ) -> Result<Vec<Arrival>, AgentError> {
        if !self.ended.swap(true, Ordering::Relaxed) {
            crate::test_support::helper_finishes(
                &self.storage,
                execution.session_id,
                execution.thread_id,
                "32 wide",
            )
            .await;
        }
        self.results.pending(execution, round, messages).await
    }

    async fn offered(&self, offers: Vec<InputOffer>) -> Result<(), AgentError> {
        self.results.offered(offers).await
    }
}

/// A turn in which a helper ends as Codex works. Codex is sent the result as
/// `framed`, and then goes on with `then`, which may call the tools that wait
/// for helpers.
async fn codex_is_sent_a_result(then: impl FnOnce(&str) -> Vec<Value>) -> Ran<SqliteStorage> {
    codex_is_sent_a_result_in(false, then).await
}

/// The same, in one of the turns that give a single answer where
/// `one_answer`.
async fn codex_is_sent_a_result_in(
    one_answer: bool,
    then: impl FnOnce(&str) -> Vec<Value>,
) -> Ran<SqliteStorage> {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let (state, _) = crate::test_support::make_state_with_storage_and_root(
        Vec::new(),
        Arc::clone(&storage),
        None,
    )
    .await;
    let results = crate::turn::steering::HelperResults::for_turn(
        &state,
        &swage_config::ResolvedConfig::default(),
        "gateway".into(),
        Default::default(),
        None,
    );
    let source = Arc::new(HelperEnds {
        storage: storage.clone(),
        results: results.clone(),
        ended: AtomicBool::new(false),
    });
    // The script matches whole requests, so it is given the product's own
    // account of the same result.
    let elsewhere = SqliteStorage::in_memory().unwrap();
    let result =
        crate::test_support::helper_finishes(&elsewhere, Uuid::nil(), Uuid::nil(), "32 wide").await;
    let framed = swage_core::DeliveredMaterialFrame::default()
        .wrap(&crate::turn::render_delegation_result(&result));
    let mut steps = vec![
        opening(),
        turn_sending([user_item("opening", "scripted turn"), response("initial")]),
    ];
    steps.extend(then(&framed));
    steps.push(commands_stopped("fake-thread"));
    let scripted = Scripted {
        dispatcher: crate::test_support::helper_tools(&state),
        helpers: one_answer
            .then(|| crate::turn::steering::PendingTurnHelpers::new(results) as Arc<_>),
        ..Scripted::new(json!({ "steps": steps }))
    };
    scripted.run_on(storage, Some(source)).await
}

/// Codex is sent `framed`, and then says `then`.
fn sent_a_result(framed: &str, then: Vec<Value>) -> Value {
    json!({"receive":{"method":"turn/steer","params":{
        "threadId":"fake-thread","expectedTurnId":"fake-turn",
        "input":[{"type":"text","text":framed}]
    }},"send":then})
}

/// The request that read `framed` is answered, and the turn ends.
fn reads_it(framed: &str) -> Vec<Value> {
    let mut end = vec![
        json!({"jsonrpc":"2.0","method":"item/completed","params":{"completedAtMs":1,"item":{
            "id":"result", "type":"userMessage","clientId":"$client_user_message_id",
            "content":[{"type":"text","text":framed,"text_elements":[]}]
        }}}),
        response("read-it"),
    ];
    end.extend(successful_turn_notifications());
    end
}

/// Codex waits for its helpers.
fn waits_for_helpers() -> Value {
    json!({"jsonrpc":"2.0","id":"wait","method":"item/tool/call","params":{
        "tool":"delegate_wait","callId":"wait","arguments":{}
    }})
}

fn told_by_the_wait(ran: &Ran<SqliteStorage>) -> String {
    let told = ran.frames.iter().find(|frame| frame["id"] == "wait");
    let told = &told.expect("the wait answers")["result"];
    assert_eq!(told["success"], true, "{told}");
    told.to_string()
}

/// Codex has taken the result, and has yet to say that a request of its model
/// read it, when it waits for the helper.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_does_not_repeat_what_codex_has_been_sent() {
    let ran = codex_is_sent_a_result(|framed| {
        let mut read = reads_it(framed);
        // The script knows the message's id only in the step that is sent it.
        let taken = read.remove(0);
        vec![
            sent_a_result(
                framed,
                vec![
                    json!({"jsonrpc":"2.0","id":"$request_id","result":{"turnId":"fake-turn"}}),
                    waits_for_helpers(),
                    json!({"wait_ms": 500}),
                    taken,
                ],
            ),
            json!({"receive": {"id": "wait"}, "send": read}),
        ]
    })
    .await;
    assert_eq!(
        ran.result.as_ref().expect("Codex finishes").response,
        "done"
    );
    let told = told_by_the_wait(&ran);
    assert!(!told.contains("32 wide"), "it is given twice: {told}");
    assert!(told.contains("gauge"), "it is not said to come: {told}");

    let receipts = ran.storage.steering_receipts(&[ran.turn_id]).await.unwrap();
    assert_eq!(receipts.len(), 1);
    assert!(
        matches!(&receipts[0].request, ReceivedBy::Program { request_id, .. } if request_id == "read-it"),
        "{receipts:?}"
    );
}

/// Codex refuses the message a result is sent in. The wait that follows gives
/// it, and it is kept as nothing else.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_gives_what_codex_refused() {
    let ran = codex_is_sent_a_result(|framed| {
        vec![
            sent_a_result(
                framed,
                vec![
                    json!({"jsonrpc":"2.0","id":"$request_id","error":{
                        "code":-32600,"message":"no active turn to steer"
                    }}),
                    json!({"wait_ms": 300}),
                    waits_for_helpers(),
                ],
            ),
            json!({"receive": {"id": "wait"}, "send": successful_turn_notifications()}),
        ]
    })
    .await;
    assert_eq!(
        ran.result.as_ref().expect("Codex finishes").response,
        "done"
    );
    let told = told_by_the_wait(&ran);
    assert!(told.contains("32 wide"), "{told}");
    use swage_storage::AgentMessageStore;
    let waiting = ran.storage.list_waiting_helper_results().await.unwrap();
    assert!(waiting.is_empty(), "{waiting:?}");
    let receipts = ran.storage.steering_receipts(&[ran.turn_id]).await.unwrap();
    assert!(receipts.is_empty(), "{receipts:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_helpers_result_is_kept_once_the_request_that_read_it_is_answered() {
    let ran = codex_is_sent_a_result(|framed| {
        let mut then =
            vec![json!({"jsonrpc":"2.0","id":"$request_id","result":{"turnId":"fake-turn"}})];
        then.extend(reads_it(framed));
        vec![sent_a_result(framed, then)]
    })
    .await;
    assert_eq!(
        ran.result.as_ref().expect("Codex finishes").response,
        "done"
    );

    let receipts = ran.storage.steering_receipts(&[ran.turn_id]).await.unwrap();
    assert_eq!(receipts.len(), 1);
    assert!(
        matches!(&receipts[0].request, ReceivedBy::Program { request_id, .. } if request_id == "read-it"),
        "{receipts:?}"
    );
    let kept = ran
        .storage
        .get_message(receipts[0].offer.origin.message_id())
        .await
        .unwrap()
        .expect("the conversation keeps the result");
    assert_eq!(kept.origin, MessageOrigin::Delegation);
    assert_eq!(kept.turn_id, Some(ran.turn_id));
}

/// A schedule's run or a workflow's worker gives one answer. Codex can refuse
/// a result sent to it as it works, or end its reply without a model having
/// read it. It is then given the result in the same conversation, once, and
/// the turn's answer has what it makes of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_with_one_answer_goes_on_with_a_result_codex_did_not_read() {
    let refused = || {
        vec![json!({"jsonrpc":"2.0","id":"$request_id","error":{
            "code":-32600,"message":"no active turn to steer"
        }})]
    };
    let accepted =
        || vec![json!({"jsonrpc":"2.0","id":"$request_id","result":{"turnId":"fake-turn"}})];
    let unread = |framed: &str| {
        let mut then = accepted();
        then.push(reads_it(framed).remove(0));
        then
    };
    for case in ["refused", "never taken in", "taken in and not read"] {
        let ran = codex_is_sent_a_result_in(true, |framed| {
            let mut then = match case {
                "refused" => refused(),
                "never taken in" => accepted(),
                _ => unread(framed),
            };
            then.extend(successful_turn_notifications());
            vec![
                sent_a_result(framed, then),
                json!({"receive":{"method":"turn/start","params":{
                    "threadId":"fake-thread","input":[{"type":"text","text":framed}]
                }},"send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"second"}}},
                    {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"It fits."}},
                    {"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{
                        "id":"second","status":"completed","error":null
                    }}},
                ]}),
            ]
        })
        .await;
        let reply = &ran.result.as_ref().expect("Codex finishes").response;
        assert!(reply.ends_with("It fits."), "{case}: {reply}");
        use swage_storage::AgentMessageStore;
        let waiting = ran.storage.list_waiting_helper_results().await.unwrap();
        assert!(waiting.is_empty(), "{case}: {waiting:?}");
        let receipts = ran.storage.steering_receipts(&[ran.turn_id]).await.unwrap();
        assert_eq!(receipts.len(), 1, "{case}");
        assert_eq!(receipts[0].offer.round, 2, "{case}");
    }

    // One that a model has read is not given again.
    let ran = codex_is_sent_a_result_in(true, |framed| {
        let mut then = accepted();
        then.extend(reads_it(framed));
        vec![sent_a_result(framed, then)]
    })
    .await;
    assert_eq!(
        ran.result.as_ref().expect("Codex finishes").response,
        "done"
    );
    let receipts = ran.storage.steering_receipts(&[ran.turn_id]).await.unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].offer.round, 1);
}

/// Two helpers finish while Codex works, and Codex refuses the first while
/// other work holds the store. Neither the refusal nor the second result
/// stalls the turn or the store, and both results reach Codex.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_result_while_the_store_is_busy_does_not_hold_up_codex() {
    struct TwoHelpersEnd {
        storage: Arc<SqliteStorage>,
        results: Arc<crate::turn::steering::HelperResults>,
        ended: AtomicBool,
        stop_busy: tokio_util::sync::CancellationToken,
    }

    #[async_trait]
    impl RequestInputs for TwoHelpersEnd {
        async fn pending(
            &self,
            execution: &TurnExecutionContext,
            round: usize,
            messages: &[ChatMessage],
        ) -> Result<Vec<Arrival>, AgentError> {
            if !self.ended.swap(true, Ordering::Relaxed) {
                for found in ["32 wide", "18 tall"] {
                    crate::test_support::helper_finishes(
                        &self.storage,
                        execution.session_id,
                        execution.thread_id,
                        found,
                    )
                    .await;
                }
            }
            self.results.pending(execution, round, messages).await
        }

        async fn offered(&self, offers: Vec<InputOffer>) -> Result<(), AgentError> {
            self.results.offered(offers).await?;
            // Hold the store briefly while the first refusal and the second
            // reservation race for it.
            let storage = Arc::clone(&self.storage);
            let stop = self.stop_busy.clone();
            tokio::spawn(async move {
                while !stop.is_cancelled() {
                    let _ = storage
                        .with_conn(|_| {
                            std::thread::sleep(std::time::Duration::from_millis(60));
                            Ok(())
                        })
                        .await;
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            });
            Ok(())
        }
    }

    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let (state, _) = crate::test_support::make_state_with_storage_and_root(
        Vec::new(),
        Arc::clone(&storage),
        None,
    )
    .await;
    let results = crate::turn::steering::HelperResults::for_turn(
        &state,
        &swage_config::ResolvedConfig::default(),
        "gateway".into(),
        Default::default(),
        None,
    );
    let stop_busy = tokio_util::sync::CancellationToken::new();
    let source = Arc::new(TwoHelpersEnd {
        storage: Arc::clone(&storage),
        results: Arc::clone(&results),
        ended: AtomicBool::new(false),
        stop_busy: stop_busy.clone(),
    });
    let frame_of = async |found: &str| {
        let elsewhere = SqliteStorage::in_memory().unwrap();
        let result =
            crate::test_support::helper_finishes(&elsewhere, Uuid::nil(), Uuid::nil(), found).await;
        swage_core::DeliveredMaterialFrame::default()
            .wrap(&crate::turn::render_delegation_result(&result))
    };
    let first = frame_of("32 wide").await;
    let second = frame_of("18 tall").await;
    let mut second_read = vec![json!({
        "jsonrpc": "2.0",
        "id": "$request_id",
        "result": { "turnId": "fake-turn" }
    })];
    second_read.extend(reads_it(&second));
    let steps = vec![
        opening(),
        turn_sending([user_item("opening", "scripted turn"), response("initial")]),
        sent_a_result(
            &first,
            vec![json!({
                "jsonrpc": "2.0",
                "id": "$request_id",
                "error": { "code": -32600, "message": "no active turn to steer" }
            })],
        ),
        sent_a_result(&second, second_read),
        json!({
            "receive": {
                "method": "turn/start",
                "params": {
                    "threadId": "fake-thread",
                    "input": [{ "type": "text", "text": first }]
                }
            },
            "send": [
                { "jsonrpc": "2.0", "id": "$request_id", "result": { "turn": { "id": "second" } } },
                { "jsonrpc": "2.0", "method": "item/agentMessage/delta", "params": { "delta": "It fits." } },
                { "jsonrpc": "2.0", "method": "turn/completed", "params": { "turn": {
                    "id": "second", "status": "completed", "error": null
                } } },
            ]
        }),
        commands_stopped("fake-thread"),
    ];
    let scripted = Scripted {
        dispatcher: crate::test_support::helper_tools(&state),
        helpers: Some(crate::turn::steering::PendingTurnHelpers::new(results) as Arc<_>),
        ..Scripted::new(json!({ "steps": steps }))
    };
    let ran = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        scripted.run_on(Arc::clone(&storage), Some(source)),
    )
    .await
    .expect("refusing a result while the store is busy does not stall Codex");
    stop_busy.cancel();

    let reply = &ran.result.as_ref().expect("Codex finishes").response;
    assert!(reply.ends_with("It fits."), "{reply}");
    use swage_storage::AgentMessageStore;
    assert!(
        storage
            .list_waiting_helper_results()
            .await
            .unwrap()
            .is_empty()
    );
    let receipts = storage.steering_receipts(&[ran.turn_id]).await.unwrap();
    assert_eq!(receipts.len(), 2, "{receipts:?}");
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        storage.with_conn(|_| Ok(())),
    )
    .await
    .expect("the store stays usable")
    .unwrap();
}
