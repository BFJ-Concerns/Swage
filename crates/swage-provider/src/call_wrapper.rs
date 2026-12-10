//! The one place a request to a provider's endpoint is sent from, and what
//! an install may stand around it.
//!
//! Every adapter builds its request and hands it to [`send`] in place of
//! sending it. Where the provider's configuration carries a
//! [`CallWrapper`], the wrapper is handed the request before anything
//! leaves — where it goes, its headers and its body — and may let it go as
//! built, change the bytes sent, or stop the call with a reason. A request
//! it lets go may come back with a [`ReplyReader`], which then reads the
//! reply before the adapter does: its status and headers, each run of body
//! bytes as it arrives, and its end. It may also come back with an
//! [`AttemptWatch`], which is handed the request as it leaves, may still
//! stop it there, and is told when the attempt is over and how ([`attempt`]).
//!
//! The adapter above sees none of this. It is handed a `reqwest::Response`
//! either way, whose body is what the reader passed on, so everything that
//! reads a reply — JSON, text, an event stream — reads a wrapped one
//! unchanged. Retry, failover and the circuit breaker sit above the
//! adapters, so a wrapper is asked once for each attempt, about the request
//! that attempt sends, and is handed the name the attempt's record gives it
//! where it has one ([`OutgoingCall::attempt`]).
//!
//! # The order of one attempt
//!
//! [`send`] asks the wrapper ([`CallWrapper::before_send`]); checks what it
//! answered and applies it; hands the watch the request as it leaves
//! ([`AttemptWatch::leaving`]); sends; hands the reader the reply's head;
//! and returns the reply, whose body passes the reader as the adapter reads
//! it. A step that fails ends the attempt there, and whatever ends it the
//! watch is told once ([`AttemptWatch::over`]).
//!
//! # What a wrapper is handed
//!
//! The endpoint's origin, the method, the body and the explicitly built
//! headers are visible. The path and query can contain credentials and are
//! withheld along with user information and credential headers.
//!
//! A wrapper cannot change where a request goes or its method. A request
//! whose body is not held in memory cannot be handed over, so under a
//! wrapper it is not sent.
//!
//! # A stopped call
//!
//! A call a wrapper stops is [`ProviderError::CallStopped`]: permanent, so
//! no retry repeats it, and in a stream the terminal
//! `StreamChunk::ProviderCallStopped`, which failover passes on without
//! trying another provider and the circuit breaker does not count against
//! the endpoint. A reader that stops part-way ends the reply's body on an
//! error carrying the same [`CallStopped`]; [`stopped_in`] reads it back
//! out of the `reqwest::Error` an adapter is given, and
//! `http::failure_chunk` is how an adapter's stream ends on either.

pub mod attempt;

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use reqwest::header::{CONTENT_LENGTH, HeaderMap, HeaderName, HeaderValue};
use swage_core::ProviderError;

use attempt::Watched;
pub use attempt::{AttemptEnd, AttemptWatch, EndCause, LeavingRequest, Reached, RewriteTarget};

use crate::attribution::AttemptId;

/// What stands around every call to a provider's endpoint.
///
/// The gateway supplies one implementation for the install; the adapters
/// know only this trait. An implementation that cannot do its work — the
/// wrapper it speaks for is not serving, its handler failed — stops the
/// call: an error is never a reason to send the request unwrapped.
#[async_trait]
pub trait CallWrapper: Send + Sync + fmt::Debug {
    /// Called with each request once it is built and before it is sent.
    async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped>;
}

/// A request as a wrapper is handed it.
#[derive(Debug, Clone)]
pub struct OutgoingCall {
    /// The attempt the request is sent for, as its record names it; `None`
    /// where whoever makes the call records no attempt
    /// ([`crate::attribution::current_attempt`]).
    pub attempt: Option<AttemptId>,
    /// The provider the request is for, by its configured id; the adapter's
    /// own name where the configuration gives none.
    pub provider: String,
    pub method: reqwest::Method,
    /// The endpoint origin.
    pub url: reqwest::Url,
    /// The request's own headers, without the provider's credential.
    pub headers: HeaderMap,
    pub body: Bytes,
}

