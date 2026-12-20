//! What a call to a service endpoint may reach, by who chose its address.
//!
//! A service endpoint is an address the gateway calls because a setting
//! names it: a provider's, for its model listing and every model turn, and
//! the search backend's. An address the owner chose is called wherever it
//! leads. One an agent set (`swage_config::agent_set_endpoints`) is called
//! only where the peer the connection reaches is public
//! ([`is_closed_to_agents`]): of no private, loopback, link-local or
//! metadata class, and no address this machine holds, a global one among
//! them. That holds whatever the address resolved to when it was saved and
//! wherever a redirect points.
//!
//! The peer is judged where the connection is opened, before any of the
//! request is written to it, so a name that resolves somewhere else at
//! call time, a literal address and a redirect are all judged alike: by
//! the address actually connected to. There are two places a connection to
//! a service endpoint is opened, and one function for each:
//!
//! - **A provider call** (a model turn, a model listing, speech) is sent by
//!   `call_wrapper::send`, which under a [`CallWrapper`] opens the
//!   connection itself, hands the wrapper its peer, and sends the request
//!   on that connection and no other. [`around_calls`] gives the wrapper to
//!   send such calls under: for an address an agent set, one that stops a
//!   call whose peer is not public and then asks whatever the install has
//!   placed around the provider's calls, which may not be handed a
//!   secret the person granted it for such a call. The call is
//!   `ProviderError::CallStopped`, so nothing retries it or fails over from
//!   it, and it follows no redirect, as no wrapped call does.
//! - **Any other call** goes through a `reqwest` client.
//!   [`build_client_for_endpoint`] makes it: for an address an agent set,
//!   one whose connector refuses a connection to a peer that is not
//!   public ([`PublicPeersOnly`]). It follows redirects as any client
//!   does, each to a peer judged the same way, and goes to its endpoint
//!   directly: a proxy the environment names would be the peer, and would
//!   do the resolving out of sight. [`refused_peer_in`] reads the refusal
//!   back out of the client's error.
//!
//! An agent's address at the scheme, host and port of a service the owner
//! set (`EndpointChosenBy::AgentAtPersonsOrigin`) is reached wherever the
//! owner's service there is, but what stands around its provider calls is
//! still handed no secret the person granted.
//!
//! For either agent's address, the call each wrapper is asked about says
//! so (`OutgoingCall::granted_secrets_withheld`), and a wrapper the install
//! runs refuses its script every granted secret for that call. A wrapper
//! that reports a secret in its answer all the same has the call stopped
//! before it leaves ([`without_granted_secrets`]).
//!
//! Both take who chose the address as their first argument, so a call site
//! cannot make either without answering it; the configuration the call
//! runs under gives the answer
//! (`ResolvedConfig::provider_endpoint_chosen_by`,
//! `ResolvedConfig::search_endpoint_chosen_by`).

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use async_trait::async_trait;
use hyper_util::client::legacy::connect::{Connection, HttpInfo};
use swage_config::EndpointChosenBy;

use crate::call_wrapper::{
    Admitted, AttemptEnd, CallStopped, CallWrapper, EndCause, OutgoingCall, PeerTrust, Reached,
};

/// Whether `ip` is an address no call made for an agent's choosing may
/// reach: private, loopback, link-local (cloud metadata services among
/// them), shared, reserved, multicast or unspecified.
pub fn is_private_or_metadata_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_private_or_metadata_ipv4(ip),
        // An IPv4-mapped address (`::ffff:a.b.c.d`) reaches the IPv4 host it
        // carries, so it is judged as that host.
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(ip) => is_private_or_metadata_ipv4(ip),
            None => is_private_or_metadata_ipv6(ip),
        },
    }
}

fn is_private_or_metadata_ipv4(ip: Ipv4Addr) -> bool {
    if ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
    {
        return true;
    }

    let octets = ip.octets();
    matches!(octets, [100, second, ..] if (64..=127).contains(&second))
        || matches!(octets, [198, second, ..] if second == 18 || second == 19)
        || matches!(octets, [192, 0, 0, ..])
}

fn is_private_or_metadata_ipv6(ip: Ipv6Addr) -> bool {
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
}

/// Whether `ip` is an address this machine holds: one a socket here can be
/// bound to. That is every address of every interface, a global IPv6 or
/// IPv4 address among them, and any range the machine's routes deliver to
/// itself, so a connection to it reaches a service on this machine however
/// public its class.
pub fn is_this_machines_address(ip: IpAddr) -> bool {
    std::net::UdpSocket::bind(SocketAddr::new(ip, 0)).is_ok()
}

