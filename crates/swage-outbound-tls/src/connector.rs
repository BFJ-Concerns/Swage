//! Securing a connection, whatever the age of the server.
//!
//! Every connection is asked for on what rustls speaks. Only where the server
//! fails that handshake as an old one does is it dialled again and asked in
//! the older ways ([`crate::old_ways`]):
//!
//! 1. on what a current mainstream operating system accepts by default, from
//!    TLS 1.0 up. A server that then exchanges too short a finite-field key is
//!    asked once more for another key exchange;
//! 2. where the server has nothing of that either, on whatever this OpenSSL
//!    speaks. What this makes is kept only for a server a person has allowed
//!    ([`crate::allow_old_servers`]). For any other it is closed with nothing
//!    sent on it, and says what the server is refused for.
//!
//! Each of those hellos still offers everything rustls did, ahead of the old,
//! so a failure somebody between Swage and the server brought about gains
//! them nothing: a server that has better chooses it, and that session is
//! dropped and the first failure told ([`Session::is_old`]). The version is
//! no different: every hello offers TLS 1.3 and 1.2 with whatever is older,
//! none is ever sent that leaves them out, and a hello altered on its way to
//! leave them out fails the handshake. One kind of server is an exception. A
//! server that itself prefers an old suite to a strong one it also has, in
//! the newest version it has, chooses the old one when it is offered both.
//! Such a server is met on the strong suite while its first handshake is let
//! through.
//!
//! Nothing is remembered of a server between connections, so one that is
//! brought up to date is met on its new algorithms the next time.

use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use rustls::client::Resumption;
use rustls::pki_types::ServerName;
use rustls::{AlertDescription, CertificateError, ClientConfig};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_rustls::client::TlsStream;

use crate::allowed;
use crate::failure;
use crate::old_ways::{OldStream, OldWays, OldWaysError, Session, Terms};
use crate::{PeerTrust, PeerVerificationUnavailable, client_config};

/// Secures connections to peers verified by one [`PeerTrust`].
///
/// A clone shares what the connector it was cloned from has loaded and
/// remembers.
#[derive(Clone)]
pub struct Connector {
    config: Arc<ClientConfig>,
    old_ways: Arc<OldWays>,
}

impl fmt::Debug for Connector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connector").finish_non_exhaustive()
    }
}

impl Connector {
    /// A connector that offers no application protocol, and resumes a session
    /// only with a peer it made one with itself.
    pub fn new(trust: &PeerTrust) -> Result<Self, PeerVerificationUnavailable> {
        Ok(Self {
            config: Arc::new(client_config(trust)?),
            old_ways: Arc::new(OldWays::new(trust.clone())),
        })
    }

    /// The same connector, offering `protocols` by their ALPN names, the
    /// preferred first. A server too old for rustls is only ever offered
    /// HTTP/1.1.
    pub fn speaking(mut self, protocols: &[&[u8]]) -> Self {
        Arc::make_mut(&mut self.config).alpn_protocols =
            protocols.iter().map(|protocol| protocol.to_vec()).collect();
        self
    }

    /// The same connector, making a full handshake for every connection.
    pub fn resuming_nothing(mut self) -> Self {
        Arc::make_mut(&mut self.config).resumption = Resumption::disabled();
        self
    }

    /// A secured connection to `host` on `port`, its peer verified as `host`.
    ///
    /// `dial` opens a connection to the server with nothing yet sent on it.
    /// It is called once, and up to three times more for a server that is or
    /// seems old.
    pub async fn connect<S, E, Dialling>(
        &self,
        host: &str,
        port: u16,
        dial: impl Fn() -> Dialling,
    ) -> Result<Connection<S>, ConnectError<E>>
    where
        Dialling: Future<Output = Result<S, E>>,
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let host = host.trim_matches(['[', ']']);
        let name = ServerName::try_from(host.to_owned())
            .map_err(|_| ConnectError::Name(host.to_owned()))?;
        let stream = dial().await.map_err(ConnectError::Dial)?;
        let connector = tokio_rustls::TlsConnector::from(Arc::clone(&self.config));
        let first = match connector.connect(name, stream).await {
            Ok(stream) => return Ok(Connection::Current(Box::new(stream))),
            Err(error) => error,
        };
        if !may_be_old(&first) {
            return Err(ConnectError::Handshake(first));
        }

        // What the first failure says stands unless an older way of asking
        // shows it was the server's age.
        for terms in [Terms::CurrentSystems, Terms::Anything] {
            let stream = dial().await.map_err(ConnectError::Dial)?;
            let mut old = match self.old_ways.handshake(terms, host, stream).await {
                Ok(old) => old,
                Err(OldWaysError::Refused(error)) => {
                    tracing::debug!(host, port, ?terms, error, "no older TLS session either");
                    continue;
                }
                Err(OldWaysError::Certificate(wrong)) => {
                    return Err(ConnectError::Certificate(WrongCertificate(wrong)));
                }
                Err(OldWaysError::Unavailable(error)) => {
                    tracing::warn!(error, "an old server could not be asked for older TLS");
                    break;
                }
            };
            if old.session().has_short_finite_field() {
                let without = Terms::CurrentSystemsWithoutFiniteFields;
                let stream = dial().await.map_err(ConnectError::Dial)?;
                if let Ok(other) = self.old_ways.handshake(without, host, stream).await
                    && other.session().beyond_current().is_empty()
                {
                    old = other;
                }
            }
            if !old.session().is_old() {
                break;
            }
            let beyond_current = old.session().beyond_current();
            if beyond_current.is_empty() {
                report(host, port, old.session(), false);
                return Ok(Connection::Old(Box::new(old)));
            }
            return match allowed::leave_for(host, port) {
                Ok(leave) => {
                    report(host, port, old.session(), true);
                    Ok(Connection::Old(Box::new(old.while_allowed(leave))))
                }
                Err(named_in) => Err(ConnectError::TooOld(TooOld {
                    server: if host.contains(':') {
                        format!("[{host}]:{port}")
                    } else {
                        format!("{host}:{port}")
                    },
                    offers: beyond_current,
                    named_in,
                })),
            };
        }
        Err(ConnectError::Handshake(first))
    }
}

