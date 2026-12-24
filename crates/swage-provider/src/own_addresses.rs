//! Which addresses are this machine's own.
//!
//! Two questions are asked, and each is answered so that a failure to find
//! out gives nothing away:
//!
//! - **Is this peer the machine itself?** ([`is_held`]) A yes lets the peer
//!   in, so only an address an interface holds is one, and a caller that is
//!   handed an error refuses.
//! - **Would a connection there reach a service on this machine?**
//!   ([`leads_here`]) A yes closes the address, so anything that might lead
//!   here does.
//!
//! Whether a socket can be bound to an address answers neither. Linux binds
//! one to nearly any address where `net.ipv4.ip_nonlocal_bind` or its IPv6
//! twin is on, as fail-over and load-balancing set-ups have it.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

/// Whether one of this machine's interfaces holds `ip` now, loopback among
/// them. The interfaces are read at each call, since an address comes and
/// goes with its network.
pub fn is_held(ip: IpAddr) -> io::Result<bool> {
    is_among(ip, interface_addresses)
}

/// Whether a connection to `ip` reaches this machine: an address it holds,
/// an unspecified one, which connects to loopback, or one of a range its
/// routes deliver to itself. Every address does where the interfaces cannot
/// be read.
pub fn leads_here(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    ip.is_unspecified()
        || is_routed_to_itself(ip)
        || is_held(ip).unwrap_or_else(|error| {
            tracing::warn!(%error, %ip, "cannot read this machine's interfaces; the address is taken as this machine's own");
            true
        })
}

/// `ip` and each address `read` gives are compared in their canonical form,
/// so that an IPv4-mapped IPv6 peer is judged as the IPv4 one it is.
fn is_among(ip: IpAddr, read: impl FnOnce() -> io::Result<Vec<IpAddr>>) -> io::Result<bool> {
    let ip = ip.to_canonical();
    // The whole loopback range is the machine's, and an interface names one
    // address of it.
    Ok(ip.is_loopback() || read()?.iter().any(|held| held.to_canonical() == ip))
}

/// Whether the machine would send to `ip` from `ip`, as it does where a
/// route delivers a range to the machine itself. Connecting a UDP socket
/// asks the routes and sends nothing.
fn is_routed_to_itself(ip: IpAddr) -> bool {
    let any: IpAddr = match ip {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    // Any port will do; 9 is the one set aside for discarding what it gets.
    UdpSocket::bind((any, 0))
        .and_then(|socket| {
            socket.connect(SocketAddr::new(ip, 9))?;
            socket.local_addr()
        })
        .is_ok_and(|from| from.ip().to_canonical() == ip)
}

/// Every address this machine's interfaces hold now.
#[cfg(unix)]
pub fn interface_addresses() -> io::Result<Vec<IpAddr>> {
    struct Interfaces(*mut libc::ifaddrs);
    impl Drop for Interfaces {
        fn drop(&mut self) {
            // SAFETY: this list was returned by getifaddrs and is freed once.
            unsafe { libc::freeifaddrs(self.0) };
        }
    }

    let mut head = std::ptr::null_mut();
    // SAFETY: head points to writable storage for getifaddrs' list pointer.
    if unsafe { libc::getifaddrs(&raw mut head) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let interfaces = Interfaces(head);
    let mut cursor = interfaces.0;
    let mut addresses = Vec::new();
    // SAFETY: getifaddrs returned this linked list. The guard keeps it alive
    // throughout traversal; each address cast is checked against sa_family.
    unsafe {
        while let Some(entry) = cursor.as_ref() {
            if !entry.ifa_addr.is_null() {
                match (*entry.ifa_addr).sa_family as i32 {
                    libc::AF_INET => {
                        let address = &*entry.ifa_addr.cast::<libc::sockaddr_in>();
                        addresses.push(IpAddr::V4(Ipv4Addr::from(
                            address.sin_addr.s_addr.to_ne_bytes(),
                        )));
                    }
                    libc::AF_INET6 => {
                        let address = &*entry.ifa_addr.cast::<libc::sockaddr_in6>();
                        addresses.push(IpAddr::V6(Ipv6Addr::from(address.sin6_addr.s6_addr)));
                    }
                    _ => {}
                }
            }
            cursor = entry.ifa_next;
        }
    }
    Ok(addresses)
}

/// Every address this machine's interfaces hold now, which cannot be read
/// on this platform.
#[cfg(not(unix))]
pub fn interface_addresses() -> io::Result<Vec<IpAddr>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "local interface enumeration is unavailable",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unreadable() -> io::Result<Vec<IpAddr>> {
        Err(io::Error::other("interface enumeration failed"))
    }

    #[test]
    fn a_held_address_is_known_in_either_form_and_nothing_is_where_none_can_be_read() {
        let held = || Ok(vec!["10.20.30.40".parse().unwrap()]);
        for (ip, expected) in [
            ("10.20.30.40", true),
            ("::ffff:10.20.30.40", true),
            ("10.20.30.41", false),
            ("127.8.8.8", true),
        ] {
            assert_eq!(
                is_among(ip.parse().unwrap(), held).unwrap(),
                expected,
                "{ip}"
            );
        }
        assert!(is_among("10.20.30.40".parse().unwrap(), unreadable).is_err());
        assert!(
            is_among("::1".parse().unwrap(), unreadable).unwrap(),
            "loopback does not wait on the interfaces"
        );
    }

    #[test]
    fn every_address_an_interface_holds_leads_here_and_no_other_does() {
        let held = interface_addresses().unwrap();
        assert!(!held.is_empty());
        for ip in held {
            assert!(is_held(ip).unwrap(), "{ip}");
            assert!(leads_here(ip), "{ip}");
        }
        for ip in ["127.0.0.2", "0.0.0.0", "::"] {
            assert!(leads_here(ip.parse().unwrap()), "{ip}");
        }
        // Addresses set aside for documentation, which no machine holds.
        for ip in ["203.0.113.7", "2001:db8::7"] {
            let ip = ip.parse().unwrap();
            assert!(!is_held(ip).unwrap(), "{ip}");
            assert!(!leads_here(ip), "{ip}");
        }
    }
}
