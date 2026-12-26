//! A TLS peer on loopback that is too old for rustls.

use std::sync::{Arc, Mutex, PoisonError};

use openssl::asn1::{Asn1Integer, Asn1Time};
use openssl::bn::BigNum;
use openssl::dh::Dh;
use openssl::dsa::Dsa;
use openssl::ec::{EcGroup, EcKey};
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::{PKey, PKeyRef, Private};
use openssl::rsa::Rsa;
use openssl::ssl::{Ssl, SslContext, SslMethod, SslOptions, SslVersion};
use openssl::x509::extension::{BasicConstraints, SubjectAlternativeName};
use openssl::x509::{X509, X509Name};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_openssl::SslStream;

/// The key an old peer proves itself with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OldKey {
    Rsa(u32),
    P256,
    /// 1024 bits.
    Dsa,
}

/// The hash an old peer's certificate is signed with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OldHash {
    Md5,
    Sha1,
    Sha256,
}

/// What an old peer offers. [`OldPeer::default`] is a TLS 1.2 server of its
/// day, and a test sets what it is about.
#[derive(Debug, Clone)]
pub struct OldPeer {
    pub oldest: SslVersion,
    pub newest: SslVersion,
    /// In OpenSSL's names.
    pub suites: &'static str,
    /// Whether it chooses by its own order of `suites` or by the client's.
    pub chooses: bool,
    pub key: OldKey,
    pub certificate_hash: OldHash,
    /// The groups it knows by name, in OpenSSL's names.
    pub groups: &'static str,
    /// The hosts its certificate names.
    pub host: &'static str,
}

impl Default for OldPeer {
    fn default() -> Self {
        Self {
            oldest: SslVersion::TLS1_2,
            newest: SslVersion::TLS1_2,
            suites: "ALL",
            chooses: true,
            key: OldKey::Rsa(2048),
            certificate_hash: OldHash::Sha256,
            groups: "P-256:P-384",
            host: "localhost",
        }
    }
}

impl OldPeer {
    /// A peer that speaks TLS 1.0 and nothing newer.
    pub fn tls10() -> Self {
        Self {
            oldest: SslVersion::TLS1,
            newest: SslVersion::TLS1,
            ..Self::default()
        }
    }
}

/// An old peer that is running, until its test's runtime ends.
#[derive(Debug)]
pub struct RunningOldPeer {
    pub port: u16,
    /// The root that signed its certificate, in PEM.
    pub root: Vec<u8>,
    sessions: Arc<Mutex<Vec<OldSession>>>,
}

/// One session a client completed with an old peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OldSession {
    /// `"TLSv1.2"`, for instance.
    pub version: &'static str,
    /// In OpenSSL's names.
    pub suite: String,
    /// How many requests the client made in it.
    pub requests: usize,
}

impl RunningOldPeer {
    /// The first `count` sessions, waiting for the peer to finish its half of
    /// each.
    pub async fn first_sessions(&self, count: usize) -> Vec<OldSession> {
        loop {
            let sessions = self.sessions();
            if sessions.len() >= count {
                return sessions;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// The sessions made so far, in the order they were made.
    pub fn sessions(&self) -> Vec<OldSession> {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// A peer on loopback that answers every HTTP request with `ok` and keeps
/// its connections open.
pub async fn serve(peer: OldPeer) -> RunningOldPeer {
    let (context, root) = context(&peer);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let port = listener.local_addr().expect("a bound address").port();
    let sessions = Arc::<Mutex<Vec<OldSession>>>::default();
    let seen = Arc::clone(&sessions);
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let ssl = Ssl::new(&context).expect("a session of the peer's");
            tokio::spawn(answer(ssl, socket, Arc::clone(&seen)));
        }
    });
    RunningOldPeer {
        port,
        root,
        sessions,
    }
}

async fn answer(ssl: Ssl, socket: tokio::net::TcpStream, seen: Arc<Mutex<Vec<OldSession>>>) {
    let mut stream = SslStream::new(ssl, socket).expect("a stream of the peer's");
    if std::pin::Pin::new(&mut stream).accept().await.is_err() {
        return;
    }
    let index = {
        let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.push(OldSession {
            version: stream.ssl().version_str(),
            suite: stream
                .ssl()
                .current_cipher()
                .expect("a session has a suite")
                .name()
                .to_owned(),
            requests: 0,
        });
        seen.len() - 1
    };
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];
    while let Ok(read @ 1..) = stream.read(&mut buffer).await {
        request.extend_from_slice(&buffer[..read]);
        if !request.windows(4).any(|window| window == b"\r\n\r\n") {
            continue;
        }
        request.clear();
        seen.lock().unwrap_or_else(PoisonError::into_inner)[index].requests += 1;
        let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
        if stream.write_all(reply).await.is_err() {
            return;
        }
    }
}

fn context(peer: &OldPeer) -> (SslContext, Vec<u8>) {
    let root_key = PKey::from_rsa(Rsa::generate(2048).expect("a root's key")).expect("a key");
    let root = certificate(None, &root_key, &root_key, MessageDigest::sha256());
    let key = match peer.key {
        OldKey::Rsa(bits) => PKey::from_rsa(Rsa::generate(bits).expect("an RSA key")),
        OldKey::P256 => {
            let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).expect("P-256");
            PKey::from_ec_key(EcKey::generate(&group).expect("an EC key"))
        }
        OldKey::Dsa => PKey::from_dsa(Dsa::generate(1024).expect("a DSA key")),
    }
    .expect("a key");
    let hash = match peer.certificate_hash {
        OldHash::Md5 => MessageDigest::md5(),
        OldHash::Sha1 => MessageDigest::sha1(),
        OldHash::Sha256 => MessageDigest::sha256(),
    };
    let leaf = certificate(Some((peer.host, &root)), &key, &root_key, hash);

