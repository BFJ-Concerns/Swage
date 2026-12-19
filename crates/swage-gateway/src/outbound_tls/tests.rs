use std::sync::Arc;

use aws_lc_rs::signature::{ML_DSA_87_SIGNING, PqdsaKeyPair};
use rustls::crypto::aws_lc_rs::{cipher_suite, kx_group};
use rustls::crypto::{CryptoProvider, SupportedKxGroup};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::{CertifiedKey, Signer, SigningKey};
use rustls::{CipherSuite, NamedGroup, ServerConfig, SignatureAlgorithm, SignatureScheme};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::{SECP521R1, hash_length, install, provider};

// Test-only keys and certificates, valid for `localhost` and `127.0.0.1`
// until 2126, made with OpenSSL. The keys protect nothing.
const ML_DSA_87_CA: &[u8] = include_bytes!("fixtures/ml-dsa-87-ca.pem");
const ML_DSA_87_LEAF: &[u8] = include_bytes!("fixtures/ml-dsa-87-leaf.pem");
const ML_DSA_87_LEAF_KEY: &[u8] = include_bytes!("fixtures/ml-dsa-87-leaf.key");
const P384_CA: &[u8] = include_bytes!("fixtures/p384-ca.pem");
const P384_LEAF: &[u8] = include_bytes!("fixtures/p384-leaf.pem");
const P384_LEAF_KEY: &[u8] = include_bytes!("fixtures/p384-leaf.key");

fn group_names(provider: &CryptoProvider) -> Vec<NamedGroup> {
    provider
        .kx_groups
        .iter()
        .map(|group| group.name())
        .collect()
}

#[test]
fn key_exchange_offers_post_quantum_first_then_p384_and_p521() {
    assert_eq!(
        group_names(&provider()),
        [
            NamedGroup::X25519MLKEM768,
            NamedGroup::secp256r1MLKEM768,
            NamedGroup::MLKEM1024,
            NamedGroup::MLKEM768,
            NamedGroup::secp384r1,
            NamedGroup::secp521r1,
            NamedGroup::X25519,
            NamedGroup::secp256r1,
        ]
    );
}

#[test]
fn every_group_rustls_offers_by_default_is_still_offered() {
    let ours = group_names(&provider());
    for group in rustls::crypto::aws_lc_rs::default_provider().kx_groups {
        assert!(ours.contains(&group.name()), "{:?} dropped", group.name());
    }
}

#[test]
fn the_first_key_share_is_the_hybrid_alone() {
    let exchange = provider().kx_groups[0].start().unwrap();
    assert_eq!(exchange.group(), NamedGroup::X25519MLKEM768);
    assert!(exchange.hybrid_component().is_none());
}

#[test]
fn suites_hashed_with_sha384_come_before_any_hashed_with_sha256_and_none_is_dropped() {
    let ours: Vec<CipherSuite> = provider()
        .cipher_suites
        .iter()
        .map(|suite| suite.suite())
        .collect();
    assert_eq!(ours[0], CipherSuite::TLS13_AES_256_GCM_SHA384);
    let hash_lengths: Vec<usize> = provider()
        .cipher_suites
        .iter()
        .map(|suite| hash_length(*suite))
        .collect();
    assert!(hash_lengths.windows(2).all(|pair| pair[0] >= pair[1]));

    let mut ours_sorted = ours.clone();
    ours_sorted.sort_by_key(|suite| u16::from(*suite));
    let mut defaults: Vec<CipherSuite> = rustls::crypto::aws_lc_rs::default_provider()
        .cipher_suites
        .iter()
        .map(|suite| suite.suite())
        .collect();
    defaults.sort_by_key(|suite| u16::from(*suite));
    assert_eq!(ours_sorted, defaults);
}

#[test]
fn ml_dsa_is_asked_for_first_then_ecdsa_on_p384_and_p521() {
    let schemes = provider()
        .signature_verification_algorithms
        .supported_schemes();
    assert_eq!(
        schemes[..5],
        [
            SignatureScheme::ML_DSA_87,
            SignatureScheme::ML_DSA_65,
            SignatureScheme::ML_DSA_44,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ECDSA_NISTP521_SHA512,
        ]
    );
    for scheme in rustls::crypto::aws_lc_rs::default_provider()
        .signature_verification_algorithms
        .supported_schemes()
    {
        assert!(schemes.contains(&scheme), "{scheme:?} dropped");
    }
}

