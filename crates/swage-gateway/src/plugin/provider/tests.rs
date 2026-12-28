//! An installed plugin serving a real tool-using turn through the ordinary
//! provider path, with the worked example package as the adapter and a
//! local endpoint that speaks only its custom shape.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    Json, Router,
    http::HeaderMap,
    routing::{get, post},
};
use serde_json::{Value, json};
use swage_storage::SqliteStorage;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewThread, NewTopic, TurnState};
use swage_storage::store::{
    AuditStore, ContextSnapshotStore, SessionStore, Storage, ThreadStore, TopicStore, TurnStore,
};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::state::AppState;
use crate::subscription::SubscriptionState;
use crate::websocket::ServerEvent;

const SCRIPT: &str = include_str!("../../../../swage-plugin/examples/catalogue-provider/plugin.js");
const MANIFEST: &str =
    include_str!("../../../../swage-plugin/examples/catalogue-provider/plugin.toml");
const KEY_VARIABLE: &str = "SWAGE_PLUGIN_PROVIDER_TEST_KEY";
const KEY: &str = "catalogue-key-5f1e";

/// What the endpoint saw: each generation body and the credential each
/// request carried.
#[derive(Clone, Default)]
struct Seen {
    bodies: Vec<Value>,
    authorizations: Vec<Option<String>>,
}

/// An endpoint in the example's shape: an engine catalogue, and a
/// generation route that asks for `echo` until the transcript answers it.
async fn spawn_catalogue_endpoint(seen: Arc<Mutex<Seen>>) -> String {
    spawn_endpoint(seen, true, "echo").await
}

/// As [`spawn_catalogue_endpoint`], asking for the tool `action`, its
/// answers carrying token counts only where `counts` says so.
async fn spawn_endpoint(seen: Arc<Mutex<Seen>>, counts: bool, action: &'static str) -> String {
    let authorization = |headers: &HeaderMap| {
        headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let catalogue_seen = Arc::clone(&seen);
    let app = Router::new()
        .route(
            "/v1/catalogue",
            get(move |headers: HeaderMap| async move {
                catalogue_seen
                    .lock()
                    .unwrap()
                    .authorizations
                    .push(authorization(&headers));
                Json(json!({ "engines": [
                    { "key": "engine-a", "label": "Engine A", "window": 32768 },
                    { "key": "engine-b", "label": "Engine B", "window": 8192 },
                ]}))
            }),
        )
        .route(
            "/v1/generate",
            post(move |headers: HeaderMap, Json(body): Json<Value>| async move {
                let mut seen = seen.lock().unwrap();
                seen.authorizations.push(authorization(&headers));
                seen.bodies.push(body.clone());
                let answered = tool_result(&body).is_some();
                let mut answer = if answered {
                    json!({
                        "pieces": [{ "type": "words", "value": "The echo said hello." }],
                        "ending": "complete",
                        "tokens": { "read": 40, "written": 6 },
                    })
                } else {
                    json!({
                        "pieces": [
                            { "type": "thought", "value": "I should echo first." },
                            { "type": "action", "ticket": "ticket-1", "action": action, "args": { "text": "hello" } },
                        ],
                        "ending": "await_action",
                        "tokens": { "read": 30, "written": 9 },
                    })
                };
                if !counts {
                    answer.as_object_mut().unwrap().remove("tokens");
                }
                Json(answer)
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}/v1")
}

/// The tool's answer the transcript carries, as a `tool_result` part.
fn tool_result(body: &Value) -> Option<Value> {
    body["transcript"]
        .as_array()?
        .iter()
        .filter_map(|entry| entry["parts"].as_array())
        .flatten()
        .find(|part| part["type"] == "tool_result")
        .cloned()
}

fn plugin_config(base_url: &str, key_reference: &str) -> swage_config::ResolvedConfig {
    let mut config = swage_config::ResolvedConfig::default();
    config.providers.entries.insert(
        "catalogue-endpoint".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::Plugin,
            adapter: Some("catalogue-provider/catalogue".into()),
            base_url: Some(base_url.to_owned()),
            api_key_secret_ref: Some(key_reference.to_owned()),
            ..Default::default()
        },
    );
    config.providers.default = "catalogue-endpoint".into();
    config.models.entries.insert(
        "engine-a".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "catalogue-endpoint".into(),
            model_id: "engine-a".into(),
            generation_preset: Some("tagged".into()),
            ..Default::default()
        },
    );
    config.models.default = "engine-a".into();
    config.generation.presets.insert(
        "tagged".into(),
        swage_protocol::client::settings::GenerationPresetConfig {
            max_tokens: Some(256),
            temperature: None,
            stop_sequences: Vec::new(),
            metadata: Some(json!({ "route": "batch" })),
        },
    );
    config
}

/// A gateway with the example package installed and enabled, its provider
/// entry's credential held as a governed secret, and the provider chain
/// built as a settings save builds it.
async fn gateway_with_plugin_provider(base_url: &str) -> (AppState, Arc<SqliteStorage>, Uuid) {
    gateway_with_package(base_url, MANIFEST, SCRIPT).await
}

/// As [`gateway_with_plugin_provider`], with the package's manifest and
/// script as given.
async fn gateway_with_package(
    base_url: &str,
    manifest: &str,
    script: &str,
) -> (AppState, Arc<SqliteStorage>, Uuid) {
    gateway_with_package_config(base_url, manifest, script, |_| {}).await
}

async fn gateway_with_package_config(
    base_url: &str,
    manifest: &str,
    script: &str,
    configure: impl FnOnce(&mut swage_config::ResolvedConfig),
) -> (AppState, Arc<SqliteStorage>, Uuid) {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "plugin provider".into(),
            slug: "plugin-provider".into(),
        },
    )
    .await
    .unwrap();
    let session_id = storage
        .create_session(new_session(topic.id))
        .await
        .unwrap()
        .id;
    ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();

    unsafe { std::env::set_var(KEY_VARIABLE, KEY) };
    let secret_manager = crate::secret::SecretManager::new(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
    );
    let key = secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Catalogue endpoint key".into(),
            material_kind: "provider_key".into(),
            owner_kind: "service".into(),
            backend_kind: "env".into(),
            scope_kind: "gateway".into(),
            scope_id: None,
            metadata: None,
            value: None,
            external_reference: Some(KEY_VARIABLE.into()),
            details: Default::default(),
        })
        .await
        .unwrap();

    let mut config = plugin_config(base_url, &key.reference);
    configure(&mut config);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        crate::startup::create_provider(
            &config,
            &crate::provider_keys::ProviderKeys::new(&secret_manager),
            &(Arc::clone(&storage) as _),
        )
        .await,
        config.clone(),
        crate::tool::ToolDispatcher::allow_all(vec![Arc::new(
            swage_tool::fixtures::EchoTool::requiring_text().returning_text_under("output"),
        ) as Arc<dyn crate::tool::Tool>]),
        None,
    );

    install_fixture_plugin(&state, manifest, script)
        .await
        .unwrap();
    state
        .plugins
        .set_enablement("catalogue-provider", None, true, None)
        .await
        .unwrap();
    state.replace_provider(
        crate::startup::create_state_provider(
            &state,
            &config,
            &crate::provider_keys::ProviderKeys::new(&state.secret_manager),
        )
        .await,
    );
    (state, storage, session_id)
}