/// Whether no call made for an agent's choosing may reach `ip`: an address
/// of a class that is not public ([`is_private_or_metadata_address`]), or
/// one of this machine's own ([`is_this_machines_address`]). Another
/// machine on the person's network that holds a global address is reached
/// as any public address is; only its class tells it apart.
pub fn is_closed_to_agents(ip: IpAddr) -> bool {
    is_private_or_metadata_address(ip) || is_this_machines_address(ip)
}

/// A connection made for an address an agent set reached a peer it may not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerRefused {
    /// The peer's address; `None` where the connection could not say who
    /// its peer is, which is refused the same.
    pub peer: Option<IpAddr>,
}

impl fmt::Display for PeerRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.peer {
            Some(peer) => write!(
                f,
                "this address was set by an agent, and it connects to {peer}, a private, \
                 loopback, link-local or metadata address or one of this machine's own"
            )?,
            None => f.write_str(
                "this address was set by an agent, and the peer it connects to could not be \
                 told",
            )?,
        }
        f.write_str(
            ". An address an agent sets is called only where it is public; one the person \
             sets is called wherever it leads",
        )
    }
}

impl std::error::Error for PeerRefused {}

/// `peer`, where a call made for an address an agent set may reach it.
fn public_peer(peer: Option<SocketAddr>) -> Result<(), PeerRefused> {
    match peer.map(|peer| peer.ip()) {
        Some(ip) if !is_closed_to_agents(ip) => Ok(()),
        peer => Err(PeerRefused { peer }),
    }
}

// ---------------------------------------------------------------------------
// A provider call
// ---------------------------------------------------------------------------

/// What a provider's calls are sent under, for an address `chosen_by`
/// chose, where the install has placed `wrapper` around them: `wrapper`
/// itself for the owner's address; for an agent's, a wrapper that lets a
/// call go only to a public peer and then asks `wrapper`; and for an
/// agent's at the origin of an owner's service, `wrapper` handed no secret
/// the person granted it.
///
/// Every place that hands a provider its wrapper
/// (`ProviderConfig::with_call_wrapper`, a model listing's call) hands it
/// this.
pub fn around_calls(
    chosen_by: EndpointChosenBy,
    wrapper: Option<Arc<dyn CallWrapper>>,
) -> Option<Arc<dyn CallWrapper>> {
    match chosen_by {
        EndpointChosenBy::Person => wrapper,
        EndpointChosenBy::Agent => Some(Arc::new(PublicPeerCalls { inside: wrapper })),
        EndpointChosenBy::AgentAtPersonsOrigin => wrapper
            .map(|inside| Arc::new(GrantedSecretsWithheld { inside }) as Arc<dyn CallWrapper>),
    }
}

/// Asks `inside` about every call, which may not hand it a secret
/// ([`without_granted_secrets`]).
#[derive(Debug)]
struct GrantedSecretsWithheld {
    inside: Arc<dyn CallWrapper>,
}

#[async_trait]
impl CallWrapper for GrantedSecretsWithheld {
    async fn before_send(&self, mut call: OutgoingCall) -> Result<Admitted, CallStopped> {
        call.granted_secrets_withheld = true;
        let provider = call.provider.clone();
        without_granted_secrets(provider, self.inside.before_send(call).await?).await
    }

    fn peer_trust(&self) -> PeerTrust {
        self.inside.peer_trust()
    }
}

/// Stops a call whose connection reached a peer that is not public, and
/// asks `inside` about every other, which may not hand it a secret
/// ([`without_granted_secrets`]).
#[derive(Debug)]
struct PublicPeerCalls {
    inside: Option<Arc<dyn CallWrapper>>,
}

#[async_trait]
impl CallWrapper for PublicPeerCalls {
    async fn before_send(&self, mut call: OutgoingCall) -> Result<Admitted, CallStopped> {
        call.granted_secrets_withheld = true;
        // The address is the one the transport connected to, written as a
        // socket address (`PeerConnection::address`).
        let peer = call.connection.peer().address.parse::<SocketAddr>().ok();
        public_peer(peer).map_err(|refused| CallStopped {
            provider: call.provider.clone(),
            reason: refused.to_string(),
        })?;
        let provider = call.provider.clone();
        match &self.inside {
            Some(inside) => {
                without_granted_secrets(provider, inside.before_send(call).await?).await
            }
            None => Ok(Admitted::default()),
        }
    }

