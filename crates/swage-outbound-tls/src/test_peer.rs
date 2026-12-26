//! A TLS peer on loopback for a test to connect a client to.
//!
//! The peer offers the key exchange groups, cipher suites and certificates
//! its test names, answers one HTTP request, and records what the connection
//! used. Its certificates are signed by roots no machine's store holds, so
//! the client under test is given the roots it should trust ([`trusting`]),
//! or none, to show it refuses the peer.

use std::sync::Arc;

use aws_lc_rs::signature::{ML_DSA_87_SIGNING, PqdsaKeyPair};
use rustls::crypto::{CryptoProvider, SupportedKxGroup};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::{CertifiedKey, Signer, SigningKey};
use rustls::{
    CipherSuite, HandshakeKind, NamedGroup, ServerConfig, SignatureAlgorithm, SignatureScheme,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::PeerTrust;

pub mod old;

/// The rustls the peer is built on, for the groups and suites a test names.
pub use rustls;

// Test-only keys and certificates, valid for `localhost` and `127.0.0.1`
// until 2126, made with OpenSSL. The keys protect nothing.

/// The root that signed the peer's ML-DSA-87 certificate, in PEM.
pub const ML_DSA_87_CA: &[u8] = include_bytes!("test_peer/fixtures/ml-dsa-87-ca.pem");
/// The root that signed the peer's ECDSA P-384 certificate, in PEM.
pub const P384_CA: &[u8] = include_bytes!("test_peer/fixtures/p384-ca.pem");
const ML_DSA_87_LEAF: &[u8] = include_bytes!("test_peer/fixtures/ml-dsa-87-leaf.pem");
const ML_DSA_87_LEAF_KEY: &[u8] = include_bytes!("test_peer/fixtures/ml-dsa-87-leaf.key");
const P384_LEAF: &[u8] = include_bytes!("test_peer/fixtures/p384-leaf.pem");
const P384_LEAF_KEY: &[u8] = include_bytes!("test_peer/fixtures/p384-leaf.key");

/// The trust of a client that accepts a peer signed by one of `roots`, each
/// in PEM ([`ML_DSA_87_CA`], [`P384_CA`]), beside the machine's store.
pub fn trusting(roots: &[&[u8]]) -> PeerTrust {
    PeerTrust::machine_store_and(roots.iter().map(|root| {
        CertificateDer::from_pem_slice(root).expect("a test root is one PEM certificate")
    }))
}

/// The machine's certificate store as this process reads it, holding
/// `roots`, each in PEM, until this is dropped.
///
/// rustls reads the store from the file `SSL_CERT_FILE` names when a client
/// is made, so a test can show a client that trusts nothing but the
/// machine's store reaching a test peer. Every client the process makes
/// while this is held reads the same store, so a test that holds it runs in
/// a process of its own: an integration test file with that one test.
pub struct MachineStore(std::path::PathBuf);

impl MachineStore {
    /// Point the store at `roots`.
    ///
    /// # Safety
    ///
    /// This sets an environment variable, so no other thread may be
    /// running: call it before the test starts its runtime.
    pub unsafe fn holding(roots: &[&[u8]]) -> Self {
        let file =
            std::env::temp_dir().join(format!("swage-machine-store-{}.pem", std::process::id()));
        std::fs::write(&file, roots.concat()).expect("write the test store");
        // SAFETY: the caller runs no other thread.
        unsafe { std::env::set_var("SSL_CERT_FILE", &file) };
        Self(file)
    }
}

impl Drop for MachineStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What a test peer saw of the one connection it accepted.
#[derive(Debug)]
pub struct PeerRecord {
    pub group: Option<NamedGroup>,
    pub suite: Option<CipherSuite>,
    /// Whether the peer had to ask the client for another key share
    /// ([`HandshakeKind::FullWithHelloRetryRequest`]) because the client
    /// opened with a share for a group the peer did not choose.
    pub handshake: Option<HandshakeKind>,
    /// The certificate the peer served: `"ML-DSA-87"`, `"ECDSA P-384"`, or
    /// `"none"` where the client asked for a scheme neither can sign with.
    pub certificate: &'static str,
}

/// A TLS peer on loopback that answers one HTTP request with `ok`, offering
/// the given groups, suites and certificates. Returns its port and the task
/// that ends with what the connection used; the task fails where the
/// client refuses the peer.
pub async fn serve_once(
    groups: Vec<&'static dyn SupportedKxGroup>,
    suites: Vec<rustls::SupportedCipherSuite>,
    certificates: Certificates,
) -> (u16, tokio::task::JoinHandle<PeerRecord>) {
    serve_once_answering(groups, suites, certificates, "ok").await
}

/// [`serve_once`], answering the request with `body`.
pub async fn serve_once_answering(
    groups: Vec<&'static dyn SupportedKxGroup>,
    suites: Vec<rustls::SupportedCipherSuite>,
    certificates: Certificates,
    body: &'static str,
) -> (u16, tokio::task::JoinHandle<PeerRecord>) {
    let (port, connections) = serve_answering(groups, suites, certificates, body, 1).await;
    let handle = tokio::spawn(async move {
        connections
            .await
            .expect("the peer's connection")
            .pop()
            .expect("one connection")
    });
    (port, handle)
}

/// [`serve_once_answering`] for `connections` connections in turn, each
/// answering one request and served by one configuration, so a client may
/// resume on a later connection the session it began on an earlier one.
/// The task ends with what each connection used, in the order accepted.
pub async fn serve_answering(
    groups: Vec<&'static dyn SupportedKxGroup>,
    suites: Vec<rustls::SupportedCipherSuite>,
    certificates: Certificates,
    body: &'static str,
    connections: usize,
) -> (u16, tokio::task::JoinHandle<Vec<PeerRecord>>) {
    let provider = CryptoProvider {
        kx_groups: groups,
        cipher_suites: suites,
        ..rustls::crypto::aws_lc_rs::default_provider()
    };
    let resolver = Arc::new(certificates);
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .expect("the peer's suites serve a protocol version")
        .with_no_client_auth()
        .with_cert_resolver(resolver.clone());
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let port = listener
        .local_addr()
        .expect("the listener has an address")
        .port();
    let handle = tokio::spawn(async move {
        let mut records = Vec::with_capacity(connections);
        for _ in 0..connections {
            let (socket, _) = listener.accept().await.expect("accept the connection");
            let mut stream = acceptor.accept(socket).await.expect("TLS handshake");
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = stream.read(&mut buffer).await.expect("read the request");
                assert_ne!(read, 0, "connection closed before the request ended");
                request.extend_from_slice(&buffer[..read]);
            }
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(reply.as_bytes())
                .await
                .expect("write the reply");
            stream.shutdown().await.expect("close the connection");
            let (_, connection) = stream.get_ref();
            let record = PeerRecord {
                group: connection
                    .negotiated_key_exchange_group()
                    .map(|group| group.name()),
                suite: connection
                    .negotiated_cipher_suite()
                    .map(|suite| suite.suite()),
                handshake: connection.handshake_kind(),
                certificate: resolver.chosen(),
            };
            records.push(record);
        }
        records
    });
    (port, handle)
}

