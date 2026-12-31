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
//! [`send`] opens a connection to the request's endpoint
//! ([`HeldConnection`]); asks the wrapper, handing it that connection
//! ([`CallWrapper::before_send`]); checks what it answered and applies it;
//! hands the watch the request as it leaves ([`AttemptWatch::leaving`]);
//! sends the request on the connection the wrapper was handed; hands the
//! reader the reply's head; and returns the reply, whose body passes the
//! reader as the adapter reads it. A step that fails ends the attempt
//! there, and whatever ends it once the wrapper has answered, the watch is
//! told once ([`AttemptWatch::over`]).
//!
//! The connection comes first so that a wrapper decides knowing which peer
//! the request will reach, and the request it lets go has no other
//! connection to leave on ([`connection`]). An endpoint that cannot be
//! reached, or whose peer cannot be verified, therefore fails the attempt
//! before any wrapper is asked.
//!
//! # What a wrapper is handed
//!
//! The endpoint's origin, the method, the body and the explicitly built
//! headers are visible, with the connection the request will leave on. The
//! path and query can contain credentials and are withheld along with user
//! information and credential headers.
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
pub mod connection;

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use reqwest::header::{CONTENT_LENGTH, HeaderMap, HeaderName, HeaderValue};
use swage_core::ProviderError;
use swage_outbound_tls::ConnectFailure;
use swage_protocol::plugin::provider_call::ProviderCallPurpose;

use attempt::Watched;
pub use attempt::{AttemptEnd, AttemptWatch, EndCause, LeavingRequest, Reached, RewriteTarget};
pub use connection::{ConnectionError, ConnectionStage, HeldConnection, PeerTrust, Published};

use crate::attribution::AttemptId;

/// What stands around every call to a provider's endpoint.
///
/// The gateway supplies one implementation for the install; the adapters
/// know only this trait. An implementation that cannot do its work — the
/// wrapper it speaks for is not serving, its handler failed — stops the
/// call: an error is never a reason to send the request unwrapped.
#[async_trait]
pub trait CallWrapper: Send + Sync + fmt::Debug {
    /// Called with each request once it is built and the connection it
    /// will leave on is open, and before it is sent.
    async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped>;

    /// How the peer of a call under this wrapper is verified: against the
    /// machine's certificate store unless an implementation says more, as
    /// a test does to trust its own peer.
    fn peer_trust(&self) -> PeerTrust {
        PeerTrust::machine_store()
    }
}

/// A request as a wrapper is handed it.
#[derive(Debug, Clone)]
pub struct OutgoingCall {
    pub purpose: ProviderCallPurpose,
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
    /// The open connection the request leaves on if it is let go: who its
    /// peer is, and a way to read what the endpoint publishes over it
    /// before then.
    pub connection: HeldConnection,
    /// Whether the request goes to an address an agent set, where nothing
    /// that stands around it may be handed a secret the person granted
    /// (`endpoint_reach::around_calls` sets it).
    pub granted_secrets_withheld: bool,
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
    /// Credentials the wrapper put into the request. The reply is read
    /// with each masked, as the provider's own credential is, so an
    /// endpoint that echoes one shows it to no reader.
    pub credentials: Vec<Bytes>,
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

    /// The transport refused the last part: none of what the reader answered
    /// for it reaches the adapter. Settled before the call's end is.
    async fn part_refused(&mut self) {}
}

/// A call a wrapper stopped, with the wrapper's reason.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the call to provider {provider} was stopped: {reason}")]
pub struct CallStopped {
    pub provider: String,
    pub reason: String,
    /// The address itself is refused, for this call and every other
    /// ([`crate::endpoint_reach`]).
    pub address_refused: bool,
}

impl From<CallStopped> for ProviderError {
    fn from(stopped: CallStopped) -> Self {
        Self::CallStopped {
            provider: stopped.provider,
            reason: stopped.reason,
            sent: true,
            address_refused: stopped.address_refused,
        }
    }
}

/// Why [`send`] returned no reply.
#[derive(Debug)]
pub enum SendError {
    /// A wrapper stopped the call.
    Stopped(CallStopped),
    /// The key was refused earlier in the same piece of work, so the
    /// request was held back ([`ProviderError::KeyRefusedBefore`]).
    KeyRefused(ProviderError),
    /// The wrapper stopped the reply at its head.
    ReplyStopped(CallStopped),
    /// The endpoint replied with a redirect that the wrapped call cannot follow.
    Redirect { provider: String, status: u16 },
    /// Whoever asked for the call went away: before the request left, or
    /// while the transport held it, `sent` saying which.
    Withdrawn { provider: String, sent: bool },
    /// A redirect proved the first request arrived. Only expose the
    /// origin of the next hop, as its URL may carry fresh credentials.
    AfterRedirect(String),
    /// The request could not be built or sent.
    Transport(reqwest::Error),
    /// The connection a wrapped request leaves on could not be opened, or
    /// failed before the reply's head arrived.
    Connection(ConnectionError),
}

/// The longest the read of a provider's models waits for a connection. It
/// is short of the read's own limit, so that an endpoint nothing connects
/// to is told from one that connected and then gave no list.
pub const LISTING_CONNECTION_TIME_LIMIT: Duration = Duration::from_secs(10);

/// The longest a call for `purpose` waits for its connection.
fn opening_limit(purpose: ProviderCallPurpose) -> Duration {
    match purpose {
        ProviderCallPurpose::Listing => LISTING_CONNECTION_TIME_LIMIT,
        _ => connection::OPENING_TIME_LIMIT,
    }
}

impl From<SendError> for ProviderError {
    fn from(error: SendError) -> Self {
        match error {
            SendError::Stopped(stopped) => Self::CallStopped {
                provider: stopped.provider,
                reason: stopped.reason,
                sent: false,
                address_refused: stopped.address_refused,
            },
            SendError::KeyRefused(refusal) => refusal,
            SendError::ReplyStopped(stopped) => stopped.into(),
            SendError::Withdrawn { provider, sent } => Self::CallStopped {
                provider,
                reason: if sent {
                    "whoever asked for the call stopped it while it was in flight"
                } else {
                    "whoever asked for the call stopped it before it was sent"
                }
                .into(),
                sent,
                address_refused: false,
            },
            SendError::Redirect { provider, status } => Self::Redirect { provider, status },
            SendError::AfterRedirect(reason) => Self::AfterRedirect(reason),
            SendError::Transport(error) => match ConnectFailure::beneath(&error) {
                Some(why) => {
                    let to = error.url().map(|url| format!(" to {url}"));
                    Self::NotConnected(format!(
                        "the connection{} could not be made: {why}",
                        to.unwrap_or_default()
                    ))
                }
                // Given up on while it was being made, which no connector
                // put in words.
                None if error.is_connect() => Self::NotConnected(format!(
                    "the connection{} was not made in time",
                    error
                        .url()
                        .map(|url| format!(" to {url}"))
                        .unwrap_or_default()
                )),
                None => Self::StreamError(error.to_string()),
            },
            SendError::Connection(error) if error.stage == ConnectionStage::Opening => {
                Self::NotConnected(error.to_string())
            }
            SendError::Connection(error) => Self::StreamError(error.to_string()),
        }
    }
}