    crate::old_ways::load_older_ciphers().expect("the older ciphers");
    let mut context = SslContext::builder(SslMethod::tls_server()).expect("a server's context");
    context.set_security_level(0);
    crate::old_ways::peer::accept_keys_of_any_length(&mut context);
    if peer.chooses {
        context.set_options(SslOptions::CIPHER_SERVER_PREFERENCE);
    }
    context
        .set_min_proto_version(Some(peer.oldest))
        .expect("the oldest version");
    context
        .set_max_proto_version(Some(peer.newest))
        .expect("the newest version");
    context.set_groups_list(peer.groups).expect("the groups");
    context.set_cipher_list(peer.suites).expect("the suites");
    context
        .set_tmp_dh(&Dh::get_2048_256().expect("a finite field"))
        .expect("the finite field");
    context.set_certificate(&leaf).expect("the certificate");
    context.set_private_key(&key).expect("its key");
    (context.build(), root.to_pem().expect("the root in PEM"))
}

/// A certificate for `key`, signed by `signer`: a root of its own where it
/// has no `issued` host and root.
fn certificate(
    issued: Option<(&str, &X509)>,
    key: &PKeyRef<Private>,
    signer: &PKeyRef<Private>,
    hash: MessageDigest,
) -> X509 {
    let name = |common: &str| {
        let mut name = X509Name::builder().expect("a name");
        name.append_entry_by_text("CN", common).expect("its entry");
        name.build()
    };
    let mut builder = X509::builder().expect("a certificate");
    builder.set_version(2).expect("version 3");
    let mut serial = BigNum::new().expect("a number");
    serial
        .rand(120, openssl::bn::MsbOption::MAYBE_ZERO, false)
        .expect("a serial number");
    builder
        .set_serial_number(&Asn1Integer::from_bn(&serial).expect("a serial number"))
        .expect("the serial number");
    // Each root has a name of its own, since a chain is looked up by name.
    let root_name = format!("Swage test root {:?}", serial.to_hex_str().expect("in hex"));
    let subject = name(issued.map_or(root_name.as_str(), |(host, _)| host));
    builder.set_subject_name(&subject).expect("the subject");
    builder
        .set_issuer_name(issued.map_or(&*subject, |(_, root)| root.subject_name()))
        .expect("the issuer");
    builder
        .set_not_before(&Asn1Time::days_from_now(0).expect("today"))
        .expect("the start");
    builder
        .set_not_after(&Asn1Time::days_from_now(30).expect("a month on"))
        .expect("the end");
    builder.set_pubkey(key).expect("the key");
    match issued {
        None => builder.append_extension(
            BasicConstraints::new()
                .critical()
                .ca()
                .build()
                .expect("the constraints"),
        ),
        Some((host, _)) => {
            let names = SubjectAlternativeName::new()
                .dns(host)
                .build(&builder.x509v3_context(None, None))
                .expect("the names");
            builder.append_extension(names)
        }
    }
    .expect("the extension");
    builder.sign(signer, hash).expect("the signature");
    builder.build()
}
