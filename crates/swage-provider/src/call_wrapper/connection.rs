//! The connection a wrapped call leaves on.
//!
//! Under a wrapper the transport opens the connection to a request's
//! endpoint itself ([`HeldConnection::open`]), before the wrapper is asked,
//! so that the wrapper is asked about the peer the request will reach
//! ([`HeldConnection::peer`]) and can be handed what that peer publishes
//! about itself ([`HeldConnection::read`]). A request the wrapper lets go
//! is then written to that connection ([`HeldConnection::send`]) and to no
//! other: a held connection carries one request, and one that can no
//! longer take it fails the attempt with nothing sent. Nothing here opens a
//! second connection for an attempt, follows a redirect, or sends a request
//! again; an attempt after this one opens its own connection and asks the
//! wrapper afresh.
//!
//! A `reqwest::Client` chooses its connection after it is handed a request
//! and says nothing of the one it chose, which is why a wrapped call does
//! not go through one. The adapter still builds its request with its
//! client; under a wrapper the client sends nothing.
//!
//! # What does not reach a held connection
//!
//! A held connection takes nothing from the client the request was built
//! with. It keeps bounds of its own in their place: a connection made and
//! secured within the call's limit, no read of the reply waiting
//! longer than [`READ_IDLE_LIMIT`], the bound a streaming provider client
//! sets, and the whole reply within a timeout set on the request itself.
//! A timeout set on the client alone binds only what that client sends, and
//! so does a proxy the environment names: a wrapped call goes to its
//! endpoint directly. The request and its reply go on HTTP/1.1 alone,
//! where an unwrapped provider client offers HTTP/2 first.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::client::conn::http1::SendRequest;
use reqwest::header::{ACCEPT, HOST, HeaderMap, HeaderValue};
use swage_outbound_tls::{ConnectError, connect_failure_in_words};
use swage_protocol::plugin::provider_call::PeerConnection;
use tokio::net::TcpStream;

#[cfg(test)]
mod tests;
mod tls;

/// The longest the transport waits for an endpoint's answer to one
/// [`HeldConnection::read`].
const EVIDENCE_TIME_LIMIT: Duration = Duration::from_secs(10);

/// The longest answer [`HeldConnection::read`] hands on; a longer one fails
/// the read.
const EVIDENCE_BYTE_LIMIT: usize = 1024 * 1024;

/// The longest the transport waits for a connection to be made and, over
/// TLS, secured. A client the request was built with sets no such bound,
/// and the system's own for an unanswered connection is longer than any
/// person waits for a reply to start.
pub(super) const OPENING_TIME_LIMIT: Duration = Duration::from_secs(30);

/// The longest a held connection waits for the next of a reply's bytes, the
/// bound a provider client that streams sets between reads.
const READ_IDLE_LIMIT: Duration = crate::http::READ_IDLE_LIMIT;

/// How the peer of a wrapped call is verified, as every outbound client's
/// is: what stands around the calls says which
/// ([`CallWrapper::peer_trust`](super::CallWrapper::peer_trust)).
pub use swage_outbound_tls::PeerTrust;

/// An open connection to a provider's endpoint that has carried no request
/// yet: the one the request of this attempt leaves on.
///
/// A wrapper is handed a clone with the request it is asked about. It can
/// say who the peer is and read what the endpoint publishes; only the
/// transport can send the request.
#[derive(Clone)]
pub struct HeldConnection {
    peer: Arc<PeerConnection>,
    /// The endpoint's host, with its port where that is not the scheme's
    /// own: what a request on the connection names as its host.
    authority: HeaderValue,
    /// Taken as the request is sent, so nothing follows it.
    sender: Arc<tokio::sync::Mutex<Option<SendRequest<reqwest::Body>>>>,
    /// The task reading and writing the connection, which [`Self::close`]
    /// ends whoever holds a clone.
    driver: tokio::task::AbortHandle,
}

impl fmt::Debug for HeldConnection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HeldConnection")
            .field("peer", &self.peer)
            .finish_non_exhaustive()
    }
}

/// What an endpoint answered to one [`HeldConnection::read`].
#[derive(Debug, Clone)]
pub struct Published {
    pub status: reqwest::StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

/// A held connection could not be opened, read from, or sent on. The
/// message names the endpoint by host and port alone, so it carries
/// nothing of the address's path, query or user information. The
/// transport names the request's URL, masked, beside it in `url`, which
/// the error's text ends with; [`Self::without_url`] is the text without
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionError {
    pub stage: ConnectionStage,
    pub message: String,
    pub url: Option<String>,
}

impl fmt::Display for ConnectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)?;
        if let Some(url) = &self.url {
            write!(f, " for url ({url})")?;
        }
        Ok(())
    }
}

