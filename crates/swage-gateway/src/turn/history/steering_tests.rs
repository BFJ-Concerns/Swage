use std::sync::Arc;

use serde_json::json;
use swage_core::{ChatMessage, ContentPart, Role, ToolReplayPart};
use swage_storage::{
    ContextSnapshotStore, MessageOrigin, MessageStore, NewQueuedTurnInput, NewToolCall, NewTurn,
    ProviderRoundStore, QueuedTurnInput, QueuedTurnOptions, SqliteStorage, ThreadStore,
    ToolCallStore, TurnQueueStore, TurnState, TurnStore,
    fixtures::append_message,
    model::{AppendMessage, ReasoningPassage},
    request_input::{InputOffer, InputOrigin, InputReceipt, ReceivedBy},
};
use uuid::Uuid;

use super::rebuild_thread_history_messages;
use crate::service::{ConversationService, MessagePart, MessageView, recorded_turn_message_views};

struct Conversation {
    store: Arc<SqliteStorage>,
    service: ConversationService,
    session: Uuid,
    thread: Uuid,
    turn: Uuid,
}

impl Conversation {
    async fn start() -> Self {
        let store = Arc::new(SqliteStorage::in_memory().unwrap());
        let service = ConversationService::new(store.clone(), store.clone());
        let session = service.create_conversation().await.unwrap().id;
        let thread = service
            .get_conversation(session)
            .await
            .unwrap()
            .root_thread_id;
        let turn = store
            .create_turn(NewTurn {
                thread_id: thread,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: Some("Compare the plans".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap()
            .id;
        store
            .append_message(AppendMessage {
                turn_id: Some(turn),
                ..append_message(thread, Role::User, "Compare the plans")
            })
            .await
            .unwrap();
        Self {
            store,
            service,
            session,
            thread,
            turn,
        }
    }

    async fn call(&self, id: &str, round: i32, position: i32, parent: Option<&str>) {
        self.store
            .create_tool_call(NewToolCall {
                turn_id: self.turn,
                agent_id: "gateway".into(),
                call_id: id.into(),
                tool: "read".into(),
                arguments: "{}".into(),
                result: Some(id.into()),
                model_result: Some(swage_core::compact_tool_result_for_model(id, false)),
                execution: None,
                status: Some("success".into()),
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: round,
                position,
                parent_call_id: parent.map(str::to_owned),
                display_summary: None,
            })
            .await
            .unwrap();
    }

    async fn offer(
        &self,
        text: &str,
        image: Option<&str>,
        round: usize,
        position: usize,
    ) -> (QueuedTurnInput, InputOffer) {
        let queued = self
            .store
            .enqueue_turn_input(NewQueuedTurnInput {
                session_id: self.session,
                thread_id: self.thread,
                client_id: Some(Uuid::new_v4()),
                content: text.into(),
                origin: MessageOrigin::User,
                attended: true,
                own_turn: false,
                delivery_targets: Vec::new(),
                requested_model: None,
                turn_options: Some(QueuedTurnOptions {
                    steer_turn_id: Some(self.turn),
                    ..Default::default()
                }),
                skill_names: Vec::new(),
                attachments: image
                    .into_iter()
                    .map(|url| json!({"kind":"image_url", "url":url}))
                    .collect(),
                schedule_run_id: None,
                channel_message_ids: Vec::new(),
                limits_handed_on: None,
            })
            .await
            .unwrap();
        let offer = InputOffer {
            turn_id: self.turn,
            round,
            position,
            origin: InputOrigin::Person {
                queued_id: queued.id,
            },
        };
        self.store
            .offer_steering(vec![offer.clone()])
            .await
            .unwrap();
        (queued, offer)
    }

    async fn history(&self) -> Vec<ChatMessage> {
        rebuild_thread_history_messages(self.store.as_ref(), self.thread)
            .await
            .unwrap()
    }

    async fn transcripts(&self) -> [Vec<MessageView>; 3] {
        let turn = self.store.get_turn(self.turn).await.unwrap().unwrap();
        let rows = self
            .store
            .list_messages_by_thread(self.thread)
            .await
            .unwrap();
        [
            self.service
                .get_conversation(self.session)
                .await
                .unwrap()
                .messages,
            self.service
                .get_thread_detail(self.thread)
                .await
                .unwrap()
                .messages,
            recorded_turn_message_views(self.store.as_ref(), turn, rows)
                .await
                .unwrap(),
        ]
    }
}

fn calls(message: &MessageView) -> Vec<&str> {
    message
        .tool_calls()
        .map(|call| call.call_id.as_str())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_steer_follows_the_whole_previous_round_and_precedes_the_round_that_took_it() {
    let c = Conversation::start().await;
    let url = "https://example.org/plan.png";
    let (queued, _) = c.offer("Use this plan", Some(url), 2, 0).await;
    c.call("first", 1, 0, None).await;
    c.call("second", 1, 1, None).await;
    for (round, text) in [(1, "Checking. "), (2, "Comparing. ")] {
        c.store
            .record_provider_round_reply(
                c.turn,
                round,
                text.into(),
                Some(text.into()),
                vec![ReasoningPassage {
                    after_bytes: 0,
                    text: format!("Thinking {round}"),
                }],
                Vec::new(),
            )
            .await
            .unwrap();
    }
    let steer = ChatMessage::recorded_parts(
        queued.id,
        queued.created_at,
        Role::User,
        vec![
            ContentPart::Text {
                text: "Use this plan".into(),
            },
            ContentPart::ImageUrl { url: url.into() },
        ],
    );
    let snapshot = json!({"provider_visible":{"requests":[{"round":2,"request":{
        "provider":"generic","body":{"messages":[steer]}
    }}]}});
    c.store
        .open_provider_round(c.turn, 2, chrono::Utc::now(), json!({"outcome":"pending"}))
        .await
        .unwrap();
    c.store
        .store_snapshot(c.turn, &snapshot.to_string())
        .await
        .unwrap();
    assert!(
        !c.history()
            .await
            .iter()
            .any(|message| message.id() == queued.id)
    );
    c.store
        .settle_provider_round(
            c.turn,
            2,
            chrono::Utc::now(),
            json!({"outcome":"responded"}),
        )
        .await
        .unwrap();
    c.call("third", 2, 2, None).await;
    let answer = "Checking. Comparing. Finished.";
    c.store
        .append_message(AppendMessage {
            turn_id: Some(c.turn),
            ..append_message(c.thread, Role::Assistant, answer)
        })
        .await
        .unwrap();
    c.store
        .update_turn_state(c.turn, TurnState::Completed)
        .await
        .unwrap();

    let history = c.history().await;
    let [opening, first, results, input, next, last_result, reply] = history.as_slice() else {
        panic!("unexpected history {history:?}");
    };
    assert!(opening.text_content().starts_with("Compare the plans"));
    assert_eq!(
        first.raised_call_ids().collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert_eq!(
        results.answered_call_ids().collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert!(
        matches!(&first.tool_replay().unwrap()[0], ToolReplayPart::Text { text } if text == "Checking. ")
    );
    assert_eq!(input, &steer);
    assert_eq!(next.raised_call_ids().collect::<Vec<_>>(), ["third"]);
    assert_eq!(
        last_result.answered_call_ids().collect::<Vec<_>>(),
        ["third"]
    );
    assert_eq!(reply.text_content(), "Finished.");

    for views in c.transcripts().await {
        let [request, correction, reply] = views.as_slice() else {
            panic!("{views:?}")
        };
        assert_eq!(calls(request), ["first", "second"]);
        assert!(
            matches!(&request.parts[1], MessagePart::Reasoning { text } if text == "Thinking 1")
        );
        assert_eq!(correction.id, queued.id);
        assert_eq!(correction.client_id, queued.client_id);
        assert_eq!(correction.timestamp, queued.created_at);
        assert_eq!(correction.attachments.len(), 1);
        assert_eq!(correction.parts.len(), 1);
        assert_eq!(reply.content, answer);
        assert_eq!(calls(reply), ["third"]);
        assert!(
            reply.parts.iter().any(
                |part| matches!(part, MessagePart::Reasoning { text } if text == "Thinking 2")
            )
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_program_keeps_each_input_between_the_complete_calls_it_saw() {
    let c = Conversation::start().await;
    c.call("outer", 1, 0, None).await;
    c.call("nested", 0, 0, Some("outer")).await;
    c.call("later", 1, 1, None).await;
    // Receipt order differs from both submission order and position within
    // each request. The last request never produced a stored reply.
    for (text, sequence, position, after) in
        [("Last", 3, 0, 1), ("Second", 2, 0, 0), ("First", 1, 3, 0)]
    {
        let (_, offer) = c.offer(text, None, 1, position).await;
        c.store
            .confirm_program_steering(InputReceipt {
                offer,
                request: ReceivedBy::Program {
                    request_id: sequence.to_string(),
                    sequence,
                    after_call_position: Some(after),
                },
            })
            .await
            .unwrap();
    }
    c.store
        .update_turn_state(c.turn, TurnState::Cancelled)
        .await
        .unwrap();
    let history = c.history().await;
    let [
        _,
        calls_before,
        results,
        one,
        two,
        calls_after,
        last_result,
        three,
    ] = history.as_slice()
    else {
        panic!("unexpected history {history:?}");
    };
    assert_eq!(
        calls_before.raised_call_ids().collect::<Vec<_>>(),
        ["outer", "nested"]
    );
    assert_eq!(
        results.answered_call_ids().collect::<Vec<_>>(),
        ["outer", "nested"]
    );
    assert_eq!(one.text_content(), "First");
    assert_eq!(two.text_content(), "Second");
    assert_eq!(calls_after.raised_call_ids().collect::<Vec<_>>(), ["later"]);
    assert_eq!(
        last_result.answered_call_ids().collect::<Vec<_>>(),
        ["later"]
    );
    assert_eq!(three.text_content(), "Last");
    for views in c.transcripts().await {
        let [request, first, second, last] = views.as_slice() else {
            panic!("{views:?}")
        };
        assert_eq!(calls(request), ["outer", "nested"]);
        assert_eq!(first.content, "First");
        assert!(calls(first).is_empty());
        assert_eq!(second.content, "Second");
        assert_eq!(calls(second), ["later"]);
        assert_eq!(last.content, "Last");
        assert!(calls(last).is_empty());
    }

    // The later call was already on disk when the inputs were recorded.
    // A cut at the first receipt must still leave that call behind.
    let first = c.transcripts().await[0][1].id;
    let branch = c.store.create_branch(c.thread, first, false).await.unwrap();
    let views = c
        .service
        .get_thread_detail(branch.child_thread_id)
        .await
        .unwrap();
    assert_eq!(views.messages.len(), 2);
    assert_eq!(calls(&views.messages[0]), ["outer", "nested"]);
    assert!(calls(&views.messages[1]).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_partial_reply_from_before_a_steer_is_not_replayed_as_its_answer() {
    let c = Conversation::start().await;
    let text = "Checking the plans.";
    c.store
        .record_provider_round_reply(
            c.turn,
            1,
            text.into(),
            Some(text.into()),
            Vec::new(),
            Vec::new(),
        )
        .await
        .unwrap();
    c.call("read", 1, 0, None).await;
    let (input, offer) = c.offer("Use the changed plans", None, 2, 0).await;
    c.store
        .confirm_program_steering(InputReceipt {
            offer,
            request: ReceivedBy::Program {
                request_id: "resumed".into(),
                sequence: 2,
                after_call_position: None,
            },
        })
        .await
        .unwrap();
    c.store
        .append_message(AppendMessage {
            turn_id: Some(c.turn),
            ..append_message(c.thread, Role::Assistant, text)
        })
        .await
        .unwrap();
    c.store
        .update_turn_state(c.turn, TurnState::Interrupted)
        .await
        .unwrap();

    let history = c.history().await;
    let [_, call, result, correction] = history.as_slice() else {
        panic!("unexpected history {history:?}");
    };
    assert!(
        matches!(&call.tool_replay().unwrap()[0], ToolReplayPart::Text { text: kept } if kept == text)
    );
    assert_eq!(result.answered_call_ids().collect::<Vec<_>>(), ["read"]);
    assert_eq!(correction.id(), input.id);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_without_a_read_receipt_stays_identifiable_when_reopened() {
    let c = Conversation::start().await;
    let (queued, offer) = c.offer("Cancel that order", None, 1, 0).await;
    c.store
        .confirm_program_steering(InputReceipt {
            offer,
            request: ReceivedBy::SentToProgram {
                program: "Antigravity".into(),
                after_call_position: None,
            },
        })
        .await
        .unwrap();
    c.store
        .update_turn_state(c.turn, TurnState::Cancelled)
        .await
        .unwrap();
    for views in c.transcripts().await {
        assert_eq!(views.len(), 2);
        assert!(views[0].steering_sent_to.is_none());
        assert_eq!(views[1].id, queued.id);
        assert_eq!(views[1].steering_sent_to.as_deref(), Some("Antigravity"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn editing_a_program_input_then_branching_again_keeps_the_results_on_both_reads() {
    for request in [
        ReceivedBy::SentToProgram {
            program: "Antigravity".into(),
            after_call_position: Some(0),
        },
        ReceivedBy::Program {
            request_id: "second".into(),
            sequence: 2,
            after_call_position: Some(0),
        },
    ] {
        let c = Conversation::start().await;
        let (correction, offer) = c.offer("Ignore the first plan", None, 1, 0).await;
        // Typed before the result arrived, taken after it.
        c.call("compare", 1, 0, None).await;
        c.call("read", 0, 0, Some("compare")).await;
        c.store
            .confirm_program_steering(InputReceipt { offer, request })
            .await
            .unwrap();
        c.call("discard", 1, 1, None).await;
        c.store
            .update_turn_state(c.turn, TurnState::Cancelled)
            .await
            .unwrap();

        let edit = c
            .store
            .create_branch(c.thread, correction.id, true)
            .await
            .unwrap()
            .child_thread_id;
        let later = c
            .store
            .append_message(append_message(edit, Role::User, "Compare both"))
            .await
            .unwrap();
        let nested = c
            .store
            .create_branch(edit, later.id, false)
            .await
            .unwrap()
            .child_thread_id;
        for thread in [edit, nested] {
            let view = c.service.get_thread_detail(thread).await.unwrap();
            assert_eq!(view.messages.len(), 2);
            assert_eq!(calls(&view.messages[0]), ["compare", "read"]);
            assert_eq!(view.messages[1].content, "Compare both");
            let history = rebuild_thread_history_messages(c.store.as_ref(), thread)
                .await
                .unwrap();
            let [_, work, results, revised] = history.as_slice() else {
                panic!("unexpected history {history:?}");
            };
            assert_eq!(
                work.raised_call_ids().collect::<Vec<_>>(),
                ["compare", "read"]
            );
            assert_eq!(
                results.answered_call_ids().collect::<Vec<_>>(),
                ["compare", "read"]
            );
            assert!(revised.text_content().starts_with("Compare both"));
        }

        // Recutting at the opening request itself still excludes the work.
        let opening = c.service.get_thread_detail(nested).await.unwrap().messages[0].id;
        let earlier = c.store.create_branch(nested, opening, false).await.unwrap();
        let view = c
            .service
            .get_thread_detail(earlier.child_thread_id)
            .await
            .unwrap();
        assert!(calls(&view.messages[0]).is_empty());
    }
}
