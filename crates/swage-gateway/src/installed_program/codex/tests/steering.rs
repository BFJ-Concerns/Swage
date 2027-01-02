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

/// Codex can start a helper, and the helper can read a post for itself. Its
/// reading is not the worker's: the worker is still sent the post, and where
/// the turn ends before that the post goes on waiting, though the worker has
/// made calls since. What the worker read for itself is not sent again.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_only_codex_s_helper_was_handed_is_still_sent_to_the_worker() {
    use super::super::super::tests::board::Team;
    use swage_protocol::client::workflow::board::BoardDeliveryState;
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum ReadBy {
        Worker,
        Helper,
        HelperBeforeTurnLost,
    }
    for read in [ReadBy::Worker, ReadBy::Helper, ReadBy::HelperBeforeTurnLost] {
        let (team, session) = Team::new().await;
        let post = team.post("Use wide gutters.").await;
        let call = |id: &str, tool: &str, arguments: Value| {
            json!({"jsonrpc":"2.0","id":id,"method":"item/tool/call","params":{
                "threadId":"fake-thread","turnId":"fake-turn",
                "tool":tool,"callId":id,"arguments":arguments
            }})
        };
        let result = json!({
            "run_id":team.run, "post":{"post_id":post.id,"body":"Use wide gutters."}
        });
        let mut reading = call("read", "workflow_inspect", result);
        if read != ReadBy::Worker {
            reading["params"]["threadId"] = json!("agent-thread");
            reading["params"]["turnId"] = json!("agent-turn");
        }
        let started = |thread: &str, turn: &str| {
            json!({"jsonrpc":"2.0","method":"turn/started","params":{
                "threadId":thread,"turn":{"id":turn,"rootTurnId":"fake-turn"}
            }})
        };
        let asked_to = |method: &str, params: Value| {
            json!({
                "receive":{"method":method,"params":params},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
            })
        };
        let can_be_steered = user_item("opening", "scripted turn");
        let mut steps = vec![
            opening(),
            turn_sending([
                started("fake-thread", "fake-turn"),
                started("agent-thread", "agent-turn"),
                reading,
            ]),
            json!({"receive":{"id":"read"},"send":[call("next", "note", json!({}))]}),
        ];
        match read {
            ReadBy::Worker => {
                // Time for the post to be sent, if it were going to be.
                let mut end = vec![can_be_steered, json!({"wait_ms":500})];
                end.extend(successful_turn_notifications());
                steps.push(json!({"receive":{"id":"next"},"send":end}));
            }
            ReadBy::Helper => {
                steps.push(json!({"receive":{"id":"next"},"send":[can_be_steered]}));
                let mut end = vec![
                    json!({"jsonrpc":"2.0","id":"$request_id","result":{"turnId":"fake-turn"}}),
                    json!({"jsonrpc":"2.0","method":"item/completed","params":{
                        "completedAtMs":1,"threadId":"fake-thread","turnId":"fake-turn","item":{
                            "id":"correction","type":"userMessage",
                            "clientId":"$client_user_message_id","content":"$input"
                        }
                    }}),
                    response("answer"),
                ];
                end.extend(successful_turn_notifications());
                steps.push(json!({
                    "receive":{"method":"turn/steer","params":{
                        "threadId":"fake-thread","clientUserMessageId":post.id
                    }},
                    "send":end
                }));
            }
            ReadBy::HelperBeforeTurnLost => {
                let lost = json!({"jsonrpc":"2.0","method":"turn/completed","params":{
                    "threadId":"fake-thread","turn":{
                        "id":"fake-turn","status":"failed","error":{"message":"connection lost"}
                    }
                }});
                steps.push(json!({"receive":{"id":"next"},"send":[lost]}));
            }
        }
        let helper = json!({"threadId":"agent-thread"});
        steps.extend([
            asked_to(
                "turn/interrupt",
                json!({"threadId":"agent-thread","turnId":"agent-turn"}),
            ),
            asked_to("thread/backgroundTerminals/clean", helper),
            commands_stopped("fake-thread"),
        ]);
        let mut scripted = Scripted::new(json!({"steps":steps}));
        scripted.session = Some(session);
        scripted.dispatcher = ToolDispatcher::allow_all(
            ["workflow_inspect", "note"]
                .map(|name| Arc::new(NamedTool::echoing(name)) as Arc<dyn Tool>),
        );
        let (state, _) = crate::test_support::make_state_with_storage_and_root(
            Vec::new(),
            team.storage.clone(),
            None,
        )
        .await;
        let arrivals = team.arrivals(&state);
        let ran = scripted.run_on(team.storage.clone(), Some(arrivals)).await;
        assert_eq!(ran.result.is_err(), read == ReadBy::HelperBeforeTurnLost);
        let delivery = team.delivery_after(ran.turn_id, &ran.events).await;
        let as_expected = match &delivery {
            BoardDeliveryState::Waiting { .. } => read == ReadBy::HelperBeforeTurnLost,
            BoardDeliveryState::Sent { joined, .. } => *joined == (read == ReadBy::Helper),
            _ => false,
        };
        assert!(as_expected, "{read:?}: {delivery:?}");
    }
}