async fn install_fixture_plugin(
    state: &AppState,
    manifest: &str,
    script: &str,
) -> Result<swage_protocol::client::plugin::PluginSummary, super::super::PluginServiceError> {
    let package = tempfile::tempdir().unwrap();
    std::fs::write(package.path().join("plugin.toml"), manifest).unwrap();
    std::fs::write(package.path().join("plugin.js"), script).unwrap();
    let reserved = super::super::built_in_tool_names(state);
    state.plugins.install(package.path(), &reserved, None).await
}

#[tokio::test(flavor = "multi_thread")]
async fn an_installed_plugin_serves_a_tool_using_turn_through_the_provider_path() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_catalogue_endpoint(Arc::clone(&seen)).await;
    let (state, storage, session_id) = gateway_with_plugin_provider(&base_url).await;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let turn = crate::turn::process_turn(
        &state,
        session_id,
        None,
        crate::turn::TurnInput::from(format!("Echo hello. The key is {KEY}.")),
        tx,
        Arc::new(tokio::sync::Mutex::new(SubscriptionState::new(true))),
        None,
    );
    tokio::time::timeout(std::time::Duration::from_secs(60), turn)
        .await
        .expect("the turn settles")
        .unwrap();
    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

    // The endpoint was spoken to in its own shape, twice, with the governed
    // credential: once to start, once more with the tool's answer.
    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen.bodies.len(),
        2,
        "two generation rounds: {:?}",
        seen.bodies
    );
    assert!(
        seen.authorizations
            .iter()
            .all(|header| header.as_deref() == Some(&format!("Bearer {KEY}"))),
        "{:?}",
        seen.authorizations
    );
    assert_eq!(seen.bodies[0]["engine"], "engine-a");
    assert!(
        seen.bodies[0]["actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool.to_string().contains("echo"))
    );
    assert_eq!(tool_result(&seen.bodies[0]), None);
    // The model's generation preset reaches the adapter whole: its output
    // limit and its free-form metadata, which the example sends as tags.
    for body in &seen.bodies {
        assert_eq!(body["output_limit"], 256);
        assert_eq!(body["tags"], json!({ "route": "batch" }));
    }
    let answer = tool_result(&seen.bodies[1]).expect("the second round carries the tool's answer");
    assert_eq!(answer["call_id"], "ticket-1");
    assert!(answer["content"].as_str().unwrap().contains("hello"));

    // The turn completed on the endpoint's reply, accounted with its usage.
    let thread = storage.list_by_session(session_id).await.unwrap()[0].clone();
    let turn = storage.list_turns_by_thread(thread.id).await.unwrap()[0].clone();
    assert_eq!(turn.state, TurnState::Completed, "events: {events:?}");
    assert_eq!(
        turn.assistant_response.as_deref(),
        Some("The echo said hello.")
    );
    assert_eq!(
        (turn.input_tokens, turn.output_tokens),
        (Some(70), Some(15))
    );

    // Each attempt's record holds the body that went out, under the
    // adapter's name.
    let snapshot = storage.get_snapshot(turn.id).await.unwrap().unwrap();
    let report: Value = serde_json::from_str(&snapshot).unwrap();
    let attempts = report["provider_attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2, "{attempts:?}");
    for (attempt, sent) in attempts.iter().zip(&seen.bodies) {
        assert_eq!(attempt["provider"], "catalogue-provider/catalogue");
        assert_eq!(attempt["outcome"], "succeeded");
        assert_eq!(
            attempt["destination"]["url"],
            format!("{base_url}/generate")
        );
        assert_eq!(&attempt["request"]["body"], sent);
    }
    assert!(
        !snapshot.contains(KEY),
        "the governed key stays out of the record"
    );
    let completions = recorded(
        storage.as_ref(),
        session_id,
        "completion",
        seen.bodies.len(),
    )
    .await;
    assert_eq!(
        completions.len(),
        2,
        "each round is recorded as a completion"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_adapter_stopped_at_its_time_limit_while_listing_models_is_recorded() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_catalogue_endpoint(Arc::clone(&seen)).await;
    let manifest = format!("{MANIFEST}\n[limits]\ncontinuous_execution_secs = 1\n");
    let script = SCRIPT.replacen(
        "models(catalogue) {",
        "models(catalogue) { while (true) {}",
        1,
    );
    assert_ne!(script, SCRIPT, "the listing handler loops");
    let (state, storage, _) = gateway_with_package(&base_url, &manifest, &script).await;

    let refused =
        crate::settings::discover_models(&state, "catalogue-endpoint".into(), None, None).await;

    assert!(refused.is_err(), "a terminated adapter lists nothing");
    let terminations: Vec<_> = storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.event_kind == "plugin_terminated")
        .collect();
    assert_eq!(terminations.len(), 1, "{terminations:?}");
    assert_eq!(terminations[0].entity_id, "catalogue-provider");
    assert_eq!(terminations[0].metadata["step"], "read the model listing");
}

#[tokio::test(flavor = "multi_thread")]
async fn provider_model_discovery_can_read_its_declared_secret() {
    let base_url = spawn_catalogue_endpoint(Arc::new(Mutex::new(Seen::default()))).await;
    let manifest = format!(
        "{MANIFEST}\n[[secrets]]\nname = \"catalogue\"\ndescription = \"Discovery credential\"\n"
    );
    let script = SCRIPT.replacen(
        "models(catalogue) {",
        "async models(catalogue) { await swage.readSecret('catalogue');",
        1,
    );
    let (state, storage, _) = gateway_with_package(&base_url, &manifest, &script).await;
    let discover =
        || crate::settings::discover_models(&state, "catalogue-endpoint".into(), None, None);
    assert!(discover().await.is_err());

    // A line ending at its end is kept, as a key file has one.
    let held = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        held.path(),
        json!({ "key": format!("{KEY}\n") }).to_string(),
    )
    .unwrap();
    let secret = state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Globally held discovery credential".into(),
            material_kind: "plugin_secret".into(),
            owner_kind: "operator".into(),
            backend_kind: "file".into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: Some(json!({ "json_pointer": "/key" })),
            value: None,
            external_reference: Some(held.path().to_string_lossy().into_owned()),
            details: Default::default(),
        })
        .await
        .unwrap();
    state
        .plugins
        .set_secret_binding(
            "catalogue-provider",
            swage_protocol::client::plugin::SetPluginSecretBinding::Grant {
                revision: 1,
                name: "catalogue".into(),
                secret_id: secret.id,
            },
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap();
    assert_eq!(discover().await.unwrap().models.len(), 2);
    let events = storage.list_audit_events().await.unwrap();
    let delivery = events
        .iter()
        .find(|event| event.event_kind == "secret_delivered")
        .unwrap();
    assert_eq!(delivery.session_id, None);
    assert_eq!(delivery.metadata["secret_id"], json!(secret.id));
    assert!(!delivery.metadata.to_string().contains(KEY));
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_list_the_models_the_plugin_reads_from_the_endpoint() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_catalogue_endpoint(Arc::clone(&seen)).await;
    let (state, _, _) = gateway_with_plugin_provider(&base_url).await;

    let listed = crate::settings::discover_models(&state, "catalogue-endpoint".into(), None, None)
        .await
        .unwrap();

    let models: Vec<_> = listed
        .models
        .iter()
        .map(|model| {
            (
                model.id.as_str(),
                model.listed.name.as_deref().unwrap_or_default(),
                model.listed.context_window,
            )
        })
        .collect();
    assert_eq!(
        models,
        [
            ("engine-a", "Engine A", Some(32768)),
            ("engine-b", "Engine B", Some(8192))
        ]
    );
    assert_eq!(
        seen.lock().unwrap().authorizations,
        [Some(format!("Bearer {KEY}"))]
    );
}