/// A request a wrapper lets go.
#[derive(Default)]
pub struct Admitted {
    /// The bytes to send in place of the body; `None` sends it as built.
    pub body: Option<Bytes>,
    /// Headers to set on the request, each replacing any it has under
    /// that name.
    pub headers: HeaderMap,
    /// Reads the reply before the adapter does; `None` hands the reply
    /// over as it arrives.
    pub reply: Option<Box<dyn ReplyReader>>,
    /// Is handed the request as it leaves and told when the attempt is
    /// over; `None` where the wrapper follows the attempt no further.
    pub watch: Option<Box<dyn AttemptWatch>>,
}

/// Reads one reply ahead of the adapter. Each method returns the bytes the
/// adapter reads at that point of the body: what arrived, other bytes in
/// its place, or none while the reader holds what it needs more of.
#[async_trait]
pub trait ReplyReader: Send {
    /// The reply's status and headers, once, before any of its body. Bytes
    /// returned here come before the body's first.
    async fn head(
        &mut self,
        status: reqwest::StatusCode,
        headers: &HeaderMap,
    ) -> Result<Bytes, CallStopped>;
    /// The next bytes of the body with known transport credentials masked.
    /// Returning these bytes unchanged passes the original bytes through.
    async fn body(&mut self, bytes: Bytes) -> Result<Bytes, CallStopped>;
    /// The body has ended; what the reader still holds goes on from here.
    async fn end(&mut self) -> Result<Bytes, CallStopped>;

    /// Record the last part after transport validation and before exposing it
    /// to the adapter. A stop here withholds the part.
    async fn part_accepted(&mut self) -> Result<(), CallStopped> {
        Ok(())
    }
}

/// A call a wrapper stopped, with the wrapper's reason.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the call to provider {provider} was stopped: {reason}")]
pub struct CallStopped {
    pub provider: String,
    pub reason: String,
}

impl From<CallStopped> for ProviderError {
    fn from(stopped: CallStopped) -> Self {
        Self::CallStopped {
            provider: stopped.provider,
            reason: stopped.reason,
            sent: true,
        }
    }
}

/// Why [`send`] returned no reply.
#[derive(Debug)]
pub enum SendError {
    /// A wrapper stopped the call.
    Stopped(CallStopped),
    /// The wrapper stopped the reply at its head.
    ReplyStopped(CallStopped),
    /// The endpoint replied with a redirect that the wrapped call cannot follow.
    Redirect { provider: String, status: u16 },
    /// The request could not be built or sent.
    Transport(reqwest::Error),
}

impl From<SendError> for ProviderError {
    fn from(error: SendError) -> Self {
        match error {
            SendError::Stopped(stopped) => Self::CallStopped {
                provider: stopped.provider,
                reason: stopped.reason,
                sent: false,
            },
            SendError::ReplyStopped(stopped) => stopped.into(),
            SendError::Redirect { provider, status } => Self::Redirect { provider, status },
            SendError::Transport(error) => Self::StreamError(error.to_string()),
        }
    }
}

