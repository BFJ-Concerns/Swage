use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::Mutex;
use std::time::Duration;

use futures::StreamExt;
use swage_core::{ChatMessage, FinishReason, ProviderAttemptOutcome, Role, TokenUsage};

use super::*;
use crate::retry::{RetryConfig, RetryProvider};

/// A translator in the shape of the catalogue example: `engine` and
/// `transcript` out, `pieces` and `ending` back. It counts how often it
/// prepares, so a test can tell the recorded body is the one sent.
struct CatalogueTranslator {
    prepared: Mutex<u32>,
    serving: bool,
}

impl CatalogueTranslator {
    fn serving() -> Arc<Self> {
        Arc::new(Self {
            prepared: Mutex::new(0),
            serving: true,
        })
    }
}

#[async_trait]
impl EndpointTranslator for CatalogueTranslator {
    fn label(&self) -> &str {
        "catalogue-provider/catalogue"
    }

    fn completion_path_hint(&self) -> Option<String> {
        self.serving.then(|| "generate".to_owned())
    }

    async fn bind(self: Arc<Self>) -> Result<Arc<dyn EndpointRound>, ProviderError> {
        if !self.serving {
            return Err(ProviderError::InvalidConfig {
                message: "the adapter is not installed".into(),
            });
        }
        Ok(self)
    }
}

#[async_trait]
impl EndpointRound for CatalogueTranslator {
    fn completion_path(&self) -> &str {
        "generate"
    }

    async fn prepare(
        &self,
        default_model: &str,
        request: &CompletionRequest,
    ) -> Result<Value, ProviderError> {
        let mut prepared = self.prepared.lock().unwrap();
        *prepared += 1;
        Ok(json!({
            "engine": request.model.as_deref().unwrap_or(default_model),
            "transcript": request.messages.len(),
            "preparation": *prepared,
        }))
    }

    async fn read_reply(&self, answer: &Value) -> Result<ProviderReply, ProviderError> {
        serde_json::from_value(answer["reply"].clone())
            .map_err(|error| ProviderError::ProviderAnomaly(error.to_string()))
    }
}

/// Serve one HTTP exchange with `status` and `body`, returning what the
/// gateway sent: the request line and headers, and the body.
fn serve_once(status: &str, body: Value) -> (String, std::thread::JoinHandle<(String, Value)>) {
    serve_once_with_id(status, body, "req-7")
}

/// [`serve_once`], answering with `request_id` as the reply's id.
fn serve_once_with_id(
    status: &str,
    body: Value,
    request_id: &str,
) -> (String, std::thread::JoinHandle<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let status = status.to_owned();
    let request_id = request_id.to_owned();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut head = String::new();
        let mut content_length = 0;
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = length.trim().parse::<usize>().unwrap();
            }
            head.push_str(&line);
        }
        let mut sent = vec![0; content_length];
        reader.read_exact(&mut sent).unwrap();
        drop(reader);
        let answer = body.to_string();
        write!(
            socket,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nx-request-id: {request_id}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
            answer.len()
        )
        .unwrap();
        (head, serde_json::from_slice(&sent).unwrap())
    });
    (format!("http://{address}/v1/"), server)
}

fn tool_reply() -> Value {
    json!({ "reply": {
        "output": [
            { "kind": "reasoning", "content": "look first" },
            { "kind": "text", "content": "Checking." },
            { "kind": "tool_call", "call_id": "t-1", "name": "file_read", "arguments": { "path": "a.txt" } },
        ],
        "finish_reason": "tool_use",
        "provider_stop_reason": "await_action",
        "usage": { "input_tokens": 12, "output_tokens": 5 },
    }})
}

fn request() -> CompletionRequest {
    CompletionRequest {
        messages: vec![ChatMessage::new(Role::User, "read a.txt")],
        ..crate::test_support::empty_completion_request()
    }
}

