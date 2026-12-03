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

/// Echoes its `text`, so the endpoint's second round can see the result.
struct EchoTool;

#[async_trait::async_trait]
impl crate::tool::Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }
    fn description(&self) -> &str {
        "Echo the input back"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"]
        })
    }
    async fn execute(
        &self,
        arguments: Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<Value, swage_core::ToolError> {
        Ok(json!({ "output": arguments["text"] }))
    }
}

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
        })
        .await
        .unwrap();

    let config = plugin_config(base_url, &key.reference);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        crate::startup::create_provider(&config, &secret_manager, &(Arc::clone(&storage) as _))
            .await,
        config.clone(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(EchoTool) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );

    let package = tempfile::tempdir().unwrap();
    std::fs::write(package.path().join("plugin.toml"), manifest).unwrap();
    std::fs::write(package.path().join("plugin.js"), script).unwrap();
    state
        .plugins
        .install(package.path(), &[], None)
        .await
        .unwrap();
    state
        .plugins
        .set_enablement("catalogue-provider", None, true, None)
        .await
        .unwrap();
    state.replace_provider(crate::startup::create_state_provider(&state, &config).await);
    (state, storage, session_id)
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
        .map(|model| (model.id.as_str(), model.name.as_str(), model.context_window))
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
            ServerEvent::Error { message, .. } => Some(message),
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
        .begin("note-taker", Some(session_id))
        .unwrap();
    let reply = crate::plugin::completion::complete(
        &state,
        &lifetime,
        &crate::plugin::completion::CompletionCaller {
            kind: "slot",
            name: "succession".into(),
            turn_id: None,
            parent_call_id: None,
        },
        state.active_provider(),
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
    state.replace_tool_dispatcher(crate::tool::ToolDispatcher::allow_all(
        state.plugins.tools(),
    ));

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
