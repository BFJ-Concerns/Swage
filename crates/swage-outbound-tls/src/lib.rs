//! The TLS of every connection Swage opens.
//!
//! Every client that dials out takes its TLS from this crate, whichever crate
//! builds it: provider calls, model listings, fetches, channels, deliveries,
//! and the command line's and a device's link to a gateway. A client is made
//! in one of three ways, each given the [`PeerTrust`] its peer is verified by:
//!
//! - [`http_client_builder`] for a `reqwest` client;
//! - [`open_websocket`] for a `tokio-tungstenite` socket;
//! - [`Connector`] for a connection the caller dials itself.
//!
//! `reqwest::Client::new`, `reqwest::Client::builder` and
//! `tokio_tungstenite::connect_async` configure their own TLS, or have none,
//! and are not used for a connection that leaves the machine.
//!
//! All three are a [`Connector`] underneath, which first offers a peer the
//! best there is:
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
//! A server too old for that is then asked in older ways ([`connector`]). One
//! that a current mainstream operating system would connect to by default is
//! connected to with nothing said. Any other is refused with [`TooOld`],
//! unless a person has allowed it ([`allow_old_servers`]).
//!
//! A connection that fails, by any of the three, says why in words for a
//! person ([`ConnectFailure`]).

mod allowed;
mod connector;
mod failure;
mod http;
mod old_ways;
mod peer_trust;
pub mod provider;
mod session_store;
#[cfg(any(test, feature = "test-fixtures"))]
pub mod test_peer;
#[cfg(test)]
mod tests;
mod websocket;

use std::sync::Arc;

use rustls::client::Resumption;
use rustls::{ClientConfig, RootCertStore};

pub use allowed::allow_old_servers;
pub use connector::{ConnectError, Connection, Connector, TooOld, WrongCertificate};
pub use failure::{ConnectFailure, in_words as connect_failure_in_words};
pub use http::http_client_builder;
pub use old_ways::{OldStream, Session, Version};
pub use peer_trust::PeerTrust;
use peer_trust::Roots;
pub use provider::{OtherProviderInstalled, install, provider};
pub use websocket::{Socket, WebSocketError, open_websocket};

/// This machine cannot verify a TLS peer, so a client that would need to
/// cannot be made: it has no certificate store that can be read, for
/// instance.
#[derive(Debug, thiserror::Error)]
#[error("this machine cannot verify a TLS peer: {0}")]
pub struct PeerVerificationUnavailable(rustls::Error);

/// The TLS configuration of a connection to a peer verified as `trust` says.
///
/// It offers no application protocol. Each configuration remembers its own
/// sessions, so connections resume only among those made from the same one.
fn client_config(trust: &PeerTrust) -> Result<ClientConfig, PeerVerificationUnavailable> {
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
