//! What last stopped Swage using each provider.
//!
//! The Providers page shows a provider it has not opened by what the
//! gateway knows of it, so the gateway keeps what its latest requests met: a
//! read of the provider's model listing and every completion made through
//! its adapters. It is held in memory, for the address and key a request was
//! sent with. A listing is read again as the gateway starts, so a restart
//! asks afresh.
//!
//! Some endpoints give a listing to anyone, so one that is read clears a
//! refused key only where a listing found it so. A completion that is
//! answered clears everything.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use swage_config::{ProviderEndpointConfig, model_listing::ListingEndpoint};
use swage_core::ProviderError;
use swage_protocol::client::error::ErrorCode;
use swage_protocol::client::settings::ProviderProblem;
use swage_protocol::client::websocket::ServerEvent;
use tokio::sync::broadcast;

use crate::error::ApiError;

#[derive(Default)]
pub(crate) struct ProviderStandings {
    held: Mutex<HashMap<String, Held>>,
    /// Told when what is shown of a provider changes. The first adapters are
    /// built before the gateway has it.
    broadcast: OnceLock<broadcast::Sender<ServerEvent>>,
}

#[derive(Default)]
struct Held {
    /// How many times the key has been replaced. A request sent with an
    /// earlier one says nothing of the key now stored.
    key: u64,
    problem: Option<(ProviderProblem, FoundBy)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FoundBy {
    Listing,
    Completion,
}

/// One provider's address and key, as a request about to be sent has them.
#[derive(Clone)]
pub(crate) struct ProviderStanding {
    standings: Arc<ProviderStandings>,
    endpoint: String,
    key: u64,
}

fn named(provider_id: &str, endpoint: &ProviderEndpointConfig) -> String {
    serde_json::to_string(&(provider_id, ListingEndpoint::of(endpoint)))
        .expect("a provider's endpoint serialises as JSON")
}

impl ProviderStandings {
    pub(crate) fn announce_on(&self, broadcast: broadcast::Sender<ServerEvent>) {
        let _ = self.broadcast.set(broadcast);
    }

    pub(crate) fn of(
        self: &Arc<Self>,
        provider_id: &str,
        endpoint: &ProviderEndpointConfig,
    ) -> ProviderStanding {
        let endpoint = named(provider_id, endpoint);
        let key = self.change(&endpoint, |held| held.key);
        ProviderStanding {
            standings: Arc::clone(self),
            endpoint,
            key,
        }
    }

    pub(crate) fn problem(
        &self,
        provider_id: &str,
        endpoint: &ProviderEndpointConfig,
    ) -> Option<ProviderProblem> {
        self.change(&named(provider_id, endpoint), |held| {
            held.problem.map(|(problem, _)| problem)
        })
    }

    /// The provider's stored key was replaced, revoked or restored under the
    /// same name: nothing met with the one before says anything of it.
    pub(crate) fn key_changed(&self, provider_id: &str, endpoint: &ProviderEndpointConfig) {
        self.change(&named(provider_id, endpoint), |held| {
            held.key += 1;
            held.problem = None;
        });
    }

    fn change<T>(&self, endpoint: &str, change: impl FnOnce(&mut Held) -> T) -> T {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        change(held.entry(endpoint.to_owned()).or_default())
    }
}

impl ProviderStanding {
    pub(crate) fn listing_read<T>(&self, listing: &Result<T, ApiError>) {
        let error = match listing {
            Ok(_) => {
                return self.clear(|problem, found_by| {
                    problem != ProviderProblem::KeyRefused || found_by == FoundBy::Listing
                });
            }
            Err(error) => error,
        };
        match error.code() {
            ErrorCode::ProviderRefusedKey => {
                self.met(ProviderProblem::KeyRefused, FoundBy::Listing);
            }
            ErrorCode::ProviderKeyUnavailable => {
                self.met(ProviderProblem::KeyUnavailable, FoundBy::Listing);
            }
            // Swage would not send the request, or could not deliver it.
            ErrorCode::ValidationError | ErrorCode::ProviderUnreachable => {
                self.met(ProviderProblem::NotReached, FoundBy::Listing);
            }
            // An endpoint need not give a listing to serve a model.
            _ => self.clear(|problem, _| problem == ProviderProblem::NotReached),
        }
    }

    pub(crate) fn answered(&self) {
        self.clear(|_, _| true);
    }

