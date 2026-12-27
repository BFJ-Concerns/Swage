use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket};
use axum::{
    extract::{Path, Query, State, WebSocketUpgrade},
    response::{IntoResponse, Response},
};
use futures::{SinkExt, StreamExt};
use tokio::sync::{broadcast, mpsc};
use uuid::Uuid;

use swage_protocol::client::websocket::{ClientEvent, ConversationSocketQuery};
use swage_storage::store::SecretStore;

use crate::answer_masking::server_event_text;
use crate::{
    error::ApiError,
    state::{AppState, ViewFrame},
    subscription::SubscriptionState,
};

use super::arrivals::Arrival;
use super::hold::HeldConversation;
use super::{ServerEvent, dispatch_client_message_on_view, error_codes};

// ---------------------------------------------------------------------------
// Route handler
// ---------------------------------------------------------------------------

/// Validate preconditions for a WebSocket upgrade.
///
/// Returns `None` if the upgrade can proceed, or `Some(error)` if it
/// should be rejected. Extracted so the precondition logic can be tested
/// independently of the WebSocket upgrade machinery. Whether another view
/// holds the conversation is no precondition: it is settled on the upgraded
/// socket ([`hold_conversation`]), where the answer can be waited for and
/// a browser can read it.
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

    None
}

/// Axum route handler for `GET /api/conversations/:id/ws`.
///
/// Missing conversations fail the upgrade. The upgraded socket is given the
/// conversation, or told that another view holds it and closed. The query
/// names the channels in force from the socket's first frame, and the view.
pub async fn ws_handler(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
    Query(query): Query<ConversationSocketQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Some(rejection) = check_upgrade_preconditions(&state, session_id).await {
        return rejection.into_response();
    }

    ws.on_upgrade(move |socket| async move {
        let Some((socket, held, asked)) =
            hold_conversation(&state, socket, session_id, query.view).await
        else {
            return;
        };
        crate::presence::record_client_connected(&state, session_id).await;
        handle_connection(
            socket,
            state,
            session_id,
            query.channel_names(),
            held,
            asked,
        )
        .await;
    })
}

/// Give `socket` the conversation, or refuse it where another view is
/// holding the conversation now.
///
/// A hold alone does not say that its view is there: a connection can die
/// without closing, and its hold stands until the gateway has heard nothing
/// on it for the silence limit. So the holder is asked, and the socket
/// waits for one of two things. A frame from the holder says it is there,
/// and the socket is refused. The holder letting go, by closing or by
/// falling silent, frees the conversation, and the socket takes it. The
/// socket is not read meanwhile, so a frame its view sent early is acted on
/// once it is admitted.
async fn hold_conversation(
    state: &AppState,
    mut socket: WebSocket,
    session_id: Uuid,
    view: Option<Uuid>,
) -> Option<(WebSocket, HeldConversation, mpsc::UnboundedReceiver<()>)> {
    loop {
        let holder = match state.view_holds.take(session_id, view) {
            Ok((held, asked)) => return Some((socket, held, asked)),
            Err(holder) => holder,
        };
        if holder.is_there().await {
            // Browsers hide HTTP upgrade refusals, so the reason is sent
            // on the upgraded socket.
            let event = ServerEvent::Error {
                code: error_codes::ALREADY_CONNECTED.to_string(),
                message: format!("conversation {session_id} already has an active connection"),
            };
            if let Ok(frame) = serde_json::to_string(&event) {
                let _ = socket.send(Message::Text(frame.into())).await;
            }
            let _ = socket.send(Message::Close(None)).await;
            return None;
        }
    }
}

