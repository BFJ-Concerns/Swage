//! A wrapped call to a TLS peer on loopback: what its wrapper is told of
//! the session, and that the request leaves on that session and no other.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use rustls::ServerConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use swage_outbound_tls::test_peer;
use swage_protocol::plugin::provider_call::ProviderCallPurpose;
use swage_protocol::plugin::provider_call::{PeerConnection, TlsVersion};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::super::{Admitted, CallStopped, CallWrapper, OutgoingCall, SendError, send};
use super::{ConnectionStage, PeerTrust};

// The P-384 leaf the outbound TLS crate's test peer serves, signed by
// `test_peer::P384_CA` and valid for `localhost` and `127.0.0.1`. The key
// protects nothing.
const LEAF: &[u8] =
    include_bytes!("../../../../swage-outbound-tls/src/test_peer/fixtures/p384-leaf.pem");
const LEAF_KEY: &[u8] =
    include_bytes!("../../../../swage-outbound-tls/src/test_peer/fixtures/p384-leaf.key");
// The ML-DSA-87 leaf the test peer serves, signed by `test_peer::ML_DSA_87_CA`.
const ML_DSA_87_LEAF: &[u8] =
    include_bytes!("../../../../swage-outbound-tls/src/test_peer/fixtures/ml-dsa-87-leaf.pem");

/// The SHA-384 digest of the leaf's SubjectPublicKeyInfo, as OpenSSL gives
/// it: `openssl x509 -in p384-leaf.pem -pubkey -noout | openssl pkey -pubin
/// -outform DER | openssl dgst -sha384`.
const LEAF_PUBLIC_KEY_SHA384: &str = "0834e238b096cba84f2de8700822ae9269cd0c9fa318d82102ae71e0bba0a95fbba673c6d982437bee588880bf2618c9";

fn der(pem: &[u8]) -> CertificateDer<'static> {
    CertificateDer::from_pem_slice(pem).unwrap()
}

/// What the peer saw: each connection it accepted, as the request lines
/// that arrived on it, and the channel binding of the last session.
#[derive(Debug, Default)]
struct PeerSaw {
    connections: Vec<Vec<String>>,
    exporter: Option<String>,
    group: Option<rustls::NamedGroup>,
    /// How each connection's handshake went, in the order accepted.
    handshakes: Vec<Option<rustls::HandshakeKind>>,
}

/// A TLS peer on loopback offering only `version`, which answers every
/// request on a connection with its path until the client closes it.
async fn tls_peer(
    version: &'static rustls::SupportedProtocolVersion,
) -> (u16, Arc<Mutex<PeerSaw>>) {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[version])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![der(LEAF)],
            PrivateKeyDer::from_pem_slice(LEAF_KEY).unwrap(),
        )
        .unwrap();
    tls_peers_taking_turns(vec![Arc::new(config)]).await
}

/// [`tls_peer`] at one address served by each of `configs` in turn, one
/// connection each, as peers behind one endpoint may be.
async fn tls_peers_taking_turns(configs: Vec<Arc<ServerConfig>>) -> (u16, Arc<Mutex<PeerSaw>>) {
    let acceptors: Vec<_> = configs
        .into_iter()
        .map(tokio_rustls::TlsAcceptor::from)
        .collect();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let saw = Arc::new(Mutex::new(PeerSaw::default()));
    let kept = Arc::clone(&saw);
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let index = {
                let mut saw = kept.lock().unwrap();
                saw.connections.push(Vec::new());
                saw.connections.len() - 1
            };
            let acceptor = &acceptors[index % acceptors.len()];
            let Ok(stream) = acceptor.accept(socket).await else {
                continue;
            };
            {
                let connection = stream.get_ref().1;
                let mut saw = kept.lock().unwrap();
                saw.handshakes.push(connection.handshake_kind());
                saw.group = connection
                    .negotiated_key_exchange_group()
                    .map(|group| group.name());
                saw.exporter = connection
                    .export_keying_material([0_u8; 32], b"EXPORTER-Channel-Binding", Some(&[]))
                    .ok()
                    .map(|bytes| super::tls::lower_hex(&bytes));
            }
            let mut stream = BufReader::new(stream);
            loop {
                let mut line = String::new();
                if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                    break;
                }
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    stream.read_line(&mut header).await.unwrap();
                    if header == "\r\n" {
                        break;
                    }
                    if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                let path = line.split(' ').nth(1).unwrap_or_default().to_owned();
                kept.lock().unwrap().connections[index].push(line.trim_end().to_owned());
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{path}",
                    path.len()
                );
                stream.get_mut().write_all(answer.as_bytes()).await.unwrap();
            }
        }
    });
    (port, saw)
}

