//! WebSocket connections.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite;
use tungstenite::client::IntoClientRequest;
use tungstenite::error::UrlError;
use tungstenite::handshake::client::Response;

use crate::connector::ConnectError;
use crate::{Connection, Connector, PeerTrust, PeerVerificationUnavailable, TooOld};

/// Why a WebSocket could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum WebSocketError {
    #[error(transparent)]
    Unavailable(#[from] PeerVerificationUnavailable),
    /// No connection was made, for the reason given in words for a person.
    #[error("{0}")]
    NotConnected(String),
    #[error(transparent)]
    TooOld(TooOld),
    #[error(transparent)]
    WebSocket(#[from] tungstenite::Error),
}

/// Open the WebSocket `request` names, `ws` or `wss`, verifying the peer of
/// a `wss` one as `trust` says. The WebSocket's own settings are
/// `tungstenite`'s defaults.
pub async fn open_websocket(
    request: impl IntoClientRequest,
    trust: &PeerTrust,
) -> Result<(WebSocketStream<Socket>, Response), WebSocketError> {
    let request = request.into_client_request()?;
    let address = request.uri();
    let secured = match address.scheme_str() {
        Some("ws") => false,
        Some("wss") => true,
        _ => return Err(tungstenite::Error::Url(UrlError::UnsupportedUrlScheme).into()),
    };
    let host = address
        .host()
        .ok_or(tungstenite::Error::Url(UrlError::NoHostName))?
        .trim_matches(['[', ']']);
    let port = address.port_u16().unwrap_or(if secured { 443 } else { 80 });
    let dial = || TcpStream::connect((host, port));
    let socket = if secured {
        Connector::new(trust)?
            .connect(host, port, dial)
            .await
            .map(Socket::Secured)
            .map_err(|error| match error {
                ConnectError::TooOld(refused) => WebSocketError::TooOld(refused),
                other => WebSocketError::NotConnected(other.in_words()),
            })?
    } else {
        Socket::Plain(
            dial()
                .await
                .map_err(|error| WebSocketError::NotConnected(crate::failure::in_words(&error)))?,
        )
    };
    Ok(tokio_tungstenite::client_async(request, socket).await?)
}

/// What a WebSocket opened here runs on.
#[derive(Debug)]
pub enum Socket {
    Plain(TcpStream),
    Secured(Connection<TcpStream>),
}

impl AsyncRead for Socket {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Secured(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Socket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Secured(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Secured(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Secured(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}
