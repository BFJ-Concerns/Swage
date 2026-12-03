//! Operator pairing for an isolated source launch.
//!
//! Both start modes attach to the keeper through the canonical data root's
//! protected installation slot. Only a new keeper calls `reserve`. Each
//! gateway receives a duplicate reservation through its private supervisor
//! handoff. Keep the descriptors alive while that gateway can exercise
//! authority, including over an already authenticated WebSocket.
//!
//! The installation bootstrap credential authenticates only the local CLI
//! on the private Unix socket. At the reserved origin, code redemption
//! returns this reservation's paired credential. The HTTP verifier and the
//! issuer of single-use WebSocket tickets use that same credential. Pass it
//! privately to the verified child. It stays out of discovery, the admission
//! cookie, URLs, environment, command line and audit records.
//!
//! The launcher prints the origin and supplies it to the CLI through the
//! private slot. Serve the UI, redemption and API only at its exact HTTP
//! authority. Check a browser's Origin against it when present, including at
//! upgrade. Raw IP and forwarded host aliases cannot select an origin. The
//! browser keeps proof in that origin's IndexedDB. The CLI keys its protected
//! pairing by the same origin and connects directly to the held IPv4 address,
//! preserving Host and bypassing DNS, proxies and redirects.
//!
//! On keeper loss, close bootstrap and reap its gateway, sockets and placements.
//! The locked directory fences replacement until the last old verifier exits.
//! Start pairing only after the replacement has published its own origin
//! atomically in the private slot. An interrupted start retries from a live
//! keeper or acquires a new reservation. Disk metadata cannot restore one.
//! The person opens the newly printed URL in the same profile and pairs once.
//! Old tabs, service workers and saved CLI credentials belong to the retired
//! origin, and every new verifier rejects the retired credential.

use std::fs::File;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::os::fd::{AsFd, OwnedFd};

use tokio::net::TcpSocket;
use url::{Host, Origin};

use crate::access_gate::random_hex;

/// A keeper and its gateway generations share the same kernel resources.
/// The public origin and the secret credential are independently random.
pub(crate) struct IsolatedOrigin {
    pub(crate) policy_directory: File,
    pub(crate) listener: TcpListener,
    pub(crate) ipv6_guard: OwnedFd,
    pub(crate) origin: String,
    pub(crate) paired_credential: String,
}

impl IsolatedOrigin {
    /// The provisioner supplies a fresh open of the verified, stable policy
    /// directory for this canonical root. Contention means attach to the
    /// existing keeper or wait for teardown before retrying.
    pub(crate) fn reserve(policy_directory: File, port: u16) -> io::Result<Self> {
        policy_directory.try_lock()?;
        let ipv4 = TcpSocket::new_v4()?;
        ipv4.set_reuseaddr(true)?;
        ipv4.bind((Ipv4Addr::LOCALHOST, port).into())?;
        let listener = ipv4.listen(128)?.into_std()?;
        let port = listener.local_addr()?.port();

        // Browsers can resolve *.localhost to either loopback. Reserve ::1
        // without listening so the browser falls back to our IPv4 listener.
        let guard = TcpSocket::new_v6()?;
        guard.bind(SocketAddr::new(Ipv6Addr::LOCALHOST.into(), port))?;

        let hostname = Host::Domain(format!("{}.localhost", random_hex(16)));
        let origin = Origin::Tuple("http".into(), hostname, port).ascii_serialization();
        Ok(Self {
            policy_directory,
            listener,
            ipv6_guard: guard.as_fd().try_clone_to_owned()?,
            origin,
            paired_credential: random_hex(32),
        })
    }

    /// Inputs to one authenticated child handoff. Duplicating the locked
    /// directory preserves its open file description and hence its lock.
    pub(crate) fn for_gateway(&self) -> io::Result<Self> {
        Ok(Self {
            policy_directory: self.policy_directory.try_clone()?,
            listener: self.listener.try_clone()?,
            ipv6_guard: self.ipv6_guard.try_clone()?,
            origin: self.origin.clone(),
            paired_credential: self.paired_credential.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pairing_follows_the_reservation_even_when_the_next_keeper_gets_the_same_port() {
        let slot = tempfile::tempdir().unwrap();
        let open_slot = || File::open(slot.path()).unwrap();
        let keeper = IsolatedOrigin::reserve(open_slot(), 0).unwrap();
        let port = keeper.listener.local_addr().unwrap().port();
        let first = keeper.for_gateway().unwrap();
        let saved = (first.origin.clone(), first.paired_credential.clone());
        drop(first);

        let restarted = keeper.for_gateway().unwrap();
        assert_eq!(restarted.origin, saved.0);
        assert_eq!(restarted.paired_credential, saved.1);
        drop(keeper);
        assert!(matches!(
            IsolatedOrigin::reserve(open_slot(), 0),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock
        ));
        drop(restarted);

        let replacement = IsolatedOrigin::reserve(open_slot(), port).unwrap();
        assert_ne!(replacement.origin, saved.0);
        assert_ne!(replacement.paired_credential, saved.1);
    }
}
