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
//! with: its timeouts, and a proxy the environment names, bind only a
//! request the client sends itself. The reply is read on HTTP/1.1, as every
//! provider client's is.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::client::conn::http1::SendRequest;
use reqwest::header::{ACCEPT, HOST, HeaderMap, HeaderValue};
use swage_protocol::plugin::provider_call::PeerConnection;
use tokio::net::TcpStream;

/// The longest the transport waits for an endpoint's answer to one
/// [`HeldConnection::read`].
const EVIDENCE_TIME_LIMIT: Duration = Duration::from_secs(10);

/// The longest answer [`HeldConnection::read`] hands on; a longer one fails
/// the read.
const EVIDENCE_BYTE_LIMIT: usize = 1024 * 1024;

/// How the peer of a wrapped call is verified: against the machine's
/// certificate store, as every client's peer is, and against `extra_roots`
/// beside it.
///
/// What stands around the calls says which ([`CallWrapper::peer_trust`]
/// (super::CallWrapper::peer_trust)), and the gateway's own wrapper adds
/// nothing. The roots are for a peer the machine's store does not know,
/// which is a test's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerTrust {
    /// Certificates trusted as roots beside the machine's store, each DER
    /// encoded.
    pub extra_roots: Vec<Bytes>,
}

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
/// message made here names the endpoint by host and port alone, so it
/// carries nothing of the address's path, query or user information; the
/// transport adds the request's URL, masked, to one it hands on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ConnectionError {
    pub stage: ConnectionStage,
    pub message: String,
}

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
        }
    }

    /// Whether any of the request may have left the machine.
    pub fn request_left(&self) -> bool {
        self.stage == ConnectionStage::Exchange
    }
}

impl HeldConnection {
    /// Open a connection to the scheme, host and port of `endpoint`, with
    /// its peer verified as `trust` says, and nothing sent on it.
    ///
    /// A plain `http` endpoint is connected to and described by the address
    /// reached alone. An `https` endpoint's handshake, and the description
    /// of its session, are not written yet, so `_trust` is not yet read
    /// and such an endpoint is refused. Each value of the description is
    /// specified where it is declared
    /// (`swage_protocol::plugin::provider_call::TlsSession`); the session
    /// is negotiated with the process-wide TLS provider, offering HTTP/1.1,
    /// and its peer verified for the endpoint's host name as `reqwest`
    /// verifies a client's.
    pub(super) async fn open(
        endpoint: &reqwest::Url,
        _trust: &PeerTrust,
    ) -> Result<Self, ConnectionError> {
        let authority = authority(endpoint);
        let failed = |what: &dyn fmt::Display| {
            ConnectionError::at(ConnectionStage::Opening, &authority, what)
        };
        let (Some(host), Some(port)) = (endpoint.host_str(), endpoint.port_or_known_default())
        else {
            return Err(failed(&"has no host to be made to"));
        };
        let stream = TcpStream::connect((host.trim_matches(['[', ']']), port))
            .await
            .map_err(|error| failed(&format_args!("could not be opened: {error}")))?;
        let address = stream
            .peer_addr()
            .map_err(|error| failed(&format_args!("could not be opened: {error}")))?;
        if endpoint.scheme() != "http" {
            return Err(failed(
                &"is to a TLS endpoint, whose peer a wrapper placed around provider calls cannot be told of yet",
            ));
        }
        let (sender, driver) =
            hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
                .await
                .map_err(|error| failed(&format_args!("could not be opened: {error}")))?;
        // The connection's reading and writing run on a task of their own,
        // which ends when the sender is dropped and the exchange is over.
        tokio::spawn(async move {
            if let Err(error) = driver.await {
                tracing::debug!(%error, "a held provider connection ended on an error");
            }
        });
        Ok(Self {
            peer: Arc::new(PeerConnection {
                address: address.to_string(),
                tls: None,
            }),
            authority,
            sender: Arc::new(tokio::sync::Mutex::new(Some(sender))),
        })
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

    /// Send `request` on this connection, calling `handed` as the
    /// connection is handed it: before then nothing of it has left, and
    /// from then some of it may have. The connection carries nothing after
    /// it, and closes once the reply has been read or dropped.
    pub(super) async fn send(
        &self,
        request: reqwest::Request,
        handed: impl FnOnce(),
    ) -> Result<reqwest::Response, ConnectionError> {
        let failed =
            |stage, what: &dyn fmt::Display| ConnectionError::at(stage, &self.authority, what);
        let unsent = |what: &dyn fmt::Display| failed(ConnectionStage::Sending, what);
        let Some(mut sender) = self.sender.lock().await.take() else {
            return Err(unsent(&"has already carried its request"));
        };
        let request = self
            .on_the_wire(request)
            .map_err(|error| unsent(&format_args!("cannot carry the request: {error}")))?;
        sender.ready().await.map_err(|error| {
            unsent(&format_args!(
                "closed before the request could be sent on it: {error}"
            ))
        })?;
        handed();
        let reply = sender.send_request(request).await.map_err(|error| {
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
        Ok(reqwest::Response::from(reply.map(reqwest::Body::wrap)))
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
