//! The private stream of events for a single submitted turn.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use axum::{
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::Response,
};
use swage_core::secret_masking::{StreamMasking, mask_record_text, unfinished_document};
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
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    answer_masking::{mask_server_event, mask_turn_poll},
    error::ApiError,
    handlers::turns::{accept_submission, poll_submission},
    state::AppState,
};

#[derive(Default)]
pub(crate) struct TurnFollowers(Mutex<HashMap<Uuid, Follower>>);

struct Follower {
    notices: mpsc::Sender<FollowNotice>,
    overflow: CancellationToken,
    reply: FollowedReply,
}

/// Whether the text a followed turn's model writes is the reply it records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FollowedReply {
    /// It is, and a follower is sent it as it is written.
    AsWritten,
    /// An output schema may refuse an attempt, or a hook rewrite the reply.
    /// A view puts the recorded reply in place of what it drew. A follower
    /// has often printed what it was sent, so it is sent the recorded reply
    /// alone.
    MayBeReplaced,
}

enum FollowNotice {
    Started(FollowedReply),
    Requeued,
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
            ServerEvent::Error { code, .. } if code == "turn_record_lost" => {}
            // Never sent on, so it takes no place among the waiting notices.
            ServerEvent::Token { .. } if self.waits_for_the_record(turn_id) => return,
            ServerEvent::Token { .. }
            | ServerEvent::TurnComplete { .. }
            | ServerEvent::ApprovalRequired { .. }
            | ServerEvent::ApprovalConfirmed { .. }
            | ServerEvent::ApprovalExpired { .. } => {}
            _ => return,
        }
        self.notify(turn_id, FollowNotice::Event(Box::new(event.clone())));
    }

    fn waits_for_the_record(&self, turn_id: Uuid) -> bool {
        self.0
            .lock()
            .expect("turn followers poisoned")
            .get(&turn_id)
            .is_some_and(|follower| follower.reply == FollowedReply::MayBeReplaced)
    }

    pub(crate) fn started(&self, turn_id: Uuid, reply: FollowedReply) {
        if let Some(follower) = self
            .0
            .lock()
            .expect("turn followers poisoned")
            .get_mut(&turn_id)
        {
            follower.reply = reply;
        }
        self.notify(turn_id, FollowNotice::Started(reply));
    }

    pub(crate) fn requeued(&self, turn_id: Uuid) {
        self.notify(turn_id, FollowNotice::Requeued);
    }

    fn notify(&self, turn_id: Uuid, notice: FollowNotice) {
        let mut followers = self.0.lock().expect("turn followers poisoned");
        if let Some(follower) = followers.get(&turn_id)
            && follower.notices.try_send(notice).is_err()
        {
            follower.overflow.cancel();
            followers.remove(&turn_id);
        }
    }

    pub(crate) fn finish(&self, turn_id: Uuid) {
        if let Some(follower) = self
            .0
            .lock()
            .expect("turn followers poisoned")
            .remove(&turn_id)
            && follower.notices.try_send(FollowNotice::Finished).is_err()
        {
            follower.overflow.cancel();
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
        overflow: CancellationToken,
    ) -> (Registration<'_>, mpsc::Receiver<FollowNotice>) {
        let (tx, rx) = mpsc::channel(256);
        followers.0.lock().expect("turn followers poisoned").insert(
            id,
            Follower {
                notices: tx,
                overflow,
                reply: FollowedReply::AsWritten,
            },
        );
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
        let id = Uuid::new_v4();
        let overflow = CancellationToken::new();
        let (_registration, notices) =
            Registration::open(&state.turn_followers, id, overflow.clone());
        tokio::select! {
            () = state.shutdown_signal.cancelled() => {}
            () = overflow.cancelled() => {}
            () = async {
                serve(&state, &mut socket, id, notices).await;
                let _ = socket.send(Message::Close(None)).await;
            } => {}
        }
    })
}

