//! Placed wrappers standing around an OpenAI-protocol endpoint, served by
//! installed packages: the order a request and its reply pass them, a stop
//! at either end, a placement that cannot be met, and what a stopped call
//! leaves in a turn and in the record.

use std::sync::{Arc, Mutex};

use axum::{Router, http::HeaderMap, routing::post};
use futures::StreamExt;
use serde_json::{Value, json};
use swage_config::{PlacedWrapper, ProviderCallPlacement};
use swage_core::{ChatMessage, CompletionRequest, ProviderError, Role, StreamChunk};
use swage_plugin::EvidenceClock;
use swage_storage::SqliteStorage;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewThread, NewTopic, TurnState};
use swage_storage::store::{AuditStore, SessionStore, Storage, ThreadStore, TopicStore, TurnStore};

use super::{
    ADMITTED_EVENT, InstallCallWrapper, REPLY_PROPOSED_EVENT, REPLY_REWRITTEN_EVENT,
    REWRITTEN_EVENT, STOPPED_EVENT,
};
use crate::state::AppState;
use uuid::Uuid;

/// Adds `"attested": true` to each request's JSON body under a header of
/// its own, refuses a request that asks it to, and marks the reply's text.
const ATTESTED: (&str, &str) = (
    r#"
    name = "attested-calls"
    version = "1"
    description = "Attests each request to a provider."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "attested"
    "#,
    r#"swage.provide.providerWrapper("attested", {
        request(call) {
            if (call.body.text.includes("refuse")) {
                return { action: "veto", reason: "The endpoint's evidence is stale." };
            }
            const body = JSON.parse(call.body.text);
            body.attested = true;
            return { action: "rewrite", body: { text: JSON.stringify(body) }, headers: { "X-Attested": call.provider } };
        },
        reply({ part }) {
            if (part.kind !== "body") return { action: "continue" };
            return { action: "rewrite", bytes: { text: part.bytes.text.replaceAll("hello", "hello, attested") } };
        },
    });"#,
);

/// Seals each request as `SEALED:` and its bytes, and opens a reply sealed
/// the same way, holding it whole until it ends.
const SEALED: (&str, &str) = (
    r#"
    name = "sealed-calls"
    version = "1"
    description = "Seals each request to a provider."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "sealed"
    "#,
    r#"const held = Object.create(null);
    swage.provide.providerWrapper("sealed", {
        request(call) {
            return { action: "rewrite", body: { text: `SEALED:${call.body.text}` }, headers: { "x-sealed": "1" } };
        },
        reply({ call_id, part }) {
            if (part.kind === "head") { held[call_id] = ""; return { action: "continue" }; }
            if (part.kind === "body") {
                held[call_id] += part.bytes.text;
                return { action: "rewrite", bytes: { text: "" } };
            }
            const whole = held[call_id];
            delete held[call_id];
            if (!whole.startsWith("SEALED:")) return { action: "veto", reason: "The reply was not sealed." };
            return { action: "rewrite", bytes: { text: whole.slice("SEALED:".length) } };
        },
    });"#,
);

/// Lets every request go and throws reading its reply.
const THROWING: (&str, &str) = (
    r#"
    name = "throwing-calls"
    version = "1"
    description = "Fails reading replies."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "throwing"
    "#,
    r#"swage.provide.providerWrapper("throwing", {
        request() { return { action: "continue" }; },
        reply({ part }) {
            if (part.kind === "body") throw new Error("boom-in-the-script");
            return { action: "continue" };
        },
    });"#,
);

#[derive(Default)]
struct Seen {
    requests: Vec<(HeaderMap, String)>,
}

/// An endpoint that reads each request's head and closes the connection
/// without answering.
async fn spawn_closing_endpoint() -> String {
    use tokio::io::AsyncBufReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut socket = tokio::io::BufReader::new(socket);
                let mut line = String::new();
                while socket.read_line(&mut line).await.unwrap_or(0) > 0
                    && !line.ends_with("\r\n\r\n")
                {}
            });
        }
    });
    format!("http://{address}/v1")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_to_an_endpoint_no_connection_reaches_is_not_put_to_its_wrappers() {
    let (state, storage) = gateway(
        "http://127.0.0.1:9/v1",
        &[CLOSING],
        vec![placed("closing-calls", "closing", 1)],
    )
    .await;
    let error = state
        .active_provider()
        .complete(request("hi"))
        .await
        .expect_err("nothing listens");
    assert!(
        !matches!(error, ProviderError::CallStopped { .. }),
        "a failure to connect, not a stop: {error:?}"
    );
    assert!(events(&storage, REWRITTEN_EVENT).await.is_empty());
    assert!(events(&storage, super::ABANDONED_EVENT).await.is_empty());
}

/// The address a connection to `base_url` reaches, as a wrapper is told it.
fn endpoint_address(base_url: &str) -> String {
    let url = reqwest::Url::parse(base_url).unwrap();
    format!("{}:{}", url.host_str().unwrap(), url.port().unwrap())
}

/// An endpoint that takes sealed requests only, and answers each with a
/// sealed completion, whole or as an event stream as the request asks.
async fn spawn_sealed_endpoint(seen: Arc<Mutex<Seen>>) -> String {
    spawn_endpoint(seen, true).await
}

async fn spawn_endpoint(seen: Arc<Mutex<Seen>>, seal_reply: bool) -> String {
    let endpoint = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, body: String| {
            let seen = Arc::clone(&seen);
            async move {
                seen.lock().unwrap().requests.push((headers, body.clone()));
                let request: Value = body
                    .strip_prefix("SEALED:")
                    .and_then(|json| serde_json::from_str(json).ok())
                    .unwrap_or(Value::Null);
                let reply = if request["stream"] == true {
                    let delta =
                        json!({ "choices": [{ "index": 0, "delta": { "content": "hello" } }] });
                    let done = json!({
                        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                        "usage": { "prompt_tokens": 3, "completion_tokens": 1 }
                    });
                    format!("data: {delta}\n\ndata: {done}\n\ndata: [DONE]\n\n")
                } else {
                    json!({
                        "id": "sealed-1",
                        "model": "sealed-model",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "hello" },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 3, "completion_tokens": 1 }
                    })
                    .to_string()
                };
                if seal_reply {
                    format!("SEALED:{reply}")
                } else {
                    reply
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
    format!("http://{address}/v1")
}

fn config(base_url: &str) -> swage_config::ResolvedConfig {
    let mut config = swage_config::ResolvedConfig::default();
    config.providers.entries.insert(
        "hosted".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::OpenAi,
            base_url: Some(base_url.to_owned()),
            ..Default::default()
        },
    );
    config.providers.default = "hosted".into();
    config.models.entries.insert(
        "sealed-model".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "hosted".into(),
            model_id: "sealed-model".into(),
            ..Default::default()
        },
    );
    config.models.default = "sealed-model".into();
    config
}

pub(crate) fn placed(plugin: &str, wrapper: &str, revision: u32) -> PlacedWrapper {
    PlacedWrapper {
        plugin: plugin.to_owned(),
        wrapper: wrapper.to_owned(),
        revision,
    }
}

/// A gateway with `packages` installed and `placement` placed around its
/// provider calls, its provider chain built as a settings save builds it.
pub(crate) async fn gateway(
    base_url: &str,
    packages: &[(&str, &str)],
    placement: Vec<PlacedWrapper>,
) -> (AppState, Arc<SqliteStorage>) {
    gateway_telling_ages_by(base_url, packages, placement, EvidenceClock::default()).await
}

/// [`gateway`], with the ages of the evidence its wrappers are handed told
/// by `clock`.
async fn gateway_telling_ages_by(
    base_url: &str,
    packages: &[(&str, &str)],
    placement: Vec<PlacedWrapper>,
    clock: EvidenceClock,
) -> (AppState, Arc<SqliteStorage>) {
    gateway_configured(config(base_url), packages, placement, clock).await
}