/// What secures a connection a test accepts itself, serving `certificates`
/// with every group and suite rustls offers by default.
pub fn acceptor(certificates: Certificates) -> tokio_rustls::TlsAcceptor {
    let config = ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("the default suites serve a protocol version")
    .with_no_client_auth()
    .with_cert_resolver(Arc::new(certificates));
    tokio_rustls::TlsAcceptor::from(Arc::new(config))
}

/// The certificates a test peer holds, served by the first signature
/// scheme in the client's order that one of them can sign with.
#[derive(Debug)]
pub struct Certificates {
    ml_dsa: Option<Arc<CertifiedKey>>,
    p384: Option<Arc<CertifiedKey>>,
    chosen: std::sync::Mutex<&'static str>,
}

impl Certificates {
    pub fn ml_dsa_only() -> Self {
        Self::new(true, false)
    }

    pub fn p384_only() -> Self {
        Self::new(false, true)
    }

    pub fn both() -> Self {
        Self::new(true, true)
    }

    fn new(ml_dsa: bool, p384: bool) -> Self {
        let ml_dsa = ml_dsa.then(|| {
            let key = PrivatePkcs8KeyDer::from_pem_slice(ML_DSA_87_LEAF_KEY)
                .expect("the ML-DSA test key is PKCS#8 in PEM");
            let pair = PqdsaKeyPair::from_pkcs8(&ML_DSA_87_SIGNING, key.secret_pkcs8_der())
                .expect("the ML-DSA test key is an ML-DSA-87 key");
            Arc::new(CertifiedKey::new(
                chain(ML_DSA_87_LEAF),
                Arc::new(MlDsa87Key(Arc::new(pair))),
            ))
        });
        let p384 = p384.then(|| {
            let key =
                PrivateKeyDer::from_pem_slice(P384_LEAF_KEY).expect("the P-384 test key is in PEM");
            let signing = rustls::crypto::aws_lc_rs::default_provider()
                .key_provider
                .load_private_key(key)
                .expect("the P-384 test key is one aws-lc-rs signs with");
            Arc::new(CertifiedKey::new(chain(P384_LEAF), signing))
        });
        Self {
            ml_dsa,
            p384,
            chosen: std::sync::Mutex::new("none"),
        }
    }

    fn chosen(&self) -> &'static str {
        *self
            .chosen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn chain(leaf: &[u8]) -> Vec<CertificateDer<'static>> {
    CertificateDer::pem_slice_iter(leaf)
        .collect::<Result<_, _>>()
        .expect("a test chain is PEM certificates")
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
                *self
                    .chosen
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = name;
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
