//! The gateway's own address, which no page the browser holds may reach.
//!
//! The gateway takes a request from its own machine as the person's, and the
//! browser an agent drives runs on that machine, so an agent that opened the
//! gateway's pages could answer its own approvals. The person's listed hosts
//! and a session's allowed sites open other destinations, a server on another
//! port of this machine among them, and never this one.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};

use chromiumoxide::cdp::browser_protocol::fetch::{RequestPattern, RequestStage};
use reqwest::Url;

/// The port the gateway serves, known once it listens. Clones share it, so a
/// browser host made before the gateway listens learns it too. Until it is
/// known no address is the gateway's.
#[derive(Debug, Clone, Default)]
pub(crate) struct OwnPort(Arc<OnceLock<u16>>);

impl OwnPort {
    /// The gateway serves `port`, for as long as this process runs.
    pub(crate) fn serve(&self, port: u16) {
        let served = *self.0.get_or_init(|| port);
        debug_assert_eq!(served, port, "a gateway serves one port");
    }

    /// Why a request to `url` is refused as the gateway's own: it names the
    /// gateway's port at an address of this machine, whatever name it uses.
    /// A name that cannot be looked up is refused at that port, since the
    /// browser may yet find where it leads.
    pub(super) async fn refusal(&self, url: &Url) -> Option<String> {
        let port = *self.0.get()?;
        if url.port_or_known_default() != Some(port) {
            return None;
        }
        let host = url.host()?;
        let leads_here = match &host {
            url::Host::Ipv4(ip) => is_this_machine(IpAddr::V4(*ip)),
            url::Host::Ipv6(ip) => is_this_machine(IpAddr::V6(*ip)),
            url::Host::Domain(name) if is_loopback_name(name) => true,
            url::Host::Domain(name) => match tokio::net::lookup_host((*name, port)).await {
                Ok(mut addresses) => {
                    addresses.any(|address: SocketAddr| is_this_machine(address.ip()))
                }
                Err(error) => {
                    return Some(format!(
                        "Blocked destination: {host}:{port} uses Swage's own port, and where it leads could not be checked: {error}"
                    ));
                }
            },
        };
        leads_here.then(|| {
            format!(
                "Blocked destination: {host}:{port} is Swage's own address, which the browser never opens"
            )
        })
    }

    /// Patterns matching every request that could be to the gateway, of any
    /// kind: a page's scripts and images as well as its documents. They match
    /// by port alone, and [`Self::refusal`] decides.
    pub(super) fn request_patterns(&self) -> Vec<RequestPattern> {
        let Some(port) = self.0.get() else {
            return Vec::new();
        };
        // An address leaves out the port its scheme implies.
        let implied = match port {
            80 => Some("http://*".to_owned()),
            443 => Some("https://*".to_owned()),
            _ => None,
        };
        std::iter::once(format!("*:{port}/*"))
            .chain(implied)
            .map(|url_pattern| RequestPattern {
                url_pattern: Some(url_pattern),
                resource_type: None,
                request_stage: Some(RequestStage::Request),
            })
            .collect()
    }
}

/// Whether Chromium takes `name` as loopback without looking it up.
fn is_loopback_name(name: &str) -> bool {
    let name = name.trim_end_matches('.');
    name.eq_ignore_ascii_case("localhost") || name.to_ascii_lowercase().ends_with(".localhost")
}

fn is_this_machine(ip: IpAddr) -> bool {
    swage_provider::endpoint_reach::is_this_machines_address(ip.to_canonical())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn refused(port: &OwnPort, url: &str) -> bool {
        port.refusal(&Url::parse(url).unwrap()).await.is_some()
    }

    #[tokio::test]
    async fn every_name_for_this_machine_is_refused_at_the_gateways_port_alone() {
        let port = OwnPort::default();
        assert!(!refused(&port, "http://localhost:3000/").await);
        port.serve(3000);
        for host in [
            "localhost",
            "LOCALHOST.",
            "swage.localhost",
            "127.0.0.1",
            "127.1.2.3",
            "2130706433",
            "0x7f.1",
            "0.0.0.0",
            "[::1]",
            "[::]",
            "[::ffff:127.0.0.1]",
        ] {
            assert!(
                refused(&port, &format!("http://{host}:3000/")).await,
                "{host}"
            );
            assert!(refused(&port, &format!("https://{host}:3000/a?b")).await);
            assert!(
                !refused(&port, &format!("http://{host}:5173/")).await,
                "{host}"
            );
        }
        // Another machine may serve anything on the same port.
        assert!(!refused(&port, "http://93.184.216.34:3000/").await);
        // Nothing says where this name leads.
        assert!(refused(&port, "http://nowhere.invalid:3000/").await);
        assert!(!refused(&port, "http://nowhere.invalid:3001/").await);
    }

    #[tokio::test]
    async fn an_address_that_leaves_out_the_gateways_port_is_refused() {
        let port = OwnPort::default();
        port.serve(80);
        assert!(refused(&port, "http://127.0.0.1/").await);
        assert!(!refused(&port, "https://127.0.0.1/").await);
        let patterns: Vec<_> = port
            .request_patterns()
            .into_iter()
            .filter_map(|pattern| pattern.url_pattern)
            .collect();
        assert_eq!(patterns, ["*:80/*", "http://*"]);
    }
}