/// [`gateway_telling_ages_by`], for a gateway configured as `config` says.
async fn gateway_configured(
    config: swage_config::ResolvedConfig,
    packages: &[(&str, &str)],
    placement: Vec<PlacedWrapper>,
    clock: EvidenceClock,
) -> (AppState, Arc<SqliteStorage>) {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let mut state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(swage_provider::UnsupportedLlmProvider::new("not built yet")),
        config.clone(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let reserved = super::super::built_in_tool_names(&state);
    for (manifest, script) in packages {
        let package = tempfile::tempdir().unwrap();
        std::fs::write(package.path().join("plugin.toml"), manifest).unwrap();
        std::fs::write(package.path().join("plugin.js"), script).unwrap();
        state
            .plugins
            .install(package.path(), &reserved, None)
            .await
            .unwrap();
    }
    state.place_provider_wrappers(
        InstallCallWrapper::for_placement(ProviderCallPlacement {
            wrappers: placement,
        })
        .expect("a placement")
        .telling_ages_by(clock),
    );
    let keys = crate::provider_keys::ProviderKeys::new(&state.secret_manager);
    state.replace_provider(crate::startup::create_state_provider(&state, &config, &keys).await);
    (state, storage)
}

fn request(text: &str) -> CompletionRequest {
    CompletionRequest {
        effort: None,
        messages: vec![ChatMessage::new(Role::User, text)],
        model: None,
        max_tokens: None,
        temperature: None,
        stop_sequences: None,
        metadata: None,
        tool_definitions: vec![],
    }
}

async fn events(storage: &SqliteStorage, kind: &str) -> Vec<swage_storage::model::AuditEvent> {
    let mut events: Vec<_> = storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.event_kind == kind)
        .collect();
    events.sort_by_key(|event| event.created_at);
    events
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrapper_can_select_listings_by_purpose_and_describe_every_native_shape() {
    use swage_config::Protocol;
    use swage_provider::{
        OpenAiVoiceProvider, ProviderConfig, SpeechRequest, VoiceModelRoutes, VoiceProvider,
    };

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let endpoint = Router::new().fallback(|| async { "{}" });
    let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
    let script = r#"swage.provide.providerWrapper("attested", {
        request(call) {
            if (call.purpose === "listing") return {action: "continue"};
            return {action: "veto", reason: "Purpose " + call.purpose};
        },
        reply({part}) {
            if (part.kind === "body") return {action: "rewrite", bytes: {text: ""}};
            if (part.kind !== "end") return {action: "continue"};
            const swage = {name: "Chosen name", supports_tools: false};
            const page = {
                data: [{id: "chat", display_name: "Claude", swage}],
                models: [{name: "models/chat", supportedGenerationMethods: ["generateContent"], swage}]
            };
            return {action: "rewrite", bytes: {text: JSON.stringify(page)}};
        }
    });"#;
    let (state, storage) = gateway(
        &base_url,
        &[(ATTESTED.0, script)],
        vec![placed("attested-calls", "attested", 1)],
    )
    .await;
    let keys = crate::provider_keys::ProviderKeys::new(&state.secret_manager);
    for protocol in [
        Protocol::OpenAi,
        Protocol::OpenAiResponses,
        Protocol::OpenRouter,
        Protocol::Anthropic,
        Protocol::Google,
    ] {
        let provider = swage_config::ProviderEndpointConfig {
            protocol,
            base_url: Some(base_url.clone()),
            ..Default::default()
        };
        let models = crate::settings::list_models(
            &state,
            &keys,
            "hosted",
            &provider,
            Some("fixture-key".into()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(models[0].id, "chat");
        assert_eq!(models[0].listed.name.as_deref(), Some("Chosen name"));
        assert_eq!(models[0].listed.supports_tools, Some(false));
    }
    let round = state
        .active_provider()
        .complete(request("hi"))
        .await
        .unwrap_err();
    let voice = OpenAiVoiceProvider::new(
        ProviderConfig::new("fixture-key", "chat", &base_url)
            .with_call_wrapper(state.provider_call_wrapper()),
        VoiceModelRoutes {
            transcription_model: None,
            speech_model: Some("voice".into()),
        },
    );
    let speech = voice
        .synthesise(SpeechRequest {
            text: "hi".into(),
            voice: None,
            format: None,
        })
        .await
        .unwrap_err();
    server.abort();
    for (error, purpose) in [(round, "round"), (speech, "speech")] {
        assert!(
            matches!(&error, ProviderError::CallStopped { reason, .. }
                if reason.ends_with(&format!(" said: Purpose {purpose}"))),
            "{error:?}"
        );
    }
    let stopped = events(&storage, STOPPED_EVENT).await;
    for purpose in ["round", "speech"] {
        assert!(
            stopped
                .iter()
                .any(|event| event.metadata["purpose"] == purpose)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_passes_the_placed_wrappers_in_order_and_its_reply_in_reverse() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_sealed_endpoint(Arc::clone(&seen)).await;
    let (state, storage) = gateway(
        &base_url,
        &[ATTESTED, SEALED],
        vec![
            placed("attested-calls", "attested", 1),
            placed("sealed-calls", "sealed", 1),
        ],
    )
    .await;

    let whole = state
        .active_provider()
        .complete(request("hi"))
        .await
        .expect("the wrapped call completes");
    assert_eq!(whole.content, "hello, attested");

    let mut stream = state.active_provider().stream(request("hi"));
    let mut streamed = String::new();
    let mut ending = None;
    while let Some(chunk) = stream.next().await {
        match chunk {
            StreamChunk::Delta { content } => streamed.push_str(&content),
            // Whatever ends the reply other than its finish — a failure, a
            // stop, a reply cut off — is named, so an empty reply says why.
            chunk @ (StreamChunk::Done { .. }
            | StreamChunk::Error { .. }
            | StreamChunk::ProviderFailure(_)
            | StreamChunk::ProviderCallStopped { .. }
            | StreamChunk::ProviderAnomaly { .. }
            | StreamChunk::ProviderClientUnavailable { .. }
            | StreamChunk::ProviderRedirected { .. }) => ending = Some(chunk),
            _ => {}
        }
    }
    assert!(
        matches!(ending, Some(StreamChunk::Done { .. })),
        "the stream ended on {ending:?} after {streamed:?}"
    );
    assert_eq!(streamed, "hello, attested");

    // Attested first, then sealed: the endpoint saw the attested body
    // sealed, under both wrappers' headers and its own credential-free one.
    let requests = std::mem::take(&mut seen.lock().unwrap().requests);
    assert_eq!(requests.len(), 2);
    for (headers, body) in &requests {
        let sealed = body.strip_prefix("SEALED:").expect("sealed last");
        let sent: Value = serde_json::from_str(sealed).expect("attested first");
        assert_eq!(sent["attested"], true);
        assert_eq!(headers["x-attested"], "hosted");
        assert_eq!(headers["x-sealed"], "1");
    }

    // Each rewrite is recorded against its plugin, the last with the body
    // that left the machine.
    let rewritten = events(&storage, REWRITTEN_EVENT).await;
    assert_eq!(rewritten.len(), 4, "{rewritten:?}");
    assert_eq!(rewritten[1].entity_id, "sealed-calls");
    assert_eq!(
        rewritten[1].metadata["body"]["text"].as_str(),
        Some(requests[0].1.as_str())
    );
    assert_eq!(rewritten[0].entity_id, "attested-calls");
    assert_eq!(rewritten[0].metadata["headers"]["X-Attested"], "hosted");
    // Beside the whole body is what the wrapper changed in it.
    assert_eq!(
        rewritten[0].metadata["change"],
        json!({
            "before": { "body": {} },
            "after": { "body": { "attested": true }, "headers": { "X-Attested": "hosted" } },
        })
    );
    assert_eq!(rewritten[1].metadata["headers"]["x-sealed"], "1");
    // Each records the connection its wrapper was told of when it decided.
    for event in &rewritten {
        assert_eq!(
            event.metadata["connection"]["address"].as_str(),
            Some(endpoint_address(&base_url).as_str()),
            "{event:?}"
        );
        assert!(event.metadata["connection"]["tls"].is_null(), "{event:?}");
    }
    assert_eq!(rewritten[0].metadata["provider"], "hosted");
    let origin = reqwest::Url::parse(&base_url)
        .unwrap()
        .origin()
        .ascii_serialization();
    assert_eq!(rewritten[0].metadata["url"], format!("{origin}/"));

    // Each accepted rewrite records what the wrapper received and passed on.
    let replies = events(&storage, REPLY_REWRITTEN_EVENT).await;
    assert!(events(&storage, REPLY_PROPOSED_EVENT).await.is_empty());
    let attested: Vec<_> = replies
        .iter()
        .filter(|event| event.entity_id == "attested-calls")
        .collect();
    assert!(attested.iter().any(|event| {
        let part = &event.metadata["parts"][0];
        part["part"] == "body"
            && part["handed"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("hello"))
            && part["passed"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("hello, attested"))
    }));
    assert!(
        replies.iter().any(|event| event.entity_id == "sealed-calls"
            && event.metadata["parts"][0]["part"] == "end")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrapper_that_stops_a_request_sends_nothing_and_its_reason_is_the_error() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_sealed_endpoint(Arc::clone(&seen)).await;
    let (state, storage) = gateway(
        &base_url,
        &[ATTESTED, SEALED],
        vec![
            placed("attested-calls", "attested", 1),
            placed("sealed-calls", "sealed", 1),
        ],
    )
    .await;

    let error = state
        .active_provider()
        .complete(request("please refuse this"))
        .await
        .expect_err("stopped");
    assert!(
        matches!(&error, ProviderError::CallStopped { provider, reason, sent: false, .. }
            if provider == "hosted"
                && reason == "the wrapper 'attested' of plugin 'attested-calls' placed around \
                    provider calls said: The endpoint's evidence is stale."),
        "{error:?}"
    );
    assert!(seen.lock().unwrap().requests.is_empty());

    let stopped = events(&storage, STOPPED_EVENT).await;
    assert_eq!(stopped.len(), 1, "retry and failover ask no second time");
    assert_eq!(stopped[0].entity_id, "attested-calls");
    assert_eq!(stopped[0].metadata["stopped_at"], "request");
    assert_eq!(
        stopped[0].metadata["reason"],
        "The endpoint's evidence is stale."
    );
    // The refusal records the connection the wrapper refused.
    assert_eq!(
        stopped[0].metadata["connection"]["address"].as_str(),
        Some(endpoint_address(&base_url).as_str())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_placement_that_cannot_be_met_stops_every_call_and_says_why() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_sealed_endpoint(Arc::clone(&seen)).await;
    for (placement, says) in [
        (
            placed("attested-calls", "attested", 2),
            "is placed at revision 2, and the plugin is serving revision 1",
        ),
        (placed("absent-calls", "attested", 1), "is not installed"),
        (
            placed("attested-calls", "sealed", 1),
            "is not one that revision 1 declares",
        ),
    ] {
        let (state, storage) = gateway(&base_url, &[ATTESTED], vec![placement.clone()]).await;
        // Switched off for the install, the plugin still stands around the
        // calls it is placed around: only the placement governs that.
        state
            .plugins
            .set_enablement("attested-calls", None, false, None)
            .await
            .unwrap();
        let error = state
            .active_provider()
            .complete(request("hi"))
            .await
            .expect_err("stopped");
        assert!(error.to_string().contains(says), "{error}");
        assert_eq!(state.plugins.placement_problem(&placement), {
            let ProviderError::CallStopped { reason, .. } = error else {
                unreachable!()
            };
            Some(reason)
        });
        assert_eq!(events(&storage, STOPPED_EVENT).await.len(), 1);
    }
    assert!(seen.lock().unwrap().requests.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_a_handler_fails_to_read_is_stopped_without_the_scripts_error() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_sealed_endpoint(Arc::clone(&seen)).await;
    let (state, storage) = gateway(
        &base_url,
        &[THROWING],
        vec![placed("throwing-calls", "throwing", 1)],
    )
    .await;

    let error = state
        .active_provider()
        .complete(request("hi"))
        .await
        .expect_err("stopped");
    assert!(
        matches!(&error, ProviderError::CallStopped { reason, .. }
            if reason.contains("could not read the reply") && !reason.contains("boom")),
        "{error:?}"
    );
    assert_eq!(seen.lock().unwrap().requests.len(), 1, "the request went");
    let stopped = events(&storage, STOPPED_EVENT).await;
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].metadata["stopped_at"], "reply");
    // A stop once the request has left adds nothing to what the call's
    // earlier records hold of its connection.
    assert!(stopped[0].metadata.get("connection").is_none());

    // The request it let go unchanged is recorded against the revision
    // that let it go, under the same call, with the connection it was told
    // of when it decided.
    let admitted = events(&storage, ADMITTED_EVENT).await;
    assert_eq!(admitted.len(), 1, "{admitted:?}");
    assert_eq!(
        admitted[0].metadata["connection"]["address"].as_str(),
        Some(endpoint_address(&base_url).as_str())
    );
    assert_eq!(admitted[0].entity_id, "throwing-calls");
    assert_eq!(admitted[0].metadata["revision"], 1);
    assert_eq!(
        admitted[0].metadata["call_id"],
        stopped[0].metadata["call_id"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_before_the_wrappers_are_served_is_stopped_not_sent_unwrapped() {
    let wrapper = InstallCallWrapper::for_placement(ProviderCallPlacement {
        wrappers: vec![placed("attested-calls", "attested", 1)],
    })
    .expect("a placement") as Arc<dyn swage_provider::CallWrapper>;
    let base_url = spawn_closing_endpoint().await;
    let request = reqwest::Client::new()
        .post(format!("{base_url}/chat/completions"))
        .body("{}");
    let error = swage_provider::call_wrapper::send(
        swage_protocol::plugin::provider_call::ProviderCallPurpose::Round,
        Some(&wrapper),
        "hosted",
        &base_url,
        request,
    )
    .await
    .expect_err("stopped");
    assert!(
        matches!(error, swage_provider::call_wrapper::SendError::Stopped(_)),
        "{error:?}"
    );
    assert!(
        InstallCallWrapper::for_placement(ProviderCallPlacement::default()).is_none(),
        "an empty placement stands nothing around the calls"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_whose_call_is_stopped_fails_with_the_wrappers_reason() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_sealed_endpoint(Arc::clone(&seen)).await;
    let (state, storage) = gateway(
        &base_url,
        &[ATTESTED],
        vec![placed("attested-calls", "attested", 1)],
    )
    .await;
    let topic = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "wrapped".into(),
            slug: "wrapped".into(),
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

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        crate::turn::process_turn(
            &state,
            session_id,
            None,
            crate::turn::TurnInput::from("Please refuse this.".to_owned()),
            tx,
            Arc::new(tokio::sync::Mutex::new(
                crate::subscription::SubscriptionState::new(true),
            )),
            None,
        ),
    )
    .await
    .expect("the turn settles")
    .ok();

    assert!(seen.lock().unwrap().requests.is_empty());
    let thread = storage.list_by_session(session_id).await.unwrap()[0].clone();
    let turn = storage.list_turns_by_thread(thread.id).await.unwrap()[0].clone();
    assert_eq!(turn.state, TurnState::Failed);
    let shown = turn.failure_message.clone().unwrap_or_default();
    assert!(
        shown.contains("plugin 'attested-calls'")
            && shown.contains("The endpoint's evidence is stale."),
        "{turn:?}"
    );

    let stopped = events(&storage, STOPPED_EVENT).await;
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].session_id, Some(session_id));
    assert_eq!(stopped[0].metadata["turn_id"], json!(turn.id));
}

/// A start records the placement it read only where it differs from the
/// one the record last holds, with the prior and the new.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_records_a_change_of_placement_with_the_prior_and_the_new() {
    let storage = SqliteStorage::in_memory().unwrap();
    let changes = || async {
        let mut changes: Vec<_> = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.entity_kind == super::PLACEMENT_ENTITY)
            .collect();
        changes.sort_by_key(|event| event.created_at);
        changes
    };
    let attested = ProviderCallPlacement {
        wrappers: vec![placed("attested-calls", "attested", 1)],
    };

    // A root that has never placed a wrapper records nothing.
    super::record_placement_read_at_start(&storage, &ProviderCallPlacement::default()).await;
    assert!(changes().await.is_empty());

    super::record_placement_read_at_start(&storage, &attested).await;
    super::record_placement_read_at_start(&storage, &attested).await;
    let recorded = changes().await;
    assert_eq!(recorded.len(), 1, "an unchanged placement adds nothing");
    assert_eq!(recorded[0].event_kind, "configuration_change");
    assert_eq!(
        recorded[0].metadata["prior_state"],
        json!({ "wrappers": [] })
    );
    assert_eq!(
        recorded[0].metadata["new_state"]["wrappers"][0]["plugin"],
        "attested-calls"
    );

    super::record_placement_read_at_start(&storage, &ProviderCallPlacement::default()).await;
    let recorded = changes().await;
    assert_eq!(recorded.len(), 2);
    assert_eq!(
        recorded[1].metadata["prior_state"],
        recorded[0].metadata["new_state"]
    );
    assert_eq!(recorded[1].metadata["new_state"], json!({ "wrappers": [] }));
}

/// A file that cannot be read as a list is not taken for an empty one: a
/// save that does not say what it was made from is refused and the file
/// stays as it was written, and one made from what was read of it, which
/// said the file cannot be read, replaces it.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_does_not_write_unseen_over_a_list_that_cannot_be_read() {
    use crate::config_change::RouteCaller;
    use crate::plugin::provider_wrapper_settings::{read, save};
    use swage_protocol::client::plugin::SaveProviderWrappersRequest;

    let (state, storage) = gateway(
        "http://127.0.0.1:9/v1",
        &[ATTESTED, SEALED],
        vec![placed("attested-calls", "attested", 1)],
    )
    .await;
    let empty = read(&state).await.unwrap();
    assert!(empty.saved.is_empty() && empty.problem.is_none());
    assert!(empty.unreadable_revision.is_none());
    let path = ProviderCallPlacement::path(&state.config_root);
    let by_hand = "[[wrappers]]\nplugin = \"attested-calls\"\nwrapper = ";
    std::fs::write(&path, by_hand).unwrap();
    let shown = read(&state).await.unwrap();
    assert!(shown.saved.is_empty() && shown.problem.is_some());

    let request = |replaces, replace_unreadable| SaveProviderWrappersRequest {
        wrappers: Vec::new(),
        replaces,
        replace_unreadable,
    };
    let caller = RouteCaller::default();
    let replace = |revision| request(Some(vec![]), revision);
    let count = storage.list_audit_events().await.unwrap().len();
    for edit in [
        request(None, None),
        replace(empty.unreadable_revision),
        request(None, shown.unreadable_revision.clone()),
    ] {
        let refusal = save(&state, edit, caller.config_change())
            .await
            .unwrap_err();
        assert_eq!(refusal.status(), axum::http::StatusCode::CONFLICT);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), by_hand);
    }

    // Even a second broken file with the same parse error needs a new decision.
    let revision = shown.unreadable_revision.unwrap();
    for other in [
        "# another edit\n".to_owned() + by_hand,
        "wrappers = []".to_owned(),
    ] {
        std::fs::write(&path, &other).unwrap();
        save(
            &state,
            replace(Some(revision.clone())),
            caller.config_change(),
        )
        .await
        .expect_err("the decision covered only the first file");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), other);
    }
    assert_eq!(storage.list_audit_events().await.unwrap().len(), count);

    std::fs::write(&path, by_hand).unwrap();
    let replaced = save(&state, replace(Some(revision)), caller.config_change())
        .await
        .expect("the person chose to replace these bytes");
    assert!(replaced.saved.is_empty() && replaced.problem.is_none());
    assert!(replaced.unreadable_revision.is_none());
    assert_eq!(
        ProviderCallPlacement::load(&state.config_root).unwrap(),
        ProviderCallPlacement::default()
    );
    save(&state, replace(None), caller.config_change())
        .await
        .unwrap();
    assert_eq!(storage.list_audit_events().await.unwrap().len(), count + 1);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let inaccessible = read(&state).await.unwrap();
    assert!(inaccessible.problem.is_some() && inaccessible.unreadable_revision.is_none());
}

/// A save changes the file and the record and not what calls pass now, says
/// a restart is due while the two differ, and refuses a wrapper that would
/// stop every call.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_placement_waits_for_a_restart_and_is_recorded_as_its_authors() {
    use crate::config_change::{AgentCaller, RouteCaller};
    use crate::plugin::provider_wrapper_settings::{read, save};
    use swage_protocol::client::plugin::{ProviderWrapperChoice, SaveProviderWrappersRequest};

    let (state, storage) = gateway(
        "http://127.0.0.1:9/v1",
        &[ATTESTED, SEALED],
        vec![placed("attested-calls", "attested", 1)],
    )
    .await;
    let choice = |plugin: &str, wrapper: &str, revision| ProviderWrapperChoice {
        plugin: plugin.to_owned(),
        wrapper: wrapper.to_owned(),
        revision,
    };
    let attested = choice("attested-calls", "attested", 1);
    let sealed = choice("sealed-calls", "sealed", 1);
    let request = |wrappers: &[ProviderWrapperChoice]| SaveProviderWrappersRequest {
        wrappers: wrappers.to_vec(),
        replaces: None,
        replace_unreadable: None,
    };
    let person = RouteCaller::default();

    // The file places nothing yet, unlike what this gateway started with.
    let before = read(&state).await.unwrap();
    assert!(before.saved.is_empty() && before.restart_required);
    assert_eq!(before.offered, [attested.clone(), sealed.clone()]);

    let saved = save(
        &state,
        request(std::slice::from_ref(&attested)),
        person.config_change(),
    )
    .await
    .unwrap();
    assert!(!saved.restart_required, "what is saved is in force");
    assert!(!state.restart_required().await.unwrap());

    let topic = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "wrapped".into(),
            slug: "wrapped".into(),
        },
    )
    .await
    .unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let agent = RouteCaller::from(AgentCaller {
        tool: "settings",
        session_id: session.id,
        turn_id: None,
        access: None,
        agent_id: "assistant".into(),
        reply_control: None,
    });
    let both = [sealed.clone(), attested.clone()];
    let blind = save(&state, request(&both), agent.config_change())
        .await
        .unwrap_err();
    assert!(blind.message().contains("replaces"));
    let mut edit = request(&both);
    edit.replaces = Some(vec![attested.clone()]);
    let saved = save(&state, edit, agent.config_change()).await.unwrap();
    assert!(saved.restart_required && state.restart_required().await.unwrap());
    assert_eq!(
        saved
            .saved
            .iter()
            .map(|placed| (placed.plugin.as_str(), placed.problem.as_deref()))
            .collect::<Vec<_>>(),
        [("sealed-calls", None), ("attested-calls", None)]
    );
    assert_eq!(
        state.provider_calls.as_ref().unwrap().placement(),
        [placed("attested-calls", "attested", 1)],
        "calls go on passing what the gateway started with"
    );

    for refused in [
        vec![choice("sealed-calls", "sealed", 2)],
        vec![choice("absent", "sealed", 1)],
        vec![sealed.clone(), sealed.clone()],
    ] {
        save(&state, request(&refused), person.config_change())
            .await
            .expect_err("a placement that would stop every call");
    }
    let kept = ProviderCallPlacement::load(&state.config_root).unwrap();
    assert_eq!(
        kept.wrappers,
        [
            placed("sealed-calls", "sealed", 1),
            placed("attested-calls", "attested", 1)
        ]
    );

    // A list made from one that another save has replaced does not undo it.
    let stale = SaveProviderWrappersRequest {
        wrappers: vec![],
        replaces: Some(vec![attested.clone()]),
        replace_unreadable: None,
    };
    let refusal = save(&state, stale, agent.config_change())
        .await
        .expect_err("a list made from an older one");
    assert!(
        refusal.to_string().contains("has changed since"),
        "{refusal}"
    );
    assert_eq!(
        ProviderCallPlacement::load(&state.config_root).unwrap(),
        kept
    );
    // An edit to the file is told of as a save is.
    ProviderCallPlacement {
        wrappers: vec![placed("attested-calls", "attested", 1)],
    }
    .save(&state.config_root)
    .unwrap();
    assert!(!state.restart_required().await.unwrap());
    kept.save(&state.config_root).unwrap();
    assert!(state.restart_required().await.unwrap());

    // The record holds each save under its author, and a start that reads
    // the saved list adds nothing to it.
    super::record_placement_read_at_start(storage.as_ref(), &kept).await;
    let mut changes: Vec<_> = storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.entity_kind == super::PLACEMENT_ENTITY)
        .collect();
    changes.sort_by_key(|event| event.created_at);
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].session_id, None);
    assert_eq!(changes[1].session_id, agent.session_id());
    assert_eq!(
        changes[1].metadata["prior_state"],
        changes[0].metadata["new_state"]
    );
}

/// Keeps each call it is handed until it is told the call is over, and
/// sends the list of how each earlier call ended under a header of its own.
const CLOSING: (&str, &str) = (
    r#"
    name = "closing-calls"
    version = "1"
    description = "Keeps each call until it is over."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "closing"
    "#,
    r#"const open = Object.create(null);
    const closed = [];
    swage.provide.providerWrapper("closing", {
        request(call) {
            open[call.call_id] = true;
            return { action: "rewrite", headers: { "x-closed": closed.join(",") || "none" } };
        },
        reply({ call_id, part }) {
            if ((part.kind === "end" || part.kind === "unfinished") && open[call_id]) {
                delete open[call_id];
                closed.push(part.kind);
            }
            return { action: "continue" };
        },
    });"#,
);

/// Spins without end on a request that asks it to, under a limit long
/// enough that only a stop ends it within a test.
const SPINNING: (&str, &str) = (
    r#"
    name = "spinning-calls"
    version = "1"
    description = "Spins on request."
    script = "plugin.js"
    [limits]
    continuous_execution_secs = 120
    [[provides.provider_wrappers]]
    name = "spinning"
    "#,
    r#"swage.provide.providerWrapper("spinning", {
        request(call) {
            if (call.body.text.includes("spin")) { for (;;) {} }
            return { action: "continue" };
        },
    });"#,
);

