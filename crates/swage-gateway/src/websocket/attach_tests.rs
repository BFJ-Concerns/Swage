//! A view attaching to a conversation: the frame that says it holds the
//! conversation, a running turn sent from its start, and the heartbeat that
//! lets each end notice a dead socket.

use std::sync::Arc;
use std::time::Duration;

use axum::routing::get;
use futures::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use swage_storage::store::{SessionStore, Storage, TopicStore};

use super::ServerEvent;
use crate::state::{AppState, ViewLiveness};
use crate::test_support::MockProvider;

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn state_with_session() -> (AppState, Uuid, tempfile::TempDir) {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let state = AppState::new_with_config_root(
        storage.clone() as Arc<dyn Storage>,
        storage as Arc<dyn TopicStore>,
        Arc::new(MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    (state, session.id, root)
}

/// Serve the conversation socket over `state` and return where it listens.
async fn serve(state: AppState) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let router = axum::Router::new()
        .route("/ws/{id}", get(super::ws_handler))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (address, server)
}

async fn next_event(socket: &mut Socket) -> ServerEvent {
    loop {
        let frame = timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("a frame arrives")
            .expect("the socket stays open")
            .expect("the frame is read");
        if let Message::Text(text) = frame {
            return serde_json::from_str(text.as_str()).unwrap();
        }
    }
}

/// The frames a view is sent up to and including `turn_replay_ended`, as
/// their `type` names.
async fn frames_through_replay(socket: &mut Socket) -> Vec<serde_json::Value> {
    let mut frames = Vec::new();
    loop {
        let frame = timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("a frame arrives")
            .expect("the socket stays open")
            .expect("the frame is read");
        let Message::Text(text) = frame else { continue };
        let frame: serde_json::Value = serde_json::from_str(text.as_str()).unwrap();
        let ended = frame["type"] == "turn_replay_ended";
        frames.push(frame);
        if ended {
            return frames;
        }
    }
}

fn token(content: &str) -> ServerEvent {
    ServerEvent::Token {
        content: content.into(),
    }
}

fn tool_start(call_id: &str) -> ServerEvent {
    ServerEvent::ToolStart {
        call_id: call_id.into(),
        tool: "file_list".into(),
        arguments: serde_json::json!({"path": "."}),
        parent_call_id: None,
        summary: None,
        began_ms_ago: None,
    }
}

fn tool_end(call_id: &str) -> ServerEvent {
    ServerEvent::ToolEnd {
        admitted_as: None,
        execution: None,
        call_id: call_id.into(),
        tool: "file_list".into(),
        result: serde_json::json!({"entries": []}),
        status: "success".into(),
        duration_ms: 1,
        truncated: false,
        total_bytes: None,
        parent_call_id: None,
    }
}

fn turn_complete(turn_id: Uuid) -> ServerEvent {
    ServerEvent::TurnComplete {
        incomplete_reason: None,
        turn_id,
        input_tokens: None,
        output_tokens: None,
        cost_microcents: None,
        structured_output: None,
    }
}

/// A turn that wrote, called a tool, and is writing again.
async fn run_turn_to_its_second_passage(state: &AppState, session_id: Uuid) -> Uuid {
    let turn_id = Uuid::new_v4();
    let frames = [
        ServerEvent::TurnStarted {
            turn_id,
            thread_id: Uuid::new_v4(),
            client_id: None,
            began_ms_ago: None,
        },
        token("First passage, "),
        token("before any call. "),
        tool_start("call-1"),
        tool_end("call-1"),
        token("Second "),
        token("passage, "),
    ];
    for frame in frames {
        state.send_to_session(session_id, &frame).await;
    }
    turn_id
}

fn types(frames: &[ServerEvent]) -> Vec<String> {
    frames
        .iter()
        .map(|frame| {
            serde_json::to_value(frame).unwrap()["type"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

fn drain(events: &mut mpsc::UnboundedReceiver<ServerEvent>) -> Vec<ServerEvent> {
    std::iter::from_fn(|| events.try_recv().ok()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_view_attached_to_an_idle_conversation_is_told_no_turn_runs() {
    let (state, session_id, _root) = state_with_session().await;
    let (view, mut events) = mpsc::unbounded_channel();

    state
        .attach_view(session_id, view, vec!["tools".into()])
        .await;

    let frames = drain(&mut events);
    assert!(
        matches!(
            frames.as_slice(),
            [ServerEvent::Attached { channels, heartbeat_interval_ms: 5_000, silence_limit_ms: 15_000, running_turn_id: None }]
                if channels == &["tools"]
        ),
        "{frames:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_view_attached_mid_turn_is_sent_the_turn_from_its_start_and_each_later_frame_once() {
    let (state, session_id, _root) = state_with_session().await;
    let turn_id = run_turn_to_its_second_passage(&state, session_id).await;
    let (view, mut events) = mpsc::unbounded_channel();

    state.attach_view(session_id, view, Vec::new()).await;
    state
        .send_to_session(session_id, &token("between the calls."))
        .await;
    state
        .send_to_session(session_id, &turn_complete(turn_id))
        .await;

    let frames = drain(&mut events);
    assert_eq!(
        types(&frames),
        [
            "attached",
            "turn_replay_started",
            "turn_started",
            "token",
            "tool_start",
            "tool_end",
            "token",
            "turn_replay_ended",
            "token",
            "turn_complete",
        ]
    );
    assert!(matches!(
        &frames[0],
        ServerEvent::Attached { running_turn_id: Some(running), .. } if *running == turn_id
    ));
    let text: Vec<&str> = frames
        .iter()
        .filter_map(|frame| match frame {
            ServerEvent::Token { content } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        text,
        [
            "First passage, before any call. ",
            "Second passage, ",
            "between the calls."
        ],
        "the replay carries each passage as one piece, and the live text after it"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_view_attached_after_a_turn_closed_is_sent_no_replay() {
    let (state, session_id, _root) = state_with_session().await;
    let turn_id = run_turn_to_its_second_passage(&state, session_id).await;
    state
        .send_to_session(session_id, &turn_complete(turn_id))
        .await;
    let (view, mut events) = mpsc::unbounded_channel();

    state.attach_view(session_id, view, Vec::new()).await;

    assert_eq!(types(&drain(&mut events)), ["attached"]);
}

/// A turn that fails in its runtime says so in an `error` frame, which
/// names no turn. A view attached before the turn's events are finished is
/// sent that frame with the rest of the turn; one attached after is not.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_ended_by_an_error_frame_is_replayed_until_its_events_are_finished() {
    let (state, session_id, _root) = state_with_session().await;
    let turn_id = run_turn_to_its_second_passage(&state, session_id).await;
    state
        .send_to_session(
            session_id,
            &ServerEvent::Error {
                code: "agent_error".into(),
                message: "the provider failed".into(),
            },
        )
        .await;
    let (during, mut during_events) = mpsc::unbounded_channel();
    state.attach_view(session_id, during, Vec::new()).await;

    state.finish_turn_events(session_id, turn_id).await;
    let (after, mut after_events) = mpsc::unbounded_channel();
    state.attach_view(session_id, after, Vec::new()).await;

    let replayed = types(&drain(&mut during_events));
    assert_eq!(
        &replayed[replayed.len() - 2..],
        ["error", "turn_replay_ended"]
    );
    assert_eq!(types(&drain(&mut after_events)), ["attached"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_opens_replaces_the_frames_kept_of_the_one_before() {
    let (state, session_id, _root) = state_with_session().await;
    run_turn_to_its_second_passage(&state, session_id).await;
    let next = Uuid::new_v4();
    state
        .send_to_session(
            session_id,
            &ServerEvent::QueueDrained {
                session_id,
                turn_id: next,
                thread_id: Uuid::new_v4(),
                queued_ids: Vec::new(),
                began_ms_ago: None,
            },
        )
        .await;
    state
        .send_to_session(session_id, &token("Next turn."))
        .await;
    let (view, mut events) = mpsc::unbounded_channel();

    state.attach_view(session_id, view, Vec::new()).await;

    let frames = drain(&mut events);
    assert_eq!(
        types(&frames),
        [
            "attached",
            "turn_replay_started",
            "queue_drained",
            "token",
            "turn_replay_ended"
        ]
    );
    assert!(matches!(
        &frames[1],
        ServerEvent::TurnReplayStarted { turn_id } if *turn_id == next
    ));
}

/// The channels named in the upgrade's query are in force for the replay:
/// a view that named `tools` is sent the running turn's calls, and one that
/// named none is sent its text alone.
#[tokio::test(flavor = "multi_thread")]
async fn the_replay_carries_what_the_channels_named_at_the_upgrade_allow() {
    let (state, session_id, _root) = state_with_session().await;
    run_turn_to_its_second_passage(&state, session_id).await;
    let (address, server) = serve(state).await;
    let kinds = |frames: &[serde_json::Value]| -> Vec<String> {
        frames
            .iter()
            .map(|frame| frame["type"].as_str().unwrap().to_owned())
            .collect()
    };

    let (mut with_tools, _) = tokio_tungstenite::connect_async(format!(
        "ws://{address}/ws/{session_id}?channels=tools,retry,unheard-of"
    ))
    .await
    .unwrap();
    let frames = frames_through_replay(&mut with_tools).await;
    assert_eq!(frames[0]["channels"], serde_json::json!(["tools", "retry"]));
    assert_eq!(
        kinds(&frames),
        [
            "attached",
            "turn_replay_started",
            "turn_started",
            "token",
            "tool_start",
            "tool_end",
            "token",
            "turn_replay_ended"
        ]
    );
    with_tools.close(None).await.unwrap();
    while with_tools.next().await.is_some() {}

    // The first view's hold is released once its socket has closed.
    let frames = loop {
        let (mut without, _) =
            tokio_tungstenite::connect_async(format!("ws://{address}/ws/{session_id}"))
                .await
                .unwrap();
        if matches!(next_event(&mut without).await, ServerEvent::Attached { channels, .. } if channels.is_empty())
        {
            break frames_through_replay(&mut without).await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(
        kinds(&frames),
        [
            "turn_replay_started",
            "turn_started",
            "token",
            "token",
            "turn_replay_ended"
        ]
    );
    server.abort();
}

fn quick_liveness() -> ViewLiveness {
    ViewLiveness {
        heartbeat_interval: Duration::from_millis(40),
        silence_limit: Duration::from_millis(160),
    }
}

/// A view that answers each heartbeat keeps its conversation for longer
/// than the gateway would wait in silence.
#[tokio::test(flavor = "multi_thread")]
async fn a_view_that_answers_each_heartbeat_keeps_its_conversation() {
    let (mut state, session_id, _root) = state_with_session().await;
    state.view_liveness = quick_liveness();
    let (address, server) = serve(state.clone()).await;
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{address}/ws/{session_id}"))
            .await
            .unwrap();
    assert!(matches!(
        next_event(&mut socket).await,
        ServerEvent::Attached {
            heartbeat_interval_ms: 40,
            silence_limit_ms: 160,
            ..
        }
    ));

    for _ in 0..8 {
        assert!(matches!(
            next_event(&mut socket).await,
            ServerEvent::Heartbeat
        ));
        socket
            .send(Message::Text(r#"{"type":"heartbeat"}"#.into()))
            .await
            .unwrap();
    }

    assert!(state.view_holds.holds(session_id));
    server.abort();
}

/// A view the gateway hears nothing from for its silence limit, one
/// heartbeat interval short of the view's own, has its socket closed and
/// its conversation released, so the view's next socket is admitted.
#[tokio::test(flavor = "multi_thread")]
async fn a_silent_view_loses_its_conversation_before_it_would_dial_again() {
    let (mut state, session_id, _root) = state_with_session().await;
    state.view_liveness = quick_liveness();
    let (address, server) = serve(state.clone()).await;
    let url = format!("ws://{address}/ws/{session_id}");
    // Start the clock before the upgrade completes so it never lags the
    // gateway's own silence timer on a busy runner.
    let connected_at = tokio::time::Instant::now();
    let (mut silent, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    assert!(matches!(
        next_event(&mut silent).await,
        ServerEvent::Attached { .. }
    ));

    // The gateway's socket is not read, as a dead connection's is not.
    timeout(Duration::from_secs(5), async {
        while state.view_holds.holds(session_id) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the gateway releases the silent view");
    assert!(
        connected_at.elapsed() >= Duration::from_millis(120),
        "released after the gateway's silence limit, not before"
    );

    let (mut again, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    assert!(matches!(
        next_event(&mut again).await,
        ServerEvent::Attached { .. }
    ));
    server.abort();
}

/// The gateway's limit runs from the frame it last heard, not to the
/// heartbeat after it: a view that answers one heartbeat and is then cut
/// off counts its own limit from that heartbeat, and the conversation is
/// free before that limit ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_view_cut_off_after_an_answer_is_released_within_the_gateway_s_limit() {
    let (mut state, session_id, _root) = state_with_session().await;
    state.view_liveness = ViewLiveness {
        heartbeat_interval: Duration::from_millis(400),
        silence_limit: Duration::from_millis(1_200),
    };
    let (address, server) = serve(state.clone()).await;
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{address}/ws/{session_id}"))
            .await
            .unwrap();
    assert!(matches!(
        next_event(&mut socket).await,
        ServerEvent::Attached { .. }
    ));
    assert!(matches!(
        next_event(&mut socket).await,
        ServerEvent::Heartbeat
    ));
    let answered_at = tokio::time::Instant::now();
    socket
        .send(Message::Text(r#"{"type":"heartbeat"}"#.into()))
        .await
        .unwrap();

    // The view's own limit ends 1200 ms after the heartbeat it answered;
    // the gateway's 800 ms after the answer.
    timeout(Duration::from_millis(1_000), async {
        while state.view_holds.holds(session_id) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the conversation is free before the view's own limit ends");
    assert!(
        answered_at.elapsed() >= Duration::from_millis(700),
        "not released while the view may still be heard from"
    );
    server.abort();
}

/// A heartbeat answered is the view being heard from and nothing more: it
/// is no act of the person's, so the gateway's idle clock, which counts
/// whole seconds, runs on while the view answers.
#[tokio::test(flavor = "multi_thread")]
async fn a_view_s_heartbeat_is_not_activity() {
    let (mut state, session_id, _root) = state_with_session().await;
    state.view_liveness = quick_liveness();
    let (address, server) = serve(state.clone()).await;
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{address}/ws/{session_id}"))
            .await
            .unwrap();
    assert!(matches!(
        next_event(&mut socket).await,
        ServerEvent::Attached { .. }
    ));
    state.activity_tracker.record_activity();

    let answering = tokio::time::Instant::now();
    while answering.elapsed() < Duration::from_millis(2_200) {
        assert!(matches!(
            next_event(&mut socket).await,
            ServerEvent::Heartbeat
        ));
        socket
            .send(Message::Text(r#"{"type":"heartbeat"}"#.into()))
            .await
            .unwrap();
    }

    assert!(state.activity_tracker.seconds_since_last_activity() >= 1);
    assert!(state.view_holds.holds(session_id));
    server.abort();
}

/// A socket that asks for a held conversation has the holder asked whether
/// it is there: the holder is sent a heartbeat at once, long before its next
/// is due, and the frame it answers with refuses the socket that asked. The
/// holder keeps the conversation.
#[tokio::test(flavor = "multi_thread")]
async fn a_socket_is_refused_once_the_holding_view_answers() {
    let (state, session_id, _root) = state_with_session().await;
    let (address, server) = serve(state.clone()).await;
    let url = format!("ws://{address}/ws/{session_id}");
    let (mut holder, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    assert!(matches!(
        next_event(&mut holder).await,
        ServerEvent::Attached {
            heartbeat_interval_ms: 5_000,
            ..
        }
    ));

    let (mut asking, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let asked = timeout(Duration::from_secs(2), next_event(&mut holder))
        .await
        .expect("the holder is asked at once, not at its next heartbeat");
    assert!(matches!(asked, ServerEvent::Heartbeat));
    assert!(
        timeout(Duration::from_millis(100), asking.next())
            .await
            .is_err(),
        "nothing is said of the holder until it has answered"
    );

    holder
        .send(Message::Text(r#"{"type":"heartbeat"}"#.into()))
        .await
        .unwrap();
    assert!(matches!(
        next_event(&mut asking).await,
        ServerEvent::Error { code, .. } if code == "already_connected"
    ));
    assert!(matches!(
        timeout(Duration::from_secs(5), asking.next())
            .await
            .expect("the refused socket is closed"),
        None | Some(Ok(Message::Close(_))) | Some(Err(_))
    ));
    assert!(state.view_holds.holds(session_id));
    server.abort();
}

/// A holder whose connection died without closing answers nothing. The
/// socket that asked is told nothing of another view: it waits, and is
/// given the conversation when the gateway lets the silent holder go.
#[tokio::test(flavor = "multi_thread")]
async fn a_socket_waits_out_a_silent_holder_and_is_given_the_conversation() {
    let (mut state, session_id, _root) = state_with_session().await;
    state.view_liveness = quick_liveness();
    let (address, server) = serve(state.clone()).await;
    let url = format!("ws://{address}/ws/{session_id}");
    // The holder's socket stays open and is never read again.
    let (mut silent, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    assert!(matches!(
        next_event(&mut silent).await,
        ServerEvent::Attached { .. }
    ));

    let (mut asking, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

    assert!(
        matches!(next_event(&mut asking).await, ServerEvent::Attached { .. }),
        "the first frame the socket is sent is that it holds the conversation"
    );
    server.abort();
}

/// A socket waiting on a holder is given the conversation the moment the
/// holder closes, and a message its view sent while it waited is acted on.
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_socket_takes_over_when_the_holder_closes_and_its_message_is_run() {
    let (state, session_id) = crate::test_support::make_state_with_session(vec![
        swage_core::StreamChunk::Delta {
            content: "Answered.".into(),
        },
        swage_core::StreamChunk::Done {
            finish_reason: Some(swage_core::FinishReason::Stop),
        },
    ])
    .await;
    let (address, server) = serve(state.clone()).await;
    let url = format!("ws://{address}/ws/{session_id}");
    let (mut holder, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    assert!(matches!(
        next_event(&mut holder).await,
        ServerEvent::Attached { .. }
    ));

    let (mut asking, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let client_id = Uuid::new_v4();
    asking
        .send(Message::Text(
            serde_json::json!({"type": "send_message", "content": "Sent while waiting", "client_id": client_id})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    assert!(
        timeout(Duration::from_millis(100), asking.next())
            .await
            .is_err(),
        "the socket waits while the holder neither answers nor goes"
    );

    // The holder goes without answering: with the default liveness its
    // silence would not free the conversation for ten seconds.
    holder.close(None).await.unwrap();

    let attached = timeout(Duration::from_secs(2), next_event(&mut asking))
        .await
        .expect("given the conversation as the holder goes");
    assert!(matches!(attached, ServerEvent::Attached { .. }));
    let started = timeout(Duration::from_secs(10), async {
        loop {
            if let ServerEvent::TurnStarted { client_id, .. } = next_event(&mut asking).await {
                break client_id;
            }
        }
    })
    .await
    .expect("the message sent while waiting starts a turn");
    assert_eq!(started, Some(client_id));
    server.abort();
}

/// A message written to an admitted socket that closes straight after is
/// still run: a page that has left its conversation sends what waited for
/// the connection and lets the connection go in one step.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_written_as_its_socket_closes_is_run() {
    let (state, session_id) = crate::test_support::make_state_with_session(vec![
        swage_core::StreamChunk::Delta {
            content: "Answered.".into(),
        },
        swage_core::StreamChunk::Done {
            finish_reason: Some(swage_core::FinishReason::Stop),
        },
    ])
    .await;
    let (address, server) = serve(state.clone()).await;
    let url = format!("ws://{address}/ws/{session_id}");
    let (mut view, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    assert!(matches!(
        next_event(&mut view).await,
        ServerEvent::Attached { .. }
    ));

    view.send(Message::Text(
        serde_json::json!({"type": "send_message", "content": "Sent on the way out"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    view.close(None).await.unwrap();

    let thread = crate::thread_selection::resolve_thread_for_session(
        state.storage.as_ref(),
        session_id,
        None,
    )
    .await
    .unwrap();
    let recorded = timeout(Duration::from_secs(10), async {
        loop {
            let messages = state
                .storage
                .list_messages_by_thread(thread.id)
                .await
                .unwrap();
            if messages.len() == 2 {
                break messages;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the message and its reply are recorded though the view has gone");
    assert_eq!(
        recorded
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>(),
        vec!["Sent on the way out", "Answered."],
        "the message ran once, to the whole of its reply"
    );
    assert_eq!(recorded[0].turn_id, recorded[1].turn_id);
    server.abort();
}

/// A view that joins a running turn is sent the model's words as the first
/// view was, whatever is registered. What a tool returned stays masked, and
/// rotating or revoking the secret cannot expose it.
#[tokio::test(flavor = "multi_thread")]
async fn a_replay_carries_the_models_words_as_written_and_tool_results_masked() {
    let (state, session_id, _root) = state_with_session().await;
    let old_secret = "old-live-credential-999";
    state
        .storage
        .registered_secret_values()
        .replace(vec![old_secret.into()]);

    let turn_id = Uuid::new_v4();
    state
        .send_to_session(
            session_id,
            &ServerEvent::TurnStarted {
                turn_id,
                thread_id: Uuid::new_v4(),
                client_id: None,
                began_ms_ago: None,
            },
        )
        .await;
    state
        .send_to_session(session_id, &token(&format!("Token {old_secret} here.")))
        .await;
    state
        .send_to_session(
            session_id,
            &ServerEvent::ToolEnd {
                admitted_as: None,
                execution: None,
                call_id: "call-1".into(),
                tool: "shell".into(),
                result: serde_json::json!({ "output": format!("Bearer {old_secret}") }),
                status: "success".into(),
                duration_ms: 1,
                truncated: false,
                total_bytes: None,
                parent_call_id: None,
            },
        )
        .await;

    // Rotate the secret so the registry no longer holds the old value.
    state
        .storage
        .registered_secret_values()
        .replace(vec!["new-rotated-credential-000".into()]);

    let (view, mut events) = mpsc::unbounded_channel();
    state
        .attach_view(session_id, view, vec!["tools".into()])
        .await;

    let frames = drain(&mut events);
    assert!(frames.iter().any(|event| matches!(
        event,
        ServerEvent::Token { content } if *content == format!("Token {old_secret} here.")
    )));
    let result = frames
        .iter()
        .find_map(|event| match event {
            ServerEvent::ToolEnd { result, .. } => Some(result),
            _ => None,
        })
        .expect("the replay carries the call");
    assert_eq!(result["output"], "Bearer [REDACTED_SECRET]");
}

/// The conversation's record, as its route gives it.
async fn read_record(
    state: &AppState,
    session_id: Uuid,
) -> swage_protocol::client::conversation::ConversationDetail {
    let response = crate::handlers::conversations::get_conversation(
        axum::extract::State(state.clone()),
        crate::config_change::RouteCaller::PERSON,
        crate::error::Path(session_id),
    )
    .await
    .unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// Read the record until `settled` holds of it.
async fn record_once(
    state: &AppState,
    session_id: Uuid,
    settled: impl Fn(&swage_protocol::client::conversation::ConversationDetail) -> bool,
) -> swage_protocol::client::conversation::ConversationDetail {
    timeout(Duration::from_secs(5), async {
        loop {
            let record = read_record(state, session_id).await;
            if settled(&record) {
                return record;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the record settles")
}

/// A message read off a socket that then closes is named by the record as
/// arriving for as long as the gateway takes over it, and is in the queue
/// once it is not. The record never leaves it out unsaid.
#[tokio::test(flavor = "multi_thread")]
async fn the_record_names_a_message_still_being_taken_in_after_its_view_has_gone() {
    let (state, session_id) = crate::test_support::make_state_with_session(vec![]).await;
    state
        .occupy_session(session_id, tokio_util::sync::CancellationToken::new())
        .await;
    let (address, server) = serve(state.clone()).await;
    let (view, client_id) = (Uuid::new_v4(), Uuid::new_v4());
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{address}/ws/{session_id}?view={view}"))
            .await
            .unwrap();
    assert!(matches!(
        next_event(&mut socket).await,
        ServerEvent::Attached { .. }
    ));
    let record = read_record(&state, session_id).await;
    assert_eq!(record.view, Some(view));
    assert!(record.arriving.is_empty());

    // Nothing joins the queue while this is held.
    let queue_held = state.queue_arrivals.lock().await;
    let frame = serde_json::json!({
        "type": "send_message", "client_id": client_id, "content": "Sent, and then the page closed",
    });
    socket
        .send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
    socket.close(None).await.unwrap();

    let record = record_once(&state, session_id, |record| record.view.is_none()).await;
    assert_eq!(record.arriving, [client_id]);
    assert!(record.queued.is_empty());

    drop(queue_held);
    let record = record_once(&state, session_id, |record| record.arriving.is_empty()).await;
    assert_eq!(
        record
            .queued
            .iter()
            .map(|queued| queued.client_id)
            .collect::<Vec<_>>(),
        [Some(client_id)]
    );
    server.abort();
}
