//! The handshake with a server too old for rustls.
//!
//! rustls speaks TLS 1.2 and 1.3 with an ephemeral elliptic-curve or
//! post-quantum key exchange and an AES-GCM or ChaCha20 cipher, and nothing
//! else. A server that offers only what came before, or an algorithm rustls
//! passes over, is spoken to here, with OpenSSL.
//!
//! # What is offered
//!
//! The ClientHello sent here opens with all that rustls offers, in the same
//! order, and lists the old algorithms after it. TLS authenticates the
//! ClientHello along with the rest of the handshake, so a server that has
//! something stronger and is asked here chooses it, and nobody between the
//! two can take it out of the list unseen. The same holds of the version: one
//! hello offers every version from TLS 1.0 to 1.3, and no later one is sent
//! that offers fewer, so a server that has TLS 1.2 is never asked for 1.0.
//! [`Terms`] says how far the list goes:
//!
//! - [`Terms::CurrentSystems`]: what at least one current mainstream operating
//!   system accepts by default for the programs that run on it, each version
//!   and algorithm taken by itself;
//! - [`Terms::CurrentSystemsWithoutFiniteFields`]: the same without
//!   finite-field Diffie-Hellman, for a server that exchanged too short a key
//!   that way and may have another;
//! - [`Terms::Anything`]: whatever this OpenSSL speaks, for a server a person
//!   has allowed.
//!
//! What a list cannot say, such as how long a key must be, is judged once the
//! handshake is done and before anything is sent ([`Session::beyond_current`]).
//!
//! # What is accepted
//!
//! A session is worth having here only where it is an old one
//! ([`Session::is_old`]). One that rustls could have made is given up: the
//! server had something better to offer than its first answer said, and the
//! caller tells of that first failure.
//!
//! The certificate is verified against the same roots and for the same host
//! as rustls verifies it. Only the algorithms it may be signed with, and the
//! length of its keys, differ.

use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::OnceLock;
use std::task::{Context, Poll};

use foreign_types::ForeignTypeRef;
use openssl::error::ErrorStack;
use openssl::nid::Nid;
use openssl::pkey::{Id, PKeyRef, Public};
use openssl::provider::Provider;
use openssl::ssl::{
    Ssl, SslContext, SslMethod, SslOptions, SslRef, SslSessionCacheMode, SslVerifyMode, SslVersion,
};
use openssl::x509::store::X509StoreBuilder;
use openssl::x509::verify::{X509CheckFlags, X509VerifyFlags};
use openssl::x509::{X509, X509Ref, X509VerifyResult};
use rustls::NamedGroup;
use rustls::pki_types::CertificateDer;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_openssl::SslStream;

use crate::PeerTrust;
use crate::allowed::Leave;
use crate::peer_trust::Roots;

/// How old a server's algorithms and protocol version may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Terms {
    CurrentSystems,
    CurrentSystemsWithoutFiniteFields,
    Anything,
}

/// The TLS 1.3 suites, as rustls orders them ([`crate::provider`]).
const STRONG_TLS13_SUITES: [&str; 3] = [
    "TLS_AES_256_GCM_SHA384",
    "TLS_AES_128_GCM_SHA256",
    "TLS_CHACHA20_POLY1305_SHA256",
];

/// The other TLS 1.3 suite a current system accepts by default: Debian 13, for
/// a program that uses GnuTLS.
const OLDER_TLS13_SUITE: &str = "TLS_AES_128_CCM_SHA256";

/// The TLS 1.2 suites rustls speaks, in OpenSSL's names and rustls's order.
const STRONG_SUITES: [&str; 6] = [
    "ECDHE-ECDSA-AES256-GCM-SHA384",
    "ECDHE-RSA-AES256-GCM-SHA384",
    "ECDHE-ECDSA-AES128-GCM-SHA256",
    "ECDHE-ECDSA-CHACHA20-POLY1305",
    "ECDHE-RSA-AES128-GCM-SHA256",
    "ECDHE-RSA-CHACHA20-POLY1305",
];

