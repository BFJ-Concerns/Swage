//! The command line's client for an HTTPS gateway takes Swage's outbound
//! TLS and the machine's certificate store: a gateway offering only
//! ML-KEM-1024 and serving only an ML-DSA-87 certificate, which a client on
//! rustls's own defaults cannot meet, is reached once the store vouches for
//! it. It runs in a process of its own, since it points the store at a test
//! root (`test_peer::MachineStore`).

use swage_client::http::GatewayClient;
use swage_outbound_tls::test_peer::rustls::NamedGroup;
use swage_outbound_tls::test_peer::rustls::crypto::aws_lc_rs::{DEFAULT_CIPHER_SUITES, kx_group};
use swage_outbound_tls::test_peer::{self, Certificates, MachineStore};

#[test]
fn the_gateway_client_reaches_a_post_quantum_only_gateway_the_store_vouches_for() {
    // SAFETY: no other thread is running yet; this test is its process's
    // only one.
    let _store = unsafe { MachineStore::holding(&[test_peer::ML_DSA_87_CA]) };
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (port, peer) = test_peer::serve_once_answering(
                vec![kx_group::MLKEM1024],
                DEFAULT_CIPHER_SUITES.to_vec(),
                Certificates::ml_dsa_only(),
                r#"{"status":"ok"}"#,
            )
            .await;
            GatewayClient::from_local_address(&format!("https://localhost:{port}"))
                .unwrap()
                .health()
                .await
                .unwrap();
            let record = peer.await.unwrap();
            assert_eq!(record.group, Some(NamedGroup::MLKEM1024));
            assert_eq!(record.certificate, "ML-DSA-87");
        });
}
