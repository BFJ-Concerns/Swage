//! The TLS of every connection Swage opens.
//!
//! Every client that dials out takes its TLS from this crate, whichever crate
//! builds it: provider calls, model listings, fetches, channels, deliveries,
//! and the command line's and a device's link to a gateway. A client is made
//! by one of three functions, each given the [`PeerTrust`] its peer is
//! verified by:
//!
//! - [`http_client_builder`] for a `reqwest` client;
//! - [`websocket_connector`] for a `tokio-tungstenite` socket;
//! - [`client_config`] for a connection the caller secures itself.
//!
//! `reqwest::Client::new`, `reqwest::Client::builder` and
//! `tokio_tungstenite::connect_async` configure their own TLS and are not
//! used for a connection that leaves the machine.
//!
//! What the three share is the configuration [`client_config`] makes:
//!
//! - It is built on [`provider`], so a peer is offered a post-quantum key
//!   exchange and signature first and P-384 or P-521 next, and a peer that
//!   has only classical algorithms still connects ([`provider`](mod@provider)
//!   gives the order).
//! - It names no key exchange group from an earlier connection, so every
//!   connection opens with the provider's first key share, whatever the peer
//!   chose last time.
//! - It verifies the peer as the platform does, against the machine's
//!   certificate store and any roots the caller's [`PeerTrust`] adds.
//!
//! rustls speaks TLS 1.2 and 1.3 with an ECDHE or post-quantum key exchange
//! and an AEAD cipher suite. A peer that offers only finite-field DHE or RSA
//! key exchange, only CBC suites, or only TLS 1.0 or 1.1 is refused by every
//! client made here.

mod peer_trust;
pub mod provider;
mod session_store;
#[cfg(any(test, feature = "test-fixtures"))]
pub mod test_peer;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use rustls::client::Resumption;
use rustls::{ClientConfig, RootCertStore};

pub use peer_trust::PeerTrust;
use peer_trust::Roots;
pub use provider::{OtherProviderInstalled, install, provider};

/// This machine cannot verify a TLS peer, so a client that would need to
/// cannot be made: it has no certificate store that can be read, for
/// instance.
#[derive(Debug, thiserror::Error)]
#[error("this machine cannot verify a TLS peer: {0}")]
pub struct PeerVerificationUnavailable(rustls::Error);

/// The TLS configuration of a connection to a peer verified as `trust` says.
///
/// It offers no application protocol; a caller that negotiates one sets
/// `alpn_protocols` on what it is given. Each configuration remembers its own
/// sessions, so connections resume only among those made from the same one.
pub fn client_config(trust: &PeerTrust) -> Result<ClientConfig, PeerVerificationUnavailable> {
    let provider = Arc::clone(&provider::SHARED);
    let versions = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(PeerVerificationUnavailable)?;
    let mut config = match &trust.0 {
        Roots::MachineStore { beside } => {
            let verifier = if beside.is_empty() {
                rustls_platform_verifier::Verifier::new(provider)
            } else {
                rustls_platform_verifier::Verifier::new_with_extra_roots(
                    beside.iter().cloned(),
                    provider,
                )
            }
            .map_err(PeerVerificationUnavailable)?;
            versions
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(verifier))
                .with_no_client_auth()
        }
        Roots::None => versions
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth(),
    };
    config.resumption = Resumption::store(Arc::new(session_store::SessionsWithoutGroup::new()));
    Ok(config)
}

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
    let mut config = client_config(trust)?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    // reqwest takes the configuration only as the `rustls::ClientConfig` of
    // the rustls it is itself built on, and otherwise fails the build of the
    // client; this crate's tests build one.
    Ok(reqwest::Client::builder().tls_backend_preconfigured(config))
}

/// The connector a `tokio-tungstenite` socket is opened with
/// (`connect_async_tls_with_config`), its peer verified as `trust` says.
pub fn websocket_connector(
    trust: &PeerTrust,
) -> Result<tokio_tungstenite::Connector, PeerVerificationUnavailable> {
    Ok(tokio_tungstenite::Connector::Rustls(Arc::new(
        client_config(trust)?,
    )))
}