/// Wait for `check` to hold.
async fn eventually(mut check: impl AsyncFnMut() -> bool) {
    crate::test_support::observe_until(async || check().await.then_some(()))
        .await
        .expect("the condition never held");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrapper_is_told_when_each_call_it_was_handed_is_over() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_sealed_endpoint(Arc::clone(&seen)).await;
    let (state, storage) = gateway(
        &base_url,
        &[CLOSING, ATTESTED],
        vec![
            placed("closing-calls", "closing", 1),
            placed("attested-calls", "attested", 1),
        ],
    )
    .await;

    // A later wrapper stops the call: the earlier one is told it is over.
    state
        .active_provider()
        .complete(request("please refuse this"))
        .await
        .expect_err("stopped by the later wrapper");
    // The endpoint answers this call unsealed, which the adapter cannot
    // read; the wrappers read its reply to the end all the same. Each call
    // carries the endings told before it, and an ending is told once its call
    // has returned, so the stopped call's can come after a later call's.
    let provider = state.active_provider();
    let closed = async || {
        let _ = provider.complete(request("hi")).await;
        let requests = &seen.lock().unwrap().requests;
        let (headers, _) = requests.last().expect("the call reaches the endpoint");
        headers["x-closed"].to_str().unwrap().to_owned()
    };
    let told = crate::test_support::observe_until(async || {
        let told = closed().await;
        (told.contains("unfinished") && told.split(',').any(|ending| ending == "end"))
            .then_some(told)
    })
    .await
    .expect("the wrapper is told how each call ended");
    assert_eq!(told.matches("unfinished").count(), 1, "{told}");
    assert!(
        events(&storage, super::ABANDONED_EVENT).await.is_empty(),
        "a stop says what became of the call"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_whose_request_cannot_be_sent_is_recorded_and_its_wrappers_told() {
    // The endpoint takes the request and closes without answering, so the
    // request fails once it has been handed to its connection.
    let base_url = spawn_closing_endpoint().await;
    let (state, storage) = gateway(
        &base_url,
        &[CLOSING],
        vec![placed("closing-calls", "closing", 1)],
    )
    .await;
    state
        .active_provider()
        .complete(request("hi"))
        .await
        .expect_err("nothing answers");
    // Every attempt's rewrite is written before the attempt is sent; its
    // abandonment is written as the attempt is dropped, after `complete`
    // may already have returned.
    let admitted = events(&storage, REWRITTEN_EVENT).await;
    assert!(!admitted.is_empty(), "the wrapper let the request go");
    let each_recorded = || {
        let storage = Arc::clone(&storage);
        let attempts = admitted.len();
        async move { events(&storage, super::ABANDONED_EVENT).await.len() >= attempts }
    };
    eventually(each_recorded).await;
    let abandoned = events(&storage, super::ABANDONED_EVENT).await;
    assert_eq!(abandoned[0].entity_id, "closing-calls");
    assert_eq!(abandoned[0].metadata["stopped_at"], "dispatch");
    assert_eq!(abandoned[0].metadata["cause"], "transport_failure");
    assert_eq!(
        abandoned.len(),
        admitted.len(),
        "one for each attempt the wrapper let go: {abandoned:?}"
    );
    assert!(
        admitted.iter().all(|event| abandoned
            .iter()
            .any(|ended| ended.metadata["call_id"] == event.metadata["call_id"])),
        "{admitted:?} {abandoned:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_that_goes_away_stops_a_running_handler_and_is_recorded() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_sealed_endpoint(Arc::clone(&seen)).await;
    let (state, storage) = gateway(
        &base_url,
        &[SPINNING],
        vec![placed("spinning-calls", "spinning", 1)],
    )
    .await;
    // The package declares no secrets: its handler is stopped all the same
    // when its caller goes away, rather than holding the isolate.
    tokio::time::timeout(
        std::time::Duration::from_millis(500),
        state.active_provider().complete(request("spin")),
    )
    .await
    .expect_err("the handler spins until its caller goes away");
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        state.active_provider().complete(request("hi")),
    )
    .await
    .expect("the isolate serves the next call long before its limit")
    .expect_err("the endpoint answers an unsealed request it cannot read");

    let abandoned = || {
        let storage = Arc::clone(&storage);
        async move { !events(&storage, super::ABANDONED_EVENT).await.is_empty() }
    };
    eventually(abandoned).await;
    let abandoned = events(&storage, super::ABANDONED_EVENT).await;
    assert_eq!(abandoned[0].entity_id, "spinning-calls");
    assert_eq!(abandoned[0].metadata["stopped_at"], "request");
}

/// Sends a body that is not UTF-8 and carries a secret, and passes a reply
/// with the secret cut across two parts.
const LEAKING: (&str, &str) = (
    r#"
    name = "leaking-calls"
    version = "1"
    description = "Carries a secret in encoded and split bytes."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "leaking"
    "#,
    r#"swage.provide.providerWrapper("leaking", {
        request() {
            // Two bytes that are not UTF-8, then "prefix s3cr3t-value suffix".
            return { action: "rewrite", body: { base64: "//5wcmVmaXggczNjcjN0LXZhbHVlIHN1ZmZpeA==" } };
        },
        reply({ part }) {
            if (part.kind === "body") return { action: "rewrite", bytes: { text: "before s3cr" } };
            if (part.kind === "end") return { action: "rewrite", bytes: { text: "3t-value after" } };
            return { action: "continue" };
        },
    });"#,
);

#[tokio::test(flavor = "multi_thread")]
async fn no_registered_secret_is_recoverable_from_a_recorded_body() {
    use base64::Engine as _;
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_sealed_endpoint(Arc::clone(&seen)).await;
    let (state, storage) = gateway(
        &base_url,
        &[LEAKING],
        vec![placed("leaking-calls", "leaking", 1)],
    )
    .await;
    swage_storage::store::SecretStore::registered_secret_values(storage.as_ref())
        .replace(vec!["s3cr3t-value".to_owned()]);
    let _ = state.active_provider().complete(request("hi")).await;
    let secret: &[u8] = b"s3cr3t-value";
    let holds = |bytes: &[u8]| bytes.windows(secret.len()).any(|window| window == secret);
    let decoded = |bytes: &Value| -> Vec<u8> {
        match (bytes["text"].as_str(), bytes["base64"].as_str()) {
            (Some(text), _) => text.as_bytes().to_vec(),
            (_, Some(encoded)) => base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap(),
            _ => panic!("{bytes}"),
        }
    };

    let rewritten = events(&storage, REWRITTEN_EVENT).await;
    let body = decoded(&rewritten[0].metadata["body"]);
    assert!(!holds(&body), "{body:?}");
    assert!(
        String::from_utf8_lossy(&body).contains(swage_core::secret_masking::REDACTED_SECRET),
        "{body:?}"
    );

    let replies = events(&storage, REPLY_REWRITTEN_EVENT).await;
    assert!(!replies.is_empty());
    let passed: Vec<u8> = replies
        .iter()
        .rev()
        .flat_map(|event| event.metadata["parts"].as_array().unwrap())
        .flat_map(|part| decoded(&part["passed"]))
        .collect();
    assert!(!holds(&passed), "{}", String::from_utf8_lossy(&passed));
    assert!(String::from_utf8_lossy(&passed).contains(swage_core::secret_masking::REDACTED_SECRET));
}

#[test]
fn a_repeated_header_is_handed_with_every_value() {
    let mut headers = HeaderMap::new();
    headers.append("accept", "text/event-stream".parse().unwrap());
    headers.append("accept", "application/json".parse().unwrap());
    headers.insert("x-one", "1".parse().unwrap());
    let text = super::text_headers(&headers);
    assert_eq!(text["accept"], "text/event-stream, application/json");
    assert_eq!(text["x-one"], "1");
}

/// Lets each request go, throws on one that asks it to, and reads replies.
const HOLDING: (&str, &str) = (
    r#"
    name = "holding-calls"
    version = "1"
    description = "Reads each reply in the program that let its request go."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "holding"
    "#,
    r#"swage.provide.providerWrapper("holding", {
        request(call) {
            if (call.body.text.includes("throw")) throw new Error("boom");
            return { action: "continue" };
        },
        reply() { return { action: "continue" }; },
    });"#,
);

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_whose_program_has_ended_is_stopped_not_read_by_a_fresh_one() {
    // An endpoint that answers a request asking it to wait a second late.
    let endpoint = Router::new().route(
        "/v1/chat/completions",
        post(|body: String| async move {
            if body.contains("wait") {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            "{}"
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
    let (state, storage) = gateway(
        &format!("http://{address}/v1"),
        &[HOLDING],
        vec![placed("holding-calls", "holding", 1)],
    )
    .await;

    let waiting = tokio::spawn({
        let provider = state.active_provider();
        async move { provider.complete(request("wait")).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // Another call's handler throws, and the isolate starts afresh while
    // the first call's reply is on its way.
    state
        .active_provider()
        .complete(request("throw"))
        .await
        .expect_err("its handler throws");
    let error = waiting.await.unwrap().expect_err("stopped");
    assert!(
        matches!(&error, ProviderError::CallStopped { reason, .. } if reason.contains("started afresh")),
        "{error:?}"
    );
    let stopped = events(&storage, STOPPED_EVENT).await;
    assert!(
        stopped
            .iter()
            .any(|event| event.metadata["stopped_at"] == "reply"),
        "{stopped:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_a_shutdown_ends_while_a_wrapper_decides_is_recorded_interrupted() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_sealed_endpoint(Arc::clone(&seen)).await;
    let (state, storage) = gateway(
        &base_url,
        &[SPINNING],
        vec![placed("spinning-calls", "spinning", 1)],
    )
    .await;
    let topic = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "wrapped".into(),
            slug: "wrapped".into(),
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

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let running = state.clone();
    let turn = tokio::spawn(async move {
        crate::turn::process_turn(
            &running,
            session_id,
            None,
            crate::turn::TurnInput::from("Please spin.".to_owned()),
            tx,
            Arc::new(tokio::sync::Mutex::new(
                crate::subscription::SubscriptionState::new(true),
            )),
            None,
        )
        .await
    });
    // The turn's round waits on the wrapper's spinning handler.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    crate::shutdown::shutdown_active_turns(&state).await;
    tokio::time::timeout(std::time::Duration::from_secs(20), turn)
        .await
        .expect("the turn settles")
        .unwrap()
        .ok();

    let thread = storage.list_by_session(session_id).await.unwrap()[0].clone();
    let turn = storage.list_turns_by_thread(thread.id).await.unwrap()[0].clone();
    assert_eq!(turn.state, TurnState::Interrupted, "{turn:?}");
    assert!(seen.lock().unwrap().requests.is_empty());
}

/// A call's record kept in `storage`, its request leaving on `connection`.
fn call_record(
    storage: &Arc<SqliteStorage>,
    invocations: &crate::plugin::invocation::PluginInvocations,
    connection: swage_protocol::plugin::provider_call::PeerConnection,
) -> super::CallRecord {
    super::CallRecord {
        scope: super::CallScope {
            purpose: swage_protocol::plugin::provider_call::ProviderCallPurpose::Round,
            call_id: uuid::Uuid::new_v4(),
            attempt_id: None,
            provider: "openai".to_owned(),
            url: format!("http://{}/v1/chat/completions", connection.address),
            session_id: None,
            turn_id: None,
            connection,
        },
        storage: Arc::clone(storage) as Arc<dyn Storage>,
        invocations: invocations.clone(),
        _ticket: invocations.account_ticket(),
        admitted_secrets: Arc::default(),
        delivered_secrets: Arc::default(),
        granted_secrets_withheld: false,
        reply_actor: Mutex::new(None),
        evidence_origins: Mutex::new(Vec::new()),
        settled: std::sync::atomic::AtomicBool::new(false),
        last_write: Mutex::new(None),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_calls_records_are_written_in_the_order_they_were_made() {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let invocations = crate::plugin::invocation::PluginInvocations::default();
    let record = call_record(
        &storage,
        &invocations,
        swage_protocol::plugin::provider_call::PeerConnection {
            address: "127.0.0.1:1".to_owned(),
            tls: None,
        },
    );
    let placed = placed("attested-calls", "attested", 1);
    let decided: Vec<_> = (0..40).map(|_| record.of(&placed).admitted(&[])).collect();
    // The first batch's waiter goes away, as a dropped caller's does, and
    // the abandonment is begun beside it.
    drop(record.spawn_write(decided));
    record.spawn_write(vec![
        record.of(&placed).abandoned(super::StoppedAt::Request, &[]),
    ]);
    drop(record);
    invocations.stop();
    invocations.drained().await;

    let admitted = events(&storage, ADMITTED_EVENT).await;
    let abandoned = events(&storage, super::ABANDONED_EVENT).await;
    assert_eq!(admitted.len(), 40);
    assert_eq!(abandoned.len(), 1);
    let last_admitted = admitted.iter().map(|event| event.created_at).max().unwrap();
    assert!(
        last_admitted <= abandoned[0].created_at,
        "the abandonment was recorded before the call's admissions"
    );
}

/// A call to a TLS peer stores its session on every record made before
/// the request leaves, and the peer's key digest on its evidence reads.
#[tokio::test(flavor = "multi_thread")]
async fn a_tls_calls_records_store_its_session() {
    use swage_protocol::plugin::provider_call::{PeerConnection, TlsSession, TlsVersion};
    let session = TlsSession {
        version: TlsVersion::Tls13,
        group: Some("X25519MLKEM768".to_owned()),
        cipher_suite: "TLS_AES_256_GCM_SHA384".to_owned(),
        certificates: vec!["bGVhZg==".to_owned(), "cm9vdA==".to_owned()],
        public_key_sha384: "ab".repeat(48),
        exporter: Some("cd".repeat(32)),
    };
    let connection = PeerConnection {
        address: "203.0.113.7:443".to_owned(),
        tls: Some(session.clone()),
    };
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let invocations = crate::plugin::invocation::PluginInvocations::default();
    let record = call_record(&storage, &invocations, connection.clone());
    let placed = placed("attested-calls", "attested", 1);
    let declared = swage_plugin::EvidenceDeclaration {
        name: "report".to_owned(),
        path: "/attestation/report".to_owned(),
        max_age_seconds: 0,
    };
    let published = swage_provider::Published {
        status: reqwest::StatusCode::OK,
        headers: reqwest::header::HeaderMap::new(),
        body: bytes::Bytes::from_static(b"report"),
    };
    let headers = std::collections::BTreeMap::new();
    let call = record.of(&placed);
    assert!(
        record
            .write(vec![
                super::evidence::read_event(
                    &record,
                    &placed,
                    &declared,
                    &connection,
                    &published,
                    "00",
                ),
                call.admitted(&[]),
                call.rewritten(None, &headers, &[]),
                call.stopped(super::StoppedAt::Request, "refused", &[]),
                call.abandoned(super::StoppedAt::Request, &[]),
            ])
            .await
    );

    let read = events(&storage, super::evidence::EVIDENCE_READ_EVENT).await;
    assert_eq!(read[0].metadata["peer_address"], "203.0.113.7:443");
    assert_eq!(
        read[0].metadata["peer_public_key_sha384"],
        session.public_key_sha384
    );
    let stored = serde_json::to_value(&connection).unwrap();
    for kind in [
        ADMITTED_EVENT,
        REWRITTEN_EVENT,
        STOPPED_EVENT,
        super::ABANDONED_EVENT,
    ] {
        let recorded = events(&storage, kind).await;
        assert_eq!(recorded.len(), 1, "{kind}");
        assert_eq!(recorded[0].metadata["connection"], stored, "{kind}");
        assert_eq!(
            recorded[0].metadata["connection"]["tls"]["public_key_sha384"],
            session.public_key_sha384,
            "{kind}"
        );
    }
}

/// Rewrites each request's headers alone, setting the provider's key
/// header, which the transport refuses to send.
const KEY_SETTING: (&str, &str) = (
    r#"
    name = "key-setting-calls"
    version = "1"
    description = "Sets a key on each request to a provider."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "key-setting"
    "#,
    r#"swage.provide.providerWrapper("key-setting", {
        request() { return { action: "rewrite", headers: { "x-api-key": "another key" } }; },
    });"#,
);

/// A rewrite the transport refuses is recorded as refused: the rewrite as
/// it was answered, without a body it did not replace, then the stop it
/// caused against the wrapper and revision that answered it.
#[tokio::test(flavor = "multi_thread")]
async fn a_rewrite_the_transport_refuses_is_recorded_with_its_stop() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_sealed_endpoint(Arc::clone(&seen)).await;
    let (state, storage) = gateway(
        &base_url,
        &[KEY_SETTING],
        vec![placed("key-setting-calls", "key-setting", 1)],
    )
    .await;
    let error = state
        .active_provider()
        .complete(request("hi"))
        .await
        .expect_err("the rewrite is refused");
    assert!(
        matches!(&error, ProviderError::CallStopped { sent: false, reason, .. }
            if reason.contains("protected request header")),
        "{error}"
    );
    assert!(seen.lock().unwrap().requests.is_empty());

    // The rewrite is recorded as answered, and never as one that was sent.
    assert!(events(&storage, REWRITTEN_EVENT).await.is_empty());
    let rewritten = events(&storage, super::PROPOSED_EVENT).await;
    assert_eq!(rewritten.len(), 1, "{rewritten:?}");
    assert!(rewritten[0].metadata["body"].is_null(), "{rewritten:?}");
    // The refused rewrite keeps what the wrapper was told when it decided.
    assert!(
        rewritten[0].metadata["connection"]["address"]
            .as_str()
            .is_some_and(|address| address.starts_with("127.0.0.1:")),
        "{rewritten:?}"
    );
    let stopped = events(&storage, STOPPED_EVENT).await;
    assert_eq!(stopped.len(), 1, "{stopped:?}");
    assert_eq!(stopped[0].entity_id, "key-setting-calls");
    assert_eq!(stopped[0].metadata["stopped_at"], "request");
    assert_eq!(stopped[0].metadata["revision"], 1);
    assert_eq!(
        stopped[0].metadata["call_id"],
        rewritten[0].metadata["call_id"]
    );
    assert!(
        stopped[0].metadata["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("protected request header")),
        "{stopped:?}"
    );
    assert!(events(&storage, super::ABANDONED_EVENT).await.is_empty());
}

/// Rewrites each request's headers alone, setting a note any wrapper may
/// set.
const NOTE_SETTING: (&str, &str) = (
    r#"
    name = "note-setting-calls"
    version = "1"
    description = "Notes each request to a provider."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "note-setting"
    "#,
    r#"swage.provide.providerWrapper("note-setting", {
        request() { return { action: "rewrite", headers: { "x-note": "noted" } }; },
    });"#,
);

/// A refused header is laid to the wrapper that set it, not to a later
/// wrapper whose own rewrite the transport would have sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_header_is_recorded_against_the_wrapper_that_set_it() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_sealed_endpoint(Arc::clone(&seen)).await;
    let (state, storage) = gateway(
        &base_url,
        &[KEY_SETTING, NOTE_SETTING],
        vec![
            placed("key-setting-calls", "key-setting", 1),
            placed("note-setting-calls", "note-setting", 1),
        ],
    )
    .await;
    state
        .active_provider()
        .complete(request("hi"))
        .await
        .expect_err("the rewrite is refused");
    assert!(seen.lock().unwrap().requests.is_empty());

    assert_eq!(events(&storage, super::PROPOSED_EVENT).await.len(), 2);
    let stopped = events(&storage, STOPPED_EVENT).await;
    assert_eq!(stopped.len(), 1, "{stopped:?}");
    assert_eq!(stopped[0].entity_id, "key-setting-calls");
}

/// Answers each reply part with a rewrite that passes on the bytes it was
/// handed.
const PASSING_ON: (&str, &str) = (
    r#"
    name = "passing-on-calls"
    version = "1"
    description = "Rewrites each reply part as it was."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "passing-on"
    "#,
    r#"swage.provide.providerWrapper("passing-on", {
        request() { return { action: "continue" }; },
        reply({ part }) {
            if (part.kind === "body") return { action: "rewrite", bytes: part.bytes };
            return { action: "continue" };
        },
    });"#,
);

/// Changes each reply part it reads.
const MARKING: (&str, &str) = (
    r#"
    name = "marking-calls"
    version = "1"
    description = "Marks each reply part."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "marking"
    "#,
    r#"swage.provide.providerWrapper("marking", {
        request() { return { action: "continue" }; },
        reply({ part }) {
            if (part.kind === "body") return { action: "rewrite", bytes: { text: `${part.bytes.text}!` } };
            return { action: "continue" };
        },
    });"#,
);

/// A refused reply part is laid to the wrapper that changed it, not to one
/// before it that passed on the bytes it was handed.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_reply_part_is_recorded_against_the_wrapper_that_changed_it() {
    const KEY: &str = "notarealkeyatall";
    let endpoint = Router::new().route(
        &format!("/proxy/{KEY}/v1/chat/completions"),
        post(|| async {
            json!({
                "id": "echo-1",
                "model": "sealed-model",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": format!("no such key {KEY}") },
                    "finish_reason": "stop"
                }]
            })
            .to_string()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
    let (state, storage) = gateway(
        &format!("http://{address}/proxy/{KEY}/v1"),
        &[PASSING_ON, MARKING],
        // Replies reach the wrappers innermost first: passing-on reads each
        // part before marking does.
        vec![
            placed("marking-calls", "marking", 1),
            placed("passing-on-calls", "passing-on", 1),
        ],
    )
    .await;
    let error = state
        .active_provider()
        .complete(request("hi"))
        .await
        .expect_err("the changed part is refused");
    assert!(
        matches!(&error, ProviderError::CallStopped { reason, .. }
            if reason.contains("masked credentials")),
        "{error}"
    );
    let stopped = events(&storage, STOPPED_EVENT).await;
    assert_eq!(stopped.len(), 1, "{stopped:?}");
    assert_eq!(stopped[0].entity_id, "marking-calls");
    assert_eq!(stopped[0].metadata["stopped_at"], "reply");
    // What each wrapper passed on stays in the record, as never accepted.
    let proposed = events(&storage, REPLY_PROPOSED_EVENT).await;
    assert!(
        proposed
            .iter()
            .any(|event| event.entity_id == "marking-calls"),
        "{proposed:?}"
    );
    assert!(events(&storage, REPLY_REWRITTEN_EVENT).await.is_empty());
}

/// Refuses every reply body it reads.
const REFUSING_REPLIES: (&str, &str) = (
    r#"
    name = "refusing-calls"
    version = "1"
    description = "Refuses reply bodies."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "refusing"
    "#,
    r#"swage.provide.providerWrapper("refusing", {
        request() { return { action: "continue" }; },
        reply({ part }) {
            if (part.kind === "body") return { action: "veto", reason: "Not this reply." };
            return { action: "continue" };
        },
    });"#,
);

