//! The private stream of events for a single submitted turn.

use std::collections::HashMap;
use std::sync::Mutex;

use axum::{
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::Response,
};
use swage_core::secret_masking::{StreamMasking, mask_record_text};
use swage_protocol::{
    client::{
        question::QuestionOwner,
        turn::TurnStateView,
        turn_follow::{TurnFollowEvent, TurnFollowRequest},
        websocket::ServerEvent,
    },
    hosting::ApprovalSummary,
};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::{
    answer_masking::{mask_server_event, mask_turn_poll},
    error::ApiError,
    handlers::turns::{accept_submission, poll_submission},
    state::AppState,
};

#[derive(Default)]
pub(crate) struct TurnFollowers(Mutex<HashMap<Uuid, mpsc::Sender<FollowNotice>>>);

enum FollowNotice {
    Event(Box<ServerEvent>),
    Finished,
}

impl TurnFollowers {
    pub(crate) fn relay(&self, turn_id: Uuid, event: &ServerEvent) {
        match event {
            ServerEvent::ApprovalRequired { owner, .. }
                if *owner != QuestionOwner::Turn(turn_id) =>
            {
                return;
            }
            ServerEvent::TurnStarted { .. }
            | ServerEvent::QueueDrained { .. }
            | ServerEvent::Token { .. }
            | ServerEvent::ApprovalRequired { .. }
            | ServerEvent::ApprovalConfirmed { .. }
            | ServerEvent::ApprovalExpired { .. } => {}
            _ => return,
        }
        let mut followers = self.0.lock().expect("turn followers poisoned");
        if let Some(follower) = followers.get(&turn_id)
            && follower
                .try_send(FollowNotice::Event(Box::new(event.clone())))
                .is_err()
        {
            // An overflowing socket must close so the client knows to poll.
            followers.remove(&turn_id);
        }
    }

    pub(crate) fn finish(&self, turn_id: Uuid) {
        if let Some(follower) = self
            .0
            .lock()
            .expect("turn followers poisoned")
            .remove(&turn_id)
        {
            let _ = follower.try_send(FollowNotice::Finished);
        }
    }
}

struct Registration<'a> {
    followers: &'a TurnFollowers,
    id: Uuid,
}

impl Registration<'_> {
    fn open(
        followers: &TurnFollowers,
        id: Uuid,
    ) -> (Registration<'_>, mpsc::Receiver<FollowNotice>) {
        let (tx, rx) = mpsc::channel(256);
        followers
            .0
            .lock()
            .expect("turn followers poisoned")
            .insert(id, tx);
        (Registration { followers, id }, rx)
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.followers
            .0
            .lock()
            .expect("turn followers poisoned")
            .remove(&self.id);
    }
}

pub(crate) async fn follow_turn(State(state): State<AppState>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |mut socket| async move {
        serve(&state, &mut socket).await;
        let _ = socket.send(Message::Close(None)).await;
    })
}