/// Lets every request go, keeping the connection it was told of and what
/// it read at `/evidence` over it.
#[derive(Debug)]
struct Checking {
    trust: PeerTrust,
    told: Mutex<Vec<(PeerConnection, Bytes)>>,
}

impl Checking {
    fn trusting(trust: PeerTrust) -> Arc<Self> {
        Arc::new(Self {
            trust,
            told: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl CallWrapper for Checking {
    async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
        let published = call.connection.read("/evidence").await.expect("read");
        self.told
            .lock()
            .unwrap()
            .push((call.connection.peer().clone(), published.body));
        Ok(Admitted::default())
    }

    fn peer_trust(&self) -> PeerTrust {
        self.trust.clone()
    }
}

fn request(port: u16) -> reqwest::RequestBuilder {
    reqwest::Client::new()
        .post(format!("https://localhost:{port}/v1/messages"))
        .bearer_auth("sealing-key")
        .body("abc")
}

#[tokio::test]
async fn a_wrapper_is_told_the_tls_session_its_request_then_leaves_on() {
    let (port, saw) = tls_peer(&rustls::version::TLS13).await;
    let checking = Checking::trusting(test_peer::trusting(&[test_peer::P384_CA]));
    let wrapper: Arc<dyn CallWrapper> = checking.clone();

    let reply = send(
        ProviderCallPurpose::Round,
        Some(&wrapper),
        "hosted",
        "",
        request(port),
    )
    .await
    .expect("sent")
    .text()
    .await
    .expect("read");
    assert_eq!(reply, "/v1/messages");

    let told = checking.told.lock().unwrap();
    let [(peer, evidence)] = told.as_slice() else {
        panic!("one call: {told:?}");
    };
    assert_eq!(evidence, "/evidence");
    assert_eq!(peer.address, format!("127.0.0.1:{port}"));
    let session = peer.tls.as_ref().expect("a TLS session");
    let saw = saw.lock().unwrap();
    assert_eq!(session.version, TlsVersion::Tls13);
    assert_eq!(
        session.group,
        saw.group.map(super::tls::group_name),
        "the group the peer negotiated"
    );
    assert_eq!(session.cipher_suite, "TLS_AES_256_GCM_SHA384");
    assert_eq!(
        session.certificates,
        [base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            der(LEAF)
        )]
    );
    assert_eq!(session.public_key_sha384, LEAF_PUBLIC_KEY_SHA384);
    assert_eq!(
        session.exporter, saw.exporter,
        "the binding both ends of this session derive"
    );
    assert!(session.exporter.as_ref().is_some_and(|hex| hex.len() == 64));
    assert_eq!(
        saw.connections,
        [vec![
            "GET /evidence HTTP/1.1".to_owned(),
            "POST /v1/messages HTTP/1.1".to_owned(),
        ]],
        "what the wrapper read and the request it let go share the one connection"
    );
}

/// A later wrapped call to a peer it met before makes a full handshake,
/// so its wrapper is told the peer's certificate as the first was, never a
/// session resumed without one.
#[tokio::test]
async fn a_later_wrapped_call_to_the_same_peer_makes_a_full_handshake() {
    let (port, saw) = tls_peer(&rustls::version::TLS13).await;
    let checking = Checking::trusting(test_peer::trusting(&[test_peer::P384_CA]));
    let wrapper: Arc<dyn CallWrapper> = checking.clone();
    for _ in 0..2 {
        send(
            ProviderCallPurpose::Round,
            Some(&wrapper),
            "hosted",
            "",
            request(port),
        )
        .await
        .expect("sent")
        .text()
        .await
        .expect("read");
    }
    assert_eq!(
        saw.lock().unwrap().handshakes,
        [Some(rustls::HandshakeKind::Full); 2]
    );
    let told = checking.told.lock().unwrap();
    assert_eq!(told.len(), 2);
    for (peer, _) in told.iter() {
        let session = peer.tls.as_ref().expect("a TLS session");
        assert_eq!(session.public_key_sha384, LEAF_PUBLIC_KEY_SHA384);
        assert_eq!(session.certificates.len(), 1);
    }
}

/// Two peers taking turns at one address, each with its own key, are each
/// told apart to the wrapper deciding on the call that reached it.
#[tokio::test]
async fn two_peers_at_one_address_are_told_apart() {
    let config = |certificates: test_peer::Certificates| {
        Arc::new(
            ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(certificates)),
        )
    };
    let (port, _) = tls_peers_taking_turns(vec![
        config(test_peer::Certificates::p384_only()),
        config(test_peer::Certificates::ml_dsa_only()),
    ])
    .await;
    let checking = Checking::trusting(test_peer::trusting(&[
        test_peer::P384_CA,
        test_peer::ML_DSA_87_CA,
    ]));
    let wrapper: Arc<dyn CallWrapper> = checking.clone();
    for _ in 0..2 {
        send(
            ProviderCallPurpose::Round,
            Some(&wrapper),
            "hosted",
            "",
            request(port),
        )
        .await
        .expect("sent");
    }
    let told = checking.told.lock().unwrap();
    let [(first, _), (second, _)] = told.as_slice() else {
        panic!("two calls: {told:?}");
    };
    assert_eq!(first.address, second.address, "one address");
    let (first, second) = (first.tls.as_ref().unwrap(), second.tls.as_ref().unwrap());
    assert_eq!(first.public_key_sha384, LEAF_PUBLIC_KEY_SHA384);
    assert_ne!(first.public_key_sha384, second.public_key_sha384);
    assert_ne!(first.certificates, second.certificates);
    assert_eq!(
        second.certificates[0],
        base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            CertificateDer::from_pem_slice(ML_DSA_87_LEAF).unwrap()
        )
    );
}

