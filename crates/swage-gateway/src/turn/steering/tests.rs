use super::*;
use crate::subscription::SubscriptionState;
use crate::test_support::{MultiRoundMockProvider, SwageHomeGuard, sandboxed_turn_config};
use serde_json::{Value, json};
use swage_core::{Role, StreamChunk, ToolReplayPart};
use swage_storage::store::{MessageStore, SessionStore, ThreadStore, TopicStore};
use swage_storage::{NewThread, SqliteStorage};
use tokio::sync::Notify;

struct HeldTool {
    started: Notify,
    finish: Notify,
}

#[async_trait::async_trait]
impl swage_tool::tool::Tool for HeldTool {
    fn name(&self) -> &str {
        "measure"
    }
    fn description(&self) -> &str {
        "Measure the sample"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }
    // The test and this tool share the two notifications in memory.
    fn requires_device_execution(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        _: Value,
        _: &dyn swage_tool::context::ToolContext,
    ) -> Result<Value, swage_core::ToolError> {
        self.started.notify_one();
        self.finish.notified().await;
        Ok(json!({"width": 32}))
    }
}

async fn submit(state: &AppState, session: Uuid, frame: Value) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    crate::websocket::dispatch_client_message(
        &frame.to_string(),
        state,
        session,
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
    )
    .await;
    assert!(rx.try_recv().is_err(), "the gateway refused the message");
}

fn check_order(messages: &[ChatMessage]) {
    let result = messages
        .iter()
        .position(|message| {
            message.tool_replay().is_some_and(|parts| {
                parts.iter().any(|part| {
                    matches!(part,
                        ToolReplayPart::ToolResult { call_id, .. } if call_id == "measurement"
                    )
                })
            })
        })
        .expect("the completed measurement");
    assert_eq!(messages[result + 1].text_content(), "Use millimetres");
    assert_eq!(messages[result + 2].text_content(), "Round down");
    for message in &messages[result + 1..=result + 2] {
        assert_eq!(message.role(), Role::User);
        assert!(!message.is_delivered());
        assert!(message.tool_replay().is_none());
    }
}

async fn measuring(path: &std::path::Path) -> (AppState, Uuid, Uuid, Arc<HeldTool>) {
    let storage = Arc::new(SqliteStorage::open(path).unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap()
        .id;
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap()
    .id;
    let tool = Arc::new(HeldTool {
        started: Notify::new(),
        finish: Notify::new(),
    });
    let answer = |text: &str| {
        vec![
            StreamChunk::Delta {
                content: text.into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]
    };
    let provider = MultiRoundMockProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "measurement".into(),
                name: "measure".into(),
                arguments: json!({}),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        answer("32 mm"),
        answer("Separate job complete"),
    ]);
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(provider),
        sandboxed_turn_config(),
        crate::tool::ToolDispatcher::allow_all(vec![
            tool.clone() as Arc<dyn swage_tool::tool::Tool>
        ]),
        None,
    )
    .with_test_sandbox();
    (state, session, thread, tool)
}