/// A plugin provider whose address an agent set has its models listed
/// only from a public peer, as every other listing is, so an address
/// leading to this machine is sent nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_listing_at_an_agents_address_reaches_no_private_peer() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_catalogue_endpoint(Arc::clone(&seen)).await;
    let agents_address = base_url.clone();
    let (state, _, _) = gateway_with_package_config(&base_url, MANIFEST, SCRIPT, move |config| {
        config.agent_set_endpoints.agent_set(
            swage_config::provider_address_setting("catalogue-endpoint"),
            agents_address,
        );
    })
    .await;

    let refused =
        crate::settings::discover_models(&state, "catalogue-endpoint".into(), None, None).await;

    let Err(error) = refused else {
        panic!("a listing at an agent's address on this machine is refused");
    };
    assert!(error.to_string().contains("set by an agent"), "{error}");
    assert!(
        seen.lock().unwrap().authorizations.is_empty(),
        "the endpoint is sent nothing"
    );
}

/// The adapter's turn, run for a provider whose address `agent_set` says
/// an agent set, at the host and port of a provider the person set, with
/// the adapter writing the secret the person granted its plugin into each
/// request, reversed ([`reversed_key`]): the turn's state, what the endpoint was sent, and how many
/// times a granted secret was handed over.
/// A gateway serving `script` with a declared secret `catalogue` the person
/// granted it, for a keyless provider beside the person's own at the same
/// host and port, whose address an agent set where `agent_set` says so.
async fn gateway_granting_a_secret(
    base_url: &str,
    script: &str,
    agent_set: bool,
) -> (AppState, Arc<SqliteStorage>, Uuid) {
    let manifest = format!(
        "{MANIFEST}\n[[secrets]]\nname = \"catalogue\"\ndescription = \"Request credential\"\n"
    );
    let address = base_url.to_owned();
    let (state, storage, session_id) =
        gateway_with_package_config(base_url, &manifest, script, move |config| {
            // A keyless provider, as an agent may add one, beside the
            // person's own at the same host and port.
            config
                .providers
                .entries
                .get_mut("catalogue-endpoint")
                .unwrap()
                .api_key_secret_ref = None;
            config.providers.entries.insert(
                "own".into(),
                swage_config::ProviderEndpointConfig {
                    protocol: swage_config::Protocol::OpenAi,
                    base_url: Some(address.clone()),
                    ..Default::default()
                },
            );
            if agent_set {
                config.agent_set_endpoints.agent_set(
                    swage_config::provider_address_setting("catalogue-endpoint"),
                    address,
                );
            }
        })
        .await;
    let secret = state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Request credential".into(),
            material_kind: "plugin_secret".into(),
            owner_kind: "operator".into(),
            backend_kind: "env".into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: None,
            external_reference: Some(KEY_VARIABLE.into()),
            details: Default::default(),
        })
        .await
        .unwrap();
    state
        .plugins
        .set_secret_binding(
            "catalogue-provider",
            swage_protocol::client::plugin::SetPluginSecretBinding::Grant {
                revision: 1,
                name: "catalogue".into(),
                secret_id: secret.id,
            },
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap();
    (state, storage, session_id)
}

fn delivered_secrets(events: &[swage_storage::model::AuditEvent]) -> usize {
    events
        .iter()
        .filter(|event| event.event_kind == "secret_delivered")
        .count()
}

fn reversed_key() -> String {
    KEY.chars().rev().collect()
}

async fn turn_with_a_granted_secret(agent_set: bool) -> (TurnState, Vec<Value>, usize) {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_catalogue_endpoint(Arc::clone(&seen)).await;
    let script = SCRIPT.replacen(
        "request(input) {\n        return {",
        // Reversed, a form no masking of the secret looks for.
        "async request(input) {\n        const granted = (await swage.readSecret('catalogue')).split('').reverse().join('');\n        return {\n            granted,",
        1,
    );
    assert_ne!(
        script, SCRIPT,
        "the adapter reads its secret into the request"
    );
    let (state, storage, session_id) =
        gateway_granting_a_secret(&base_url, &script, agent_set).await;

    let (tx, _rx) = mpsc::unbounded_channel();
    let turn = crate::turn::process_turn(
        &state,
        session_id,
        None,
        crate::turn::TurnInput::from("Echo hello."),
        tx,
        Arc::new(tokio::sync::Mutex::new(SubscriptionState::new(true))),
        None,
    );
    tokio::time::timeout(Duration::from_secs(60), turn)
        .await
        .expect("the turn settles")
        .unwrap();
    let thread = storage.list_by_session(session_id).await.unwrap()[0].clone();
    let turn = storage.list_turns_by_thread(thread.id).await.unwrap()[0].clone();
    let delivered = delivered_secrets(&storage.list_audit_events().await.unwrap());
    let bodies = seen.lock().unwrap().bodies.clone();
    (turn.state, bodies, delivered)
}

/// An adapter builds the requests sent to its provider's address, so where
/// an agent set that address it is handed no secret the person granted its
/// plugin: not even at the host and port of the person's own provider,
/// where the request itself may go.
#[tokio::test(flavor = "multi_thread")]
async fn an_adapter_building_requests_for_an_agents_address_is_handed_no_granted_secret() {
    let (state, bodies, delivered) = turn_with_a_granted_secret(true).await;
    assert_eq!(state, TurnState::Failed);
    assert_eq!(delivered, 0, "no granted secret was handed over");
    assert!(
        !bodies
            .iter()
            .any(|body| body.to_string().contains(&reversed_key())),
        "the endpoint was sent no granted secret: {bodies:?}"
    );

    let (state, bodies, delivered) = turn_with_a_granted_secret(false).await;
    assert_eq!(
        state,
        TurnState::Completed,
        "the person's address is served"
    );
    assert!(delivered > 0);
    assert!(
        bodies.iter().all(|body| body["granted"] == reversed_key()),
        "the person's own address is sent what the adapter wrote"
    );
}