/// Handle an established WebSocket connection for a conversation.
///
/// Splits the socket into a sender and receiver. Incoming client events are
/// dispatched to turn processing; outgoing server events are forwarded from a
/// channel to the WebSocket.
///
/// If the client disconnects while a turn is active, the turn continues in the
/// background and writes its result to storage. `channels` are the channel
/// names the upgrade's query gave. `held` is the view's hold on the
/// conversation, let go when the connection ends, and `asked` yields for
/// each heartbeat the socket is to send.
async fn handle_connection(
    socket: WebSocket,
    state: AppState,
    session_id: Uuid,
    channels: Vec<String>,
    held: HeldConversation,
    heartbeat_rx: mpsc::UnboundedReceiver<()>,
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

    // Subscribe to the server-wide broadcast channel before spawning the
    // forwarding task so no broadcast events (e.g. Shutdown) are missed.
    let bcast_rx = state.broadcast.subscribe();
    // Channel that turn processing and subscription changes use in FIFO order.
    let (tx, rx) = mpsc::unbounded_channel::<ViewFrame>();
    // Heartbeats reach the forwarding task on `heartbeat_rx`, a channel of
    // their own, so a replay backlog never delays one past the gateway's
    // silence limit.
    // Everything the session's turns send reaches this connection through
    // the same channel, lossless and in order, after the frame that says the
    // view holds the conversation and the running turn so far.
    state
        .attach_view_channel(session_id, tx.clone(), channels)
        .await;

    // Spawn a forwarding task: sends the opening `attached` frame first, then
    // reads heartbeats (prioritised), the per-turn mpsc channel, and the
    // server-wide broadcast channel, writing each event to the WebSocket.
    let stop_forwarding = tokio_util::sync::CancellationToken::new();
    let stopped = stop_forwarding.clone();
    let store = Arc::clone(&state.storage) as Arc<dyn SecretStore>;
    let mut forward_task = tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = stopped.cancelled() => {}
            _ = forward_events(&mut ws_sink, session_id, rx, heartbeat_rx, bcast_rx, subscription, store) => {}
        }
        ws_sink
    });

    if state.shutdown_signal.is_cancelled() {
        let _ = tx.send(ViewFrame::event(ServerEvent::Shutdown {
            reason: "admin shutdown request".to_string(),
        }));
    }

    // Re-emit any pending approvals for this session asynchronously so storage
    // latency never delays the liveness loop.
    {
        let state = state.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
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
                        let _ = tx.send(ViewFrame::event(event));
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
        });
    }

    // Dispatch incoming client frames sequentially in a dedicated task so a
    // slow request (e.g. model selection or skill activation) never stalls
    // heartbeat sending or silence detection, and disconnecting does not cancel
    // a dispatch already in flight. A message is listed as arriving from the
    // moment it is read, so that the conversation's record never leaves it
    // out unsaid, whatever becomes of the socket.
    let (dispatch_tx, mut dispatch_rx) = mpsc::unbounded_channel::<(String, Option<Arrival>)>();
    {
        let state = state.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            while let Some((text, _arrival)) = dispatch_rx.recv().await {
                crate::presence::record_client_seen(&state, session_id).await;
                dispatch_client_message_on_view(text.as_str(), &state, session_id, tx.clone())
                    .await;
            }
        });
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

    // Main receive loop: read client messages and drive liveness independently
    // of request dispatch.
    let peer_closed = loop {
        tokio::select! {
            // If the forwarding task exits early (client disconnected), stop reading.
            _ = &mut forward_task => break false,

            _ = &mut fallen_silent => {
                tracing::info!(%session_id, "view fell silent; releasing its conversation");
                break false;
            }

            _ = heartbeat.tick() => held.ask(),

            msg = ws_stream.next() => {
                // Any frame is the view being heard from, but the one that
                // says it is going: that one is no sign that it is there.
                if matches!(msg, Some(Ok(_))) {
                    fallen_silent
                        .as_mut()
                        .reset(tokio::time::Instant::now() + liveness.gateway_silence_limit());
                }
                if !matches!(msg, None | Some(Err(_)) | Some(Ok(Message::Close(_)))) {
                    held.heard();
                }
                match msg {
                    None => break false,
                    Some(Err(e)) => {
                        tracing::warn!(%session_id, error = %e, "WebSocket receive error");
                        break false;
                    }
                    Some(Ok(Message::Close(_))) => break true,
                    Some(Ok(Message::Text(text))) => {
                        let arrival = match serde_json::from_str::<ClientEvent>(text.as_str()) {
                            // The view's answer to a heartbeat is no act of
                            // the person's: it leaves the idle timer and
                            // their presence as they were.
                            Ok(ClientEvent::Heartbeat) => continue,
                            Ok(ClientEvent::SendMessage {
                                client_id: Some(client_id),
                                ..
                            }) => Some(state.arrivals.take_in(session_id, client_id)),
                            _ => None,
                        };
                        // Only actual messages reset the idle timer —
                        // an open but silent connection does not count.
                        state.activity_tracker.record_activity();
                        let _ = dispatch_tx.send((text.to_string(), arrival));
                    }
                    Some(Ok(_)) => {
                        // Ignore binary, ping, and pong frames.
                    }
                }
            }
        }
    };

    drop(dispatch_tx);
    stop_forwarding.cancel();
    crate::presence::record_client_disconnected(&state, session_id).await;
    drop(held);

    if peer_closed
        && let Ok(sink) = forward_task.await
        && let Ok(mut socket) = sink.reunite(ws_stream)
    {
        // Reading Close queues tungstenite's reply. Flush it without trying
        // to send a second close frame on the already-closing socket.
        let _ = socket.flush().await;
    }
}