#[tokio::test]
async fn key_refusal_in_a_successful_reply_survives_translation() {
    let (base_url, server) = serve_once("200 OK", json!({"error":{"code":"invalid_api_key"}}));
    let provider = TranslatedProvider::new(
        ProviderConfig::new("held-key", "engine-a", base_url),
        CatalogueTranslator::serving(),
    );
    let chunks: Vec<_> = provider.stream(request()).collect().await;
    server.join().unwrap();
    assert!(
        matches!(
            chunks.last(),
            Some(StreamChunk::ProviderFailure(ProviderError::Auth { .. }))
        ),
        "{chunks:?}"
    );
}

#[tokio::test]
async fn a_turn_round_sends_the_prepared_body_and_streams_the_translated_reply() {
    let (base_url, server) = serve_once("200 OK", tool_reply());
    let provider = TranslatedProvider::new(
        ProviderConfig::new("held-key", "engine-a", base_url),
        CatalogueTranslator::serving(),
    );

    let chunks: Vec<_> = provider.stream(request()).collect().await;
    let (head, sent) = server.join().unwrap();

    let StreamChunk::ProviderRequestHeld(held) = &chunks[0] else {
        panic!("the request is held first: {chunks:?}");
    };
    assert!(held.may_have_left(), "the transport was handed it");
    let chunks = &chunks[1..];
    assert!(head.starts_with("POST /v1/generate "), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .contains("authorization: bearer held-key")
    );
    assert_eq!(
        sent,
        json!({ "engine": "engine-a", "transcript": 1, "preparation": 1 })
    );
    let StreamChunk::ProviderRequestSent { request, .. } = &chunks[0] else {
        panic!("the sent body comes first: {chunks:?}");
    };
    assert_eq!(request["provider"], "catalogue-provider/catalogue");
    assert_eq!(request["body"], sent);
    assert!(
        matches!(&chunks[1], StreamChunk::Reasoning { content, .. } if content == "look first")
    );
    assert!(matches!(&chunks[2], StreamChunk::Delta { content } if content == "Checking."));
    assert!(matches!(
        &chunks[3],
        StreamChunk::ToolUse { call_id, name, arguments }
            if call_id == "t-1" && name == "file_read" && arguments["path"] == "a.txt"
    ));
    let StreamChunk::ProviderResponseWitness(witness) = &chunks[4] else {
        panic!("a witness follows the output: {chunks:?}");
    };
    assert_eq!(witness.http_status, 200);
    assert_eq!(witness.request_id.as_deref(), Some("req-7"));
    assert_eq!(witness.stop_reason.as_deref(), Some("await_action"));
    assert!(matches!(
        &chunks[5],
        StreamChunk::Usage(usage) if *usage == TokenUsage::new(12, 5)
    ));
    assert!(matches!(
        &chunks[6],
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse)
        }
    ));
    assert_eq!(chunks.len(), 7);
}

/// A reply id repeating a key the adapter's address carries is recorded
/// with the key masked.
#[tokio::test]
async fn a_reply_id_repeating_the_addresss_key_is_recorded_masked() {
    let key = "notarealkeyatall";
    let (base_url, server) = serve_once_with_id("200 OK", tool_reply(), &format!("req-{key}"));
    let base_url = base_url.replacen("http://", &format!("http://user:{key}@"), 1);
    let provider = TranslatedProvider::new(
        ProviderConfig::keyless("engine-a", base_url),
        CatalogueTranslator::serving(),
    );

    let chunks: Vec<_> = provider.stream(request()).collect().await;
    server.join().unwrap();

    let witness = chunks.iter().find_map(|chunk| match chunk {
        StreamChunk::ProviderResponseWitness(witness) => Some(witness),
        _ => None,
    });
    assert_eq!(
        witness.and_then(|witness| witness.request_id.as_deref()),
        Some("req-REDACTED"),
        "{chunks:?}"
    );
}

