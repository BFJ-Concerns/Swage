//! The clients provider calls, listings and fetches are made with
//! (`swage_provider::http::build_client_for`) take Swage's outbound TLS: a
//! peer offering only ML-KEM-1024 and serving only an ML-DSA-87
//! certificate, which a client on rustls's own defaults cannot meet, is
//! reached. It runs in a process of its own, since it points the machine's
//! certificate store at a test root (`test_peer::MachineStore`).

use swage_outbound_tls::test_peer::rustls::NamedGroup;
use swage_outbound_tls::test_peer::rustls::crypto::aws_lc_rs::{DEFAULT_CIPHER_SUITES, kx_group};
use swage_outbound_tls::test_peer::{self, Certificates, MachineStore};

#[test]
fn a_built_client_reaches_a_post_quantum_only_peer_the_store_vouches_for() {
    // SAFETY: no other thread is running yet; this test is its process's
    // only one.
    let _store = unsafe { MachineStore::holding(&[test_peer::ML_DSA_87_CA]) };
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (port, peer) = test_peer::serve_once(
                vec![kx_group::MLKEM1024],
                DEFAULT_CIPHER_SUITES.to_vec(),
                Certificates::ml_dsa_only(),
            )
            .await;
            let address = format!("https://localhost:{port}/");
            let client =
                swage_provider::http::build_client_for(&address, std::convert::identity).unwrap();
            let answer = client
                .get(&address)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert_eq!(answer, "ok");
            let record = peer.await.unwrap();
            assert_eq!(record.group, Some(NamedGroup::MLKEM1024));
            assert_eq!(record.certificate, "ML-DSA-87");
        });
}