/// The older suites a current system accepts by default, those Swage would
/// sooner have first: those Windows 11 enables, those OpenSSL enables as Debian
/// and Ubuntu ship it, and those GnuTLS enables as Debian ships it.
///
/// A server that follows the client's order takes the first it has, so the
/// order is Swage's choice of key exchange and hash:
///
/// 1. forward secrecy with SHA-384, on an elliptic curve before in a finite
///    field;
/// 2. forward secrecy with a shorter hash, on a curve, which may be P-384,
///    before in a finite field, whose length is the server's to choose;
/// 3. the RSA key exchange, SHA-384 first. A server that has SHA-384 there
///    alone is met on 2, as a session without forward secrecy can be read by
///    whoever later has the server's key.
///
/// Within each an AEAD cipher comes before CBC.
///
/// Windows: <https://learn.microsoft.com/windows/win32/secauthn/tls-cipher-suites-in-windows-11>;
/// Debian 13 and Ubuntu 26.04: `openssl ciphers -v DEFAULT`; Debian 13:
/// `gnutls-cli --priority NORMAL -l`. Each as it stood on 2026-12-26.
const OLDER_SUITES: [&str; 28] = [
    "ECDHE-ECDSA-AES256-SHA384",
    "ECDHE-RSA-AES256-SHA384",
    "DHE-RSA-AES256-GCM-SHA384",
    "ECDHE-ECDSA-AES256-CCM",
    "ECDHE-ECDSA-AES128-CCM",
    "ECDHE-ECDSA-AES128-SHA256",
    "ECDHE-RSA-AES128-SHA256",
    "ECDHE-ECDSA-AES256-SHA",
    "ECDHE-RSA-AES256-SHA",
    "ECDHE-ECDSA-AES128-SHA",
    "ECDHE-RSA-AES128-SHA",
    "DHE-RSA-AES128-GCM-SHA256",
    "DHE-RSA-CHACHA20-POLY1305",
    "DHE-RSA-AES256-CCM",
    "DHE-RSA-AES128-CCM",
    "DHE-RSA-AES256-SHA256",
    "DHE-RSA-AES128-SHA256",
    "DHE-RSA-AES256-SHA",
    "DHE-RSA-AES128-SHA",
    "AES256-GCM-SHA384",
    "AES128-GCM-SHA256",
    "AES256-CCM",
    "AES128-CCM",
    "AES256-SHA256",
    "AES128-SHA256",
    "AES256-SHA",
    "AES128-SHA",
    "DES-CBC3-SHA",
];

/// Everything else OpenSSL speaks, but for the suites that verify no
/// certificate or encrypt nothing.
const EVERY_SUITE: &str = "ALL:!aNULL:!eNULL:!PSK:!SRP";

/// The key exchange groups, as [`crate::provider`] orders them, and X448 after
/// them, which OpenSSL enables as Debian and Ubuntu ship it. A `?` passes over
/// a group this OpenSSL was built without.
const GROUPS: &str =
    "X25519MLKEM768:SecP256r1MLKEM768:?MLKEM1024:?MLKEM768:P-384:P-521:X25519:P-256:X448";

/// The finite fields that have a name (RFC 7919), listed after those groups
/// under [`Terms::Anything`] alone. A server may have nothing but one of them,
/// and it is met there. Another, with a field of its own, may follow the RFC
/// and pass over its finite-field suites for a client that names any field it
/// does not know, and settle on the RSA key exchange.
const NAMED_FIELDS: &str = "?ffdhe8192:?ffdhe6144:?ffdhe4096:?ffdhe3072:?ffdhe2048";

/// The curves a server a person allows may have in place of those.
const OLDER_GROUPS: &str =
    "?brainpoolP512r1:?brainpoolP384r1:?brainpoolP256r1:?P-224:?P-192:?secp256k1";

/// The signatures the server is asked for: post-quantum, then P-384 and
/// P-521, then the rest by the length of their hash, SHA-1 last. A server
/// whose key is for RSASSA-PSS alone signs with an `rsa_pss_pss` one.
const SIGNATURES: &str = "?mldsa87:?mldsa65:?mldsa44:ecdsa_secp384r1_sha384:ecdsa_secp521r1_sha512:\
     rsa_pss_rsae_sha512:rsa_pss_pss_sha512:rsa_pss_rsae_sha384:rsa_pss_pss_sha384:\
     rsa_pkcs1_sha512:rsa_pkcs1_sha384:ed25519:ecdsa_secp256r1_sha256:rsa_pss_rsae_sha256:\
     rsa_pss_pss_sha256:rsa_pkcs1_sha256:ed448:ECDSA+SHA1:RSA+SHA1";

