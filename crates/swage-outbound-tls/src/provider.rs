//! What Swage offers a peer on a TLS connection it opens.
//!
//! [`provider`] is the crypto provider every client configuration this crate
//! makes is built on. It is aws-lc-rs's, ordered so that a post-quantum
//! algorithm is chosen wherever the peer allows one and P-384 or P-521 next,
//! with nothing dropped, so a peer that offers only classical algorithms
//! still connects:
//!
//! - Key exchange offers the hybrid X25519MLKEM768 first, then the other
//!   ML-KEM groups, then P-384 and P-521, then X25519 and P-256. The first
//!   ClientHello carries a key share for the hybrid alone, so a classical peer
//!   answers with a retry naming the group it picks from that order rather
//!   than settling on a classical share sent ahead of P-384.
//! - A certificate chain signed with ML-DSA-44, -65 or -87 verifies as the
//!   others do, and the signature schemes the peer is asked to sign with put
//!   ML-DSA first, ECDSA on P-384 and P-521 next, then the rest.
//! - Cipher suites whose hash is SHA-384 come before those hashed with
//!   SHA-256. The ciphers themselves are as aws-lc-rs ships them.
//!
//! A configuration made by this crate names the provider itself, so a client
//! built from one takes it wherever and whenever the client is built.
//! [`install`] also makes it the process-wide default, which is what code
//! outside this crate's reach is given when it asks rustls for a provider: a
//! dependency that opens a connection of its own. The binary calls it before
//! anything else runs.

use std::cmp::Reverse;
use std::sync::{Arc, LazyLock};

use aws_lc_rs::agreement;
use rustls::crypto::{
    ActiveKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup, WebPkiSupportedAlgorithms,
    aws_lc_rs::{self as rustls_aws_lc, kx_group},
};
use rustls::pki_types::SignatureVerificationAlgorithm;
use rustls::{NamedGroup, PeerMisbehaved, ProtocolVersion, SignatureScheme, SupportedCipherSuite};

/// Another crypto provider was made the process default before Swage's own.
#[derive(Debug, thiserror::Error)]
#[error(
    "a TLS provider other than Swage's was installed first, so outbound connections would not use Swage's"
)]
pub struct OtherProviderInstalled;

/// Makes [`provider`] the process-wide default, for code that asks rustls for
/// one instead of taking a configuration from this crate.
///
/// Calling it again once it is installed does nothing.
pub fn install() -> Result<(), OtherProviderInstalled> {
    if provider().install_default().is_ok() {
        return Ok(());
    }
    match CryptoProvider::get_default() {
        Some(installed) if offers_the_same_groups(installed) => Ok(()),
        _ => Err(OtherProviderInstalled),
    }
}

/// [`provider`], built once and shared by every configuration made on it.
pub(crate) static SHARED: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| Arc::new(provider()));

/// The crypto provider for outbound TLS, in the order this module describes.
pub fn provider() -> CryptoProvider {
    let base = rustls_aws_lc::default_provider();
    let mut cipher_suites = base.cipher_suites;
    cipher_suites.sort_by_key(|suite| Reverse(hash_length(*suite)));
    CryptoProvider {
        cipher_suites,
        kx_groups: vec![
            &HYBRID_WITHOUT_CLASSICAL_SHARE,
            kx_group::SECP256R1MLKEM768,
            kx_group::MLKEM1024,
            kx_group::MLKEM768,
            kx_group::SECP384R1,
            &SECP521R1,
            kx_group::X25519,
            kx_group::SECP256R1,
        ],
        signature_verification_algorithms: *SIGNATURE_VERIFICATION,
        ..base
    }
}

/// The length of the hash a suite's handshake and key schedule use.
pub(crate) fn hash_length(suite: SupportedCipherSuite) -> usize {
    match suite {
        SupportedCipherSuite::Tls13(suite) => suite.common.hash_provider.output_len(),
        SupportedCipherSuite::Tls12(suite) => suite.common.hash_provider.output_len(),
    }
}

fn offers_the_same_groups(installed: &CryptoProvider) -> bool {
    let ours = provider();
    installed
        .kx_groups
        .iter()
        .map(|group| group.name())
        .eq(ours.kx_groups.iter().map(|group| group.name()))
}