/// Send `request` for `provider`, whose configured address is `address`,
/// through `wrapper` where there is one. A key the address carries is
/// masked in what the wrapper reads ([`address_credentials`]).
pub async fn send(
    purpose: ProviderCallPurpose,
    wrapper: Option<&Arc<dyn CallWrapper>>,
    provider: &str,
    address: &str,
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, SendError> {
    send_observed(purpose, wrapper, provider, address, request, |_| {}).await
}

/// [`send`], telling `sent` that the request left, with the body a wrapper
/// had it sent with in place of the one built, where it replaced it. It is
/// told once the request has reached a connection to its endpoint
/// ([`Connecting::left`]), as the request settles or is abandoned, and never
/// for one a wrapper stopped, its caller withdrew first, or that never
/// reached a connection — its address unresolved, its endpoint refusing.
pub async fn send_observed(
    purpose: ProviderCallPurpose,
    wrapper: Option<&Arc<dyn CallWrapper>>,
    provider: &str,
    address: &str,
    request: reqwest::RequestBuilder,
    sent: impl Departing,
) -> Result<reqwest::Response, SendError> {
    let withdrawn = crate::withdrawal::current();
    let is_withdrawn = || withdrawn.as_ref().is_some_and(|token| token.is_cancelled());
    let withdrawal = || SendError::Withdrawn {
        provider: provider.to_owned(),
        sent: false,
    };
    let prior_refusal = || crate::live_work::LiveWork::current()?.refusal();
    if let Some(refusal) = prior_refusal() {
        return Err(SendError::KeyRefused(refusal));
    }
    let Some(wrapper) = wrapper else {
        if is_withdrawn() {
            return Err(withdrawal());
        }
        let (client, request) = request.build_split();
        let request =
            request.map_err(|error| SendError::Transport(address_masked(error, address)))?;
        let departure = Departure::new(None, sent);
        let outcome = transmit(&client, request, &departure.connecting, withdrawn.as_ref()).await;
        return departure.settle(outcome, provider, address);
    };
    let stopped = |reason: &str| CallStopped {
        provider: provider.to_owned(),
        reason: reason.to_owned(),
        address_refused: false,
    };
    // Under a wrapper the client the request was built with sends nothing.
    let (_, request) = request.build_split();
    let mut request =
        request.map_err(|error| SendError::Transport(address_masked(error, address)))?;
    let body = match request.body() {
        None => Bytes::new(),
        Some(body) => Bytes::copy_from_slice(body.as_bytes().ok_or_else(|| {
            SendError::Stopped(stopped("the request's body is not held in memory, so it cannot be handed to what stands around this provider's calls"))
        })?),
    };
    let secrets = credential_values(&request, address);
    let masked_body = if secrets.is_empty() {
        body.clone()
    } else {
        redact(&body, &secrets, true).0.into()
    };
    // The connection first: the wrapper is asked about the peer this
    // request will reach, and what it lets go leaves on this connection.
    let trust = wrapper.peer_trust();
    let connection = unless_withdrawn(
        withdrawn.as_ref(),
        HeldConnection::open(request.url(), &trust, opening_limit(purpose)),
    )
    .await
    .ok_or_else(withdrawal)?
    .map_err(|error| SendError::Connection(naming_request(error, request.url(), address)))?;
    // The wrapper is handed a clone of the connection and may keep it; the
    // transport closes it on every way out before its request is sent.
    let mut unsent = Unsent(Some(connection.clone()));
    let asked = wrapper.before_send(OutgoingCall {
        purpose,
        attempt: crate::attribution::current_attempt(),
        provider: provider.to_owned(),
        method: request.method().clone(),
        url: endpoint_origin(request.url()),
        headers: visible_headers(request.headers(), &secrets),
        body: masked_body.clone(),
        connection: connection.clone(),
        granted_secrets_withheld: false,
    });
    let Admitted {
        body: replacement,
        headers: set,
        reply,
        watch,
        credentials,
    } = unless_withdrawn(withdrawn.as_ref(), asked)
        .await
        .ok_or_else(withdrawal)?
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
        return Err(SendError::Stopped(stopped(reason)));
    }
    request.headers_mut().extend(set);
    if let Some(replacement) = &replacement {
        *request.body_mut() = Some(replacement.clone().into());
        request.headers_mut().remove(CONTENT_LENGTH);
    }
    let leaving = LeavingRequest {
        headers: visible_headers(request.headers(), &secrets),
        body_replaced: replacement.is_some(),
        body: replacement.clone().unwrap_or(masked_body),
    };
    if let Err(stop) = watched.leaving(&leaving).await {
        watched.over(EndCause::Stopped(stop.reason.clone())).await;
        return Err(SendError::Stopped(stop));
    }
    // A wrapper's answer can arrive after its caller went away: what it let
    // go is not sent then.
    if is_withdrawn() {
        watched.over(EndCause::Released).await;
        return Err(withdrawal());
    }
    if let Some(refusal) = prior_refusal() {
        watched.over(EndCause::Stopped(refusal.to_string())).await;
        return Err(SendError::KeyRefused(refusal));
    }
    let departure = Departure::new(replacement, sent);
    watched.dispatching(Arc::clone(&departure.connecting));
    let outcome = transmit_on(
        &connection,
        request,
        address,
        &departure.connecting,
        withdrawn.as_ref(),
    )
    .await;
    let response = match departure.settle(outcome, provider, address) {
        Ok(response) => {
            unsent.0 = None;
            response
        }
        Err(error) => {
            let cause = match &error {
                SendError::Withdrawn { sent, .. } => {
                    if !sent {
                        watched.reach(Reached::Admission);
                    }
                    EndCause::Released
                }
                SendError::Transport(error) => EndCause::Failed(error.to_string()),
                SendError::Connection(error) => {
                    if !error.request_left() {
                        watched.reach(Reached::Admission);
                    }
                    EndCause::Failed(error.to_string())
                }
                // The transport ends a request only as withdrawn or failed.
                other => EndCause::Failed(format!("{other:?}")),
            };
            watched.over(cause).await;
            return Err(error);
        }
    };
    watched.reach(Reached::Reply);
    // What the reply is read with masked: the provider's credentials, and
    // any a wrapper added to the request.
    let mut secrets = secrets;
    secrets.extend(
        credentials
            .into_iter()
            .filter(|credential| credential.len() >= SHORTEST_MASKED),
    );
    secrets.sort_unstable_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets.dedup();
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
            crate::http::failure_text(response, address)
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

/// A held connection whose request has not left on it, closed as it is
/// dropped unless the transport took it back for the reply.
struct Unsent(Option<HeldConnection>);

impl Drop for Unsent {
    fn drop(&mut self) {
        if let Some(connection) = self.0.take() {
            connection.close();
        }
    }
}

/// `waited`'s outcome, or `None` where `withdrawn` is cancelled first: what
/// was waited for is dropped there, unfinished.
async fn unless_withdrawn<T>(
    withdrawn: Option<&CancellationToken>,
    waited: impl Future<Output = T>,
) -> Option<T> {
    match withdrawn {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => None,
            outcome = waited => Some(outcome),
        },
        None => Some(waited.await),
    }
}

/// Why [`transmit`] or [`transmit_on`] has no reply to give.
enum Untransmitted {
    Transport(reqwest::Error),
    /// The connection a wrapped request was to leave on failed.
    Connection(ConnectionError),
    /// Whoever asked for the call went away while the transport held it.
    Withdrawn,
}

/// How far a request handed to [`transmit`] got towards its endpoint, as
/// the client's connector — under [`ConnectionWatch`] — and `transmit`
/// itself tell it.
#[derive(Default)]
struct Connecting {
    /// The transport was handed the request.
    handed: AtomicBool,
    /// Marked as the request leaves, for a reader that must know at once
    /// whether it may have ([`Departing::marks`]).
    marks: Option<swage_core::RequestDeparture>,
    /// The connector was asked for a new connection for it.
    opening: AtomicBool,
    /// The connector gave it one.
    opened: AtomicBool,
    /// An endpoint answered it with a redirect, which the client's policy
    /// was asked about ([`watching_redirects`]).
    redirected_to: std::sync::Mutex<Option<String>>,
}

impl Connecting {
    fn redirect_origin(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.redirected_to.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Mark the request as leaving. `false` where whoever reads for it has
    /// given it up, and it is not to be sent.
    fn depart(&self) -> bool {
        self.marks
            .as_ref()
            .is_none_or(swage_core::RequestDeparture::mark)
    }

    /// Whether the transport was handed the request.
    fn was_handed(&self) -> bool {
        self.handed.load(Ordering::SeqCst)
    }

    /// Whether the request is known to have reached an endpoint: it went
    /// on a connection the connector opened for it, or an endpoint answered
    /// it with a redirect. Whatever later hops of the same request do, it
    /// stays sent.
    fn reached(&self) -> bool {
        self.opened.load(Ordering::SeqCst) || self.redirect_origin().is_some()
    }

    /// Whether the request has left: it reached an endpoint, or it was
    /// handed to the transport and needed no connection opened — it took one
    /// the client already held. A client built without [`ConnectionWatch`]
    /// tells nothing of its connections, so a request handed to one counts
    /// as having left.
    fn left(&self) -> bool {
        self.reached()
            || (self.handed.load(Ordering::SeqCst) && !self.opening.load(Ordering::SeqCst))
    }
}

/// `follows`, telling [`transmit`] that the request it is sending was
/// answered with a redirect before `follows` decides whether it goes on.
pub(crate) fn watching_redirects(follows: reqwest::redirect::Policy) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        let _ = CONNECTING.try_with(|connecting| {
            *connecting.redirect_origin() = Some(attempt.url().origin().ascii_serialization())
        });
        follows.redirect(attempt)
    })
}

tokio::task_local! {
    /// The request [`transmit`] is sending on this task.
    static CONNECTING: Arc<Connecting>;
}

/// A layer over a client's connector that tells [`transmit`] when the
/// request it is sending waits on a new connection, and when it has one.
/// [`crate::http::under_wrapper`] puts it on every client a provider call is
/// sent through.
#[derive(Clone, Copy, Debug, Default)]
pub struct ConnectionWatch;

impl<S> tower_layer::Layer<S> for ConnectionWatch {
    type Service = WatchedConnector<S>;

    fn layer(&self, inner: S) -> Self::Service {
        WatchedConnector(inner)
    }
}

/// A connector under [`ConnectionWatch`].
#[derive(Clone, Debug)]
pub struct WatchedConnector<S>(S);

impl<S, R> tower_service::Service<R> for WatchedConnector<S>
where
    S: tower_service::Service<R>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future =
        std::pin::Pin<Box<dyn std::future::Future<Output = Result<S::Response, S::Error>> + Send>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, destination: R) -> Self::Future {
        // The client asks for a connection from within the request's own
        // task, so the request being sent is the one on this task.
        let watching = CONNECTING.try_with(Arc::clone).ok();
        if let Some(connecting) = &watching {
            connecting.opening.store(true, Ordering::SeqCst);
        }
        let connection = self.0.call(destination);
        Box::pin(async move {
            let connection = connection.await?;
            if let Some(connecting) = watching {
                if !connecting.depart() {
                    // Given up while the connection opened. The call is
                    // dropped by whoever gave it up, and sends nothing.
                    drop(connection);
                    return std::future::pending().await;
                }
                connecting.opened.store(true, Ordering::SeqCst);
            }
            Ok(connection)
        })
    }
}

/// Send `request` on `client`, recording in `connecting` how far it got,
/// and give it up as soon as `withdrawn` is cancelled. Redirects are the
/// client's own: its policy alone decides whether and where a request
/// answered 307 or 308 goes on, and a call withdrawn before then goes
/// nowhere further.
async fn transmit(
    client: &reqwest::Client,
    request: reqwest::Request,
    connecting: &Arc<Connecting>,
    withdrawn: Option<&CancellationToken>,
) -> Result<reqwest::Response, Untransmitted> {
    let sending = CONNECTING.scope(Arc::clone(connecting), async {
        connecting.handed.store(true, Ordering::SeqCst);
        let mut sending = std::pin::pin!(client.execute(request));
        let begun =
            std::future::poll_fn(|cx| std::task::Poll::Ready(sending.as_mut().poll(cx))).await;
        // The connector is asked for a connection as the request is first
        // polled, and marks it leaving once it has one. A request that asked
        // for none has gone on one the client held.
        let failed = matches!(&begun, std::task::Poll::Ready(Err(_)));
        if !failed && !connecting.opening.load(Ordering::SeqCst) {
            connecting.depart();
        }
        match begun {
            std::task::Poll::Ready(outcome) => outcome,
            std::task::Poll::Pending => sending.await,
        }
    });
    unless_withdrawn(withdrawn, sending)
        .await
        .ok_or(Untransmitted::Withdrawn)?
        .map_err(Untransmitted::Transport)
}