/// The signatures only a server a person allows may use.
const OLDER_SIGNATURES: &str = "?ECDSA+SHA224:?RSA+SHA224:?DSA+SHA256:?DSA+SHA224:?DSA+SHA1";

/// The shortest RSA key a current system accepts by default: Windows takes a
/// certificate with one from a company's own authority, and Debian 13 one from
/// any, for a program that uses GnuTLS.
///
/// <https://learn.microsoft.com/windows/whats-new/deprecated-features>, read
/// on 2026-12-26; Debian by its `wget`, tried that day.
const SHORTEST_RSA_KEY: u32 = 1024;
/// The shortest finite field a current system accepts by default: Debian 13's
/// `wget`, which uses GnuTLS, connected to a server with one of 1008 bits and
/// refused one of 1007, tried on 2026-12-26.
const SHORTEST_FINITE_FIELD: u32 = 1008;
/// The shortest RSA key rustls accepts.
const SHORTEST_STRONG_RSA_KEY: u32 = 2048;

/// The machinery of the handshake, made the first time a server needs it.
pub(crate) struct OldWays {
    trust: PeerTrust,
    current_systems: OnceLock<Result<SslContext, String>>,
    without_finite_fields: OnceLock<Result<SslContext, String>>,
    anything: OnceLock<Result<SslContext, String>>,
}

impl OldWays {
    pub(crate) fn new(trust: PeerTrust) -> Self {
        Self {
            trust,
            current_systems: OnceLock::new(),
            without_finite_fields: OnceLock::new(),
            anything: OnceLock::new(),
        }
    }

    fn context(&self, terms: Terms) -> Result<&SslContext, OldWaysError> {
        let made = match terms {
            Terms::CurrentSystems => &self.current_systems,
            Terms::CurrentSystemsWithoutFiniteFields => &self.without_finite_fields,
            Terms::Anything => &self.anything,
        };
        made.get_or_init(|| context(&self.trust, terms).map_err(|error| error.to_string()))
            .as_ref()
            .map_err(|error| OldWaysError::Unavailable(error.clone()))
    }

    /// Make a session with the server on `stream`, verified as `host`.
    pub(crate) async fn handshake<S>(
        &self,
        terms: Terms,
        host: &str,
        stream: S,
    ) -> Result<OldStream<S>, OldWaysError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let context = self.context(terms)?;
        let unavailable = |error: ErrorStack| OldWaysError::Unavailable(error.to_string());
        let mut ssl = Ssl::new(context).map_err(unavailable)?;
        // `*.example`, never `a*.example`, as rustls reads a name.
        ssl.param_mut()
            .set_hostflags(X509CheckFlags::NO_PARTIAL_WILDCARDS);
        match host.parse::<IpAddr>() {
            Ok(address) => ssl.param_mut().set_ip(address).map_err(unavailable)?,
            Err(_) => {
                ssl.set_hostname(host).map_err(unavailable)?;
                ssl.param_mut().set_host(host).map_err(unavailable)?;
            }
        }
        let mut stream = SslStream::new(ssl, stream).map_err(unavailable)?;
        if let Err(error) = Pin::new(&mut stream).connect().await {
            return Err(match stream.ssl().verify_result() {
                X509VerifyResult::OK => OldWaysError::Refused(error.to_string()),
                wrong => OldWaysError::Certificate(wrong.error_string().to_owned()),
            });
        }
        let session = Session::of(stream.ssl()).ok_or_else(|| {
            OldWaysError::Refused("the session it made could not be read".to_owned())
        })?;
        Ok(OldStream {
            stream,
            session,
            taken_back: None,
        })
    }
}

/// RC4 and the rest of what OpenSSL keeps in a provider of its own, loaded
/// for as long as the process runs.
pub(crate) fn load_older_ciphers() -> Result<(), ErrorStack> {
    static OLDER: OnceLock<Result<Provider, ErrorStack>> = OnceLock::new();
    match OLDER.get_or_init(|| Provider::try_load(None, "legacy", true)) {
        Ok(_) => Ok(()),
        Err(error) => Err(error.clone()),
    }
}

