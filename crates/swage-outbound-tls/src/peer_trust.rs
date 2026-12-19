//! Whose certificate a client accepts.

use rustls::pki_types::CertificateDer;

/// The certificates a client accepts from its peer.
///
/// This is where a client says whom it trusts. reqwest ignores what a
/// builder is told of certificates once it carries a configuration from this
/// crate, so `add_root_certificate` and `tls_certs_only` on such a builder do
/// nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerTrust(pub(crate) Roots);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Roots {
    /// The machine's certificate store, and these roots beside it.
    MachineStore {
        beside: Vec<CertificateDer<'static>>,
    },
    /// No root at all.
    None,
}

impl PeerTrust {
    /// A peer the machine's certificate store vouches for, verified as the
    /// platform verifies one.
    pub fn machine_store() -> Self {
        Self::machine_store_and([])
    }

    /// A peer the machine's certificate store vouches for, or one of `roots`
    /// does. The roots are for a peer the machine's store does not know,
    /// which is how a test trusts its own.
    pub fn machine_store_and(roots: impl IntoIterator<Item = CertificateDer<'static>>) -> Self {
        Self(Roots::MachineStore {
            beside: roots.into_iter().collect(),
        })
    }

    /// No peer: every certificate is refused. A client that speaks only
    /// plain HTTP or plain WebSocket takes this, since it never reads the
    /// machine's certificate store and so is made on a machine that has
    /// none.
    pub fn no_certificate() -> Self {
        Self(Roots::None)
    }

    /// [`machine_store`](Self::machine_store) for an address whose scheme is
    /// secured, `https` or `wss`, and [`no_certificate`](Self::no_certificate)
    /// for any other.
    ///
    /// This is for a client that stays on its address's scheme. One that
    /// follows a redirect from a plain address to a secured one needs the
    /// machine's store whatever its address says.
    pub fn for_address(address: &str) -> Self {
        let secured = address
            .trim_start()
            .split_once("://")
            .is_some_and(|(scheme, _)| {
                scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("wss")
            });
        if secured {
            Self::machine_store()
        } else {
            Self::no_certificate()
        }
    }
}

impl Default for PeerTrust {
    fn default() -> Self {
        Self::machine_store()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_secured_address_needs_the_machines_store() {
        for secured in [
            "https://gateway.example",
            " HTTPS://gateway.example",
            "wss://gateway.example/ws",
        ] {
            assert_eq!(PeerTrust::for_address(secured), PeerTrust::machine_store());
        }
        for plain in [
            "http://127.0.0.1:3000",
            "ws://127.0.0.1:3000/ws",
            "gateway.example",
        ] {
            assert_eq!(PeerTrust::for_address(plain), PeerTrust::no_certificate());
        }
    }
}
