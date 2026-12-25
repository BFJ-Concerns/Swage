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
//! Whether a socket can be bound to an address answers neither by itself.
//! Linux binds one to nearly any address where `net.ipv4.ip_nonlocal_bind` or
//! its IPv6 twin is on, as fail-over and load-balancing set-ups have it.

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
/// routes deliver to itself. An error is an address that none of the rest
/// settles where the interfaces cannot be read.
pub fn leads_here(ip: IpAddr) -> io::Result<bool> {
    let ip = ip.to_canonical();
    Ok(ip.is_unspecified()
        || is_routed_to_itself(ip)
        || is_bound_as_this_machines(ip)
        || is_held(ip)?)
}

/// [`leads_here`], with an address that cannot be settled taken as this
/// machine's own.
pub fn may_lead_here(ip: IpAddr) -> bool {
    leads_here(ip).unwrap_or_else(|error| {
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

/// Whether the system binds a socket to `ip` because its routes deliver `ip`
/// to the machine, as a range's do whatever address the machine then sends
/// from. Where it also binds one to an address that is no machine's, it binds
/// them to any, and nothing is learnt.
fn is_bound_as_this_machines(ip: IpAddr) -> bool {
    // Set aside for documentation (RFC 5737, RFC 3849).
    let no_machines: IpAddr = match ip {
        IpAddr::V4(_) => Ipv4Addr::new(192, 0, 2, 1).into(),
        IpAddr::V6(_) => Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1).into(),
    };
    let binds = |ip: IpAddr| UdpSocket::bind((ip, 0)).is_ok();
    binds(ip) && !binds(no_machines)
}

/// Every address this machine's interfaces hold now.
#[cfg(unix)]
pub fn interface_addresses() -> io::Result<Vec<IpAddr>> {
    let listed = listed_addresses();
    // `getifaddrs` asks over a netlink socket, which a service limited to
    // named kinds of socket (systemd's `RestrictAddressFamilies=`) is often
    // refused. The kernel gives the same list without one.
    #[cfg(target_os = "linux")]
    let listed = listed.or_else(|refused| {
        addresses_without_netlink().map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("{refused}; and without a netlink socket: {error}"),
            )
        })
    });
    listed
}

#[cfg(target_os = "linux")]
fn addresses_without_netlink() -> io::Result<Vec<IpAddr>> {
    let mut addresses = ipv4_addresses_by_ioctl()?;
    addresses.extend(ipv6_addresses_in_proc()?);
    Ok(addresses)
}

/// Every IPv4 address an interface holds, which is all `SIOCGIFCONF` tells of.
#[cfg(target_os = "linux")]
fn ipv4_addresses_by_ioctl() -> io::Result<Vec<IpAddr>> {
    use std::os::fd::AsRawFd as _;

    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    let mut room = 64;
    loop {
        // SAFETY: an ifreq is plain C data, for which all zeroes is a value.
        let mut entries: Vec<libc::ifreq> = vec![unsafe { std::mem::zeroed() }; room];
        let bytes = std::mem::size_of_val(entries.as_slice());
        let mut request = libc::ifconf {
            ifc_len: libc::c_int::try_from(bytes).map_err(io::Error::other)?,
            ifc_ifcu: libc::__c_anonymous_ifc_ifcu {
                ifcu_req: entries.as_mut_ptr(),
            },
        };
        // SAFETY: the kernel writes at most ifc_len bytes to the buffer, which
        // is that long and outlives the call.
        if unsafe { libc::ioctl(socket.as_raw_fd(), libc::SIOCGIFCONF as _, &raw mut request) } != 0
        {
            return Err(io::Error::last_os_error());
        }
        let count = usize::try_from(request.ifc_len).map_err(io::Error::other)?
            / std::mem::size_of::<libc::ifreq>();
        // A full buffer may have left some out.
        if count == room {
            room *= 2;
            continue;
        }
        entries.truncate(count);
        return Ok(entries
            .iter()
            .map(|entry| {
                // SAFETY: SIOCGIFCONF fills each entry's address, an AF_INET
                // one: two bytes of port, then the four of the address.
                let data = unsafe { entry.ifr_ifru.ifru_addr.sa_data };
                let [_, _, address @ .., _, _, _, _, _, _, _, _] = data;
                Ipv4Addr::from(address.map(|byte| byte as u8)).into()
            })
            .collect());
    }
}

/// Every IPv6 address an interface holds: the first field of each line, in
/// hexadecimal. A machine with IPv6 off has no such file.
#[cfg(target_os = "linux")]
fn ipv6_addresses_in_proc() -> io::Result<Vec<IpAddr>> {
    let net = std::path::Path::new("/proc/self/net");
    let listed = match std::fs::read_to_string(net.join("if_inet6")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound && net.try_exists()? => {
            return Ok(Vec::new());
        }
        listed => listed?,
    };
    listed
        .lines()
        .map(|line| {
            let address = line.split_whitespace().next().unwrap_or_default();
            u128::from_str_radix(address, 16)
                .map(|address| Ipv6Addr::from(address).into())
                .map_err(io::Error::other)
        })
        .collect()
}

#[cfg(unix)]
fn listed_addresses() -> io::Result<Vec<IpAddr>> {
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
            assert!(leads_here(ip).unwrap(), "{ip}");
        }
        for ip in ["127.0.0.2", "0.0.0.0", "::"] {
            assert!(leads_here(ip.parse().unwrap()).unwrap(), "{ip}");
        }
        // Addresses set aside for documentation, which no machine holds.
        for ip in ["203.0.113.7", "2001:db8::7"] {
            let ip = ip.parse().unwrap();
            assert!(!is_held(ip).unwrap(), "{ip}");
            assert!(!leads_here(ip).unwrap(), "{ip}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_interfaces_give_the_same_addresses_without_a_netlink_socket() {
        let sorted = |mut addresses: Vec<IpAddr>| {
            addresses.sort();
            addresses.dedup();
            addresses
        };
        assert_eq!(
            sorted(addresses_without_netlink().unwrap()),
            sorted(listed_addresses().unwrap())
        );
    }
}
