//! What a chat is sent for its message, however the turn it ran as ended.

use std::sync::{Arc, Mutex};

use super::*;
use crate::test_support::MultiRoundMockProvider;
use swage_core::{FinishReason, StreamChunk};
use swage_storage::{Turn, TurnState};
use tokio::net::TcpListener;

/// A web address standing in for the person's chat, keeping what it is sent.
struct Chat {
    url: String,
    received: Arc<Mutex<Vec<String>>>,
    server: tokio::task::JoinHandle<()>,
}

impl Chat {
    async fn open() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let received = Arc::new(Mutex::new(Vec::new()));
        let app = axum::Router::new().route(
            "/",
            axum::routing::post({
                let received = Arc::clone(&received);
                move |axum::Json(body): axum::Json<serde_json::Value>| async move {
                    received
                        .lock()
                        .unwrap()
                        .push(body["content"].as_str().unwrap().to_owned());
                    "ok"
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            url,
            received,
            server,
        }
    }

    fn target(&self) -> DeliveryTarget {
        DeliveryTarget::Webhook {
            url: self.url.clone(),
        }
    }

    fn received(&self) -> Vec<String> {
        self.received.lock().unwrap().clone()
    }
}

impl Drop for Chat {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn says(text: &str) -> Vec<StreamChunk> {
    vec![
        StreamChunk::Delta {
            content: text.into(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]
}

fn gateway(rounds: Vec<Vec<StreamChunk>>) -> AppState {
    gateway_on(Arc::new(MultiRoundMockProvider::new(rounds)))
}

fn gateway_on(provider: Arc<dyn swage_provider::LlmProvider>) -> AppState {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    AppState::for_test(
        storage.clone(),
        storage,
        provider,
        Default::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    )
}

async fn send(
    state: &AppState,
    chat: &Chat,
    text: &str,
) -> Result<ChannelInboundResponse, GatewayError> {
    handle_dev_dm_inbound(
        state,
        DevDmInboundRequest {
            account: "account".into(),
            user_id: "person".into(),
            text: text.into(),
            routing: DeliveryRoutingRequest {
                explicit_targets: vec![chat.target()],
                ..Default::default()
            },
        },
    )
    .await
}

/// The conversation the chat's messages reach.
async fn chats_session(state: &AppState) -> Uuid {
    let origin = ChannelOrigin {
        integration: ExternalChannelIntegration::DevDm,
        account: "account".into(),
        conversation: "person".into(),
    };
    ensure_session_for_origin(state, &origin, SessionResolutionPolicy::AllowDefaultTopic)
        .await
        .unwrap()
}

/// The turn's recorded end is the only word on what its chat is sent: an
/// answer already given to an earlier message is not given again.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_fails_without_a_reply_never_sends_an_earlier_one() {
    let chat = Chat::open().await;
    let state = gateway(vec![
        says("The first answer"),
        vec![StreamChunk::Error {
            message: "connection reset by peer".into(),
        }],
    ]);
    let first = send(&state, &chat, "First question").await.unwrap();
    assert_eq!(chat.received(), ["The first answer"]);

    let second = send(&state, &chat, "Second question").await.unwrap();
    assert!(!second.answered);

    let received = chat.received();
    assert_eq!(received.len(), 2, "{received:?}");
    assert_eq!(received[1], second.response);
    assert!(
        received[1].starts_with("No answer came to your message."),
        "{received:?}"
    );
    let thread = resolve_thread_for_session(state.storage.as_ref(), first.session_id, None)
        .await
        .unwrap();
    let turns = state.storage.list_turns_by_thread(thread.id).await.unwrap();
    let records = state
        .storage
        .list_delivery_records_by_session(first.session_id)
        .await
        .unwrap();
    let failed = turns
        .iter()
        .find(|turn| turn.state == swage_storage::TurnState::Failed)
        .expect("the second message's turn failed");
    assert!(
        records
            .iter()
            .filter(|record| record.content == received[1])
            .all(|record| record.turn_id == Some(failed.id)),
        "the notice is recorded under the turn it tells of"
    );
}

async fn drain(state: &AppState, session_id: Uuid) {
    state.vacate_session(session_id).await;
    crate::turn_queue::drain_queue(state, session_id)
        .await
        .unwrap();
}

/// Queue `text` behind a turn that holds the chat's conversation.
async fn send_behind_a_turn(state: &AppState, chat: &Chat, session_id: Uuid, text: &str) {
    if !state.turn_ownership.session(session_id).is_held().await {
        state
            .occupy_session(session_id, tokio_util::sync::CancellationToken::new())
            .await;
    }
    let queued = send(state, chat, text).await.unwrap();
    assert!(queued.queued.is_some() && !queued.answered);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_message_whose_turn_fails_is_told_that_no_answer_came() {
    let chat = Chat::open().await;
    let state = gateway(vec![
        says("The first answer"),
        vec![StreamChunk::Error {
            message: "connection reset by peer".into(),
        }],
    ]);
    let session_id = send(&state, &chat, "First").await.unwrap().session_id;
    send_behind_a_turn(&state, &chat, session_id, "Second").await;
    drain(&state, session_id).await;

    assert_eq!(
        chat.received(),
        [
            "The first answer",
            "No answer came to your message. The model could not be reached, or gave no usable answer. \
             The conversation in Swage says more."
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_message_whose_turn_ends_with_nothing_written_is_told_so() {
    let chat = Chat::open().await;
    let state = gateway(vec![says("The first answer"), says("  ")]);
    let session_id = send(&state, &chat, "First").await.unwrap().session_id;
    send_behind_a_turn(&state, &chat, session_id, "Second").await;
    drain(&state, session_id).await;

    let received = chat.received();
    assert_eq!(received.len(), 2, "{received:?}");
    assert!(
        received[1].starts_with("No answer came to your message."),
        "{received:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_a_chats_turn_tells_the_chat_it_was_stopped() {
    let chat = Chat::open().await;
    let provider = crate::test_support::EmptyPendingProvider {
        stream_polled: Arc::new(tokio::sync::Notify::new()),
    };
    let polled = Arc::clone(&provider.stream_polled);
    let state = gateway_on(Arc::new(provider));
    let target = chat.target();
    let sending = tokio::spawn({
        let state = state.clone();
        async move {
            handle_dev_dm_inbound(
                &state,
                DevDmInboundRequest {
                    account: "account".into(),
                    user_id: "person".into(),
                    text: "Hello".into(),
                    routing: DeliveryRoutingRequest {
                        explicit_targets: vec![target],
                        ..Default::default()
                    },
                },
            )
            .await
        }
    });
    polled.notified().await;
    let session_id = chats_session(&state).await;
    crate::turn::cancel_turn(&state, session_id).await.unwrap();

    sending.await.unwrap().unwrap();
    assert_eq!(
        chat.received(),
        ["No answer came to your message. The agent was stopped before it finished."]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_the_conversation_under_a_queued_message_tells_its_chat() {
    let chat = Chat::open().await;
    let provider = crate::test_support::EmptyPendingProvider {
        stream_polled: Arc::new(tokio::sync::Notify::new()),
    };
    let polled = Arc::clone(&provider.stream_polled);
    let state = gateway_on(Arc::new(provider));
    let session_id = chats_session(&state).await;
    send_behind_a_turn(&state, &chat, session_id, "Hello").await;
    let draining = tokio::spawn({
        let state = state.clone();
        async move { drain(&state, session_id).await }
    });
    polled.notified().await;
    assert!(state.storage.delete_session(session_id).await.unwrap());
    let _ = crate::turn::cancel_turn(&state, session_id).await;

    draining.await.unwrap();
    assert_eq!(
        chat.received(),
        [
            "No answer came to your message. The conversation was deleted in Swage before the \
             agent answered."
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shutdown_waits_for_the_chat_to_be_told() {
    let chat = Chat::open().await;
    let provider = crate::test_support::EmptyPendingProvider {
        stream_polled: Arc::new(tokio::sync::Notify::new()),
    };
    let polled = Arc::clone(&provider.stream_polled);
    let state = gateway_on(Arc::new(provider));
    let session_id = chats_session(&state).await;
    send_behind_a_turn(&state, &chat, session_id, "Hello").await;
    tokio::spawn({
        let state = state.clone();
        async move { drain(&state, session_id).await }
    });
    polled.notified().await;

    crate::shutdown::shutdown_active_turns(&state).await;
    state.drain_sends().await;

    assert_eq!(
        chat.received(),
        [
            "No answer came to your message. Swage was shut down before the agent finished. Send \
             your message again once Swage is running."
        ]
    );
}

async fn recorded_turn(state: &AppState) -> Turn {
    let session_id = chats_session(state).await;
    let input = crate::turn::TurnInput::text("Hello");
    crate::turn::create_person_turn(state, session_id, None, &input, crate::turn::Limits::NONE)
        .await
        .unwrap()
}

/// Every ending a turn can have, with what the chat is told of it.
#[tokio::test(flavor = "multi_thread")]
async fn each_ending_is_told_in_words_for_the_person() {
    let state = gateway(vec![]);
    let recorded = recorded_turn(&state).await;
    let unexplained =
        "Something went wrong while the agent was working. The conversation in Swage says more.";
    for (ending, failure, why) in [
        (
            TurnState::Completed,
            None,
            "The agent finished without writing one.",
        ),
        (TurnState::Incomplete, None, "It stopped early."),
        (
            TurnState::Cancelled,
            Some(crate::permission_preset::STOPPED_BY_SWITCH),
            "The agent was stopped because the conversation's permissions were changed in Swage.",
        ),
        (
            TurnState::Interrupted,
            Some("Turn interrupted because approval to run without the sandbox timed out."),
            "The agent needed a decision made in Swage, and none came in time.",
        ),
        (
            TurnState::Interrupted,
            None,
            "The agent was interrupted before it finished.",
        ),
        (
            TurnState::Refused,
            Some("The model refused this request."),
            "The model refused this request.",
        ),
        (
            TurnState::Failed,
            Some(
                "config error: a plugin hook vetoed the inbound message: hooks.message_inbound.filter: Privacy: no phone numbers",
            ),
            "It was not let through: Privacy: no phone numbers",
        ),
        (
            TurnState::Failed,
            Some("config error: BeforeInbound hook blocked inbound content: too long"),
            "It was not let through: too long",
        ),
        (
            TurnState::Failed,
            Some("validation error: No model is chosen for this agent."),
            "No model is chosen for this agent.",
        ),
        (
            TurnState::Failed,
            Some("Model m: http://10.0.0.1/v1: connection refused"),
            "The model could not be reached, or gave no usable answer. The conversation in Swage says more.",
        ),
        (
            TurnState::Failed,
            Some("runtime error: /srv/swage.db is locked"),
            unexplained,
        ),
        (TurnState::Failed, None, unexplained),
    ] {
        let turn = Turn {
            state: ending.clone(),
            failure_message: failure.map(str::to_owned),
            // What a turn wrote before it failed is no answer.
            assistant_response: matches!(
                ending,
                TurnState::Failed | TurnState::Cancelled | TurnState::Interrupted
            )
            .then(|| "I will start by".to_owned()),
            ..recorded.clone()
        };
        let reply = reply::Reply::of(&state, &turn).await.unwrap();
        assert_eq!(
            (reply.text.as_str(), reply.answered),
            (
                format!("No answer came to your message. {why}").as_str(),
                false
            ),
            "{ending:?} {failure:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_only_hears_about_a_key_for_a_key_problem() {
    use swage_core::ProviderError;
    let mut wrong = Vec::new();
    for (chunk, key) in [
        (
            StreamChunk::ProviderFailure(ProviderError::Auth {
                provider: "local".into(),
                model: None,
            }),
            true,
        ),
        (
            StreamChunk::ProviderFailure(ProviderError::KeyUnavailable {
                message: "private detail".into(),
                provider: None,
                model: None,
            }),
            true,
        ),
        (
            StreamChunk::ProviderFailure(ProviderError::AfterRedirect("private detail".into())),
            false,
        ),
        (
            StreamChunk::ProviderFailure(ProviderError::NotConnected(
                "No sign-in connected".into(),
            )),
            false,
        ),
    ] {
        let chat = Chat::open().await;
        let state = gateway(vec![vec![chunk.clone()]]);
        send(&state, &chat, "hello").await.unwrap();
        let received = chat.received();
        assert_eq!(received.len(), 1);
        if received[0].contains("key") != key {
            wrong.push((chunk, received[0].clone()));
        }
        assert!(!received[0].contains("private detail"));
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_hears_that_a_plugin_stopped_the_call_and_the_conversation_keeps_why() {
    for sent in [false, true] {
        for chunk in [
            StreamChunk::ProviderCallStopped {
                message: "private detail".into(),
                sent,
            },
            StreamChunk::ProviderFailure(swage_core::ProviderError::CallStopped {
                provider: "local".into(),
                reason: "private detail".into(),
                sent,
                address_refused: false,
            }),
        ] {
            let chat = Chat::open().await;
            let state = gateway(vec![vec![chunk]]);
            let session = send(&state, &chat, "hello").await.unwrap().session_id;
            assert_eq!(
                chat.received(),
                [
                    "No answer came to your message. A plugin in Swage stopped the model call. \
                 The conversation in Swage says more."
                ]
            );
            let thread = resolve_thread_for_session(state.storage.as_ref(), session, None)
                .await
                .unwrap();
            let turns = state.storage.list_turns_by_thread(thread.id).await.unwrap();
            assert!(
                turns[0]
                    .failure_message
                    .as_deref()
                    .unwrap()
                    .contains("private detail")
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_cut_short_is_sent_with_why() {
    let chat = Chat::open().await;
    let state = gateway(vec![vec![
        StreamChunk::Delta {
            content: "The first half".into(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Length),
        },
    ]]);

    let answered = send(&state, &chat, "The reply stopped early: (content_filter)")
        .await
        .unwrap();

    assert!(answered.answered);
    assert_eq!(
        chat.received(),
        [
            "The first half\n\n(This answer is unfinished. It reached the most the model may \
             write at once.)"
        ]
    );
}

/// The agents a turn handed work to go on after a restart, and the turn that
/// takes up their results answers the message.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_whose_work_goes_on_after_a_restart_is_not_said_to_have_failed() {
    let state = gateway(vec![]);
    let turn = Turn {
        state: TurnState::Interrupted,
        failure_message: Some(crate::shutdown::TURN_SHUTDOWN_REASON.into()),
        resume_delegation: true,
        ..recorded_turn(&state).await
    };
    assert_eq!(reply::Reply::of(&state, &turn).await, None);
}

#[tokio::test(start_paused = true)]
async fn shutdown_allows_a_telegram_request_its_configured_time_to_finish() {
    let mut state = gateway(vec![]);
    state.telegram = Some(Arc::new(
        crate::telegram::TelegramClient::new(crate::telegram::TelegramClientConfig {
            base_url: "http://localhost".into(),
            token: "test-token".into(),
            request_timeout: Duration::from_secs(45),
        })
        .unwrap(),
    ));
    let sending = state.sends.token();
    let waiting = state.drain_sends();
    tokio::pin!(waiting);
    assert!(futures::poll!(&mut waiting).is_pending());
    tokio::time::advance(Duration::from_secs(44)).await;
    assert!(futures::poll!(&mut waiting).is_pending());
    drop(sending);
    waiting.await;
}

/// Stop between the recorded ending and the caller sending its reply.
#[tokio::test(flavor = "multi_thread")]
async fn startup_sends_a_settled_chats_reply_once_without_running_the_turn_again() {
    let chat = Chat::open().await;
    let state = gateway(vec![says("Saved answer")]);
    let session = chats_session(&state).await;
    let ended = run_channel_turn(
        &state,
        session,
        "Hello".into(),
        &[ReplyDestination::Named(chat.target())],
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(ended.state, TurnState::Completed);
    assert!(chat.received().is_empty());
    for _ in 0..2 {
        OutstandingReplies::read(&state)
            .await
            .unwrap()
            .deliver(&state)
            .await;
        assert_eq!(chat.received(), ["Saved answer"]);
    }
    assert_eq!(
        state
            .storage
            .list_turns_by_thread(ended.thread_id)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_conversation_before_its_queue_runs_tells_the_waiting_chat_once() {
    let state = gateway(vec![]);
    let chat = Chat::open().await;
    let session = chats_session(&state).await;
    send_behind_a_turn(&state, &chat, session, "Hello").await;
    assert!(state.storage.delete_session(session).await.unwrap());
    state.vacate_session(session).await;
    for _ in 0..2 {
        drain_channel_queue_checked(&state).await.unwrap();
    }
    assert_eq!(chat.received(), [reply::Reply::conversation_deleted().text]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_route_cannot_silence_the_other_chats_in_a_batch() {
    let state = gateway(vec![says("Saved answer")]);
    let session = chats_session(&state).await;
    let chat = Chat::open().await;
    send_behind_a_turn(&state, &chat, session, "First").await;
    let thread = resolve_thread_for_session(state.storage.as_ref(), session, None)
        .await
        .unwrap();
    state
        .storage
        .enqueue_turn_input(swage_storage::model::NewQueuedTurnInput {
            own_turn: false,
            requested_model: None,
            turn_options: None,
            skill_names: Vec::new(),
            delivery_targets: vec![serde_json::json!({"kind": "unknown"})],
            attended: false,
            client_id: None,
            session_id: session,
            thread_id: thread.id,
            origin: swage_storage::MessageOrigin::User,
            content: "Other message".into(),
            attachments: Vec::new(),
            schedule_run_id: None,
            channel_message_ids: Vec::new(),
            limits_handed_on: None,
        })
        .await
        .unwrap();
    drain(&state, session).await;
    assert_eq!(chat.received(), ["Saved answer"]);
    let messages = state
        .storage
        .list_messages_by_thread(thread.id)
        .await
        .unwrap();
    assert!(messages.iter().any(|message| message.origin
        == swage_storage::MessageOrigin::Platform
        && message.content.contains("destination")));
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_sends_only_the_outstanding_copy_and_warns_about_the_missing_receipt() {
    let first = Chat::open().await;
    let second = Chat::open().await;
    let state = gateway(vec![says("Saved answer")]);
    let session = chats_session(&state).await;
    let targets = [first.target(), second.target()];
    let ended = run_channel_turn(
        &state,
        session,
        "Hello".into(),
        &targets.clone().map(ReplyDestination::Named),
    )
    .await
    .unwrap()
    .unwrap();
    let planned = pending::for_targets(Some((session, ended.id)), &targets, "Saved answer");
    assert!(
        state
            .storage
            .prepare_chat_deliveries(ReplySource::Turn(ended.id), &planned)
            .await
            .unwrap()
    );
    assert!(
        state
            .storage
            .begin_chat_delivery(planned[0].id)
            .await
            .unwrap()
    );
    // The first site accepted the POST, but Swage stopped before saving its receipt.
    assert!(
        deliver_to_target(
            &state,
            Some(session),
            &DeliveryAttribution {
                turn_id: Some(ended.id),
                ..Default::default()
            },
            &targets[0],
            "Saved answer",
            None,
            || true
        )
        .await
        .is_ok()
    );

    for _ in 0..2 {
        OutstandingReplies::read(&state)
            .await
            .unwrap()
            .deliver(&state)
            .await;
    }
    assert_eq!(first.received(), ["Saved answer"]);
    assert_eq!(second.received(), ["Saved answer"]);
    let log = state.storage.list_delivery_records().await.unwrap();
    assert_eq!(log.len(), 2);
    for (target, status) in targets.iter().zip(["uncertain", "sent"]) {
        let address = serde_json::to_value(target).unwrap();
        assert!(log.iter().any(|record| record.target == address
            && record.turn_id == Some(ended.id)
            && record.status == status));
    }
    let messages = state
        .storage
        .list_messages_by_thread(ended.thread_id)
        .await
        .unwrap();
    assert!(messages.iter().any(|message| message.origin
        == swage_storage::MessageOrigin::Platform
        && message.content.contains("may have arrived")));
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_tells_a_queued_chat_that_its_turn_failed() {
    let state = gateway(vec![]);
    let chat = Chat::open().await;
    let session = chats_session(&state).await;
    send_behind_a_turn(&state, &chat, session, "Hello").await;
    state.vacate_session(session).await;
    let batch = state
        .storage
        .drain_queued_turn_inputs(session, "gateway")
        .await
        .unwrap()
        .unwrap();
    state
        .storage
        .update_turn_state(batch.turn.id, TurnState::Failed)
        .await
        .unwrap();
    OutstandingReplies::read(&state)
        .await
        .unwrap()
        .deliver(&state)
        .await;
    let replies = chat.received();
    assert_eq!(replies.len(), 1);
    assert!(replies[0].contains("No answer"));
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_continuation_answers_a_chat_whose_agent_was_delegating() {
    let state = gateway(vec![says("Finished after restart")]);
    let chat = Chat::open().await;
    let session = chats_session(&state).await;
    let thread = resolve_thread_for_session(state.storage.as_ref(), session, None)
        .await
        .unwrap();
    state
        .storage
        .create_attributed_turn(
            swage_storage::model::NewTurn {
                thread_id: thread.id,
                agent_id: "gateway".into(),
                state: TurnState::Delegating,
                user_input: Some("Ask a colleague".into()),
                parent_turn_id: None,
            },
            swage_storage::model::TurnAttribution {
                delivery_targets: stored_destinations(&[ReplyDestination::Named(chat.target())])
                    .unwrap(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    crate::shutdown::recover_orphaned_turns_at_startup(&state)
        .await
        .unwrap();
    OutstandingReplies::read(&state)
        .await
        .unwrap()
        .deliver(&state)
        .await;
    assert!(chat.received().is_empty());
    crate::turn_queue::drain_queue(&state, session)
        .await
        .unwrap();
    assert_eq!(chat.received(), ["Finished after restart"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_saved_address_does_not_block_recovery_of_other_copies() {
    let state = gateway(vec![says("Saved answer")]);
    let session = chats_session(&state).await;
    let chat = Chat::open().await;
    let ended = run_channel_turn(
        &state,
        session,
        "Hello".into(),
        &[ReplyDestination::Named(chat.target())],
    )
    .await
    .unwrap()
    .unwrap();
    let mut plan = pending::for_targets(
        Some((session, ended.id)),
        &[DeliveryTarget::LocalStorage, chat.target()],
        "Saved answer",
    );
    plan[0].target = None;
    assert!(
        state
            .storage
            .prepare_chat_deliveries(ReplySource::Turn(ended.id), &plan)
            .await
            .unwrap()
    );
    OutstandingReplies::read(&state)
        .await
        .unwrap()
        .deliver(&state)
        .await;
    assert_eq!(chat.received(), ["Saved answer"]);
    let log = state.storage.list_delivery_records().await.unwrap();
    assert!(log.iter().any(|entry| entry.status == "failed"));
    let messages = state
        .storage
        .list_messages_by_thread(ended.thread_id)
        .await
        .unwrap();
    assert!(messages.iter().any(|message| message.origin
        == swage_storage::MessageOrigin::Platform
        && message.content.contains("destination")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pending_chat_reply_survives_reopening_a_file_backed_store() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("swage.db");
    let chat = Chat::open().await;
    let storage = Arc::new(swage_storage::SqliteStorage::open(&db_path).unwrap());
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(MultiRoundMockProvider::new(vec![says(
            "Saved across restart",
        )])),
        Default::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let session = chats_session(&state).await;
    let ended = run_channel_turn(
        &state,
        session,
        "Hello".into(),
        &[ReplyDestination::Named(chat.target())],
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(ended.state, TurnState::Completed);
    assert!(chat.received().is_empty());

    // Close and reopen the SQLite file to verify recovery across a real restart.
    drop(state);
    drop(storage);
    let reopened = Arc::new(swage_storage::SqliteStorage::open(&db_path).unwrap());
    let restarted = AppState::for_test(
        reopened.clone(),
        reopened,
        Arc::new(MultiRoundMockProvider::new(vec![])),
        Default::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    OutstandingReplies::read(&restarted)
        .await
        .unwrap()
        .deliver(&restarted)
        .await;
    assert_eq!(chat.received(), ["Saved across restart"]);
}

async fn mock_telegram_holding_first() -> (
    String,
    Arc<Mutex<Vec<String>>>,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let holding = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let held_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let next_id = Arc::new(std::sync::atomic::AtomicI64::new(1));
    let app = axum::Router::new()
        .route(
            "/bot{token}/getMe",
            axum::routing::post(|| async {
                axum::Json(serde_json::json!({ "ok": true, "result": { "id": 12345 } }))
            }),
        )
        .route(
            "/bot{token}/sendMessage",
            axum::routing::post({
                let (sent, holding, release, held_once, next_id) = (
                    Arc::clone(&sent),
                    Arc::clone(&holding),
                    Arc::clone(&release),
                    Arc::clone(&held_once),
                    Arc::clone(&next_id),
                );
                move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let (sent, holding, release, held_once, next_id) = (
                        Arc::clone(&sent),
                        Arc::clone(&holding),
                        Arc::clone(&release),
                        Arc::clone(&held_once),
                        Arc::clone(&next_id),
                    );
                    async move {
                        let text = body["text"].as_str().unwrap_or_default().to_owned();
                        sent.lock().unwrap().push(text);
                        let id = next_id.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if !held_once.swap(true, std::sync::atomic::Ordering::SeqCst) {
                            holding.notify_one();
                            release.notified().await;
                        }
                        axum::Json(serde_json::json!({
                            "ok": true,
                            "result": { "message_id": id }
                        }))
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (address, sent, holding, release)
}

async fn recorded_pending_turn(state: &AppState, session_id: Uuid, response: String) -> Turn {
    let thread = state.storage.list_by_session(session_id).await.unwrap()[0].clone();
    let mut turn = state
        .storage
        .create_attributed_turn(
            swage_storage::NewTurn {
                thread_id: thread.id,
                agent_id: thread.agent_id,
                state: TurnState::Completed,
                user_input: Some("Resumed".into()),
                parent_turn_id: None,
            },
            swage_storage::model::TurnAttribution {
                delivery_targets: vec![serde_json::json!({"kind": "local_storage"})],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    turn.assistant_response = Some(response);
    turn
}

#[tokio::test(flavor = "multi_thread")]
async fn resumed_schedule_telegram_report_stops_before_next_part_when_destination_is_withdrawn() {
    use std::time::Duration;
    use swage_storage::{
        NewSchedule, ScheduleCreator, ScheduleKind, ScheduleStatus, SessionPolicy,
    };

    let (base_url, sent, holding, release) = mock_telegram_holding_first().await;
    let mut state = gateway(vec![]);
    let telegram = Arc::new(
        crate::telegram::TelegramClient::new(crate::telegram::TelegramClientConfig {
            base_url,
            token: "test-token".into(),
            request_timeout: Duration::from_secs(5),
        })
        .unwrap(),
    );
    state.telegram = Some(telegram);

    let session_id = chats_session(&state).await;
    let target = DeliveryTarget::Channel {
        integration: ExternalChannelIntegration::Telegram,
        account: "12345".into(),
        conversation: "777".into(),
    };
    let routing_of = |targets: Vec<DeliveryTarget>| {
        serde_json::to_value(DeliveryRoutingRequest {
            deliver_to_origin: false,
            home_target: None,
            explicit_targets: targets,
            store_local_output: false,
        })
        .unwrap()
    };
    let schedule = state
        .storage
        .create_schedule(NewSchedule {
            id: Uuid::new_v4(),
            message: "long resumed report".into(),
            status: ScheduleStatus::Active,
            kind: ScheduleKind::Interval,
            expression: "3600".into(),
            terms: Default::default(),
            session_policy: SessionPolicy::Continuation { session_id },
            creator: ScheduleCreator::User,
            delivery_routing: routing_of(vec![target.clone()]),
            gate: None,
            script: None,
            next_run_at: None,
            last_run_at: None,
            limits_handed_on: None,
        })
        .await
        .unwrap();

    let turn = recorded_pending_turn(&state, session_id, "a".repeat(5_000)).await;

    let sending = tokio::spawn({
        let state = state.clone();
        let target = target.clone();
        let turn = turn.clone();
        async move {
            pending::answer_batch(
                &state,
                session_id,
                turn.id,
                vec![(
                    turn,
                    ReplyTargets {
                        replied: Vec::new(),
                        output: vec![(schedule.id, target)],
                        withheld_output: Vec::new(),
                        unresolved: false,
                    },
                )],
            )
            .await
        }
    });
    holding.notified().await;

    // Withdraw the Telegram destination while part 1 is still in flight.
    state
        .storage
        .update_schedule(
            schedule.id,
            swage_storage::UpdateSchedule {
                delivery_routing: Some(routing_of(Vec::new())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    release.notify_one();

    let _ = sending.await.unwrap();
    assert_eq!(
        sent.lock().unwrap().len(),
        1,
        "part 2 must not be sent after the Telegram destination was withdrawn"
    );
    let log = state.storage.list_delivery_records().await.unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].status, "uncertain");
    assert!(
        log[0]
            .error
            .as_deref()
            .is_some_and(|err| err.contains("removed from the schedule")),
        "{:?}",
        log[0].error
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn resumed_schedule_report_starts_no_further_destination_or_telegram_part_after_shutdown() {
    use std::time::Duration;
    use swage_storage::{
        NewSchedule, ScheduleCreator, ScheduleKind, ScheduleStatus, SessionPolicy,
    };

    // Part A: two webhook destinations — hold first open, start shutdown,
    // release first -> second destination is not claimed or sent.
    let first_received = Arc::new(Mutex::new(Vec::new()));
    let holding = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let first_app = axum::Router::new().fallback({
        let (first_received, holding, release) = (
            Arc::clone(&first_received),
            Arc::clone(&holding),
            Arc::clone(&release),
        );
        move |axum::Json(body): axum::Json<serde_json::Value>| {
            let (first_received, holding, release) = (
                Arc::clone(&first_received),
                Arc::clone(&holding),
                Arc::clone(&release),
            );
            async move {
                first_received
                    .lock()
                    .unwrap()
                    .push(body["content"].as_str().unwrap_or_default().to_owned());
                holding.notify_one();
                release.notified().await;
                axum::http::StatusCode::OK
            }
        }
    });
    let first_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let first_target = DeliveryTarget::Webhook {
        url: format!("http://{}", first_listener.local_addr().unwrap()),
    };
    tokio::spawn(async move { axum::serve(first_listener, first_app).await.unwrap() });
    let second_chat = Chat::open().await;
    let second_target = second_chat.target();

    let state = gateway(vec![]);
    let session_id = chats_session(&state).await;
    let routing = serde_json::to_value(DeliveryRoutingRequest {
        deliver_to_origin: false,
        home_target: None,
        explicit_targets: vec![first_target.clone(), second_target.clone()],
        store_local_output: false,
    })
    .unwrap();
    let schedule = state
        .storage
        .create_schedule(NewSchedule {
            id: Uuid::new_v4(),
            message: "two destination resumed report".into(),
            status: ScheduleStatus::Active,
            kind: ScheduleKind::Interval,
            expression: "3600".into(),
            terms: Default::default(),
            session_policy: SessionPolicy::Continuation { session_id },
            creator: ScheduleCreator::User,
            delivery_routing: routing,
            gate: None,
            script: None,
            next_run_at: None,
            last_run_at: None,
            limits_handed_on: None,
        })
        .await
        .unwrap();
    let turn = recorded_pending_turn(&state, session_id, "Resumed output".into()).await;

    let sending = tokio::spawn({
        let state = state.clone();
        let turn = turn.clone();
        async move {
            pending::answer_batch(
                &state,
                session_id,
                turn.id,
                vec![(
                    turn,
                    ReplyTargets {
                        replied: Vec::new(),
                        output: vec![(schedule.id, first_target), (schedule.id, second_target)],
                        withheld_output: Vec::new(),
                        unresolved: false,
                    },
                )],
            )
            .await
        }
    });
    holding.notified().await;
    state
        .turn_shutdown_started
        .store(true, std::sync::atomic::Ordering::Release);
    release.notify_one();
    sending.await.unwrap().unwrap();

    assert_eq!(
        first_received.lock().unwrap().as_slice(),
        ["Resumed output"]
    );
    assert!(
        second_chat.received().is_empty(),
        "second destination must not be sent after shutdown began"
    );
    let left_pending = state.storage.pending_chat_deliveries().await.unwrap();
    assert_eq!(left_pending.len(), 1);
    assert!(
        !left_pending[0].sending,
        "unclaimed second destination must remain sending=false for next startup"
    );

    // Part B: multi-part Telegram resumed report — hold part 1 open, start
    // shutdown, release part 1 -> part 2 is never sent.
    let (base_url, tg_sent, tg_holding, tg_release) = mock_telegram_holding_first().await;
    let mut tg_state = gateway(vec![]);
    tg_state.telegram = Some(Arc::new(
        crate::telegram::TelegramClient::new(crate::telegram::TelegramClientConfig {
            base_url,
            token: "test-token".into(),
            request_timeout: Duration::from_secs(5),
        })
        .unwrap(),
    ));
    let tg_session = chats_session(&tg_state).await;
    let tg_target = DeliveryTarget::Channel {
        integration: ExternalChannelIntegration::Telegram,
        account: "12345".into(),
        conversation: "777".into(),
    };
    let tg_schedule = tg_state
        .storage
        .create_schedule(NewSchedule {
            id: Uuid::new_v4(),
            message: "long telegram shutdown".into(),
            status: ScheduleStatus::Active,
            kind: ScheduleKind::Interval,
            expression: "3600".into(),
            terms: Default::default(),
            session_policy: SessionPolicy::Continuation {
                session_id: tg_session,
            },
            creator: ScheduleCreator::User,
            delivery_routing: serde_json::to_value(DeliveryRoutingRequest {
                deliver_to_origin: false,
                home_target: None,
                explicit_targets: vec![tg_target.clone()],
                store_local_output: false,
            })
            .unwrap(),
            gate: None,
            script: None,
            next_run_at: None,
            last_run_at: None,
            limits_handed_on: None,
        })
        .await
        .unwrap();
    let tg_turn = recorded_pending_turn(&tg_state, tg_session, "b".repeat(5_000)).await;
    let tg_sending = tokio::spawn({
        let state = tg_state.clone();
        let turn = tg_turn.clone();
        async move {
            pending::answer_batch(
                &state,
                tg_session,
                turn.id,
                vec![(
                    turn,
                    ReplyTargets {
                        replied: Vec::new(),
                        output: vec![(tg_schedule.id, tg_target)],
                        withheld_output: Vec::new(),
                        unresolved: false,
                    },
                )],
            )
            .await
        }
    });
    tg_holding.notified().await;
    tg_state
        .turn_shutdown_started
        .store(true, std::sync::atomic::Ordering::Release);
    tg_release.notify_one();
    let _ = tg_sending.await.unwrap();
    assert_eq!(
        tg_sent.lock().unwrap().len(),
        1,
        "part 2 must not be sent after shutdown began"
    );
}

async fn mock_telegram_holding_get_me() -> (
    String,
    Arc<Mutex<Vec<String>>>,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let holding = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let app = axum::Router::new()
        .route(
            "/bot{token}/getMe",
            axum::routing::post({
                let (holding, release) = (Arc::clone(&holding), Arc::clone(&release));
                move || {
                    let (holding, release) = (Arc::clone(&holding), Arc::clone(&release));
                    async move {
                        holding.notify_one();
                        release.notified().await;
                        axum::Json(serde_json::json!({ "ok": true, "result": { "id": 12345 } }))
                    }
                }
            }),
        )
        .route(
            "/bot{token}/sendMessage",
            axum::routing::post({
                let sent = Arc::clone(&sent);
                move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let sent = Arc::clone(&sent);
                    async move {
                        sent.lock()
                            .unwrap()
                            .push(body["text"].as_str().unwrap_or_default().to_owned());
                        axum::Json(serde_json::json!({
                            "ok": true,
                            "result": { "message_id": 1 }
                        }))
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (address, sent, holding, release)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_telegram_schedule_withdrawn_while_get_me_is_in_flight_is_not_sent() {
    use swage_protocol::client::schedule::UpdateScheduleRequest;
    use swage_storage::{
        NewSchedule, ScheduleCreator, ScheduleKind, ScheduleStatus, SessionPolicy,
    };

    let (base_url, sent, holding, release) = mock_telegram_holding_get_me().await;
    let mut state = gateway(vec![]);
    state.telegram = Some(Arc::new(
        crate::telegram::TelegramClient::new(crate::telegram::TelegramClientConfig {
            base_url,
            token: "fresh-token".into(),
            request_timeout: Duration::from_secs(5),
        })
        .unwrap(),
    ));
    let session_id = chats_session(&state).await;
    let tg_target = DeliveryTarget::Channel {
        integration: ExternalChannelIntegration::Telegram,
        account: "12345".into(),
        conversation: "777".into(),
    };
    let schedule = state
        .storage
        .create_schedule(NewSchedule {
            id: Uuid::new_v4(),
            message: "resumed telegram getMe withdrawal".into(),
            status: ScheduleStatus::Active,
            kind: ScheduleKind::Interval,
            expression: "every 1 hours".into(),
            terms: Default::default(),
            session_policy: SessionPolicy::Continuation { session_id },
            creator: ScheduleCreator::User,
            delivery_routing: serde_json::to_value(DeliveryRoutingRequest {
                deliver_to_origin: false,
                home_target: None,
                explicit_targets: vec![tg_target.clone()],
                store_local_output: false,
            })
            .unwrap(),
            gate: None,
            script: None,
            next_run_at: None,
            last_run_at: None,
            limits_handed_on: None,
        })
        .await
        .unwrap();
    let turn = recorded_pending_turn(&state, session_id, "Resumed report".into()).await;

    let sending = tokio::spawn({
        let state = state.clone();
        let turn = turn.clone();
        async move {
            pending::answer_batch(
                &state,
                session_id,
                turn.id,
                vec![(
                    turn,
                    ReplyTargets {
                        replied: Vec::new(),
                        output: vec![(schedule.id, tg_target)],
                        withheld_output: Vec::new(),
                        unresolved: false,
                    },
                )],
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), holding.notified())
        .await
        .expect("getMe should be in flight");

    crate::schedule::update_schedule(
        &state,
        schedule.id,
        UpdateScheduleRequest {
            routing: Some(DeliveryRoutingRequest {
                deliver_to_origin: false,
                home_target: None,
                explicit_targets: Vec::new(),
                store_local_output: true,
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    release.notify_one();

    let result = sending.await.unwrap();
    assert!(
        result.is_err(),
        "withdrawn destination should report failure"
    );
    assert!(
        sent.lock().unwrap().is_empty(),
        "withdrawn Telegram chat must not receive sendMessage after getMe returns"
    );
    let log = state.storage.list_delivery_records().await.unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].status, "failed");
    assert!(
        log[0]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("removed from the schedule")),
        "{:?}",
        log[0].error
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ordinary_completed_chat_reply_stops_sending_when_shutdown_begins() {
    // Part A: two webhook destinations — hold first open, start shutdown,
    // release first -> second is never claimed or sent.
    let first_received = Arc::new(Mutex::new(Vec::<String>::new()));
    let holding = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let first_app = axum::Router::new().fallback({
        let (received, holding, release) = (
            Arc::clone(&first_received),
            Arc::clone(&holding),
            Arc::clone(&release),
        );
        move |axum::Json(body): axum::Json<serde_json::Value>| {
            let (received, holding, release) = (
                Arc::clone(&received),
                Arc::clone(&holding),
                Arc::clone(&release),
            );
            async move {
                received
                    .lock()
                    .unwrap()
                    .push(body["content"].as_str().unwrap_or_default().to_owned());
                holding.notify_one();
                release.notified().await;
                axum::http::StatusCode::OK
            }
        }
    });
    let first_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let first_target = DeliveryTarget::Webhook {
        url: format!("http://{}", first_listener.local_addr().unwrap()),
    };
    tokio::spawn(async move { axum::serve(first_listener, first_app).await.unwrap() });
    let second_chat = Chat::open().await;
    let second_target = second_chat.target();

    let state = gateway(vec![]);
    let session_id = chats_session(&state).await;
    let turn = recorded_pending_turn(&state, session_id, "Completed reply".into()).await;

    let sending = tokio::spawn({
        let state = state.clone();
        let turn = turn.clone();
        async move {
            pending::answer_batch(
                &state,
                session_id,
                turn.id,
                vec![(
                    turn,
                    ReplyTargets {
                        replied: vec![first_target, second_target],
                        output: Vec::new(),
                        withheld_output: Vec::new(),
                        unresolved: false,
                    },
                )],
            )
            .await
        }
    });
    holding.notified().await;
    state
        .turn_shutdown_started
        .store(true, std::sync::atomic::Ordering::Release);
    release.notify_one();
    sending.await.unwrap().unwrap();

    assert_eq!(
        first_received.lock().unwrap().as_slice(),
        ["Completed reply"]
    );
    assert!(
        second_chat.received().is_empty(),
        "second destination of an ordinary chat reply must not be sent after shutdown began"
    );
    let left_pending = state.storage.pending_chat_deliveries().await.unwrap();
    assert_eq!(left_pending.len(), 1);
    assert!(
        !left_pending[0].sending,
        "unclaimed second destination must remain sending=false for next startup"
    );

    // Part B: multi-part Telegram ordinary chat reply — hold part 1 open, start
    // shutdown, release part 1 -> part 2 is never sent.
    let (base_url, tg_sent, tg_holding, tg_release) = mock_telegram_holding_first().await;
    let mut tg_state = gateway(vec![]);
    tg_state.telegram = Some(Arc::new(
        crate::telegram::TelegramClient::new(crate::telegram::TelegramClientConfig {
            base_url,
            token: "test-token".into(),
            request_timeout: Duration::from_secs(5),
        })
        .unwrap(),
    ));
    let tg_session = chats_session(&tg_state).await;
    let tg_target = DeliveryTarget::Channel {
        integration: ExternalChannelIntegration::Telegram,
        account: "12345".into(),
        conversation: "777".into(),
    };
    let tg_turn = recorded_pending_turn(&tg_state, tg_session, "c".repeat(5_000)).await;
    let tg_sending = tokio::spawn({
        let state = tg_state.clone();
        let turn = tg_turn.clone();
        async move {
            pending::answer_batch(
                &state,
                tg_session,
                turn.id,
                vec![(
                    turn,
                    ReplyTargets {
                        replied: vec![tg_target],
                        output: Vec::new(),
                        withheld_output: Vec::new(),
                        unresolved: false,
                    },
                )],
            )
            .await
        }
    });
    tg_holding.notified().await;
    tg_state
        .turn_shutdown_started
        .store(true, std::sync::atomic::Ordering::Release);
    tg_release.notify_one();
    let _ = tg_sending.await.unwrap();
    assert_eq!(
        tg_sent.lock().unwrap().len(),
        1,
        "part 2 of an ordinary Telegram reply must not be sent after shutdown began"
    );

    // Part C: ordinary Telegram chat reply waiting in getMe when shutdown begins
    // -> no sendMessage goes out and pending row is reset to sending=false.
    let (gm_url, gm_sent, gm_holding, gm_release) = mock_telegram_holding_get_me().await;
    let mut gm_state = gateway(vec![]);
    gm_state.telegram = Some(Arc::new(
        crate::telegram::TelegramClient::new(crate::telegram::TelegramClientConfig {
            base_url: gm_url,
            token: "fresh-token".into(),
            request_timeout: Duration::from_secs(5),
        })
        .unwrap(),
    ));
    let gm_session = chats_session(&gm_state).await;
    let gm_target = DeliveryTarget::Channel {
        integration: ExternalChannelIntegration::Telegram,
        account: "12345".into(),
        conversation: "777".into(),
    };
    let gm_turn = recorded_pending_turn(&gm_state, gm_session, "Wait for getMe".into()).await;
    let gm_sending = tokio::spawn({
        let state = gm_state.clone();
        let turn = gm_turn.clone();
        async move {
            pending::answer_batch(
                &state,
                gm_session,
                turn.id,
                vec![(
                    turn,
                    ReplyTargets {
                        replied: vec![gm_target],
                        output: Vec::new(),
                        withheld_output: Vec::new(),
                        unresolved: false,
                    },
                )],
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), gm_holding.notified())
        .await
        .expect("getMe should be in flight");
    gm_state
        .turn_shutdown_started
        .store(true, std::sync::atomic::Ordering::Release);
    gm_release.notify_one();
    gm_sending.await.unwrap().unwrap();
    assert!(
        gm_sent.lock().unwrap().is_empty(),
        "no sendMessage should leave when shutdown starts during getMe"
    );
    let gm_pending = gm_state.storage.pending_chat_deliveries().await.unwrap();
    assert_eq!(gm_pending.len(), 1);
    assert!(
        !gm_pending[0].sending,
        "stopped row must be reset to sending=false so the next startup sends it cleanly"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_conversation_while_sending_a_prepared_reply_still_reaches_every_chat_without_keeping_its_text()
 {
    // Part A: two chats, first request held open while the conversation is
    // deleted -> both chats receive the prepared reply once, and no copy of
    // its text stays in the store once settled.
    let first_received = Arc::new(Mutex::new(Vec::<String>::new()));
    let holding = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let first_app = axum::Router::new().fallback({
        let (received, holding, release) = (
            Arc::clone(&first_received),
            Arc::clone(&holding),
            Arc::clone(&release),
        );
        move |axum::Json(body): axum::Json<serde_json::Value>| {
            let (received, holding, release) = (
                Arc::clone(&received),
                Arc::clone(&holding),
                Arc::clone(&release),
            );
            async move {
                received
                    .lock()
                    .unwrap()
                    .push(body["content"].as_str().unwrap_or_default().to_owned());
                holding.notify_one();
                release.notified().await;
                axum::http::StatusCode::OK
            }
        }
    });
    let first_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let first_target = DeliveryTarget::Webhook {
        url: format!("http://{}", first_listener.local_addr().unwrap()),
    };
    tokio::spawn(async move { axum::serve(first_listener, first_app).await.unwrap() });
    let second_chat = Chat::open().await;
    let second_target = second_chat.target();

    let state = gateway(vec![]);
    let session_id = chats_session(&state).await;
    let secret_reply = "Prepared reply text that must not remain stored";
    let turn = recorded_pending_turn(&state, session_id, secret_reply.into()).await;

    let sending = tokio::spawn({
        let state = state.clone();
        let turn = turn.clone();
        async move {
            pending::answer_batch(
                &state,
                session_id,
                turn.id,
                vec![(
                    turn,
                    ReplyTargets {
                        replied: vec![first_target, second_target],
                        output: Vec::new(),
                        withheld_output: Vec::new(),
                        unresolved: false,
                    },
                )],
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), holding.notified())
        .await
        .expect("first chat request should be in flight");

    assert!(state.storage.delete_session(session_id).await.unwrap());
    release.notify_one();
    sending.await.unwrap().unwrap();

    assert_eq!(first_received.lock().unwrap().as_slice(), [secret_reply]);
    assert_eq!(second_chat.received(), [secret_reply]);
    assert!(
        state
            .storage
            .pending_chat_deliveries()
            .await
            .unwrap()
            .is_empty()
    );
    let records = state.storage.list_delivery_records().await.unwrap();
    assert_eq!(records.len(), 2);
    for record in &records {
        assert_eq!(record.status, "sent");
        assert!(
            record.content.is_empty() && !record.content.contains(secret_reply),
            "no copy of the deleted conversation's reply text may stay in delivery_records: {:?}",
            record.content
        );
    }

    // Part B: restart between deleting the conversation and sending prepared
    // replies -> both chats still receive the reply once on startup, and no
    // copy of the reply text remains in the reopened file-backed store.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("swage.db");
    let chat_a = Chat::open().await;
    let chat_b = Chat::open().await;
    let storage = Arc::new(swage_storage::SqliteStorage::open(&db_path).unwrap());
    let file_state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(MultiRoundMockProvider::new(vec![])),
        Default::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let file_session = chats_session(&file_state).await;
    let restart_reply = "Prepared reply surviving deletion and restart";
    let file_turn = recorded_pending_turn(&file_state, file_session, restart_reply.into()).await;
    let planned = pending::for_targets(
        Some((file_session, file_turn.id)),
        &[chat_a.target(), chat_b.target()],
        restart_reply,
    );
    assert!(
        file_state
            .storage
            .prepare_chat_deliveries(ReplySource::Turn(file_turn.id), &planned)
            .await
            .unwrap()
    );
    assert!(
        file_state
            .storage
            .delete_session(file_session)
            .await
            .unwrap()
    );
    drop(file_state);
    drop(storage);

    let reopened = Arc::new(swage_storage::SqliteStorage::open(&db_path).unwrap());
    let reopened_state = AppState::for_test(
        reopened.clone(),
        reopened.clone(),
        Arc::new(MultiRoundMockProvider::new(vec![])),
        Default::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    for _ in 0..2 {
        OutstandingReplies::read(&reopened_state)
            .await
            .unwrap()
            .deliver(&reopened_state)
            .await;
    }
    assert_eq!(chat_a.received(), [restart_reply]);
    assert_eq!(chat_b.received(), [restart_reply]);
    assert!(
        reopened_state
            .storage
            .pending_chat_deliveries()
            .await
            .unwrap()
            .is_empty()
    );
    let restarted_records = reopened_state
        .storage
        .list_delivery_records()
        .await
        .unwrap();
    assert_eq!(restarted_records.len(), 2);
    for record in &restarted_records {
        assert_eq!(record.status, "sent");
        assert!(
            record.content.is_empty(),
            "settled record after restart must retain no deleted reply text: {:?}",
            record.content
        );
    }
}