    fn peer_trust(&self) -> PeerTrust {
        self.inside
            .as_ref()
            .map_or_else(PeerTrust::machine_store, |inside| inside.peer_trust())
    }
}

/// `admitted`, the answer of what the install placed around a call to an
/// address an agent set, where it was handed no secret. A wrapper handed
/// one of the secrets the person granted it may have written it into the
/// request in any form, so such a call is stopped before it leaves, and
/// the wrapper's watch is told so: a secret the person granted goes only
/// to an address the person chose, and an agent's address becomes theirs
/// once they trust it in Settings.
async fn without_granted_secrets(
    provider: String,
    admitted: Admitted,
) -> Result<Admitted, CallStopped> {
    if admitted.credentials.is_empty() {
        return Ok(admitted);
    }
    let reason = "this address was set by an agent, and what is placed around provider calls \
        was handed a secret the person granted it for this call. A granted secret is sent only \
        to an address the person chose; they can trust this one in Settings"
        .to_owned();
    if let Some(watch) = admitted.watch {
        watch
            .over(AttemptEnd {
                reached: Reached::Admission,
                cause: EndCause::Stopped(reason.clone()),
            })
            .await;
    }
    Err(CallStopped { provider, reason })
}

// ---------------------------------------------------------------------------
// Any other call
// ---------------------------------------------------------------------------