#[tokio::test]
async fn an_attempt_records_the_body_it_sent_under_a_retry_layer() {
    let (base_url, server) = serve_once("200 OK", tool_reply());
    let translator = CatalogueTranslator::serving();
    let provider = RetryProvider::new(
        TranslatedProvider::new(
            ProviderConfig::keyless("engine-a", base_url.clone()),
            Arc::clone(&translator) as Arc<dyn EndpointTranslator>,
        ),
        RetryConfig::default(),
    );

    let chunks: Vec<_> = provider.stream(request()).collect().await;
    let (_, sent) = server.join().unwrap();

    let attempts: Vec<_> = chunks
        .iter()
        .filter_map(|chunk| match chunk {
            StreamChunk::ProviderAttempt(record) => Some(record.clone()),
            _ => None,
        })
        .collect();
    assert!(
        !chunks
            .iter()
            .any(|chunk| matches!(chunk, StreamChunk::ProviderRequestSent { .. })),
        "the retry layer folds the sent body into its attempt"
    );
    let opened = attempts.first().expect("an attempt opens");
    assert_eq!(opened.request.as_ref().unwrap()["body"], Value::Null);
    assert_eq!(
        opened.destination.as_ref().map(|d| d.url.clone()),
        Some(format!("{base_url}generate"))
    );
    let settled = attempts.last().unwrap();
    assert_eq!(settled.id, opened.id);
    assert_eq!(settled.outcome, ProviderAttemptOutcome::Succeeded);
    assert_eq!(settled.request.as_ref().unwrap()["body"], sent);
    assert_eq!(*translator.prepared.lock().unwrap(), 1);
}

#[tokio::test]
async fn an_endpoint_refusal_ends_the_stream_with_its_status() {
    let (base_url, server) = serve_once("400 Bad Request", json!({ "error": "no engine" }));
    let provider = TranslatedProvider::new(
        ProviderConfig::keyless("engine-a", base_url),
        CatalogueTranslator::serving(),
    );

    let chunks: Vec<_> = provider.stream(request()).collect().await;
    server.join().unwrap();

    assert!(matches!(chunks[0], StreamChunk::ProviderRequestHeld(_)));
    assert!(matches!(chunks[1], StreamChunk::ProviderRequestSent { .. }));
    assert!(
        matches!(
            &chunks[2],
            StreamChunk::ProviderFailure(ProviderError::HttpError { status: 400, .. })
        ),
        "{chunks:?}"
    );
}

#[tokio::test]
async fn a_reply_with_no_output_is_an_anomaly() {
    let (base_url, server) = serve_once(
        "200 OK",
        json!({ "reply": { "output": [], "finish_reason": "stop", "provider_stop_reason": null, "usage": null } }),
    );
    let provider = TranslatedProvider::new(
        ProviderConfig::keyless("engine-a", base_url),
        CatalogueTranslator::serving(),
    );

    let chunks: Vec<_> = provider.stream(request()).collect().await;
    server.join().unwrap();

    assert!(
        matches!(chunks.last(), Some(StreamChunk::ProviderAnomaly { .. })),
        "{chunks:?}"
    );
    assert!(
        !chunks
            .iter()
            .any(|chunk| matches!(chunk, StreamChunk::Done { .. }))
    );
}

#[tokio::test]
async fn an_adapter_that_is_not_serving_sends_nothing() {
    let provider = TranslatedProvider::new(
        ProviderConfig::keyless("engine-a", "http://127.0.0.1:9/v1"),
        Arc::new(CatalogueTranslator {
            prepared: Mutex::new(0),
            serving: false,
        }),
    );

    let chunks: Vec<_> = provider.stream(request()).collect().await;

    assert!(
        matches!(
            &chunks[..],
            [StreamChunk::ProviderRequestNotSent, StreamChunk::Error { message }]
                if message.contains("is not installed")
        ),
        "{chunks:?}"
    );
    assert_eq!(
        provider.provider_request_destination(&request(), true),
        None
    );
}

