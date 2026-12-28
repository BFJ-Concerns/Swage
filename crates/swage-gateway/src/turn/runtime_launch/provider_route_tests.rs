use swage_storage::fixtures::new_session;
use swage_storage::model::NewThread;
use swage_storage::store::{
    AuditStore, ContextSnapshotStore, SessionStore, ThreadStore, TopicStore,
};
use tokio::sync::Mutex;

use super::*;
use swage_storage::TurnState;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    MockStorage, make_storage_with_session, spawn_rejecting_capture_endpoint,
};
use crate::turn::{TurnInput, process_turn};

#[tokio::test]
async fn selected_responses_entry_sharing_an_upstream_id_is_served_by_its_own_provider() {
    let (chat_url, chat_bodies) = spawn_rejecting_capture_endpoint("/v1/chat/completions").await;
    let (responses_url, responses_bodies) = spawn_rejecting_capture_endpoint("/v1/responses").await;
    let (storage, session_id) = make_storage_with_session().await;
    storage
        .set_session_selected_model(session_id, Some("sol-responses".into()))
        .await
        .expect("select session model");

    let mut config = swage_config::ResolvedConfig::default();
    for (provider_id, protocol, base_url) in [
        ("proxy-openai", swage_config::Protocol::OpenAi, &chat_url),
        (
            "proxy-responses",
            swage_config::Protocol::OpenAiResponses,
            &responses_url,
        ),
    ] {
        config.providers.entries.insert(
            provider_id.into(),
            swage_config::ProviderEndpointConfig {
                adapter: None,
                display_name: None,
                worker_staleness_threshold_ms: None,
                protocol,
                api_key_secret_ref: None,
                api_key_env: None,
                base_url: Some(base_url.clone()),
                command: None,
                state_dir: None,
                program_setup: false,
                plaintext_credentials: Default::default(),
                api: None,
            },
        );
    }
    config.providers.default = "proxy-openai".into();
    // Both entries name the same upstream model; the runtime order puts
    // `sol` first, so routing by upstream id alone reaches the chat endpoint.
    for (entry, provider_id) in [
        ("sol", "proxy-openai"),
        ("sol-responses", "proxy-responses"),
    ] {
        config.models.entries.insert(
            entry.into(),
            swage_config::ModelEndpointConfig {
                provider_id: provider_id.into(),
                model_id: "gpt-6.1-sol".into(),
                ..Default::default()
            },
        );
    }
    config.models.default = "sol".into();

    let secret_manager = crate::secret::SecretManager::new(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
    );
    let runtime_provider = crate::startup::create_provider(
        &config,
        &crate::provider_keys::ProviderKeys::new(&secret_manager),
        &(std::sync::Arc::clone(&storage) as std::sync::Arc<dyn swage_storage::store::Storage>),
    )
    .await;
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        runtime_provider,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("Hi"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("provider failure is surfaced as an event");

    assert!(
        chat_bodies.lock().unwrap().is_empty(),
        "the chat completions endpoint of another entry must not be called: {:?}",
        chat_bodies.lock().unwrap()
    );
    let responses_bodies = responses_bodies.lock().unwrap().clone();
    assert!(
        !responses_bodies.is_empty(),
        "the selected entry's own endpoint receives the turn"
    );
    for body in &responses_bodies {
        assert!(
            body["input"].is_array() && body.get("messages").is_none(),
            "a Responses request carries input items: {body}"
        );
    }

    let thread = state.storage.list_by_session(session_id).await.unwrap()[0].clone();
    let turn = state.storage.list_turns_by_thread(thread.id).await.unwrap()[0].clone();
    let snapshot: serde_json::Value = serde_json::from_str(
        &state
            .storage
            .get_snapshot(turn.id)
            .await
            .unwrap()
            .expect("turn snapshot"),
    )
    .unwrap();
    assert_eq!(
        snapshot["provider_visible"]["requests"][0]["request"]["protocol"], "responses",
        "the turn record names the protocol sent: {}",
        snapshot["provider_visible"]
    );

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    let error = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::TurnFailed { message, .. } => Some(message.as_str()),
            _ => None,
        })
        .expect("the failed turn shows an error");
    assert!(
        error.contains(&format!("provider 'proxy-responses' at {responses_url}")),
        "the error names the configured provider and endpoint: {error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boundary_hooks_and_turn_steps_route_named_and_implicit_completions() {
    use swage_protocol::client::turn_graph::{
        HookAttachment, HookMode, HookPoint, RevisionActivation, StepFiller, StepPosition,
        TurnGraph, TurnSlot, TurnStep,
    };
    let (default_url, default_requests) =
        spawn_rejecting_capture_endpoint("/v1/chat/completions").await;
    let (scoped_url, scoped_requests) =
        spawn_rejecting_capture_endpoint("/v1/chat/completions").await;
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let session_id = session.id;
    ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id,
            agent_id: session.agent_id,
        },
    )
    .await
    .unwrap();
    storage
        .set_session_selected_model(session_id, Some("scoped".into()))
        .await
        .unwrap();
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    config.models.default = "install".into();
    for (key, model, base_url) in [
        ("install", "install-model", default_url),
        ("scoped", "scoped-model", scoped_url),
    ] {
        config.providers.entries.insert(
            key.into(),
            swage_config::ProviderEndpointConfig {
                base_url: Some(base_url),
                ..Default::default()
            },
        );
        config.models.entries.insert(
            key.into(),
            swage_config::ModelEndpointConfig {
                provider_id: key.into(),
                model_id: model.into(),
                ..Default::default()
            },
        );
    }
    let storage_for_provider: Arc<dyn swage_storage::store::Storage> = storage.clone();
    let secrets = crate::secret::SecretManager::new(storage_for_provider.clone());
    let runtime = crate::startup::create_provider(
        &config,
        &crate::provider_keys::ProviderKeys::new(&secrets),
        &storage_for_provider,
    )
    .await;
    let root = tempfile::tempdir().unwrap();
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        runtime,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().join("home"),
    );
    let package = root.path().join("boundary-hooks");
    std::fs::create_dir(&package).unwrap();
    std::fs::write(
        package.join("plugin.toml"),
        r#"
        name = "boundary-hooks"
        version = "1"
        description = "Makes a completion at each boundary."
        script = "plugin.js"
        grants = ["model"]
        [[provides.hooks]]
        point = "turn_start"
        mode = "observe"
        [[provides.hooks]]
        point = "turn_end"
        mode = "observe"
        [[provides.slots]]
        name = "route_probe"
    "#,
    )
    .unwrap();
    std::fs::write(
        package.join("plugin.js"),
        r#"
        const complete = (content, model) =>
            swage.complete({ messages: [{ role: "user", content }], model }).catch(() => {});
        swage.provide.hook("turn_start", async () => {
            await complete("start hook");
            await complete("explicit model", "install");
            return { action: "continue" };
        });
        swage.provide.hook("turn_end", async () => {
            await complete("end hook");
            return { action: "continue" };
        });
        swage.provide.slot("route_probe", async (input) => {
            await complete("step implicit");
            await complete("step explicit", "install");
            return input;
        });
    "#,
    )
    .unwrap();
    state.plugins.install(&package, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("boundary-hooks", None, true, None)
        .await
        .unwrap();
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    let model_step = graph
        .steps
        .iter()
        .position(|step| step.slot == TurnSlot::ModelCall)
        .unwrap();
    graph.steps.insert(
        model_step,
        TurnStep {
            id: "route_probe".into(),
            slot: TurnSlot::ModelCall,
            position: StepPosition::Before,
            filler: StepFiller::Plugin {
                name: "boundary-hooks".into(),
            },
            placed_by: None,
        },
    );
    graph.hooks = [HookPoint::TurnStart, HookPoint::TurnEnd]
        .map(|point| HookAttachment {
            plugin: "boundary-hooks".into(),
            point,
            mode: HookMode::Observe,
            function: None,
            placed_by: None,
        })
        .into();
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(revision.activation, RevisionActivation::Active);

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("conversation request"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();

    let request_markers = |requests: &std::sync::Mutex<Vec<serde_json::Value>>, model| {
        requests
            .lock()
            .unwrap()
            .iter()
            .map(|body| {
                assert_eq!(body["model"], model, "{body}");
                let content = &body["messages"].as_array().unwrap().last().unwrap()["content"];
                content.to_string()
            })
            .collect::<Vec<_>>()
    };
    let default = request_markers(&default_requests, "install-model");
    let scoped = request_markers(&scoped_requests, "scoped-model");
    assert_eq!(default.len(), 2, "installation endpoint: {default:?}");
    assert!(default[0].contains("explicit model"), "{default:?}");
    assert!(default[1].contains("step explicit"), "{default:?}");
    assert_eq!(scoped.len(), 4, "session endpoint: {scoped:?}");
    for (content, expected) in scoped.iter().zip([
        "start hook",
        "step implicit",
        "conversation request",
        "end hook",
    ]) {
        assert!(content.contains(expected), "{scoped:?}");
    }
    let events = storage
        .list_audit_events_by_session(session_id)
        .await
        .unwrap();
    let step_completions: Vec<_> = events
        .iter()
        .filter(|event| {
            event.event_kind == "plugin_completion" && event.metadata["function"] == "route_probe"
        })
        .collect();
    assert_eq!(step_completions.len(), 2);
    for key in ["install", "scoped"] {
        assert!(step_completions.iter().any(|event| {
            event.metadata["model_key"] == key && event.metadata["provider_id"] == key
        }));
    }
}

/// Records both request protocols at the same endpoint and rejects without retry.
async fn spawn_route_capture_endpoint() -> (
    String,
    Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
) {
    use axum::{Json, Router, extract::OriginalUri, http::StatusCode, routing::post};

    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = Arc::clone(&bodies);
    let handler = move |OriginalUri(uri): OriginalUri, Json(body): Json<serde_json::Value>| {
        let captured = Arc::clone(&captured);
        async move {
            captured
                .lock()
                .unwrap()
                .push((uri.path().to_string(), body));
            (StatusCode::NOT_FOUND, "model not found")
        }
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(handler.clone()))
        .route("/v1/responses", post(handler));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}/v1"), bodies)
}

