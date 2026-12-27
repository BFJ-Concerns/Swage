//! Securing `https` connections with a TLS implementation of the caller's.
//!
//! Not part of upstream reqwest: this file and the lines that call it are
//! what `vendor/reqwest-secure-connect.patch` adds.

use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use http::Uri;
use hyper::rt::{Read, ReadBufCursor, Write};
use hyper_util::client::legacy::connect::{Connected, Connection, HttpInfo};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::connect::BoxConn;
use crate::error::BoxError;

pub(crate) type Opened = Arc<Mutex<Option<HttpInfo>>>;

pub(crate) type Dialling =
    Pin<Box<dyn Future<Output = Result<BoxConn, BoxError>> + Send + 'static>>;

/// Opens and secures every `https` connection a client makes over TCP,
/// directly or through an HTTP proxy, in place of its TLS backend
/// ([`ClientBuilder::secure_connect`](crate::ClientBuilder::secure_connect)).
///
/// It is handed a [`Dialler`] rather than an open connection, so it may dial
/// the server more than once before it has one to give back.
pub trait SecureConnect: Send + Sync + 'static {
    /// Secure a connection to `server`, whose host is the name its peer is
    /// to be verified for. HTTP/2 may be agreed only where `http2` says so:
    /// a connection to a proxy carries a request for a tunnel in HTTP/1.1.
    fn secure_connect(&self, server: Uri, http2: bool, dialler: Dialler) -> SecureConnecting;
}

/// An error of a [`SecureConnect`] that the person who made the request can
/// act on. The [`Error`](crate::Error) of a request it fails gives its words
/// after its own, where it leaves every other cause to its
/// [`source`](std::error::Error::source).
#[derive(Debug)]
pub struct Explained(BoxError);

impl Explained {
    /// `error`, told in the words of the request it fails.
    pub fn new(error: impl Into<BoxError>) -> Self {
        Self(error.into())
    }

    pub(crate) fn beneath(error: &crate::Error) -> Option<&Self> {
        let mut next = std::error::Error::source(error);
        while let Some(error) = next {
            if let Some(explained) = error.downcast_ref() {
                return Some(explained);
            }
            next = error.source();
        }
        None
    }
}

impl fmt::Display for Explained {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for Explained {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}

/// The future of one [`SecureConnect::secure_connect`].
pub type SecureConnecting =
    Pin<Box<dyn Future<Output = Result<SecuredConnection, BoxError>> + Send + 'static>>;

/// Opens connections to one server as the client is set to: its resolver,
/// timeouts, proxy and socket options are all in force.
pub struct Dialler {
    open: Box<dyn Fn() -> Dialling + Send + Sync>,
    /// The addresses of the connection last opened, for a reply to name.
    opened: Opened,
}

impl Dialler {
    pub(crate) fn new(open: impl Fn() -> Dialling + Send + Sync + 'static) -> Self {
        Self {
            open: Box::new(open),
            opened: Opened::default(),
        }
    }

    pub(crate) fn opened(&self) -> Opened {
        Arc::clone(&self.opened)
    }

    /// Open a new connection to the server, with nothing yet sent on it.
    pub async fn dial(&self) -> Result<Dialled, BoxError> {
        let connection = (self.open)().await?;
        let mut described = http::Extensions::new();
        connection.connected().get_extras(&mut described);
        *self.opened.lock().unwrap_or_else(PoisonError::into_inner) = described.remove();
        Ok(Dialled(TokioIo::new(connection)))
    }
}

impl fmt::Debug for Dialler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dialler").finish_non_exhaustive()
    }
}

/// An open connection to a server, not yet secured.
pub struct Dialled(TokioIo<BoxConn>);

impl fmt::Debug for Dialled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dialled").finish_non_exhaustive()
    }
}

impl AsyncRead for Dialled {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for Dialled {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

trait Stream: AsyncRead + AsyncWrite + Send + Sync + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Sync + Unpin> Stream for T {}

/// A connection a [`SecureConnect`] has secured and verified.
pub struct SecuredConnection {
    stream: TokioIo<Box<dyn Stream>>,
    http2: bool,
    opened: Option<HttpInfo>,
}

impl SecuredConnection {
    /// `stream`, carrying HTTP/2 where the server chose it (`http2`) and
    /// HTTP/1.1 otherwise.
    pub fn new(
        stream: impl AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static,
        http2: bool,
    ) -> Self {
        Self {
            stream: TokioIo::new(Box::new(stream)),
            http2,
            opened: None,
        }
    }

    pub(crate) fn opened_as(mut self, opened: &Opened) -> Self {
        self.opened = opened
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        self
    }
}

impl fmt::Debug for SecuredConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecuredConnection")
            .field("http2", &self.http2)
            .finish_non_exhaustive()
    }
}

impl Connection for SecuredConnection {
    fn connected(&self) -> Connected {
        let connected = match &self.opened {
            Some(opened) => Connected::new().extra(opened.clone()),
            None => Connected::new(),
        };
        if self.http2 {
            connected.negotiated_h2()
        } else {
            connected
        }
    }
}

impl Read for SecuredConnection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl Write for SecuredConnection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}
