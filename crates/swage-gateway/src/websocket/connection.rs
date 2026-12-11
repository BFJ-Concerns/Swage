use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket};
use axum::{
    extract::{Path, Query, State, WebSocketUpgrade},
    response::{IntoResponse, Response},
};
use futures::{SinkExt, StreamExt};
use tokio::sync::{Mutex, broadcast, mpsc};
use uuid::Uuid;

use swage_protocol::client::error::ErrorCode;
use swage_protocol::client::websocket::{ClientEvent, ConversationSocketQuery};
use swage_storage::store::SecretStore;

use crate::answer_masking::server_event_text;
use crate::{error::ApiError, state::AppState, subscription::SubscriptionState};

use super::{ServerEvent, dispatch_client_message};

// ---------------------------------------------------------------------------
// Route handler
// ---------------------------------------------------------------------------

/// Validate preconditions for a WebSocket upgrade.
///
/// Returns `None` if the upgrade can proceed, or `Some(error)` if it
/// should be rejected. Extracted so the precondition logic can be tested
/// independently of the WebSocket upgrade machinery.
pub(crate) async fn check_upgrade_preconditions(
    state: &AppState,
    session_id: Uuid,
) -> Option<ApiError> {
    // Verify the conversation (session) exists in storage.
    match state.storage.get_session(session_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return Some(ApiError::not_found("conversation", session_id));
        }
        Err(e) => {
            tracing::error!(%session_id, error = %e, "storage error checking conversation");
            return Some(ApiError::internal("failed to check conversation".into()));
        }
    }

    // Connecting is resuming: an archived conversation a client opens
    // returns to the recent list now, before its first turn. Visibility
    // only, and idempotent — a live session is unchanged.
    match state.storage.unarchive_session(session_id).await {
        Ok(true) => crate::service::announce_session_updated(&state.broadcast, session_id),
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(%session_id, error = %e, "failed to unarchive the resumed conversation")
        }
    }

    if state.active_connections.lock().await.contains(&session_id) {
        return Some(ApiError::new(
            ErrorCode::AlreadyConnected,
            format!("conversation {session_id} already has an active connection"),
        ));
    }

    None
}

/// Axum route handler for `GET /api/conversations/:id/ws`.
///
/// Missing conversations fail the upgrade. An existing connection refuses
/// ownership with an error event after the upgrade, then closes the socket
/// without registering another client. The query names the channels in force
/// from the socket's first frame.
pub async fn ws_handler(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
    Query(query): Query<ConversationSocketQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Some(rejection) = check_upgrade_preconditions(&state, session_id).await {
        if rejection.code() == ErrorCode::AlreadyConnected {
            return ws.on_upgrade(move |socket| refuse_duplicate(socket, session_id));
        }
        return rejection.into_response();
    }

    ws.on_upgrade(move |socket| async move {
        if !state.active_connections.lock().await.insert(session_id) {
            refuse_duplicate(socket, session_id).await;
            return;
        }
        crate::presence::record_client_connected(&state, session_id).await;
        handle_connection(socket, state, session_id, query.channel_names()).await;
    })
}

async fn refuse_duplicate(mut socket: WebSocket, session_id: Uuid) {
    // Browsers hide HTTP upgrade refusals. Send the reason after upgrade.
    let event = ServerEvent::Error {
        code: "already_connected".into(),
        message: format!("conversation {session_id} already has an active connection"),
    };
    if let Ok(frame) = serde_json::to_string(&event) {
        let _ = socket.send(Message::Text(frame.into())).await;
    }
    let _ = socket.send(Message::Close(None)).await;
}

