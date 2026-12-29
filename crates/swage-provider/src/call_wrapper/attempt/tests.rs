//! One attempt as its watch is told it, for each way an attempt ends.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderValue};
use swage_core::ProviderError;
use swage_protocol::plugin::provider_call::ProviderCallPurpose;
use tokio::sync::mpsc;

use super::super::tests::{request, serve_once};
use super::super::{
    Admitted, CallStopped, CallWrapper, OutgoingCall, ReplyReader, SendError, send, stopped_in,
};
use super::{AttemptEnd, AttemptWatch, EndCause, LeavingRequest, Reached, RewriteTarget};
use crate::attribution::{AttemptId, during_attempt};
use crate::test_support::Unanswering;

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
    /// Where set, it begins a read of `/held` on the request's connection
    /// before it admits the request, and admits it once this says the
    /// endpoint has the read, which it never answers.
    holds_connection: Option<Arc<tokio::sync::Notify>>,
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
                holds_connection: None,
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
        if let Some(read) = &self.holds_connection {
            let connection = call.connection.clone();
            tokio::spawn(async move {
                let _ = connection.read("/held").await;
            });
            read.notified().await;
        }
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
                address_refused: false,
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
            address_refused: false,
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

/// Nothing listens here: no connection can be made to it.
const NOWHERE: &str = "http://127.0.0.1:9";

#[tokio::test]
async fn a_wrapper_that_reads_no_reply_is_handed_what_leaves_and_told_the_replys_end() {
    let (base_url, received) = serve_once("hello");
    let (mut watching, mut heard) = Watching::new();
    watching.sets = Some("x-sealed");
    watching.replaces = Some("sealed");
    let wrapper: Arc<dyn CallWrapper> = Arc::new(watching);

    let response = send(
        ProviderCallPurpose::Round,
        Some(&wrapper),
        "hosted",
        "",
        request(&base_url, "/"),
    )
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
    let endpoint = Unanswering::start();

    let error = send(
        ProviderCallPurpose::Round,
        Some(&wrapper),
        "hosted",
        "",
        request(&endpoint.base_url(), "/"),
    )
    .await
    .expect_err("stopped before transport");
    assert!(
        matches!(ProviderError::from(error), ProviderError::CallStopped { sent: false, reason, .. }
            if reason == UNRECORDED)
    );
    assert_eq!(
        endpoint.received(1).await,
        b"",
        "nothing of the request left"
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
    let endpoint = Unanswering::start();

    let error = send(
        ProviderCallPurpose::Round,
        Some(&wrapper),
        "hosted",
        "",
        request(&endpoint.base_url(), "/"),
    )
    .await
    .expect_err("refused before transport");
    assert!(matches!(error, SendError::Stopped(_)), "{error:?}");
    assert_eq!(
        endpoint.received(1).await,
        b"",
        "nothing of the request left"
    );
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
async fn an_endpoint_no_connection_can_be_made_to_is_never_put_to_the_wrapper() {
    let (watching, mut heard) = Watching::new();
    let wrapper: Arc<dyn CallWrapper> = Arc::new(watching);

    let error = send(
        ProviderCallPurpose::Round,
        Some(&wrapper),
        "hosted",
        "",
        request(NOWHERE, "/"),
    )
    .await
    .expect_err("nothing listens");
    assert!(
        matches!(&error, SendError::Connection(error)
            if error.stage == super::super::ConnectionStage::Opening && !error.request_left()),
        "{error:?}"
    );
    drop(wrapper);
    assert_eq!(
        heard.recv().await,
        None,
        "a wrapper is asked only about a request that has a connection to leave on"
    );
}

#[tokio::test]
async fn a_request_whose_connection_fails_once_it_is_handed_over_ends_at_dispatch() {
    use std::io::{BufRead, BufReader};
    // Reads the request's head and closes without answering.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let endpoint = std::thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap() > 0 && !line.ends_with("\r\n\r\n") {}
        line
    });
    let (watching, mut heard) = Watching::new();
    let wrapper: Arc<dyn CallWrapper> = Arc::new(watching);

    let error = send(
        ProviderCallPurpose::Round,
        Some(&wrapper),
        "hosted",
        "",
        request(&base_url, "/"),
    )
    .await
    .expect_err("no reply");
    assert!(
        matches!(&error, SendError::Connection(error) if error.request_left()),
        "{error:?}"
    );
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
    assert!(endpoint.join().unwrap().starts_with("POST / HTTP/1.1\r\n"));
}

