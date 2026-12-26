//! The servers a person lets Swage connect to although no current system
//! would.
//!
//! The list belongs to the process: every client this crate makes reads it as
//! it connects, so a server allowed or no longer allowed takes effect on the
//! next connection, with no client made again. A connection that only the
//! list allowed is closed when its server leaves the list ([`Leave`]).

use std::collections::HashMap;
use std::sync::{LazyLock, PoisonError, RwLock};

use tokio_util::sync::CancellationToken;

/// A server by the host and port a connection to it names.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Server {
    host: String,
    port: u16,
}

impl Server {
    /// `host` as a URL gives it or as it is typed: its case, the brackets
    /// around an IPv6 address and a trailing dot name no other server.
    fn new(host: &str, port: u16) -> Self {
        let host = host.trim_matches(['[', ']']);
        Self {
            host: host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase(),
            port,
        }
    }
}

#[derive(Debug)]
struct Allowed {
    /// Where a person names a server, in words that follow "add it to".
    named_in: &'static str,
    servers: HashMap<Server, Leave>,
}

static ALLOWED: LazyLock<RwLock<Allowed>> = LazyLock::new(|| {
    RwLock::new(Allowed {
        named_in: "the old servers Swage may connect to",
        servers: HashMap::new(),
    })
});

/// A person's leave to connect to one server, for as long as it stands.
#[derive(Debug, Clone, Default)]
pub(crate) struct Leave(CancellationToken);

impl Leave {
    /// Resolves once the leave has been taken back.
    pub(crate) fn taken_back(self) -> impl Future<Output = ()> + Send + Sync {
        self.0.cancelled_owned()
    }
}

/// Allow connections to `servers`, each a host and port, whatever protocol
/// version and algorithms they offer, and to no other server that no current
/// system connects to.
///
/// A server that was allowed and is not among `servers` is allowed no longer:
/// the connections to it that needed the leave are closed.
///
/// `named_in` is where a person of this process changes the list, in words
/// that follow "add it to": a server refused for its age is refused with them
/// ([`TooOld`](crate::TooOld)).
pub fn allow_old_servers<Host: AsRef<str>>(
    named_in: &'static str,
    servers: impl IntoIterator<Item = (Host, u16)>,
) {
    let mut allowed = ALLOWED.write().unwrap_or_else(PoisonError::into_inner);
    allowed.named_in = named_in;
    let mut before = std::mem::take(&mut allowed.servers);
    for (host, port) in servers {
        let server = Server::new(host.as_ref(), port);
        let leave = before.remove(&server);
        allowed
            .servers
            .entry(server)
            .or_insert_with(|| leave.unwrap_or_default());
    }
    for leave in before.into_values() {
        leave.0.cancel();
    }
}

/// The leave to connect to `host` on `port`, or where a person would give it.
pub(crate) fn leave_for(host: &str, port: u16) -> Result<Leave, &'static str> {
    let allowed = ALLOWED.read().unwrap_or_else(PoisonError::into_inner);
    allowed
        .servers
        .get(&Server::new(host, port))
        .cloned()
        .ok_or(allowed.named_in)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_is_the_same_however_its_host_is_written() {
        assert_eq!(
            Server::new("Printer.Example.", 443),
            Server::new("printer.example", 443)
        );
        assert_eq!(Server::new("[FD00::1]", 443), Server::new("fd00::1", 443));
        assert_ne!(
            Server::new("printer.example", 443),
            Server::new("printer.example", 8443)
        );
    }
}