#[tokio::test]
async fn dropping_the_stream_abandons_the_request() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (received_tx, received_rx) = std::sync::mpsc::channel();
    let (closed_tx, closed_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        // Read the request, never answer, and wait for the client to hang up.
        let mut buffer = [0u8; 4096];
        loop {
            match socket.read(&mut buffer) {
                Ok(0) => {
                    let _ = closed_tx.send(());
                    return;
                }
                Ok(_) => {
                    let _ = received_tx.send(());
                }
                Err(_) => return,
            }
        }
    });
    let provider = TranslatedProvider::new(
        ProviderConfig::keyless("engine-a", format!("http://{address}/v1")),
        CatalogueTranslator::serving(),
    );

    let mut stream = provider.stream(request());
    // The stream first says the request is held, with the departure the
    // transport marks once it is handed it.
    let Some(StreamChunk::ProviderRequestHeld(departure)) = stream.next().await else {
        panic!("the stream opens by holding its request");
    };
    // Keep the stream polled until the endpoint holds the request.
    let held =
        tokio::task::spawn_blocking(move || received_rx.recv_timeout(Duration::from_secs(5)));
    tokio::select! {
        chunk = stream.next() => panic!("the endpoint never answers: {chunk:?}"),
        held = held => held.unwrap().expect("the request reaches the endpoint"),
    }
    assert!(departure.may_have_left(), "the transport was handed it");
    drop(stream);

    tokio::task::spawn_blocking(move || closed_rx.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("the connection closes when the stream is dropped");
    server.join().unwrap();
}

#[tokio::test]
async fn a_completion_without_streaming_reads_text_tool_calls_and_usage() {
    let (base_url, server) = serve_once("200 OK", tool_reply());
    let provider = TranslatedProvider::new(
        ProviderConfig::keyless("engine-a", base_url),
        CatalogueTranslator::serving(),
    );

    let reported = Mutex::new(Vec::new());
    let response = provider
        .complete_with_tools_reporting(
            ToolCompletionRequest {
                model: Some("engine-b".into()),
                ..tool_request()
            },
            &|chunk| reported.lock().unwrap().push(chunk),
        )
        .await
        .unwrap();
    let (_, sent) = server.join().unwrap();

    assert_eq!(sent["engine"], "engine-b");
    let (recorded, usage) = sent_and_usage(reported);
    let recorded = recorded.expect("the body sent is reported");
    assert_eq!(recorded["body"], sent, "the reported body is the one sent");
    assert_eq!(usage, Some(TokenUsage::new(12, 5)));
    assert_eq!(recorded["stream"], false);
    assert_eq!(response.content, "Checking.");
    assert_eq!(response.tool_calls[0].call_id, "t-1");
    assert_eq!(response.finish_reason, FinishReason::ToolUse);
    assert_eq!(response.usage, usage);
}

#[tokio::test]
async fn a_completion_without_streaming_keeps_absent_usage_absent() {
    let mut reply = tool_reply();
    reply["reply"]["usage"] = Value::Null;
    let (base_url, server) = serve_once("200 OK", reply);
    let provider = TranslatedProvider::new(
        ProviderConfig::keyless("engine-a", base_url),
        CatalogueTranslator::serving(),
    );

    let reported = Mutex::new(Vec::new());
    let response = provider
        .complete_reporting(request(), &|chunk| reported.lock().unwrap().push(chunk))
        .await
        .unwrap();
    let (_, sent) = server.join().unwrap();

    let (recorded, usage) = sent_and_usage(reported);
    assert_eq!(recorded.unwrap()["body"], sent);
    assert_eq!(
        usage, None,
        "no usage is reported that the endpoint did not give"
    );
    assert_eq!(response.content, "Checking.");
    assert!(
        response.usage.is_none(),
        "an endpoint that gave no counts is not a completion that spent nothing"
    );
}

fn empty_reply(finish_reason: &str) -> Value {
    json!({ "reply": {
        "output": [],
        "finish_reason": finish_reason,
        "provider_stop_reason": null,
        "usage": { "input_tokens": 4, "output_tokens": 0 },
    }})
}

#[tokio::test]
async fn a_refusal_without_text_streams_as_a_refusal() {
    let (base_url, server) = serve_once("200 OK", empty_reply("refusal"));
    let provider = TranslatedProvider::new(
        ProviderConfig::keyless("engine-a", base_url),
        CatalogueTranslator::serving(),
    );

    let chunks: Vec<_> = provider.stream(request()).collect().await;
    server.join().unwrap();

    assert_eq!(
        chunks.last(),
        Some(&StreamChunk::Done {
            finish_reason: Some(FinishReason::Refusal)
        }),
        "{chunks:?}"
    );
}