#[test]
fn installing_twice_is_harmless() {
    install().unwrap();
    install().unwrap();
}

/// What a test peer saw of the one connection it accepted.
#[derive(Debug)]
struct PeerRecord {
    group: Option<NamedGroup>,
    suite: Option<CipherSuite>,
    certificate: &'static str,
}

/// A TLS peer on loopback that answers one HTTP request with the given
/// groups, suites and certificates, and records what was used.
async fn serve_once(
    groups: Vec<&'static dyn SupportedKxGroup>,
    suites: Vec<rustls::SupportedCipherSuite>,
    certificates: Certificates,
) -> (u16, tokio::task::JoinHandle<PeerRecord>) {
    let provider = CryptoProvider {
        kx_groups: groups,
        cipher_suites: suites,
        ..rustls::crypto::aws_lc_rs::default_provider()
    };
    let resolver = Arc::new(certificates);
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(resolver.clone());
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = acceptor.accept(socket).await.unwrap();
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = stream.read(&mut buffer).await.unwrap();
            assert_ne!(read, 0, "connection closed before the request ended");
            request.extend_from_slice(&buffer[..read]);
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
            .await
            .unwrap();
        stream.shutdown().await.unwrap();
        let (_, connection) = stream.get_ref();
        PeerRecord {
            group: connection
                .negotiated_key_exchange_group()
                .map(|group| group.name()),
            suite: connection
                .negotiated_cipher_suite()
                .map(|suite| suite.suite()),
            certificate: resolver.chosen(),
        }
    });
    (port, handle)
}

async fn fetch(port: u16, roots: &[&[u8]]) -> Result<String, reqwest::Error> {
    install().unwrap();
    let mut builder = reqwest::Client::builder();
    for root in roots {
        builder = builder.add_root_certificate(reqwest::Certificate::from_pem(root).unwrap());
    }
    builder
        .build()?
        .get(format!("https://localhost:{port}/"))
        .send()
        .await?
        .text()
        .await
}

#[tokio::test]
async fn a_peer_offering_only_post_quantum_connects() {
    let (port, peer) = serve_once(
        vec![kx_group::X25519MLKEM768],
        vec![cipher_suite::TLS13_AES_256_GCM_SHA384],
        Certificates::ml_dsa_only(),
    )
    .await;
    assert_eq!(fetch(port, &[ML_DSA_87_CA]).await.unwrap(), "ok");
    let record = peer.await.unwrap();
    assert_eq!(record.group, Some(NamedGroup::X25519MLKEM768));
    assert_eq!(record.suite, Some(CipherSuite::TLS13_AES_256_GCM_SHA384));
    assert_eq!(record.certificate, "ML-DSA-87");
}

#[tokio::test]
async fn a_peer_offering_both_is_met_with_post_quantum() {
    let (port, peer) = serve_once(
        vec![
            kx_group::X25519,
            kx_group::SECP384R1,
            kx_group::X25519MLKEM768,
        ],
        rustls::crypto::aws_lc_rs::DEFAULT_CIPHER_SUITES.to_vec(),
        Certificates::both(),
    )
    .await;
    assert_eq!(fetch(port, &[ML_DSA_87_CA, P384_CA]).await.unwrap(), "ok");
    let record = peer.await.unwrap();
    assert_eq!(record.group, Some(NamedGroup::X25519MLKEM768));
    assert_eq!(record.suite, Some(CipherSuite::TLS13_AES_256_GCM_SHA384));
    assert_eq!(record.certificate, "ML-DSA-87");
}

