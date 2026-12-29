//! What is recorded where an endpoint refuses a request and the adapter
//! corrects it and sends it again, compared with what the endpoint received.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use futures::StreamExt;
use serde_json::{Value, json};
use swage_core::{ChatMessage, CompletionRequest, Role, StreamChunk};
use swage_provider::{CallWrapper, LlmProvider, ProviderConfig, openai::OpenAiProvider};
use swage_storage::{AuditEventFilter, AuditStore, SqliteStorage, Storage};

use super::RecordingProvider;
use crate::secret::SecretManager;

pub(super) const REFUSAL: &str = "System message must be at the beginning.";

/// A request whose second system message some chat templates refuse.
pub(super) fn request() -> CompletionRequest {
    CompletionRequest {
        messages: vec![
            ChatMessage::new(Role::System, "Be brief.".to_owned()),
            ChatMessage::new(Role::User, "Hello".to_owned()),
            ChatMessage::new(Role::System, "The time is noon.".to_owned()),
            ChatMessage::new(Role::User, "What time is it?".to_owned()),
        ],
        model: None,
        effort: None,
        max_tokens: None,
        temperature: None,
        stop_sequences: None,
        metadata: None,
        tool_definitions: vec![],
    }
}

/// An endpoint that refuses a system message after the first, and whatever
/// else where `always` is set, keeping each body it received.
async fn refusing_endpoint(always: bool) -> (String, Arc<Mutex<Vec<Value>>>) {
    use axum::{Json, Router, response::IntoResponse, routing::post};
    let received = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&received);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let captured = Arc::clone(&captured);
            async move {
                let late_system = body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .skip(1)
                    .any(|message| message["role"] == "system");
                let streamed = body["stream"] == true;
                captured.lock().unwrap().push(body);
                if late_system {
                    let refusal = json!({"error": {"message": REFUSAL}});
                    return (axum::http::StatusCode::BAD_REQUEST, Json(refusal)).into_response();
                }
                if always {
                    let refusal = json!({"error": {"message": "The reply template failed."}});
                    return (axum::http::StatusCode::BAD_REQUEST, Json(refusal)).into_response();
                }
                let usage = json!({"prompt_tokens": 12, "completion_tokens": 3});
                if streamed {
                    let events = [
                        json!({"choices": [{"index": 0, "delta": {"content": "Noon."}, "finish_reason": null}]}),
                        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
                        json!({"choices": [], "usage": usage}),
                    ];
                    let body: String = events
                        .iter()
                        .map(|event| format!("data: {event}\n\n"))
                        .chain(["data: [DONE]\n\n".to_owned()])
                        .collect();
                    return ([("content-type", "text/event-stream")], body).into_response();
                }
                Json(json!({
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "Noon."},
                        "finish_reason": "stop"}],
                    "usage": usage,
                }))
                .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}/v1"), received)
}

pub(super) fn recorded(
    url: &str,
    wrapper: Option<Arc<dyn CallWrapper>>,
) -> (RecordingProvider, Arc<SqliteStorage>) {
    recording(Arc::new(OpenAiProvider::from_config(
        ProviderConfig::new("", "fixture-model", url).with_call_wrapper(wrapper),
    )))
}

pub(super) fn recording(provider: Arc<dyn LlmProvider>) -> (RecordingProvider, Arc<SqliteStorage>) {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let backend = Arc::clone(&storage) as Arc<dyn Storage>;
    (
        RecordingProvider::new(provider, Arc::clone(&backend), SecretManager::new(backend)),
        storage,
    )
}