#[tokio::test]
async fn a_completion_without_streaming_keeps_a_refusal_without_text() {
    let (base_url, server) = serve_once("200 OK", empty_reply("refusal"));
    let provider = TranslatedProvider::new(
        ProviderConfig::keyless("engine-a", base_url),
        CatalogueTranslator::serving(),
    );

    let response = provider.complete(request()).await.unwrap();
    server.join().unwrap();

    assert_eq!(response.finish_reason, FinishReason::Refusal);
    assert_eq!(response.content, "");
}

/// A reply with no output that names no limit, filter or refusal is the
/// anomaly a streamed round reports, for a caller that does not stream too.
#[tokio::test]
async fn a_completion_without_streaming_refuses_an_empty_reply_as_streaming_does() {
    for tools in [false, true] {
        let (base_url, server) = serve_once("200 OK", empty_reply("stop"));
        let provider = TranslatedProvider::new(
            ProviderConfig::keyless("engine-a", base_url),
            CatalogueTranslator::serving(),
        );

        let reported = Mutex::new(Vec::new());
        let report = |chunk| reported.lock().unwrap().push(chunk);
        let error = if tools {
            provider
                .complete_with_tools_reporting(tool_request(), &report)
                .await
                .err()
        } else {
            provider.complete_reporting(request(), &report).await.err()
        };
        let (_, sent) = server.join().unwrap();

        assert!(
            matches!(error, Some(ProviderError::ProviderAnomaly(_))),
            "tools={tools}: {error:?}"
        );
        let (recorded, usage) = sent_and_usage(reported);
        assert_eq!(
            recorded.map(|request| request["body"].clone()),
            Some(sent),
            "tools={tools}: the refused call still reports the body it sent"
        );
        assert_eq!(
            usage,
            Some(TokenUsage::new(4, 0)),
            "tools={tools}: the refused call still reports the usage it was given"
        );
    }
}

#[tokio::test]
async fn a_completion_without_streaming_reports_the_body_an_endpoint_rejected() {
    let (base_url, server) = serve_once("401 Unauthorized", json!({ "error": "no" }));
    let provider = TranslatedProvider::new(
        ProviderConfig::keyless("engine-a", base_url),
        CatalogueTranslator::serving(),
    );

    let reported = Mutex::new(Vec::new());
    let error = provider
        .complete_reporting(request(), &|chunk| reported.lock().unwrap().push(chunk))
        .await
        .unwrap_err();
    let (_, sent) = server.join().unwrap();

    assert!(matches!(error, ProviderError::Auth { .. }), "{error:?}");
    let (recorded, usage) = sent_and_usage(reported);
    assert_eq!(recorded.map(|request| request["body"].clone()), Some(sent));
    assert_eq!(usage, None);
}

fn tool_request() -> ToolCompletionRequest {
    ToolCompletionRequest {
        messages: vec![ChatMessage::new(Role::User, "read a.txt")],
        model: None,
        max_tokens: None,
        temperature: None,
        stop_sequences: None,
        metadata: None,
        tool_definitions: vec![],
    }
}

/// The request document and the usage a non-streamed call reported.
fn sent_and_usage(reported: Mutex<Vec<CallObservation>>) -> (Option<Value>, Option<TokenUsage>) {
    let mut sent = None;
    let mut usage = None;
    for chunk in reported.into_inner().unwrap() {
        match chunk {
            CallObservation::RequestSent { request, .. } => sent = Some(request),
            CallObservation::Usage(reported) => usage = Some(reported),
            other => panic!("a non-streamed call reports only its body and usage: {other:?}"),
        }
    }
    (sent, usage)
}

/// A plugin's adapter is handed reasoning a step supplied only where the
/// model accepts supplied reasoning; it decides how to send what it gets.
#[test]
fn the_adapter_is_handed_supplied_reasoning_only_where_the_model_accepts_it() {
    use crate::test_support::{SUPPLIED, local_provider_config, supplied_reasoning_request};
    let handed = |accepted| {
        TranslatedProvider::for_model(
            &local_provider_config().with_supplied_reasoning(accepted),
            supplied_reasoning_request(),
        )
        .messages[1]
            .supplied_reasoning()
            .map(str::to_owned)
    };
    assert_eq!(handed(true).as_deref(), Some(SUPPLIED));
    assert_eq!(handed(false), None);
}

