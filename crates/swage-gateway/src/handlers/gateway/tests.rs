use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use axum::Router;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use swage_storage::store::{Storage, TopicStore};

use super::shutdown_peer_is_local;
use crate::{
    handlers::test_support::body_json,
    server::build_router,
    state::AppState,
    test_support::{MockProvider, MockStorage},
    websocket::ServerEvent,
};

/// Variant of `make_router` that also returns the shutdown signal and a
/// broadcast receiver so shutdown tests can observe both side-effects.
fn make_shutdown_router() -> (
    Router,
    Arc<MockStorage>,
    CancellationToken,
    broadcast::Receiver<ServerEvent>,
) {
    let storage = Arc::new(MockStorage::new());
    let provider = Arc::new(MockProvider::new(vec![]));
    let (broadcast_tx, broadcast_rx) = broadcast::channel(16);
    let shutdown_signal = CancellationToken::new();
    let mut state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        provider as Arc<dyn swage_provider::LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    state.broadcast = broadcast_tx;
    state.shutdown_signal = shutdown_signal.clone();
    (build_router(state), storage, shutdown_signal, broadcast_rx)
}

#[tokio::test]
async fn shutdown_from_localhost_returns_200() {
    let (router, _, _, _) = make_shutdown_router();

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/shutdown")
                .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 8080))))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["status"].as_str().unwrap(), "shutting_down");
    assert!(body["message"].is_string());
}

#[tokio::test]
async fn shutdown_from_non_localhost_returns_403() {
    let (router, _, signal, mut events) = make_shutdown_router();

    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/shutdown")
                .header("X-Forwarded-For", "127.0.0.1")
                .header("Forwarded", "for=127.0.0.1")
                // TEST-NET-3 is reserved for documentation, not a host interface.
                .extension(ConnectInfo(SocketAddr::from(([203, 0, 113, 42], 54321))))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body = body_json(resp).await;
    assert_eq!(body["code"].as_str().unwrap(), "forbidden");
    assert!(!signal.is_cancelled(), "refused shutdown must not cancel");
    assert!(
        matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ),
        "refused shutdown must not broadcast"
    );
}

#[test]
fn shutdown_peer_check_accepts_mapped_interface_address() {
    let local = "10.20.30.40".parse::<IpAddr>().unwrap();
    let peer = "::ffff:10.20.30.40".parse::<IpAddr>().unwrap();
    assert!(shutdown_peer_is_local(peer, || Ok(vec![local])));
}

#[test]
fn shutdown_peer_check_denies_failed_interface_read() {
    let read_failure = || Err(std::io::Error::other("interface enumeration failed"));
    assert!(
        !shutdown_peer_is_local("10.20.30.40".parse().unwrap(), read_failure),
        "interface enumeration failure must deny non-loopback peers"
    );
    assert!(
        shutdown_peer_is_local("::1".parse().unwrap(), read_failure),
        "loopback does not depend on interface enumeration"
    );
}

#[tokio::test]
async fn shutdown_from_ipv4_mapped_loopback_returns_200() {
    let (router, _, signal, mut events) = make_shutdown_router();
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/shutdown")
                .extension(ConnectInfo(
                    "[::ffff:127.0.0.1]:8080".parse::<SocketAddr>().unwrap(),
                ))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "mapped loopback is local");
    assert!(signal.is_cancelled());
    assert!(matches!(
        events.try_recv(),
        Ok(ServerEvent::Shutdown { .. })
    ));
}

#[tokio::test]
async fn shutdown_cancels_the_shutdown_signal() {
    let (router, _, shutdown_signal, _) = make_shutdown_router();

    assert!(
        !shutdown_signal.is_cancelled(),
        "signal should not be cancelled before the request"
    );

    router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/shutdown")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert!(
        shutdown_signal.is_cancelled(),
        "signal should be cancelled after the shutdown request"
    );
}

#[tokio::test]
async fn shutdown_broadcasts_shutdown_event() {
    let (router, _, _, mut broadcast_rx) = make_shutdown_router();

    router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/shutdown")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Handler should have sent exactly one Shutdown event to the channel.
    let event = broadcast_rx
        .try_recv()
        .expect("broadcast channel should have received a Shutdown event");
    assert!(
        matches!(event, ServerEvent::Shutdown { .. }),
        "expected a Shutdown event, got: {event:?}"
    );
}