async fn serve(state: &AppState, socket: &mut WebSocket) {
    let request = loop {
        let frame = tokio::select! {
            frame = socket.recv() => frame,
            () = state.shutdown_signal.cancelled() => return,
        };
        match frame {
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            Some(Ok(Message::Text(text))) => {
                match serde_json::from_str::<TurnFollowRequest>(&text) {
                    Ok(TurnFollowRequest::Submit { request }) => break request,
                    Err(error) => {
                        refuse(
                            state,
                            socket,
                            ApiError::validation(format!("Invalid turn submission: {error}")),
                        )
                        .await;
                        return;
                    }
                }
            }
            Some(Ok(Message::Binary(_))) => {
                refuse(
                    state,
                    socket,
                    ApiError::validation("Expected a turn submission text frame.".into()),
                )
                .await;
                return;
            }
            _ => return,
        }
    };
    state.activity_tracker.record_activity();
    let id = Uuid::new_v4();
    let (_registration, mut notices) = Registration::open(&state.turn_followers, id);
    let (accepted, thread_id) =
        match tokio::spawn(accept_submission(state.clone(), request, id, true)).await {
            Ok(Ok(accepted)) => accepted,
            Ok(Err(error)) => {
                refuse(state, socket, error).await;
                return;
            }
            Err(error) => {
                refuse(state, socket, ApiError::internal(error.to_string())).await;
                return;
            }
        };
    if !send(
        socket,
        TurnFollowEvent::Accepted {
            turn_id: id,
            thread_id,
            state: accepted.status,
        },
    )
    .await
    {
        return;
    }

    let mut streamed = StreamMasking::default();
    let secrets = state.storage.registered_secret_values();
    let mut started = false;
    let mut queue_poll = tokio::time::interval(std::time::Duration::from_millis(500));
    loop {
        let event = tokio::select! {
            () = state.shutdown_signal.cancelled() => return,
            // Read control frames and detect peers that go away while queued.
            frame = socket.recv() => {
                if matches!(frame, Some(Ok(Message::Ping(_) | Message::Pong(_)))) {
                    continue;
                }
                return;
            }
            _ = queue_poll.tick(), if accepted.status == TurnStateView::Queued => {
                match poll_submission(state, id).await {
                    Ok(outcome) if outcome.state == TurnStateView::Discarded => TurnFollowEvent::Ended { outcome },
                    Ok(_) => continue,
                    Err(_) => return,
                }
            }
            notice = notices.recv() => match notice {
                Some(FollowNotice::Event(event)) => {
                    match *event {
                        ServerEvent::Token { content } => {
                            let content = streamed.push(&content, &secrets.current());
                            if content.is_empty() {
                                continue;
                            }
                            TurnFollowEvent::Token { content }
                        }
                        event => match project(mask_server_event(state.storage.as_ref(), event).await) {
                            Some(TurnFollowEvent::Started) if started => continue,
                            Some(event) => event,
                            None => continue,
                        },
                    }
                }
                Some(FollowNotice::Finished) => match poll_submission(state, id).await {
                    Ok(outcome) if outcome.state.has_ended() => TurnFollowEvent::Ended { outcome },
                    _ => return,
                },
                None => return,
            },
        };
        started |= matches!(event, TurnFollowEvent::Started);
        if matches!(event, TurnFollowEvent::Ended { .. }) {
            let content = streamed.finish(&secrets.current());
            if !content.is_empty() && !send(socket, TurnFollowEvent::Token { content }).await {
                return;
            }
        }
        let mut event = event;
        let ended = if let TurnFollowEvent::Ended { outcome } = &mut event {
            mask_turn_poll(outcome, &secrets.current());
            true
        } else {
            false
        };
        if !send(socket, event).await || ended {
            return;
        }
    }
}

fn project(event: ServerEvent) -> Option<TurnFollowEvent> {
    Some(match event {
        ServerEvent::TurnStarted { .. } | ServerEvent::QueueDrained { .. } => {
            TurnFollowEvent::Started
        }
        ServerEvent::ApprovalRequired {
            approval_id,
            owner,
            agent_id,
            subject,
            offered,
            tool_name,
            tool_arguments,
            prompt,
            timeout_at,
            ..
        } => TurnFollowEvent::ApprovalRequired {
            approval: ApprovalSummary {
                id: approval_id,
                owner,
                agent_id,
                subject,
                offered,
                tool_name,
                tool_arguments,
                prompt,
                timeout_at,
            },
        },
        ServerEvent::ApprovalConfirmed {
            approval_id,
            decision,
            ..
        } => TurnFollowEvent::ApprovalSettled {
            approval_id,
            decision: decision.parse().ok(),
        },
        ServerEvent::ApprovalExpired { approval_id, .. } => TurnFollowEvent::ApprovalSettled {
            approval_id,
            decision: None,
        },
        _ => return None,
    })
}

async fn refuse(state: &AppState, socket: &mut WebSocket, error: ApiError) {
    let mut error = error.body();
    mask_record_text(
        &mut error.message,
        &state.storage.registered_secret_values().current(),
    );
    send(socket, TurnFollowEvent::NotAccepted { error }).await;
}

async fn send(socket: &mut WebSocket, event: TurnFollowEvent) -> bool {
    match serde_json::to_string(&event) {
        Ok(frame) => socket.send(Message::Text(frame.into())).await.is_ok(),
        Err(error) => {
            tracing::error!(%error, "could not serialise turn follower frame");
            false
        }
    }
}