/// Send `request` for `provider`, through `wrapper` where there is one.
pub async fn send(
    wrapper: Option<&Arc<dyn CallWrapper>>,
    provider: &str,
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, SendError> {
    let Some(wrapper) = wrapper else {
        return request.send().await.map_err(SendError::Transport);
    };
    let stopped = |reason: &str| {
        SendError::Stopped(CallStopped {
            provider: provider.to_owned(),
            reason: reason.to_owned(),
        })
    };
    let (client, request) = request.build_split();
    let mut request = request.map_err(SendError::Transport)?;
    let body = match request.body() {
        None => Bytes::new(),
        Some(body) => Bytes::copy_from_slice(body.as_bytes().ok_or_else(|| {
            stopped("the request's body is not held in memory, so it cannot be handed to what stands around this provider's calls")
        })?),
    };
    let secrets = credential_values(&request);
    let masked_body = if secrets.is_empty() {
        body.clone()
    } else {
        redact(&body, &secrets, true).0.into()
    };
    let Admitted {
        body: replacement,
        headers: set,
        reply,
        watch,
    } = wrapper
        .before_send(OutgoingCall {
            attempt: crate::attribution::current_attempt(),
            provider: provider.to_owned(),
            method: request.method().clone(),
            url: endpoint_origin(request.url()),
            headers: visible_headers(request.headers(), &secrets),
            body: masked_body.clone(),
        })
        .await
        .map_err(SendError::Stopped)?;
    // From here the attempt has a watch to tell, whichever way it ends.
    let mut watched = Watched::new(watch);
    let replacement = replacement.filter(|replacement| *replacement != masked_body);
    let refused = if let Some((name, _)) = set.iter().find(|(name, value)| {
        protected_header(name)
            || value.is_sensitive()
            || request.headers().get_all(*name).iter().any(|original| {
                original.is_sensitive() || contains_credential(original.as_bytes(), &secrets)
            })
    }) {
        Some((
            "the wrapper tried to set a protected request header",
            RewriteTarget::RequestHeader(name.clone()),
        ))
    } else if replacement.is_some() && masked_body != body {
        Some((
            "the wrapper tried to rewrite a request body containing masked credentials",
            RewriteTarget::RequestBody,
        ))
    } else {
        None
    };
    if let Some((reason, target)) = refused {
        watched
            .over(EndCause::Refused {
                reason: reason.to_owned(),
                target,
            })
            .await;
        return Err(stopped(reason));
    }
    request.headers_mut().extend(set);
    if let Some(replacement) = &replacement {
        *request.body_mut() = Some(replacement.clone().into());
        request.headers_mut().remove(CONTENT_LENGTH);
    }
    let leaving = LeavingRequest {
        headers: visible_headers(request.headers(), &secrets),
        body_replaced: replacement.is_some(),
        body: replacement.unwrap_or(masked_body),
    };
    if let Err(stop) = watched.leaving(&leaving).await {
        watched.over(EndCause::Stopped(stop.reason.clone())).await;
        return Err(SendError::Stopped(stop));
    }
    watched.reach(Reached::Dispatch);
    let response = match client.execute(request).await {
        Ok(response) => response,
        Err(error) => {
            let error = error.without_url();
            watched.over(EndCause::Failed(error.to_string())).await;
            return Err(SendError::Transport(error));
        }
    };
    watched.reach(Reached::Reply);
    let response = if reply.is_some() || watched.is_watching() {
        read_ahead(response, reply, watched, secrets, provider.to_owned())
            .await
            .map_err(SendError::ReplyStopped)?
    } else {
        response
    };
    if response.status().is_redirection() {
        let status = response.status().as_u16();
        if response.extensions().get::<WrappedReply>().is_some() {
            crate::http::failure_text(response)
                .await
                .map_err(SendError::ReplyStopped)?;
        }
        return Err(SendError::Redirect {
            provider: provider.to_owned(),
            status,
        });
    }
    Ok(response)
}

/// The wrapper's stop behind an error an adapter met reading a reply, where
/// that is what ended the reply.
pub fn stopped_in(error: &reqwest::Error) -> Option<CallStopped> {
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(stopped) = cause.downcast_ref::<CallStopped>() {
            return Some(stopped.clone());
        }
        source = cause.source();
    }
    None
}

fn endpoint_origin(url: &reqwest::Url) -> reqwest::Url {
    let mut url = url.clone();
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_path("/");
    url.set_query(None);
    url.set_fragment(None);
    url
}

fn credential_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "x-goog-api-key"
            | "api-key"
    )
}

fn protected_header(name: &HeaderName) -> bool {
    credential_header(name)
        || matches!(
            name.as_str(),
            "host"
                | "forwarded"
                | "connection"
                | "content-length"
                | "transfer-encoding"
                | "upgrade"
                | "te"
                | "trailer"
                | "proxy-connection"
                | "expect"
                | "x-original-url"
                | "x-original-host"
                | "x-rewrite-url"
                | "x-http-method-override"
        )
        || name.as_str().starts_with("x-forwarded-")
}

fn credential_values(request: &reqwest::Request) -> Vec<Bytes> {
    let mut secrets = Vec::new();
    for (name, value) in request.headers() {
        if value.is_sensitive() || credential_header(name) {
            let value = value.as_bytes();
            secrets.push(Bytes::copy_from_slice(value));
            if name == reqwest::header::AUTHORIZATION
                && let Some(token) = value.splitn(2, |byte| *byte == b' ').nth(1)
            {
                secrets.push(Bytes::copy_from_slice(token));
            }
        }
    }
    for part in [Some(request.url().username()), request.url().password()]
        .into_iter()
        .flatten()
    {
        secrets.push(Bytes::copy_from_slice(part.as_bytes()));
    }
    secrets.retain(|secret| !secret.is_empty());
    secrets.sort_unstable_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets
}