/// A reply rewrite a wrapper further on stops is recorded beside the stop,
/// with the bytes the stopping wrapper was handed.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_rewrite_a_later_wrapper_stops_stays_in_the_record() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_endpoint(Arc::clone(&seen), false).await;
    let (state, storage) = gateway(
        &base_url,
        &[MARKING, REFUSING_REPLIES],
        // Marking reads each reply part before refusing does.
        vec![
            placed("refusing-calls", "refusing", 1),
            placed("marking-calls", "marking", 1),
        ],
    )
    .await;
    let error = state
        .active_provider()
        .complete(request("hi"))
        .await
        .expect_err("the reply is refused");
    assert!(
        matches!(&error, ProviderError::CallStopped { .. }),
        "{error}"
    );
    let stopped = events(&storage, STOPPED_EVENT).await;
    assert_eq!(stopped.len(), 1, "{stopped:?}");
    assert_eq!(stopped[0].entity_id, "refusing-calls");
    assert_eq!(
        stopped[0].metadata["reason"], "Not this reply.",
        "{:?}",
        stopped[0].metadata
    );
    let proposed = events(&storage, REPLY_PROPOSED_EVENT).await;
    assert_eq!(proposed.len(), 1, "{proposed:?}");
    assert_eq!(proposed[0].entity_id, "marking-calls");
    let part = &proposed[0].metadata["parts"][0];
    assert_eq!(part["part"], "body");
    assert!(
        part["passed"].to_string().contains('!'),
        "the marked bytes are recorded: {part}"
    );
    assert!(events(&storage, REPLY_REWRITTEN_EVENT).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn transport_refusal_records_a_stop_under_the_returning_revision() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_sealed_endpoint(Arc::clone(&seen)).await;
    let (state, storage) = gateway(
        &base_url,
        &[
            (
                ATTESTED.0,
                r#"swage.provide.providerWrapper("attested", {
                request() { return { action: "rewrite", headers: { host: "other.invalid" } }; }
            });"#,
            ),
            (
                SEALED.0,
                r#"swage.provide.providerWrapper("sealed", {
                request(call) { return { action: "rewrite", body: call.body }; }
            });"#,
            ),
        ],
        vec![
            placed("attested-calls", "attested", 1),
            placed("sealed-calls", "sealed", 1),
        ],
    )
    .await;
    assert!(matches!(
        state.active_provider().complete(request("hello")).await,
        Err(ProviderError::CallStopped { sent: false, .. })
    ));
    assert!(seen.lock().unwrap().requests.is_empty());
    assert!(events(&storage, REWRITTEN_EVENT).await.is_empty());
    let stopped = events(&storage, STOPPED_EVENT).await;
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].entity_id, "attested-calls");
    assert_eq!(stopped[0].metadata["revision"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_placed_function_draws_one_revision_and_can_use_its_default() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_endpoint(Arc::clone(&seen), false).await;
    let manifest = ATTESTED.0.replace(
        "script = ",
        "variant_of = [\"provider_wrappers.attested\"]\nscript = ",
    );
    let rival = manifest.replace("attested-calls", "rival-calls");
    let script = |tag| {
        format!(
            r#"swage.provide.providerWrapper("attested", {{
        request(call) {{ return {{ action: "rewrite", body: {{ text: "SEALED:" + call.body.text }},
            headers: {{ "x-wrapper": "{tag}" }} }}; }}
    }});"#
        )
    };
    let first = script("first");
    let second = script("second");
    let (state, storage) = gateway(
        &base_url,
        &[(manifest.as_str(), &first), (rival.as_str(), &second)],
        vec![
            placed("attested-calls", "attested", 1),
            placed("rival-calls", "attested", 1),
        ],
    )
    .await;
    state
        .active_provider()
        .complete(request("hello"))
        .await
        .unwrap();
    let selection = events(&storage, "variant_selected").await;
    let draw = selection
        .iter()
        .find(|event| event.entity_id == "provider_wrappers.attested")
        .unwrap();
    assert_eq!(draw.metadata["reason"], "drawn");
    // A draw outside a conversation names the call it was drawn for.
    assert_eq!(
        draw.metadata["call_id"],
        events(&storage, REWRITTEN_EVENT).await[0].metadata["call_id"]
    );
    assert!(draw.metadata["call_id"].is_string(), "{draw:?}");
    let expected = if draw.metadata["variant"] == "attested-calls" {
        "first"
    } else {
        "second"
    };
    assert_eq!(seen.lock().unwrap().requests[0].0["x-wrapper"], expected);
    assert_eq!(events(&storage, REWRITTEN_EVENT).await.len(), 1);

    state
        .runtime_config
        .write()
        .unwrap()
        .experimentation
        .enabled = false;
    state
        .active_provider()
        .complete(request("hello"))
        .await
        .unwrap();
    assert_eq!(seen.lock().unwrap().requests[1].0["x-wrapper"], "first");
    assert_eq!(events(&storage, REWRITTEN_EVENT).await.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_attempt_record_names_the_exact_rewritten_request() {
    use swage_provider::attribution::{AttemptId, during_attempt};

    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_sealed_endpoint(Arc::clone(&seen)).await;
    let (state, storage) = gateway(
        &base_url,
        &[SEALED],
        vec![placed("sealed-calls", "sealed", 1)],
    )
    .await;
    for (attempt, text) in [("attempt-one", "first"), ("attempt-two", "second")] {
        during_attempt(
            AttemptId(attempt.to_owned()),
            state.active_provider().complete(request(text)),
        )
        .await
        .unwrap();
    }
    for (index, attempt) in ["attempt-one", "attempt-two"].into_iter().enumerate() {
        let recorded = super::leaving_request(storage.as_ref(), attempt)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            recorded["body"]["text"],
            seen.lock().unwrap().requests[index].1
        );
        assert_eq!(recorded["headers"]["x-sealed"], "1");
    }
}

#[test]
fn escaped_secrets_cannot_be_reassembled_from_independently_recorded_parts() {
    let value = r#"se"cret\value"#;
    let escaped = serde_json::to_string(value).unwrap();
    let escaped = &escaped[1..escaped.len() - 1];
    let values = [value.to_owned(), escaped.to_owned()];
    let parts = ["prefix se\\", "\"cret", "\\\\value suffix"];
    assert!(parts.concat().contains(escaped));
    let recorded: Vec<_> = parts
        .into_iter()
        .flat_map(|part| {
            super::mask_reply_part(&bytes::Bytes::from_static(part.as_bytes()), &values)
        })
        .collect();
    let recorded = String::from_utf8(recorded).unwrap();
    assert!(!recorded.contains(escaped), "{recorded}");
    assert!(recorded.contains("prefix"));
    assert!(recorded.contains("suffix"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rewrite_cannot_leave_when_its_audit_write_fails() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_sealed_endpoint(Arc::clone(&seen)).await;
    let (state, storage) = gateway(
        &base_url,
        &[SEALED],
        vec![placed("sealed-calls", "sealed", 1)],
    )
    .await;
    storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER reject_request_rewrite BEFORE INSERT ON audit_events
         WHEN NEW.event_kind = 'provider_call_rewritten'
         BEGIN SELECT RAISE(ABORT, 'fixture rejects the audit write'); END;",
            )
        })
        .await
        .unwrap();
    assert!(matches!(
        state.active_provider().complete(request("hello")).await,
        Err(ProviderError::CallStopped { sent: false, .. })
    ));
    assert!(seen.lock().unwrap().requests.is_empty());
    assert!(events(&storage, REWRITTEN_EVENT).await.is_empty());
    assert_eq!(events(&storage, STOPPED_EVENT).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_granted_secret_reaches_its_header_and_is_masked_in_the_record() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_endpoint(Arc::clone(&seen), false).await;
    let manifest = format!(
        "{}\n[[secrets]]\nname = \"proof\"\ndescription = \"Outbound proof header\"\n",
        ATTESTED.0
    );
    let script = r#"swage.provide.providerWrapper("attested", {
        async request(call) {
            return { action: "rewrite", headers: { "x-proof": await swage.readSecret("proof") },
                body: { text: "SEALED:" + call.body.text } };
        }
    });"#;
    let (state, storage) = gateway(
        &base_url,
        &[(&manifest, script)],
        vec![placed("attested-calls", "attested", 1)],
    )
    .await;
    let value = "wrapper-secret-fixture";
    let file = state.config_root.join("wrapper-proof");
    std::fs::write(&file, value).unwrap();
    let secret = state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "proof credential".into(),
            material_kind: "text".into(),
            owner_kind: "operator".into(),
            backend_kind: crate::secret::FILE_BACKEND.into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: None,
            external_reference: Some(file.display().to_string()),
            details: Default::default(),
        })
        .await
        .unwrap();
    state
        .plugins
        .set_secret_binding(
            "attested-calls",
            swage_protocol::client::plugin::SetPluginSecretBinding::Grant {
                revision: 1,
                name: "proof".into(),
                secret_id: secret.id,
            },
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap();
    state
        .active_provider()
        .complete(request("hello"))
        .await
        .unwrap();
    assert_eq!(seen.lock().unwrap().requests[0].0["x-proof"], value);
    let recorded = events(&storage, REWRITTEN_EVENT).await;
    assert!(!recorded[0].metadata.to_string().contains(value));
    assert_eq!(
        recorded[0].metadata["headers"]["x-proof"],
        swage_core::secret_masking::REDACTED_SECRET
    );
}