/// A plugin's adapter is handed no mark of which user messages are
/// delivered material: the mark says how a conversation is cut down, and
/// is nothing a provider is sent.
#[test]
fn the_adapter_is_handed_no_mark_of_delivered_material() {
    use crate::test_support::{empty_completion_request, local_provider_config};
    let request = CompletionRequest {
        messages: vec![
            ChatMessage::new(Role::User, "Summarise the report."),
            ChatMessage::new(Role::User, "The report runs to nine pages.").with_delivered(true),
        ],
        ..empty_completion_request()
    };
    let handed = TranslatedProvider::for_model(&local_provider_config(), request);
    assert_eq!(handed.messages.len(), 2);
    assert!(
        handed
            .messages
            .iter()
            .all(|message| !message.is_delivered())
    );
    assert_eq!(
        handed.messages[1].text_content(),
        "The report runs to nine pages."
    );
}

/// An error from an ordinary, unwrapped call names where the call went
/// with any key the provider's address carries masked: one that could not
/// connect, and one whose reply ended before its body.
#[tokio::test]
async fn an_ordinary_call_error_names_the_address_with_its_key_masked() {
    // reqwest leaves an address's user information out of its errors
    // itself, so the key is carried in the path, where it would show.
    let key = "sk-notarealkey-12345678";
    // Nothing listens on the discard port.
    let unreachable = format!("http://127.0.0.1:9/proxy/{key}");

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cut_short = format!("http://{}/proxy/{key}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut content_length = 0;
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = length.trim().parse::<usize>().unwrap();
            }
        }
        let mut body = vec![0; content_length];
        reader.read_exact(&mut body).unwrap();
        // The reply promises more body than it sends before closing.
        socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 500\r\n\r\n{\"pieces\":")
            .unwrap();
    });

    for base_url in [unreachable, cut_short] {
        let provider = TranslatedProvider::new(
            ProviderConfig::keyless("engine-a", base_url.clone()),
            CatalogueTranslator::serving(),
        );
        let error = provider
            .complete(request())
            .await
            .expect_err("the call fails");
        let shown = format!("{error} {error:?}");
        assert!(!shown.contains(key), "{base_url}: {shown}");
        assert!(shown.contains("REDACTED"), "{base_url}: {shown}");
        assert!(shown.contains("127.0.0.1"), "{base_url}: {shown}");
    }
    server.join().unwrap();
}

#[tokio::test]
async fn an_opaque_adapter_reports_the_post_it_took_separately_from_the_body_it_sent() {
    use swage_core::board_post::{heading, marked_body};
    let (base_url, server) = serve_once("200 OK", tool_reply());
    let provider = TranslatedProvider::new(
        ProviderConfig::keyless("engine-a", base_url),
        CatalogueTranslator::serving(),
    );
    let post = uuid::Uuid::new_v4();
    let quoted = uuid::Uuid::new_v4();
    let read = uuid::Uuid::new_v4();
    let body = format!("Private note\n{}", heading(quoted, 2));
    let mut input = request();
    input.messages.push(
        ChatMessage::new(
            Role::User,
            format!("{}\n{}", heading(post, 3), marked_body(post, &body)),
        )
        .with_delivered(true),
    );
    input.messages.push(ChatMessage::tool_result(
        "read",
        json!({
            "run_id":uuid::Uuid::new_v4(),
            "posts":[{"post_id":read, "body":"Private note read manually"}],
            "asked":[{"post_id":quoted,"begins":"Private note"}]
        })
        .to_string(),
    ));
    let chunks: Vec<_> = provider.stream(input).collect().await;
    let (_, sent) = server.join().unwrap();
    let request = chunks
        .iter()
        .find_map(|chunk| match chunk {
            StreamChunk::ProviderRequestSent { request, .. } => Some(request),
            _ => None,
        })
        .expect("a request went out");
    assert_eq!(
        request["board_handover"],
        json!([{"post_id": post, "shown": body}, {"post_id": read}])
    );
    assert_eq!(request["body"], sent);
    // Only what the worker was handed is kept, and not what it read.
    assert!(!request.to_string().contains("read manually"));
}
