use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket};
use axum::{
    extract::{Path, Query, State, WebSocketUpgrade},
    response::{IntoResponse, Response},
};
use futures::{SinkExt, StreamExt};
use tokio::sync::{broadcast, mpsc};
use uuid::Uuid;

use swage_protocol::client::error::ErrorCode;
use swage_protocol::client::websocket::{ClientEvent, ConversationSocketQuery};
use swage_storage::store::SecretStore;

use crate::answer_masking::server_event_text;
use crate::{
    error::ApiError,
    state::{AppState, ViewFrame},
    subscription::SubscriptionState,
};

use super::{ServerEvent, dispatch_client_message_on_view};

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

    // Subscribe to the server-wide broadcast channel before spawning the
    // forwarding task so no broadcast events (e.g. Shutdown) are missed.
    let bcast_rx = state.broadcast.subscribe();
    // Channel that turn processing and subscription changes use in FIFO order.
    let (tx, rx) = mpsc::unbounded_channel::<ViewFrame>();
    // Priority channel for liveness heartbeats so a replay backlog never delays
    // a heartbeat past the gateway's silence limit.
    let (heartbeat_tx, heartbeat_rx) = mpsc::unbounded_channel::<()>();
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
    // a dispatch already in flight.
    let (dispatch_tx, mut dispatch_rx) = mpsc::unbounded_channel::<String>();
    {
        let state = state.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            while let Some(text) = dispatch_rx.recv().await {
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

            _ = heartbeat.tick() => {
                let _ = heartbeat_tx.send(());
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
                        let _ = dispatch_tx.send(text.to_string());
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
    let mut streamed = ViewText::default();

    // Deliver the opening frame (`attached`) before polling broadcasts so a
    // ready broadcast can never precede `attached` on the wire.
    match rx.recv().await {
        None => {
            let _ = ws_sink.send(Message::Close(None)).await;
            return;
        }
        Some(item) => {
            if deliver_view_frame(
                &mut ws_sink,
                item,
                &mut subscription,
                &mut streamed,
                store.as_ref(),
            )
            .await
            {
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
                            &mut streamed,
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
    streamed: &mut ViewText,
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
    let mut disconnected = false;
    for event in held_back_stream(streamed, event, &store.registered_secret_values()) {
        match server_event_text(store, event).await {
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
    disconnected || is_shutdown
}

/// A held suffix belongs to the passage which produced it. Switching from
/// reasoning to answer text (or back) ends that passage.
#[derive(Default)]
struct ViewText {
    masking: swage_core::secret_masking::StreamMasking,
    reasoning: bool,
}

impl ViewText {
    fn frame(&self, content: String) -> ServerEvent {
        if self.reasoning {
            ServerEvent::Reasoning { content }
        } else {
            ServerEvent::Token { content }
        }
    }

    fn push(&mut self, reasoning: bool, content: &str, values: &[String]) -> Vec<ServerEvent> {
        let mut frames = Vec::new();
        if self.reasoning != reasoning {
            frames.extend(self.finish(values));
            self.reasoning = reasoning;
        }
        let content = self.masking.push(content, values);
        if !content.is_empty() {
            frames.push(self.frame(content));
        }
        frames
    }

    fn finish(&mut self, values: &[String]) -> Option<ServerEvent> {
        let tail = self.masking.finish(values);
        (!tail.is_empty()).then(|| self.frame(tail))
    }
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
    streamed: &mut ViewText,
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
        | ServerEvent::ToolPreparing { .. }
        | ServerEvent::ToolArguments { .. }
        | ServerEvent::ToolPreparationEnded
        | ServerEvent::SkillAlreadyActive { .. }
        | ServerEvent::SkillDeactivated { .. }
        | ServerEvent::ApprovalDecisionError { .. } => vec![event],
        ServerEvent::Token { content } => streamed.push(false, &content, &values),
        ServerEvent::Reasoning { content } => streamed.push(true, &content, &values),
        event => streamed
            .finish(&values)
            .into_iter()
            .chain([event])
            .collect(),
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

    /// A registered value a provider streams in two pieces reaches the
    /// client masked whole, and the text after it is not lost.
    #[tokio::test]
    async fn a_value_split_across_tokens_never_reaches_the_socket() {
        let (sender, receiver) = mpsc::unbounded_channel();
        let (_hb_tx, hb_rx) = mpsc::unbounded_channel();
        let (_broadcast_sender, broadcast) = broadcast::channel(4);
        let (sink, output) = futures::channel::mpsc::unbounded::<Message>();
        let forwarding = tokio::spawn(forward_events(
            sink,
            Uuid::new_v4(),
            receiver,
            hb_rx,
            broadcast,
            SubscriptionState::new(true),
            store_masking(&["verifier-canary-7F29"]),
        ));
        for content in ["the key is verifier-canary-", "7F29 and verif"] {
            sender
                .send(ViewFrame::event(ServerEvent::Token {
                    content: content.into(),
                }))
                .unwrap();
        }
        sender
            .send(ViewFrame::event(ServerEvent::Shutdown {
                reason: "test finished".into(),
            }))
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
        let (_hb_tx, hb_rx) = mpsc::unbounded_channel();
        let (_broadcast_sender, broadcast) = broadcast::channel(4);
        let (sink, output) = futures::channel::mpsc::unbounded::<Message>();
        let forwarding = tokio::spawn(forward_events(
            sink,
            Uuid::new_v4(),
            receiver,
            hb_rx,
            broadcast,
            SubscriptionState::new(true),
            store_masking(&["verifier-canary-7F29"]),
        ));
        let token = |content: &str| {
            ViewFrame::event(ServerEvent::Token {
                content: content.into(),
            })
        };
        sender.send(token("the key is verifier-canary-")).unwrap();
        sender
            .send(ViewFrame::Subscribe(vec!["context".into()]))
            .unwrap();
        sender.send(token("7F29 and more")).unwrap();
        sender
            .send(ViewFrame::event(ServerEvent::Shutdown {
                reason: "test finished".into(),
            }))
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

    #[test]
    fn reasoning_and_answer_keep_their_own_masked_text_across_replay() {
        let store = store_masking(&["test-value"]);
        let secret_values = store.registered_secret_values();
        let mut streamed = ViewText::default();
        let mut deliver = |event| held_back_stream(&mut streamed, event, &secret_values);
        let reasoning = |text: &str| ServerEvent::Reasoning {
            content: text.to_owned(),
        };
        let frames = deliver(reasoning("Check test-"));
        assert!(
            matches!(frames.as_slice(), [ServerEvent::Reasoning { content }] if content == "Check ")
        );
        deliver(ServerEvent::TurnReplayEnded {
            turn_id: Uuid::new_v4(),
        });
        let frames = deliver(reasoning("value then test"));
        assert!(
            matches!(frames.as_slice(), [ServerEvent::Reasoning { content }] if content == "[REDACTED_SECRET] then ")
        );
        let frames = deliver(ServerEvent::Token {
            content: "Answer".to_owned(),
        });
        assert!(
            matches!(frames.as_slice(), [ServerEvent::Reasoning { content: tail }, ServerEvent::Token { content }] if tail == "test" && content == "Answer")
        );
    }

    /// A view attached while a registered value is half written is sent
    /// its first piece at the end of the replay and the rest live. The
    /// frame that ends the replay, and a heartbeat after it, release
    /// nothing: the value reaches the view masked whole.
    #[tokio::test]
    async fn the_end_of_a_replay_does_not_split_a_masked_value() {
        let (sender, receiver) = mpsc::unbounded_channel();
        let (_hb_tx, hb_rx) = mpsc::unbounded_channel();
        let (_broadcast_sender, broadcast) = broadcast::channel(4);
        let (sink, output) = futures::channel::mpsc::unbounded::<Message>();
        let forwarding = tokio::spawn(forward_events(
            sink,
            Uuid::new_v4(),
            receiver,
            hb_rx,
            broadcast,
            SubscriptionState::new(false),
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
            sender.send(ViewFrame::event(event)).unwrap();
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