impl std::error::Error for ConnectionError {}

/// Where a held connection failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionStage {
    /// The endpoint could not be reached, or its peer could not be
    /// verified: no wrapper was asked and nothing was sent.
    Opening,
    /// The endpoint gave no usable answer to a read of what it publishes:
    /// nothing of the request was sent.
    Evidence,
    /// The connection would no longer take the request once the wrapper
    /// had let it go: nothing of the request was sent.
    Sending,
    /// The request was handed to the connection and no reply's head came
    /// back: some or all of it may have left.
    Exchange,
}

impl ConnectionError {
    fn at(stage: ConnectionStage, endpoint: &HeaderValue, what: impl fmt::Display) -> Self {
        Self {
            stage,
            message: format!(
                "the connection to {} {what}",
                endpoint.to_str().unwrap_or("the provider's endpoint")
            ),
            url: None,
        }
    }

    /// What failed, naming the endpoint by host and port alone, for a
    /// caller that may not show the request's URL.
    pub fn without_url(&self) -> &str {
        &self.message
    }

    /// Whether any of the request may have left the machine.
    pub fn request_left(&self) -> bool {
        self.stage == ConnectionStage::Exchange
    }
}

impl HeldConnection {
    /// Open a connection to the scheme, host and port of `endpoint`, with
    /// its peer verified as `trust` says, `within` this long, and nothing
    /// sent on it.
    ///
    /// A plain `http` endpoint is connected to and described by the address
    /// reached alone. An `https` endpoint's session is made as every
    /// `reqwest` client's is, offering HTTP/1.1 alone, and its peer is
    /// verified for the endpoint's host name as a client's is
    /// ([`PeerTrust`]). Each value of its description is
    /// specified where it is declared
    /// (`swage_protocol::plugin::provider_call::TlsSession`).
    pub(super) async fn open(
        endpoint: &reqwest::Url,
        trust: &PeerTrust,
        within: Duration,
    ) -> Result<Self, ConnectionError> {
        let authority = authority(endpoint);
        let failed = |what: &dyn fmt::Display| {
            ConnectionError::at(ConnectionStage::Opening, &authority, what)
        };
        let (Some(host), Some(port)) = (endpoint.host_str(), endpoint.port_or_known_default())
        else {
            return Err(failed(&"has no host to be made to"));
        };
        let host = host.trim_matches(['[', ']']);
        let secured = match endpoint.scheme() {
            "http" => false,
            "https" => true,
            other => return Err(failed(&format_args!("cannot be made over '{other}'"))),
        };
        // The connector first: a machine that cannot verify a peer
        // opens no connection to one.
        let tls = if secured {
            Some(tls::connector(trust).map_err(|error| failed(&error))?)
        } else {
            None
        };
        let unopened =
            |error: &dyn fmt::Display| failed(&format_args!("could not be opened: {error}"));
        let undialled = |error: &std::io::Error| unopened(&connect_failure_in_words(error));
        let dial = || TcpStream::connect((host, port));
        let opening = async {
            match tls {
                None => {
                    let stream = dial().await.map_err(|error| undialled(&error))?;
                    let address = stream.peer_addr().map_err(|error| unopened(&error))?;
                    let (sender, driver) = drive(stream).await.map_err(|error| unopened(&error))?;
                    Ok((sender, driver, address, None))
                }
                Some(connector) => {
                    let unsecured = |error: &dyn fmt::Display| {
                        failed(&format_args!("could not be secured: {error}"))
                    };
                    let stream =
                        connector
                            .connect(host, port, dial)
                            .await
                            .map_err(|error| match error {
                                ConnectError::Dial(error) => undialled(&error),
                                error => unsecured(&error.in_words()),
                            })?;
                    let address = stream
                        .get_ref()
                        .peer_addr()
                        .map_err(|error| unopened(&error))?;
                    let session = tls::describe(&stream).map_err(|error| unsecured(&error))?;
                    let (sender, driver) = drive(stream).await.map_err(|error| unopened(&error))?;
                    Ok((sender, driver, address, Some(session)))
                }
            }
        };
        let (sender, driver, address, tls) =
            tokio::time::timeout(within, opening).await.map_err(|_| {
                failed(&format_args!(
                    "was not made within {} seconds",
                    within.as_secs()
                ))
            })??;
        Ok(Self {
            peer: Arc::new(PeerConnection {
                address: address.to_string(),
                tls,
            }),
            authority,
            sender: Arc::new(tokio::sync::Mutex::new(Some(sender))),
            driver,
        })
    }

