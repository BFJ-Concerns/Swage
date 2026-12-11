//! One attempt as its watch is told it, for each way an attempt ends.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderValue};
use swage_core::ProviderError;
use tokio::sync::mpsc;

use super::super::tests::{request, serve_once};
use super::super::{
    Admitted, CallStopped, CallWrapper, OutgoingCall, ReplyReader, SendError, send, stopped_in,
};
use super::{AttemptEnd, AttemptWatch, EndCause, LeavingRequest, Reached, RewriteTarget};
use crate::attribution::{AttemptId, during_attempt};

/// What a wrapper and its watch were told of one attempt, in order.
#[derive(Debug, PartialEq)]
enum Told {
    Asked(Option<AttemptId>),
    Leaving {
        sealed: Option<String>,
        credential_shown: bool,
        body: Bytes,
        body_replaced: bool,
    },
    Over(AttemptEnd),
}

/// Admits every request with a watch, and answers it as its fields say.
#[derive(Debug)]
struct Watching {
    told: mpsc::UnboundedSender<Told>,
    /// A header the wrapper sets, with the value `1`.
    sets: Option<&'static str>,
    /// Bytes the wrapper sends in place of the body.
    replaces: Option<&'static str>,
    /// Whether its watch stops the request as it leaves.
    stops_leaving: bool,
    /// Whether it reads the reply, stopping it at its first body bytes.
    stops_reply: bool,
}

impl Watching {
    fn new() -> (Self, mpsc::UnboundedReceiver<Told>) {
        let (told, heard) = mpsc::unbounded_channel();
        (
            Self {
                told,
                sets: None,
                replaces: None,
                stops_leaving: false,
                stops_reply: false,
            },
            heard,
        )
    }
}

const UNRECORDED: &str = "The record of this request could not be written.";
const UNSEALED: &str = "The reply was not sealed.";

#[async_trait]
impl CallWrapper for Watching {
    async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
        let _ = self.told.send(Told::Asked(call.attempt));
        let mut headers = HeaderMap::new();
        if let Some(name) = self.sets {
            headers.insert(name, HeaderValue::from_static("1"));
        }
        Ok(Admitted {
            body: self.replaces.map(Bytes::from),
            headers,
            reply: self
                .stops_reply
                .then(|| Box::new(Unsealed(call.provider.clone())) as Box<dyn ReplyReader>),
            watch: Some(Box::new(Watch {
                told: self.told.clone(),
                provider: call.provider,
                stops_leaving: self.stops_leaving,
            })),
            credentials: Vec::new(),
        })
    }
}

struct Watch {
    told: mpsc::UnboundedSender<Told>,
    provider: String,
    stops_leaving: bool,
}

#[async_trait]
impl AttemptWatch for Watch {
    async fn leaving(&mut self, request: &LeavingRequest) -> Result<(), CallStopped> {
        let _ = self.told.send(Told::Leaving {
            sealed: request
                .headers
                .get("x-sealed")
                .map(|value| value.to_str().expect("text").to_owned()),
            credential_shown: request.headers.contains_key(reqwest::header::AUTHORIZATION),
            body: request.body.clone(),
            body_replaced: request.body_replaced,
        });
        if self.stops_leaving {
            return Err(CallStopped {
                provider: self.provider.clone(),
                reason: UNRECORDED.to_owned(),
            });
        }
        Ok(())
    }

    async fn over(self: Box<Self>, end: AttemptEnd) {
        let _ = self.told.send(Told::Over(end));
    }
}

struct Unsealed(String);

#[async_trait]
impl ReplyReader for Unsealed {
    async fn head(
        &mut self,
        _status: reqwest::StatusCode,
        _headers: &HeaderMap,
    ) -> Result<Bytes, CallStopped> {
        Ok(Bytes::new())
    }
    async fn body(&mut self, _bytes: Bytes) -> Result<Bytes, CallStopped> {
        Err(CallStopped {
            provider: self.0.clone(),
            reason: UNSEALED.to_owned(),
        })
    }
    async fn end(&mut self) -> Result<Bytes, CallStopped> {
        Ok(Bytes::new())
    }
}

/// Everything told of the attempt up to and including its end, which
/// arrives on a task of its own where the caller let go first.
async fn told_to_the_end(heard: &mut mpsc::UnboundedReceiver<Told>) -> Vec<Told> {
    let mut told = Vec::new();
    loop {
        let next = tokio::time::timeout(Duration::from_secs(5), heard.recv())
            .await
            .expect("the watch is told the attempt is over")
            .expect("the wrapper is still held");
        let over = matches!(next, Told::Over(_));
        told.push(next);
        if over {
            return told;
        }
    }
}

fn over(reached: Reached, cause: EndCause) -> Told {
    Told::Over(AttemptEnd { reached, cause })
}

/// Nothing listens here: a request that left would fail as transport.
const NOWHERE: &str = "http://127.0.0.1:9";