/// Handle an established WebSocket connection for a conversation.
///
/// Splits the socket into a sender and receiver. Incoming client events are
/// dispatched to turn processing; outgoing server events are forwarded from a
/// channel to the WebSocket.
///
/// If the client disconnects while a turn is active, the turn continues in the
/// background and writes its result to storage. `channels` are the channel
/// names the upgrade's query gave.
async fn handle_connection(
    socket: WebSocket,
    state: AppState,
    session_id: Uuid,
    channels: Vec<String>,
) {
    let (mut ws_sink, mut ws_stream) = socket.split();

    // Per-connection observability subscription state. Initialised with
    // force_on from config so all events are delivered when the gateway is
    // running in development/debug mode without requiring explicit subscriptions.
    // The channels named at the upgrade are in force before the view is
    // attached, so they decide what a running turn's replay carries.
    let mut subscription =
        SubscriptionState::new(state.active_config().runtime.observability.force_on);
    let channels = subscription.subscribe(&channels);
    let subscription = Arc::new(Mutex::new(subscription));

    // Subscribe to the server-wide broadcast channel before spawning the
    // forwarding task so no broadcast events (e.g. Shutdown) are missed.
    let bcast_rx = state.broadcast.subscribe();
    // Channel that turn processing uses to send events back to this connection.
    let (tx, rx) = mpsc::unbounded_channel::<ServerEvent>();
    // Everything the session's turns send reaches this connection through
    // the same channel, lossless and in order, after the frame that says the
    // view holds the conversation and the running turn so far.
    state.attach_view(session_id, tx.clone(), channels).await;

    // Spawn a forwarding task: reads from both the per-turn mpsc channel and
    // the server-wide broadcast channel, writing each event to the WebSocket.
    let stop_forwarding = tokio_util::sync::CancellationToken::new();
    let stopped = stop_forwarding.clone();
    let forward_subscription = Arc::clone(&subscription);
    let store = Arc::clone(&state.storage) as Arc<dyn SecretStore>;
    let mut forward_task = tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = stopped.cancelled() => {}
            _ = forward_events(&mut ws_sink, session_id, rx, bcast_rx, forward_subscription, store) => {}
        }
        ws_sink
    });

    if state.shutdown_signal.is_cancelled() {
        let _ = tx.send(ServerEvent::Shutdown {
            reason: "admin shutdown request".to_string(),
        });
    }

    // Re-emit any pending approvals for this session's agent. A client may
    // connect (or reconnect) after an approval was raised, so we catch them
    // up immediately rather than leaving them blind until the next turn.
    // Fail-open: storage errors are logged and the connection continues.
    // Re-emit pending approvals scoped to this session only. Previous
    // implementation used list_pending_by_agent which leaked approvals from
    // other sessions sharing the same agent_id.
    let pending = async {
        let pending = state
            .storage
            .list_pending_by_session(session_id)
            .await
            .map_err(|error| crate::error::ApiError::internal(error.to_string()))?;
        crate::question::deadline::pending_questions(&state, pending).await
    }
    .await;
    match pending {
        Ok(pending) => {
            for approval in pending {
                let event = ServerEvent::ApprovalRequired {
                    approval_id: approval.id,
                    owner: approval.owner,
                    agent_id: approval.agent_id.clone(),
                    subject: approval.subject.clone(),
                    offered: approval.offered.clone(),
                    tool_name: approval.tool_name.clone(),
                    tool_arguments: approval.tool_arguments.clone(),
                    prompt: approval.prompt.clone(),
                    context: approval.context.clone(),
                    timeout_at: approval.timeout_at.map(|at| at.to_rfc3339()),
                    timeout_policy: approval.timeout_policy.to_string(),
                };
                // Ignore send errors: if the forward task has already
                // exited there is no client to receive the event.
                let _ = tx.send(event);
            }
        }
        Err(e) => {
            tracing::warn!(
                %session_id,
                error = %e,
                "failed to list pending approvals for re-emission on connect"
            );
        }
    }

    // The gateway says the socket still carries frames at every interval,
    // and takes a view it has not heard from for its silence limit as gone.
    // The limit runs from the frame last heard and not to the next
    // heartbeat after it: a view counts its own, longer limit from a frame
    // it answered at once, and must find the conversation free at its end.
    let liveness = state.view_liveness;
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + liveness.heartbeat_interval,
        liveness.heartbeat_interval,
    );
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let fallen_silent =
        tokio::time::sleep_until(tokio::time::Instant::now() + liveness.gateway_silence_limit());
    tokio::pin!(fallen_silent);

    // Main receive loop: read client messages and dispatch.
    let peer_closed = loop {
        tokio::select! {
            // If the forwarding task exits early (client disconnected), stop reading.
            _ = &mut forward_task => break false,

            _ = &mut fallen_silent => {
                tracing::info!(%session_id, "view fell silent; releasing its conversation");
                break false;
            }

            _ = heartbeat.tick() => {
                let _ = tx.send(ServerEvent::Heartbeat);
            }

            msg = ws_stream.next() => {
                // Any frame is the view being heard from.
                if matches!(msg, Some(Ok(_))) {
                    fallen_silent
                        .as_mut()
                        .reset(tokio::time::Instant::now() + liveness.gateway_silence_limit());
                }
                match msg {
                    None => break false,
                    Some(Err(e)) => {
                        tracing::warn!(%session_id, error = %e, "WebSocket receive error");
                        break false;
                    }
                    Some(Ok(Message::Close(_))) => break true,
                    // The view's answer to a heartbeat is no act of the
                    // person's: it leaves the idle timer and their presence
                    // as they were.
                    Some(Ok(Message::Text(text))) if is_heartbeat(text.as_str()) => {}
                    Some(Ok(Message::Text(text))) => {
                        // Only actual messages reset the idle timer —
                        // an open but silent connection does not count.
                        state.activity_tracker.record_activity();
                        crate::presence::record_client_seen(&state, session_id).await;
                        dispatch_client_message(
                            text.as_str(),
                            &state,
                            session_id,
                            tx.clone(),
                            Arc::clone(&subscription),
                        )
                        .await;
                    }
                    Some(Ok(_)) => {
                        // Ignore binary, ping, and pong frames.
                    }
                }
            }
        }
    };

    stop_forwarding.cancel();
    crate::presence::record_client_disconnected(&state, session_id).await;
    state.active_connections.lock().await.remove(&session_id);

    if peer_closed
        && let Ok(sink) = forward_task.await
        && let Ok(mut socket) = sink.reunite(ws_stream)
    {
        // Reading Close queues tungstenite's reply. Flush it without trying
        // to send a second close frame on the already-closing socket.
        let _ = socket.flush().await;
    }
}