fn context(trust: &PeerTrust, terms: Terms) -> Result<SslContext, ErrorStack> {
    if terms == Terms::Anything {
        // Before the context is made, which is when OpenSSL looks for them.
        load_older_ciphers()?;
    }
    let mut context = SslContext::builder(SslMethod::tls_client())?;
    // The lists below say what may be used, and `Session` judges the rest:
    // OpenSSL's levels allow a SHA-1 signature only where they allow
    // everything.
    context.set_security_level(0);
    // `Session` judges the length of a finite field too.
    peer::accept_keys_of_any_length(&mut context);
    context.set_min_proto_version(Some(SslVersion::TLS1))?;
    let mut options = SslOptions::ALL
        | SslOptions::NO_COMPRESSION
        | SslOptions::NO_RENEGOTIATION
        // A server from before RFC 5746 says nothing of renegotiation, which
        // is refused here whatever it says.
        | SslOptions::from_bits_retain(openssl_sys::SSL_OP_LEGACY_SERVER_CONNECT);
    // Without these fragments the CBC suites of TLS 1.0 are open to BEAST.
    options &= !SslOptions::DONT_INSERT_EMPTY_FRAGMENTS;
    context.set_options(options);
    context.set_session_cache_mode(SslSessionCacheMode::OFF);

    let mut suites = [STRONG_SUITES.as_slice(), OLDER_SUITES.as_slice()].concat();
    if terms == Terms::CurrentSystemsWithoutFiniteFields {
        suites.retain(|suite| !suite.starts_with("DHE-"));
    }
    let mut groups = GROUPS.to_owned();
    let mut signatures = SIGNATURES.to_owned();
    if terms == Terms::Anything {
        suites.push(EVERY_SUITE);
        groups = format!("{groups}:{NAMED_FIELDS}:{OLDER_GROUPS}");
        signatures = format!("{signatures}:{OLDER_SIGNATURES}");
    }
    let tls13_suites = [STRONG_TLS13_SUITES.as_slice(), &[OLDER_TLS13_SUITE]].concat();
    context.set_ciphersuites(&tls13_suites.join(":"))?;
    context.set_cipher_list(&suites.join(":"))?;
    context.set_groups_list(&groups)?;
    context.set_sigalgs_list(&signatures)?;
    // The suites with a CBC cipher are none HTTP/2 allows (RFC 9113,
    // section 9.2.2).
    context.set_alpn_protos(b"\x08http/1.1")?;

    let mut roots = X509StoreBuilder::new()?;
    // Any certificate among the roots is trusted as it stands, as rustls
    // trusts it, whether or not it signed itself.
    roots.set_flags(X509VerifyFlags::PARTIAL_CHAIN)?;
    if let Roots::MachineStore { beside } = &trust.0 {
        let machine = rustls_native_certs::load_native_certs().certs;
        for root in machine.iter().chain(beside) {
            // rustls passes over a root it cannot read, and so is one here.
            if let Ok(root) = X509::from_der(root) {
                roots.add_cert(root)?;
            }
        }
    }
    context.set_verify_cert_store(roots.build())?;
    context.set_verify(SslVerifyMode::PEER);
    Ok(context.build())
}

/// Why no old session was made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OldWaysError {
    /// OpenSSL could not be set up.
    Unavailable(String),
    /// The server and Swage found nothing they both speak, or the server went
    /// away.
    Refused(String),
    /// The server's certificate is not one Swage accepts for the host.
    Certificate(String),
}

/// A version of TLS older than those rustls speaks, or one it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Version {
    Tls10,
    Tls11,
    Tls12,
    Tls13,
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Tls10 => "TLS 1.0",
            Self::Tls11 => "TLS 1.1",
            Self::Tls12 => "TLS 1.2",
            Self::Tls13 => "TLS 1.3",
        })
    }
}