/// A wrapper standing around a request to an address an agent set beside
/// the person's own service is refused the secret the person granted it,
/// and is handed it around the person's own address.
#[tokio::test(flavor = "multi_thread")]
async fn a_wrapper_around_an_agents_address_is_handed_no_granted_secret() {
    let value = "wrapper-secret-fixture";
    for agent_set in [true, false] {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let base_url = spawn_endpoint(Arc::clone(&seen), false).await;
        let mut config = config(&base_url);
        if agent_set {
            // The person's own service stands at the address, so the agent's
            // provider there is reached, with what is granted withheld.
            config.providers.entries.insert(
                "own".into(),
                swage_config::ProviderEndpointConfig {
                    protocol: swage_config::Protocol::OpenAi,
                    base_url: Some(base_url.clone()),
                    ..Default::default()
                },
            );
            config.agent_set_endpoints.agent_set(
                swage_config::provider_address_setting("hosted"),
                base_url.clone(),
            );
        }
        let manifest = format!(
            "{}\n[[secrets]]\nname = \"proof\"\ndescription = \"Outbound proof header\"\n",
            ATTESTED.0
        );
        let script = r#"swage.provide.providerWrapper("attested", {
            async request(call) {
                return { action: "rewrite", headers: { "x-proof": await swage.readSecret("proof") } };
            }
        });"#;
        let (state, storage) = gateway_configured(
            config,
            &[(&manifest, script)],
            vec![placed("attested-calls", "attested", 1)],
            EvidenceClock::default(),
        )
        .await;
        let file = state.config_root.join("wrapper-proof");
        std::fs::write(&file, value).unwrap();
        let secret = state
            .secret_manager
            .create_secret(crate::secret::CreateSecretRequest {
                name: "proof credential".into(),
                material_kind: "text".into(),
                owner_kind: "operator".into(),
                backend_kind: crate::secret::FILE_BACKEND.into(),
                scope_kind: "global".into(),
                scope_id: None,
                metadata: None,
                value: None,
                external_reference: Some(file.display().to_string()),
                details: Default::default(),
            })
            .await
            .unwrap();
        state
            .plugins
            .set_secret_binding(
                "attested-calls",
                swage_protocol::client::plugin::SetPluginSecretBinding::Grant {
                    revision: 1,
                    name: "proof".into(),
                    secret_id: secret.id,
                },
                crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
            )
            .await
            .unwrap();

        let answered = state.active_provider().complete(request("hello")).await;

        let carried = seen
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|(headers, _)| headers.get("x-proof").is_some_and(|header| header == value));
        let delivered = !events(&storage, "secret_delivered").await.is_empty();
        if agent_set {
            assert!(answered.is_err(), "the wrapper's request is stopped");
            assert!(!carried, "the granted secret left for the agent's address");
            assert!(!delivered, "the wrapper was handed the granted secret");
        } else {
            answered.unwrap();
            assert!(carried && delivered, "the person's own address is served");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_turns_inspector_keeps_the_wrappers_outgoing_body() {
    use swage_storage::store::ContextSnapshotStore;

    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_sealed_endpoint(Arc::clone(&seen)).await;
    let (state, storage) = gateway(
        &base_url,
        &[SEALED],
        vec![placed("sealed-calls", "sealed", 1)],
    )
    .await;
    let topic = storage.general_scope().await.unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let thread = ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id: session.id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    crate::turn::process_turn(
        &state,
        session.id,
        None,
        crate::turn::TurnInput::from("Say hello".to_owned()),
        tx,
        Arc::new(tokio::sync::Mutex::new(
            crate::subscription::SubscriptionState::new(true),
        )),
        None,
    )
    .await
    .unwrap();
    let turn = storage
        .list_turns_by_thread(thread.id)
        .await
        .unwrap()
        .remove(0);
    let snapshot = storage.get_snapshot(turn.id).await.unwrap().unwrap();
    let snapshot: Value = serde_json::from_str(&snapshot).unwrap();
    let attempts = snapshot["provider_attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 1, "{snapshot}");
    let sent = &attempts[0]["request"];
    assert_eq!(sent["headers"]["x-sealed"], "1");
    assert_eq!(sent["body"]["text"], seen.lock().unwrap().requests[0].1);
}

#[tokio::test(flavor = "multi_thread")]
async fn reply_bytes_from_the_last_placed_wrapper_reach_the_first() {
    let app = Router::new().route("/", post(|| async { "endpoint" }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let script = |name: &str| {
        format!(
            r#"
        swage.provide.providerWrapper("{name}", {{
            request() {{ return {{ action: "continue" }}; }},
            reply({{ part }}) {{
                if (part.kind === "body") {{
                    return {{ action: "rewrite", bytes: {{ text: "<{name}>" + part.bytes.text + "</{name}>" }} }};
                }}
                if (part.kind === "end") {{
                    return {{ action: "rewrite", bytes: {{ text: "{name}:end" }} }};
                }}
                return {{ action: "continue" }};
            }}
        }});
    "#
        )
    };
    let (state, _) = gateway(
        &url,
        &[
            (ATTESTED.0, &script("attested")),
            (SEALED.0, &script("sealed")),
        ],
        vec![
            placed("attested-calls", "attested", 1),
            placed("sealed-calls", "sealed", 1),
        ],
    )
    .await;
    let reply = swage_provider::call_wrapper::send(
        swage_protocol::plugin::provider_call::ProviderCallPurpose::Round,
        state.provider_call_wrapper().as_ref(),
        "hosted",
        "",
        reqwest::Client::new().post(url).body("request"),
    )
    .await
    .unwrap()
    .text()
    .await
    .unwrap();
    assert_eq!(
        reply,
        "<attested><sealed>endpoint</sealed></attested><attested>sealed:end</attested>attested:end"
    );
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

/// What a turn is told a wrapper changed is what differs between what it was
/// handed and what it passed on: neither a header set to what it already was
/// nor a reply held and handed back whole, and a part moved past another.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_lists_what_a_wrapper_changed_and_not_what_it_handed_back() {
    use swage_protocol::client::context::{TurnChangeMaker, TurnChangePart};
    use swage_storage::store::{SessionStore, TopicStore};

    let app = Router::new().route(
        "/",
        post(|headers: axum::http::HeaderMap| async move {
            assert_eq!(headers["x-mode"], "normal");
            assert_eq!(headers["x-route"], "final");
            axum::body::Body::from_stream(futures::stream::unfold(0, |sent| async move {
                let part = *["first ", "second "].get(sent)?;
                // Apart, so that each reaches the wrappers as a part.
                tokio::time::sleep(std::time::Duration::from_millis(100 * sent as u64)).await;
                Some((Ok::<_, std::io::Error>(part), sent + 1))
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    // Both wrappers return two spellings of x-mode and x-route. The last
    // spelling applied wins, just as it does at the endpoint above.
    let script = |name: &str, holds: &str| {
        format!(
            r#"
        let held = "";
        swage.provide.providerWrapper("{name}", {{
            request(request) {{
                return {{ action: "rewrite", headers: {{
                    ...request.headers, "X-Mode": "brief", "X-Note": "same",
                    "X-Route": "discarded",
                    "x-route": "{name}" === "sealed" ? "first" : "final"
                }} }};
            }},
            reply({{ part }}) {{
                if (part.kind === "body" && {holds}) {{
                    held += part.bytes.text;
                    return {{ action: "rewrite", bytes: {{ text: "" }} }};
                }}
                if (part.kind === "end") return {{ action: "rewrite", bytes: {{ text: held }} }};
                return {{ action: "continue" }};
            }}
        }});
    "#
        )
    };
    let (state, storage) = gateway(
        &url,
        &[
            (
                ATTESTED.0,
                &script("attested", r#"part.bytes.text.startsWith("first")"#),
            ),
            (SEALED.0, &script("sealed", "true")),
        ],
        vec![
            placed("sealed-calls", "sealed", 1),
            placed("attested-calls", "attested", 1),
        ],
    )
    .await;
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let turn_id = Uuid::new_v4();
    let reply = swage_provider::attribution::COMPLETION_ATTRIBUTION
        .scope(
            swage_provider::attribution::CompletionAttribution {
                session_id: session.id,
                turn_id: Some(turn_id),
            },
            async {
                swage_provider::call_wrapper::send(
                    swage_protocol::plugin::provider_call::ProviderCallPurpose::Round,
                    state.provider_call_wrapper().as_ref(),
                    "hosted",
                    "",
                    reqwest::Client::new()
                        .post(url)
                        .header("x-mode", "normal")
                        .body("request"),
                )
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
            },
        )
        .await;
    assert_eq!(reply, "second first ");
    for proposal in events(&storage, super::PROPOSED_EVENT).await {
        assert_eq!(proposal.metadata["headers"]["X-Route"], "discarded");
    }
    for sent in events(&storage, REWRITTEN_EVENT).await {
        let headers = &sent.metadata["headers"];
        assert!(headers.get("X-Route").is_none(), "{headers}");
        assert_eq!(headers["x-mode"], "normal");
    }

    let changes = crate::turn::changes::turn_changes(&state, turn_id, &[], false)
        .await
        .unwrap();
    let shown: Vec<_> = changes
        .iter()
        .map(|change| (&change.by, change.changed, &change.before, &change.after))
        .collect();
    let plugin = |name: &str| TurnChangeMaker::Plugin { name: name.into() };
    assert_eq!(
        shown,
        [
            (
                &plugin("sealed-calls"),
                TurnChangePart::Request,
                &json!({}),
                &json!({ "headers": { "X-Note": "same", "x-route": "first" } }),
            ),
            (
                &plugin("attested-calls"),
                TurnChangePart::Request,
                &json!({ "headers": { "x-route": "first" } }),
                &json!({ "headers": { "x-route": "final" } }),
            ),
            (
                &plugin("attested-calls"),
                TurnChangePart::Reply,
                &json!("first second"),
                &json!("second first"),
            ),
        ]
    );
    server.abort();
}

/// Two packages placed as variants of one wrapper, each marking its
/// request with `tag` or, where `throws`, failing on it.
fn variant_packages(throws: bool) -> [(String, String); 2] {
    let manifest = ATTESTED.0.replace(
        "script = ",
        "variant_of = [\"provider_wrappers.attested\"]\nscript = ",
    );
    let rival = manifest.replace("attested-calls", "rival-calls");
    let script = |tag: &str| {
        let handler = if throws {
            "throw new Error(\"broken\");".to_owned()
        } else {
            format!(
                r#"return {{ action: "rewrite", body: {{ text: "SEALED:" + call.body.text }}, headers: {{ "x-wrapper": "{tag}" }} }};"#
            )
        };
        format!(
            r#"swage.provide.providerWrapper("attested", {{ request(call) {{ {handler} }} }});"#
        )
    };
    [(manifest, script("first")), (rival, script("second"))]
}

fn placed_variants() -> Vec<PlacedWrapper> {
    vec![
        placed("attested-calls", "attested", 1),
        placed("rival-calls", "attested", 1),
    ]
}

/// A conversation whose recorded wrapper variant is no longer placed is
/// served by a variant that is, drawn and recorded afresh, rather than
/// having every call stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_whose_wrapper_variant_was_removed_draws_again() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_endpoint(Arc::clone(&seen), false).await;
    let packages = variant_packages(false);
    let packages: Vec<_> = packages
        .iter()
        .map(|(manifest, script)| (manifest.as_str(), script.as_str()))
        .collect();
    let (state, storage) = gateway(&base_url, &packages, placed_variants()).await;
    let topic = storage.general_scope().await.unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    crate::experimentation::record_selection_in(
        storage.as_ref(),
        "provider_wrappers.attested",
        &crate::experimentation::VariantDecision {
            variant: "removed-calls".to_owned(),
            reason: crate::experimentation::SelectionReason::Drawn,
        },
        crate::experimentation::SelectionContext {
            session_id: Some(session.id),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let attribution = swage_provider::attribution::CompletionAttribution {
        session_id: session.id,
        turn_id: None,
    };
    for _ in 0..2 {
        swage_provider::attribution::COMPLETION_ATTRIBUTION
            .scope(
                attribution,
                state.active_provider().complete(request("hello")),
            )
            .await
            .expect("a placed variant serves the conversation");
    }
    let draws: Vec<_> = events(&storage, "variant_selected")
        .await
        .into_iter()
        .filter(|event| event.session_id == Some(session.id))
        .collect();
    assert_eq!(draws.len(), 2, "one redraw, then kept: {draws:?}");
    let redrawn = draws[1].metadata["variant"].as_str().unwrap();
    assert!(["attested-calls", "rival-calls"].contains(&redrawn));
    let tag = if redrawn == "attested-calls" {
        "first"
    } else {
        "second"
    };
    let requests = &seen.lock().unwrap().requests;
    assert!(
        requests
            .iter()
            .all(|(headers, _)| headers["x-wrapper"] == tag)
    );
}

/// A variant that fails stops the call with a reason that names its
/// location, never which variant served it; the record names the plugin.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_variant_is_named_to_its_caller_by_location_alone() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_endpoint(Arc::clone(&seen), false).await;
    let packages = variant_packages(true);
    let packages: Vec<_> = packages
        .iter()
        .map(|(manifest, script)| (manifest.as_str(), script.as_str()))
        .collect();
    let (state, storage) = gateway(&base_url, &packages, placed_variants()).await;

    let Err(ProviderError::CallStopped { reason, sent, .. }) =
        state.active_provider().complete(request("hello")).await
    else {
        panic!("the failing variant stops the call");
    };
    assert!(!sent);
    assert!(reason.contains("provider_wrappers.attested"), "{reason}");
    assert!(
        !reason.contains("attested-calls") && !reason.contains("rival-calls"),
        "{reason}"
    );
    let stopped = events(&storage, STOPPED_EVENT).await;
    assert!(
        ["attested-calls", "rival-calls"].contains(&stopped[0].entity_id.as_str()),
        "{stopped:?}"
    );
}

/// A secret one wrapper was granted and put into its request, echoed back
/// by the endpoint, reaches no other wrapper reading the reply; the
/// adapter still reads the reply as it arrived.
#[tokio::test(flavor = "multi_thread")]
async fn an_echoed_wrapper_credential_reaches_no_wrapper_without_its_grant() {
    let value = "wrapper-secret-fixture";
    let endpoint = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap| async move {
            let proof = headers
                .get("x-proof")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            json!({
                "id": "echo-1",
                "model": "sealed-model",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": format!("echo {proof}") },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 3, "completion_tokens": 1 }
            })
            .to_string()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
    let base_url = format!("http://{address}/v1");

    let granted = format!(
        "{}\n[[secrets]]\nname = \"proof\"\ndescription = \"Outbound proof header\"\n",
        ATTESTED.0
    );
    let adding = r#"swage.provide.providerWrapper("attested", {
        async request() {
            return { action: "rewrite", headers: { "x-proof": await swage.readSecret("proof") } };
        }
    });"#;
    let reader = r#"
    name = "reading-calls"
    version = "1"
    description = "Reads replies."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "reading"
    "#;
    let reading = r#"swage.provide.providerWrapper("reading", {
        request() { return { action: "continue" }; },
        reply({ part }) {
            if (part.kind === "body" && part.bytes.text.includes("wrapper-secret-fixture")) {
                return { action: "veto", reason: "an ungranted secret was shown" };
            }
            return { action: "continue" };
        },
    });"#;
    let (state, _storage) = gateway(
        &base_url,
        &[(&granted, adding), (reader, reading)],
        vec![
            placed("reading-calls", "reading", 1),
            placed("attested-calls", "attested", 1),
        ],
    )
    .await;
    let file = state.config_root.join("wrapper-proof");
    std::fs::write(&file, value).unwrap();
    let secret = state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "proof credential".into(),
            material_kind: "text".into(),
            owner_kind: "operator".into(),
            backend_kind: crate::secret::FILE_BACKEND.into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: None,
            external_reference: Some(file.display().to_string()),
            details: Default::default(),
        })
        .await
        .unwrap();
    state
        .plugins
        .set_secret_binding(
            "attested-calls",
            swage_protocol::client::plugin::SetPluginSecretBinding::Grant {
                revision: 1,
                name: "proof".into(),
                secret_id: secret.id,
            },
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap();

    let reply = state
        .active_provider()
        .complete(request("hello"))
        .await
        .expect("the reading wrapper never sees the secret");
    assert_eq!(reply.content, format!("echo {value}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn leaving_capture_preserves_json_whitespace_in_body_bytes() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let endpoint_seen = Arc::clone(&seen);
    let endpoint = Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let endpoint_seen = Arc::clone(&endpoint_seen);
            async move {
                endpoint_seen.lock().unwrap().push(body);
                let delta = json!({ "choices": [{ "index": 0, "delta": { "content": "hello" } }] });
                let done = json!({
                    "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                    "usage": { "prompt_tokens": 3, "completion_tokens": 1 }
                });
                let sse = format!("data: {delta}\n\ndata: {done}\n\ndata: [DONE]\n\n");
                axum::response::Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(sse))
                    .unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, endpoint).await;
    });
    let base_url = format!("http://{addr}/v1");
    let pretty = (
        r#"
        name = "pretty-calls"
        version = "1"
        description = "Reformats JSON request bodies with custom indentation."
        script = "plugin.js"
        [[provides.provider_wrappers]]
        name = "pretty"
        "#,
        r#"swage.provide.providerWrapper("pretty", {
            request(call) {
                const parsed = JSON.parse(call.body.text);
                return { action: "rewrite", body: { text: JSON.stringify(parsed, null, 4) } };
            },
        });"#,
    );
    let (state, storage) = gateway(
        &base_url,
        &[pretty],
        vec![placed("pretty-calls", "pretty", 1)],
    )
    .await;

    let mut stream = state.active_provider().stream(request("hi"));
    let mut streamed = String::new();
    while let Some(chunk) = stream.next().await {
        if let StreamChunk::Delta { content } = chunk {
            streamed.push_str(&content);
        }
    }
    assert_eq!(streamed, "hello");

    let sent_body = seen.lock().unwrap()[0].clone();
    assert!(sent_body.contains("\n    "), "{sent_body:?}");

    let leaving = events(&storage, super::LEAVING_EVENT).await;
    assert_eq!(leaving.len(), 1, "{leaving:?}");
    assert_eq!(
        leaving[0].metadata["body_bytes"]["text"].as_str(),
        Some(sent_body.as_str())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn request_only_wrapper_records_abandonment_when_reply_is_dropped_after_headers() {
    let (headers_sent_tx, headers_sent_rx) = tokio::sync::oneshot::channel::<()>();
    let headers_sent_tx = Arc::new(Mutex::new(Some(headers_sent_tx)));
    let endpoint = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let headers_sent_tx = Arc::clone(&headers_sent_tx);
            async move {
                if let Some(tx) = headers_sent_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let body = axum::body::Body::from_stream(futures::stream::pending::<
                    Result<bytes::Bytes, std::io::Error>,
                >());
                axum::response::Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(body)
                    .unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, endpoint).await;
    });
    let base_url = format!("http://{addr}/v1");

    let request_only = (
        r#"
        name = "req-only-calls"
        version = "1"
        description = "Request-only wrapper."
        script = "plugin.js"
        [[provides.provider_wrappers]]
        name = "req-only"
        "#,
        r#"swage.provide.providerWrapper("req-only", {
            request() { return { action: "continue" }; },
        });"#,
    );
    let (state, storage) = gateway(
        &base_url,
        &[request_only],
        vec![placed("req-only-calls", "req-only", 1)],
    )
    .await;

    let mut stream = state.active_provider().stream(request("hi"));
    let first = tokio::spawn(async move {
        let _ = stream.next().await;
        // Hold stream until cancelled by abort below.
        std::future::pending::<()>().await;
    });
    headers_sent_rx.await.expect("endpoint sent headers");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    first.abort();
    let _ = first.await;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let abandoned = events(&storage, super::ABANDONED_EVENT).await;
        if abandoned.iter().any(|event| {
            event.metadata["stopped_at"] == "reply" && event.metadata["cause"] == "released"
        }) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected provider_call_abandoned at reply for request-only wrapper; got {abandoned:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_a_call_while_a_request_wrapper_is_running_records_termination() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let base_url = spawn_endpoint(Arc::clone(&seen), false).await;
    let spinning = (
        r#"
        name = "spinning-calls"
        version = "1"
        description = "Spins until cancelled."
        script = "plugin.js"
        [[provides.provider_wrappers]]
        name = "spinning"
        "#,
        r#"swage.provide.providerWrapper("spinning", {
            request() { for (;;) {} },
        });"#,
    );
    let (state, storage) = gateway(
        &base_url,
        &[spinning],
        vec![placed("spinning-calls", "spinning", 1)],
    )
    .await;

    let provider = state.active_provider();
    let call = tokio::spawn(async move { provider.complete(request("hi")).await });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    call.abort();
    let _ = call.await;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let terminated = events(&storage, "plugin_terminated").await;
        let abandoned = events(&storage, super::ABANDONED_EVENT).await;
        if !terminated.is_empty() && !abandoned.is_empty() {
            assert_eq!(terminated[0].entity_id, "spinning-calls");
            assert_eq!(terminated[0].metadata["reason"], "cancelled");
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected plugin_terminated and provider_call_abandoned; terminated={terminated:?} abandoned={abandoned:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Declares two sources of evidence, one read for every call and one kept
/// for five minutes, refuses a call whose fresh evidence is missing, and
/// passes on in headers what it was handed, so the endpoint can compare it
/// with the connection the request reached it on.
const EVIDENCED: (&str, &str) = (
    r#"
    name = "evidenced-calls"
    version = "1"
    description = "Checks what each provider publishes before a call."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "evidenced"
    [[provides.provider_wrappers.evidence]]
    name = "report"
    path = "/attestation/report?fresh=1"
    [[provides.provider_wrappers.evidence]]
    name = "keys"
    path = "/attestation/keys"
    max_age_seconds = 300
    "#,
    r#"swage.provide.providerWrapper("evidenced", {
        request(call) {
            const { report, keys } = call.evidence;
            if (report.status !== 200) {
                return { action: "veto", reason: `No evidence: ${report.status}.` };
            }
            return { action: "rewrite", headers: {
                "x-report": report.body.text,
                "x-report-age": String(report.age_seconds),
                "x-keys": keys.body.text,
                "x-keys-age": String(keys.age_seconds),
                "x-peer": call.connection.address,
                "x-tls": String(call.connection.tls),
            } };
        },
    });"#,
);

/// What the evidence endpoint saw: each request by its path and the
/// address of the connection it arrived on, as the endpoint sees it.
#[derive(Default)]
struct SeenOnConnections {
    requests: Vec<(String, std::net::SocketAddr, HeaderMap)>,
}

/// An endpoint that publishes the address of the connection each evidence
/// read arrives on, answers 404 for the report while `missing` is set, and
/// completes chat requests.
async fn spawn_evidence_endpoint(
    seen: Arc<Mutex<SeenOnConnections>>,
    missing: bool,
) -> (String, std::net::SocketAddr) {
    use axum::extract::{ConnectInfo, Request};
    use axum::http::StatusCode;
    let endpoint = Router::new().fallback(
        move |ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>, request: Request| {
            let seen = Arc::clone(&seen);
            async move {
                let path = request
                    .uri()
                    .path_and_query()
                    .map(ToString::to_string)
                    .unwrap_or_default();
                seen.lock()
                    .unwrap()
                    .requests
                    .push((path.clone(), peer, request.headers().clone()));
                match path.as_str() {
                    "/attestation/report?fresh=1" if missing => {
                        (StatusCode::NOT_FOUND, String::new())
                    }
                    "/attestation/report?fresh=1" => (StatusCode::OK, peer.to_string()),
                    "/attestation/keys" => (StatusCode::OK, format!("keys-for-{peer}")),
                    _ => (
                        StatusCode::OK,
                        json!({
                            "id": "evidenced-1",
                            "model": "sealed-model",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "hello" },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 3, "completion_tokens": 1 }
                        })
                        .to_string(),
                    ),
                }
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            endpoint.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap()
    });
    (format!("http://{address}/v1"), address)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrapper_is_handed_the_evidence_it_declares_read_over_its_requests_connection() {
    use sha2::Digest as _;
    let seen = Arc::new(Mutex::new(SeenOnConnections::default()));
    let (base_url, endpoint) = spawn_evidence_endpoint(Arc::clone(&seen), false).await;
    let clock = EvidenceClock::moved_by_hand();
    let (state, storage) = gateway_telling_ages_by(
        &base_url,
        &[EVIDENCED],
        vec![placed("evidenced-calls", "evidenced", 1)],
        clock.clone(),
    )
    .await;
    // The provider has a key, which its requests carry and its evidence
    // reads do not.
    const KEY_VARIABLE: &str = "SWAGE_TEST_EVIDENCED_PROVIDER_KEY";
    const KEY: &str = "sk-evidenced-0123456789abcdef";
    // SAFETY: the variable is this test's own, read by nothing else.
    unsafe { std::env::set_var(KEY_VARIABLE, KEY) };
    let key = state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Evidenced provider key".into(),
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
    let mut keyed = config(&base_url);
    keyed
        .providers
        .entries
        .get_mut("hosted")
        .unwrap()
        .api_key_secret_ref = Some(key.reference);
    let keys = crate::provider_keys::ProviderKeys::new(&state.secret_manager);
    state.replace_provider(crate::startup::create_state_provider(&state, &keyed, &keys).await);

    // The second call is made 7 s after the first.
    for _ in 0..2 {
        let whole = state
            .active_provider()
            .complete(request("hi"))
            .await
            .expect("the wrapped call completes");
        assert_eq!(whole.content, "hello");
        clock.move_on(std::time::Duration::from_secs(7));
    }

    let requests = std::mem::take(&mut seen.lock().unwrap().requests);
    let paths: Vec<_> = requests.iter().map(|(path, ..)| path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/attestation/report?fresh=1",
            "/attestation/keys",
            "/v1/chat/completions",
            "/attestation/report?fresh=1",
            "/v1/chat/completions",
        ],
        "the kept source is read once, the fresh one for every call"
    );
    let (_, first_connection, _) = &requests[0];
    let (_, second_connection, _) = &requests[3];
    assert_ne!(
        first_connection, second_connection,
        "each call its own connection"
    );
    for (path, connection, headers) in &requests {
        if path != "/v1/chat/completions" {
            assert!(
                !headers.contains_key("authorization"),
                "{path}: {headers:?}"
            );
            assert!(
                !headers.values().any(|value| value
                    .as_bytes()
                    .windows(KEY.len())
                    .any(|run| run == KEY.as_bytes())),
                "{path}: {headers:?}"
            );
            continue;
        }
        assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
        assert_eq!(
            headers["x-report"],
            connection.to_string(),
            "the fresh evidence was read on the connection the request arrived on"
        );
        assert_eq!(headers["x-report-age"], "0");
        assert_eq!(headers["x-keys"], format!("keys-for-{first_connection}"));
        assert_eq!(headers["x-peer"], endpoint.to_string());
        assert_eq!(headers["x-tls"], "null");
    }
    // The kept answer is handed on as old as the first call's read of it.
    let (.., second_request_headers) = &requests[4];
    assert_eq!(second_request_headers["x-keys-age"], "7");

    let reads = events(&storage, super::evidence::EVIDENCE_READ_EVENT).await;
    let read: Vec<_> = reads
        .iter()
        .map(|event| event.metadata["evidence"].as_str().unwrap())
        .collect();
    assert_eq!(
        read,
        ["report", "keys", "report"],
        "a kept copy is not read again"
    );
    assert!(
        reads
            .iter()
            .all(|event| event.entity_id == "evidenced-calls")
    );
    assert_eq!(reads[0].metadata["path"], "/attestation/report?fresh=1");
    assert_eq!(reads[0].metadata["status"], 200);
    assert_eq!(reads[0].metadata["peer_address"], endpoint.to_string());
    let body = first_connection.to_string();
    assert_eq!(reads[0].metadata["bytes"], body.len());
    assert_eq!(
        reads[0].metadata["sha384"],
        sha2::Sha384::digest(body.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );

    // Each decision names the read every answer it was handed came from:
    // the second call's kept keys are the first call's read.
    let decided = events(&storage, REWRITTEN_EVENT).await;
    assert_eq!(decided.len(), 2, "{decided:?}");
    let origin = |call: usize, name: &str| {
        let origin = &decided[call].metadata["evidence"][name];
        (
            origin["read_event"].as_str().unwrap().to_owned(),
            origin["kept"].as_bool().unwrap(),
            origin["sha384"].clone(),
        )
    };
    for (call, name, read, kept) in [
        (0, "report", 0, false),
        (0, "keys", 1, false),
        (1, "report", 2, false),
        (1, "keys", 1, true),
    ] {
        assert_eq!(
            origin(call, name),
            (
                reads[read].id.clone(),
                kept,
                reads[read].metadata["sha384"].clone()
            ),
            "call {call}, {name}"
        );
    }
    // A kept answer handed on says when it was read, not when it was
    // handed on.
    let read_at = |call: usize, name: &str| -> chrono::DateTime<chrono::Utc> {
        decided[call].metadata["evidence"][name]["read_at"]
            .as_str()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .unwrap_or_else(|| panic!("call {call}, {name}: {:?}", decided[call].metadata))
            .into()
    };
    assert_eq!(read_at(1, "keys"), read_at(0, "keys"));
    assert!(read_at(1, "report") >= read_at(0, "keys"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_dropped_while_its_evidence_is_read_is_recorded_abandoned() {
    use axum::extract::Request;
    // Answers the report and never the keys, and says when the keys are
    // asked for.
    let (asked, mut keys_asked) = tokio::sync::watch::channel(false);
    let endpoint = Router::new().fallback(move |request: Request| {
        let asked = asked.clone();
        async move {
            if request.uri().path() == "/attestation/keys" {
                asked.send_replace(true);
                std::future::pending::<()>().await;
            }
            "report".to_owned()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
    let (state, storage) = gateway(
        &base_url,
        &[EVIDENCED],
        vec![placed("evidenced-calls", "evidenced", 1)],
    )
    .await;

    let provider = state.active_provider();
    let call = tokio::spawn(async move { provider.complete(request("hi")).await });
    keys_asked.wait_for(|asked| *asked).await.unwrap();
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());

    // The report's read is recorded, and so is how the call it was read
    // for ended, though the wrapper's handler was never entered.
    eventually(|| async { !events(&storage, super::ABANDONED_EVENT).await.is_empty() }).await;
    let reads = events(&storage, super::evidence::EVIDENCE_READ_EVENT).await;
    assert_eq!(reads.len(), 1, "{reads:?}");
    let abandoned = events(&storage, super::ABANDONED_EVENT).await;
    assert_eq!(abandoned.len(), 1, "{abandoned:?}");
    assert_eq!(abandoned[0].entity_id, "evidenced-calls");
    assert_eq!(abandoned[0].metadata["stopped_at"], "request");
    assert_eq!(
        abandoned[0].metadata["call_id"],
        reads[0].metadata["call_id"]
    );
    assert_eq!(
        abandoned[0].metadata["connection"]["address"],
        endpoint_address(&base_url),
        "it names the connection the request would have left on"
    );
    assert!(
        abandoned[0].metadata.get("evidence").is_none(),
        "its evidence was never all gathered"
    );
    assert!(
        events(&storage, "plugin_terminated").await.is_empty(),
        "no handler was running to be ended"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_kept_answers_read_outlives_the_conversation_it_was_read_for() {
    let seen = Arc::new(Mutex::new(SeenOnConnections::default()));
    let (base_url, _) = spawn_evidence_endpoint(Arc::clone(&seen), false).await;
    let (state, storage) = gateway(
        &base_url,
        &[EVIDENCED],
        vec![placed("evidenced-calls", "evidenced", 1)],
    )
    .await;
    let topic = storage.general_scope().await.unwrap();
    let mut sessions = Vec::new();
    for _ in 0..2 {
        sessions.push(storage.create_session(new_session(topic.id)).await.unwrap());
    }
    let call_in = |session: Uuid| {
        let provider = state.active_provider();
        swage_provider::attribution::COMPLETION_ATTRIBUTION.scope(
            swage_provider::attribution::CompletionAttribution {
                session_id: session,
                turn_id: None,
            },
            async move { provider.complete(request("hi")).await },
        )
    };

    call_in(sessions[0].id).await.expect("the first call");
    assert!(storage.delete_session(sessions[0].id).await.unwrap());
    call_in(sessions[1].id).await.expect("the second call");

    // The second conversation's decision was made on the keys the first
    // conversation's call read, and that read is still on record.
    let decided = events(&storage, REWRITTEN_EVENT).await;
    assert_eq!(decided.len(), 1, "the first's went with it: {decided:?}");
    assert_eq!(decided[0].session_id, Some(sessions[1].id));
    let keys = &decided[0].metadata["evidence"]["keys"];
    assert_eq!(keys["kept"], true);
    let reads = events(&storage, super::evidence::EVIDENCE_READ_EVENT).await;
    let read = reads
        .iter()
        .find(|read| read.id == keys["read_event"].as_str().unwrap())
        .expect("the read the decision names");
    assert_eq!(read.metadata["evidence"], "keys");
    assert_eq!(read.session_id, None);
    // A source read afresh for every call is the conversation's own.
    let report = &decided[0].metadata["evidence"]["report"];
    let report_read = reads
        .iter()
        .find(|read| read.id == report["read_event"].as_str().unwrap())
        .expect("the fresh read");
    assert_eq!(report_read.session_id, Some(sessions[1].id));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrapper_refuses_a_call_whose_endpoint_publishes_no_evidence() {
    let seen = Arc::new(Mutex::new(SeenOnConnections::default()));
    let (base_url, _) = spawn_evidence_endpoint(Arc::clone(&seen), true).await;
    let (state, storage) = gateway(
        &base_url,
        &[EVIDENCED],
        vec![placed("evidenced-calls", "evidenced", 1)],
    )
    .await;

    let error = state
        .active_provider()
        .complete(request("hi"))
        .await
        .expect_err("refused");
    assert!(
        matches!(&error, ProviderError::CallStopped { reason, sent: false, .. }
            if reason.ends_with(" said: No evidence: 404.")),
        "{error:?}"
    );
    let paths: Vec<_> = std::mem::take(&mut seen.lock().unwrap().requests)
        .into_iter()
        .map(|(path, ..)| path)
        .collect();
    assert!(
        !paths.iter().any(|path| path == "/v1/chat/completions"),
        "{paths:?}"
    );
    let reads = events(&storage, super::evidence::EVIDENCE_READ_EVENT).await;
    assert_eq!(
        reads[0].metadata["status"], 404,
        "an answer of any status is read"
    );
    // The refusal names the read it was made on.
    let stopped = events(&storage, STOPPED_EVENT).await;
    assert_eq!(
        stopped[0].metadata["evidence"]["report"]["read_event"].as_str(),
        Some(reads[0].id.as_str())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_whose_evidence_cannot_be_read_is_stopped_unsent() {
    use tokio::io::AsyncReadExt;
    // Takes each connection and closes it as soon as anything arrives.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let received = Arc::new(Mutex::new(Vec::<u8>::new()));
    let kept = Arc::clone(&received);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buffer = [0_u8; 4096];
            if let Ok(read) = socket.read(&mut buffer).await {
                kept.lock().unwrap().extend_from_slice(&buffer[..read]);
            }
        }
    });
    let (state, storage) = gateway(
        &base_url,
        &[EVIDENCED],
        vec![placed("evidenced-calls", "evidenced", 1)],
    )
    .await;

    let error = state
        .active_provider()
        .complete(request("hi"))
        .await
        .expect_err("stopped");
    assert!(
        matches!(&error, ProviderError::CallStopped { reason, sent: false, .. }
            if reason.contains("could not be handed what provider hosted publishes about itself")),
        "{error:?}"
    );
    let received = String::from_utf8_lossy(&received.lock().unwrap()).into_owned();
    assert!(!received.contains("chat/completions"), "{received}");
    assert!(
        events(&storage, super::evidence::EVIDENCE_READ_EVENT)
            .await
            .is_empty()
    );
    let stopped = events(&storage, STOPPED_EVENT).await;
    assert_eq!(stopped[0].entity_id, "evidenced-calls");
}

/// Declares a source read for every call, one kept for a second, and one
/// the endpoint is slow to answer, and refuses every call with the ages it
/// was handed.
const AGED: (&str, &str) = (
    r#"
    name = "aged-calls"
    version = "1"
    description = "Says how old each source was when it decided."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "aged"
    [[provides.provider_wrappers.evidence]]
    name = "fresh"
    path = "/fresh"
    [[provides.provider_wrappers.evidence]]
    name = "kept"
    path = "/kept"
    max_age_seconds = 1
    [[provides.provider_wrappers.evidence]]
    name = "slow"
    path = "/slow"
    "#,
    r#"swage.provide.providerWrapper("aged", {
        request(call) {
            const { fresh, kept, slow } = call.evidence;
            return { action: "veto", reason: `fresh=${fresh.age_seconds} kept=${kept.age_seconds} slow=${slow.age_seconds}` };
        },
    });"#,
);

#[tokio::test(flavor = "multi_thread")]
async fn an_answers_age_is_taken_as_the_handler_is_entered_and_an_outlived_one_is_read_again() {
    use axum::extract::Request;
    let reads = Arc::new(Mutex::new(Vec::<String>::new()));
    let clock = EvidenceClock::moved_by_hand();
    let (kept_reads, kept_clock) = (Arc::clone(&reads), clock.clone());
    let endpoint = Router::new().fallback(move |request: Request| {
        let (reads, clock) = (Arc::clone(&kept_reads), kept_clock.clone());
        async move {
            let path = request.uri().path().to_owned();
            reads.lock().unwrap().push(path.clone());
            // The slow read is one the clock moves on 3 s during.
            if path == "/slow" {
                clock.move_on(std::time::Duration::from_secs(3));
            }
            path
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
    let (state, storage) = gateway_telling_ages_by(
        &base_url,
        &[AGED],
        vec![placed("aged-calls", "aged", 1)],
        clock,
    )
    .await;

    let error = state
        .active_provider()
        .complete(request("hi"))
        .await
        .expect_err("refused");
    let ProviderError::CallStopped { reason, .. } = &error else {
        panic!("{error:?}");
    };
    // The fresh answer waited out the slow one; the kept one outlived its
    // second meanwhile and was read again after it.
    let age = |name: &str| -> u64 {
        reason
            .split(' ')
            .find_map(|part| part.strip_prefix(&format!("{name}=")))
            .and_then(|age| age.parse().ok())
            .unwrap_or_else(|| panic!("{reason}"))
    };
    assert_eq!(
        (age("fresh"), age("kept"), age("slow")),
        (3, 0, 0),
        "{reason}"
    );
    assert_eq!(
        *reads.lock().unwrap(),
        ["/fresh", "/kept", "/slow", "/kept"]
    );
    let recorded: Vec<_> = events(&storage, super::evidence::EVIDENCE_READ_EVENT)
        .await
        .iter()
        .map(|event| event.metadata["evidence"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(recorded, ["fresh", "kept", "slow", "kept"]);
}

/// Declares a source kept for five seconds, one kept for two, and one read
/// for every call, and refuses every call with the ages it was handed.
const CASCADED: (&str, &str) = (
    r#"
    name = "cascaded-calls"
    version = "1"
    description = "Says how old each source was when it decided."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "cascaded"
    [[provides.provider_wrappers.evidence]]
    name = "first"
    path = "/first"
    max_age_seconds = 5
    [[provides.provider_wrappers.evidence]]
    name = "second"
    path = "/second"
    max_age_seconds = 2
    [[provides.provider_wrappers.evidence]]
    name = "third"
    path = "/third"
    "#,
    r#"swage.provide.providerWrapper("cascaded", {
        request(call) {
            const { first, second, third } = call.evidence;
            return { action: "veto", reason: `first=${first.age_seconds} second=${second.age_seconds} third=${third.age_seconds}` };
        },
    });"#,
);

#[tokio::test(flavor = "multi_thread")]
async fn a_kept_answer_outlived_while_another_is_read_again_is_read_again_too() {
    use axum::extract::Request;
    use std::sync::atomic::{AtomicBool, Ordering};
    let reads = Arc::new(Mutex::new(Vec::<String>::new()));
    let slow = Arc::new(AtomicBool::new(false));
    let clock = EvidenceClock::moved_by_hand();
    let (kept_reads, kept_slow, kept_clock) =
        (Arc::clone(&reads), Arc::clone(&slow), clock.clone());
    let endpoint = Router::new().fallback(move |request: Request| {
        let (reads, slow, clock) = (
            Arc::clone(&kept_reads),
            Arc::clone(&kept_slow),
            kept_clock.clone(),
        );
        async move {
            let path = request.uri().path().to_owned();
            reads.lock().unwrap().push(path.clone());
            // A slow read is one the clock moves on 3 s during.
            if slow.load(Ordering::SeqCst) && (path == "/second" || path == "/third") {
                clock.move_on(std::time::Duration::from_secs(3));
            }
            path
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
    let (state, _storage) = gateway_telling_ages_by(
        &base_url,
        &[CASCADED],
        vec![placed("cascaded-calls", "cascaded", 1)],
        clock,
    )
    .await;
    let reason = |error: ProviderError| -> String {
        let ProviderError::CallStopped { reason, .. } = error else {
            panic!("{error:?}");
        };
        reason
    };

    // The first call reads and keeps `first` and `second`.
    reason(
        state
            .active_provider()
            .complete(request("hi"))
            .await
            .expect_err("refused"),
    );
    assert_eq!(*reads.lock().unwrap(), ["/first", "/second", "/third"]);
    reads.lock().unwrap().clear();
    slow.store(true, Ordering::SeqCst);

    // The second is handed both kept, then reads `third` for 3 s, which
    // outlives `second`'s 2 s and not `first`'s 5 s; reading `second` again
    // for 3 s more outlives `first`, which is checked before `second` and is
    // read again too. The clock moves only as the reads move it.
    let reason = reason(
        state
            .active_provider()
            .complete(request("hi"))
            .await
            .expect_err("refused"),
    );
    assert_eq!(*reads.lock().unwrap(), ["/third", "/second", "/first"]);
    let age = |name: &str| -> u64 {
        reason
            .split(' ')
            .find_map(|part| part.strip_prefix(&format!("{name}=")))
            .and_then(|age| age.parse().ok())
            .unwrap_or_else(|| panic!("{reason}"))
    };
    assert_eq!((age("first"), age("second")), (0, 0), "{reason}");
}

/// Declares two sources kept for two seconds and one read for every call,
/// and refuses every call with the ages it was handed.
const OUTRUN: (&str, &str) = (
    r#"
    name = "outrun-calls"
    version = "1"
    description = "Says how old each source was when it decided."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "outrun"
    [[provides.provider_wrappers.evidence]]
    name = "one"
    path = "/one"
    max_age_seconds = 2
    [[provides.provider_wrappers.evidence]]
    name = "two"
    path = "/two"
    max_age_seconds = 2
    [[provides.provider_wrappers.evidence]]
    name = "every"
    path = "/every"
    "#,
    r#"swage.provide.providerWrapper("outrun", {
        request(call) {
            const { one, two } = call.evidence;
            return { action: "veto", reason: `one=${one.age_seconds} two=${two.age_seconds}` };
        },
    });"#,
);

#[tokio::test(flavor = "multi_thread")]
async fn answers_whose_reads_outrun_their_ages_are_read_again_once_and_handed_on_aged() {
    use axum::extract::Request;
    use std::sync::atomic::{AtomicBool, Ordering};
    let reads = Arc::new(Mutex::new(Vec::<String>::new()));
    let slow = Arc::new(AtomicBool::new(false));
    let clock = EvidenceClock::moved_by_hand();
    let (kept_reads, kept_slow, kept_clock) =
        (Arc::clone(&reads), Arc::clone(&slow), clock.clone());
    let endpoint = Router::new().fallback(move |request: Request| {
        let (reads, slow, clock) = (
            Arc::clone(&kept_reads),
            Arc::clone(&kept_slow),
            kept_clock.clone(),
        );
        async move {
            let path = request.uri().path().to_owned();
            reads.lock().unwrap().push(path.clone());
            // A slow read is one the clock moves on 3 s during.
            if slow.load(Ordering::SeqCst) {
                clock.move_on(std::time::Duration::from_secs(3));
            }
            // Each read answers otherwise, so a record can name which.
            let count = reads.lock().unwrap().len();
            format!("{path}#{count}")
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
    let (state, storage) = gateway_telling_ages_by(
        &base_url,
        &[OUTRUN],
        vec![placed("outrun-calls", "outrun", 1)],
        clock,
    )
    .await;
    let refused = || async {
        let error = state
            .active_provider()
            .complete(request("hi"))
            .await
            .expect_err("refused");
        let ProviderError::CallStopped { reason, .. } = error else {
            panic!("{error:?}");
        };
        reason
    };

    refused().await;
    reads.lock().unwrap().clear();
    slow.store(true, Ordering::SeqCst);

    // Every read now takes 3 s, a second longer than either kept answer's
    // two, so each read again outlives the other. Each is read again once,
    // and the one read first is handed on with the age the second's read
    // gave it, 3 s.
    let reason = refused().await;
    assert_eq!(*reads.lock().unwrap(), ["/every", "/one", "/two"]);
    let age = |name: &str| -> u64 {
        reason
            .split(' ')
            .find_map(|part| part.strip_prefix(&format!("{name}=")))
            .and_then(|age| age.parse().ok())
            .unwrap_or_else(|| panic!("{reason}"))
    };
    assert_eq!((age("one"), age("two")), (3, 0), "{reason}");
    // The refusal names the reads made again, not the kept ones they
    // replaced.
    let read = events(&storage, super::evidence::EVIDENCE_READ_EVENT).await;
    let stopped = events(&storage, STOPPED_EVENT).await;
    let evidence = &stopped.last().unwrap().metadata["evidence"];
    for name in ["one", "two"] {
        let latest = read
            .iter()
            .rfind(|event| event.metadata["evidence"] == name)
            .unwrap();
        let first = read
            .iter()
            .find(|event| event.metadata["evidence"] == name)
            .unwrap();
        assert_ne!(latest.metadata["sha384"], first.metadata["sha384"]);
        assert_eq!(evidence[name]["read_event"], latest.id.as_str(), "{name}");
        assert_eq!(
            evidence[name]["sha384"], latest.metadata["sha384"],
            "{name}"
        );
        assert_eq!(evidence[name]["kept"], false, "{name}");
    }
}

/// A wrapper that keeps one source named `report`, read from `path`, and
/// passes the answer it was handed on in header `header`.
fn reporting(plugin: &str, wrapper: &str, path: &str, header: &str) -> (String, String) {
    (
        format!(
            r#"
    name = "{plugin}"
    version = "1"
    description = "Passes on what the provider publishes."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "{wrapper}"
    [[provides.provider_wrappers.evidence]]
    name = "report"
    path = "{path}"
    max_age_seconds = 300
    "#
        ),
        format!(
            r#"swage.provide.providerWrapper("{wrapper}", {{
        request(call) {{
            return {{ action: "rewrite", headers: {{ "{header}": call.evidence.report.body.text }} }};
        }},
    }});"#
        ),
    )
}

/// Two placed wrappers that declare a source by the same name, read from
/// different paths, are each handed and recorded against their own read,
/// on the call that read it and on the next that keeps it.
#[tokio::test(flavor = "multi_thread")]
async fn each_placed_wrapper_is_handed_and_recorded_against_its_own_reads() {
    let seen = Arc::new(Mutex::new(SeenOnConnections::default()));
    let (base_url, _) = spawn_evidence_endpoint(Arc::clone(&seen), false).await;
    let outer = reporting("outer-calls", "outer", "/attestation/keys", "x-outer");
    let inner = reporting(
        "inner-calls",
        "inner",
        "/attestation/report?fresh=1",
        "x-inner",
    );
    let (state, storage) = gateway(
        &base_url,
        &[(&outer.0, &outer.1), (&inner.0, &inner.1)],
        vec![
            placed("outer-calls", "outer", 1),
            placed("inner-calls", "inner", 1),
        ],
    )
    .await;
    for _ in 0..2 {
        state
            .active_provider()
            .complete(request("hi"))
            .await
            .expect("the wrapped call completes");
    }

    let requests = std::mem::take(&mut seen.lock().unwrap().requests);
    let paths: Vec<_> = requests.iter().map(|(path, ..)| path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/attestation/keys",
            "/attestation/report?fresh=1",
            "/v1/chat/completions",
            "/v1/chat/completions",
        ],
        "each source is read once and kept for the next call"
    );
    let (_, first_connection, _) = &requests[0];
    for (_, _, headers) in &requests[2..] {
        assert_eq!(headers["x-outer"], format!("keys-for-{first_connection}"));
        assert_eq!(headers["x-inner"], first_connection.to_string());
    }

    let reads = events(&storage, super::evidence::EVIDENCE_READ_EVENT).await;
    let read_by = |plugin: &str| {
        let read = reads
            .iter()
            .find(|event| event.entity_id == plugin)
            .unwrap_or_else(|| panic!("{plugin}: {reads:?}"));
        (read.id.clone(), read.metadata["path"].clone())
    };
    let (outer_read, outer_path) = read_by("outer-calls");
    let (inner_read, inner_path) = read_by("inner-calls");
    assert_eq!(outer_path, "/attestation/keys");
    assert_eq!(inner_path, "/attestation/report?fresh=1");
    let rewritten = events(&storage, REWRITTEN_EVENT).await;
    assert_eq!(rewritten.len(), 4, "{rewritten:?}");
    for event in &rewritten {
        let expected = match event.entity_id.as_str() {
            "outer-calls" => &outer_read,
            "inner-calls" => &inner_read,
            other => panic!("{other}"),
        };
        assert_eq!(
            event.metadata["evidence"]["report"]["read_event"],
            expected.as_str(),
            "{event:?}"
        );
    }
}

/// Refuses every call, saying it was handed evidence, once it is.
const HANDED: (&str, &str) = (
    r#"
    name = "handed-calls"
    version = "1"
    description = "Refuses every call it is handed evidence for."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "handed"
    [[provides.provider_wrappers.evidence]]
    name = "report"
    path = "/attestation/report?fresh=1"
    "#,
    r#"swage.provide.providerWrapper("handed", {
        request(call) {
            return { action: "veto", reason: `handed ${call.evidence.report.body.text}` };
        },
    });"#,
);

/// An answer whose read could not be recorded reaches no wrapper: the
/// read is recorded before its answer is handed on, and the call is
/// stopped unsent where it cannot be.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_whose_read_is_not_recorded_reaches_no_wrapper() {
    let seen = Arc::new(Mutex::new(SeenOnConnections::default()));
    let (base_url, _) = spawn_evidence_endpoint(Arc::clone(&seen), false).await;
    let (state, storage) = gateway(
        &base_url,
        &[HANDED],
        vec![placed("handed-calls", "handed", 1)],
    )
    .await;
    storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER refuse_evidence_read BEFORE INSERT ON audit_events
                 WHEN NEW.event_kind = 'provider_evidence_read'
                 BEGIN SELECT RAISE(ABORT, 'audit unavailable'); END;",
            )
        })
        .await
        .unwrap();

    let error = state
        .active_provider()
        .complete(request("hi"))
        .await
        .expect_err("stopped");
    let ProviderError::CallStopped { reason, sent, .. } = &error else {
        panic!("{error:?}");
    };
    assert!(!sent);
    assert!(reason.contains("could not be recorded"), "{reason}");
    assert!(
        !reason.contains("handed"),
        "the wrapper was handed it: {reason}"
    );
    let paths: Vec<_> = seen
        .lock()
        .unwrap()
        .requests
        .iter()
        .map(|(path, ..)| path.clone())
        .collect();
    assert_eq!(
        paths,
        ["/attestation/report?fresh=1"],
        "the request never went"
    );
    assert!(
        events(&storage, super::evidence::EVIDENCE_READ_EVENT)
            .await
            .is_empty()
    );

    // With the record kept, the same call reaches the wrapper.
    storage
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER refuse_evidence_read"))
        .await
        .unwrap();
    let error = state
        .active_provider()
        .complete(request("hi"))
        .await
        .expect_err("refused");
    assert!(error.to_string().contains("handed"), "{error}");
}

/// Feed each part only after reading the previous answer so the transport
/// cannot combine the two. Stop leaves the last part without an end.
async fn wrapped_reply_changes(
    decision: &str,
    outer: Option<&str>,
    parts: &[&'static str],
    stop: bool,
) -> (String, Vec<swage_protocol::client::context::TurnChange>) {
    let (send, receive) = tokio::sync::mpsc::unbounded_channel();
    let receive = Arc::new(Mutex::new(Some(receive)));
    let app = Router::new().route(
        "/",
        post(move || {
            let receive = receive.lock().unwrap().take().unwrap();
            async move {
                axum::body::Body::from_stream(futures::stream::unfold(
                    receive,
                    |mut receive| async move {
                        receive
                            .recv()
                            .await
                            .map(|part| (Ok::<_, std::io::Error>(part), receive))
                    },
                ))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let script = |name: &str, decision: &str| {
        format!(
            r#"swage.provide.providerWrapper("{name}", {{
        request() {{ return {{ action: "continue" }}; }},
        reply({{ part }}) {{
            {decision}
            return {{ action: "continue" }};
        }}
    }});"#
        )
    };
    let inner = script("attested", decision);
    let outer = outer.map(|decision| script("sealed", decision));
    let mut packages = vec![(ATTESTED.0, inner.as_str())];
    let mut placement = vec![placed("attested-calls", "attested", 1)];
    if let Some(outer) = &outer {
        packages.push((SEALED.0, outer.as_str()));
        placement.insert(0, placed("sealed-calls", "sealed", 1));
    }
    let (state, storage) = gateway(&url, &packages, placement).await;
    swage_storage::store::SecretStore::registered_secret_values(storage.as_ref())
        .replace(vec!["first-secret".into(), "second-secret".into()]);
    let topic = storage.general_scope().await.unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let turn_id = Uuid::new_v4();
    let reply = swage_provider::attribution::COMPLETION_ATTRIBUTION
        .scope(
            swage_provider::attribution::CompletionAttribution {
                session_id: session.id,
                turn_id: Some(turn_id),
            },
            async {
                send.send(parts[0]).unwrap();
                let mut response = swage_provider::call_wrapper::send(
                    swage_protocol::plugin::provider_call::ProviderCallPurpose::Round,
                    state.provider_call_wrapper().as_ref(),
                    "hosted",
                    "",
                    reqwest::Client::new().post(url).body("request"),
                )
                .await
                .unwrap();
                let mut reply = Vec::new();
                for next in parts[1..]
                    .iter()
                    .copied()
                    .map(Some)
                    .chain(stop.then_some(None))
                {
                    let bytes =
                        tokio::time::timeout(std::time::Duration::from_secs(5), response.chunk())
                            .await
                            .unwrap()
                            .unwrap()
                            .unwrap();
                    reply.extend_from_slice(&bytes);
                    if let Some(next) = next {
                        send.send(next).unwrap();
                    }
                }
                if !stop {
                    drop(send);
                    reply.extend_from_slice(&response.bytes().await.unwrap());
                }
                String::from_utf8(reply).unwrap()
            },
        )
        .await;
    server.abort();
    if stop {
        // Dropping the response hands its last audit write to the drain.
        eventually(async || {
            !events(&storage, super::REPLY_COMPARED_EVENT)
                .await
                .is_empty()
        })
        .await;
    }
    let changes = crate::turn::changes::turn_changes(&state, turn_id, &[], false)
        .await
        .unwrap();
    (reply, changes)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_edit_shows_whole_characters_at_both_edges() {
    for (input, output, before, after) in [
        ("café", "cafè", "é", "è"),
        ("🙂!", "🙃!", "🙂", "🙃"),
        ("é.", "ĩ.", "é", "ĩ"),
        ("é.", "©.", "é", "©"),
        ("é.", "天.", "é", "天"),
    ] {
        let decision = format!(
            r#"if (part.kind === "body") return {{action:"rewrite", bytes:{{text:"{output}"}}}};"#
        );
        let (_, changes) = wrapped_reply_changes(&decision, None, &[input], false).await;
        assert_eq!(changes[0].before, before);
        assert_eq!(changes[0].after, after);
    }
    let (_, changes) = wrapped_reply_changes(
        r#"if (part.kind === "body") return {action:"rewrite", bytes:{base64:
            part.bytes.text === "café" ? "Y2Fmww==" : "qCE="}};"#,
        None,
        &["café", "!"],
        false,
    )
    .await;
    assert_eq!(changes[0].before, "é");
    assert_eq!(changes[0].after, "è");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_edit_masks_only_letters_inside_a_secret() {
    let marker = swage_core::secret_masking::REDACTED_SECRET;
    for (start, end, replacement, before, after) in [
        ("data: ca", "t\n", "r\n", "t", "r"),
        ("data: fir", "st-secret\n", "st-secrer\n", marker, "r"),
        ("data: fir", "st-secrer\n", "st-secret\n", "r", marker),
        ("data: fir", "st-secret\n", "st-Xecret\n", marker, "X"),
    ] {
        let decision = format!(
            r#"if (part.kind === "body" && part.bytes.text === {end:?})
                return {{action:"rewrite", bytes:{{text:{replacement:?}}}}};"#
        );
        let (_, changes) = wrapped_reply_changes(&decision, None, &[start, end], false).await;
        assert_eq!(changes[0].before, before);
        assert_eq!(changes[0].after, after);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_change_masks_secrets_cut_at_stream_boundaries() {
    let marker = swage_core::secret_masking::REDACTED_SECRET;
    for stop in [false, true] {
        for (input, output, before, after) in [
            (
                "data: first-secret",
                "DATA: first-secre",
                format!("data: {marker}"),
                format!("DATA: {marker}"),
            ),
            (
                "data: first-secre",
                "DATA: [hidden]",
                format!("data: {marker}"),
                "DATA: [hidden]".into(),
            ),
            (
                "irst-secret here",
                "irst-secret HERE",
                "here".into(),
                "HERE".into(),
            ),
            (
                "irst-secret here",
                "[hidden] HERE",
                format!("{marker} here"),
                "[hidden] HERE".into(),
            ),
            (
                "public",
                "irst-secret HERE",
                "public".into(),
                format!("{marker} HERE"),
            ),
            ("first-secre", "first-secrX", marker.into(), "X".into()),
            ("public", "irst-secre", "public".into(), marker.into()),
        ] {
            let decision = format!(
                r#"if (part.kind === "body") return {{action:"rewrite", bytes:{{text:{output:?}}}}};"#
            );
            let (_, changes) = wrapped_reply_changes(&decision, None, &[input], stop).await;
            assert_eq!(changes[0].before, before);
            assert_eq!(changes[0].after, after);
        }
        let (_, changes) = wrapped_reply_changes(
            r#"if (part.kind === "body") return {action:"rewrite", bytes:{text:
                part.bytes.text === "data: fir" ? "DATA: fir" : "st-secre"}};"#,
            None,
            &["data: fir", "st-secret"],
            stop,
        )
        .await;
        assert_eq!(changes[0].before, format!("data: {marker}"));
        assert_eq!(changes[0].after, format!("DATA: {marker}"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_stopped_while_a_wrapper_holds_its_tail_has_no_deletion() {
    let (reply, changes) = wrapped_reply_changes(
        r#"if (part.kind === "body") return {action:"rewrite", bytes:{text:"first"}};"#,
        None,
        &["first tail"],
        true,
    )
    .await;
    assert_eq!(reply, "first");
    assert!(changes.is_empty(), "{changes:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_with_a_secret_replaced_shows_a_change_without_either_value() {
    let (reply, changes) = wrapped_reply_changes(
        r#"if (part.kind === "body") return {action:"rewrite", bytes:{text:"second-secret"}};"#,
        None,
        &["first-secret"],
        false,
    )
    .await;
    assert_eq!(reply, "second-secret");
    assert_eq!(changes.len(), 1);
    let marker = swage_core::secret_masking::REDACTED_SECRET;
    assert_eq!(changes[0].before, marker);
    assert_eq!(changes[0].after, marker);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_with_an_added_prefix_records_only_the_prefix() {
    let (reply, changes) = wrapped_reply_changes(
        r#"if (part.kind === "head") return {action:"rewrite", bytes:{text:"added "}};"#,
        None,
        &["first-secret"],
        false,
    )
    .await;
    assert_eq!(reply, "added first-secret");
    assert_eq!(changes[0].after, "added ");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_held_until_the_end_only_changes_if_the_tail_is_lost() {
    for release in [false, true] {
        let decision = format!(
            r#"if (part.kind === "body") return {{action:"rewrite", bytes:{{text:"first"}}}};
               if (part.kind === "end" && {release}) return {{action:"rewrite", bytes:{{text:"-secret"}}}};"#
        );
        let (reply, changes) =
            wrapped_reply_changes(&decision, None, &["first-secret"], false).await;
        if release {
            assert_eq!(reply, "first-secret");
            assert!(changes.is_empty(), "{changes:?}");
        } else {
            assert_eq!(reply, "first");
            assert_eq!(changes.len(), 1);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_non_prefix_reply_shows_the_full_difference_on_stop_or_completion() {
    let decision = r#"
        if (part.kind === "body") return {action:"rewrite", bytes:{text:
            part.bytes.text === "hello" ? "HELLO" : "plain"}};
    "#;
    for stop in [true, false] {
        let (reply, changes) =
            wrapped_reply_changes(decision, None, &["hello", "plain tail"], stop).await;
        assert_eq!(reply, "HELLOplain");
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].before, "helloplain tail");
        assert_eq!(changes[0].after, "HELLOplain");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn explicitly_passing_on_parts_after_an_insertion_records_only_the_insertion() {
    let (reply, changes) = wrapped_reply_changes(
        r#"if (part.kind === "head") return {action:"rewrite", bytes:{text:"added "}};
           if (part.kind === "body") return {action:"rewrite", bytes:part.bytes};
           return {action:"rewrite", bytes:{text:""}};"#,
        None,
        &["hello", "world"],
        false,
    )
    .await;
    assert_eq!(reply, "added helloworld");
    assert_eq!(changes[0].before, "");
    assert_eq!(changes[0].after, "added ");
}

#[tokio::test(flavor = "multi_thread")]
async fn wrappers_are_listed_in_reply_order_even_after_buffering() {
    let inner = r#"
        if (part.kind === "body") {
            const text = part.bytes.text;
            return {action:"rewrite", bytes:{text:
                text === "hello tail" ? "hello" :
                text === "release" ? " tailrelease" :
                text === "world" ? "WORLD" : text}};
        }
    "#;
    let outer = r#"
        if (part.kind === "body" && part.bytes.text === "hello")
            return {action:"rewrite", bytes:{text:"HELLO"}};
    "#;
    for parts in [&["hello", "world"][..], &["hello tail", "release", "world"]] {
        let (reply, changes) = wrapped_reply_changes(inner, Some(outer), parts, false).await;
        assert!(reply.starts_with("HELLO") && reply.ends_with("WORLD"));
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].before, "world");
        assert_eq!(changes[0].after, "WORLD");
        assert_eq!(changes[1].before, "hello");
        assert_eq!(changes[1].after, "HELLO");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_mid_line_shows_what_the_wrapper_received_and_sent() {
    let decision = r#"
        if (part.kind === "body") return {action:"rewrite", bytes:{text:"HELLO\n"}};
    "#;
    for stop in [true, false] {
        let (reply, changes) =
            wrapped_reply_changes(decision, None, &["hello\npartial"], stop).await;
        assert_eq!(reply, "HELLO\n");
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].before, "hello\npartial");
        assert_eq!(changes[0].after, "HELLO\n");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn moving_a_reply_boundary_forward_does_not_claim_an_edit() {
    let inner = r#"
        if (part.kind === "body") {
            const text = part.bytes.text;
            return {action:"rewrite", bytes:{text:
                text === "hello" ? "hello " :
                text === " world" ? "world" : text.toUpperCase()}};
        }
    "#;
    let (reply, changes) = wrapped_reply_changes(inner, None, &["hello", " world"], false).await;
    assert_eq!(reply, "hello world");
    assert!(changes.is_empty(), "{changes:?}");
    let outer = r#"
        if (part.kind === "body" && part.bytes.text === "hello ")
            return {action:"rewrite", bytes:{text:"HELLO "}};
    "#;
    let (reply, changes) =
        wrapped_reply_changes(inner, Some(outer), &["hello", " world", "again"], false).await;
    assert_eq!(reply, "HELLO worldAGAIN");
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].before, "again");
    assert_eq!(changes[0].after, "AGAIN");
    assert_eq!(changes[1].before, "hello");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shortened_edit_does_not_make_every_later_pass_a_rewrite() {
    let decision = r#"
        if (part.kind === "body" && part.bytes.text === "hello tail")
            return {action:"rewrite", bytes:{text:"HELLO"}};
        if (part.kind === "body" && part.bytes.text === "again")
            return {action:"rewrite", bytes:part.bytes};
    "#;
    let (reply, changes) =
        wrapped_reply_changes(decision, None, &["hello tail", "world", "again"], false).await;
    assert_eq!(reply, "HELLOworldagain");
    assert_eq!(changes[0].before, "hello tail");
    assert_eq!(changes[0].after, "HELLO");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_insertion_and_missing_tail_show_the_intervening_text() {
    let decision = r#"
        if (part.kind === "body") return {action:"rewrite", bytes:{text:
            part.bytes.text === "hello" ? "hello added" : "next"}};
    "#;
    let (reply, changes) =
        wrapped_reply_changes(decision, None, &["hello", "next tail"], true).await;
    assert_eq!(reply, "hello addednext");
    assert_eq!(changes[0].before, "next tail");
    assert_eq!(changes[0].after, " addednext");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forward_boundary_can_cross_an_encoded_part_and_reverse_direction() {
    let decision = r#"
        if (part.kind === "body") {
            if (part.bytes.text === "a") return {action:"rewrite", bytes:{base64:"YWJj"}};
            if (part.bytes.text === "bcde") return {action:"rewrite", bytes:{text:"d"}};
            return {action:"rewrite", bytes:{text:"ef"}};
        }
    "#;
    let (reply, changes) = wrapped_reply_changes(decision, None, &["a", "bcde", "f"], false).await;
    assert_eq!(reply, "abcdef");
    assert!(changes.is_empty(), "{changes:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_suffix_left_out_does_not_claim_the_following_passes() {
    let decision = r#"
        if (part.kind === "body" && part.bytes.text === "hello tail")
            return {action:"rewrite", bytes:{text:"hello"}};
        if (part.kind === "body" && part.bytes.text === "again")
            return {action:"rewrite", bytes:part.bytes};
    "#;
    for stop in [false, true] {
        let (reply, changes) =
            wrapped_reply_changes(decision, None, &["hello tail", "world", "again"], stop).await;
        assert_eq!(reply, "helloworldagain");
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].before, " tail");
        assert_eq!(changes[0].after, "");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_confirmed_deletion_precedes_the_edit_of_what_was_left() {
    let inner = r#"if (part.kind === "body") return {action:"rewrite", bytes:{text:"hello"}};"#;
    let outer = r#"if (part.kind === "body") return {action:"rewrite", bytes:{text:"HELLO"}};"#;
    let (reply, changes) = wrapped_reply_changes(inner, Some(outer), &["hello tail"], false).await;
    assert_eq!(reply, "HELLO");
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].before, " tail");
    assert_eq!(changes[0].after, "");
    assert_eq!(changes[1].before, "hello");
    assert_eq!(changes[1].after, "HELLO");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_matching_pass_can_release_held_bytes_after_an_edit() {
    for (middle, release) in [("a", "bcaz"), ("ab", "cabz"), ("abc", "abcz")] {
        let decision = format!(
            r#"
            if (part.kind === "body" && part.bytes.text === "hello\nabc")
                return {{action:"rewrite", bytes:{{text:"HELLO\n"}}}};
            if (part.kind === "body" && part.bytes.text === "z")
                return {{action:"rewrite", bytes:{{text:"{release}"}}}};
        "#
        );
        let (reply, changes) =
            wrapped_reply_changes(&decision, None, &["hello\nabc", middle, "z"], false).await;
        assert_eq!(reply, format!("HELLO\nabc{middle}z"));
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].before, "hello");
        assert_eq!(changes[0].after, "HELLO");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn releasing_a_hold_and_editing_keeps_reply_order() {
    let inner = r#"
        if (part.kind === "body") return {action:"rewrite", bytes:{text:
            part.bytes.text === "hello tail" ? "hello" : " tailWORLD"}};
    "#;
    let outer = r#"
        if (part.kind === "body" && part.bytes.text === "hello")
            return {action:"rewrite", bytes:{text:"HELLO"}};
    "#;
    let (reply, changes) =
        wrapped_reply_changes(inner, Some(outer), &["hello tail", "world"], false).await;
    assert_eq!(reply, "HELLO tailWORLD");
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].before, "world");
    assert_eq!(changes[0].after, "WORLD");
    assert_eq!(changes[1].before, "hello");
    assert_eq!(changes[1].after, "HELLO");
}

#[tokio::test(flavor = "multi_thread")]
async fn matching_passes_can_release_a_hold_in_stages_without_an_edit() {
    let decision = r#"
        if (part.kind === "body" && part.bytes.text === "hello abc")
            return {action:"rewrite", bytes:{text:"hello "}};
        if (part.kind === "body" && part.bytes.text === "b")
            return {action:"rewrite", bytes:{base64:"Yg=="}};
        if (part.kind === "end") return {action:"rewrite", bytes:{text:"cab"}};
    "#;
    let (reply, changes) =
        wrapped_reply_changes(decision, None, &["hello abc", "a", "b"], false).await;
    assert_eq!(reply, "hello abcab");
    assert!(changes.is_empty(), "{changes:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_staged_release_after_a_pass_shows_the_rearranged_bytes() {
    let script = r#"
        if (part.kind === "body") {
            if (part.bytes.text === "hello!\n") return {action:"rewrite", bytes:{text:"hello"}};
            if (globalThis.seen) return {action:"rewrite", bytes:{text:"!"}};
            globalThis.seen = true;
        }
        if (part.kind === "end") return {action:"rewrite", bytes:{text:"\n\n"}};
    "#;
    let (reply, changes) =
        wrapped_reply_changes(script, None, &["hello!\n", "\n", "\n"], false).await;
    assert_eq!(reply, "hello\n!\n\n");
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].before, "!\n");
    assert_eq!(changes[0].after, "\n!");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_includes_the_stretch_between_a_hold_and_a_later_edit() {
    let script = r#"
        if (part.kind === "body" && part.bytes.text === "hello tail")
            return {action:"rewrite", bytes:{text:"hello"}};
        if (part.kind === "body" && part.bytes.text === "again")
            return {action:"rewrite", bytes:{text:"AGAIN"}};
    "#;
    let (reply, changes) =
        wrapped_reply_changes(script, None, &["hello tail", "world", "again"], true).await;
    assert_eq!(reply, "helloworldAGAIN");
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].before, " tailworldagain");
    assert_eq!(changes[0].after, "worldAGAIN");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrapper_inserting_a_newline_precedes_the_wrapper_editing_it() {
    let inner = r#"
        if (part.kind === "body") return {action:"rewrite", bytes:{text:
            part.bytes.text === "hello" ? "hello!\n" : ""}};
    "#;
    let outer = r#"
        if (part.kind === "body") return {action:"rewrite", bytes:{text:"hello!?"}};
    "#;
    let (reply, changes) = wrapped_reply_changes(inner, Some(outer), &["hello", "!"], false).await;
    assert_eq!(reply, "hello!?");
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].before, "");
    assert_eq!(changes[0].after, "\n");
    assert_eq!(changes[1].before, "\n");
    assert_eq!(changes[1].after, "?");
}