#[tokio::test]
async fn a_tls_1_2_session_is_described_without_a_channel_binding() {
    let (port, _) = tls_peer(&rustls::version::TLS12).await;
    let checking = Checking::trusting(test_peer::trusting(&[test_peer::P384_CA]));
    let wrapper: Arc<dyn CallWrapper> = checking.clone();

    send(
        ProviderCallPurpose::Round,
        Some(&wrapper),
        "hosted",
        "",
        request(port),
    )
    .await
    .expect("sent");

    let told = checking.told.lock().unwrap();
    let session = told[0].0.tls.as_ref().expect("a TLS session");
    assert_eq!(session.version, TlsVersion::Tls12);
    assert_eq!(session.exporter, None);
    assert_eq!(session.public_key_sha384, LEAF_PUBLIC_KEY_SHA384);
    assert_eq!(
        session.cipher_suite,
        "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384"
    );
}

/// A server that exchanges keys with RSA and has no newer way is described as
/// far as there is anything to describe: it chose no group.
#[tokio::test]
async fn an_older_session_is_described_with_no_group_where_it_has_none() {
    let peer = test_peer::old::serve(test_peer::old::OldPeer {
        suites: "AES256-SHA",
        ..Default::default()
    })
    .await;
    let checking = Checking::trusting(test_peer::trusting(&[&peer.root]));
    let wrapper: Arc<dyn CallWrapper> = checking.clone();

    let reply = send(
        ProviderCallPurpose::Round,
        Some(&wrapper),
        "hosted",
        "",
        request(peer.port),
    )
    .await
    .expect("sent")
    .text()
    .await
    .expect("read");
    assert_eq!(reply, "ok");

    let told = checking.told.lock().unwrap();
    let session = told[0].0.tls.as_ref().expect("a TLS session");
    assert_eq!(session.version, TlsVersion::Tls12);
    assert_eq!(session.group, None);
    assert_eq!(session.cipher_suite, "TLS_RSA_WITH_AES_256_CBC_SHA");
    assert_eq!(session.certificates.len(), 1);
    assert_eq!(session.public_key_sha384.len(), 96);
    assert_eq!(session.exporter, None);
}

#[tokio::test]
async fn a_server_too_old_to_connect_to_is_refused_before_any_wrapper_is_asked() {
    let peer = test_peer::old::serve(test_peer::old::OldPeer::rc4()).await;
    let checking = Checking::trusting(test_peer::trusting(&[&peer.root]));
    let wrapper: Arc<dyn CallWrapper> = checking.clone();
    let error = send(
        ProviderCallPurpose::Round,
        Some(&wrapper),
        "hosted",
        "",
        request(peer.port),
    )
    .await
    .expect_err("refused");
    let SendError::Connection(error) = error else {
        panic!("{error:?}");
    };
    assert_eq!(error.stage, ConnectionStage::Opening);
    assert!(
        error
            .message
            .contains("the best it offers is the TLS_RSA_WITH_RC4_128_SHA cipher suite"),
        "{error}"
    );
    assert!(checking.told.lock().unwrap().is_empty());
}