async fn assert_topic_provider_route(override_kind: &str) {
    let root = tempfile::tempdir().unwrap();
    let (runtime_url, runtime_bodies) = spawn_route_capture_endpoint().await;
    let (topic_url, topic_bodies) = spawn_route_capture_endpoint().await;
    let storage = Arc::new(MockStorage::new());
    let topic = TopicStore::create(
        storage.as_ref(),
        swage_storage::model::NewTopic {
            name: "Configured route".into(),
            slug: "configured-route".into(),
        },
    )
    .await
    .unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id: session.id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let global = format!(
        "[providers]\ndefault = \"configured\"\n[providers.entries.configured]\nprotocol = \"openai\"\nbase_url = {runtime_url:?}\n[providers.entries.alternative]\nprotocol = \"openai\"\nbase_url = {runtime_url:?}\n[models]\ndefault = \"startup\"\n[models.entries.startup]\nprovider_id = \"configured\"\nmodel_id = \"startup-wire\"\n[models.entries.alternative]\nprovider_id = \"alternative\"\nmodel_id = \"alternative-wire\"\n"
    );
    std::fs::write(root.path().join("config.toml"), global).unwrap();
    let scope = topic.location();
    let config = swage_config::load_resolved_config_from(root.path(), &scope, "gateway").unwrap();
    let secret_manager = crate::secret::SecretManager::new(storage.clone());
    let runtime_provider = crate::startup::create_provider(
        &config,
        &crate::provider_keys::ProviderKeys::new(&secret_manager),
        &(std::sync::Arc::clone(&storage) as std::sync::Arc<dyn swage_storage::store::Storage>),
    )
    .await;
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        runtime_provider,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    let (overlay, expected_url, expected_path, expected_model, expected_protocol) =
        match override_kind {
            "url" => (
                format!(
                    "[providers.entries.configured]\nprotocol = \"openai\"\nbase_url = {topic_url:?}\n"
                ),
                &topic_url,
                "/v1/chat/completions",
                "startup-wire",
                "chat_completions",
            ),
            "protocol" => (
                format!(
                    "[providers.entries.configured]\nprotocol = \"openai-responses\"\nbase_url = {runtime_url:?}\n"
                ),
                &runtime_url,
                "/v1/responses",
                "startup-wire",
                "responses",
            ),
            "model" => (
                format!(
                    "[providers.entries.topic]\nprotocol = \"openai\"\nbase_url = {topic_url:?}\n[models]\ndefault = \"topic\"\n[models.entries.topic]\nprovider_id = \"topic\"\nmodel_id = \"topic-wire\"\n"
                ),
                &topic_url,
                "/v1/chat/completions",
                "topic-wire",
                "chat_completions",
            ),
            _ => unreachable!(),
        };
    let topic_dir = scope.data_dir(root.path());
    std::fs::create_dir_all(&topic_dir).unwrap();
    std::fs::write(topic_dir.join("config.toml"), overlay).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session.id,
        None,
        TurnInput::from("Hi"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();

    let received = if override_kind == "protocol" {
        &runtime_bodies
    } else {
        &topic_bodies
    };
    let received = received.lock().unwrap().clone();
    let route_matches = !received.is_empty()
        && received.iter().all(|(path, body)| {
            path == expected_path
                && body["model"] == expected_model
                && (override_kind != "protocol"
                    || (body["input"].is_array() && body.get("messages").is_none()))
        })
        && (override_kind == "protocol" || runtime_bodies.lock().unwrap().is_empty());
    let thread = state.storage.list_by_session(session.id).await.unwrap()[0].clone();
    let turn = state.storage.list_turns_by_thread(thread.id).await.unwrap()[0].clone();
    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    let error = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::TurnFailed { message, .. } => Some(message),
            _ => None,
        })
        .expect("failed turn's visible error");
    let provider_id = if override_kind == "model" {
        "topic"
    } else {
        "configured"
    };
    let failure = turn
        .provider_failure
        .as_ref()
        .expect("the failed request's route");
    assert_eq!(failure.provider_id.as_deref(), Some(provider_id));
    assert_eq!(failure.model, expected_model);
    let snapshot: serde_json::Value =
        serde_json::from_str(&state.storage.get_snapshot(turn.id).await.unwrap().unwrap()).unwrap();
    let request_routes: Vec<_> = received
        .iter()
        .map(|(path, body)| (path, &body["model"]))
        .collect();
    let startup_routes: Vec<_> = runtime_bodies
        .lock()
        .unwrap()
        .iter()
        .map(|(path, body)| (path.clone(), body["model"].clone()))
        .collect();
    assert!(
        route_matches
            && turn.state == TurnState::Failed
            && error.contains(&format!("provider '{provider_id}' at {expected_url}"))
            && snapshot["provider_visible"]["requests"][0]["request"]["protocol"]
                == expected_protocol,
        "the topic's configured route must receive and record {expected_model} via {expected_path}, with its failure named: requests={request_routes:?}, startup_requests={startup_routes:?}, turn={:?}, error={error}, recorded_protocol={}",
        turn.state,
        snapshot["provider_visible"]["requests"][0]["request"]["protocol"],
    );
}

