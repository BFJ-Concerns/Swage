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
//! bytes as it arrives, and its end.
//!
//! The adapter above sees none of this. It is handed a `reqwest::Response`
//! either way, whose body is what the reader passed on, so everything that
//! reads a reply — JSON, text, an event stream — reads a wrapped one
//! unchanged. Retry, failover and the circuit breaker sit above the
//! adapters, so a wrapper is asked once for each attempt, about the request
//! that attempt sends.
//!
//! # What a wrapper is handed
//!
//! The address without a user name, password or fragment, the method, the
//! body, and the headers the request itself carries, without the
//! provider's credential:
//!
//! - a credential an adapter sets as a default header of its client
//!   (`HttpClient`) is added as the request is executed and is never part
//!   of the request [`send`] reads;
//! - a credential an adapter sets on the request is withheld where it is an
//!   `Authorization`, `Proxy-Authorization` or `Cookie` header, or its value
//!   is marked sensitive (`HeaderValue::set_sensitive`). An adapter that
//!   carries its credential under any other name marks the value, as the
//!   Google adapter does.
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

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use reqwest::header::{AUTHORIZATION, CONTENT_LENGTH, COOKIE, HeaderMap, PROXY_AUTHORIZATION};
use swage_core::ProviderError;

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
    /// The provider the request is for, by its configured id; the adapter's
    /// own name where the configuration gives none.
    pub provider: String,
    pub method: reqwest::Method,
    /// Where the request goes, without a user name, password or fragment.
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
    /// The next bytes of the body, cut wherever the network cut them.
    async fn body(&mut self, bytes: Bytes) -> Result<Bytes, CallStopped>;
    /// The body has ended; what the reader still holds goes on from here.
    async fn end(&mut self) -> Result<Bytes, CallStopped>;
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
        }
    }
}

/// Why [`send`] returned no reply.
#[derive(Debug)]
pub enum SendError {
    /// A wrapper stopped the call.
    Stopped(CallStopped),
    /// The request could not be built or sent.
    Transport(reqwest::Error),
}

impl From<SendError> for ProviderError {
    fn from(error: SendError) -> Self {
        match error {
            SendError::Stopped(stopped) => stopped.into(),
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
    let admitted = wrapper
        .before_send(OutgoingCall {
            provider: provider.to_owned(),
            method: request.method().clone(),
            url: without_credentials(request.url()),
            headers: without_credential_headers(request.headers()),
            body,
        })
        .await
        .map_err(SendError::Stopped)?;
    if let Some(body) = admitted.body {
        *request.body_mut() = Some(body.into());
    }
    let mut name = None;
    for (next, value) in admitted.headers {
        // A repeated value of one name arrives without the name.
        name = next.or(name);
        if let Some(name) = &name {
            request.headers_mut().insert(name, value);
        }
    }
    let response = client
        .execute(request)
        .await
        .map_err(SendError::Transport)?;
    match admitted.reply {
        None => Ok(response),
        Some(reader) => read_ahead(response, reader)
            .await
            .map_err(SendError::Stopped),
    }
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

fn without_credentials(url: &reqwest::Url) -> reqwest::Url {
    let mut url = url.clone();
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_fragment(None);
    url
}

fn without_credential_headers(headers: &HeaderMap) -> HeaderMap {
    headers
        .iter()
        .filter(|(name, value)| {
            !value.is_sensitive() && ![AUTHORIZATION, PROXY_AUTHORIZATION, COOKIE].contains(*name)
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// `response` with `reader` between the endpoint and whoever reads it.
async fn read_ahead(
    response: reqwest::Response,
    mut reader: Box<dyn ReplyReader>,
) -> Result<reqwest::Response, CallStopped> {
    let status = response.status();
    let mut headers = response.headers().clone();
    let first = reader.head(status, &headers).await?;
    // The body's length is the reader's to decide from here.
    headers.remove(CONTENT_LENGTH);

    enum Reading {
        Head(Bytes),
        Body,
        Ended,
    }
    let upstream = response.bytes_stream().boxed();
    let body = futures::stream::try_unfold(
        (Reading::Head(first), upstream, reader),
        |(reading, mut upstream, mut reader)| async move {
            type Failure = Box<dyn std::error::Error + Send + Sync>;
            let (bytes, next) = match reading {
                Reading::Head(first) => (first, Reading::Body),
                Reading::Body => match upstream.next().await {
                    Some(Ok(bytes)) => (reader.body(bytes).await?, Reading::Body),
                    Some(Err(error)) => return Err(Failure::from(error)),
                    None => (reader.end().await?, Reading::Ended),
                },
                Reading::Ended => return Ok(None),
            };
            Ok::<_, Failure>(Some((bytes, (next, upstream, reader))))
        },
    );
    let mut wrapped = http::Response::new(reqwest::Body::wrap_stream(body));
    *wrapped.status_mut() = status;
    *wrapped.headers_mut() = headers;
    Ok(reqwest::Response::from(wrapped))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A local endpoint that answers one request with `reply` and hands
    /// back the request as it arrived, head and body.
    fn serve_once(reply: &'static str) -> (String, std::sync::mpsc::Receiver<String>) {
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

    /// Stops a request to anything but `/sealed`; otherwise sends its body
    /// reversed under a header of its own and upper-cases the reply.
    #[derive(Debug)]
    struct Sealing;

    struct UpperCasing;

    #[async_trait]
    impl CallWrapper for Sealing {
        async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
            assert!(!call.headers.contains_key(AUTHORIZATION), "{call:?}");
            assert!(!call.headers.contains_key("x-goog-api-key"), "{call:?}");
            assert!(call.url.username().is_empty() && call.url.password().is_none());
            if call.url.path() != "/sealed" {
                return Err(CallStopped {
                    provider: call.provider,
                    reason: "This address is not one requests are sealed for.".to_owned(),
                });
            }
            let mut headers = HeaderMap::new();
            headers.insert("x-sealed", "1".parse().expect("header value"));
            Ok(Admitted {
                body: Some(call.body.iter().rev().copied().collect()),
                headers,
                reply: Some(Box::new(UpperCasing)),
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

    fn request(base_url: &str, path: &str) -> reqwest::RequestBuilder {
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

        let response = send(Some(&wrapper), "hosted", request(&base_url, "/sealed"))
            .await
            .expect("sent");
        assert_eq!(response.text().await.expect("reply"), "HELLO!");

        let received = received.recv().expect("request");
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
            request("http://user:pass@127.0.0.1:9", "/open"),
        )
        .await
        .expect_err("stopped");
        let error = ProviderError::from(error);
        assert!(
            matches!(&error, ProviderError::CallStopped { provider, reason }
                if provider == "hosted" && reason.contains("not one requests are sealed for")),
            "{error}"
        );
        assert!(!error.is_retriable());
    }
}