async fn serve(
    state: &AppState,
    socket: &mut WebSocket,
    id: Uuid,
    mut notices: mpsc::Receiver<FollowNotice>,
) {
    if !send(socket, TurnFollowEvent::Ready { turn_id: id }).await {
        return;
    }
    let request = loop {
        let frame = socket.recv().await;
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
    let acceptance = tokio::spawn(accept_submission(state.clone(), request, id, true));
    let (accepted, thread_id) = match acceptance.await {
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

    let mut streamed = FollowedText::default();
    let secrets = state.storage.registered_secret_values();
    let mut approvals = HashSet::new();
    let mut started = false;
    let mut reply = FollowedReply::AsWritten;
    let mut queue_poll = tokio::time::interval(std::time::Duration::from_millis(500));
    loop {
        let event = tokio::select! {
            biased;
            // Read control frames and detect peers that go away while queued.
            frame = socket.recv() => {
                if matches!(frame, Some(Ok(Message::Ping(_) | Message::Pong(_)))) {
                    continue;
                }
                return;
            }
            notice = notices.recv() => match notice {
                Some(FollowNotice::Started(followed)) => {
                    reply = followed;
                    TurnFollowEvent::Started
                }
                Some(FollowNotice::Requeued) => TurnFollowEvent::Requeued,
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
                            Some(event) => event,
                            None => continue,
                        },
                    }
                }
                Some(FollowNotice::Finished) => {
                    // The hand-off sends this notice as it releases the relay.
                    // Wait for that release so a poll after Ended sees the same result.
                    while state.turn_event_deliveries.lock().await.contains_key(&id) {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                    match poll_submission(state, id).await {
                        Ok(outcome) if outcome.state.has_ended() => TurnFollowEvent::Ended { outcome },
                        _ => return,
                    }
                },
                None => return,
            },
            _ = queue_poll.tick(), if !started => {
                match poll_submission(state, id).await {
                    Ok(outcome) if outcome.state == TurnStateView::Discarded => {
                        // A restore publishes its notice under the queue-arrival lock.
                        // Give that notice priority even if it arrived during this read.
                        let _arrivals = state.queue_arrivals.lock().await;
                        if !notices.is_empty() {
                            continue;
                        }
                        TurnFollowEvent::Ended { outcome }
                    }
                    _ => continue,
                }
            }
        };
        let terminal = matches!(
            event,
            TurnFollowEvent::Ended { .. } | TurnFollowEvent::RecordLost { .. }
        );
        match &event {
            TurnFollowEvent::Started => started = true,
            TurnFollowEvent::ApprovalRequired { approval } => {
                approvals.insert(approval.id);
            }
            TurnFollowEvent::ApprovalSettled { approval_id, .. }
                if !approvals.remove(approval_id) =>
            {
                continue;
            }
            _ => {}
        }
        if !matches!(event, TurnFollowEvent::Token { .. }) {
            let values = secrets.current();
            let content = if terminal {
                streamed.finish(&values)
            } else {
                streamed.pause(&values)
            };
            if !content.is_empty() && !send(socket, TurnFollowEvent::Token { content }).await {
                return;
            }
        }
        if terminal {
            for approval_id in approvals.drain() {
                if !send(
                    socket,
                    TurnFollowEvent::ApprovalSettled {
                        approval_id,
                        decision: None,
                    },
                )
                .await
                {
                    return;
                }
            }
        }
        let mut event = event;
        if let TurnFollowEvent::Ended { outcome } = &mut event {
            mask_turn_poll(outcome, &secrets.current());
            if reply == FollowedReply::MayBeReplaced
                && let Some(content) = outcome.assistant_response.clone()
                && !content.is_empty()
                && !send(socket, TurnFollowEvent::Token { content }).await
            {
                return;
            }
        }
        if !send(socket, event).await || terminal {
            return;
        }
    }
}

/// The reply's text on its way to a follower, which may be a script or a file:
/// registered values in it are masked, as they are in the recorded reply. A
/// JSON document can hold a value in another spelling than its own, which only
/// the whole document shows, so one still being written waits for its end.
#[derive(Default)]
struct FollowedText {
    document: String,
    words: StreamMasking,
}

impl FollowedText {
    /// Take the next piece and return what can be sent now.
    fn push(&mut self, piece: &str, values: &[String]) -> String {
        self.document.push_str(piece);
        let held = if values.is_empty() {
            self.document.len()
        } else {
            unfinished_document(&self.document)
        };
        let rest = self.document.split_off(held);
        let mut ready = std::mem::replace(&mut self.document, rest);
        mask_record_text(&mut ready, values);
        let mut text = self.words.push(&ready, values);
        mask_record_text(&mut text, values);
        text
    }

    /// What can be sent before another event. An unfinished document waits on.
    fn pause(&mut self, values: &[String]) -> String {
        let mut text = self.words.finish(values);
        mask_record_text(&mut text, values);
        text
    }