/// What a session made here was agreed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub version: Version,
    /// The cipher suite, by its name in IANA's registry.
    pub cipher_suite: &'static str,
    /// The key exchange group. A server that exchanges keys with RSA, or in a
    /// finite field of its own, uses none.
    pub group: Option<NamedGroup>,
    /// The certificates the server presented, its own first.
    pub certificates: Vec<CertificateDer<'static>>,
    /// The SubjectPublicKeyInfo of the server's own certificate, in DER.
    pub public_key_info: Vec<u8>,
    /// The key the server exchanged, where it exchanged one.
    exchanged: Option<Key>,
    /// The hash the server signed the handshake with, where it signed.
    signed_with: Option<Hash>,
    /// Each key of the chain the certificate was verified by.
    keys: Vec<Key>,
    /// The hash each certificate of that chain but its root is signed with.
    chain_signed_with: Vec<Hash>,
    strong_suite: bool,
    suite_of_a_current_system: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Rsa(u32),
    /// An RSA key for RSASSA-PSS alone, which rustls does not know.
    RsaPss(u32),
    FiniteField(u32),
    Dsa(u32),
    /// On a curve rustls knows, or a post-quantum one.
    Strong,
    /// On Curve448, which a current system accepts and rustls does not know.
    Curve448,
    /// On any other curve, by name.
    OtherCurve(&'static str),
}

/// The hash a signature is made over, as far as it matters here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hash {
    Md5,
    Sha1,
    Longer,
}

impl Key {
    fn of(key: &PKeyRef<Public>) -> Self {
        match key.id() {
            Id::RSA => Self::Rsa(key.bits()),
            Id::RSA_PSS => Self::RsaPss(key.bits()),
            Id::DH | Id::DHX => Self::FiniteField(key.bits()),
            Id::DSA => Self::Dsa(key.bits()),
            Id::X448 | Id::ED448 => Self::Curve448,
            Id::EC => {
                let curve = key.ec_key().ok().and_then(|key| key.group().curve_name());
                match curve {
                    Some(Nid::X9_62_PRIME256V1 | Nid::SECP384R1 | Nid::SECP521R1) => Self::Strong,
                    named => Self::OtherCurve(
                        named
                            .and_then(|curve| curve.short_name().ok())
                            .unwrap_or("unnamed"),
                    ),
                }
            }
            // X25519, Ed25519 and the post-quantum ones.
            _ => Self::Strong,
        }
    }
}

impl Hash {
    fn of(digest: Nid) -> Self {
        match digest {
            Nid::MD2 | Nid::MD4 | Nid::MD5 => Self::Md5,
            Nid::SHA1 | Nid::MD5_SHA1 => Self::Sha1,
            _ => Self::Longer,
        }
    }
}

impl Session {
    /// The session `ssl` has made, or nothing where it names a version or a
    /// suite there is no name for here.
    fn of(ssl: &SslRef) -> Option<Self> {
        let version = match ssl.version2()? {
            SslVersion::TLS1 => Version::Tls10,
            SslVersion::TLS1_1 => Version::Tls11,
            SslVersion::TLS1_2 => Version::Tls12,
            SslVersion::TLS1_3 => Version::Tls13,
            _ => return None,
        };
        let suite = ssl.current_cipher()?;
        let chain: Vec<&X509Ref> = ssl.verified_chain()?.iter().collect();
        let strong_suite =
            STRONG_TLS13_SUITES.contains(&suite.name()) || STRONG_SUITES.contains(&suite.name());
        let exchanged = peer::exchanged_key(ssl);
        Some(Self {
            version,
            cipher_suite: suite.standard_name()?,
            group: exchanged.and_then(|_| peer::group(ssl)),
            certificates: ssl
                .peer_cert_chain()?
                .iter()
                .map(|certificate| certificate.to_der().map(CertificateDer::from))
                .collect::<Result<_, _>>()
                .ok()?,
            public_key_info: ssl
                .peer_certificate()?
                .public_key()
                .and_then(|key| key.public_key_to_der())
                .ok()?,
            exchanged,
            signed_with: peer::signature_digest(ssl).map(Hash::of),
            keys: chain
                .iter()
                .map(|certificate| certificate.public_key().map(|key| Key::of(&key)))
                .collect::<Result<_, _>>()
                .ok()?,
            chain_signed_with: chain
                .iter()
                .take(chain.len().saturating_sub(1))
                .map(|certificate| {
                    let algorithm = certificate.signature_algorithm().object().nid();
                    algorithm
                        .signature_algorithms()
                        .map_or(Hash::Longer, |algorithms| Hash::of(algorithms.digest))
                })
                .collect(),
            strong_suite,
            suite_of_a_current_system: strong_suite
                || suite.name() == OLDER_TLS13_SUITE
                || OLDER_SUITES.contains(&suite.name()),
        })
    }