fn contains_credential(bytes: &[u8], secrets: &[Bytes]) -> bool {
    secrets.iter().any(|secret| {
        bytes
            .windows(secret.len())
            .any(|window| window == secret.as_ref())
    })
}

fn visible_headers(headers: &HeaderMap, secrets: &[Bytes]) -> HeaderMap {
    let mut visible = HeaderMap::new();
    for (name, value) in headers {
        if !value.is_sensitive()
            && !credential_header(name)
            && let Ok(value) = HeaderValue::from_bytes(&redact(value.as_bytes(), secrets, true).0)
        {
            visible.append(name, value);
        }
    }
    visible
}

/// Replace complete credential matches and retain a possible partial match
/// at the end of a network chunk until the next read.
fn redact(bytes: &[u8], secrets: &[Bytes], end: bool) -> (Vec<u8>, usize) {
    let mut output = Vec::with_capacity(bytes.len());
    let marker = b"REDACTED";
    let marker = if contains_credential(marker, secrets) {
        &[][..]
    } else {
        marker.as_slice()
    };
    let mut consumed = 0;
    while consumed < bytes.len() {
        let remaining = &bytes[consumed..];
        match secrets
            .iter()
            .find(|secret| remaining.starts_with(secret) || (!end && secret.starts_with(remaining)))
        {
            Some(secret) if remaining.len() < secret.len() => break,
            Some(secret) => {
                output.extend_from_slice(marker);
                consumed += secret.len();
            }
            None => {
                output.push(bytes[consumed]);
                consumed += 1;
            }
        }
    }
    (output, consumed)
}

#[derive(Clone)]
pub(crate) struct WrappedReply;

/// `response` with `reader`, where there is one, between the endpoint and
/// whoever reads it, and with `watched` told how the reading ends. With no
/// reader the bytes pass as they arrive and the reply is not a wrapped one.
async fn read_ahead(
    response: reqwest::Response,
    mut reader: Option<Box<dyn ReplyReader>>,
    mut watched: Watched,
    secrets: Vec<Bytes>,
    provider: String,
) -> Result<reqwest::Response, CallStopped> {
    let status = response.status();
    let mut headers = response.headers().clone();
    let first = match &mut reader {
        Some(reader) => match reader
            .head(status, &visible_headers(&headers, &secrets))
            .await
        {
            Ok(first) => match reader.part_accepted().await {
                Ok(()) => first,
                Err(stop) => {
                    watched.over(EndCause::Stopped(stop.reason.clone())).await;
                    return Err(stop);
                }
            },
            Err(stop) => {
                watched.over(EndCause::Stopped(stop.reason.clone())).await;
                return Err(stop);
            }
        },
        None => Bytes::new(),
    };
    let wrapped = reader.is_some();
    if wrapped {
        // The body's length is the reader's to decide from here.
        headers.remove(CONTENT_LENGTH);
    }

    let body = futures::stream::try_unfold(
        ReplyBody {
            reading: if first.is_empty() {
                Reading::Body
            } else {
                Reading::Head(first)
            },
            upstream: response.bytes_stream().boxed(),
            reader,
            watched,
            secrets,
            pending: bytes::BytesMut::new(),
            provider,
        },
        |mut reply| async move { Ok::<_, Failure>(reply.next().await?.map(|bytes| (bytes, reply))) },
    );
    let mut passed = http::Response::new(reqwest::Body::wrap_stream(body));
    if wrapped {
        passed.extensions_mut().insert(WrappedReply);
    }
    *passed.status_mut() = status;
    *passed.headers_mut() = headers;
    Ok(reqwest::Response::from(passed))
}

/// Where the reading of a reply's body has got to.
enum Reading {
    /// What the reader answered to the head is still to be passed on.
    Head(Bytes),
    Body,
    Ended,
}

/// What ends a reply's body short of its end, as the adapter is given it.
type Failure = Box<dyn std::error::Error + Send + Sync>;