fn is_heartbeat(frame: &str) -> bool {
    matches!(
        serde_json::from_str::<ClientEvent>(frame),
        Ok(ClientEvent::Heartbeat)
    )
}

/// Forward the connection's ordered session stream and unrelated broadcasts,
/// each frame masked against the registered secret values as every answer is
/// ([`crate::answer_masking`]).
async fn forward_events<S>(
    mut ws_sink: S,
    session_id: Uuid,
    mut rx: mpsc::UnboundedReceiver<ServerEvent>,
    mut bcast_rx: broadcast::Receiver<ServerEvent>,
    subscription: Arc<Mutex<SubscriptionState>>,
    store: Arc<dyn SecretStore>,
) where
    S: futures::Sink<Message> + Unpin,
{
    let mut streamed = swage_core::secret_masking::StreamMasking::default();
    loop {
        tokio::select! {
            // Per-turn events (Token, ToolStart, ToolEnd, TurnComplete, etc.)
            event = rx.recv() => {
                match event {
                    None => break, // All senders dropped — turn and connection done.
                    Some(mut event) => {
                        if !subscription.lock().await.prepare_for_delivery(&mut event) {
                            continue;
                        }
                        let is_shutdown = matches!(event, ServerEvent::Shutdown { .. });
                        let mut disconnected = false;
                        for event in held_back_stream(&mut streamed, event, &store.registered_secret_values()) {
                            match server_event_text(store.as_ref(), event).await {
                                Ok(json) => {
                                    if ws_sink.send(Message::Text(json.into())).await.is_err() {
                                        disconnected = true;
                                        break;
                                    }
                                }
                                Err(e) => {
                                    tracing::error!(error = %e, "failed to serialise server event");
                                }
                            }
                        }
                        // A client that disconnected stops the forwarding.
                        if disconnected || is_shutdown {
                            break;
                        }
                    }
                }
            }

            // Server-wide broadcast events are filtered here rather than
            // through per-connection subscriptions.
            result = bcast_rx.recv() => {
                match result {
                    Ok(event) => {
                        if !broadcast_event_matches_session(session_id, &event) {
                            continue;
                        }
                        let is_shutdown = matches!(event, ServerEvent::Shutdown { .. });
                        match server_event_text(store.as_ref(), event).await {
                            Ok(json) => {
                                // Attempt the send; ignore the result for broadcast events.
                                let _ = ws_sink.send(Message::Text(json.into())).await;
                                if is_shutdown {
                                    // Server is going down — close after delivering the event.
                                    break;
                                }
                            }
                            Err(e) => {
                                tracing::error!(error = %e, "failed to serialise broadcast event");
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        // The broadcast buffer overflowed; skip the missed events.
                        tracing::warn!(n, "broadcast receiver lagged, {n} event(s) dropped");
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        // Broadcast sender dropped (server shutdown) — close cleanly.
                        break;
                    }
                }
            }
        }
    }

    // Send a close frame when the forwarding loop exits for any reason.
    let _ = ws_sink.send(Message::Close(None)).await;
}

/// The events to send for one event of the session's stream. Streamed text
/// is held back while its end could be the start of a registered value, so a
/// value split across two tokens is masked whole. An event of the turn first
/// releases what is held, so the text it follows reaches the client ahead of
/// it; an answer to the client's own request on the connection, or a frame
/// about the socket itself, interrupts no text, so it goes out at once and
/// leaves the text held. The end of a replay is such a frame: the text it
/// follows may be the start of a value whose rest arrives live.
fn held_back_stream(
    streamed: &mut swage_core::secret_masking::StreamMasking,
    event: ServerEvent,
    secret_values: &swage_core::RegisteredSecretValues,
) -> Vec<ServerEvent> {
    let values = secret_values.current();
    match event {
        ServerEvent::Attached { .. }
        | ServerEvent::TurnReplayStarted { .. }
        | ServerEvent::TurnReplayEnded { .. }
        | ServerEvent::Heartbeat
        | ServerEvent::Subscribed { .. }
        | ServerEvent::SkillActivated { .. }
        | ServerEvent::SkillAlreadyActive { .. }
        | ServerEvent::SkillDeactivated { .. }
        | ServerEvent::ApprovalDecisionError { .. } => vec![event],
        ServerEvent::Token { content } => {
            let content = streamed.push(&content, &values);
            if content.is_empty() {
                Vec::new()
            } else {
                vec![ServerEvent::Token { content }]
            }
        }
        event => {
            let content = streamed.finish(&values);
            if content.is_empty() {
                vec![event]
            } else {
                vec![ServerEvent::Token { content }, event]
            }
        }
    }
}

pub(super) fn broadcast_event_matches_session(session_id: Uuid, event: &ServerEvent) -> bool {
    match event {
        // A recorded message is for the conversation it joined and no other.
        ServerEvent::MessageAppended {
            session_id: target, ..
        }
        | ServerEvent::MessageQueued {
            session_id: target, ..
        }
        | ServerEvent::QueuedMessageSent {
            session_id: target, ..
        }
        | ServerEvent::RequestRecorded {
            session_id: target, ..
        }
        | ServerEvent::MessagesRemoved {
            session_id: target, ..
        }
        | ServerEvent::QueueDrained {
            session_id: target, ..
        }
        | ServerEvent::QueueRestored {
            session_id: target, ..
        } => *target == session_id,
        ServerEvent::Shutdown { .. }
        | ServerEvent::SurfaceUpdated { .. }
        | ServerEvent::WorkflowRunStarted { .. }
        | ServerEvent::WorkflowEntryStarted { .. }
        | ServerEvent::WorkflowEntryCompleted { .. }
        | ServerEvent::WorkflowRunCompleted { .. } => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread_selection::resolve_thread_for_session;
    use crate::turn::TurnInput;
    use swage_core::{FinishReason, StreamChunk};

    /// An in-memory store masking `values`, as the socket's forwarder reads it.
    fn store_masking(values: &[&str]) -> Arc<dyn SecretStore> {
        let store = swage_storage::SqliteStorage::in_memory().unwrap();
        store
            .registered_secret_values()
            .replace(values.iter().map(|value| value.to_string()).collect());
        Arc::new(store)
    }

    /// What the socket carries is masked as the record is: a tool's result
    /// holding a registered value reaches the client with the value masked,
    /// under a field named like a key as anywhere else, while the event's own
    /// call id is left as it is.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_registered_value_never_reaches_the_socket() {
        let secret = r#"sock-"registered"-value"#;
        let (sender, receiver) = mpsc::unbounded_channel();
        let (_broadcast_sender, broadcast) = broadcast::channel(4);
        let (sink, mut output) = futures::channel::mpsc::unbounded::<Message>();
        let forwarding = tokio::spawn(forward_events(
            sink,
            Uuid::new_v4(),
            receiver,
            broadcast,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            store_masking(&[secret]),
        ));
        sender
            .send(ServerEvent::ToolEnd {
                admitted_as: None,
                execution: None,
                call_id: "call-1".into(),
                tool: "shell".into(),
                result: serde_json::json!({
                    "output": format!("key {secret} end"),
                    "secret_id": secret,
                }),
                status: "success".into(),
                duration_ms: 1,
                truncated: false,
                total_bytes: None,
                parent_call_id: None,
            })
            .unwrap();
        sender
            .send(ServerEvent::Shutdown {
                reason: "test finished".into(),
            })
            .unwrap();
        forwarding.await.unwrap();

        let Some(Message::Text(frame)) = output.next().await else {
            panic!("expected the tool's result");
        };
        let event: serde_json::Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(event["result"]["output"], "key [REDACTED_SECRET] end");
        assert_eq!(event["result"]["secret_id"], "[REDACTED_SECRET]");
        assert_eq!(event["call_id"], "call-1");
    }

    /// A registered value a provider streams in two pieces reaches the
    /// client masked whole, and the text after it is not lost.
    #[tokio::test]
    async fn a_value_split_across_tokens_never_reaches_the_socket() {
        let (sender, receiver) = mpsc::unbounded_channel();
        let (_broadcast_sender, broadcast) = broadcast::channel(4);
        let (sink, output) = futures::channel::mpsc::unbounded::<Message>();
        let forwarding = tokio::spawn(forward_events(
            sink,
            Uuid::new_v4(),
            receiver,
            broadcast,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            store_masking(&["verifier-canary-7F29"]),
        ));
        for content in ["the key is verifier-canary-", "7F29 and verif"] {
            sender
                .send(ServerEvent::Token {
                    content: content.into(),
                })
                .unwrap();
        }
        sender
            .send(ServerEvent::Shutdown {
                reason: "test finished".into(),
            })
            .unwrap();
        forwarding.await.unwrap();

        let frames: Vec<serde_json::Value> = output
            .filter_map(|message| async move {
                match message {
                    Message::Text(text) => Some(serde_json::from_str(&text).unwrap()),
                    _ => None,
                }
            })
            .collect()
            .await;
        let streamed: String = frames
            .iter()
            .filter(|event| event["type"] == "token")
            .map(|event| event["content"].as_str().unwrap())
            .collect();
        assert_eq!(streamed, "the key is [REDACTED_SECRET] and verif");
        assert!(
            frames
                .iter()
                .all(|event| !event.to_string().contains("7F29"))
        );
    }

    /// A subscription acknowledged between the two pieces of a registered
    /// value interrupts nothing: the value still reaches the client masked
    /// whole, and the acknowledgement is delivered.
    #[tokio::test]
    async fn an_acknowledgement_between_tokens_does_not_split_a_masked_value() {
        let (sender, receiver) = mpsc::unbounded_channel();
        let (_broadcast_sender, broadcast) = broadcast::channel(4);
        let (sink, output) = futures::channel::mpsc::unbounded::<Message>();
        let forwarding = tokio::spawn(forward_events(
            sink,
            Uuid::new_v4(),
            receiver,
            broadcast,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            store_masking(&["verifier-canary-7F29"]),
        ));
        let token = |content: &str| ServerEvent::Token {
            content: content.into(),
        };
        sender.send(token("the key is verifier-canary-")).unwrap();
        sender
            .send(ServerEvent::Subscribed {
                channels: vec!["context".into()],
            })
            .unwrap();
        sender.send(token("7F29 and more")).unwrap();
        sender
            .send(ServerEvent::Shutdown {
                reason: "test finished".into(),
            })
            .unwrap();
        forwarding.await.unwrap();

        let frames: Vec<serde_json::Value> = output
            .filter_map(|message| async move {
                match message {
                    Message::Text(text) => Some(serde_json::from_str(&text).unwrap()),
                    _ => None,
                }
            })
            .collect()
            .await;
        let streamed: String = frames
            .iter()
            .filter(|event| event["type"] == "token")
            .map(|event| event["content"].as_str().unwrap())
            .collect();
        assert_eq!(streamed, "the key is [REDACTED_SECRET] and more");
        assert!(frames.iter().any(|event| event["type"] == "subscribed"));
        assert!(
            frames
                .iter()
                .all(|event| !event.to_string().contains("verifier-canary"))
        );
    }

    /// A view attached while a registered value is half written is sent
    /// its first piece at the end of the replay and the rest live. The
    /// frame that ends the replay, and a heartbeat after it, release
    /// nothing: the value reaches the view masked whole.
    #[tokio::test]
    async fn the_end_of_a_replay_does_not_split_a_masked_value() {
        let (sender, receiver) = mpsc::unbounded_channel();
        let (_broadcast_sender, broadcast) = broadcast::channel(4);
        let (sink, output) = futures::channel::mpsc::unbounded::<Message>();
        let forwarding = tokio::spawn(forward_events(
            sink,
            Uuid::new_v4(),
            receiver,
            broadcast,
            Arc::new(Mutex::new(SubscriptionState::new(false))),
            store_masking(&["verifier-canary-7F29"]),
        ));
        let turn_id = Uuid::new_v4();
        let token = |content: &str| ServerEvent::Token {
            content: content.into(),
        };
        for event in [
            ServerEvent::TurnReplayStarted { turn_id },
            token("the key is verifier-canary-"),
            ServerEvent::TurnReplayEnded { turn_id },
            ServerEvent::Heartbeat,
            token("7F29 and more"),
            ServerEvent::Shutdown {
                reason: "test finished".into(),
            },
        ] {
            sender.send(event).unwrap();
        }
        forwarding.await.unwrap();

        let frames: Vec<serde_json::Value> = output
            .filter_map(|message| async move {
                match message {
                    Message::Text(text) => Some(serde_json::from_str(&text).unwrap()),
                    _ => None,
                }
            })
            .collect()
            .await;
        let streamed: String = frames
            .iter()
            .filter(|event| event["type"] == "token")
            .map(|event| event["content"].as_str().unwrap())
            .collect();
        assert_eq!(streamed, "the key is [REDACTED_SECRET] and more");
        assert!(
            frames
                .iter()
                .any(|event| event["type"] == "turn_replay_ended")
        );
        assert!(frames.iter().any(|event| event["type"] == "heartbeat"));
        assert!(
            frames
                .iter()
                .all(|event| !event.to_string().contains("verifier-canary"))
        );
    }

    #[tokio::test]
    async fn ready_queue_and_turn_events_reach_the_socket_in_emission_order() {
        // Repeat with both inputs ready: an unbiased merge must not get lucky.
        for _ in 0..64 {
            let root = tempfile::tempdir().unwrap();
            let (state, session_id) = crate::test_support::make_state_with_storage_and_root(
                vec![
                    StreamChunk::Delta {
                        content: "next reply".into(),
                    },
                    StreamChunk::Done {
                        finish_reason: Some(FinishReason::Stop),
                    },
                ],
                Arc::new(crate::test_support::MockStorage::new()),
                Some(root.path().to_path_buf()),
            )
            .await;
            let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
                .await
                .unwrap();
            let broadcast = state.broadcast.subscribe();
            let (sender, receiver) = mpsc::unbounded_channel();
            state.listen_to_session(session_id, sender.clone()).await;
            sender
                .send(ServerEvent::TurnComplete {
                    incomplete_reason: None,
                    turn_id: Uuid::new_v4(),
                    input_tokens: None,
                    output_tokens: None,
                    cost_microcents: None,
                    structured_output: None,
                })
                .unwrap();
            state.occupy_session(session_id, Default::default()).await;
            crate::turn_queue::queue_input(
                &state,
                session_id,
                thread.id,
                TurnInput::text("next"),
                None,
            )
            .await
            .unwrap();
            state.vacate_session(session_id).await;
            crate::turn_queue::drain_queue(&state, session_id)
                .await
                .unwrap();
            let (sink, mut output) = futures::channel::mpsc::unbounded::<Message>();
            let forwarding = tokio::spawn(forward_events(
                sink,
                session_id,
                receiver,
                broadcast,
                Arc::new(Mutex::new(SubscriptionState::new(false))),
                Arc::clone(&state.storage) as Arc<dyn SecretStore>,
            ));
            let mut events = Vec::new();
            for _ in 0..6 {
                let message =
                    tokio::time::timeout(std::time::Duration::from_secs(10), output.next())
                        .await
                        .unwrap()
                        .unwrap();
                let Message::Text(text) = message else {
                    panic!("expected a server event");
                };
                events.push(serde_json::from_str::<serde_json::Value>(&text).unwrap());
            }
            // Stop only after observing the full sequence; shutdown must not hide a
            // broadcast the old two-input forwarder delivered late.
            sender
                .send(ServerEvent::Shutdown {
                    reason: "test finished".into(),
                })
                .unwrap();
            forwarding.await.unwrap();
            let kinds: Vec<_> = events
                .iter()
                .map(|event| event["type"].as_str().unwrap())
                .collect();
            assert_eq!(
                kinds,
                vec![
                    "turn_complete",
                    "message_queued",
                    "queued_message_sent",
                    "queue_drained",
                    "token",
                    "turn_complete"
                ],
                "the socket must preserve the producer's session event order"
            );
        }
    }
}