    /// Whether rustls would have refused a server that has nothing better.
    pub(crate) fn is_old(&self) -> bool {
        let long_hash = |hash: &Hash| *hash == Hash::Longer;
        !(self.version >= Version::Tls12
            && self.strong_suite
            && self.signed_with.as_ref().is_none_or(long_hash)
            && self.chain_signed_with.iter().all(long_hash)
            && self
                .exchanged
                .iter()
                .chain(&self.keys)
                .all(|key| match key {
                    Key::Rsa(bits) => *bits >= SHORTEST_STRONG_RSA_KEY,
                    Key::Strong => true,
                    Key::RsaPss(_)
                    | Key::Curve448
                    | Key::OtherCurve(_)
                    | Key::Dsa(_)
                    | Key::FiniteField(_) => false,
                }))
    }

    /// Whether the server exchanged a finite-field key shorter than any
    /// current system accepts.
    pub(crate) fn has_short_finite_field(&self) -> bool {
        matches!(self.exchanged, Some(Key::FiniteField(bits)) if bits < SHORTEST_FINITE_FIELD)
    }

    /// What of this session no current system accepts by default, in words
    /// that follow "the best it offers is". Empty where one accepts it
    /// all.
    pub(crate) fn beyond_current(&self) -> Vec<String> {
        let mut beyond = Vec::new();
        if !self.suite_of_a_current_system {
            beyond.push(format!("the {} cipher suite", self.cipher_suite));
        }
        let refused = |key: &Key| match key {
            Key::Rsa(bits) | Key::RsaPss(bits) if *bits < SHORTEST_RSA_KEY => {
                Some(format!("a {bits}-bit RSA key"))
            }
            Key::FiniteField(bits) if *bits < SHORTEST_FINITE_FIELD => {
                Some(format!("a {bits}-bit Diffie-Hellman key"))
            }
            Key::OtherCurve(name) => Some(format!("the {name} elliptic curve")),
            Key::Dsa(bits) => Some(format!("a {bits}-bit DSA key")),
            _ => None,
        };
        beyond.extend(self.exchanged.iter().chain(&self.keys).filter_map(refused));
        if self
            .signed_with
            .iter()
            .chain(&self.chain_signed_with)
            .any(|hash| *hash == Hash::Md5)
        {
            beyond.push("an MD5 signature".to_owned());
        }
        beyond.dedup();
        beyond
    }
}

/// What OpenSSL knows of the peer and the openssl crate has no call for.
pub(crate) mod peer {
    use std::ffi::{c_int, c_long, c_void};
    use std::ptr;

    use foreign_types::ForeignType;
    use openssl::pkey::PKey;
    use openssl::ssl::SslContextBuilder;
    use openssl_sys::{
        EVP_PKEY, NID_X448, NID_X25519, NID_undef, SSL, SSL_CTRL_GET_PEER_TMP_KEY, SSL_CTX,
        SSL_ctrl,
    };

    use super::{ForeignTypeRef, Key, NamedGroup, Nid, Public, SslRef};

    // From <openssl/ssl.h>.
    const SSL_CTRL_GET_PEER_SIGNATURE_NID: c_int = 108;
    const SSL_CTRL_GET_NEGOTIATED_GROUP: c_int = 134;
    // From <openssl/obj_mac.h>.
    const NID_FFDHE2048: c_int = 1126;
    const NID_FFDHE3072: c_int = 1127;
    const NID_FFDHE4096: c_int = 1128;
    const NID_FFDHE6144: c_int = 1129;
    const NID_FFDHE8192: c_int = 1130;
    /// Marks a group's own code point, where OpenSSL has no NID for it.
    const GROUP_WITHOUT_NID: c_long = 0x0100_0000;

    type SecurityCallback = unsafe extern "C" fn(
        ssl: *const SSL,
        context: *const SSL_CTX,
        operation: c_int,
        bits: c_int,
        nid: c_int,
        other: *mut c_void,
        extra: *mut c_void,
    ) -> c_int;