#[tokio::test]
async fn a_classical_peer_offering_p384_connects_on_p384() {
    let (port, peer) = serve_once(
        vec![kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1],
        vec![
            cipher_suite::TLS13_AES_128_GCM_SHA256,
            cipher_suite::TLS13_AES_256_GCM_SHA384,
        ],
        Certificates::p384_only(),
    )
    .await;
    assert_eq!(fetch(port, &[P384_CA]).await.unwrap(), "ok");
    let record = peer.await.unwrap();
    assert_eq!(record.group, Some(NamedGroup::secp384r1));
    assert_eq!(record.suite, Some(CipherSuite::TLS13_AES_256_GCM_SHA384));
    assert_eq!(record.certificate, "ECDSA P-384");
}

#[tokio::test]
async fn a_classical_peer_without_p384_or_p521_connects_on_what_it_has() {
    let (port, peer) = serve_once(
        vec![kx_group::SECP256R1, kx_group::X25519],
        vec![cipher_suite::TLS13_CHACHA20_POLY1305_SHA256],
        Certificates::p384_only(),
    )
    .await;
    assert_eq!(fetch(port, &[P384_CA]).await.unwrap(), "ok");
    let record = peer.await.unwrap();
    assert_eq!(record.group, Some(NamedGroup::X25519));
    assert_eq!(
        record.suite,
        Some(CipherSuite::TLS13_CHACHA20_POLY1305_SHA256)
    );
}

#[tokio::test]
async fn a_peer_offering_p521_connects_on_p521() {
    let (port, peer) = serve_once(
        vec![&SECP521R1, kx_group::X25519],
        rustls::crypto::aws_lc_rs::DEFAULT_CIPHER_SUITES.to_vec(),
        Certificates::p384_only(),
    )
    .await;
    assert_eq!(fetch(port, &[P384_CA]).await.unwrap(), "ok");
    assert_eq!(peer.await.unwrap().group, Some(NamedGroup::secp521r1));
}

#[tokio::test]
async fn a_peer_whose_certificate_no_trusted_root_signed_is_refused() {
    // The peer's chain is signed by the P-384 test root, which the client
    // is not given; the ML-DSA root it trusts signed nothing the peer holds.
    let (port, peer) = serve_once(
        vec![kx_group::X25519MLKEM768, kx_group::SECP384R1],
        rustls::crypto::aws_lc_rs::DEFAULT_CIPHER_SUITES.to_vec(),
        Certificates::p384_only(),
    )
    .await;
    let error = fetch(port, &[ML_DSA_87_CA])
        .await
        .expect_err("an unverifiable peer is refused");
    assert!(error.is_connect(), "{error:?}");
    let chain = std::iter::successors(Some(&error as &dyn std::error::Error), |error| {
        error.source()
    })
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join(": ");
    assert!(chain.contains("invalid peer certificate"), "{chain}");
    // The peer's own task fails its handshake with the refusal.
    assert!(peer.await.is_err());
}

#[tokio::test]
async fn a_secure_websocket_refuses_a_peer_the_system_store_did_not_sign() {
    install().unwrap();
    // The peer's chain is signed by the P-384 test root, which no system
    // store holds; a secure WebSocket link verifies against the system's.
    let (port, peer) = serve_once(
        vec![kx_group::X25519MLKEM768, kx_group::SECP384R1],
        rustls::crypto::aws_lc_rs::DEFAULT_CIPHER_SUITES.to_vec(),
        Certificates::p384_only(),
    )
    .await;
    let refused = swage_client::websocket::GatewayWebSocket::connect(
        &format!("https://localhost:{port}"),
        uuid::Uuid::nil(),
    )
    .await
    .err()
    .expect("an unverifiable peer is refused");
    let refused = refused.to_string();
    assert!(
        refused.contains("invalid peer certificate") && refused.contains("UnknownIssuer"),
        "{refused}"
    );
    assert!(peer.await.is_err(), "the peer's handshake failed too");
}