    pub(crate) fn failed(&self, error: &ProviderError) {
        let problem = match error {
            ProviderError::Auth { .. } => ProviderProblem::KeyRefused,
            ProviderError::KeyUnavailable { .. } => ProviderProblem::KeyUnavailable,
            ProviderError::NotConnected(_) => ProviderProblem::NotReached,
            _ => return,
        };
        self.met(problem, FoundBy::Completion);
    }

    fn met(&self, problem: ProviderProblem, found_by: FoundBy) {
        self.change(|held| {
            // The listing meeting the same trouble leaves it for a
            // completion to clear.
            if held.problem != Some((problem, FoundBy::Completion)) {
                held.problem = Some((problem, found_by));
            }
        });
    }

    fn clear(&self, clears: impl FnOnce(ProviderProblem, FoundBy) -> bool) {
        self.change(|held| {
            if held
                .problem
                .is_some_and(|(problem, found_by)| clears(problem, found_by))
            {
                held.problem = None;
            }
        });
    }

    fn change(&self, change: impl FnOnce(&mut Held)) {
        let changed = self.standings.change(&self.endpoint, |held| {
            if held.key != self.key {
                return false;
            }
            let before = held.problem.map(|(problem, _)| problem);
            change(held);
            held.problem.map(|(problem, _)| problem) != before
        });
        if changed && let Some(broadcast) = self.standings.broadcast.get() {
            let _ = broadcast.send(ServerEvent::SettingsChanged);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU16, Ordering};

    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use serde_json::json;
    use swage_protocol::client::settings::ProviderProblem;
    use swage_protocol::client::websocket::ServerEvent;
    use swage_storage::{SqliteStorage, Storage, TopicStore};

    use crate::state::AppState;
    use crate::test_support::ProcessEnvGuard;

    /// An OpenAI-compatible server answering its listing and its completions
    /// with the statuses last set.
    struct Server {
        base_url: String,
        listing: Arc<AtomicU16>,
        completion: Arc<AtomicU16>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Server {
        async fn start() -> Self {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
            let listing = Arc::new(AtomicU16::new(200));
            let completion = Arc::new(AtomicU16::new(200));
            let answers = |status: &Arc<AtomicU16>, body: serde_json::Value| {
                let status = Arc::clone(status);
                move || {
                    let status = StatusCode::from_u16(status.load(Ordering::SeqCst)).unwrap();
                    let body = body.clone();
                    async move { (status, axum::Json(body)).into_response() }
                }
            };
            let app = axum::Router::new()
                .route(
                    "/v1/models",
                    axum::routing::get(answers(&listing, json!({"data": [{"id": "model"}]}))),
                )
                .route(
                    "/v1/chat/completions",
                    axum::routing::post(answers(
                        &completion,
                        json!({"model": "model", "choices": [{
                            "message": {"role": "assistant", "content": "Hello."},
                            "finish_reason": "stop",
                        }]}),
                    )),
                );
            let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self {
                base_url,
                listing,
                completion,
                task,
            }
        }
    }

    struct Gateway {
        state: AppState,
        /// What stored keys are encrypted with.
        _key: ProcessEnvGuard,
    }

    impl Gateway {
        /// A gateway whose one provider is `provider`.
        async fn with(provider: serde_json::Value) -> Self {
            let key = crate::secret::tests::with_secret_env().await;
            let storage = Arc::new(SqliteStorage::in_memory().unwrap());
            let state = AppState::for_test(
                Arc::clone(&storage) as Arc<dyn Storage>,
                storage as Arc<dyn TopicStore>,
                Arc::new(crate::test_support::MockProvider::new(vec![])),
                swage_config::ResolvedConfig::default(),
                crate::tool::ToolDispatcher::allow_all(vec![]),
                None,
            );
            let gateway = Self { state, _key: key };
            gateway.save(provider).await;
            gateway
        }

        async fn save(&self, provider: serde_json::Value) {
            let document = serde_json::from_value(json!({
                "default_provider": "local",
                "providers": {"local": provider},
                "default_model": "local:model",
                "models": {
                    "local:model": {"provider_id": "local", "model_id": "model", "aliases": []}
                },
                "generation_presets": {},
            }))
            .unwrap();
            crate::settings::save_settings(&self.state, document)
                .await
                .unwrap();
        }

        /// Read every listing, as the gateway does when it starts and hourly.
        async fn read_listings(&self) {
            crate::settings::listing_refresh::refresh_every_listing(
                &self.state,
                &crate::provider_keys::ProviderKeys::new(&self.state.secret_manager),
                &tokio_util::sync::CancellationToken::new(),
            )
            .await;
        }

        async fn ask(&self) -> Result<(), swage_core::ProviderError> {
            ask(&*self.state.active_provider()).await
        }

        /// What the Providers page is told of the provider.
        async fn problem(&self) -> Option<ProviderProblem> {
            crate::settings::load_settings(&self.state)
                .await
                .unwrap()
                .provider_problems
                .get("local")
                .copied()
        }
    }

    async fn ask(
        provider: &dyn swage_provider::LlmProvider,
    ) -> Result<(), swage_core::ProviderError> {
        provider
            .complete(swage_core::CompletionRequest {
                effort: None,
                messages: vec![swage_core::ChatMessage::new(swage_core::Role::User, "hi")],
                model: Some("model".into()),
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .await
            .map(|_| ())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_the_listing_refuses_is_told_until_the_listing_takes_it() {
        let server = Server::start().await;
        let gateway = Gateway::with(json!({
            "protocol": "openai", "base_url": server.base_url, "api_key": "revoked",
        }))
        .await;
        assert_eq!(gateway.problem().await, None);

        server.listing.store(401, Ordering::SeqCst);
        let mut events = gateway.state.broadcast.subscribe();
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
        assert!(
            matches!(events.try_recv(), Ok(ServerEvent::SettingsChanged)),
            "an open page is told to read its settings again"
        );

        server.listing.store(200, Ordering::SeqCst);
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, None);
        server.task.abort();
    }

    /// Many servers list their models to anyone, so a listing that is read
    /// must not call the key good again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_refused_for_a_message_is_told_until_one_is_answered_or_it_is_replaced() {
        let server = Server::start().await;
        let provider = |key: &str| json!({"protocol": "openai", "api": "chat_completions", "base_url": server.base_url, "api_key": key});
        let gateway = Gateway::with(provider("revoked")).await;
        server.completion.store(401, Ordering::SeqCst);
        let refusal = gateway.ask().await.unwrap_err();
        assert!(refusal.is_key_failure(), "{refusal}");
        assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));

        server.completion.store(200, Ordering::SeqCst);
        gateway.ask().await.unwrap();
        assert_eq!(gateway.problem().await, None);

        server.completion.store(401, Ordering::SeqCst);
        gateway.ask().await.unwrap_err();
        assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
        let refused_with_the_old_key = gateway.state.active_provider();
        let mut replaced = provider("fresh");
        replaced["api_key_secret_ref"] =
            json!(gateway.state.active_config().providers.entries["local"].api_key_secret_ref);
        gateway.save(replaced).await;
        assert_eq!(gateway.problem().await, None);

        // A request sent with the key before says nothing of this one.
        ask(&*refused_with_the_old_key).await.unwrap_err();
        assert_eq!(gateway.problem().await, None);
        // The new key is judged by what it meets.
        gateway.ask().await.unwrap_err();
        assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
        server.task.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_whose_environment_variable_is_missing_is_told() {
        let gateway = Gateway::with(json!({
            "protocol": "openai", "base_url": "http://127.0.0.1:9/v1",
            "api_key_env": "SWAGE_PROVIDER_STANDING_MISSING_KEY",
        }))
        .await;
        gateway.read_listings().await;
        assert_eq!(
            gateway.problem().await,
            Some(ProviderProblem::KeyUnavailable)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_that_is_not_there_or_may_not_be_sent_the_key_is_told() {
        let server = Server::start().await;
        let gateway = Gateway::with(json!({
            "protocol": "openai", "base_url": server.base_url,
        }))
        .await;
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, None);
        server.task.abort();
        let _ = server.task.await;
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, Some(ProviderProblem::NotReached));

        // An address Swage will not send the key to in the clear.
        gateway
            .save(json!({
                "protocol": "openai", "base_url": "http://192.0.2.1/v1",
                "api_key": "a-key", "plaintext_credentials": "refuse",
            }))
            .await;
        assert_eq!(
            gateway.problem().await,
            None,
            "what the earlier address met says nothing of this one"
        );
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, Some(ProviderProblem::NotReached));
    }
}
