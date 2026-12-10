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
use swage_storage::SqliteStorage;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewThread, NewTopic, TurnState};
use swage_storage::store::{AuditStore, SessionStore, Storage, ThreadStore, TopicStore, TurnStore};

use super::{
    ADMITTED_EVENT, InstallCallWrapper, REPLY_REWRITTEN_EVENT, REWRITTEN_EVENT, STOPPED_EVENT,
};
use crate::state::AppState;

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

/// An endpoint that takes sealed requests only, and answers each with a
/// sealed completion, whole or as an event stream as the request asks.
async fn spawn_sealed_endpoint(seen: Arc<Mutex<Seen>>) -> String {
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
                format!("SEALED:{reply}")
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

fn placed(plugin: &str, wrapper: &str, revision: u32) -> PlacedWrapper {
    PlacedWrapper {
        plugin: plugin.to_owned(),
        wrapper: wrapper.to_owned(),
        revision,
    }
}

/// A gateway with `packages` installed and `placement` placed around its
/// provider calls, its provider chain built as a settings save builds it.
async fn gateway(
    base_url: &str,
    packages: &[(&str, &str)],
    placement: Vec<PlacedWrapper>,
) -> (AppState, Arc<SqliteStorage>) {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let config = config(base_url);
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
        .expect("a placement"),
    );
    state.replace_provider(
        crate::startup::create_state_provider(
            &state,
            &config,
            &crate::provider_keys::ProviderKeys::new(&state.secret_manager),
        )
        .await,
    );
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
    while let Some(chunk) = stream.next().await {
        match chunk {
            StreamChunk::Delta { content } => streamed.push_str(&content),
            StreamChunk::Error { message } => panic!("{message}"),
            _ => {}
        }
    }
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
    assert_eq!(rewritten[1].metadata["headers"]["x-sealed"], "1");
    assert_eq!(rewritten[0].metadata["provider"], "hosted");
    assert_eq!(
        rewritten[0].metadata["url"],
        format!("{base_url}/chat/completions")
    );

    // Each wrapper's rewrites of each reply are recorded once, part by
    // part, with what it was handed and what it passed on.
    let replies = events(&storage, REPLY_REWRITTEN_EVENT).await;
    assert_eq!(replies.len(), 4, "{replies:?}");
    let attested: Vec<_> = replies
        .iter()
        .filter(|event| event.entity_id == "attested-calls")
        .collect();
    assert_eq!(attested.len(), 2);
    for event in attested {
        let parts = event.metadata["parts"].as_array().expect("parts");
        assert!(
            parts.iter().any(|part| part["part"] == "body"
                && part["handed"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("\"hello\""))
                && part["passed"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("hello, attested"))),
            "{parts:?}"
        );
    }
    let sealed = replies
        .iter()
        .find(|event| event.entity_id == "sealed-calls")
        .expect("sealed");
    let parts = sealed.metadata["parts"].as_array().expect("parts");
    assert_eq!(parts.last().unwrap()["part"], "end");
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
        matches!(&error, ProviderError::CallStopped { provider, reason }
            if provider == "hosted" && reason == "The endpoint's evidence is stale."),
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

    // The request it let go unchanged is recorded against the revision
    // that let it go, under the same call.
    let admitted = events(&storage, ADMITTED_EVENT).await;
    assert_eq!(admitted.len(), 1, "{admitted:?}");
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
    let request = reqwest::Client::new()
        .post("http://127.0.0.1:9/v1/chat/completions")
        .body("{}");
    let error = swage_provider::call_wrapper::send(Some(&wrapper), "hosted", request)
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
        shown.contains("The endpoint's evidence is stale."),
        "{turn:?}"
    );
    assert!(!shown.contains("attested-calls"), "{shown}");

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