/// One reply's body as the adapter reads it. Dropped before its end,
/// `watched` tells the watch that whoever read it let go.
struct ReplyBody {
    reading: Reading,
    upstream: futures::stream::BoxStream<'static, reqwest::Result<Bytes>>,
    reader: Option<Box<dyn ReplyReader>>,
    watched: Watched,
    secrets: Vec<Bytes>,
    pending: bytes::BytesMut,
    provider: String,
}

impl ReplyBody {
    /// The bytes the adapter reads next, or `None` at the body's end.
    /// Whatever ends the reading here is told to the watch first.
    async fn next(&mut self) -> Result<Option<Bytes>, Failure> {
        match std::mem::replace(&mut self.reading, Reading::Body) {
            Reading::Head(first) => Ok(Some(first)),
            Reading::Body => match self.upstream.next().await {
                Some(Ok(bytes)) => match self.part(bytes, false).await {
                    Ok(bytes) => Ok(Some(bytes)),
                    Err(halt) => Err(self.halted(halt).await),
                },
                Some(Err(error)) => {
                    let error = error.without_url();
                    self.watched.over(EndCause::Failed(error.to_string())).await;
                    Err(Failure::from(error))
                }
                None => {
                    self.reading = Reading::Ended;
                    let tail = match self.end().await {
                        Ok(tail) => tail,
                        Err(halt) => return Err(self.halted(halt).await),
                    };
                    self.watched.over(EndCause::ReplyEnded).await;
                    Ok((!tail.is_empty()).then_some(tail))
                }
            },
            Reading::Ended => {
                self.reading = Reading::Ended;
                Ok(None)
            }
        }
    }

    /// What the adapter reads for `bytes` of the body.
    async fn part(&mut self, bytes: Bytes, end: bool) -> Result<Bytes, Halt> {
        let Some(reader) = &mut self.reader else {
            return Ok(bytes);
        };
        if self.secrets.is_empty() {
            let passed = reader.body(bytes).await.map_err(Halt::Stopped)?;
            reader.part_accepted().await.map_err(Halt::Stopped)?;
            return Ok(passed);
        }
        self.pending.extend_from_slice(&bytes);
        read_body_part(
            reader.as_mut(),
            &mut self.pending,
            &self.secrets,
            end,
            &self.provider,
        )
        .await
    }

    /// What the adapter reads at the body's end: what was held back for a
    /// credential that might have continued, then what the reader still
    /// held.
    async fn end(&mut self) -> Result<Bytes, Halt> {
        if self.reader.is_none() {
            return Ok(Bytes::new());
        }
        let mut tail = bytes::BytesMut::new();
        if !self.secrets.is_empty() {
            tail.extend_from_slice(&self.part(Bytes::new(), true).await?);
        }
        if let Some(reader) = &mut self.reader {
            tail.extend_from_slice(&reader.end().await.map_err(Halt::Stopped)?);
            reader.part_accepted().await.map_err(Halt::Stopped)?;
        }
        Ok(tail.freeze())
    }

    async fn halted(&mut self, halt: Halt) -> Failure {
        let (cause, stop) = match halt {
            Halt::Stopped(stop) => (EndCause::Stopped(stop.reason.clone()), stop),
            Halt::Refused(stop) => (
                EndCause::Refused {
                    reason: stop.reason.clone(),
                    target: RewriteTarget::ReplyBody,
                },
                stop,
            ),
        };
        self.watched.over(cause).await;
        Failure::from(stop)
    }
}

/// Why a reply's reading stopped part-way.
#[derive(Debug)]
enum Halt {
    /// The reader stopped it.
    Stopped(CallStopped),
    /// The transport refused what the reader answered.
    Refused(CallStopped),
}