#[tokio::test]
async fn a_request_let_go_before_its_connection_takes_it_ends_at_admission() {
    use tokio::io::AsyncBufReadExt;
    // Reads the wrapper's read of `/held` and never answers it, so the
    // connection is busy when the request comes to leave on it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let read = Arc::new(tokio::sync::Notify::new());
    let endpoint_read = Arc::clone(&read);
    let (heads, mut received) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio::io::BufReader::new(socket);
        let mut head = String::new();
        while socket.read_line(&mut head).await.unwrap_or(0) > 0 {
            if head.ends_with("\r\n\r\n") {
                let _ = heads.send(std::mem::take(&mut head));
                endpoint_read.notify_one();
            }
        }
    });
    let (mut watching, mut heard) = Watching::new();
    watching.holds_connection = Some(read);
    let wrapper: Arc<dyn CallWrapper> = Arc::new(watching);

    let sending = send(
        ProviderCallPurpose::Round,
        Some(&wrapper),
        "hosted",
        "",
        request(&base_url, "/"),
    );
    tokio::time::timeout(Duration::from_millis(300), sending)
        .await
        .expect_err("the connection never takes the request");

    let told = told_to_the_end(&mut heard).await;
    assert_eq!(
        told.last(),
        Some(&over(Reached::Admission, EndCause::Released)),
        "nothing was handed to the connection: {told:?}"
    );
    assert!(
        received.recv().await.unwrap().starts_with("GET /held "),
        "the read held the connection"
    );
    assert!(received.try_recv().is_err(), "the request never left");
}

#[tokio::test]
async fn a_reply_let_go_before_its_end_is_told_as_released() {
    let (base_url, _received) = serve_once("hello");
    let (watching, mut heard) = Watching::new();
    let wrapper: Arc<dyn CallWrapper> = Arc::new(watching);

    let response = send(
        ProviderCallPurpose::Round,
        Some(&wrapper),
        "hosted",
        "",
        request(&base_url, "/"),
    )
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

    let response = send(
        ProviderCallPurpose::Round,
        Some(&wrapper),
        "hosted",
        "",
        request(&base_url, "/"),
    )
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

    Box::pin(during_attempt(
        attempt.clone(),
        send(
            ProviderCallPurpose::Round,
            Some(&wrapper),
            "hosted",
            "",
            request(&base_url, "/"),
        ),
    ))
    .await
    .expect("sent");

    assert_eq!(heard.recv().await, Some(Told::Asked(Some(attempt))));
}

#[tokio::test]
async fn a_refusal_while_a_wrapper_prepares_a_shared_request_prevents_dispatch() {
    use crate::live_work::{LiveWork, SharedCall};
    use tokio::sync::Notify;

    #[derive(Debug, Default)]
    struct Preparing {
        started: Notify,
        release: Notify,
    }

    #[async_trait]
    impl CallWrapper for Preparing {
        async fn before_send(&self, _: OutgoingCall) -> Result<Admitted, CallStopped> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(Admitted {
                headers: HeaderMap::new(),
                body: None,
                reply: None,
                watch: None,
                credentials: Vec::new(),
            })
        }
    }

    let endpoint = Unanswering::start();
    let account = swage_config::ModelConnection::of(
        &swage_config::ProviderEndpointConfig {
            base_url: Some(endpoint.base_url()),
            ..Default::default()
        },
        &swage_config::ModelEndpointConfig::default(),
        None,
    )
    .account;
    let first = LiveWork::default().for_account(account.clone());
    let second = LiveWork::default().for_account(swage_config::ProviderAccount::of(
        &swage_config::ProviderEndpointConfig {
            base_url: Some(format!("{}/proxy/..", endpoint.base_url())),
            ..Default::default()
        },
        None,
    ));
    let shared = SharedCall::new(&first);
    let preparing = Arc::new(Preparing::default());
    let wrapper: Arc<dyn CallWrapper> = preparing.clone();
    let sending = shared.within(async {
        LiveWork::current()
            .unwrap()
            .for_account(account)
            .within(send(
                ProviderCallPurpose::Round,
                Some(&wrapper),
                "hosted",
                "",
                request(&endpoint.base_url(), "/"),
            ))
            .await
    });
    let refuse = async {
        preparing.started.notified().await;
        shared.include(&second);
        second.refused(&ProviderError::Auth {
            model: None,
            provider: "another name".into(),
        });
        preparing.release.notify_one();
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(sending, refuse)
    })
    .await
    .expect("the refusal stops dispatch");
    assert!(
        matches!(
            &outcome,
            Err(SendError::KeyRefused(refusal)) if refusal.is_key_failure() && refusal.never_sent()
        ),
        "{outcome:?}"
    );
    assert_eq!(endpoint.received(1).await, b"");
    assert!(
        first.refusal().is_none(),
        "the first caller remains independent"
    );
}