/// Every completion recorded, once all of them have been written, in the
/// order their requests were sent.
pub(super) async fn completions(storage: &SqliteStorage) -> Vec<Value> {
    super::completion_records_written(std::time::Duration::from_secs(5)).await;
    let mut events: Vec<Value> = storage
        .list_audit_events_filtered(AuditEventFilter {
            event_kind: Some("completion".into()),
            limit: usize::MAX,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_iter()
        .map(|event| event.metadata)
        .collect();
    // The refused request is the one laid out with a system message late.
    events.sort_by_key(|event| !event.to_string().contains(REFUSAL));
    events
}

/// Each request is one attempt of a call, as a turn's provider makes them:
/// the retry layer stands around what records.
fn retried(provider: RecordingProvider) -> impl LlmProvider {
    let at_once = swage_provider::retry::RetryConfig {
        initial_backoff: std::time::Duration::ZERO,
        ..Default::default()
    };
    swage_provider::retry::RetryProvider::new(provider, at_once)
}

async fn ask(provider: &dyn LlmProvider, streamed: bool) {
    if streamed {
        let _: Vec<StreamChunk> = provider.stream(request()).collect().await;
    } else {
        let _ = provider.complete(request()).await;
    }
}

/// The request bodies the records say were sent.
fn sent(records: &[Value]) -> Vec<Value> {
    records
        .iter()
        .map(|record| record["request"]["body"].clone())
        .filter(|body| !body.is_null())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_request_and_its_correction_are_each_recorded() {
    for (streamed, in_a_turn) in [(false, false), (true, false), (false, true), (true, true)] {
        let (url, received) = refusing_endpoint(false).await;
        let (provider, storage) = recorded(&url, None);
        if in_a_turn {
            ask(&retried(provider), streamed).await;
        } else {
            ask(&provider, streamed).await;
        }

        let records = completions(&storage).await;
        let received = received.lock().unwrap().clone();
        assert_eq!(received.len(), 2, "streamed={streamed}");
        assert_eq!(
            sent(&records),
            received,
            "streamed={streamed}: {records:#?}"
        );
        let [refused, corrected] = records.as_slice() else {
            panic!("streamed={streamed}: two calls were made: {records:#?}");
        };
        assert_eq!(refused["outcome"], "failed");
        assert!(refused["input_tokens"].is_null());
        assert_eq!(corrected["outcome"], "finished");
        assert_eq!(corrected["input_tokens"], 12);
        assert_eq!(corrected["output_tokens"], 3);
        assert!(corrected["error"].is_null());
    }
}

/// Where the correction is refused too the caller hears the first refusal,
/// and each record keeps its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_correction_refused_as_well_keeps_its_own_refusal() {
    for streamed in [false, true] {
        let (url, received) = refusing_endpoint(true).await;
        let (provider, storage) = recorded(&url, None);
        ask(&provider, streamed).await;

        let records = completions(&storage).await;
        assert_eq!(sent(&records), *received.lock().unwrap());
        let [first, second] = records.as_slice() else {
            panic!("streamed={streamed}: two calls were made: {records:#?}");
        };
        assert!(first["error"].as_str().unwrap().contains(REFUSAL));
        assert!(
            second["error"]
                .as_str()
                .unwrap()
                .contains("The reply template failed."),
            "streamed={streamed}: {second:#?}"
        );
    }
}

/// Lets the first request go and stops every one after it.
#[derive(Debug, Default)]
struct StopsTheCorrection(AtomicUsize);

#[async_trait::async_trait]
impl CallWrapper for StopsTheCorrection {
    async fn before_send(
        &self,
        _: swage_provider::OutgoingCall,
    ) -> Result<swage_provider::Admitted, swage_provider::CallStopped> {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(swage_provider::Admitted::default());
        }
        Err(swage_provider::CallStopped {
            provider: "fixture".into(),
            reason: "one request is enough".into(),
            address_refused: false,
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_correction_stopped_before_it_leaves_does_not_undo_the_first_request() {
    for streamed in [false, true] {
        let (url, received) = refusing_endpoint(false).await;
        let (provider, storage) = recorded(&url, Some(Arc::new(StopsTheCorrection::default())));
        ask(&provider, streamed).await;

        let records = completions(&storage).await;
        let received = received.lock().unwrap().clone();
        assert_eq!(received.len(), 1, "streamed={streamed}");
        assert_eq!(
            sent(&records),
            received,
            "streamed={streamed}: {records:#?}"
        );
        assert!(records[0]["error"].as_str().unwrap().contains(REFUSAL));
    }
}

/// Tells of a refused request and of the one to replace it, and is stopped
/// before the replacement is handed to the transport.
struct StopsBetweenRequests;

#[async_trait::async_trait]
impl LlmProvider for StopsBetweenRequests {
    fn model_id(&self) -> &str {
        "fixture-model"
    }

    async fn complete(
        &self,
        _: CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        unreachable!("only a stream is asked for")
    }

    async fn complete_with_tools(
        &self,
        _: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
        unreachable!("only a stream is asked for")
    }

    fn stream(
        &self,
        _: CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let departed = swage_core::RequestDeparture::default();
        departed.mark();
        let sent = |body: &str| StreamChunk::ProviderRequestSent {
            request: json!({"body": body}),
            destination: None,
        };
        Box::pin(
            futures::stream::iter([
                StreamChunk::ProviderRequestHeld(departed),
                sent("first"),
                StreamChunk::ProviderRequestRefused {
                    message: REFUSAL.into(),
                    resending: Some(swage_core::RequestDeparture::default()),
                },
                sent("second"),
            ])
            .chain(futures::stream::pending()),
        )
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_stopped_before_its_correction_leaves_says_that_only_the_first_request_did() {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let backend = Arc::clone(&storage) as Arc<dyn Storage>;
    let provider = RecordingProvider::new(
        Arc::new(StopsBetweenRequests),
        Arc::clone(&backend),
        SecretManager::new(backend),
    );
    let mut stream = provider.stream(request());
    for _ in 0..4 {
        stream.next().await.unwrap();
    }
    drop(stream);

    let records = completions(&storage).await;
    assert_eq!(sent(&records), [json!("first")]);
    assert_eq!(records[0]["sent"], true);
    assert_eq!(records[1]["outcome"], "interrupted");
    assert_eq!(records[1]["sent"], false);
}