/// A call's connection is made by this module where a wrapper stands around
/// it and by `reqwest` where none does.
#[tokio::test]
async fn a_call_that_made_no_connection_says_which_way_it_failed_wrapped_or_not() {
    let (untrusted, _) = tls_peer(&rustls::version::TLS13).await;
    let free = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let nobody = free.local_addr().unwrap().port();
    drop(free);
    let trust = || test_peer::trusting(&[test_peer::ML_DSA_87_CA]);
    let checking: Arc<dyn CallWrapper> = Checking::trusting(trust());
    for (port, says) in [
        (nobody, "nothing is listening there"),
        (untrusted, "its certificate is not one this machine trusts"),
    ] {
        for wrapper in [None, Some(&checking)] {
            let request = swage_outbound_tls::http_client_builder(&trust())
                .unwrap()
                .build()
                .unwrap()
                .post(format!("https://localhost:{port}/v1/messages"));
            let error = send(ProviderCallPurpose::Round, wrapper, "hosted", "", request)
                .await
                .expect_err("no connection");
            let error = swage_core::ProviderError::from(error);
            assert!(
                matches!(&error, swage_core::ProviderError::NotConnected(told) if told.contains(says)),
                "wrapped: {}, {error:?}",
                wrapper.is_some()
            );
            assert!(error.is_retriable());
        }
    }
}

#[tokio::test]
async fn a_peer_the_machine_cannot_verify_is_refused_before_any_wrapper_is_asked() {
    let (port, saw) = tls_peer(&rustls::version::TLS13).await;
    let checking = Checking::trusting(PeerTrust::machine_store());
    let wrapper: Arc<dyn CallWrapper> = checking.clone();

    let error = send(
        ProviderCallPurpose::Round,
        Some(&wrapper),
        "hosted",
        "",
        request(port),
    )
    .await
    .expect_err("refused");
    assert!(
        matches!(&error, SendError::Connection(error)
            if error.stage == ConnectionStage::Opening
                && !error.request_left()
                && error.message.contains("could not be secured")),
        "{error:?}"
    );
    assert!(checking.told.lock().unwrap().is_empty(), "no wrapper asked");
    let saw = saw.lock().unwrap();
    assert!(
        saw.connections.iter().all(Vec::is_empty),
        "nothing reached the peer: {:?}",
        saw.connections
    );
}

/// Lets every request go and reads nothing.
#[derive(Debug)]
struct Passing;

#[async_trait]
impl CallWrapper for Passing {
    async fn before_send(&self, _call: OutgoingCall) -> Result<Admitted, CallStopped> {
        Ok(Admitted::default())
    }
}

#[tokio::test]
async fn a_reply_that_outlasts_its_requests_timeout_fails_on_a_held_connection() {
    // Answers the head and the first bytes of a longer body, then holds the
    // connection open with nothing more.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut line = String::new();
        while socket.read_line(&mut line).await.unwrap() > 0 && !line.ends_with("\r\n\r\n") {}
        socket
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\nhalf")
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    });
    let wrapper: Arc<dyn CallWrapper> = Arc::new(Passing);

    let reply = send(
        ProviderCallPurpose::Round,
        Some(&wrapper),
        "hosted",
        "",
        reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/"))
            .timeout(std::time::Duration::from_secs(1)),
    )
    .await
    .expect("the head arrives in time");
    let started = std::time::Instant::now();
    let error = reply.bytes().await.expect_err("the body does not");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert!(
        format!("{:?}", error).contains("did not carry the reply within the request's 1 seconds"),
        "{error:?}"
    );
    peer.abort();
}