fn report(host: &str, port: u16, session: &Session, by_leave: bool) {
    tracing::info!(
        host,
        port,
        version = %session.version,
        cipher_suite = session.cipher_suite,
        by_leave,
        "connected to a server with older TLS"
    );
}

/// Whether a handshake that failed with `error` may have failed for the
/// server's age: the server broke it off or answered with something rustls
/// does not speak, or its certificate is signed in a way rustls does not
/// verify. A certificate that is wrong in any other way, a server that wants
/// one of Swage, and one that does not know the host are none of those.
fn may_be_old(error: &io::Error) -> bool {
    let Some(error) = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<rustls::Error>())
    else {
        return matches!(
            error.kind(),
            io::ErrorKind::UnexpectedEof
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::BrokenPipe
        );
    };
    match error {
        rustls::Error::AlertReceived(alert) => !matches!(
            alert,
            AlertDescription::UnrecognisedName
                | AlertDescription::CertificateRequired
                | AlertDescription::AccessDenied
                | AlertDescription::NoApplicationProtocol
                | AlertDescription::UserCanceled
        ),
        rustls::Error::InvalidCertificate(wrong) => {
            matches!(
                wrong,
                CertificateError::BadSignature
                    | CertificateError::UnsupportedSignatureAlgorithmContext { .. }
                    | CertificateError::UnsupportedSignatureAlgorithmForPublicKeyContext { .. }
            )
        }
        rustls::Error::PeerIncompatible(_)
        | rustls::Error::PeerMisbehaved(_)
        | rustls::Error::InvalidMessage(_)
        | rustls::Error::InappropriateMessage { .. }
        | rustls::Error::InappropriateHandshakeMessage { .. } => true,
        _ => false,
    }
}

/// Why a connection could not be secured.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError<E> {
    #[error("{0}")]
    Dial(E),
    #[error("'{0}' is not a name a peer can be verified for")]
    Name(String),
    #[error("{0}")]
    Handshake(io::Error),
    #[error(transparent)]
    Certificate(WrongCertificate),
    #[error(transparent)]
    TooOld(TooOld),
}

impl<E: std::error::Error + 'static> ConnectError<E> {
    /// Why the connection was not made, in words for a person that follow a
    /// sentence naming the server.
    pub fn in_words(&self) -> String {
        match self {
            Self::Dial(error) => failure::in_words(error),
            Self::Handshake(error) => failure::in_words(error),
            Self::Certificate(error) => failure::in_words(error),
            Self::Name(_) | Self::TooOld(_) => self.to_string(),
        }
    }
}

/// An old server's certificate that is not one Swage accepts for its host, in
/// OpenSSL's words.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid peer certificate: {0}")]
pub struct WrongCertificate(pub(crate) String);

/// A server no current mainstream operating system connects to by default,
/// which no one has allowed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "{server} is too old for Swage to connect to: the best it offers is {}, which no current \
     operating system accepts by default. To connect to it anyway, add {server} to {named_in}",
    .offers.join(" and ")
)]
pub struct TooOld {
    /// The server as a person allows it: its host and port.
    pub server: String,
    /// What it was refused for, in words.
    pub offers: Vec<String>,
    /// Where a person allows it, in words that follow "add it to".
    pub named_in: &'static str,
}

impl TooOld {
    /// The refusal `error` carries, where that is why it failed: as an error
    /// of this crate's, or somewhere beneath one of a client built here.
    pub fn beneath<'a>(error: &'a (dyn std::error::Error + 'static)) -> Option<&'a Self> {
        let mut next = Some(error);
        while let Some(error) = next {
            if let Some(refused) = error.downcast_ref::<Self>() {
                return Some(refused);
            }
            next = error.source();
        }
        None
    }
}

/// A secured connection to a verified peer.
#[derive(Debug)]
pub enum Connection<S> {
    /// In a session rustls made.
    Current(Box<TlsStream<S>>),
    /// In one with a server too old for it.
    Old(Box<OldStream<S>>),
}

impl<S> Connection<S> {
    /// The connection beneath, as it was dialled.
    pub fn get_ref(&self) -> &S {
        match self {
            Self::Current(stream) => stream.get_ref().0,
            Self::Old(stream) => stream.get_ref(),
        }
    }

    /// The application protocol the peer chose, by its ALPN name.
    pub fn protocol(&self) -> Option<&[u8]> {
        match self {
            Self::Current(stream) => stream.get_ref().1.alpn_protocol(),
            Self::Old(stream) => stream.protocol(),
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for Connection<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Current(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Old(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for Connection<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Current(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Old(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Current(stream) => Pin::new(stream).poll_flush(cx),
            Self::Old(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Current(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Old(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}