/// Send a wrapped `request` on `connection`, the one its wrapper was
/// handed, recording in `connecting` when the connection is handed it, and
/// give it up as soon as `withdrawn` is cancelled. It goes nowhere else: a
/// connection that cannot carry it fails the attempt, and a redirect comes
/// back as the reply. A failure names the request's URL as
/// [`naming_request`] gives it for the provider's configured `address`.
async fn transmit_on(
    connection: &HeldConnection,
    request: reqwest::Request,
    address: &str,
    connecting: &Arc<Connecting>,
    withdrawn: Option<&CancellationToken>,
) -> Result<reqwest::Response, Untransmitted> {
    let url = request.url().clone();
    let sending = connection.send(request, || {
        let leaves = connecting.depart();
        connecting.handed.store(leaves, Ordering::SeqCst);
        leaves
    });
    unless_withdrawn(withdrawn, sending)
        .await
        .ok_or(Untransmitted::Withdrawn)?
        .map_err(|error| Untransmitted::Connection(naming_request(error, &url, address)))
}

/// `error` saying which URL its request was for, with every key
/// [`address_credentials`] finds in `address` masked, as [`address_masked`]
/// has a client's error say it; where the URL cannot be shown masked, the
/// error names the endpoint's host and port alone.
fn naming_request(
    mut error: ConnectionError,
    url: &reqwest::Url,
    address: &str,
) -> ConnectionError {
    let masked = mask_address_credentials(url.as_str(), address);
    if reqwest::Url::parse(&masked).is_ok() {
        error.url = Some(masked);
    }
    error
}

/// A request handed to [`transmit`], not yet known to have left. Settled or
/// dropped while the transport still holds it, a request that has left
/// ([`Connecting::left`]) counts as sent and one that has not counts as
/// never sent.
struct Departure<F: Departing> {
    sent: Option<(Option<Bytes>, F)>,
    connecting: Arc<Connecting>,
}

impl<F: Departing> Departure<F> {
    fn new(rewritten: Option<Bytes>, sent: F) -> Self {
        Self {
            connecting: Arc::new(Connecting {
                marks: sent.marks(),
                ..Connecting::default()
            }),
            sent: Some((rewritten, sent)),
        }
    }

    /// The transport's outcome, telling `sent` where the request left, with
    /// any error naming its URL as [`address_masked`] gives it.
    fn settle(
        mut self,
        outcome: Result<reqwest::Response, Untransmitted>,
        provider: &str,
        address: &str,
    ) -> Result<reqwest::Response, SendError> {
        let left = match &outcome {
            Ok(_) => true,
            // A connection error may be a later hop's, after a redirect:
            // it says nothing of a request already known to have reached
            // an endpoint.
            Err(Untransmitted::Transport(error)) => {
                self.connecting.reached()
                    || (self.connecting.left() && !error.is_connect() && !error.is_builder())
            }
            Err(Untransmitted::Connection(error)) => error.request_left(),
            Err(Untransmitted::Withdrawn) => self.connecting.left(),
        };
        if let Some((rewritten, sent)) = self.sent.take()
            && left
        {
            sent.left(rewritten);
        }
        outcome.map_err(|error| match error {
            Untransmitted::Transport(error) => {
                if let Some(origin) = self.connecting.redirect_origin().as_deref() {
                    let reason = if let Some(why) = ConnectFailure::beneath(&error) {
                        format!("The connection to {origin} failed: {why}")
                    } else if error.is_connect() {
                        format!(
                            "The connection to {origin} failed: {}",
                            swage_outbound_tls::connect_failure_in_words(&error)
                        )
                    } else {
                        format!(
                            "Following the redirect to {origin} failed: {}",
                            error.without_url()
                        )
                    };
                    SendError::AfterRedirect(reason)
                } else {
                    SendError::Transport(address_masked(error, address))
                }
            }
            Untransmitted::Connection(error) => SendError::Connection(error),
            Untransmitted::Withdrawn => SendError::Withdrawn {
                provider: provider.to_owned(),
                sent: left,
            },
        })
    }
}

impl<F: Departing> Drop for Departure<F> {
    fn drop(&mut self) {
        if let Some((rewritten, sent)) = self.sent.take()
            && self.connecting.left()
        {
            sent.left(rewritten);
        }
    }
}

/// Who [`send_observed`] tells of its request's departure: told once the
/// request has left, with the body a wrapper replaced it with, and never
/// for a request that did not leave. A closure taking that body is one.
pub trait Departing {
    /// The request left for its endpoint.
    fn left(self, rewritten: Option<Bytes>);

    /// A departure for the transport to mark as the request leaves, for a
    /// reader that must know at once whether it may have; none by default.
    fn marks(&self) -> Option<swage_core::RequestDeparture> {
        None
    }
}

impl<F: FnOnce(Option<Bytes>)> Departing for F {
    fn left(self, rewritten: Option<Bytes>) {
        self(rewritten);
    }
}

/// `left`, told as a closure is, with `request` for the transport to mark
/// as the request leaves.
pub(crate) struct Marked<F> {
    pub(crate) request: swage_core::RequestDeparture,
    pub(crate) left: F,
}

impl<F: FnOnce(Option<Bytes>)> Departing for Marked<F> {
    fn left(self, rewritten: Option<Bytes>) {
        (self.left)(rewritten);
    }

    fn marks(&self) -> Option<swage_core::RequestDeparture> {
        Some(self.request.clone())
    }
}

/// `document`, an adapter's account of a request with its body under
/// `body`, as the request left: with the bytes a wrapper had it sent with in
/// place of the body built, where it replaced it — as JSON where they read
/// as JSON, and as text otherwise.
pub fn as_sent(mut document: serde_json::Value, rewritten: Option<&Bytes>) -> serde_json::Value {
    if let Some(bytes) = rewritten {
        document["body"] = serde_json::from_slice(bytes).unwrap_or_else(|_| {
            serde_json::Value::String(String::from_utf8_lossy(bytes).into_owned())
        });
    }
    document
}

/// What a streaming adapter knows of whether its request left, so that a
/// stream that fails before it did says so ([`StreamChunk::ProviderRequestNotSent`])
/// and its attempt is recorded as not sent.
///
/// [`StreamChunk::ProviderRequestNotSent`]: swage_core::StreamChunk::ProviderRequestNotSent
#[derive(Clone, Default)]
pub(crate) struct StreamDeparture(Arc<AtomicBool>);

impl StreamDeparture {
    /// Mark the request as having left.
    pub(crate) fn left(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// What [`send_observed`] tells of this stream's request. It tells the
    /// stream's reader now that the request has not left, handing it the
    /// departure the transport marks as it does
    /// (`StreamChunk::ProviderRequestHeld`). As the request leaves, it marks
    /// it left and, where a wrapper replaced the body built, tells the reader
    /// the request as it left, `document` with the replacement in place
    /// (`StreamChunk::ProviderRequestSent`).
    pub(crate) fn reporter(
        &self,
        tx: &tokio::sync::mpsc::UnboundedSender<swage_core::StreamChunk>,
        document: serde_json::Value,
    ) -> StreamReport {
        let request = Self::held(tx);
        StreamReport {
            departure: self.clone(),
            request,
            tx: tx.clone(),
            document,
        }
    }

    /// Tell the stream's reader that its request has not left, and give
    /// the departure the transport marks as it does
    /// (`StreamChunk::ProviderRequestHeld`): the one the reader gave, where
    /// it gave one ([`crate::departure`]).
    pub(crate) fn held(
        tx: &tokio::sync::mpsc::UnboundedSender<swage_core::StreamChunk>,
    ) -> swage_core::RequestDeparture {
        let request = crate::departure::of_this_request();
        let _ = tx.send(swage_core::StreamChunk::ProviderRequestHeld(
            request.clone(),
        ));
        request
    }

    /// End the stream on `failure`, saying first that the request never
    /// left where it did not.
    pub(crate) fn fail(
        &self,
        tx: &tokio::sync::mpsc::UnboundedSender<swage_core::StreamChunk>,
        failure: swage_core::StreamChunk,
    ) {
        if !self.0.load(Ordering::SeqCst) {
            let _ = tx.send(swage_core::StreamChunk::ProviderRequestNotSent);
        }
        let _ = tx.send(failure);
    }
}

/// What a streaming adapter's [`StreamDeparture::reporter`] gives
/// [`send_observed`].
pub(crate) struct StreamReport {
    departure: StreamDeparture,
    request: swage_core::RequestDeparture,
    tx: tokio::sync::mpsc::UnboundedSender<swage_core::StreamChunk>,
    document: serde_json::Value,
}

impl Departing for StreamReport {
    fn left(self, rewritten: Option<Bytes>) {
        self.departure.left();
        if let Some(rewritten) = rewritten {
            let _ = self.tx.send(swage_core::StreamChunk::ProviderRequestSent {
                request: as_sent(self.document, Some(&rewritten)),
                destination: None,
            });
        }
    }

