use rustls::crypto::CryptoProvider;
use rustls::crypto::aws_lc_rs::{cipher_suite, kx_group};
use rustls::{CipherSuite, HandshakeKind, NamedGroup, SignatureScheme};

use crate::provider::{SECP521R1, hash_length};
use crate::test_peer::{
    Certificates, ML_DSA_87_CA, P384_CA, serve_answering, serve_once, trusting,
};
use crate::{http_client_builder, install, provider};

mod old_servers;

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
fn installing_twice_leaves_this_crates_provider_the_process_default() {
    install().unwrap();
    install().unwrap();
    let installed = CryptoProvider::get_default().expect("a provider installed");
    assert_eq!(group_names(installed), group_names(&provider()));
    let suites = |provider: &CryptoProvider| -> Vec<CipherSuite> {
        provider
            .cipher_suites
            .iter()
            .map(|suite| suite.suite())
            .collect()
    };
    assert_eq!(suites(installed), suites(&provider()));
}

/// What the peer on `port` answers a client that trusts `roots`, each in
/// PEM, beside the machine's store.
async fn fetch(port: u16, roots: &[&[u8]]) -> Result<String, reqwest::Error> {
    http_client_builder(&trusting(roots))
        .unwrap()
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
async fn a_client_that_met_a_classical_peer_opens_on_the_hybrid_share_at_the_next() {
    // Both peers are `localhost`, so a client that remembered the group the
    // first chose would open its next connection there with that group's
    // share. A peer that offers both answers a share for a group it did not
    // choose with a request for another, which it records.
    let client = http_client_builder(&trusting(&[ML_DSA_87_CA, P384_CA]))
        .unwrap()
        .build()
        .unwrap();
    let get = |port: u16| {
        let client = client.clone();
        async move {
            client
                .get(format!("https://localhost:{port}/"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        }
    };

    let (port, classical) = serve_once(
        vec![kx_group::X25519, kx_group::SECP384R1],
        rustls::crypto::aws_lc_rs::DEFAULT_CIPHER_SUITES.to_vec(),
        Certificates::p384_only(),
    )
    .await;
    assert_eq!(get(port).await, "ok");
    assert_eq!(classical.await.unwrap().group, Some(NamedGroup::secp384r1));

    let (port, mixed) = serve_once(
        vec![
            kx_group::X25519,
            kx_group::SECP384R1,
            kx_group::X25519MLKEM768,
        ],
        rustls::crypto::aws_lc_rs::DEFAULT_CIPHER_SUITES.to_vec(),
        Certificates::both(),
    )
    .await;
    assert_eq!(get(port).await, "ok");
    let record = mixed.await.unwrap();
    assert_eq!(record.group, Some(NamedGroup::X25519MLKEM768));
    assert_eq!(record.handshake, Some(HandshakeKind::Full));
}

#[tokio::test]
async fn a_client_resumes_on_its_next_connection_the_session_a_peer_began() {
    // One peer serves both connections from one configuration, so it can
    // resume the session the first began; a client that kept no session
    // would make a second full handshake.
    let (port, peer) = serve_answering(
        vec![kx_group::X25519MLKEM768, kx_group::SECP384R1],
        rustls::crypto::aws_lc_rs::DEFAULT_CIPHER_SUITES.to_vec(),
        Certificates::both(),
        "ok",
        2,
    )
    .await;
    let client = http_client_builder(&trusting(&[ML_DSA_87_CA, P384_CA]))
        .unwrap()
        .build()
        .unwrap();
    for _ in 0..2 {
        let answer = client
            .get(format!("https://localhost:{port}/"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(answer, "ok");
    }
    let records = peer.await.unwrap();
    assert_eq!(records[0].handshake, Some(HandshakeKind::Full));
    assert_eq!(records[1].handshake, Some(HandshakeKind::Resumed));
    // The resumed session still opens on the post-quantum share.
    assert_eq!(records[1].group, Some(NamedGroup::X25519MLKEM768));
}

#[tokio::test]
async fn clients_made_separately_resume_nothing_of_each_other() {
    // Each configuration keeps its own sessions, so a second client meeting
    // the peer the first met makes a full handshake.
    let (port, peer) = serve_answering(
        vec![kx_group::X25519MLKEM768],
        rustls::crypto::aws_lc_rs::DEFAULT_CIPHER_SUITES.to_vec(),
        Certificates::both(),
        "ok",
        2,
    )
    .await;
    for _ in 0..2 {
        assert_eq!(fetch(port, &[ML_DSA_87_CA, P384_CA]).await.unwrap(), "ok");
    }
    let records = peer.await.unwrap();
    assert_eq!(records[1].handshake, Some(HandshakeKind::Full));
}