    unsafe extern "C" {
        fn SSL_CTX_set_security_callback(context: *mut SSL_CTX, callback: SecurityCallback);
    }

    unsafe extern "C" fn allow(
        _: *const SSL,
        _: *const SSL_CTX,
        _: c_int,
        _: c_int,
        _: c_int,
        _: *mut c_void,
        _: *mut c_void,
    ) -> c_int {
        1
    }

    /// Take a finite field of any length: OpenSSL refuses one under 1024 bits
    /// at every security level, and older servers have 1008, 768 and 512.
    pub(crate) fn accept_keys_of_any_length(context: &mut SslContextBuilder) {
        // SAFETY: the context is live, and the callback has the type
        // <openssl/ssl.h> gives it and reads nothing it is handed.
        unsafe { SSL_CTX_set_security_callback(context.as_ptr(), allow) };
    }

    /// The key the server exchanged, or `None` where it exchanged none: the
    /// RSA key exchange.
    pub(super) fn exchanged_key(ssl: &SslRef) -> Option<Key> {
        let mut key: *mut EVP_PKEY = ptr::null_mut();
        // SAFETY: `ssl` is a live SSL, and this control writes one owned
        // EVP_PKEY through the pointer it is given where it returns 1.
        let key: PKey<Public> = unsafe {
            let found = SSL_ctrl(
                ssl.as_ptr(),
                SSL_CTRL_GET_PEER_TMP_KEY,
                0,
                ptr::from_mut(&mut key).cast(),
            );
            if found != 1 || key.is_null() {
                return None;
            }
            PKey::from_ptr(key)
        };
        Some(Key::of(&key))
    }

    /// The hash the server signed the handshake with, or `None` where it
    /// signed nothing.
    pub(super) fn signature_digest(ssl: &SslRef) -> Option<Nid> {
        let mut digest: c_int = NID_undef;
        // SAFETY: `ssl` is a live SSL, and this control writes one int
        // through the pointer it is given.
        let found = unsafe {
            SSL_ctrl(
                ssl.as_ptr(),
                SSL_CTRL_GET_PEER_SIGNATURE_NID,
                0,
                ptr::from_mut(&mut digest).cast(),
            )
        };
        (found == 1 && digest != NID_undef).then(|| Nid::from_raw(digest))
    }

    pub(super) fn group(ssl: &SslRef) -> Option<NamedGroup> {
        // SAFETY: `ssl` is a live SSL, and this control takes no pointer.
        let group = unsafe {
            SSL_ctrl(
                ssl.as_ptr(),
                SSL_CTRL_GET_NEGOTIATED_GROUP,
                0,
                ptr::null_mut(),
            )
        };
        if group & GROUP_WITHOUT_NID != 0 {
            return u16::try_from(group & 0xffff).ok().map(NamedGroup::from);
        }
        let group = Nid::from_raw(i32::try_from(group).ok()?);
        [
            (Nid::X9_62_PRIME256V1, NamedGroup::secp256r1),
            (Nid::SECP384R1, NamedGroup::secp384r1),
            (Nid::SECP521R1, NamedGroup::secp521r1),
            (Nid::from_raw(NID_X25519), NamedGroup::X25519),
            (Nid::from_raw(NID_X448), NamedGroup::X448),
            (Nid::from_raw(NID_FFDHE2048), NamedGroup::FFDHE2048),
            (Nid::from_raw(NID_FFDHE3072), NamedGroup::FFDHE3072),
            (Nid::from_raw(NID_FFDHE4096), NamedGroup::FFDHE4096),
            (Nid::from_raw(NID_FFDHE6144), NamedGroup::FFDHE6144),
            (Nid::from_raw(NID_FFDHE8192), NamedGroup::FFDHE8192),
        ]
        .into_iter()
        .find_map(|(nid, name)| (nid == group).then_some(name))
    }
}

/// A connection to an old server.
pub struct OldStream<S> {
    stream: SslStream<S>,
    session: Session,
    /// Set where only a person's leave allowed the session, and resolved as
    /// they take it back.
    taken_back: Option<Pin<Box<dyn Future<Output = ()> + Send + Sync>>>,
}