    fn marks(&self) -> Option<swage_core::RequestDeparture> {
        Some(self.request.clone())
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

/// The shortest credential value looked for in what a wrapper reads. A
/// shorter one — a placeholder key such as `EMPTY` or `ollama` — matches
/// ordinary text, so masking it would hide that text from the wrapper and
/// refuse any rewrite of it; such a value is withheld only where it is the
/// whole of a credential header.
const SHORTEST_MASKED: usize = 8;

/// The longest word a path segment that [`reads_as_words`] may hold. A
/// generated key is a run of characters with no separators, so a run this
/// long or longer is taken for one even when it is all letters.
const LONGEST_PATH_WORD: usize = 15;

/// Whether a path `segment` reads as words — letters only, joined by `-`,
/// `_` or `.`, none longer than [`LONGEST_PATH_WORD`] — as the routes
/// providers' APIs and their deployments are named by (`responses`,
/// `generate`, `my-deployment`). A generated key carries a digit or a
/// symbol, or runs longer than a word, so such a segment is not taken for
/// one.
fn reads_as_words(segment: &str) -> bool {
    segment.split(['-', '_', '.']).all(|word| {
        !word.is_empty()
            && word.len() <= LONGEST_PATH_WORD
            && word.bytes().all(|byte| byte.is_ascii_alphabetic())
    })
}

/// What in a provider's configured `address` may be a key: its user and
/// password, each query value, and each path segment that does not read as
/// words ([`reads_as_words`]), as written and decoded — each of at least
/// [`SHORTEST_MASKED`] bytes, as every credential masked is. Whoever
/// records the address masks these as a wrapper's view does.
pub fn address_credentials(address: &str) -> Vec<String> {
    let Ok(url) = url::Url::parse(address.trim()) else {
        return Vec::new();
    };
    let mut parts = Vec::new();
    for raw in std::iter::once(url.username()).chain(url.password()) {
        parts.push(raw.to_owned());
        parts.extend(
            percent_encoding::percent_decode_str(raw)
                .decode_utf8()
                .ok()
                .map(|decoded| decoded.into_owned())
                .filter(|decoded| decoded != raw),
        );
    }
    let segments = url
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|segment| !reads_as_words(segment));
    let values = url
        .query()
        .into_iter()
        .flat_map(|query| query.split('&'))
        .filter_map(|pair| pair.split_once('=').map(|(_, value)| value));
    for raw in segments.chain(values) {
        parts.push(raw.to_owned());
        let decoded = url::form_urlencoded::parse(format!("v={raw}").as_bytes())
            .next()
            .map(|(_, value)| value.into_owned());
        parts.extend(decoded.filter(|decoded| decoded != raw));
    }
    parts.retain(|part| part.len() >= SHORTEST_MASKED);
    parts.sort_unstable_by_key(|part| std::cmp::Reverse(part.len()));
    parts.dedup();
    parts
}

/// The shortest run of letters and digits, with no separator in it, that a
/// path segment holds for [`address_carries_key`] to take it for a key.
const SHORTEST_PATH_KEY: usize = 20;

/// Whether `address` carries a key with every request sent to it: a user
/// or password, a query value [`address_credentials`] would mask, or a path
/// segment holding a run of at least [`SHORTEST_PATH_KEY`] letters and
/// digits, both, with no separator — as a generated key is written. A
/// route such as `deployments/gpt-4o-mini` is masked where it is recorded,
/// in case it is a key, but carries none by this reading.
pub fn address_carries_key(address: &str) -> bool {
    let Ok(url) = url::Url::parse(address.trim()) else {
        return false;
    };
    let key_shaped = |segment: &str| {
        segment
            .split(|character: char| !character.is_ascii_alphanumeric())
            .any(|run| {
                run.len() >= SHORTEST_PATH_KEY
                    && run.bytes().any(|byte| byte.is_ascii_digit())
                    && run.bytes().any(|byte| byte.is_ascii_alphabetic())
            })
    };
    !url.username().is_empty()
        || url.password().is_some()
        || url
            .query_pairs()
            .any(|(_, value)| value.len() >= SHORTEST_MASKED)
        || url.path_segments().into_iter().flatten().any(key_shaped)
}

/// `error` naming its URL with every key [`address_credentials`] finds in
/// `address` masked, so that it still says where the call went; an error
/// whose URL cannot be shown masked names none.
pub fn address_masked(error: reqwest::Error, address: &str) -> reqwest::Error {
    let masked = error
        .url()
        .and_then(|url| reqwest::Url::parse(&mask_address_credentials(url.as_str(), address)).ok());
    match masked {
        Some(url) => error.with_url(url),
        None => error.without_url(),
    }
}

/// `text` with every key [`address_credentials`] finds in `address`
/// masked, as written or JSON-escaped ([`redact`]).
pub fn mask_address_credentials(text: &str, address: &str) -> String {
    mask_text(text, &address_secrets(address))
}

/// The keys [`address_credentials`] finds in `address`, as [`mask_text`]
/// looks for them.
pub(crate) fn address_secrets(address: &str) -> Vec<Bytes> {
    address_credentials(address)
        .into_iter()
        .map(Bytes::from)
        .collect()
}

/// `text` with each of `secrets` masked, as written or JSON-escaped.
pub(crate) fn mask_text(text: &str, secrets: &[Bytes]) -> String {
    if secrets.is_empty() {
        return text.to_owned();
    }
    String::from_utf8_lossy(&redact(text.as_bytes(), secrets, true).0).into_owned()
}

fn credential_values(request: &reqwest::Request, address: &str) -> Vec<Bytes> {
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
    secrets.extend(address_credentials(address).into_iter().map(Bytes::from));
    secrets.retain(|secret| secret.len() >= SHORTEST_MASKED);
    secrets.sort_unstable_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets.dedup();
    secrets
}

fn contains_credential(bytes: &[u8], secrets: &[Bytes]) -> bool {
    (0..bytes.len()).any(|at| {
        secrets
            .iter()
            .any(|secret| matches!(match_at(&bytes[at..], secret), Matched::Whole(_)))
    })
}

/// How far `secret` matches at the start of `bytes`.
enum Matched {
    /// The whole secret, in this many bytes of `bytes`.
    Whole(usize),
    /// `bytes` ran out partway through a match.
    Partial,
    No,
}

/// Match `secret` at the start of `bytes`, each of its bytes as written or,
/// for an ASCII byte, as JSON escapes it (`\u002d`, `\/`, `\"`, `\\`),
/// since a reply may carry a key as a JSON string escapes it.
fn match_at(bytes: &[u8], secret: &[u8]) -> Matched {
    let mut at = 0;
    for &wanted in secret {
        let Some(&next) = bytes.get(at) else {
            return Matched::Partial;
        };
        if next == wanted {
            at += 1;
            continue;
        }
        if next != b'\\' || !wanted.is_ascii() {
            return Matched::No;
        }
        let Some(&kind) = bytes.get(at + 1) else {
            return Matched::Partial;
        };
        match kind {
            b'u' => {
                let Some(hex) = bytes.get(at + 2..at + 6) else {
                    let seen = &bytes[at + 2..];
                    let fits = seen.iter().all(u8::is_ascii_hexdigit);
                    return if fits { Matched::Partial } else { Matched::No };
                };
                let value = std::str::from_utf8(hex)
                    .ok()
                    .and_then(|hex| u16::from_str_radix(hex, 16).ok());
                if value != Some(u16::from(wanted)) {
                    return Matched::No;
                }
                at += 6;
            }
            b'/' | b'"' | b'\\' if kind == wanted => at += 2,
            _ => return Matched::No,
        }
    }
    Matched::Whole(at)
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

/// Replace complete credential matches, as written or JSON-escaped
/// ([`match_at`]), and retain a possible partial match at the end of a
/// network chunk until the next read.
fn redact(bytes: &[u8], secrets: &[Bytes], end: bool) -> (Vec<u8>, usize) {
    let mut output = Vec::with_capacity(bytes.len());
    let marker = b"REDACTED";
    let marker = if contains_credential(marker, secrets) {
        &[][..]
    } else {
        marker.as_slice()
    };
    let mut consumed = 0;
    'bytes: while consumed < bytes.len() {
        let remaining = &bytes[consumed..];
        for secret in secrets {
            match match_at(remaining, secret) {
                Matched::Whole(length) => {
                    output.extend_from_slice(marker);
                    consumed += length;
                    continue 'bytes;
                }
                Matched::Partial if !end => break 'bytes,
                Matched::Partial | Matched::No => {}
            }
        }
        output.push(bytes[consumed]);
        consumed += 1;
    }
    (output, consumed)
}

/// A reply that a reader or request-only watch stands around, as whoever
/// settles it holds it: closing it tells the body that the rest of the
/// provider's bytes will not be read. A part the reader is already deciding on
/// is still finished, so a stop it decided reaches whoever reads the reply.
/// For a request-only watch (`reads_reply == false`), marking it finished lets
/// the watch distinguish normal adapter completion from caller abandonment.
#[derive(Clone, Debug)]
pub(crate) struct WrappedReply {
    closing: CancellationToken,
    reads_reply: bool,
    finished: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Default for WrappedReply {
    fn default() -> Self {
        Self {
            closing: CancellationToken::new(),
            reads_reply: true,
            finished: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
}

impl WrappedReply {
    fn for_request_only(finished: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Self {
        Self {
            closing: CancellationToken::new(),
            reads_reply: false,
            finished,
        }
    }

    /// Whether a reply wrapper reads this reply's body.
    pub(crate) fn reads_reply(&self) -> bool {
        self.reads_reply
    }

    /// The adapter finished reading what it needed from an unwrapped reply.
    pub(crate) fn mark_finished(&self) {
        self.finished
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// No more of the provider's bytes are to be read.
    pub(crate) fn close(&self) {
        self.closing.cancel();
    }

    #[cfg(test)]
    pub(crate) fn is_closed(&self) -> bool {
        self.closing.is_cancelled()
    }
}

/// What a wrapped reply carries is a signal, not a value: any two are
/// alike, as two replies' metadata compare.
impl PartialEq for WrappedReply {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for WrappedReply {}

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
    let url = response.url().clone();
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
    let wrapped = if reader.is_some() {
        Some(WrappedReply::default())
    } else if watched.is_watching() {
        Some(WrappedReply::for_request_only(watched.finished_flag()))
    } else {
        None
    };
    if wrapped.as_ref().is_some_and(WrappedReply::reads_reply) {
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
            closing: wrapped
                .as_ref()
                .filter(|wrapped| wrapped.reads_reply())
                .map(|wrapped| wrapped.closing.clone()),
        },
        |mut reply| async move { Ok::<_, Failure>(reply.next().await?.map(|bytes| (bytes, reply))) },
    );
    let mut passed = http::Response::new(reqwest::Body::wrap_stream(body));
    passed.extensions_mut().extend(naming(url));
    if let Some(wrapped) = wrapped {
        passed.extensions_mut().insert(wrapped);
    }
    *passed.status_mut() = status;
    *passed.headers_mut() = headers;
    Ok(reqwest::Response::from(passed))
}

/// What a reply built from its parts holds so that it names `url` as its
/// request's, as a reply a client receives does: an error reading its body
/// then says which URL it was for, where it would otherwise name a
/// placeholder.
fn naming(url: reqwest::Url) -> http::Extensions {
    use reqwest::ResponseBuilderExt as _;
    let mut named = http::Response::builder().url(url);
    named
        .extensions_mut()
        .map(std::mem::take)
        .unwrap_or_default()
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

/// A wrapped reply was closed before its body's end
/// ([`WrappedReply::close`]); the adapter reads no more of it.
struct Closed;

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
    /// Cancelled once the rest of the provider's bytes will not be read
    /// ([`WrappedReply::close`]).
    closing: Option<CancellationToken>,
}

impl ReplyBody {
    /// The bytes the adapter reads next, or `None` at the body's end.
    /// Whatever ends the reading here is told to the watch first.
    async fn next(&mut self) -> Result<Option<Bytes>, Failure> {
        match std::mem::replace(&mut self.reading, Reading::Body) {
            Reading::Head(first) => Ok(Some(first)),
            Reading::Body => match self.upstream_next().await {
                Err(Closed) => Ok(None),
                Ok(Some(Ok(bytes))) => match self.part(bytes, false).await {
                    Ok(bytes) => Ok(Some(bytes)),
                    Err(halt) => Err(self.halted(halt).await),
                },
                Ok(Some(Err(error))) => {
                    let error = error.without_url();
                    self.watched.over(EndCause::Failed(error.to_string())).await;
                    Err(Failure::from(error))
                }
                Ok(None) => {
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

    /// The provider's next bytes, or `Err(Closed)` once the reply is
    /// closed: the reading then ends as if its reader had let go of it, and
    /// the watch is told so when the body is dropped.
    async fn upstream_next(&mut self) -> Result<Option<reqwest::Result<Bytes>>, Closed> {
        let Some(closing) = self.closing.clone() else {
            return Ok(self.upstream.next().await);
        };
        tokio::select! {
            biased;
            () = closing.cancelled() => {
                self.reading = Reading::Ended;
                Err(Closed)
            }
            next = self.upstream.next() => Ok(next),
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
            Halt::Refused(stop) => {
                if let Some(reader) = &mut self.reader {
                    reader.part_refused().await;
                }
                (
                    EndCause::Refused {
                        reason: stop.reason.clone(),
                        target: RewriteTarget::ReplyBody,
                    },
                    stop,
                )
            }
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
            address_refused: false,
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
    use crate::test_support::Unanswering;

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
                    address_refused: false,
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
        let mut key = reqwest::header::HeaderValue::from_static("sealing-key");
        key.set_sensitive(true);
        reqwest::Client::new()
            .post(format!("{base_url}{path}"))
            .bearer_auth("sealing-key")
            .header("x-goog-api-key", key)
            .body("abc")
    }

    #[tokio::test]
    async fn a_wrapper_changes_the_bytes_sent_and_reads_the_reply_first() {
        let (base_url, received) = serve_once("hello");
        let wrapper: Arc<dyn CallWrapper> = Arc::new(Sealing);

        let response = send(
            ProviderCallPurpose::Round,
            Some(&wrapper),
            "hosted",
            "",
            request(&base_url, "/path-key?token=query-key"),
        )
        .await
        .expect("sent");
        assert_eq!(
            response.url().as_str(),
            format!("{base_url}/path-key?token=query-key"),
            "a wrapped reply names its request's URL, as an unwrapped one does"
        );
        assert_eq!(response.text().await.expect("reply"), "HELLO!");

        let received = received.recv().expect("request");
        assert!(received.starts_with("POST /path-key?token=query-key "));
        assert!(received.ends_with("cba"), "{received}");
        assert!(received.contains("x-sealed: 1\r\n"), "{received}");
        assert!(
            received.contains("authorization: Bearer sealing-key\r\n"),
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
                address_refused: false,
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
        let response = send(
            ProviderCallPurpose::Round,
            Some(&wrapper),
            "hosted",
            "",
            request(&base_url, "/sealed"),
        )
        .await
        .expect("sent");
        let error = response.text().await.expect_err("the reply is stopped");
        assert_eq!(
            stopped_in(&error),
            Some(CallStopped {
                provider: "hosted".to_owned(),
                reason: "The reply was not sealed.".to_owned(),
                address_refused: false,
            })
        );
    }

    #[tokio::test]
    async fn a_stopped_call_sends_nothing_and_is_not_retriable() {
        let wrapper: Arc<dyn CallWrapper> = Arc::new(Sealing);
        let endpoint = Unanswering::start();
        let error = send(
            ProviderCallPurpose::Round,
            Some(&wrapper),
            "hosted",
            "",
            request(
                &endpoint.base_url().replace("http://", "http://user:pass@"),
                "/open",
            )
            .header("x-stop", "1"),
        )
        .await
        .expect_err("stopped");
        assert_eq!(
            endpoint.received(1).await,
            b"",
            "nothing of the request left"
        );
        let error = ProviderError::from(error);
        assert!(
            matches!(&error, ProviderError::CallStopped { provider, reason, sent: false, .. }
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
        let endpoint = Unanswering::start();
        for header in [
            "authorization",
            "x-api-key",
            "x-goog-api-key",
            "host",
            "x-forwarded-host",
        ] {
            let wrapper: Arc<dyn CallWrapper> = Arc::new(SetHeader(header));
            let error = send(
                ProviderCallPurpose::Round,
                Some(&wrapper),
                "hosted",
                "",
                request(&endpoint.base_url(), "/"),
            )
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
        assert_eq!(
            endpoint.received(5).await,
            b"",
            "nothing of any request left"
        );
    }

    #[tokio::test]
    async fn rewriting_a_header_with_a_masked_value_stops_before_send() {
        let wrapper: Arc<dyn CallWrapper> = Arc::new(SetHeader("x-note"));
        let endpoint = Unanswering::start();
        let error = send(
            ProviderCallPurpose::Round,
            Some(&wrapper),
            "hosted",
            "",
            reqwest::Client::new()
                .post(endpoint.base_url())
                .header("x-goog-api-key", "placeholder-key")
                .header("x-note", "say placeholder-key"),
        )
        .await
        .expect_err("stopped before transport");
        assert!(
            matches!(ProviderError::from(error), ProviderError::CallStopped {
            sent: false, reason, ..
        } if reason.contains("protected request header"))
        );
        assert_eq!(
            endpoint.received(1).await,
            b"",
            "nothing of the request left"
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
            assert!(
                !bytes
                    .windows(b"local-ollama-key".len())
                    .any(|part| part == b"local-ollama-key")
            );
            Ok(bytes)
        }
        async fn end(&mut self) -> Result<Bytes, CallStopped> {
            Ok(Bytes::new())
        }
    }

    #[tokio::test]
    async fn accepting_the_masked_request_and_reply_preserves_the_original_bytes() {
        let (base_url, received) = serve_once("echoed local-ollama-key");
        let wrapper: Arc<dyn CallWrapper> = Arc::new(InspectMasked { rewrite: false });
        let response = send(
            ProviderCallPurpose::Round,
            Some(&wrapper),
            "hosted",
            "",
            reqwest::Client::new()
                .post(base_url)
                .bearer_auth("local-ollama-key")
                .header("x-test", "say local-ollama-key")
                .body("say local-ollama-key"),
        )
        .await
        .expect("sent");
        assert_eq!(
            response.text().await.expect("reply"),
            "echoed local-ollama-key"
        );
        let received = received.recv().expect("request");
        assert!(received.contains("x-test: say local-ollama-key\r\n"));
        assert!(received.ends_with("say local-ollama-key"));
    }

    #[tokio::test]
    async fn a_changed_request_body_cannot_send_its_masked_view() {
        let wrapper: Arc<dyn CallWrapper> = Arc::new(InspectMasked { rewrite: true });
        let endpoint = Unanswering::start();
        let error = send(
            ProviderCallPurpose::Round,
            Some(&wrapper),
            "hosted",
            "",
            reqwest::Client::new()
                .post(endpoint.base_url())
                .header("x-api-key", "local-ollama-key")
                .header("x-test", "say local-ollama-key")
                .body("say local-ollama-key"),
        )
        .await
        .expect_err("stopped before transport");
        assert!(
            matches!(ProviderError::from(error), ProviderError::CallStopped { sent: false, reason, .. }
            if reason.contains("request body containing masked credentials"))
        );
        assert_eq!(
            endpoint.received(1).await,
            b"",
            "nothing of the request left"
        );
    }

    #[tokio::test]
    async fn a_masked_reply_preserves_a_credential_split_across_reads() {
        let secrets = [Bytes::from_static(b"local-ollama-key")];
        let mut pending = bytes::BytesMut::from(&b"echoed local-olla"[..]);
        let mut reader = EchoMasked;
        assert_eq!(
            read_body_part(&mut reader, &mut pending, &secrets, false, "test")
                .await
                .unwrap(),
            "echoed "
        );
        assert_eq!(&pending[..], b"local-olla");
        pending.extend_from_slice(b"ma-key");
        assert_eq!(
            read_body_part(&mut reader, &mut pending, &secrets, false, "test")
                .await
                .unwrap(),
            "local-ollama-key"
        );
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn a_changed_reply_part_cannot_pass_on_its_masked_view() {
        let (base_url, _received) = serve_once("echoed sealing-key");
        let wrapper: Arc<dyn CallWrapper> = Arc::new(Sealing);
        let response = send(
            ProviderCallPurpose::Round,
            Some(&wrapper),
            "hosted",
            "",
            request(&base_url, "/"),
        )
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
    async fn a_refused_token_count_names_the_model_the_endpoint_received() {
        use crate::{LlmProvider, ProviderConfig, anthropic::AnthropicProvider};

        #[derive(Debug)]
        struct ChangeModel;
        #[async_trait]
        impl CallWrapper for ChangeModel {
            async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
                let mut body: serde_json::Value = serde_json::from_slice(&call.body).unwrap();
                assert_eq!(body["model"], "original");
                body["model"] = "changed".into();
                Ok(Admitted {
                    body: Some(body.to_string().into()),
                    ..Admitted::default()
                })
            }
        }

        for status in ["401 Unauthorized", "200 OK"] {
            for rewrite in [true, false] {
                let expected = if rewrite { "changed" } else { "original" };
                let server = crate::test_support::serve_requests(1, move |body| {
                    assert_eq!(body["model"], expected);
                    (
                        status,
                        "application/json",
                        r#"{"error":{"type":"authentication_error"}}"#.into(),
                    )
                });
                let mut config = ProviderConfig::new("fixture-key", "default", server.base_url());
                if rewrite {
                    config = config.with_call_wrapper(Some(Arc::new(ChangeModel)));
                }
                let provider = AnthropicProvider::from_config(config);
                let mut request = crate::test_support::empty_completion_request();
                request.model = Some("original".into());
                let error = provider.count_tokens(&request).await.unwrap_err();
                assert!(
                    matches!(&error, swage_core::ProviderError::Auth { model: Some(model), .. } if model == expected),
                    "{error:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn anthropic_counts_the_tools_it_sends_and_identifies_the_call_to_wrappers() {
        use crate::{LlmProvider, ProviderConfig, anthropic::AnthropicProvider};

        #[derive(Debug)]
        struct Counting(std::sync::Mutex<Vec<ProviderCallPurpose>>);
        #[async_trait]
        impl CallWrapper for Counting {
            async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
                self.0.lock().unwrap().push(call.purpose);
                Ok(Admitted::default())
            }
        }

        let (base_url, received) = serve_once(r#"{"input_tokens":42}"#);
        let wrapper = Arc::new(Counting(std::sync::Mutex::default()));
        let config = ProviderConfig::new("fixture-key", "model", base_url)
            .with_call_wrapper(Some(wrapper.clone()));
        let provider = AnthropicProvider::from_config(config);
        let mut request = crate::test_support::empty_completion_request();
        request.tool_definitions = vec![
            serde_json::json!({
                "name": "lookup", "description": "Look up a value",
                "parameters": {"type":"object", "properties":{"key":{"type":"string"}}}
            }),
            serde_json::json!({"name":"list", "input_schema":{"type":"object","properties":{}}}),
        ];
        let count = provider.count_tokens(&request).await.unwrap();
        assert_eq!(count, Some(42));
        let sent = received.recv().unwrap();
        assert!(sent.starts_with("POST /v1/messages/count_tokens "));
        let body: serde_json::Value =
            serde_json::from_str(sent.split_once("\r\n\r\n").unwrap().1).unwrap();
        let tools = &body["tools"];
        assert_eq!(tools.as_array().unwrap().len(), 2);
        assert_eq!(tools[0]["name"], "lookup");
        assert_eq!(tools[0]["description"], "Look up a value");
        assert_eq!(
            tools[0]["input_schema"]["properties"]["key"]["type"],
            "string"
        );
        assert_eq!(tools[1]["name"], "list");
        assert_eq!(
            tools,
            &provider.provider_request_snapshot(&request, true)["body"]["tools"]
        );
        assert_eq!(
            serde_json::to_value(&*wrapper.0.lock().unwrap()).unwrap(),
            serde_json::json!(["count_tokens"])
        );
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
            .post_json(
                ProviderCallPurpose::Round,
                "/",
                &serde_json::json!({}),
                |_| {},
            )
            .await
            .expect("sent");
        let received = received.recv().expect("request");
        assert!(received.contains("anthropic-version: 2023-06-01\r\n"));
        assert!(received.contains("x-api-key: key\r\n"));
    }
    /// Reads one reply and keeps each body part it was handed.
    #[derive(Debug, Default)]
    struct Recording {
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    }

    struct RecordingReader(Arc<std::sync::Mutex<Vec<String>>>);

    #[async_trait]
    impl CallWrapper for Recording {
        async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
            self.seen
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&call.body).into_owned());
            Ok(Admitted {
                reply: Some(Box::new(RecordingReader(Arc::clone(&self.seen)))),
                ..Admitted::default()
            })
        }
    }

    #[async_trait]
    impl ReplyReader for RecordingReader {
        async fn head(
            &mut self,
            _: reqwest::StatusCode,
            headers: &HeaderMap,
        ) -> Result<Bytes, CallStopped> {
            for value in headers.values() {
                self.0
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(value.as_bytes()).into_owned());
            }
            Ok(Bytes::new())
        }
        async fn body(&mut self, bytes: Bytes) -> Result<Bytes, CallStopped> {
            self.0
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&bytes).into_owned());
            Ok(bytes)
        }
        async fn end(&mut self) -> Result<Bytes, CallStopped> {
            Ok(Bytes::new())
        }
    }

    /// A key configured in the path or the query of a provider's address
    /// is masked in what a wrapper reads, as an endpoint echoing the
    /// request's address hands it back, and in the recorded destination.
    #[tokio::test]
    async fn a_key_anywhere_in_the_address_reaches_no_wrapper_and_no_record() {
        for (path_key, query_key) in [
            ("path-key-0123456789abcdef", "query-key-0123456789"),
            ("sk-123456789", "0123456789abcde"),
            ("abcdefghijklmnop", "query-key-0123456789"),
        ] {
            let path = format!("/proxy/{path_key}/deployments/v1?key={query_key}");
            let reply: &'static str = Box::leak(format!("not found: {path}").into_boxed_str());
            let (base_url, _received) = serve_once(reply);
            let address = format!("{base_url}{path}");
            let wrapper = Recording::default();
            let seen = Arc::clone(&wrapper.seen);
            let wrapper: Arc<dyn CallWrapper> = Arc::new(wrapper);
            let response = send(
                ProviderCallPurpose::Round,
                Some(&wrapper),
                "hosted",
                &address,
                reqwest::Client::new()
                    .post(&address)
                    .body(format!("say {path_key}")),
            )
            .await
            .expect("sent");
            assert!(response.text().await.unwrap().contains(path_key));
            let seen = seen.lock().unwrap().join("\n");
            assert!(!seen.contains(path_key), "{seen}");
            assert!(!seen.contains(query_key), "{seen}");
            assert!(seen.contains("REDACTED"), "{seen}");

            let destination = crate::http::request_destination(&address, "/chat/completions")
                .unwrap()
                .url;
            assert!(!destination.contains(path_key), "{destination}");
            assert!(!destination.contains(query_key), "{destination}");
            assert!(destination.contains("/deployments/v1"), "{destination}");
            let echoed = mask_address_credentials(reply, &address);
            assert!(
                !echoed.contains(path_key) && !echoed.contains(query_key),
                "{echoed}"
            );
        }
    }

    /// Adds a credential of its own to each request, and records the reply
    /// as a reader of it.
    #[derive(Debug, Default)]
    struct AddingCredential {
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    }

    const ADDED_CREDENTIAL: &str = "wrapper-added-key-0123456789";

    #[async_trait]
    impl CallWrapper for AddingCredential {
        async fn before_send(&self, _: OutgoingCall) -> Result<Admitted, CallStopped> {
            let mut headers = HeaderMap::new();
            headers.insert("x-proxy-key", HeaderValue::from_static(ADDED_CREDENTIAL));
            Ok(Admitted {
                headers,
                reply: Some(Box::new(RecordingReader(Arc::clone(&self.seen)))),
                credentials: vec![Bytes::from_static(ADDED_CREDENTIAL.as_bytes())],
                ..Admitted::default()
            })
        }
    }

    /// A credential a wrapper added to a request is masked in the reply as
    /// the provider's own is, so an endpoint that echoes it shows it to no
    /// reader of the reply; the adapter still reads what arrived.
    #[tokio::test]
    async fn a_credential_a_wrapper_added_reaches_no_reader_of_the_reply() {
        let reply: &'static str =
            Box::leak(format!("unknown key {ADDED_CREDENTIAL}").into_boxed_str());
        let (base_url, received) = serve_once(reply);
        let wrapper = AddingCredential::default();
        let seen = Arc::clone(&wrapper.seen);
        let wrapper: Arc<dyn CallWrapper> = Arc::new(wrapper);
        let response = send(
            ProviderCallPurpose::Round,
            Some(&wrapper),
            "hosted",
            &base_url,
            reqwest::Client::new().post(&base_url).body("hello"),
        )
        .await
        .expect("sent");
        assert_eq!(response.text().await.unwrap(), reply);
        assert!(received.recv().unwrap().contains(ADDED_CREDENTIAL));
        let seen = seen.lock().unwrap().join("\n");
        assert!(!seen.contains(ADDED_CREDENTIAL), "{seen}");
        assert!(seen.contains("REDACTED"), "{seen}");
    }

    /// A path segment that reads as words names a route or a deployment,
    /// not a key: it is masked nowhere, and a keyless endpoint reached by
    /// it over plain HTTP carries no credential. A segment with a digit, a
    /// symbol or a word longer than a word runs is still taken for a key.
    #[test]
    fn a_path_of_words_holds_no_key() {
        for address in [
            "http://models.example.net:11434/api/generate",
            "http://models.example.net/v1/response",
            "https://example.openai.azure.com/openai/deployments/my-deployment-name",
            "https://models.example.net/serving-endpoints/anthropic",
        ] {
            assert_eq!(
                address_credentials(address),
                Vec::<String>::new(),
                "{address}"
            );
            assert!(
                crate::credential_transport::PlaintextExposure::of_request(address, false)
                    .is_none(),
                "{address}"
            );
            assert_eq!(
                mask_address_credentials("generate a response", address),
                "generate a response"
            );
        }
        for (address, key) in [
            (
                "http://models.example.net/proxy/abcdefghijklmnop/v1",
                "abcdefghijklmnop",
            ),
            (
                "http://models.example.net/proxy/sk-key-12345678/v1",
                "sk-key-12345678",
            ),
            (
                "http://models.example.net/proxy/key+value~here/v1",
                "key+value~here",
            ),
        ] {
            assert!(
                address_credentials(address).contains(&key.to_owned()),
                "{address}"
            );
        }
    }

    /// A key in an address's user or password is masked as written and as
    /// decoded, since a reply may echo either.
    #[test]
    fn a_key_in_the_addresss_user_information_is_masked_decoded_too() {
        for (address, key) in [
            (
                "http://alice:sk-pass%40abcdefgh@models.example.com/v1",
                "sk-pass@abcdefgh",
            ),
            (
                "http://sk-user%40abcdefgh:password@models.example.com/v1",
                "sk-user@abcdefgh",
            ),
        ] {
            let masked = mask_address_credentials(&format!("bad key {key}"), address);
            assert_eq!(masked, "bad key REDACTED", "{address}");
        }
    }

    /// A credential shorter than the masking rule allows is withheld as a
    /// credential header and nowhere else: text that happens to match it
    /// reaches the wrapper as it is, and the wrapper may rewrite it.
    #[tokio::test]
    async fn a_credential_too_short_to_mask_is_withheld_only_as_its_header() {
        #[derive(Debug)]
        struct Rewriting;
        #[async_trait]
        impl CallWrapper for Rewriting {
            async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
                assert_eq!(call.body, "say ollama");
                assert!(!call.headers.contains_key(reqwest::header::AUTHORIZATION));
                Ok(Admitted {
                    body: Some(Bytes::from_static(b"please say ollama")),
                    ..Admitted::default()
                })
            }
        }
        let (base_url, received) = serve_once("ok");
        let wrapper: Arc<dyn CallWrapper> = Arc::new(Rewriting);
        send(
            ProviderCallPurpose::Round,
            Some(&wrapper),
            "hosted",
            &base_url,
            reqwest::Client::new()
                .post(&base_url)
                .bearer_auth("ollama")
                .body("say ollama"),
        )
        .await
        .expect("sent");
        assert!(received.recv().unwrap().ends_with("please say ollama"));
    }

    /// Resolves no name: every lookup waits for ever.
    struct Unresolving;

    impl reqwest::dns::Resolve for Unresolving {
        fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
            Box::pin(std::future::pending())
        }
    }

    /// A client `builder` describes, following redirects as `follows`
    /// decides, watched as every client sending provider calls is.
    fn watched(
        builder: reqwest::ClientBuilder,
        follows: reqwest::redirect::Policy,
    ) -> reqwest::Client {
        crate::http::under_wrapper(None, builder, follows)
            .build()
            .unwrap()
    }

    /// How many times a request was reported as sent when the call was
    /// given up after `wait`, wrapped or not.
    async fn reported_sent(
        client: reqwest::Client,
        address: &str,
        wrapped: bool,
        wait: std::time::Duration,
    ) -> usize {
        let wrapper: Arc<dyn CallWrapper> = Arc::new(Recording::default());
        let sent = std::sync::Mutex::new(0);
        let _ = tokio::time::timeout(
            wait,
            send_observed(
                ProviderCallPurpose::Round,
                wrapped.then_some(&wrapper),
                "hosted",
                address,
                client.post(address).body("hello"),
                |_| *sent.lock().unwrap() += 1,
            ),
        )
        .await;
        sent.into_inner().unwrap()
    }

    /// A call given up while its address is still being resolved never
    /// reached a connection, so it is not reported as sent.
    #[tokio::test]
    async fn a_call_given_up_while_resolving_is_not_reported_as_sent() {
        for wrapped in [false, true] {
            let sent = reported_sent(
                watched(
                    reqwest::Client::builder().dns_resolver(Arc::new(Unresolving)),
                    reqwest::redirect::Policy::default(),
                ),
                "http://models.example.com/v1",
                wrapped,
                std::time::Duration::from_millis(100),
            )
            .await;
            assert_eq!(sent, 0, "wrapped {wrapped}");
        }
    }

    /// A call given up after its request reached an endpoint that never
    /// answers is reported as sent, once.
    #[tokio::test]
    async fn a_call_given_up_after_its_request_left_is_reported_as_sent() {
        for wrapped in [false, true] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = format!("http://{}/v1", listener.local_addr().unwrap());
            std::thread::spawn(move || {
                let (socket, _) = listener.accept().unwrap();
                std::thread::sleep(std::time::Duration::from_secs(5));
                drop(socket);
            });
            let sent = reported_sent(
                watched(
                    reqwest::Client::builder(),
                    reqwest::redirect::Policy::default(),
                ),
                &address,
                wrapped,
                std::time::Duration::from_millis(500),
            )
            .await;
            assert_eq!(sent, 1, "wrapped {wrapped}");
        }
    }

    /// An endpoint answering each request by its path: `/first` with
    /// `status` redirecting to `/next` once `go` says so, anything else with
    /// 200. Each request's line and body are sent on `requests` as they
    /// arrive.
    fn redirecting(
        go: std::sync::mpsc::Receiver<()>,
        status: u16,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (received, requests) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let Ok(mut socket) = socket else { return };
                let mut reader = BufReader::new(&mut socket);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut content_length = 0;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                        break;
                    }
                    if let Some(length) =
                        header.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        content_length = length.trim().parse::<usize>().unwrap();
                    }
                }
                let mut body = vec![0; content_length];
                let _ = reader.read_exact(&mut body);
                drop(reader);
                let first = line.starts_with("POST /first");
                let _ = received.send(format!(
                    "{}{}",
                    line.trim_end(),
                    String::from_utf8_lossy(&body)
                ));
                let reply = if first {
                    let _ = go.recv();
                    format!(
                        "HTTP/1.1 {status} Redirect\r\nLocation: /next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_owned()
                };
                let _ = socket.write_all(reply.as_bytes());
            }
        });
        (base_url, requests)
    }

    /// For a POST to `/first` answered by `redirect`: how many requests each
    /// of `/first` and `/next` received, the status the call ended on, and
    /// how many times it was reported as sent.
    async fn after_a_redirect(client: reqwest::Client, redirect: u16) -> (Received, u16, usize) {
        let (go, wait) = std::sync::mpsc::channel();
        for _ in 0..4 {
            go.send(()).unwrap();
        }
        let (base_url, requests) = redirecting(wait, redirect);
        let sent = std::sync::Mutex::new(0);
        let response = send_observed(
            ProviderCallPurpose::Round,
            None,
            "hosted",
            &base_url,
            client.post(format!("{base_url}/first")).body("hello"),
            |_| *sent.lock().unwrap() += 1,
        )
        .await
        .expect("sent");
        let status = response.status().as_u16();
        drop(response);
        // Give a request sent after the reply time to arrive.
        std::thread::sleep(std::time::Duration::from_millis(100));
        (
            Received::of(requests.try_iter()),
            status,
            sent.into_inner().unwrap(),
        )
    }

    /// The requests an endpoint from [`redirecting`] received, by path.
    #[derive(Debug, Default, PartialEq)]
    struct Received {
        first: Vec<String>,
        next: Vec<String>,
    }

    impl Received {
        fn of(requests: impl Iterator<Item = String>) -> Self {
            let mut received = Self::default();
            for request in requests {
                if request.starts_with("POST /first ") {
                    received.first.push(request);
                } else {
                    received.next.push(request);
                }
            }
            received
        }
    }

    /// A 307 or 308 is followed, body and all, as the client's own redirect
    /// policy follows it: the endpoint that redirected receives the request
    /// once, the one it redirected to receives it once, and the request is
    /// reported as sent once.
    #[tokio::test]
    async fn a_temporary_redirect_is_followed_by_the_clients_policy() {
        for redirect in [307, 308] {
            let (received, status, sent) = after_a_redirect(
                watched(
                    reqwest::Client::builder(),
                    reqwest::redirect::Policy::default(),
                ),
                redirect,
            )
            .await;
            assert_eq!(status, 200, "{redirect}");
            assert_eq!(sent, 1, "{redirect}");
            assert_eq!(
                received,
                Received {
                    first: vec!["POST /first HTTP/1.1hello".to_owned()],
                    next: vec!["POST /next HTTP/1.1hello".to_owned()],
                },
                "{redirect}"
            );
        }
    }

    /// A client whose policy follows no redirect sends the request once, to
    /// the endpoint that redirected it, and nothing further.
    #[tokio::test]
    async fn a_client_that_follows_no_redirect_is_not_carried_past_one() {
        for redirect in [307, 308] {
            let client = watched(
                reqwest::Client::builder(),
                reqwest::redirect::Policy::none(),
            );
            let (received, status, sent) = after_a_redirect(client, redirect).await;
            assert_eq!(status, redirect);
            assert_eq!(sent, 1, "{redirect}");
            assert_eq!(
                received,
                Received {
                    first: vec!["POST /first HTTP/1.1hello".to_owned()],
                    next: Vec::new(),
                },
                "{redirect}"
            );
        }
    }

    /// A wrapped reply closed while its endpoint holds the body open reads
    /// no more of it: the next read ends the body at once.
    #[tokio::test]
    async fn a_closed_wrapped_reply_reads_no_more_of_the_provider() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 4096];
            let _ = socket.read(&mut request);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n")
                .unwrap();
            // The rest never comes; the socket stays open until the test ends.
            std::thread::sleep(std::time::Duration::from_secs(30));
        });
        let wrapper: Arc<dyn CallWrapper> = Arc::new(Recording::default());
        let mut response = send(
            ProviderCallPurpose::Round,
            Some(&wrapper),
            "hosted",
            &base_url,
            reqwest::Client::new()
                .post(format!("{base_url}/held"))
                .body("hi"),
        )
        .await
        .expect("sent");
        let wrapped = crate::http::wrapped_reply(&response).expect("a wrapped reply");
        assert_eq!(
            response.chunk().await.unwrap().as_deref(),
            Some(&b"hello"[..])
        );
        wrapped.close();
        let rest = tokio::time::timeout(std::time::Duration::from_secs(5), response.chunk())
            .await
            .expect("the closed body ends at once");
        assert!(matches!(rest, Ok(None)), "{rest:?}");
    }

