//! What two or more handler modules' tests share: a router over mock
//! storage, a gateway served on a local port, and the readers of what either
//! answers. A fixture only one module's tests use lives in that module's
//! `tests.rs`.

use std::sync::Arc;

use axum::{Router, body::to_bytes};
use uuid::Uuid;

use swage_provider::LlmProvider;
use swage_storage::store::{Storage, TopicStore};

use crate::{
    server::build_router,
    state::AppState,
    test_support::{MockProvider, MockStorage, sandboxed_turn_config},
};

/// Build an axum `Router` backed by an empty `MockStorage`.
///
/// Returns the router and the storage handle so tests can inspect state.
pub(super) fn make_router() -> (Router, Arc<MockStorage>) {
    let storage = Arc::new(MockStorage::new());
    let provider = Arc::new(MockProvider::new(vec![]));
    make_router_with_provider(provider as Arc<dyn LlmProvider>, storage)
}

pub(super) fn make_router_with_provider(
    provider: Arc<dyn LlmProvider>,
    storage: Arc<MockStorage>,
) -> (Router, Arc<MockStorage>) {
    make_router_with_provider_and_config(provider, storage, sandboxed_turn_config())
}

pub(super) fn make_router_with_provider_and_config(
    provider: Arc<dyn LlmProvider>,
    storage: Arc<MockStorage>,
    config: swage_config::ResolvedConfig,
) -> (Router, Arc<MockStorage>) {
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        provider,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    (build_router(state), storage)
}

pub(super) async fn spawn_live_server(
    provider: Arc<dyn LlmProvider>,
    storage: Arc<MockStorage>,
) -> (String, tokio::task::JoinHandle<()>, Arc<MockStorage>) {
    let (router, storage) = make_router_with_provider(provider, storage);
    serve_test_router(router, storage).await
}

pub(super) async fn serve_test_router(
    router: Router,
    storage: Arc<MockStorage>,
) -> (String, tokio::task::JoinHandle<()>, Arc<MockStorage>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test listener");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("serve test router");
    });
    (format!("http://{address}"), server, storage)
}

pub(super) async fn body_json(resp: axum::response::Response) -> serde_json::Value {
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

pub(super) async fn wait_for_terminal_message_status(
    client: &swage_client::http::GatewayClient,
    message_id: Uuid,
) -> swage_client::http::MessageResponse {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        let current = client
            .get_message_status(message_id)
            .await
            .expect("query message status");
        if matches!(current.status.as_str(), "delivered" | "failed") {
            return current;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("delegate message should leave pending before the deadline");
}