/// Make the client `configure` describes for requests to `address`, an
/// address `chosen_by` chose, or say in words why this machine cannot
/// ([`crate::http::build_client_for`]). For an agent's address the client
/// connects only to public peers and uses no proxy, whatever `configure`
/// sets.
pub fn build_client_for_endpoint(
    chosen_by: EndpointChosenBy,
    address: &str,
    configure: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> Result<reqwest::Client, String> {
    crate::http::build_client_for(address, |builder| match chosen_by {
        EndpointChosenBy::Person | EndpointChosenBy::AgentAtPersonsOrigin => configure(builder),
        EndpointChosenBy::Agent => configure(builder)
            .no_proxy()
            .connector_layer(PublicPeersOnly),
    })
}

/// The refusal in `error`, where a client made by
/// [`build_client_for_endpoint`] failed a request because its connection
/// reached a peer it may not.
pub fn refused_peer_in(error: &reqwest::Error) -> Option<&PeerRefused> {
    let mut source = std::error::Error::source(error);
    while let Some(error) = source {
        if let Some(refused) = error.downcast_ref::<PeerRefused>() {
            return Some(refused);
        }
        source = error.source();
    }
    None
}

/// A layer over a client's connector that refuses a connection whose peer
/// is not public, before the client is handed it and so before any request
/// is written to it.
#[derive(Clone, Copy, Debug, Default)]
pub struct PublicPeersOnly;

impl<S> tower_layer::Layer<S> for PublicPeersOnly {
    type Service = PublicPeerConnector<S>;

    fn layer(&self, inner: S) -> Self::Service {
        PublicPeerConnector(inner)
    }
}

/// A connector under [`PublicPeersOnly`].
#[derive(Clone, Debug)]
pub struct PublicPeerConnector<S>(S);

impl<S, R> tower_service::Service<R> for PublicPeerConnector<S>
where
    S: tower_service::Service<R>,
    S::Response: Connection,
    S::Error: From<PeerRefused>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future =
        std::pin::Pin<Box<dyn std::future::Future<Output = Result<S::Response, S::Error>> + Send>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, destination: R) -> Self::Future {
        let connection = self.0.call(destination);
        Box::pin(async move {
            let connection = connection.await?;
            // The address the socket under the connection reached. A
            // connection through a proxy would name the proxy here, so it
            // tells nothing of the peer and is refused.
            let connected = connection.connected();
            let mut told = http::Extensions::new();
            connected.get_extras(&mut told);
            let peer = told
                .get::<HttpInfo>()
                .map(HttpInfo::remote_addr)
                .filter(|_| !connected.is_proxied());
            public_peer(peer)?;
            Ok(connection)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_wrapper::SendError;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use swage_protocol::plugin::provider_call::ProviderCallPurpose;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A listener on this machine that answers every request `200 ok` and
    /// counts the connections that wrote it anything.
    async fn local_endpoint() -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let written_to = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&written_to);
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let counted = Arc::clone(&counted);
                tokio::spawn(async move {
                    let mut request = [0_u8; 1024];
                    if stream.read(&mut request).await.is_ok_and(|read| read > 0) {
                        counted.fetch_add(1, Ordering::SeqCst);
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                            )
                            .await;
                    }
                });
            }
        });
        (address, written_to)
    }

    async fn send_under(
        chosen_by: EndpointChosenBy,
        address: &str,
    ) -> Result<reqwest::Response, SendError> {
        send_through(chosen_by, None, address).await
    }

    /// Send a listing call to `address`, an address `chosen_by` chose,
    /// where the install has placed `installed` around provider calls.
    async fn send_through(
        chosen_by: EndpointChosenBy,
        installed: Option<Arc<dyn CallWrapper>>,
        address: &str,
    ) -> Result<reqwest::Response, SendError> {
        let wrapper = around_calls(chosen_by, installed);
        let client = crate::http::build_client_for(address, |builder| {
            crate::http::under_wrapper(
                wrapper.as_ref(),
                builder,
                reqwest::redirect::Policy::default(),
            )
        })
        .unwrap();
        crate::call_wrapper::send(
            ProviderCallPurpose::Listing,
            wrapper.as_ref(),
            "probe",
            address,
            client.get(address),
        )
        .await
    }

    /// A watch that says how the attempt it follows ended.
    struct EndSeen(Arc<std::sync::Mutex<Option<String>>>);

    #[async_trait]
    impl crate::call_wrapper::AttemptWatch for EndSeen {
        async fn leaving(
            &mut self,
            _request: &crate::call_wrapper::LeavingRequest,
        ) -> Result<(), CallStopped> {
            Ok(())
        }

        async fn over(self: Box<Self>, end: AttemptEnd) {
            *self.0.lock().unwrap() = Some(match end.cause {
                EndCause::Stopped(reason) => reason,
                _ => "another end".to_owned(),
            });
        }
    }

    #[tokio::test]
    async fn a_wrapper_handed_a_secret_sends_nothing_to_an_agents_address() {
        let ended = Arc::new(std::sync::Mutex::new(None));
        let handed_a_secret = Admitted {
            credentials: vec![bytes::Bytes::from_static(b"granted-secret")],
            watch: Some(Box::new(EndSeen(Arc::clone(&ended)))),
            ..Admitted::default()
        };
        let Err(stopped) = without_granted_secrets("probe".into(), handed_a_secret).await else {
            panic!("a call whose wrapper was handed a secret is stopped");
        };
        assert!(
            stopped.reason.contains("set by an agent"),
            "{}",
            stopped.reason
        );
        assert_eq!(
            ended.lock().unwrap().as_deref(),
            Some(stopped.reason.as_str())
        );

        let handed_none = Admitted::default();
        assert!(
            without_granted_secrets("probe".into(), handed_none)
                .await
                .is_ok(),
            "a wrapper handed no secret lets the call go"
        );
    }

    /// What the install places around provider calls, handed a secret the
    /// person granted it where `granted` says so.
    #[derive(Debug)]
    struct Installed {
        granted: bool,
    }

    #[async_trait]
    impl CallWrapper for Installed {
        async fn before_send(&self, _call: OutgoingCall) -> Result<Admitted, CallStopped> {
            Ok(Admitted {
                credentials: if self.granted {
                    vec![bytes::Bytes::from_static(b"granted-secret")]
                } else {
                    Vec::new()
                },
                ..Admitted::default()
            })
        }
    }

    #[tokio::test]
    async fn an_agents_address_at_an_owners_origin_is_reached_but_sent_no_granted_secret() {
        let (address, written_to) = local_endpoint().await;
        let installed = |granted| Some(Arc::new(Installed { granted }) as Arc<dyn CallWrapper>);

        let Err(SendError::Stopped(stopped)) = send_through(
            EndpointChosenBy::AgentAtPersonsOrigin,
            installed(true),
            &address,
        )
        .await
        else {
            panic!("a call handed a granted secret is stopped");
        };
        assert!(
            stopped.reason.contains("set by an agent"),
            "{}",
            stopped.reason
        );
        assert_eq!(written_to.load(Ordering::SeqCst), 0, "nothing was sent");

        let reply = send_through(
            EndpointChosenBy::AgentAtPersonsOrigin,
            installed(false),
            &address,
        )
        .await
        .expect("a call handed no secret reaches the owner's origin, on this machine");
        assert_eq!(reply.status(), 200);
        let reply = send_through(EndpointChosenBy::Person, installed(true), &address)
            .await
            .expect("the owner's address is sent what the person granted");
        assert_eq!(reply.status(), 200);
        assert_eq!(written_to.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn reserved_ranges_are_not_public() {
        for refused in [
            "10.0.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "192.168.1.5",
            "198.19.0.1",
            "::1",
            "fe80::1",
            "fd00::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(
                is_private_or_metadata_address(refused.parse().unwrap()),
                "{refused}"
            );
        }
        for public in [
            "1.1.1.1",
            "93.184.216.34",
            "2606:4700:4700::1111",
            "::ffff:1.1.1.1",
        ] {
            assert!(
                !is_private_or_metadata_address(public.parse().unwrap()),
                "{public}"
            );
        }
    }

    #[test]
    fn this_machines_addresses_are_closed_to_agents_and_others_are_not() {
        for own in ["127.0.0.1", "127.0.0.2", "::1"] {
            let own: IpAddr = own.parse().unwrap();
            assert!(is_this_machines_address(own), "{own}");
            assert!(is_closed_to_agents(own), "{own}");
        }
        // Addresses set aside for documentation, which no machine holds.
        for other in ["203.0.113.7", "2001:db8::7"] {
            assert!(!is_this_machines_address(other.parse().unwrap()), "{other}");
        }
    }

    /// The addresses this machine sends from to reach the public internet,
    /// as its routes choose them; a connected UDP socket sends nothing.
    fn outbound_addresses() -> Vec<IpAddr> {
        [
            ("0.0.0.0:0", "1.1.1.1:53"),
            ("[::]:0", "[2606:4700:4700::1111]:53"),
        ]
        .into_iter()
        .filter_map(|(bind, public)| {
            let socket = std::net::UdpSocket::bind(bind).ok()?;
            socket.connect(public).ok()?;
            Some(socket.local_addr().ok()?.ip())
        })
        .collect()
    }

    /// An address of this machine's own whose class is public, such as a
    /// global IPv6 address, reaches a service on this machine, so a call to
    /// an agent's address that leads there is refused as loopback is.
    #[tokio::test]
    async fn a_client_for_an_agents_address_refuses_this_machines_global_address() {
        let own = outbound_addresses();
        for ip in &own {
            assert!(is_closed_to_agents(*ip), "{ip}");
        }
        let Some(global) = own
            .into_iter()
            .find(|ip| !is_private_or_metadata_address(*ip))
        else {
            eprintln!("this machine holds no public-class address to listen on; skipped");
            return;
        };
        let listener = tokio::net::TcpListener::bind(SocketAddr::new(global, 0))
            .await
            .unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let accepted = tokio::spawn(async move { listener.accept().await.map(|_| ()) });

        let error = build_client_for_endpoint(EndpointChosenBy::Agent, &address, |builder| builder)
            .unwrap()
            .get(&address)
            .send()
            .await
            .unwrap_err();
        assert_eq!(
            refused_peer_in(&error).map(|refused| refused.peer),
            Some(Some(global))
        );
        accepted.abort();
    }

    #[tokio::test]
    async fn a_provider_call_to_an_agents_address_stops_at_a_peer_on_this_machine() {
        let (address, written_to) = local_endpoint().await;

        let Err(SendError::Stopped(stopped)) = send_under(EndpointChosenBy::Agent, &address).await
        else {
            panic!("the call was not stopped");
        };
        assert!(stopped.reason.contains("127.0.0.1"), "{}", stopped.reason);
        assert_eq!(written_to.load(Ordering::SeqCst), 0);

        let reply = send_under(EndpointChosenBy::Person, &address)
            .await
            .unwrap();
        assert_eq!(reply.text().await.unwrap(), "ok");
        assert_eq!(written_to.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_client_for_an_agents_address_refuses_a_peer_on_this_machine() {
        let (address, written_to) = local_endpoint().await;
        let client = |chosen_by| {
            build_client_for_endpoint(chosen_by, &address, std::convert::identity).unwrap()
        };

        let error = client(EndpointChosenBy::Agent)
            .get(&address)
            .send()
            .await
            .unwrap_err();
        let refused = refused_peer_in(&error).expect("the refusal is in the client's error");
        assert_eq!(refused.peer, Some(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert_eq!(written_to.load(Ordering::SeqCst), 0);

        let reply = client(EndpointChosenBy::Person)
            .get(&address)
            .send()
            .await
            .unwrap();
        assert_eq!(reply.text().await.unwrap(), "ok");
        assert_eq!(written_to.load(Ordering::SeqCst), 1);
    }
}