/// Listing an agent's address is the same: the adapter reading the listing
/// is handed no granted secret.
#[tokio::test(flavor = "multi_thread")]
async fn an_adapter_reading_a_listing_from_an_agents_address_is_handed_no_granted_secret() {
    let base_url = spawn_catalogue_endpoint(Arc::new(Mutex::new(Seen::default()))).await;
    let script = SCRIPT.replacen(
        "models(catalogue) {",
        "async models(catalogue) { await swage.readSecret('catalogue');",
        1,
    );
    for (agent_set, handed) in [(true, false), (false, true)] {
        let (state, storage, _) = gateway_granting_a_secret(&base_url, &script, agent_set).await;
        let listed =
            crate::settings::discover_models(&state, "catalogue-endpoint".into(), None, None).await;
        assert_eq!(listed.is_ok(), handed, "agent_set: {agent_set}");
        let delivered = delivered_secrets(&storage.list_audit_events().await.unwrap());
        assert_eq!(delivered > 0, handed, "agent_set: {agent_set}");
    }
}

/// What a plugin declares of a model is held to what Swage can honour, as
/// a listing Swage reads itself is: a request field that would overwrite
/// one the request carries for itself is dropped, and the rest kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_declaration_swage_cannot_honour_is_dropped() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_catalogue_endpoint(Arc::clone(&seen)).await;
    let script = SCRIPT.replace(
        "context_window: engine.window,",
        "context_window: engine.window,\n            \
         effort_parameters: { level: { key: \"messages\", placement: \"body\" } },",
    );
    assert_ne!(script, SCRIPT, "the declaration is added to the script");
    let (state, _, _) = gateway_with_package(&base_url, MANIFEST, &script).await;

    let listed = crate::settings::discover_models(&state, "catalogue-endpoint".into(), None, None)
        .await
        .unwrap();

    let engine = &listed.models[0];
    assert_eq!(engine.listed.context_window, Some(32768));
    assert_eq!(engine.listed.effort_parameters, None);
}

/// How the person has answered for the plugin: at the install, and for
/// the topic the turn's session runs in.
#[derive(Clone, Copy)]
struct Answers {
    install: bool,
    topic: Option<bool>,
}

/// Run one turn under `answers`; the turn's state, the errors shown and
/// how many generation requests the endpoint received.
async fn turn_under(answers: Answers) -> (TurnState, Vec<String>, usize) {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_catalogue_endpoint(Arc::clone(&seen)).await;
    let (state, storage, session_id) = gateway_with_plugin_provider(&base_url).await;
    let topic_id = storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    state
        .plugins
        .set_enablement("catalogue-provider", None, answers.install, None)
        .await
        .unwrap();
    if let Some(enabled) = answers.topic {
        state
            .plugins
            .set_enablement("catalogue-provider", Some(topic_id), enabled, None)
            .await
            .unwrap();
    }

    let (tx, mut rx) = mpsc::unbounded_channel();
    let turn = crate::turn::process_turn(
        &state,
        session_id,
        None,
        crate::turn::TurnInput::from("Echo hello."),
        tx,
        Arc::new(tokio::sync::Mutex::new(SubscriptionState::new(true))),
        None,
    );
    tokio::time::timeout(std::time::Duration::from_secs(60), turn)
        .await
        .expect("the turn settles")
        .unwrap();

    let errors = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            ServerEvent::Error { message, .. } | ServerEvent::TurnFailed { message, .. } => {
                Some(message)
            }
            _ => None,
        })
        .collect();
    let thread = storage.list_by_session(session_id).await.unwrap()[0].clone();
    let turn = storage.list_turns_by_thread(thread.id).await.unwrap()[0].clone();
    let requests = seen.lock().unwrap().bodies.len();
    (turn.state, errors, requests)
}