/// Forward the connection's ordered session stream and unrelated broadcasts,
/// each frame masked against the registered secret values as every answer is,
/// including words already masked across pieces by LiveTurn
/// ([`crate::answer_masking::mask_server_event`]).
///
/// The first item from `rx` (the opening `attached` frame on a live socket) is
/// always delivered before `bcast_rx` is polled, and heartbeats on
/// `heartbeat_rx` are prioritised ahead of queued replay frames.
async fn forward_events<S>(
    mut ws_sink: S,
    session_id: Uuid,
    mut rx: mpsc::UnboundedReceiver<ViewFrame>,
    mut heartbeat_rx: mpsc::UnboundedReceiver<()>,
    mut bcast_rx: broadcast::Receiver<ServerEvent>,
    mut subscription: SubscriptionState,
    store: Arc<dyn SecretStore>,
) where
    S: futures::Sink<Message> + Unpin,
{
    // Deliver the opening frame (`attached`) before polling broadcasts so a
    // ready broadcast can never precede `attached` on the wire.
    match rx.recv().await {
        None => {
            let _ = ws_sink.send(Message::Close(None)).await;
            return;
        }
        Some(item) => {
            if deliver_view_frame(&mut ws_sink, item, &mut subscription, store.as_ref()).await {
                let _ = ws_sink.send(Message::Close(None)).await;
                return;
            }
        }
    }

    loop {
        tokio::select! {
            biased;

            // Heartbeats preempt any queued replay backlog so a slow view can
            // still answer on schedule.
            Some(()) = heartbeat_rx.recv() => {
                if let Ok(json) = server_event_text(store.as_ref(), ServerEvent::Heartbeat).await
                    && ws_sink.send(Message::Text(json.into())).await.is_err()
                {
                    break;
                }
            }

            // Per-turn events and ordered subscription changes.
            item = rx.recv() => {
                match item {
                    None => break, // All senders dropped — turn and connection done.
                    Some(item) => {
                        if deliver_view_frame(
                            &mut ws_sink,
                            item,
                            &mut subscription,
                            store.as_ref(),
                        )
                        .await
                        {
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

/// Apply one [`ViewFrame`] to `ws_sink`. Returns `true` when forwarding should
/// stop (the client disconnected or the frame was `Shutdown`).
async fn deliver_view_frame<S>(
    ws_sink: &mut S,
    item: ViewFrame,
    subscription: &mut SubscriptionState,
    store: &dyn SecretStore,
) -> bool
where
    S: futures::Sink<Message> + Unpin,
{
    let event = match item {
        ViewFrame::Subscribe(channels) => {
            let channels = subscription.subscribe(&channels);
            ServerEvent::Subscribed { channels }
        }
        ViewFrame::Unsubscribe(channels) => {
            subscription.unsubscribe(&channels);
            return false;
        }
        ViewFrame::Event(event) => {
            let mut event = *event;
            if !subscription.prepare_for_delivery(&mut event) {
                return false;
            }
            event
        }
    };
    let is_shutdown = matches!(event, ServerEvent::Shutdown { .. });
    let disconnected = match server_event_text(store, event).await {
        Ok(json) => ws_sink.send(Message::Text(json.into())).await.is_err(),
        Err(e) => {
            tracing::error!(error = %e, "failed to serialise server event");
            false
        }
    };
    disconnected || is_shutdown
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
    fn store_masking(values: &[&str]) -> Arc<swage_storage::SqliteStorage> {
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
        let (_hb_tx, hb_rx) = mpsc::unbounded_channel();
        let (_broadcast_sender, broadcast) = broadcast::channel(4);
        let (sink, mut output) = futures::channel::mpsc::unbounded::<Message>();
        let forwarding = tokio::spawn(forward_events(
            sink,
            Uuid::new_v4(),
            receiver,
            hb_rx,
            broadcast,
            SubscriptionState::new(true),
            store_masking(&[secret]),
        ));
        sender
            .send(ViewFrame::event(ServerEvent::ToolEnd {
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
            }))
            .unwrap();
        sender
            .send(ViewFrame::event(ServerEvent::Shutdown {
                reason: "test finished".into(),
            }))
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

    #[tokio::test]
    async fn tool_previews_and_replies_mask_mixed_encodings_before_delivery() {
        use swage_agent::AgentEvent;
        let store = store_masking(&["pass/word", "café bleu"]);
        let (events, mut shown) = mpsc::unbounded_channel();
        let mut live = crate::turn::LiveTurn::new(events, store, "model");
        let turn = Uuid::new_v4();
        for (i, ch) in r#"{"key":"pass%5Cu002Fword","note":"caf\u00e9\\ bleu"}"#
            .chars()
            .enumerate()
        {
            assert!(
                live.show(
                    turn,
                    AgentEvent::ToolPreparing {
                        index: 0,
                        name: (i == 0).then(|| "shell".into()),
                        arguments: ch.to_string()
                    }
                )
                .is_none()
            );
            assert!(
                live.show(
                    turn,
                    AgentEvent::Token {
                        content: ch.to_string()
                    }
                )
                .is_none()
            );
        }
        let mut preview = String::new();
        let mut reply = String::new();
        while let Ok(event) = shown.try_recv() {
            match event {
                ServerEvent::ToolArguments { content, .. } => preview += &content,
                ServerEvent::Token { content } => reply += &content,
                ServerEvent::ToolPreparing { .. } => {}
                _ => panic!("unexpected event {event:?}"),
            }
        }
        for text in [preview, reply] {
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&text).unwrap(),
                serde_json::json!({"key":"[REDACTED_SECRET]","note":"[REDACTED_SECRET]"})
            );
        }
    }

    #[tokio::test]
    async fn the_page_keeps_text_beside_encoded_values() {
        use swage_agent::AgentEvent;
        let store = store_masking(&["pass/word"]);
        let (events, mut shown) = mpsc::unbounded_channel();
        let mut live = crate::turn::LiveTurn::new(events, store, "model");
        let turn = Uuid::new_v4();
        let content = "Public start pass%5Cu002Fword Public end.";
        for event in [
            AgentEvent::Token {
                content: content.into(),
            },
            AgentEvent::Reasoning {
                content: content.into(),
            },
            AgentEvent::ToolPreparing {
                index: 0,
                name: Some("shell".into()),
                arguments: content.into(),
            },
        ] {
            assert!(live.show(turn, event).is_none());
        }
        let mut streams = [String::new(), String::new(), String::new()];
        while let Ok(event) = shown.try_recv() {
            match event {
                ServerEvent::Token { content } => streams[0] += &content,
                ServerEvent::Reasoning { content } => streams[1] += &content,
                ServerEvent::ToolArguments { content, .. } => streams[2] += &content,
                ServerEvent::ToolPreparing { .. } => {}
                _ => panic!("unexpected event {event:?}"),
            }
        }
        for text in streams {
            assert_eq!(text, "Public start [REDACTED_SECRET] Public end.");
        }
    }

    #[tokio::test]
    async fn the_page_shows_long_json_as_it_is_written() {
        use std::fmt::Write;
        use swage_agent::AgentEvent;

        let store = store_masking(&["stored-key-1234", "Autumn's pears"]);
        let (events, mut shown) = mpsc::unbounded_channel();
        let mut live = crate::turn::LiveTurn::new(events, store, "model");
        let turn = Uuid::new_v4();
        let mut document = String::from("{\n");
        for row in 0..200 {
            writeln!(
                document,
                r#"  "row{row}": "50% + sales %20 and stored-key-public","#
            )
            .unwrap();
        }
        document.push_str(r#"  "last": "done"}"#);
        let mut reply = String::new();
        let mut reasoning = String::new();
        let mut received = 0;
        for bytes in document.as_bytes().chunks(4) {
            let piece = std::str::from_utf8(bytes).unwrap();
            received += piece.len();
            for event in [
                AgentEvent::Token {
                    content: piece.into(),
                },
                AgentEvent::Reasoning {
                    content: piece.into(),
                },
            ] {
                assert!(live.show(turn, event).is_none());
            }
            while let Ok(event) = shown.try_recv() {
                match event {
                    ServerEvent::Reasoning { content } => reasoning += &content,
                    ServerEvent::Token { content } => reply += &content,
                    _ => panic!("unexpected event {event:?}"),
                }
            }
            for text in [&reply, &reasoning] {
                assert!(received - text.len() <= 16, "stalled at {received}");
            }
        }
        assert_eq!(reply, document);
        assert_eq!(reasoning, document);
    }

    /// Reasoning and reply fragments reach the view as soon as they
    /// are safe, with matches held across the two independent streams.
    #[tokio::test]
    async fn the_socket_forwards_each_safe_piece_as_it_arrives() {
        use swage_agent::AgentEvent;
        let store = store_masking(&["verifier-canary-7F29"]);
        let (events, mut shown) = mpsc::unbounded_channel();
        let mut live = crate::turn::LiveTurn::new(events, store.clone(), "model");
        let turn_id = Uuid::new_v4();
        let (sender, receiver) = mpsc::unbounded_channel();
        let (_hb_tx, hb_rx) = mpsc::unbounded_channel();
        let (_broadcast_sender, broadcast) = broadcast::channel(4);
        let (sink, mut output) = futures::channel::mpsc::unbounded::<Message>();
        let forwarding = tokio::spawn(forward_events(
            sink,
            Uuid::new_v4(),
            receiver,
            hb_rx,
            broadcast,
            SubscriptionState::new(false),
            store,
        ));
        let words = [
            (
                AgentEvent::Reasoning {
                    content: "Look for verifier-".into(),
                },
                "reasoning",
                "Look for ",
            ),
            (
                AgentEvent::Token {
                    content: "[the key is verifier-canary-".into(),
                },
                "token",
                "[the key is ",
            ),
            (
                AgentEvent::Reasoning {
                    content: "canary-7F29.".into(),
                },
                "reasoning",
                "[REDACTED_SECRET].",
            ),
            (
                AgentEvent::Token {
                    content: "7F29, or verifier-canary-7F29".into(),
                },
                "token",
                "[REDACTED_SECRET], or [REDACTED_SECRET]",
            ),
        ];
        for (piece, kind, content) in words {
            assert!(live.show(turn_id, piece).is_none());
            let event = shown.try_recv().unwrap();
            let expected = serde_json::json!({"type":kind,"content":content});
            sender.send(ViewFrame::event(event)).unwrap();
            // Each piece arrives before the next is written.
            let Some(Message::Text(frame)) = output.next().await else {
                panic!("expected the piece");
            };
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&frame).unwrap(),
                expected
            );
        }
        drop(sender);
        forwarding.await.unwrap();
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
            let (frame_tx, frame_rx) = mpsc::unbounded_channel();
            let (_hb_tx, hb_rx) = mpsc::unbounded_channel();
            tokio::spawn(async move {
                let mut receiver = receiver;
                while let Some(event) = receiver.recv().await {
                    if frame_tx.send(ViewFrame::event(event)).is_err() {
                        break;
                    }
                }
            });
            let forwarding = tokio::spawn(forward_events(
                sink,
                session_id,
                frame_rx,
                hb_rx,
                broadcast,
                SubscriptionState::new(false),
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

    /// A broadcast already waiting when a view attaches can never arrive
    /// ahead of `attached`.
    #[tokio::test]
    async fn attached_is_always_delivered_before_a_ready_broadcast() {
        let session_id = Uuid::new_v4();
        let (sender, receiver) = mpsc::unbounded_channel();
        let (_hb_tx, hb_rx) = mpsc::unbounded_channel();
        let (bcast_tx, broadcast) = broadcast::channel(4);
        let (sink, output) = futures::channel::mpsc::unbounded::<Message>();

        bcast_tx
            .send(ServerEvent::Shutdown {
                reason: "ready before attach".into(),
            })
            .unwrap();
        sender
            .send(ViewFrame::event(ServerEvent::Attached {
                channels: Vec::new(),
                heartbeat_interval_ms: 5_000,
                silence_limit_ms: 15_000,
                running_turn_id: None,
            }))
            .unwrap();

        let forwarding = tokio::spawn(forward_events(
            sink,
            session_id,
            receiver,
            hb_rx,
            broadcast,
            SubscriptionState::new(false),
            store_masking(&[]),
        ));
        forwarding.await.unwrap();

        let types: Vec<String> = output
            .filter_map(|message| async move {
                match message {
                    Message::Text(text) => {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                        Some(v["type"].as_str().unwrap().to_owned())
                    }
                    _ => None,
                }
            })
            .collect()
            .await;
        assert_eq!(types, ["attached", "shutdown"]);
    }

    /// Heartbeats preempt queued replay frames so a slow socket draining a
    /// replay still receives heartbeats on schedule.
    #[tokio::test]
    async fn heartbeat_preempts_queued_replay_backlog() {
        let (sender, receiver) = mpsc::unbounded_channel();
        let (hb_tx, hb_rx) = mpsc::unbounded_channel();
        let (_bcast_tx, broadcast) = broadcast::channel(4);
        let (sink, output) = futures::channel::mpsc::unbounded::<Message>();

        sender
            .send(ViewFrame::event(ServerEvent::Attached {
                channels: Vec::new(),
                heartbeat_interval_ms: 5_000,
                silence_limit_ms: 15_000,
                running_turn_id: None,
            }))
            .unwrap();
        for i in 0..5 {
            sender
                .send(ViewFrame::event(ServerEvent::Token {
                    content: format!("chunk-{i} "),
                }))
                .unwrap();
        }
        sender
            .send(ViewFrame::event(ServerEvent::Shutdown {
                reason: "done".into(),
            }))
            .unwrap();
        hb_tx.send(()).unwrap();

        let forwarding = tokio::spawn(forward_events(
            sink,
            Uuid::new_v4(),
            receiver,
            hb_rx,
            broadcast,
            SubscriptionState::new(false),
            store_masking(&[]),
        ));
        forwarding.await.unwrap();

        let types: Vec<String> = output
            .filter_map(|message| async move {
                match message {
                    Message::Text(text) => {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                        Some(v["type"].as_str().unwrap().to_owned())
                    }
                    _ => None,
                }
            })
            .collect()
            .await;
        assert_eq!(types[0], "attached");
        assert_eq!(types[1], "heartbeat");
    }

    /// A `subscribe` sent while replay frames are queued takes effect at its
    /// `subscribed` acknowledgement and does not leak earlier tool frames.
    #[tokio::test]
    async fn subscribe_takes_effect_at_its_acknowledgement_not_for_queued_frames() {
        let (sender, receiver) = mpsc::unbounded_channel();
        let (_hb_tx, hb_rx) = mpsc::unbounded_channel();
        let (_bcast_tx, broadcast) = broadcast::channel(4);
        let (sink, output) = futures::channel::mpsc::unbounded::<Message>();

        let tool_event = |call_id: &str| {
            ViewFrame::event(ServerEvent::ToolStart {
                call_id: call_id.into(),
                tool: "file_list".into(),
                arguments: serde_json::json!({}),
                parent_call_id: None,
                summary: None,
                began_ms_ago: None,
            })
        };

        sender
            .send(ViewFrame::event(ServerEvent::Attached {
                channels: Vec::new(),
                heartbeat_interval_ms: 5_000,
                silence_limit_ms: 15_000,
                running_turn_id: None,
            }))
            .unwrap();
        sender.send(tool_event("before-sub")).unwrap();
        sender
            .send(ViewFrame::Subscribe(vec!["tools".into()]))
            .unwrap();
        sender.send(tool_event("after-sub")).unwrap();
        sender
            .send(ViewFrame::event(ServerEvent::Shutdown {
                reason: "done".into(),
            }))
            .unwrap();

        let forwarding = tokio::spawn(forward_events(
            sink,
            Uuid::new_v4(),
            receiver,
            hb_rx,
            broadcast,
            SubscriptionState::new(false),
            store_masking(&[]),
        ));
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
        let summary: Vec<String> = frames
            .iter()
            .map(|f| {
                if f["type"] == "tool_start" {
                    format!("tool_start:{}", f["call_id"].as_str().unwrap())
                } else {
                    f["type"].as_str().unwrap().to_owned()
                }
            })
            .collect();
        assert_eq!(
            summary,
            ["attached", "subscribed", "tool_start:after-sub", "shutdown"]
        );
    }
}
