//! What a client remembers of a peer between connections.

use rustls::NamedGroup;
use rustls::client::{
    ClientSessionMemoryCache, ClientSessionStore, Tls12ClientSessionValue, Tls13ClientSessionValue,
};
use rustls::pki_types::ServerName;

/// How many sessions one configuration remembers, which is rustls's own
/// default.
const REMEMBERED_SESSIONS: usize = 256;

/// A client's remembered sessions, without the key exchange group each peer
/// last chose.
///
/// rustls opens a connection with a key share for the group its store names
/// for the peer, before the first group in the provider's order. A peer once
/// met on a classical group would be offered that group's share first from
/// then on, and would take it even after it had come to offer a post-quantum
/// one. This store names no group, so every connection opens with the share
/// the provider puts first. Sessions are resumed as rustls resumes them.
#[derive(Debug)]
pub(crate) struct SessionsWithoutGroup(ClientSessionMemoryCache);

impl SessionsWithoutGroup {
    pub(crate) fn new() -> Self {
        Self(ClientSessionMemoryCache::new(REMEMBERED_SESSIONS))
    }
}

impl ClientSessionStore for SessionsWithoutGroup {
    fn set_kx_hint(&self, _: ServerName<'static>, _: NamedGroup) {}

    fn kx_hint(&self, _: &ServerName<'_>) -> Option<NamedGroup> {
        None
    }

    fn set_tls12_session(&self, server_name: ServerName<'static>, value: Tls12ClientSessionValue) {
        self.0.set_tls12_session(server_name, value);
    }

    fn tls12_session(&self, server_name: &ServerName<'_>) -> Option<Tls12ClientSessionValue> {
        self.0.tls12_session(server_name)
    }

    fn remove_tls12_session(&self, server_name: &ServerName<'static>) {
        self.0.remove_tls12_session(server_name);
    }

    fn insert_tls13_ticket(
        &self,
        server_name: ServerName<'static>,
        value: Tls13ClientSessionValue,
    ) {
        self.0.insert_tls13_ticket(server_name, value);
    }

    fn take_tls13_ticket(
        &self,
        server_name: &ServerName<'static>,
    ) -> Option<Tls13ClientSessionValue> {
        self.0.take_tls13_ticket(server_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_group_a_peer_chose_is_not_named_for_its_next_connection() {
        let sessions = SessionsWithoutGroup::new();
        let peer = ServerName::try_from("peer.example").unwrap();
        sessions.set_kx_hint(peer.clone(), NamedGroup::secp384r1);
        assert_eq!(sessions.kx_hint(&peer), None);
    }
}