#[tokio::test(flavor = "multi_thread")]
async fn interrupt_during_a_tool_call_sends_once_before_earlier_work() {
    let _home = SwageHomeGuard::isolate();
    let root = tempfile::tempdir().unwrap();
    let (state, session, thread, tool) = measuring(&root.path().join("conversation.sqlite")).await;
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let (tx, mut events) = mpsc::unbounded_channel();
        state.attach_view(session, tx, vec![]).await;
        submit(
            &state,
            session,
            json!({"type":"send_message","content":"Measure it"}),
        )
        .await;
        tool.started.notified().await;
        let turn = state
            .turn_ownership
            .session(session)
            .holder()
            .await
            .unwrap();
        submit(
            &state,
            session,
            json!({"type":"send_message", "queue_only":true, "content":"Separate job"}),
        )
        .await;
        submit(
            &state,
            session,
            json!({"type":"send_message", "interrupt_turn_id":turn,
            "content":"Report the previous width", "client_id":Uuid::new_v4()}),
        )
        .await;
        // Never release the tool. Stop must withdraw it and hand on the session.
        let mut replies = 0;
        let mut stopped = false;
        while replies < 2 {
            match events.recv().await.unwrap() {
                ServerEvent::Cancelled { turn_id } if turn_id == turn => stopped = true,
                ServerEvent::QueuedMessageSent { .. } => {
                    assert!(stopped, "sent before the interrupted turn ended")
                }
                ServerEvent::TurnComplete { .. } => replies += 1,
                ServerEvent::TurnFailed { message, .. } | ServerEvent::Error { message, .. } => {
                    panic!("{message}")
                }
                _ => {}
            }
        }
        let rows = state.storage.list_messages_by_thread(thread).await.unwrap();
        assert_eq!(
            rows.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
            [
                "Measure it",
                "Report the previous width",
                "32 mm",
                "Separate job",
                "Separate job complete"
            ]
        );
        assert!(
            state
                .storage
                .list_queued_turn_inputs(session)
                .await
                .unwrap()
                .is_empty()
        );
    })
    .await
    .expect("the tool was stopped and both later turns finished");
}

#[tokio::test(flavor = "multi_thread")]
async fn steering_during_a_tool_call_keeps_the_work_and_its_order_after_reopening() {
    let _home = SwageHomeGuard::isolate();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("conversation.sqlite");
    let (state, session, thread, tool) = measuring(&path).await;
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        submit(&state, session, json!({"type":"send_message","content":"Measure it"})).await;
        tool.started.notified().await;
        // A view arriving mid-call needs the identity of the same turn.
        let (tx, mut events) = mpsc::unbounded_channel();
        state.attach_view(session, tx, vec![]).await;
        let turn = loop {
            if let ServerEvent::SteeringAvailable { turn_id, thread_id } = events.recv().await.unwrap() {
                assert_eq!(thread_id, thread);
                break turn_id;
            }
        };
        submit(&state, session, json!({"type":"send_message", "queue_only":true, "content":"Separate job"})).await;
        for text in ["Use millimetres", "Round down"] {
            submit(&state, session, json!({"type":"send_message", "client_id":Uuid::new_v4(), "steer_turn_id":turn, "content":text})).await;
        }
        tool.finish.notify_one();
        let mut sent = Vec::new();
        loop {
            match events.recv().await.unwrap() {
                ServerEvent::QueuedMessageSent { message, .. } => {
                    sent.push((message.content, message.turn_id == Some(turn)));
                }
                ServerEvent::TurnComplete { turn_id, .. } if turn_id != turn => break,
                ServerEvent::Error { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
        assert_eq!(sent, [("Use millimetres".into(), true), ("Round down".into(), true), ("Separate job".into(), false)]);
        let report: Value = serde_json::from_str(&state.storage.get_snapshot(turn).await.unwrap().unwrap()).unwrap();
        let requests = report["provider_visible"]["requests"].as_array().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(!requests[0].to_string().contains("Use millimetres"));
        let messages: Vec<ChatMessage> = serde_json::from_value(requests[1]["request"]["body"]["messages"].clone()).unwrap();
        check_order(&messages);
        assert!(!requests[1].to_string().contains("Separate job"));
    }).await.expect("the running turn and its queued successor finished");
    let reopened = SqliteStorage::open(&path).unwrap();
    let rows = reopened.list_messages_by_thread(thread).await.unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row.content.as_str())
            .collect::<Vec<_>>(),
        [
            "Measure it",
            "Use millimetres",
            "Round down",
            "32 mm",
            "Separate job",
            "Separate job complete"
        ]
    );
    let replay = super::super::history::rebuild_thread_history_messages(&reopened, thread)
        .await
        .unwrap();
    check_order(&replay);
}