/// aws-lc-rs's verification algorithms with ML-DSA added, and the schemes
/// offered to a peer in the order this module describes.
static SIGNATURE_VERIFICATION: LazyLock<WebPkiSupportedAlgorithms> = LazyLock::new(|| {
    let base = rustls_aws_lc::default_provider().signature_verification_algorithms;

    static ML_DSA_87: [&dyn SignatureVerificationAlgorithm; 1] = [webpki::aws_lc_rs::ML_DSA_87];
    static ML_DSA_65: [&dyn SignatureVerificationAlgorithm; 1] = [webpki::aws_lc_rs::ML_DSA_65];
    static ML_DSA_44: [&dyn SignatureVerificationAlgorithm; 1] = [webpki::aws_lc_rs::ML_DSA_44];
    let ml_dsa: [(
        SignatureScheme,
        &'static [&'static dyn SignatureVerificationAlgorithm],
    ); 3] = [
        (SignatureScheme::ML_DSA_87, &ML_DSA_87),
        (SignatureScheme::ML_DSA_65, &ML_DSA_65),
        (SignatureScheme::ML_DSA_44, &ML_DSA_44),
    ];
    let preferred_classical = [
        SignatureScheme::ECDSA_NISTP384_SHA384,
        SignatureScheme::ECDSA_NISTP521_SHA512,
    ];
    let rank = |scheme: SignatureScheme| {
        preferred_classical
            .iter()
            .position(|preferred| *preferred == scheme)
            .unwrap_or(preferred_classical.len())
    };

    let mut mapping: Vec<_> = ml_dsa
        .iter()
        .copied()
        .filter(|(scheme, _)| !base.mapping.iter().any(|(known, _)| known == scheme))
        .collect();
    let mut classical = base.mapping.to_vec();
    classical.sort_by_key(|(scheme, _)| rank(*scheme));
    mapping.extend(classical);

    let mut all = base.all.to_vec();
    for (_, algorithms) in ml_dsa {
        for algorithm in algorithms {
            let known = all.iter().any(|existing| {
                existing.public_key_alg_id() == algorithm.public_key_alg_id()
                    && existing.signature_alg_id() == algorithm.signature_alg_id()
            });
            if !known {
                all.push(*algorithm);
            }
        }
    }

    // rustls holds these lists by `'static` reference; they are built once
    // per process.
    WebPkiSupportedAlgorithms {
        all: Vec::leak(all),
        mapping: Vec::leak(mapping),
    }
});

/// X25519MLKEM768 without the X25519 share rustls otherwise sends beside it.
///
/// That extra share lets a classical peer settle on X25519 at once, ahead of
/// the P-384 this module prefers to it; without it such a peer asks for a
/// retry and chooses from the offered order.
#[derive(Debug)]
struct HybridWithoutClassicalShare;

static HYBRID_WITHOUT_CLASSICAL_SHARE: HybridWithoutClassicalShare = HybridWithoutClassicalShare;

impl SupportedKxGroup for HybridWithoutClassicalShare {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        Ok(Box::new(HybridExchange(kx_group::X25519MLKEM768.start()?)))
    }

    fn name(&self) -> NamedGroup {
        kx_group::X25519MLKEM768.name()
    }

    fn fips(&self) -> bool {
        kx_group::X25519MLKEM768.fips()
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        kx_group::X25519MLKEM768.usable_for_version(version)
    }
}

struct HybridExchange(Box<dyn ActiveKeyExchange>);

impl ActiveKeyExchange for HybridExchange {
    fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, rustls::Error> {
        self.0.complete(peer_pub_key)
    }

    fn complete_for_tls_version(
        self: Box<Self>,
        peer_pub_key: &[u8],
        tls_version: &rustls::SupportedProtocolVersion,
    ) -> Result<SharedSecret, rustls::Error> {
        self.0.complete_for_tls_version(peer_pub_key, tls_version)
    }

    fn pub_key(&self) -> &[u8] {
        self.0.pub_key()
    }

    fn group(&self) -> NamedGroup {
        self.0.group()
    }
}

/// ECDHE on P-521, which aws-lc-rs implements and rustls does not offer.
#[derive(Debug)]
pub(crate) struct Secp521r1;

pub(crate) static SECP521R1: Secp521r1 = Secp521r1;

impl SupportedKxGroup for Secp521r1 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        let random = aws_lc_rs::rand::SystemRandom::new();
        let private = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P521, &random)
            .map_err(|_| rustls::Error::FailedToGetRandomBytes)?;
        let public = private
            .compute_public_key()
            .map_err(|_| rustls::Error::FailedToGetRandomBytes)?;
        Ok(Box::new(Secp521r1Exchange { private, public }))
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::secp521r1
    }
}

struct Secp521r1Exchange {
    private: agreement::EphemeralPrivateKey,
    public: agreement::PublicKey,
}

impl ActiveKeyExchange for Secp521r1Exchange {
    fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, rustls::Error> {
        // TLS carries an EC point uncompressed only (RFC 8446 §4.2.8.2).
        if peer_pub_key.first() != Some(&0x04) {
            return Err(PeerMisbehaved::InvalidKeyShare.into());
        }
        let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P521, peer_pub_key);
        agreement::agree_ephemeral(self.private, peer, (), |secret| {
            Ok(SharedSecret::from(secret))
        })
        .map_err(|()| PeerMisbehaved::InvalidKeyShare.into())
    }

    fn pub_key(&self) -> &[u8] {
        self.public.as_ref()
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::secp521r1
    }
}