    /// Close the connection, whoever else holds it: a request not yet sent
    /// on it never is, and a read on it fails. The transport closes a
    /// connection whose request does not leave on it, so a wrapper that
    /// keeps the call it was handed keeps no connection open with it.
    pub(super) fn close(&self) {
        self.driver.abort();
    }

    /// Who the connection reached.
    pub fn peer(&self) -> &PeerConnection {
        &self.peer
    }

    /// Read `path` from the endpoint over this connection, before its
    /// request leaves: a `GET` with no credential, no body, and no header
    /// of the request's. The answer is handed on whatever its status.
    ///
    /// The request then leaves on the same connection, so an endpoint that
    /// closes a connection after one answer cannot be read from this way:
    /// the read succeeds and the attempt fails with nothing sent.
    pub async fn read(&self, path: &str) -> Result<Published, ConnectionError> {
        let failed = |what: &dyn fmt::Display| {
            ConnectionError::at(ConnectionStage::Evidence, &self.authority, what)
        };
        let mut held = self.sender.lock().await;
        let Some(sender) = held.as_mut() else {
            return Err(failed(&"has already carried its request"));
        };
        let request = http::Request::get(path)
            .header(HOST, &self.authority)
            .header(ACCEPT, "*/*")
            .body(reqwest::Body::default())
            .map_err(|error| failed(&format_args!("cannot ask for '{path}': {error}")))?;
        let answer = async {
            sender.ready().await?;
            let (head, body) = sender.send_request(request).await?.into_parts();
            let body = http_body_util::Limited::new(body, EVIDENCE_BYTE_LIMIT)
                .collect()
                .await
                .map_err(|error| error.to_string())?
                .to_bytes();
            Ok::<_, Unread>(Published {
                status: head.status,
                headers: head.headers,
                body,
            })
        };
        match tokio::time::timeout(EVIDENCE_TIME_LIMIT, answer).await {
            Ok(Ok(published)) => Ok(published),
            Ok(Err(Unread(error))) => Err(failed(&format_args!(
                "gave no answer for '{path}' that could be read: {error}"
            ))),
            Err(_) => Err(failed(&format_args!(
                "gave no answer for '{path}' within {} seconds",
                EVIDENCE_TIME_LIMIT.as_secs()
            ))),
        }
    }

    /// Send `request` on this connection, asking `handed` as the
    /// connection is to be handed it: before then nothing of it has left,
    /// and from then some of it may have. It is not sent where the answer
    /// is that it was given up. The connection carries nothing after
    /// it, and closes once the reply has been read or dropped.
    pub(super) async fn send(
        &self,
        request: reqwest::Request,
        handed: impl FnOnce() -> bool,
    ) -> Result<reqwest::Response, ConnectionError> {
        let failed =
            |stage, what: &dyn fmt::Display| ConnectionError::at(stage, &self.authority, what);
        let unsent = |what: &dyn fmt::Display| failed(ConnectionStage::Sending, what);
        let Some(mut sender) = self.sender.lock().await.take() else {
            return Err(unsent(&"has already carried its request"));
        };
        let url = request.url().clone();
        let bounds = ReadBounds::new(request.timeout().copied());
        let request = self
            .on_the_wire(request)
            .map_err(|error| unsent(&format_args!("cannot carry the request: {error}")))?;
        sender.ready().await.map_err(|error| {
            unsent(&format_args!(
                "closed before the request could be sent on it: {error}"
            ))
        })?;
        if !handed() {
            return Err(unsent(&"was given up before the request was sent on it"));
        }
        let reply = tokio::time::timeout_at(bounds.next_read(), sender.send_request(request))
            .await
            .map_err(|_| {
                failed(
                    ConnectionStage::Exchange,
                    &format_args!("{} before a reply arrived", bounds.why()),
                )
            })?
            .map_err(|error| {
                failed(
                    ConnectionStage::Exchange,
                    &format_args!("failed before a reply arrived: {error}"),
                )
            })?;
        // The sender stays until the reply has been read or dropped, so
        // the connection is not closed under a reply still arriving.
        tokio::spawn(async move {
            let _ = sender.ready().await;
        });
        let (mut head, body) = reply.into_parts();
        head.extensions.extend(super::naming(url));
        Ok(reqwest::Response::from(http::Response::from_parts(
            head,
            reqwest::Body::wrap_stream(bounds.over(body)),
        )))
    }

