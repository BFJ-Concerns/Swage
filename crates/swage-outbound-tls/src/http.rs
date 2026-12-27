//! `reqwest` clients.

use http::Uri;
use reqwest::secure_connect::{Dialler, SecureConnect, SecureConnecting, SecuredConnection};

use crate::connector::ConnectError;
use crate::failure::ExplainFailures;
use crate::{Connector, PeerTrust, PeerVerificationUnavailable, client_config};

const HTTP2: &[u8] = b"h2";
const HTTP1: &[u8] = b"http/1.1";
const HTTPS_PORT: u16 = 443;

/// A builder for a `reqwest` client whose peers are verified as `trust`
/// says, offering HTTP/2 and HTTP/1.1.
///
/// Everything else about the client is the caller's to set on the builder:
/// its timeouts, headers, redirects and proxy. Its TLS is settled here, and
/// reqwest ignores the builder's own TLS settings from here on, the roots it
/// trusts among them ([`PeerTrust`]).
pub fn http_client_builder(
    trust: &PeerTrust,
) -> Result<reqwest::ClientBuilder, PeerVerificationUnavailable> {
    let connector = Connector::new(trust)?;
    Ok(reqwest::Client::builder()
        // reqwest configures TLS as it builds a client, whoever secures its
        // connections, and would read the machine's store again for it.
        .tls_backend_preconfigured(client_config(&PeerTrust::no_certificate())?)
        .secure_connect(HttpConnector {
            http1: connector.clone().speaking(&[HTTP1]),
            http2: connector.speaking(&[HTTP2, HTTP1]),
        })
        .connector_layer(ExplainFailures))
}

struct HttpConnector {
    http2: Connector,
    http1: Connector,
}

impl SecureConnect for HttpConnector {
    fn secure_connect(&self, server: Uri, http2: bool, dialler: Dialler) -> SecureConnecting {
        let connector = if http2 { &self.http2 } else { &self.http1 }.clone();
        Box::pin(async move {
            let host = server.host().unwrap_or_default();
            let port = server.port_u16().unwrap_or(HTTPS_PORT);
            let connection = connector
                .connect(host, port, || dialler.dial())
                .await
                .map_err(|error| match error {
                    // As it was before it reached here, so that what reqwest
                    // and its callers look for beneath an error is there.
                    ConnectError::Dial(error) => error,
                    ConnectError::TooOld(error) => error.into(),
                    ConnectError::Certificate(error) => error.into(),
                    ConnectError::Handshake(error) => error.into(),
                    other => other.to_string().into(),
                })?;
            let http2 = connection.protocol() == Some(HTTP2);
            Ok(SecuredConnection::new(connection, http2))
        })
    }
}