impl<S> std::fmt::Debug for OldStream<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OldStream")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl<S> OldStream<S> {
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Fill `output` with keying material exported from the session (RFC 5705,
    /// RFC 8446 section 7.5).
    pub fn export_keying_material(
        &self,
        output: &mut [u8],
        label: &str,
        context: &[u8],
    ) -> Result<(), ErrorStack> {
        self.stream
            .ssl()
            .export_keying_material(output, label, Some(context))
    }

    pub(crate) fn get_ref(&self) -> &S {
        self.stream.get_ref()
    }

    pub(crate) fn protocol(&self) -> Option<&[u8]> {
        self.stream.ssl().selected_alpn_protocol()
    }

    /// The connection, closed as soon as `leave` is taken back.
    pub(crate) fn while_allowed(mut self, leave: Leave) -> Self {
        self.taken_back = Some(Box::pin(leave.taken_back()));
        self
    }

    /// An error once the leave this connection needs has been taken back,
    /// and until then a wake-up for when it is.
    fn still_allowed(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        // The future is dropped once it has resolved, so a leave taken back
        // is remembered by what replaces it: one that resolves every time.
        if let Some(taken_back) = &mut self.taken_back
            && taken_back.as_mut().poll(cx).is_ready()
        {
            self.taken_back = Some(Box::pin(std::future::ready(())));
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "this server is no longer among the old servers Swage may connect to",
            ));
        }
        Ok(())
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for OldStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.still_allowed(cx)?;
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for OldStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.still_allowed(cx)?;
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use openssl::ssl::SslCipher;
    use openssl::stack::StackRef;
    use openssl_sys::{SSL_CTX, stack_st_SSL_CIPHER};

    use super::*;

    unsafe extern "C" {
        fn SSL_CTX_get_ciphers(context: *const SSL_CTX) -> *mut stack_st_SSL_CIPHER;
    }

    /// The suites offered under `terms`, in order, by their IANA names.
    fn suites(terms: Terms) -> Vec<&'static str> {
        let context = context(&PeerTrust::no_certificate(), terms).unwrap();
        // SAFETY: the list belongs to the context, which outlives it here.
        let suites: &StackRef<SslCipher> =
            unsafe { StackRef::from_ptr(SSL_CTX_get_ciphers(context.as_ptr())) };
        suites
            .iter()
            .map(|suite| suite.standard_name().unwrap())
            .collect()
    }

    /// Orders the suites of each protocol version alone, as a session's version
    /// is agreed before its suite is.
    fn by_version(suites: &[&'static str]) -> [Vec<&'static str>; 2] {
        let (earlier, latest) = suites.iter().partition(|suite| suite.contains("_WITH_"));
        [latest, earlier]
    }

    #[test]
    fn what_rustls_offers_is_offered_first_and_in_its_order() {
        let provider = crate::provider();
        let strong: Vec<&'static str> = provider
            .cipher_suites
            .iter()
            .map(|suite| suite.suite().as_str().unwrap())
            .collect();
        let [latest, earlier] = by_version(&strong);
        let latest: Vec<String> = latest
            .iter()
            .map(|suite| suite.replace("TLS13_", "TLS_"))
            .collect();
        for terms in [Terms::CurrentSystems, Terms::Anything] {
            let [offered_latest, offered_earlier] = by_version(&suites(terms));
            assert_eq!(offered_latest[..latest.len()], latest, "{terms:?}");
            assert_eq!(offered_earlier[..earlier.len()], earlier, "{terms:?}");
        }
    }

    #[test]
    fn a_server_a_person_allows_may_have_ciphers_no_current_system_enables() {
        let anything = suites(Terms::Anything);
        let current = suites(Terms::CurrentSystems);
        for older in [
            "TLS_RSA_WITH_RC4_128_SHA",
            "TLS_RSA_WITH_RC4_128_MD5",
            "TLS_RSA_WITH_SEED_CBC_SHA",
            "TLS_RSA_WITH_IDEA_CBC_SHA",
            "TLS_RSA_WITH_CAMELLIA_128_CBC_SHA",
        ] {
            assert!(anything.contains(&older), "{older}: {anything:?}");
            assert!(!current.contains(&older), "{older}");
        }
        for never in ["NULL", "anon", "_DES_CBC", "EXPORT"] {
            assert!(
                !anything.iter().any(|suite| suite.contains(never)),
                "{never}"
            );
        }
    }
}