    /// Everything left once the reply has ended.
    fn finish(&mut self, values: &[String]) -> String {
        let mut rest = std::mem::take(&mut self.document);
        mask_record_text(&mut rest, values);
        let mut text = self.words.push(&rest, values);
        text.push_str(&self.words.finish(values));
        mask_record_text(&mut text, values);
        text
    }
}

fn project(event: ServerEvent) -> Option<TurnFollowEvent> {
    Some(match event {
        ServerEvent::TurnComplete {
            incomplete_reason: Some(reason),
            ..
        } => TurnFollowEvent::Incomplete { reason },
        ServerEvent::Error { code, message } if code == "turn_record_lost" => {
            TurnFollowEvent::RecordLost { message }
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
                asked_in_turn: owner.turn_id(),
                // Whoever follows a turn sent it, so no schedule asks here.
                schedule_id: None,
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

#[cfg(test)]
mod tests {
    use super::*;

    /// What a follower is sent for each piece, and then at the reply's end.
    fn followed(pieces: &[&str], values: &[&str]) -> Vec<String> {
        let values: Vec<_> = values.iter().map(|value| value.to_string()).collect();
        let mut text = FollowedText::default();
        let mut sent: Vec<_> = pieces
            .iter()
            .map(|piece| text.push(piece, &values))
            .collect();
        sent.push(text.finish(&values));
        sent
    }

    #[test]
    fn a_value_is_masked_wherever_the_text_spelling_it_is_cut() {
        let value = r#"{"key":"value"}"#;
        let document = r#"{ "key": "value" }"#;
        for cut in 0..=document.len() {
            let (start, end) = document.split_at(cut);
            assert_eq!(
                followed(&[start, end], &[value]).concat(),
                r#""[REDACTED_SECRET]""#,
                "cut at {cut}"
            );
            assert_eq!(
                followed(&["Use ", start, end, " now."], &[value]).concat(),
                r#"Use "[REDACTED_SECRET]" now."#,
                "cut at {cut}"
            );
        }
        let value = "verifier-canary";
        assert_eq!(
            followed(&["It is verifier-", "canary."], &[value]).concat(),
            "It is [REDACTED_SECRET]."
        );
        assert_eq!(
            followed(&[r#"["hi\u00"#, r#"64den"]"#], &["hidden"]).concat(),
            r#"["[REDACTED_SECRET]"]"#
        );
    }

    #[test]
    fn text_that_can_hold_no_value_is_sent_as_it_comes() {
        let prose = ["See [the ", "guide] or {this}", " one."];
        assert_eq!(followed(&prose, &["hidden"])[..3], prose);
        let document = [r#"{"key": "#, r#""value"}"#];
        assert_eq!(followed(&document, &[])[..2], document);
    }

    #[test]
    fn an_unfinished_document_waits_through_a_pause_and_is_sent_at_the_end() {
        let values = ["hidden".to_owned()];
        let mut text = FollowedText::default();
        assert_eq!(text.push(r#"Got {"a": "#, &values), "Got ");
        assert_eq!(text.pause(&values), "");
        assert_eq!(text.finish(&values), r#"{"a": "#);
    }

    #[test]
    fn overflow_interrupts_the_connection_even_when_it_has_not_read_its_notices() {
        let followers = TurnFollowers::default();
        let id = Uuid::new_v4();
        let overflow = CancellationToken::new();
        let (_registration, _notices) = Registration::open(&followers, id, overflow.clone());
        for _ in 0..256 {
            followers.started(id, FollowedReply::AsWritten);
        }
        assert!(!overflow.is_cancelled());
        followers.finish(id);
        assert!(overflow.is_cancelled());
    }

    #[test]
    fn text_a_follower_is_not_sent_leaves_its_notices_room() {
        let followers = TurnFollowers::default();
        let id = Uuid::new_v4();
        let overflow = CancellationToken::new();
        let (_registration, mut notices) = Registration::open(&followers, id, overflow.clone());
        followers.started(id, FollowedReply::MayBeReplaced);
        for _ in 0..512 {
            let content = "piece".into();
            followers.relay(id, &ServerEvent::Token { content });
        }
        followers.finish(id);
        assert!(!overflow.is_cancelled());
        assert!(matches!(notices.try_recv(), Ok(FollowNotice::Started(_))));
        assert!(matches!(notices.try_recv(), Ok(FollowNotice::Finished)));
    }
}