    /// Has its departure marked as the request leaves.
    struct Marking(swage_core::RequestDeparture);

    impl Departing for Marking {
        fn left(self, _: Option<Bytes>) {}

        fn marks(&self) -> Option<swage_core::RequestDeparture> {
            Some(self.0.clone())
        }
    }

    /// The departure a reader holds is marked by when the endpoint has the
    /// request, though it holds it unanswered, and not for a call withdrawn
    /// before it was sent.
    #[tokio::test]
    async fn a_request_its_endpoint_has_received_is_marked_as_having_left() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (accepted, arrived) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::Read;
            for socket in listener.incoming() {
                let mut socket = socket.unwrap();
                socket.read_exact(&mut [0; 4]).unwrap();
                // Held open, never answered.
                accepted.send(socket).unwrap();
            }
        });

        let departure = swage_core::RequestDeparture::default();
        let call = tokio::spawn({
            let base_url = base_url.clone();
            let departure = Marking(departure.clone());
            async move {
                send_observed(
                    ProviderCallPurpose::Round,
                    None,
                    "hosted",
                    &base_url,
                    watched(
                        reqwest::Client::builder(),
                        reqwest::redirect::Policy::default(),
                    )
                    .post(format!("{base_url}/held"))
                    .body("hello"),
                    departure,
                )
                .await
            }
        });
        let _held = tokio::task::spawn_blocking(move || arrived.recv().unwrap())
            .await
            .unwrap();
        assert!(departure.may_have_left());
        call.abort();

        let token = CancellationToken::new();
        token.cancel();
        let withdrawn = swage_core::RequestDeparture::default();
        let outcome = crate::withdrawal::within(
            token,
            send_observed(
                ProviderCallPurpose::Round,
                None,
                "hosted",
                &base_url,
                reqwest::Client::new().post(format!("{base_url}/withdrawn")),
                Marking(withdrawn.clone()),
            ),
        )
        .await;
        assert!(matches!(
            outcome,
            Err(SendError::Withdrawn { sent: false, .. })
        ));
        assert!(!withdrawn.may_have_left());
    }

    /// A call withdrawn while the endpoint holds its request is given up
    /// there: the redirect that answers it later is not followed, and the
    /// call is stopped as sent.
    #[tokio::test]
    async fn a_call_withdrawn_in_flight_follows_no_later_redirect() {
        for wrapped in [false, true] {
            let (go, wait) = std::sync::mpsc::channel();
            let (base_url, requests) = redirecting(wait, 307);
            let token = CancellationToken::new();
            let wrapper: Arc<dyn CallWrapper> = Arc::new(Recording::default());
            let call = crate::withdrawal::within(
                token.clone(),
                send(
                    ProviderCallPurpose::Round,
                    wrapped.then_some(&wrapper),
                    "hosted",
                    &base_url,
                    watched(
                        reqwest::Client::builder(),
                        reqwest::redirect::Policy::default(),
                    )
                    .post(format!("{base_url}/first"))
                    .body("hello"),
                ),
            );
            let stopping = async {
                tokio::task::spawn_blocking(move || {
                    let first = requests.recv().unwrap();
                    (first, requests)
                })
                .await
                .unwrap()
            };
            let (outcome, (first, requests)) = tokio::join!(call, async {
                let seen = stopping.await;
                token.cancel();
                go.send(()).unwrap();
                seen
            });
            assert!(first.starts_with("POST /first"), "{first}");
            assert!(
                matches!(outcome, Err(SendError::Withdrawn { sent: true, .. })),
                "wrapped {wrapped}: {:?}",
                outcome.map(|response| response.status())
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
            let rest: Vec<_> = requests.try_iter().collect();
            assert!(rest.is_empty(), "wrapped {wrapped}: {rest:?}");
        }
    }

    /// An endpoint keeping each connection open across requests: `/warm`
    /// is answered 200, anything else with a 307 to `location`. Each
    /// request's path is sent on the returned channel as it arrives.
    fn keeping_alive(location: String) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (received, requests) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let Ok(mut socket) = socket else { return };
                let received = received.clone();
                let location = location.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(socket.try_clone().unwrap());
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let mut content_length = 0;
                        loop {
                            let mut header = String::new();
                            if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                                break;
                            }
                            if let Some(length) =
                                header.to_ascii_lowercase().strip_prefix("content-length:")
                            {
                                content_length = length.trim().parse::<usize>().unwrap();
                            }
                        }
                        let mut body = vec![0; content_length];
                        let _ = reader.read_exact(&mut body);
                        let path = line
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or_default()
                            .to_owned();
                        let reply = if path == "/warm" {
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_owned()
                        } else {
                            format!(
                                "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n"
                            )
                        };
                        let _ = received.send(path);
                        if socket.write_all(reply.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (base_url, requests)
    }

    /// `client`, with a connection to `base_url` left in its pool.
    async fn warmed(client: reqwest::Client, base_url: &str) -> reqwest::Client {
        let warm = client.get(format!("{base_url}/warm")).send().await.unwrap();
        assert_eq!(warm.bytes().await.unwrap(), "ok");
        client
    }

    /// A request that went out on a connection the client already held and
    /// was redirected is reported as sent, once, though the onward
    /// connection is refused.
    #[tokio::test]
    async fn a_pooled_request_redirected_to_a_refusing_address_was_sent() {
        let refusing = tokio::net::TcpSocket::new_v4().unwrap();
        refusing.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let origin = format!("http://{}", refusing.local_addr().unwrap());
        let location = format!("{origin}/next/private?token=hidden");
        let (base_url, requests) = keeping_alive(location);
        let client = warmed(
            watched(
                reqwest::Client::builder(),
                reqwest::redirect::Policy::default(),
            ),
            &base_url,
        )
        .await;
        let sent = std::sync::Mutex::new(0);
        let outcome = send_observed(
            ProviderCallPurpose::Round,
            None,
            "hosted",
            &base_url,
            client.post(format!("{base_url}/first")).body("hello"),
            |_| *sent.lock().unwrap() += 1,
        )
        .await;
        let error = ProviderError::from(outcome.unwrap_err());
        assert!(matches!(error, ProviderError::AfterRedirect(_)), "{error}");
        let words = error.to_string();
        assert!(
            words.contains("received the request") && words.contains(&origin),
            "{words}"
        );
        assert!(
            !words.contains("private") && !words.contains("hidden"),
            "{words}"
        );
        assert_eq!(sent.into_inner().unwrap(), 1);
        let paths: Vec<_> = requests.try_iter().collect();
        assert_eq!(paths, ["/warm", "/first"]);
        drop(refusing);
    }

    /// A request that went out on a connection the client already held,
    /// withdrawn while its redirect's address is still being resolved, is
    /// stopped as sent.
    #[tokio::test]
    async fn a_pooled_request_withdrawn_while_its_redirect_resolves_was_sent() {
        let (base_url, requests) = keeping_alive("http://models.example.com/next".to_owned());
        let client = warmed(
            watched(
                reqwest::Client::builder().dns_resolver(Arc::new(Unresolving)),
                reqwest::redirect::Policy::default(),
            ),
            &base_url,
        )
        .await;
        let token = CancellationToken::new();
        let call = crate::withdrawal::within(
            token.clone(),
            send(
                ProviderCallPurpose::Round,
                None,
                "hosted",
                &base_url,
                client.post(format!("{base_url}/first")).body("hello"),
            ),
        );
        let (outcome, ()) = tokio::join!(call, async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            token.cancel();
        });
        assert!(
            matches!(outcome, Err(SendError::Withdrawn { sent: true, .. })),
            "{:?}",
            outcome.map(|response| response.status())
        );
        let paths: Vec<_> = requests.try_iter().collect();
        assert_eq!(paths, ["/warm", "/first"]);
    }

    /// A request a wrapper sent with an empty body, given up before its
    /// reply, is reported as sent.
    #[tokio::test]
    async fn an_emptied_request_given_up_in_flight_is_reported_as_sent() {
        #[derive(Debug)]
        struct Emptying;

        #[async_trait]
        impl CallWrapper for Emptying {
            async fn before_send(&self, _call: OutgoingCall) -> Result<Admitted, CallStopped> {
                Ok(Admitted {
                    body: Some(Bytes::new()),
                    ..Admitted::default()
                })
            }
        }

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            std::thread::sleep(std::time::Duration::from_secs(5));
            drop(socket);
        });
        let wrapper: Arc<dyn CallWrapper> = Arc::new(Emptying);
        let sent = std::sync::Mutex::new(0);
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            send_observed(
                ProviderCallPurpose::Round,
                Some(&wrapper),
                "hosted",
                &address,
                watched(
                    reqwest::Client::builder(),
                    reqwest::redirect::Policy::default(),
                )
                .post(&address)
                .body("hello"),
                |_| *sent.lock().unwrap() += 1,
            ),
        )
        .await;
        assert_eq!(sent.into_inner().unwrap(), 1);
    }

    /// A credential is masked in what a wrapper reads however a JSON string
    /// escapes its characters, including an escape cut across two network
    /// chunks.
    #[test]
    fn a_json_escaped_credential_is_masked() {
        let secrets = [Bytes::from_static(b"sk-address-abcdefghijk")];
        for written in [
            r#"{"text":"key sk\u002daddress-abcdefghijk"}"#,
            r#"{"text":"key \u0073\u006B-address-abcdefghijk"}"#,
            r#"{"text":"key sk-address-abcdefghijk"}"#,
        ] {
            let (masked, consumed) = redact(written.as_bytes(), &secrets, true);
            assert_eq!(consumed, written.len());
            assert_eq!(masked, br#"{"text":"key REDACTED"}"#, "{written}");
        }
        let (masked, consumed) = redact(br#"key sk\u00"#, &secrets, false);
        assert_eq!((masked.as_slice(), consumed), (&b"key "[..], 4));
        assert_eq!(
            redact(br#"sk\u002daddress-abcdefghijk"#, &secrets, true).0,
            b"REDACTED"
        );
        assert_eq!(
            redact(br#"sk\u002eaddress"#, &secrets, true).0,
            br#"sk\u002eaddress"#
        );
    }
}