    /// `request` as HTTP/1.1 puts it to the endpoint itself: its target the
    /// path and query, its host named in a header, and the `accept` a
    /// `reqwest::Client` adds as it sends where the adapter set none.
    fn on_the_wire(
        &self,
        request: reqwest::Request,
    ) -> Result<http::Request<reqwest::Body>, Box<dyn std::error::Error + Send + Sync>> {
        let target = &request.url()[url::Position::BeforePath..url::Position::AfterQuery];
        let target: http::Uri = target.parse()?;
        let mut request = http::Request::<reqwest::Body>::try_from(request)?;
        *request.uri_mut() = target;
        let headers = request.headers_mut();
        if !headers.contains_key(HOST) {
            headers.insert(HOST, self.authority.clone());
        }
        if !headers.contains_key(ACCEPT) {
            headers.insert(ACCEPT, HeaderValue::from_static("*/*"));
        }
        Ok(request)
    }
}

/// How long a reply on a held connection may take: no more than
/// [`READ_IDLE_LIMIT`] between one read and the next, as every provider
/// client that streams is bound, and no more in all than a timeout the
/// request was built with.
#[derive(Clone, Copy)]
struct ReadBounds {
    deadline: Option<tokio::time::Instant>,
    timeout: Option<Duration>,
}

impl ReadBounds {
    fn new(timeout: Option<Duration>) -> Self {
        Self {
            deadline: timeout.map(|timeout| tokio::time::Instant::now() + timeout),
            timeout,
        }
    }

    /// When the next read gives up.
    fn next_read(&self) -> tokio::time::Instant {
        let idle = tokio::time::Instant::now() + READ_IDLE_LIMIT;
        self.deadline.map_or(idle, |deadline| deadline.min(idle))
    }

    /// Why a read gave up, in words that follow a connection's name.
    fn why(&self) -> String {
        match (self.deadline, self.timeout) {
            (Some(deadline), Some(timeout)) if tokio::time::Instant::now() >= deadline => {
                format!(
                    "did not carry the reply within the request's {} seconds",
                    timeout.as_secs()
                )
            }
            _ => format!("carried nothing for {} seconds", READ_IDLE_LIMIT.as_secs()),
        }
    }

    /// `body`'s bytes, each run of them read within these bounds, and the
    /// reply failed where one is not.
    fn over(
        self,
        body: hyper::body::Incoming,
    ) -> impl futures::Stream<Item = Result<Bytes, Box<dyn std::error::Error + Send + Sync>>>
    + Send
    + 'static {
        futures::stream::unfold(Some(body), move |body| async move {
            let mut body = body?;
            loop {
                match tokio::time::timeout_at(self.next_read(), body.frame()).await {
                    Err(_) => {
                        let error: Box<dyn std::error::Error + Send + Sync> =
                            format!("the reply's connection {}", self.why()).into();
                        return Some((Err(error), None));
                    }
                    Ok(None) => return None,
                    Ok(Some(Err(error))) => return Some((Err(error.into()), None)),
                    Ok(Some(Ok(frame))) => {
                        // Trailers carry nothing an adapter reads.
                        if let Ok(data) = frame.into_data() {
                            return Some((Ok(data), Some(body)));
                        }
                    }
                }
            }
        })
    }
}

/// HTTP/1.1 over `stream`, whose reading and writing run on a task of their
/// own that ends when the sender is dropped and the exchange is over, or
/// when it is aborted.
async fn drive<S>(
    stream: S,
) -> Result<(SendRequest<reqwest::Body>, tokio::task::AbortHandle), hyper::Error>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    let (sender, driver) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream)).await?;
    let driving = tokio::spawn(async move {
        if let Err(error) = driver.await {
            tracing::debug!(%error, "a held provider connection ended on an error");
        }
    });
    Ok((sender, driving.abort_handle()))
}

/// Why a read gave no answer, in words.
struct Unread(String);

impl From<hyper::Error> for Unread {
    fn from(error: hyper::Error) -> Self {
        Self(error.to_string())
    }
}

impl From<String> for Unread {
    fn from(error: String) -> Self {
        Self(error)
    }
}

/// The host of `endpoint`, with its port where that is not its scheme's
/// own, as a request names it.
fn authority(endpoint: &reqwest::Url) -> HeaderValue {
    let host = endpoint.host_str().unwrap_or_default();
    let named = match endpoint.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    HeaderValue::from_str(&named).unwrap_or_else(|_| HeaderValue::from_static(""))
}