/// Goes over each reply, and is stopped as it does where it is told to be.
struct GoesOver {
    stopped: Option<CancellationToken>,
}

#[async_trait]
impl ModelCallSteps for GoesOver {
    async fn before(&self, _: usize, messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
        messages
    }

    fn serves_after(&self) -> bool {
        true
    }

    async fn after(&self, _: usize, reply: ModelReply, _: ReplyCalls) -> ModelReply {
        if let Some(stopped) = &self.stopped {
            stopped.cancel();
            std::future::pending::<()>().await;
        }
        reply
    }
}

/// Codex says which request took a post and that it was answered whole. A
/// step that goes over the reply can still drop it, so a turn stopped in one
/// leaves the post to be given again.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_codex_answered_waits_until_the_steps_have_settled_the_reply() {
    use super::super::super::tests::board::Team;
    use swage_protocol::client::workflow::board::BoardDeliveryState;
    for stopped in [false, true] {
        let (team, session) = Team::new().await;
        let post = team.post("Use wide gutters.").await;
        let started = json!({"jsonrpc":"2.0","method":"turn/started","params":{
            "threadId":"fake-thread","turn":{"id":"fake-turn","rootTurnId":"fake-turn"}
        }});
        let mut end = vec![
            json!({"jsonrpc":"2.0","id":"$request_id","result":{"turnId":"fake-turn"}}),
            json!({"jsonrpc":"2.0","method":"item/completed","params":{
                "completedAtMs":1,"threadId":"fake-thread","turnId":"fake-turn","item":{
                    "id":"correction","type":"userMessage",
                    "clientId":"$client_user_message_id","content":"$input"
                }
            }}),
            response("answer"),
        ];
        end.extend(successful_turn_notifications());
        let steps = vec![
            opening(),
            turn_sending([started, user_item("opening", "scripted turn")]),
            json!({
                "receive":{"method":"turn/steer","params":{
                    "threadId":"fake-thread","clientUserMessageId":post.id
                }},
                "send":end
            }),
            commands_stopped("fake-thread"),
        ];
        let mut scripted = Scripted::new(json!({"steps":steps}));
        scripted.session = Some(session);
        scripted.model_call_steps = Some(Arc::new(GoesOver {
            stopped: stopped.then(|| scripted.cancellation.clone()),
        }));
        let (state, _) = crate::test_support::make_state_with_storage_and_root(
            Vec::new(),
            team.storage.clone(),
            None,
        )
        .await;
        let arrivals = team.arrivals(&state);
        let ran = scripted.run_on(team.storage.clone(), Some(arrivals)).await;
        assert_eq!(ran.result.is_err(), stopped);
        let delivery = team.delivery_after(ran.turn_id, &ran.events).await;
        let as_expected = match &delivery {
            BoardDeliveryState::Waiting { .. } => stopped,
            BoardDeliveryState::Sent { joined: true, .. } => !stopped,
            _ => false,
        };
        assert!(as_expected, "stopped: {stopped}: {delivery:?}");
    }
}