#[tokio::test]
async fn a_devices_link_refuses_a_peer_the_system_store_did_not_sign() {
    install().unwrap();
    let (port, peer) = serve_once(
        vec![kx_group::X25519MLKEM768, kx_group::SECP384R1],
        rustls::crypto::aws_lc_rs::DEFAULT_CIPHER_SUITES.to_vec(),
        Certificates::p384_only(),
    )
    .await;
    let device = swage_device::DeviceConnection {
        gateway_url: format!("https://localhost:{port}"),
        device_id: "device-a".into(),
        shared_token: "token-a".into(),
        label: None,
        dispatcher: Arc::new(swage_tool::dispatch::ToolDispatcher::allow_all(vec![])),
        workspace_roots: Vec::new(),
        reconnect_delay: std::time::Duration::from_millis(10),
    };
    let refused = device
        .connect_once(&tokio_util::sync::CancellationToken::new())
        .await
        .expect_err("an unverifiable peer is refused")
        .to_string();
    assert!(
        refused.contains("invalid peer certificate") && refused.contains("UnknownIssuer"),
        "{refused}"
    );
    assert!(peer.await.is_err(), "the peer's handshake failed too");
}

/// The certificates a test peer holds, served by the first signature
/// scheme in the client's order that one of them can sign with.
#[derive(Debug)]
struct Certificates {
    ml_dsa: Option<Arc<CertifiedKey>>,
    p384: Option<Arc<CertifiedKey>>,
    chosen: std::sync::Mutex<&'static str>,
}

impl Certificates {
    fn ml_dsa_only() -> Self {
        Self::new(true, false)
    }

    fn p384_only() -> Self {
        Self::new(false, true)
    }

    fn both() -> Self {
        Self::new(true, true)
    }

    fn new(ml_dsa: bool, p384: bool) -> Self {
        let ml_dsa = ml_dsa.then(|| {
            let key = PrivatePkcs8KeyDer::from_pem_slice(ML_DSA_87_LEAF_KEY).unwrap();
            let pair =
                PqdsaKeyPair::from_pkcs8(&ML_DSA_87_SIGNING, key.secret_pkcs8_der()).unwrap();
            Arc::new(CertifiedKey::new(
                chain(ML_DSA_87_LEAF),
                Arc::new(MlDsa87Key(Arc::new(pair))),
            ))
        });
        let p384 = p384.then(|| {
            let key = PrivateKeyDer::from_pem_slice(P384_LEAF_KEY).unwrap();
            let signing = rustls::crypto::aws_lc_rs::default_provider()
                .key_provider
                .load_private_key(key)
                .unwrap();
            Arc::new(CertifiedKey::new(chain(P384_LEAF), signing))
        });
        Self {
            ml_dsa,
            p384,
            chosen: std::sync::Mutex::new("none"),
        }
    }

    fn chosen(&self) -> &'static str {
        *self.chosen.lock().unwrap()
    }
}

fn chain(leaf: &[u8]) -> Vec<CertificateDer<'static>> {
    CertificateDer::pem_slice_iter(leaf)
        .collect::<Result<_, _>>()
        .unwrap()
}

impl ResolvesServerCert for Certificates {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        for scheme in client_hello.signature_schemes() {
            let found = match scheme {
                SignatureScheme::ML_DSA_87 => self.ml_dsa.clone().map(|key| (key, "ML-DSA-87")),
                SignatureScheme::ECDSA_NISTP384_SHA384 => {
                    self.p384.clone().map(|key| (key, "ECDSA P-384"))
                }
                _ => None,
            };
            if let Some((key, name)) = found {
                *self.chosen.lock().unwrap() = name;
                return Some(key);
            }
        }
        None
    }
}

#[derive(Debug)]
struct MlDsa87Key(Arc<PqdsaKeyPair>);

impl SigningKey for MlDsa87Key {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        offered
            .contains(&SignatureScheme::ML_DSA_87)
            .then(|| Box::new(MlDsa87Signer(self.0.clone())) as Box<dyn Signer>)
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::Unknown(0)
    }
}

#[derive(Debug)]
struct MlDsa87Signer(Arc<PqdsaKeyPair>);

impl Signer for MlDsa87Signer {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        let mut signature = vec![0; ML_DSA_87_SIGNING.signature_len()];
        let written = self
            .0
            .sign(message, &mut signature)
            .map_err(|_| rustls::Error::General("ML-DSA signing failed".into()))?;
        signature.truncate(written);
        Ok(signature)
    }

    fn scheme(&self) -> SignatureScheme {
        SignatureScheme::ML_DSA_87
    }
}
