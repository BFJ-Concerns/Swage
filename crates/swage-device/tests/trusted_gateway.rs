//! A device's link to a gateway over TLS that the machine's certificate
//! store vouches for. It runs in a process of its own, since it points the
//! store at a test root through `SSL_CERT_FILE`, which every client the
//! process makes afterwards would read.

use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt as _, StreamExt as _};
use swage_device::{ConnectionEnd, DeviceConnection};
use swage_outbound_tls::test_peer::{self, Certificates};
use swage_protocol::device::{DeviceFrame, GatewayFrame};
use swage_tool::dispatch::ToolDispatcher;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

/// A file removed when it goes out of scope, whether the test passed or not.
struct Removed(std::path::PathBuf);

impl Drop for Removed {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn a_device_links_to_a_gateway_the_machines_store_vouches_for() {
    let store = Removed(
        std::env::temp_dir().join(format!("swage-device-trusted-{}.pem", std::process::id())),
    );
    std::fs::write(&store.0, test_peer::P384_CA).unwrap();
    // SAFETY: no other thread is running yet; this test is its process's
    // only one.
    unsafe { std::env::set_var("SSL_CERT_FILE", &store.0) };
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(links());
}

async fn links() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let gateway = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let secured = test_peer::acceptor(Certificates::p384_only())
            .accept(tcp)
            .await
            .expect("the device completes the TLS handshake");
        let mut socket = tokio_tungstenite::accept_async(secured).await.unwrap();
        let hello = match socket.next().await {
            Some(Ok(Message::Text(text))) => serde_json::from_str::<DeviceFrame>(&text).unwrap(),
            other => panic!("expected a hello frame, got {other:?}"),
        };
        let welcome = GatewayFrame::Welcome {
            device_id: "device-a".into(),
            heartbeat_interval_secs: 30,
        };
        socket
            .send(Message::Text(
                serde_json::to_string(&welcome).unwrap().into(),
            ))
            .await
            .unwrap();
        socket.close(None).await.unwrap();
        hello
    });
    let connection = Arc::new(DeviceConnection {
        gateway_url: format!("https://localhost:{port}"),
        device_id: "device-a".into(),
        shared_token: "token-a".into(),
        label: None,
        dispatcher: Arc::new(ToolDispatcher::allow_all(vec![])),
        workspace_roots: vec![std::env::temp_dir()],
        reconnect_delay: Duration::from_millis(10),
    });
    let ended = tokio::time::timeout(
        Duration::from_secs(10),
        connection.connect_once(&CancellationToken::new()),
    )
    .await
    .expect("the link ends")
    .expect("the gateway is trusted and welcomes the device");
    assert_eq!(ended, ConnectionEnd::Closed);
    assert!(matches!(
        gateway.await.unwrap(),
        DeviceFrame::Hello { device_id, .. } if device_id == "device-a"
    ));
}