/// An endpoint on loopback answering every read on a connection with
/// `length` bytes of `x`.
async fn answering_with(length: usize) -> reqwest::Url {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = reqwest::Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                loop {
                    line.clear();
                    if socket.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    if line != "\r\n" {
                        continue;
                    }
                    let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n");
                    let socket = socket.get_mut();
                    if socket.write_all(head.as_bytes()).await.is_err()
                        || socket.write_all(&vec![b'x'; length]).await.is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    url
}

/// A peer on loopback that answers each request on a connection `after`
/// the request arrives, by the runtime's clock, saying on `arrived` when
/// each does.
async fn answering_after(
    after: std::time::Duration,
) -> (reqwest::Url, tokio::sync::mpsc::UnboundedReceiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = reqwest::Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let (arrived, arrivals) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let arrived = arrived.clone();
            tokio::spawn(async move {
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                loop {
                    line.clear();
                    if socket.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    if line != "\r\n" {
                        continue;
                    }
                    let _ = arrived.send(());
                    tokio::time::sleep(after).await;
                    let reply = "HTTP/1.1 200 OK\r\ncontent-length: 8\r\n\r\nevidence";
                    if socket.get_mut().write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, arrivals)
}

/// The runtime's clock stands still and moves only as the test moves it:
/// a task that is always ready keeps the runtime from moving it to the
/// next timer by itself, as a paused runtime with nothing to run does.
#[tokio::test(start_paused = true)]
async fn an_answer_within_ten_seconds_is_read_and_a_later_one_is_not() {
    let busy = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    // Read `/evidence` from a peer answering `after` the request arrives,
    // moving the clock on by `moved` once it has.
    let read_after = |after: std::time::Duration, moved: std::time::Duration| async move {
        let (url, mut arrivals) = answering_after(after).await;
        let connection = super::HeldConnection::open(
            &url,
            &PeerTrust::for_address(url.as_str()),
            super::OPENING_TIME_LIMIT,
        )
        .await
        .unwrap();
        let read = tokio::spawn(async move {
            let started = tokio::time::Instant::now();
            let read = connection.read("/evidence").await;
            (read, started.elapsed())
        });
        arrivals.recv().await.expect("the request arrives");
        tokio::time::advance(moved).await;
        // A read still waiting is let have its answer, so that a limit
        // longer than the test allows fails the test rather than hold it.
        for _ in 0..1_000 {
            if read.is_finished() {
                break;
            }
            tokio::task::yield_now().await;
        }
        if !read.is_finished() {
            tokio::time::advance(after).await;
        }
        read.await.unwrap()
    };

    let (read, _) = read_after(
        std::time::Duration::from_millis(9_900),
        std::time::Duration::from_millis(9_900),
    )
    .await;
    assert_eq!(read.expect("read within ten seconds").body, "evidence");

    let (read, waited) = read_after(
        std::time::Duration::from_millis(10_100),
        std::time::Duration::from_secs(10),
    )
    .await;
    let error = read.expect_err("not read after ten");
    assert_eq!(error.stage, ConnectionStage::Evidence, "{error}");
    assert_eq!(waited, std::time::Duration::from_secs(10));
    busy.abort();
}

#[tokio::test]
async fn an_answer_up_to_a_mebibyte_is_read_and_a_longer_one_is_not() {
    const MEBIBYTE: usize = 1024 * 1024;
    let url = answering_with(MEBIBYTE).await;
    let connection = super::HeldConnection::open(
        &url,
        &PeerTrust::for_address(url.as_str()),
        super::OPENING_TIME_LIMIT,
    )
    .await
    .unwrap();
    let published = connection
        .read("/evidence")
        .await
        .expect("a mebibyte is read");
    assert_eq!(published.body.len(), MEBIBYTE);

    let url = answering_with(MEBIBYTE + 1).await;
    let connection = super::HeldConnection::open(
        &url,
        &PeerTrust::for_address(url.as_str()),
        super::OPENING_TIME_LIMIT,
    )
    .await
    .unwrap();
    let error = connection
        .read("/evidence")
        .await
        .expect_err("one byte more is not");
    assert_eq!(error.stage, ConnectionStage::Evidence, "{error}");
}

#[tokio::test]
async fn a_connection_closed_after_its_evidence_answer_sends_nothing() {
    // Answers the first request on a connection, closes it, and keeps
    // whatever else arrived.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (heard, mut received) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let heard = heard.clone();
            tokio::spawn(async move {
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                while socket.read_line(&mut line).await.unwrap_or(0) > 0 && line != "\r\n" {
                    line.clear();
                }
                let reply =
                    "HTTP/1.1 200 OK\r\ncontent-length: 8\r\nconnection: close\r\n\r\nevidence";
                let _ = socket.get_mut().write_all(reply.as_bytes()).await;
                let _ = socket.get_mut().shutdown().await;
                let mut rest = Vec::new();
                let _ = socket.read_to_end(&mut rest).await;
                let _ = heard.send(rest);
            });
        }
    });
    let wrapper = Checking::trusting(PeerTrust::for_address("http://127.0.0.1"));
    let as_wrapper: Arc<dyn CallWrapper> = wrapper.clone();
    let error = send(
        ProviderCallPurpose::Round,
        Some(&as_wrapper),
        "hosted",
        "",
        reqwest::Client::new()
            .post(format!("http://{address}/v1/messages"))
            .body("abc"),
    )
    .await
    .expect_err("the connection is gone");
    assert!(
        matches!(&error, SendError::Connection(error)
            if error.stage == ConnectionStage::Sending && !error.request_left()),
        "{error:?}"
    );
    assert_eq!(wrapper.told.lock().unwrap()[0].1, "evidence");
    assert_eq!(
        received.recv().await.unwrap(),
        b"",
        "nothing of the request reached the endpoint"
    );
}