/// Return the original bytes when the reader accepts its masked view.
async fn read_body_part(
    reader: &mut dyn ReplyReader,
    pending: &mut bytes::BytesMut,
    secrets: &[Bytes],
    end: bool,
    provider: &str,
) -> Result<Bytes, Halt> {
    let (visible, consumed) = redact(pending, secrets, end);
    if consumed == 0 {
        return Ok(Bytes::new());
    }
    let original = pending.split_to(consumed).freeze();
    let visible = Bytes::from(visible);
    let replacement = reader.body(visible.clone()).await.map_err(Halt::Stopped)?;
    if replacement != visible && original != visible {
        return Err(Halt::Refused(CallStopped {
            provider: provider.to_owned(),
            reason: "the wrapper tried to rewrite a reply part containing masked credentials"
                .into(),
        }));
    }
    reader.part_accepted().await.map_err(Halt::Stopped)?;
    Ok(if replacement == visible {
        original
    } else {
        replacement
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A local endpoint that answers one request with `reply` and hands
    /// back the request as it arrived, head and body.
    pub(super) fn serve_once(reply: &'static str) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (received, request) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut head = String::new();
            let mut content_length = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = length.trim().parse::<usize>().unwrap();
                }
                head.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0; content_length];
            reader.read_exact(&mut body).unwrap();
            drop(reader);
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len(),
            )
            .unwrap();
            let _ = received.send(head + &String::from_utf8_lossy(&body));
        });
        (base_url, request)
    }

    /// Stops a request bearing `x-stop`; otherwise sends its body
    /// reversed under a header of its own and upper-cases the reply.
    #[derive(Debug)]
    struct Sealing;

    struct UpperCasing;

    #[async_trait]
    impl CallWrapper for Sealing {
        async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
            assert!(
                !call.headers.contains_key(reqwest::header::AUTHORIZATION),
                "{call:?}"
            );
            assert!(!call.headers.contains_key("x-goog-api-key"), "{call:?}");
            assert!(call.url.username().is_empty() && call.url.password().is_none());
            assert_eq!(call.url.path(), "/");
            assert!(call.url.query().is_none());
            if call.headers.contains_key("x-stop") {
                return Err(CallStopped {
                    provider: call.provider,
                    reason: "The request asked to stop.".to_owned(),
                });
            }
            let mut headers = HeaderMap::new();
            headers.insert("x-sealed", "1".parse().expect("header value"));
            Ok(Admitted {
                body: Some(call.body.iter().rev().copied().collect()),
                headers,
                reply: Some(Box::new(UpperCasing)),
                ..Admitted::default()
            })
        }
    }

    #[async_trait]
    impl ReplyReader for UpperCasing {
        async fn head(
            &mut self,
            status: reqwest::StatusCode,
            _headers: &HeaderMap,
        ) -> Result<Bytes, CallStopped> {
            assert_eq!(status, reqwest::StatusCode::OK);
            Ok(Bytes::new())
        }
        async fn body(&mut self, bytes: Bytes) -> Result<Bytes, CallStopped> {
            Ok(bytes.to_ascii_uppercase().into())
        }
        async fn end(&mut self) -> Result<Bytes, CallStopped> {
            Ok(Bytes::from_static(b"!"))
        }
    }

    pub(super) fn request(base_url: &str, path: &str) -> reqwest::RequestBuilder {
        let mut key = reqwest::header::HeaderValue::from_static("key");
        key.set_sensitive(true);
        reqwest::Client::new()
            .post(format!("{base_url}{path}"))
            .bearer_auth("key")
            .header("x-goog-api-key", key)
            .body("abc")
    }

    #[tokio::test]
    async fn a_wrapper_changes_the_bytes_sent_and_reads_the_reply_first() {
        let (base_url, received) = serve_once("hello");
        let wrapper: Arc<dyn CallWrapper> = Arc::new(Sealing);

        let response = send(
            Some(&wrapper),
            "hosted",
            request(&base_url, "/path-key?token=query-key"),
        )
        .await
        .expect("sent");
        assert_eq!(response.text().await.expect("reply"), "HELLO!");

        let received = received.recv().expect("request");
        assert!(received.starts_with("POST /path-key?token=query-key "));
        assert!(received.ends_with("cba"), "{received}");
        assert!(received.contains("x-sealed: 1\r\n"), "{received}");
        assert!(
            received.contains("authorization: Bearer key\r\n"),
            "{received}"
        );
    }

    /// Lets every request go and stops its reply at the first body bytes.
    #[derive(Debug)]
    struct RefusingReplies;

    #[async_trait]
    impl CallWrapper for RefusingReplies {
        async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
            Ok(Admitted {
                reply: Some(Box::new(Refusing(call.provider))),
                ..Admitted::default()
            })
        }
    }

    struct Refusing(String);

    #[async_trait]
    impl ReplyReader for Refusing {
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
                reason: "The reply was not sealed.".to_owned(),
            })
        }
        async fn end(&mut self) -> Result<Bytes, CallStopped> {
            Ok(Bytes::new())
        }
    }

    #[tokio::test]
    async fn a_reply_stopped_part_way_ends_on_the_wrappers_reason() {
        let (base_url, _received) = serve_once("hello");
        let wrapper: Arc<dyn CallWrapper> = Arc::new(RefusingReplies);
        let response = send(Some(&wrapper), "hosted", request(&base_url, "/sealed"))
            .await
            .expect("sent");
        let error = response.text().await.expect_err("the reply is stopped");
        assert_eq!(
            stopped_in(&error),
            Some(CallStopped {
                provider: "hosted".to_owned(),
                reason: "The reply was not sealed.".to_owned(),
            })
        );
    }

    #[tokio::test]
    async fn a_stopped_call_sends_nothing_and_is_not_retriable() {
        let wrapper: Arc<dyn CallWrapper> = Arc::new(Sealing);
        // Nothing listens here: a request that left would fail as transport.
        let error = send(
            Some(&wrapper),
            "hosted",
            request("http://user:pass@127.0.0.1:9", "/open").header("x-stop", "1"),
        )
        .await
        .expect_err("stopped");
        let error = ProviderError::from(error);
        assert!(
            matches!(&error, ProviderError::CallStopped { provider, reason, sent: false }
                if provider == "hosted" && reason == "The request asked to stop."),
            "{error}"
        );
        assert!(!error.is_retriable());
    }

    #[derive(Debug)]
    struct SetHeader(&'static str);

    #[async_trait]
    impl CallWrapper for SetHeader {
        async fn before_send(&self, _call: OutgoingCall) -> Result<Admitted, CallStopped> {
            let mut headers = HeaderMap::new();
            headers.insert(self.0, HeaderValue::from_static("replacement"));
            Ok(Admitted {
                headers,
                ..Admitted::default()
            })
        }
    }

    #[tokio::test]
    async fn credential_and_authority_headers_cannot_be_rewritten() {
        for header in [
            "authorization",
            "x-api-key",
            "x-goog-api-key",
            "host",
            "x-forwarded-host",
        ] {
            let wrapper: Arc<dyn CallWrapper> = Arc::new(SetHeader(header));
            let error = send(Some(&wrapper), "hosted", request("http://127.0.0.1:9", "/"))
                .await
                .expect_err("a protected rewrite stops before transport");
            assert!(
                matches!(
                    ProviderError::from(error),
                    ProviderError::CallStopped { sent: false, .. }
                ),
                "{header}"
            );
        }
    }

    #[tokio::test]
    async fn rewriting_a_header_with_a_masked_value_stops_before_send() {
        let wrapper: Arc<dyn CallWrapper> = Arc::new(SetHeader("x-note"));
        let error = send(
            Some(&wrapper),
            "hosted",
            reqwest::Client::new()
                .post("http://127.0.0.1:9")
                .header("x-goog-api-key", "EMPTY")
                .header("x-note", "say EMPTY"),
        )
        .await
        .expect_err("stopped before transport");
        assert!(
            matches!(ProviderError::from(error), ProviderError::CallStopped {
            sent: false, reason, ..
        } if reason.contains("protected request header"))
        );
    }

    #[derive(Debug)]
    struct InspectMasked {
        rewrite: bool,
    }

    #[async_trait]
    impl CallWrapper for InspectMasked {
        async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
            assert_eq!(call.body, "say REDACTED");
            assert_eq!(call.headers["x-test"], "say REDACTED");
            let body = if self.rewrite {
                Bytes::from_static(b"please say REDACTED")
            } else {
                call.body
            };
            Ok(Admitted {
                body: Some(body),
                reply: Some(Box::new(EchoMasked)),
                ..Admitted::default()
            })
        }
    }

    struct EchoMasked;

    #[async_trait]
    impl ReplyReader for EchoMasked {
        async fn head(
            &mut self,
            _: reqwest::StatusCode,
            _: &HeaderMap,
        ) -> Result<Bytes, CallStopped> {
            Ok(Bytes::new())
        }
        async fn body(&mut self, bytes: Bytes) -> Result<Bytes, CallStopped> {
            assert!(!bytes.windows(b"ollama".len()).any(|part| part == b"ollama"));
            Ok(bytes)
        }
        async fn end(&mut self) -> Result<Bytes, CallStopped> {
            Ok(Bytes::new())
        }
    }

    #[tokio::test]
    async fn accepting_the_masked_request_and_reply_preserves_the_original_bytes() {
        let (base_url, received) = serve_once("echoed ollama");
        let wrapper: Arc<dyn CallWrapper> = Arc::new(InspectMasked { rewrite: false });
        let response = send(
            Some(&wrapper),
            "hosted",
            reqwest::Client::new()
                .post(base_url)
                .bearer_auth("ollama")
                .header("x-test", "say ollama")
                .body("say ollama"),
        )
        .await
        .expect("sent");
        assert_eq!(response.text().await.expect("reply"), "echoed ollama");
        let received = received.recv().expect("request");
        assert!(received.contains("x-test: say ollama\r\n"));
        assert!(received.ends_with("say ollama"));
    }

    #[tokio::test]
    async fn a_changed_request_body_cannot_send_its_masked_view() {
        let wrapper: Arc<dyn CallWrapper> = Arc::new(InspectMasked { rewrite: true });
        let error = send(
            Some(&wrapper),
            "hosted",
            reqwest::Client::new()
                .post("http://127.0.0.1:9")
                .header("x-api-key", "ollama")
                .header("x-test", "say ollama")
                .body("say ollama"),
        )
        .await
        .expect_err("stopped before transport");
        assert!(
            matches!(ProviderError::from(error), ProviderError::CallStopped { sent: false, reason, .. }
            if reason.contains("request body containing masked credentials"))
        );
    }

    #[tokio::test]
    async fn a_masked_reply_preserves_a_credential_split_across_reads() {
        let secrets = [Bytes::from_static(b"ollama")];
        let mut pending = bytes::BytesMut::from(&b"echoed olla"[..]);
        let mut reader = EchoMasked;
        assert_eq!(
            read_body_part(&mut reader, &mut pending, &secrets, false, "test")
                .await
                .unwrap(),
            "echoed "
        );
        assert_eq!(&pending[..], b"olla");
        pending.extend_from_slice(b"ma");
        assert_eq!(
            read_body_part(&mut reader, &mut pending, &secrets, false, "test")
                .await
                .unwrap(),
            "ollama"
        );
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn a_changed_reply_part_cannot_pass_on_its_masked_view() {
        let (base_url, _received) = serve_once("echoed key");
        let wrapper: Arc<dyn CallWrapper> = Arc::new(Sealing);
        let response = send(Some(&wrapper), "hosted", request(&base_url, "/"))
            .await
            .expect("sent");
        let error = response
            .text()
            .await
            .expect_err("a masked part cannot be rewritten");
        assert!(stopped_in(&error).is_some_and(|stop| {
            stop.reason
                .contains("reply part containing masked credentials")
        }));
    }

    #[tokio::test]
    async fn provider_headers_are_visible_before_the_request_leaves() {
        #[derive(Debug)]
        struct CheckHeaders;
        #[async_trait]
        impl CallWrapper for CheckHeaders {
            async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
                assert_eq!(call.headers["anthropic-version"], "2023-06-01");
                assert!(!call.headers.contains_key("x-api-key"));
                Ok(Admitted::default())
            }
        }

        let (base_url, received) = serve_once("{}");
        let headers = [
            (
                HeaderName::from_static("anthropic-version"),
                HeaderValue::from_static("2023-06-01"),
            ),
            (
                HeaderName::from_static("x-api-key"),
                HeaderValue::from_static("key"),
            ),
        ]
        .into_iter()
        .collect();
        let client = crate::http::HttpClient::new(
            "hosted",
            base_url,
            headers,
            false,
            Some(Arc::new(CheckHeaders)),
        )
        .expect("client");
        let _: serde_json::Value = client
            .post_json("/", &serde_json::json!({}))
            .await
            .expect("sent");
        let received = received.recv().expect("request");
        assert!(received.contains("anthropic-version: 2023-06-01\r\n"));
        assert!(received.contains("x-api-key: key\r\n"));
    }
}
