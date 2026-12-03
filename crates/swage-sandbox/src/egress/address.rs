use std::net::{IpAddr, SocketAddr};

use super::CONNECT_TIMEOUT;

#[cfg(unix)]
pub fn local_interface_addresses() -> std::io::Result<Vec<IpAddr>> {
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
        return Err(std::io::Error::last_os_error());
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
                        addresses.push(IpAddr::V4(std::net::Ipv4Addr::from(
                            address.sin_addr.s_addr.to_ne_bytes(),
                        )));
                    }
                    libc::AF_INET6 => {
                        let address = &*entry.ifa_addr.cast::<libc::sockaddr_in6>();
                        addresses.push(IpAddr::V6(std::net::Ipv6Addr::from(
                            address.sin6_addr.s6_addr,
                        )));
                    }
                    _ => {}
                }
            }
            cursor = entry.ifa_next;
        }
    }
    Ok(addresses)
}

#[cfg(not(unix))]
pub fn local_interface_addresses() -> std::io::Result<Vec<IpAddr>> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "local interface enumeration is unavailable",
    ))
}

pub(super) async fn resolve_placement_destination(
    host: &str,
    port: u16,
    aliases: &[IpAddr],
) -> Result<Vec<SocketAddr>, String> {
    let resolved: Vec<_> =
        tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::lookup_host((host, port)))
            .await
            .map_err(|_| "the destination lookup timed out".to_owned())?
            .map_err(|error| format!("could not resolve the destination: {error}"))?
            .collect();
    let local = local_interface_addresses()
        .map_err(|error| format!("could not confirm separation from host listeners: {error}"))?;
    if resolved.is_empty() {
        return Err("the destination resolved to no address".into());
    }
    if resolved.iter().any(|address| {
        let ip = address.ip().to_canonical();
        ip.is_loopback()
            || ip.is_unspecified()
            || local
                .iter()
                .chain(aliases)
                .any(|host| host.to_canonical() == ip)
    }) {
        return Err("the destination includes a host listener or control endpoint".into());
    }
    Ok(resolved)
}