#[tokio::test]
async fn a_wrapper_that_reads_no_reply_is_handed_what_leaves_and_told_the_replys_end() {
    let (base_url, received) = serve_once("hello");
    let (mut watching, mut heard) = Watching::new();
    watching.sets = Some("x-sealed");
    watching.replaces = Some("sealed");
    let wrapper: Arc<dyn CallWrapper> = Arc::new(watching);

    let response = send(Some(&wrapper), "hosted", "", request(&base_url, "/"))
        .await
        .expect("sent");
    assert!(
        !crate::http::reply_is_wrapped(&response),
        "a watch alone reads no reply, so the adapter reads no further than it would unwrapped"
    );
    assert_eq!(response.text().await.expect("reply"), "hello");

    assert_eq!(
        told_to_the_end(&mut heard).await,
        [
            Told::Asked(None),
            Told::Leaving {
                sealed: Some("1".to_owned()),
                credential_shown: false,
                body: Bytes::from_static(b"sealed"),
                body_replaced: true,
            },
            over(Reached::Reply, EndCause::ReplyEnded),
        ]
    );
    let received = received.recv().expect("request");
    assert!(received.contains("x-sealed: 1\r\n"), "{received}");
    assert!(received.ends_with("sealed"), "{received}");
}

#[tokio::test]
async fn a_watch_that_stops_the_request_as_it_leaves_sends_nothing() {
    let (mut watching, mut heard) = Watching::new();
    watching.stops_leaving = true;
    let wrapper: Arc<dyn CallWrapper> = Arc::new(watching);

    let error = send(Some(&wrapper), "hosted", "", request(NOWHERE, "/"))
        .await
        .expect_err("stopped before transport");
    assert!(
        matches!(ProviderError::from(error), ProviderError::CallStopped { sent: false, reason, .. }
            if reason == UNRECORDED)
    );
    assert_eq!(
        told_to_the_end(&mut heard).await,
        [
            Told::Asked(None),
            Told::Leaving {
                sealed: None,
                credential_shown: false,
                body: Bytes::from_static(b"abc"),
                body_replaced: false,
            },
            over(Reached::Admission, EndCause::Stopped(UNRECORDED.to_owned())),
        ]
    );
}

#[tokio::test]
async fn a_rewrite_the_transport_refuses_never_leaves_and_its_watch_is_told_why() {
    let (mut watching, mut heard) = Watching::new();
    watching.sets = Some("authorization");
    let wrapper: Arc<dyn CallWrapper> = Arc::new(watching);

    let error = send(Some(&wrapper), "hosted", "", request(NOWHERE, "/"))
        .await
        .expect_err("refused before transport");
    assert!(matches!(error, SendError::Stopped(_)), "{error:?}");
    assert_eq!(
        told_to_the_end(&mut heard).await,
        [
            Told::Asked(None),
            over(
                Reached::Admission,
                EndCause::Refused {
                    reason: "the wrapper tried to set a protected request header".to_owned(),
                    target: RewriteTarget::RequestHeader(reqwest::header::AUTHORIZATION),
                }
            ),
        ],
        "a refused rewrite is never handed over as leaving"
    );
}

#[tokio::test]
async fn a_request_that_cannot_be_sent_ends_at_dispatch() {
    let (watching, mut heard) = Watching::new();
    let wrapper: Arc<dyn CallWrapper> = Arc::new(watching);

    let error = send(Some(&wrapper), "hosted", "", request(NOWHERE, "/"))
        .await
        .expect_err("nothing listens");
    assert!(matches!(error, SendError::Transport(_)), "{error:?}");
    let told = told_to_the_end(&mut heard).await;
    assert!(
        matches!(
            told.as_slice(),
            [
                Told::Asked(None),
                Told::Leaving { .. },
                Told::Over(AttemptEnd {
                    reached: Reached::Dispatch,
                    cause: EndCause::Failed(_),
                }),
            ]
        ),
        "{told:?}"
    );
}

#[tokio::test]
async fn a_reply_let_go_before_its_end_is_told_as_released() {
    let (base_url, _received) = serve_once("hello");
    let (watching, mut heard) = Watching::new();
    let wrapper: Arc<dyn CallWrapper> = Arc::new(watching);

    let response = send(Some(&wrapper), "hosted", "", request(&base_url, "/"))
        .await
        .expect("sent");
    drop(response);

    assert_eq!(
        told_to_the_end(&mut heard).await.last(),
        Some(&over(Reached::Reply, EndCause::Released))
    );
}

#[tokio::test]
async fn a_reply_its_reader_stops_is_told_with_the_readers_reason() {
    let (base_url, _received) = serve_once("hello");
    let (mut watching, mut heard) = Watching::new();
    watching.stops_reply = true;
    let wrapper: Arc<dyn CallWrapper> = Arc::new(watching);

    let response = send(Some(&wrapper), "hosted", "", request(&base_url, "/"))
        .await
        .expect("sent");
    let error = response.text().await.expect_err("the reply is stopped");
    assert_eq!(
        stopped_in(&error).map(|stopped| stopped.reason).as_deref(),
        Some(UNSEALED)
    );
    assert_eq!(
        told_to_the_end(&mut heard).await.last(),
        Some(&over(
            Reached::Reply,
            EndCause::Stopped(UNSEALED.to_owned())
        ))
    );
}

#[tokio::test]
async fn a_wrapper_is_handed_the_name_of_the_attempt_its_request_is_sent_for() {
    let (base_url, _received) = serve_once("hello");
    let (watching, mut heard) = Watching::new();
    let wrapper: Arc<dyn CallWrapper> = Arc::new(watching);
    let attempt = AttemptId("attempt-1".to_owned());

    during_attempt(
        attempt.clone(),
        send(Some(&wrapper), "hosted", "", request(&base_url, "/")),
    )
    .await
    .expect("sent");

    assert_eq!(heard.recv().await, Some(Told::Asked(Some(attempt))));
}