#[tokio::test]
async fn topic_provider_route_uses_overridden_url_and_names_it_on_failure() {
    assert_topic_provider_route("url").await;
}

#[tokio::test]
async fn topic_provider_route_uses_overridden_protocol_under_the_same_provider_id() {
    assert_topic_provider_route("protocol").await;
}

#[tokio::test]
async fn topic_provider_route_serves_a_model_absent_from_the_runtime_chain() {
    assert_topic_provider_route("model").await;
}

/// Serves `{route}` on a fresh local port with a successful response of the
/// given content type and body.
async fn spawn_fixed_body_endpoint(
    route: &'static str,
    content_type: &'static str,
    body: &'static str,
) -> String {
    use axum::{Router, http::header, routing::post};

    let app = Router::new().route(
        route,
        post(move || async move { ([(header::CONTENT_TYPE, content_type)], body) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fixed-body endpoint");
    let addr = listener.local_addr().expect("fixed-body endpoint address");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve fixed-body endpoint");
    });
    format!("http://{addr}/v1")
}

/// A failed key read and a failed authorisation travel through the same
/// turn. Only the latter leaves the machine, once. The heading survives
/// the stored conversation and names the same provider as the live one.
#[tokio::test(flavor = "multi_thread")]
async fn provider_key_failure_from_startup_to_the_reopened_conversation() {
    use axum::http::StatusCode;
    use swage_config::{OpenAiApi, Protocol};
    use swage_protocol::client::context::{AssemblyReport, ProviderAttemptOutcome};
    use swage_protocol::client::settings::CompactionThresholdConfig;

    let provider = "office: backup";
    let mut environment = crate::test_support::ProcessEnvGuard::lock().await;
    environment.remove_var("SWAGE_ABSENT_PROVIDER_KEY_TEST");
    environment.set_var("SWAGE_REFUSED_PROVIDER_KEY_TEST", "fixture-key");
    for (protocol, api, missing, status, body) in [
        (
            Protocol::OpenAi,
            None,
            false,
            StatusCode::UNAUTHORIZED,
            "private response body",
        ),
        (
            Protocol::OpenAi,
            None,
            true,
            StatusCode::UNAUTHORIZED,
            "private response body",
        ),
        (
            Protocol::OpenAi,
            Some(OpenAiApi::ChatCompletions),
            false,
            StatusCode::UNAUTHORIZED,
            "private response body",
        ),
        (
            Protocol::OpenRouter,
            None,
            false,
            StatusCode::UNAUTHORIZED,
            "private response body",
        ),
        (
            Protocol::OpenAiResponses,
            None,
            true,
            StatusCode::UNAUTHORIZED,
            "private response body",
        ),
        (
            Protocol::OpenAiResponses,
            None,
            false,
            StatusCode::UNAUTHORIZED,
            "private response body",
        ),
        (
            Protocol::OpenAiResponses,
            None,
            false,
            StatusCode::OK,
            "event: response.failed\ndata: {\"response\":{\"error\":{\"code\":\"invalid_api_key\",\"message\":\"private response body\"}}}\n\n",
        ),
        (
            Protocol::Google,
            None,
            false,
            StatusCode::FORBIDDEN,
            r#"{"error":{"details":[{"reason":"API_KEY_SERVICE_BLOCKED"}],"message":"private response body"}}"#,
        ),
        (
            Protocol::Anthropic,
            None,
            false,
            StatusCode::UNAUTHORIZED,
            "private response body",
        ),
    ] {
        let counting = protocol == Protocol::Anthropic;
        let discovering = protocol == Protocol::OpenAi && api.is_none();
        let (header, expected) = match protocol {
            Protocol::Anthropic => ("x-api-key", "fixture-key"),
            Protocol::Google => ("x-goog-api-key", "fixture-key"),
            _ => ("authorization", "Bearer fixture-key"),
        };
        let (seen, mut paths) = mpsc::unbounded_channel();
        let app = axum::Router::new().fallback(
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap| async move {
                seen.send((
                    uri.path().to_owned(),
                    headers.get(header).is_some_and(|value| value == expected),
                ))
                .unwrap();
                let content = if status.is_success() {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                (status, [(axum::http::header::CONTENT_TYPE, content)], body)
            },
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let session = storage.create_session(new_session(topic.id)).await.unwrap();
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        let mut config = swage_config::ResolvedConfig::default();
        if counting {
            // Force a native count before preparing the messages request.
            config.runtime.context.compaction_threshold =
                Some(CompactionThresholdConfig::Tokens(1));
        }
        config.providers.entries.insert(
            provider.into(),
            swage_config::ProviderEndpointConfig {
                protocol,
                base_url: Some(url.clone()),
                api,
                api_key_env: Some(
                    if missing {
                        "SWAGE_ABSENT_PROVIDER_KEY_TEST"
                    } else {
                        "SWAGE_REFUSED_PROVIDER_KEY_TEST"
                    }
                    .to_owned(),
                ),
                ..Default::default()
            },
        );
        config.providers.default = provider.into();
        config.models.entries.insert(
            "selected".into(),
            swage_config::ModelEndpointConfig {
                provider_id: provider.into(),
                model_id: "test-model".into(),
                ..Default::default()
            },
        );
        config.models.default = "selected".into();
        // Start with the adapters built before plugins load. With no
        // plugin provider the default route keeps these for the whole turn.
        let scratch = tempfile::tempdir().unwrap();
        let root =
            crate::data_root_hold::DataRootHold::acquire(&scratch.path().join("data")).unwrap();
        let (_, placement) = crate::startup::hold_provider_call_placement(&root).unwrap();
        let secrets = crate::secret::SecretManager::new(storage.clone());
        let trace = swage_agent::fixtures::TraceRecorder::default();
        let state = trace
            .capture(crate::startup::gateway_state(
                storage.clone(),
                &crate::provider_keys::ProviderKeys::new(&secrets),
                None,
                config,
                crate::tool::ToolDispatcher::allow_all(vec![]),
                root.path().to_owned(),
                placement,
            ))
            .await;
        if missing {
            assert!(
                trace.messages().iter().any(|event| event
                    .message()
                    .is_some_and(|words| words.contains("SWAGE_ABSENT_PROVIDER_KEY_TEST")
                        && words.contains("No request was sent")
                        && !words.contains("refused")))
            );
        }
        state.model_checks.start();
        let (tx, mut rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session.id,
            None,
            TurnInput::from("Hi"),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .unwrap();
        state.model_checks.drained().await;
        let turn = state
            .storage
            .list_turns_by_thread(thread.id)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(turn.state, TurnState::Failed);
        let paths: Vec<_> = std::iter::from_fn(|| paths.try_recv().ok())
            .map(|(path, sent_key)| {
                assert!(sent_key, "expected the configured key on {path}");
                path
            })
            .collect();
        assert_eq!(paths.len(), usize::from(!missing), "{paths:?}");
        if counting {
            assert_eq!(paths, ["/v1/messages/count_tokens"]);
        } else if discovering {
            if !missing {
                assert_eq!(paths, ["/chat/completions"]);
            }
        } else {
            let report: AssemblyReport =
                serde_json::from_str(&storage.get_snapshot(turn.id).await.unwrap().unwrap())
                    .unwrap();
            assert_eq!(report.provider_attempts.len(), 1);
            assert_eq!(
                report.provider_attempts[0].outcome,
                if missing {
                    ProviderAttemptOutcome::NotSent
                } else {
                    ProviderAttemptOutcome::Failed
                }
            );
        }
        server.abort();
        let live = std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|event| match event {
                ServerEvent::TurnFailed {
                    provider_failure, ..
                } => provider_failure,
                _ => None,
            })
            .expect("the live failure carries the cause");
        assert_eq!(live.provider_id.as_deref(), Some(provider));
        assert_eq!(live.model, "test-model");
        assert_eq!(
            live.cause.contains("SWAGE_ABSENT_PROVIDER_KEY_TEST"),
            missing
        );
        assert_eq!(live.cause.contains("refused the key"), !missing);
        assert!(!live.cause.contains("private response body"));
        let record = crate::service::ConversationService::new(storage.clone(), storage)
            .get_conversation(session.id)
            .await
            .unwrap();
        let last = record.messages.last().unwrap();
        assert_eq!(last.provider_failure.as_ref(), Some(&live));
        assert_eq!(last.failure_message, turn.failure_message);
    }
}

/// Runs one turn against a single configured provider and returns the
/// settled turn state with the error events the conversation showed.
async fn turn_against_single_provider(
    protocol: swage_config::Protocol,
    base_url: &str,
) -> (
    TurnState,
    Vec<String>,
    swage_protocol::client::context::AssemblyReport,
) {
    let (storage, session_id) = make_storage_with_session().await;
    let mut config = swage_config::ResolvedConfig::default();
    config.providers.entries.insert(
        "configured-endpoint".into(),
        swage_config::ProviderEndpointConfig {
            adapter: None,
            display_name: None,
            worker_staleness_threshold_ms: None,
            protocol,
            api_key_secret_ref: None,
            api_key_env: None,
            base_url: Some(base_url.to_string()),
            command: None,
            state_dir: None,
            program_setup: false,
            plaintext_credentials: Default::default(),
            api: None,
        },
    );
    config.providers.default = "configured-endpoint".into();
    config.models.entries.insert(
        "selected".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "configured-endpoint".into(),
            model_id: "gpt-6-luna".into(),
            ..Default::default()
        },
    );
    config.models.default = "selected".into();
    let secret_manager = crate::secret::SecretManager::new(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
    );
    let runtime_provider = crate::startup::create_provider(
        &config,
        &crate::provider_keys::ProviderKeys::new(&secret_manager),
        &(std::sync::Arc::clone(&storage) as std::sync::Arc<dyn swage_storage::store::Storage>),
    )
    .await;
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        runtime_provider,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("Hi"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("provider failure is surfaced as an event");

    let thread = state.storage.list_by_session(session_id).await.unwrap()[0].clone();
    let turn = state.storage.list_turns_by_thread(thread.id).await.unwrap()[0].clone();
    let errors = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            ServerEvent::Error { message, .. } | ServerEvent::TurnFailed { message, .. } => {
                Some(message)
            }
            _ => None,
        })
        .collect();
    let snapshot = storage.get_snapshot(turn.id).await.unwrap().unwrap();
    (turn.state, errors, serde_json::from_str(&snapshot).unwrap())
}

#[tokio::test]
async fn a_redirected_call_reports_the_failed_connection_as_a_sent_attempt() {
    use swage_protocol::client::context::ProviderAttemptOutcome;

    let (origin, next) = crate::test_support::spawn_redirect_to_closed_port().await;
    let base = format!("{origin}/v1");
    let (state, errors, report) =
        turn_against_single_provider(swage_config::Protocol::OpenAiResponses, &base).await;

    assert_eq!(state, TurnState::Failed);
    assert!(!report.provider_attempts.is_empty());
    for attempt in report.provider_attempts {
        assert_eq!(attempt.outcome, ProviderAttemptOutcome::Failed);
        let words = attempt.error.unwrap();
        assert!(
            words.contains("received the request") && words.contains(&next),
            "{words}"
        );
    }
    let [message] = errors.as_slice() else {
        panic!("{errors:?}")
    };
    assert!(
        message.contains(&base) && message.contains(&next),
        "{message}"
    );
    assert!(message.contains("nothing is listening"), "{message}");
    assert!(!message.contains("private") && !message.contains("hidden"));
}

#[tokio::test]
async fn a_responses_failure_before_output_keeps_the_attempts_usage() {
    use swage_protocol::client::context::ProviderAttemptOutcome;

    let url = spawn_fixed_body_endpoint(
        "/v1/responses",
        "text/event-stream",
        concat!(
            "event: response.failed\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",",
            "\"error\":{\"code\":\"server_error\",\"message\":\"generation failed\"},",
            "\"usage\":{\"input_tokens\":21,\"output_tokens\":0}}}\n\n"
        ),
    )
    .await;
    let (state, errors, report) =
        turn_against_single_provider(swage_config::Protocol::OpenAiResponses, &url).await;
    assert_eq!(state, TurnState::Failed, "{errors:?}");
    let attempts = &report.provider_attempts;
    let attempt = attempts
        .iter()
        .find(|attempt| attempt.outcome == ProviderAttemptOutcome::Failed)
        .unwrap_or_else(|| panic!("failed attempt missing from {attempts:?}: {errors:?}"));
    assert_eq!(attempt.usage, Some(swage_core::TokenUsage::new(21, 0)));
    assert!(
        attempt
            .error
            .as_ref()
            .unwrap()
            .contains("generation failed")
    );
}

#[tokio::test]
async fn html_from_a_chat_completions_endpoint_fails_the_turn_naming_provider_and_endpoint() {
    let base_url = spawn_fixed_body_endpoint(
        "/v1/chat/completions",
        "text/html",
        "<!doctype html><html><body>Sign in</body></html>",
    )
    .await;

    let (state, errors, _) =
        turn_against_single_provider(swage_config::Protocol::OpenAi, &base_url).await;

    assert_eq!(state, TurnState::Failed, "errors: {errors:?}");
    let route = format!("provider 'configured-endpoint' at {base_url}");
    assert!(
        errors.iter().any(|error| error.contains(&route)),
        "the failure names provider and endpoint: {errors:?}"
    );
    // The endpoint answered on its served route without model output; a 404
    // from a wrong path would fail with an HTTP error instead.
    assert!(
        errors
            .iter()
            .any(|error| error.contains("returned no") && error.contains("model output")),
        "the failure is the no-model-output anomaly: {errors:?}"
    );
}

#[tokio::test]
async fn chat_completions_stream_at_a_responses_endpoint_fails_the_turn_naming_provider_and_endpoint()
 {
    let base_url = spawn_fixed_body_endpoint(
        "/v1/responses",
        "text/event-stream",
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    )
    .await;

    let (state, errors, _) =
        turn_against_single_provider(swage_config::Protocol::OpenAiResponses, &base_url).await;

    assert_eq!(state, TurnState::Failed, "errors: {errors:?}");
    let route = format!("provider 'configured-endpoint' at {base_url}");
    assert!(
        errors.iter().any(|error| error.contains(&route)),
        "the failure names provider and endpoint: {errors:?}"
    );
    // The endpoint answered on its served route without model output; a 404
    // from a wrong path would fail with an HTTP error instead.
    assert!(
        errors
            .iter()
            .any(|error| error.contains("returned no") && error.contains("model output")),
        "the failure is the no-model-output anomaly: {errors:?}"
    );
}