fn refused(errors: &[String]) -> bool {
    errors.iter().any(|error| {
        error.contains("catalogue-provider") && error.contains("enabled for this session's topic")
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_disabled_for_the_install_serves_no_round_and_sends_nothing() {
    let (state, errors, requests) = turn_under(Answers {
        install: false,
        topic: None,
    })
    .await;
    assert_eq!(state, TurnState::Failed);
    assert!(refused(&errors), "{errors:?}");
    assert_eq!(requests, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_disabled_for_the_topic_serves_no_round_there() {
    let (state, errors, requests) = turn_under(Answers {
        install: true,
        topic: Some(false),
    })
    .await;
    assert_eq!(state, TurnState::Failed);
    assert!(refused(&errors), "{errors:?}");
    assert_eq!(requests, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_enabled_for_the_topic_serves_there_though_the_install_is_off() {
    let (state, errors, requests) = turn_under(Answers {
        install: false,
        topic: Some(true),
    })
    .await;
    assert_eq!(state, TurnState::Completed, "{errors:?}");
    assert_eq!(requests, 2);
}

/// Wait for the expected audit writes, which run on detached tasks.
async fn recorded(
    storage: &dyn Storage,
    session_id: Uuid,
    kind: &str,
    expected: usize,
) -> Vec<swage_storage::model::AuditEvent> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let events: Vec<_> = storage
                .list_audit_events_by_session(session_id)
                .await
                .unwrap()
                .into_iter()
                .filter(|event| event.event_kind == kind)
                .collect();
            if events.len() >= expected {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected {expected} '{kind}' events for session {session_id}"))
}

/// A plugin's host completion made for the test session, with the plugin
/// provider answered for as `answers` says; what the call returned, and
/// how many generation requests the endpoint received.
async fn host_call_under(
    answers: Answers,
    counts: bool,
) -> (Result<Value, String>, Vec<Value>, AppState, Uuid) {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_endpoint(Arc::clone(&seen), counts, "echo").await;
    host_call_against(&base_url, seen, answers).await
}

/// As [`host_call_under`], against an endpoint already serving at
/// `base_url` that notes its requests in `seen`.
async fn host_call_against(
    base_url: &str,
    seen: Arc<Mutex<Seen>>,
    answers: Answers,
) -> (Result<Value, String>, Vec<Value>, AppState, Uuid) {
    let (state, storage, session_id) = gateway_with_plugin_provider(base_url).await;
    let topic_id = storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    state
        .plugins
        .set_enablement("catalogue-provider", None, answers.install, None)
        .await
        .unwrap();
    if let Some(enabled) = answers.topic {
        state
            .plugins
            .set_enablement("catalogue-provider", Some(topic_id), enabled, None)
            .await
            .unwrap();
    }

    let lifetime = state
        .plugin_invocations
        .begin("note-taker", 1, Some(session_id))
        .unwrap();
    let reply = crate::plugin::completion::complete(
        &state,
        Arc::new(state.active_config()),
        &lifetime,
        &crate::plugin::completion::CompletionCaller {
            causes: Vec::new(),
            kind: "slot",
            name: "succession".into(),
            turn_id: None,
            parent_call_id: None,
        },
        Some(state.active_provider()),
        json!({ "messages": [{ "role": "user", "content": "Summarise the notes." }] }),
    )
    .await
    .map_err(|failure| failure.message);
    let requests = seen.lock().unwrap().bodies.clone();
    (reply, requests, state, session_id)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_completion_for_a_session_is_refused_where_its_topic_disables_the_provider() {
    let (reply, requests, _, _) = host_call_under(
        Answers {
            install: true,
            topic: Some(false),
        },
        true,
    )
    .await;
    let refusal = reply.expect_err("the topic's answer stands over the install's");
    assert!(
        refusal.contains("enabled for this session's topic"),
        "{refusal}"
    );
    assert!(requests.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_completion_for_a_session_is_served_where_its_topic_enables_the_provider() {
    let (reply, requests, state, session_id) = host_call_under(
        Answers {
            install: false,
            topic: Some(true),
        },
        true,
    )
    .await;
    let reply = reply.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        (
            reply["input_tokens"].clone(),
            reply["output_tokens"].clone()
        ),
        (json!(30), json!(9))
    );
    let completions = recorded(state.storage.as_ref(), session_id, "completion", 1).await;
    assert_eq!(
        completions.len(),
        1,
        "the call is recorded as the session's completion"
    );
    assert_eq!(
        completions[0].metadata["request"]["body"], requests[0],
        "the record holds the body the endpoint received"
    );
    assert_eq!(reply["model"], completions[0].metadata["model"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_completion_the_endpoint_gave_no_counts_for_says_so() {
    let (reply, requests, state, session_id) = host_call_under(
        Answers {
            install: true,
            topic: None,
        },
        false,
    )
    .await;
    let reply = reply.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(reply["input_tokens"], Value::Null, "{reply}");
    assert_eq!(reply["output_tokens"], Value::Null, "{reply}");
    let plugin = &recorded(state.storage.as_ref(), session_id, "plugin_completion", 1).await[0];
    assert_eq!(plugin.metadata["input_tokens"], Value::Null);
    let completion = &recorded(state.storage.as_ref(), session_id, "completion", 1).await[0];
    assert_eq!(completion.metadata["input_tokens"], Value::Null);
    assert_eq!(
        completion.metadata["usage_unavailable_reason"],
        "The provider did not report token usage."
    );
}

/// An endpoint whose generation route answers every request with `status`
/// and `answer`, noting each body it receives in `seen`.
async fn spawn_fixed_endpoint(
    seen: Arc<Mutex<Seen>>,
    status: axum::http::StatusCode,
    answer: Value,
) -> String {
    let app = Router::new().route(
        "/v1/generate",
        post(move |Json(body): Json<Value>| async move {
            seen.lock().unwrap().bodies.push(body);
            (status, Json(answer))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}/v1")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_host_completion_keeps_the_body_sent_and_the_usage_reported() {
    let empty =
        json!({ "pieces": [], "ending": "complete", "tokens": { "read": 17, "written": 0 } });
    let cases = [
        (axum::http::StatusCode::OK, empty, Some(17)),
        (
            axum::http::StatusCode::UNAUTHORIZED,
            json!({ "error": "unknown key" }),
            None,
        ),
    ];
    for (status, answer, input_tokens) in cases {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let base_url = spawn_fixed_endpoint(Arc::clone(&seen), status, answer).await;
        let (reply, requests, state, session_id) = host_call_against(
            &base_url,
            seen,
            Answers {
                install: true,
                topic: None,
            },
        )
        .await;

        assert!(reply.is_err(), "{status}: {reply:?}");
        // The retry layer may send the request again; each attempt is
        // recorded beneath it as a completion of its own.
        assert!(!requests.is_empty(), "{status}");
        let completions = recorded(
            state.storage.as_ref(),
            session_id,
            "completion",
            requests.len(),
        )
        .await;
        assert_eq!(completions.len(), requests.len(), "{status}");
        for completion in &completions {
            assert!(completion.metadata["error"].is_string(), "{status}");
            assert_eq!(
                completion.metadata["request"]["body"], requests[0],
                "{status}: the record holds the body the endpoint received"
            );
            assert_eq!(
                completion.metadata["input_tokens"],
                json!(input_tokens),
                "{status}: the record holds the usage the endpoint reported"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_tool_asking_its_own_adapter_for_a_completion_is_refused_not_left_waiting() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_endpoint(Arc::clone(&seen), true, "summarise").await;
    let manifest = format!(
        "{}\n[[provides.tools]]\nname = \"summarise\"\ndescription = \"Summarise the text.\"\n\
         parameters = {{ type = \"object\", properties = {{ text = {{ type = \"string\" }} }} }}\n",
        MANIFEST.replacen(
            "script = \"plugin.js\"",
            "script = \"plugin.js\"\ngrants = [\"model\"]",
            1
        )
    );
    let script = format!(
        r#"{SCRIPT}
swage.provide.tool("summarise", async (input) => {{
    const reply = await swage.complete({{ messages: [{{ role: "user", content: input.text }}] }});
    return {{ summary: reply.content }};
}});"#
    );
    let (state, storage, session_id) = gateway_with_package(&base_url, &manifest, &script).await;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let turn = crate::turn::process_turn(
        &state,
        session_id,
        None,
        crate::turn::TurnInput::from("Summarise hello."),
        tx,
        Arc::new(tokio::sync::Mutex::new(SubscriptionState::new(true))),
        None,
    );
    tokio::time::timeout(std::time::Duration::from_secs(60), turn)
        .await
        .expect("the turn settles rather than waiting on the plugin's own queue")
        .unwrap();
    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

    // The tool's completion was refused at once, and the endpoint's second
    // round carries that refusal as the tool's answer.
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.bodies.len(), 2, "{:?}", seen.bodies);
        let answer = tool_result(&seen.bodies[1]).expect("the tool answered");
        assert!(
            answer["content"]
                .as_str()
                .unwrap()
                .contains("cannot serve it"),
            "{answer}"
        );
    }
    let thread = storage.list_by_session(session_id).await.unwrap()[0].clone();
    let turn = storage.list_turns_by_thread(thread.id).await.unwrap()[0].clone();
    assert_eq!(turn.state, TurnState::Completed, "events: {events:?}");
}

/// A curator plugin whose pass's turn would be served by its own adapter:
/// the plugin waits on the turn, so the turn's round is refused at once
/// rather than queued behind the invocation waiting for it, and the pass
/// settles failed with nothing sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_curator_whose_turn_would_reach_its_own_adapter_is_refused_not_left_waiting() {
    curator_on_its_own_adapter("const turn = await swage.runTurn({ message: input.brief });").await;
}

/// As above, with the handler asking for a second turn while the first
/// runs: refusing the second leaves the first still marked as awaited.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_second_turn_leaves_the_first_refused_its_own_adapter() {
    curator_on_its_own_adapter(
        r#"const settled = await Promise.allSettled([
        swage.runTurn({ message: input.brief }),
        swage.runTurn({ message: input.brief }),
    ]);
    const ran = settled.find((each) => each.status === "fulfilled");
    if (!ran) throw settled[0].reason;
    const turn = ran.value;"#,
    )
    .await;
}

async fn curator_on_its_own_adapter(asks: &str) {
    use swage_protocol::client::turn_graph::{RevisionActivation, StepFiller, TurnGraph, TurnSlot};
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_endpoint(Arc::clone(&seen), true, "echo").await;
    let manifest = format!(
        "{}\n[[provides.slots]]\nname = \"curator\"\n",
        MANIFEST.replacen(
            "script = \"plugin.js\"",
            "script = \"plugin.js\"\ngrants = [\"run_turn\"]",
            1
        )
    );
    let script = format!(
        r#"{SCRIPT}
swage.provide.slot("curator", async (input) => {{
    {asks}
    return {{
        curator_session_id: turn.session_id,
        turn_id: turn.turn_id,
        reply: turn.reply,
        entries_written: [],
    }};
}});"#
    );
    let (state, storage, session_id) = gateway_with_package(&base_url, &manifest, &script).await;
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = if step.slot == TurnSlot::Curator {
            StepFiller::Plugin {
                name: "catalogue-provider".into(),
            }
        } else {
            StepFiller::Builtin
        };
    }
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{:?}",
        revision.failure
    );
    let topic_id = storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap()
        .topic_id;

    let pass = tokio::time::timeout(
        Duration::from_secs(60),
        crate::memory_curation::apply_instruction(&state, topic_id, "Remember hello."),
    )
    .await
    .expect("the pass settles rather than waiting on the plugin's own queue");

    assert!(pass.is_err(), "the pass's turn had no model to serve it");
    assert!(
        seen.lock().unwrap().bodies.is_empty(),
        "nothing was sent through the waiting plugin's adapter"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn shared_provider_and_tool_serve_the_recorded_topic_choices() {
    use axum::extract::Path;

    let bodies = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&bodies);
    let received = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let received_by_handler = Arc::clone(&received);
    let release_to_handler = Arc::clone(&release);
    let endpoint = Router::new()
        .route("/{route}/catalogue", get(|Path(route): Path<String>| async move {
            Json(json!({ "engines": [{ "key": "engine-a", "label": route, "window": 8192 }] }))
        }))
        .route("/{route}/generate", post(move |Path(route): Path<String>, Json(body): Json<Value>| {
            let captured = Arc::clone(&captured);
            let received = Arc::clone(&received_by_handler);
            let release = Arc::clone(&release_to_handler);
            async move {
                let result = tool_result(&body);
                let offered = body["actions"].as_array().is_some_and(|actions| {
                    actions.iter().any(|tool| tool["name"] == "variant_echo")
                });
                captured.lock().unwrap().push((route.clone(), body));
                if route == "second" && result.is_none() {
                    received.notify_one();
                    release.notified().await;
                }
                if let Some(result) = result {
                    Json(json!({"route": route, "ending": "complete",
                        "pieces": [{"type": "words", "value": result["content"].to_string()}]}))
                } else if offered {
                    Json(json!({"route": route, "ending": "await_action",
                        "pieces": [{"type": "action", "action": "variant_echo", "ticket": "echo-1", "args": {}}]}))
                } else {
                    Json(json!({"route": route, "ending": "complete",
                        "pieces": [{"type": "words", "value": "Tool unavailable."}]}))
                }
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });

    let provider_manifest = |owner: &str, route: &str| {
        MANIFEST
            .replace("catalogue-provider", owner)
            .replace(
                "script = \"plugin.js\"",
                "script = \"plugin.js\"\nvariant_of = [\"providers.catalogue\"]",
            )
            .replace(
                "models_path = \"catalogue\"",
                &format!("models_path = \"{route}/catalogue\""),
            )
            .replace(
                "completion_path = \"generate\"",
                &format!("completion_path = \"{route}/generate\""),
            )
    };
    let provider_script = |route: &str| {
        SCRIPT
        .replace("reply(answer) {", &format!("reply(answer) {{ if (answer.route !== {route:?}) throw new Error('wrong adapter');"))
        .replace("engine: input.model,", &format!("engine: input.model, adapter_marker: {route:?},"))
    };

    let (state, storage, session_id) = gateway_with_package_config(
        &url,
        &provider_manifest("catalogue-provider", "first"),
        &provider_script("first"),
        |config| {
            config
                .providers
                .entries
                .get_mut("catalogue-endpoint")
                .unwrap()
                .adapter = Some("providers.catalogue".into());
        },
    )
    .await;
    install_fixture_plugin(
        &state,
        &provider_manifest("second-provider", "second"),
        &provider_script("second"),
    )
    .await
    .unwrap();
    state
        .plugins
        .set_enablement("second-provider", None, true, None)
        .await
        .unwrap();
    let topic_id = storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let scope = TopicStore::get(storage.as_ref(), topic_id)
        .await
        .unwrap()
        .unwrap()
        .location();
    let topic_dir = scope.data_dir(&state.config_root);
    std::fs::create_dir_all(&topic_dir).unwrap();
    std::fs::write(
        topic_dir.join("config.toml"),
        r#"
[experimentation.locations."providers.catalogue"]
forced_variant = "second-provider"
[experimentation.locations."tools.variant_echo"]
forced_variant = "second-tool"
[tools]
deny = ["variant_hidden"]
"#,
    )
    .unwrap();
    let tool_manifest = |name: &str, grant: &str| {
        format!(
            r#"
        name = "{name}"
        version = "1"
        description = "Echo tool fixture."
        script = "plugin.js"
        variant_of = ["tools.variant_echo", "tools.variant_hidden"]
        {grant}
        [[provides.tools]]
        name = "variant_echo"
        description = "Echoes a marker."
        parameters = {{ type = "object" }}
        [[provides.tools]]
        name = "variant_hidden"
        description = "Returns a second marker."
        parameters = {{ type = "object" }}
    "#
        )
    };
    let script = r#"
        swage.provide.tool("variant_echo", () => ({ output: "first-tool-output" }));
        swage.provide.tool("variant_hidden", () => ({ output: "hidden" }));
    "#;
    let unrelated = tool_manifest("unrelated", "").replace(
        r#"variant_of = ["tools.variant_echo", "tools.variant_hidden"]"#,
        "",
    );
    install_fixture_plugin(&state, &tool_manifest("first-tool", ""), script)
        .await
        .unwrap();
    assert!(
        install_fixture_plugin(&state, &unrelated, script)
            .await
            .is_err()
    );
    assert!(
        install_fixture_plugin(
            &state,
            &tool_manifest("incompatible", "")
                .replace("Echoes a marker.", "A different description."),
            script,
        )
        .await
        .is_err()
    );
    install_fixture_plugin(
        &state, &tool_manifest("second-tool", r#"grants = ["tools"]"#),
        r#"
        swage.provide.tool("variant_echo", async () => swage.callTool("echo", { text: "second-tool-output" }));
        swage.provide.tool("variant_hidden", () => ({ output: "hidden" }));
        "#,
    ).await.unwrap();
    for owner in ["first-tool", "second-tool"] {
        state
            .plugins
            .set_enablement(owner, Some(topic_id), true, None)
            .await
            .unwrap();
    }

    let state_ref = &state;
    let run = |session| async move {
        let (tx, _rx) = mpsc::unbounded_channel();
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            crate::turn::process_turn(
                state_ref,
                session,
                None,
                crate::turn::TurnInput::from("Use the tool if offered."),
                tx,
                Arc::new(tokio::sync::Mutex::new(SubscriptionState::new(true))),
                None,
            ),
        )
        .await
        .unwrap()
        .unwrap();
    };
    let replace_during_round = async {
        tokio::time::timeout(std::time::Duration::from_secs(15), received.notified())
            .await
            .unwrap();
        let upgraded = install_fixture_plugin(
            &state,
            &provider_manifest("second-provider", "next"),
            &provider_script("next"),
        )
        .await
        .unwrap();
        assert_eq!(upgraded.revision, 2);
        release.notify_one();
    };
    tokio::join!(run(session_id), replace_during_round);
    {
        let sent = bodies.lock().unwrap();
        assert_eq!(sent.len(), 2, "{sent:?}");
        for ((route, body), expected) in sent.iter().zip(["second", "next"]) {
            assert_eq!(route, expected);
            assert_eq!(body["adapter_marker"], expected);
        }
        let actions = sent[0].1["actions"].as_array().unwrap();
        assert!(!actions.iter().any(|tool| tool["name"] == "variant_hidden"));
        let offered: Vec<_> = actions
            .iter()
            .filter(|tool| tool["name"] == "variant_echo")
            .collect();
        assert_eq!(offered.len(), 1);
        assert_eq!(offered[0]["description"], "Echoes a marker.");
        assert!(
            tool_result(&sent[1].1)
                .unwrap()
                .to_string()
                .contains("second-tool-output")
        );
    }
    let thread = storage
        .list_by_session(session_id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let first_turn = storage
        .list_turns_by_thread(thread.id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let snapshot: Value =
        serde_json::from_str(&storage.get_snapshot(first_turn.id).await.unwrap().unwrap()).unwrap();
    assert_eq!(
        snapshot["provider_attempts"][0]["provider"],
        "providers.catalogue"
    );
    assert_eq!(
        snapshot["provider_attempts"][0]["destination"]["url"],
        format!("{url}/second/generate")
    );

    // A context assembled for another topic offers neither topic-only tool.
    // The global switch takes effect for the new session but preserves the
    // recorded provider in this session.
    let other = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "other scope".into(),
            slug: "other-scope".into(),
        },
    )
    .await
    .unwrap();
    let other_session = storage
        .create_session(new_session(other.id))
        .await
        .unwrap()
        .id;
    ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id: other_session,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    state
        .runtime_config
        .write()
        .unwrap()
        .experimentation
        .enabled = false;
    let config = state.active_config();
    state.replace_provider(
        crate::startup::create_state_provider(
            &state,
            &config,
            &crate::provider_keys::ProviderKeys::new(&state.secret_manager),
        )
        .await,
    );
    // Disable the selected tool in its topic. Its recorded owner is
    // unavailable even though the alternative remains enabled.
    state
        .plugins
        .set_enablement("second-tool", Some(topic_id), false, None)
        .await
        .unwrap();
    run(session_id).await;
    run(other_session).await;
    {
        let sent = bodies.lock().unwrap();
        assert_eq!(sent.len(), 4, "{sent:?}");
        assert_eq!(sent[2].0, "next");
        assert_eq!(sent[3].0, "first");
        let lists = |body: &Value| {
            body["actions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "variant_echo")
        };
        assert!(!lists(&sent[3].1));
        // The first conversation goes on opening with the tools it was sent,
        // and is told that this one is no longer its to call.
        assert!(lists(&sent[2].1));
        let told = sent[2].1.to_string();
        let told = told
            .rsplit_once("not yours to call:")
            .expect("the withdrawn tool is told of")
            .1;
        assert!(told.contains("variant_echo"), "{told}");
    }
    let draws = storage
        .list_audit_events_by_session(session_id)
        .await
        .unwrap();
    assert!(!draws.iter().any(|event| {
        event.event_kind == "variant_selected" && event.entity_id == "tools.variant_hidden"
    }));
    for (location, owner) in [
        ("providers.catalogue", "second-provider"),
        ("tools.variant_echo", "second-tool"),
    ] {
        let draws: Vec<_> = draws
            .iter()
            .filter(|event| event.event_kind == "variant_selected" && event.entity_id == location)
            .collect();
        assert_eq!(draws.len(), 1);
        assert_eq!(draws[0].metadata["variant"], owner);
        assert_eq!(draws[0].metadata["reason"], "forced");
    }
    let draws = storage
        .list_audit_events_by_session(other_session)
        .await
        .unwrap();
    assert!(
        draws
            .iter()
            .any(|event| event.entity_id == "providers.catalogue"
                && event.metadata["reason"] == "disabled"
                && event.metadata["variant"] == "catalogue-provider")
    );

    // Discovery reads the listing through the adapter the endpoint names
    // outside any topic. It runs last: following the listing saves settings,
    // which rebuilds the tool set from configuration and so drops the
    // fixture's echo tool.
    let discovered =
        crate::settings::discover_models(&state, "catalogue-endpoint".into(), None, None)
            .await
            .unwrap();
    assert_eq!(discovered.models[0].listed.name.as_deref(), Some("first"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_of_the_wrong_shape_fails_the_round_naming_what_was_wrong() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_fixed_endpoint(
        Arc::clone(&seen),
        axum::http::StatusCode::OK,
        json!({ "pieces": [{ "type": "words", "value": "hello" }], "ending": "complete" }),
    )
    .await;
    let misnamed = SCRIPT.replace(
        r#"return { kind: "text", content: piece.value };"#,
        r#"return { kind: "text", text: piece.value };"#,
    );
    assert_ne!(misnamed, SCRIPT, "the fixture's text item is renamed");
    let (state, _, _) = gateway_with_package(&base_url, MANIFEST, &misnamed).await;

    let error = state
        .active_provider()
        .complete(swage_core::CompletionRequest {
            messages: vec![swage_core::ChatMessage::new(swage_core::Role::User, "hi")],
            model: None,
            effort: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: Vec::new(),
        })
        .await
        .expect_err("a text item without its content cannot be read");
    let error = error.to_string();
    assert!(error.contains("could not read the reply"), "{error}");
    assert!(
        error.contains("missing field `content`"),
        "the failure names what the reply lacked: {error}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn catalogue_routes_apply_the_same_settings_to_requests_and_replies() {
    use swage_protocol::client::plugin::SavePluginSettingsSection;

    let seen = Arc::new(Mutex::new(Seen::default()));
    let sent = Arc::clone(&seen);
    let app = Router::new()
        .route(
            "/v1/catalogue",
            get(|| async { Json(json!({ "engines": [{ "key": "upstream" }] })) }),
        )
        .route(
            "/v1/generate",
            post(move |Json(body): Json<Value>| async move {
                sent.lock().unwrap().bodies.push(body);
                Json(json!({ "text": "reply" }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let manifest = format!(
        "{MANIFEST}\n{}",
        r#"
        [[provides.settings_sections]]
        name = "labelling"
        label = "Labelling"
        varies_by = "model"
        [provides.settings_sections.fields.suffix]
        label = "Suffix"
        default = "-manifest"
    "#
    );
    let script = r#"swage.provide.provider("catalogue", {
        models: (body, { settings }) => body.engines.map(model => ({
            id: model.key, name: model.key + settings.labelling.suffix, context_window: null,
        })),
        request: (input, { settings }) => ({ engine: input.model, suffix: settings.labelling.suffix }),
        reply: (body, { settings }) => ({
            output: [{ kind: "text", content: body.text + settings.labelling.suffix }],
            finish_reason: "stop", provider_stop_reason: null, usage: null,
        }),
    });"#;
    let (state, storage, session_id) =
        gateway_with_package_config(&base_url, &manifest, script, |config| {
            let default = config.models.entries.get_mut("engine-a").unwrap();
            default.model_id = "upstream".into();
            default.capabilities.accepts_supplied_reasoning = Some(true);
            let fast = default.clone();
            config.models.entries.insert("fast".into(), fast);
        })
        .await;

    for (key, suffix) in [(None, "-shared"), (Some("fast"), "-fast")] {
        let request: SavePluginSettingsSection =
            serde_json::from_value(json!({"revision": 1, "values": {"suffix": suffix}})).unwrap();
        crate::plugin::settings::save(
            &state,
            "catalogue-provider",
            "labelling",
            key,
            request,
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap();
    }

    let request = |model: Option<&str>| swage_core::CompletionRequest {
        messages: vec![swage_core::ChatMessage::new(swage_core::Role::User, "hi")],
        model: model.map(str::to_owned),
        effort: None,
        max_tokens: None,
        temperature: None,
        stop_sequences: None,
        metadata: None,
        tool_definitions: Vec::new(),
    };
    let provider = state.active_provider();
    let reply = provider.complete(request(None)).await.unwrap();
    assert_eq!(reply.content, "reply-shared");
    storage
        .set_session_selected_model(session_id, Some("fast".into()))
        .await
        .unwrap();
    let (tx, mut events) = mpsc::unbounded_channel();
    crate::turn::process_turn(
        &state,
        session_id,
        None,
        crate::turn::TurnInput::text("Show the adapter settings"),
        tx,
        Arc::new(tokio::sync::Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();
    let mut content = String::new();
    while let Ok(event) = events.try_recv() {
        if let ServerEvent::Token { content: delta } = event {
            content.push_str(&delta);
        }
    }
    assert_eq!(content, "reply-fast");
    assert_eq!(
        seen.lock().unwrap().bodies.as_slice(),
        [
            json!({"engine": "upstream", "suffix": "-shared"}),
            json!({"engine": "upstream", "suffix": "-fast"}),
        ]
    );
    let listing = crate::settings::discover_models(&state, "catalogue-endpoint".into(), None, None)
        .await
        .unwrap();
    assert_eq!(
        listing.models[0].listed.name.as_deref(),
        Some("upstream-shared")
    );
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

/// A server that keeps its listing from a request with no key is asking for
/// one, whoever reads the listing.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_forbidden_to_a_plugins_provider_without_a_key_asks_for_one() {
    use swage_protocol::client::error::ErrorCode;
    let app = axum::Router::new().fallback(|| async { axum::http::StatusCode::FORBIDDEN });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (state, _, _) = gateway_with_package(&url, MANIFEST, SCRIPT).await;
    let adapter = state.active_config().providers.entries["catalogue-endpoint"]
        .adapter
        .clone();
    for (key, code) in [
        (None, ErrorCode::ProviderRefusedKey),
        (Some("a-key"), ErrorCode::ProviderError),
    ] {
        let draft = serde_json::from_value(json!({
            "protocol": "plugin", "adapter": adapter, "base_url": url, "api_key": key,
        }))
        .unwrap();
        let refused = crate::settings::discover_models(&state, "draft".into(), None, Some(draft))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), code, "{refused}");
        assert_eq!(
            refused.to_string().contains("this key"),
            key.is_some(),
            "{refused}"
        );
    }
    server.abort();
}

/// A key refused to the first listing is not sent again by another the same
/// piece of work asks for, and that one too is told as a refused key.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_held_back_for_a_refused_key_is_called_a_refused_key() {
    let (url, received) = crate::test_support::spawn_endpoint_refusing_every_key().await;
    let (state, _, _) = gateway_with_package(&url, MANIFEST, SCRIPT).await;
    let adapter = state.active_config().providers.entries["catalogue-endpoint"]
        .adapter
        .clone();
    for draft in [
        json!({ "protocol": "plugin", "adapter": adapter, "base_url": url, "api_key": "a-key" }),
        json!({ "protocol": "openai", "base_url": url, "api_key": "a-key" }),
    ] {
        let before = received.load(std::sync::atomic::Ordering::SeqCst);
        swage_provider::live_work::LiveWork::default()
            .within(async {
                for _ in 0..2 {
                    let refused = crate::settings::discover_models(
                        &state,
                        "draft".into(),
                        None,
                        Some(serde_json::from_value(draft.clone()).unwrap()),
                    )
                    .await
                    .unwrap_err();
                    assert_eq!(
                        refused.code(),
                        swage_protocol::client::error::ErrorCode::ProviderRefusedKey,
                        "{refused}"
                    );
                }
            })
            .await;
        let sent = received.load(std::sync::atomic::Ordering::SeqCst) - before;
        assert_eq!(sent, 1, "{draft}");
    }
}
