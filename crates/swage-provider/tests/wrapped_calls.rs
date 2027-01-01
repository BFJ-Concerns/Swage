//! What stands around a provider's calls holds for every adapter: a stop
//! while an error reply is read is the call's outcome, a redirect never
//! carries a request past it, and a stop at a reply's end fails a reply
//! whose terminal event had already arrived.

#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};
use swage_core::{ChatMessage, CompletionRequest, ProviderError, Role, StreamChunk};
use swage_protocol::plugin::provider::ProviderReply;
use swage_provider::{
    Admitted, CallStopped, CallWrapper, EndpointRound, EndpointTranslator, LlmProvider,
    OpenAiVoiceProvider, OutgoingCall, ProviderConfig, ReplyReader, SpeechRequest,
    TranscriptionRequest, TranslatedProvider, VoiceModelRoutes, VoiceProvider,
    anthropic::AnthropicProvider, google::GoogleProvider, openai::OpenAiProvider,
    responses::ResponsesProvider,
};

const ERROR_BODY_STOP: &str = "PROBE-BODY-STOP";
const END_STOP: &str = "PROBE-END-STOP";

/// Stops a reply whose body says `endpoint failure`, or every reply at
/// its end when `stop_at_end` is set. Counts requests before they leave.
#[derive(Debug, Default)]
struct Probe {
    stop_at_end: bool,
    asked: Mutex<usize>,
}

#[async_trait]
impl CallWrapper for Probe {
    async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
        *self.asked.lock().unwrap() += 1;
        Ok(Admitted {
            reply: Some(Box::new(ProbeReader {
                provider: call.provider,
                stop_at_end: self.stop_at_end,
                read: Vec::new(),
            })),
            ..Admitted::default()
        })
    }
}

struct ProbeReader {
    provider: String,
    stop_at_end: bool,
    /// The body so far: what it says can arrive cut anywhere.
    read: Vec<u8>,
}

#[async_trait]
impl ReplyReader for ProbeReader {
    async fn head(
        &mut self,
        _status: reqwest::StatusCode,
        _headers: &HeaderMap,
    ) -> Result<Bytes, CallStopped> {
        Ok(Bytes::new())
    }
    async fn body(&mut self, bytes: Bytes) -> Result<Bytes, CallStopped> {
        self.read.extend_from_slice(&bytes);
        if String::from_utf8_lossy(&self.read).contains("endpoint failure") {
            return Err(stopped(&self.provider, ERROR_BODY_STOP));
        }
        Ok(bytes)
    }
    async fn end(&mut self) -> Result<Bytes, CallStopped> {
        if self.stop_at_end {
            return Err(stopped(&self.provider, END_STOP));
        }
        Ok(Bytes::new())
    }
}

fn stopped(provider: &str, reason: &str) -> CallStopped {
    CallStopped {
        provider: provider.to_owned(),
        reason: reason.to_owned(),
        address_refused: false,
    }
}

/// An endpoint that answers every request with `answer(path)`, a whole
/// HTTP response, and records each path it was sent.
fn endpoint(answer: impl Fn(&str) -> String + Send + 'static) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let paths = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&paths);
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let Ok(mut socket) = socket else { return };
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut content_length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = length.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; content_length];
            let _ = reader.read_exact(&mut body);
            drop(reader);
            let path = request_line
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_owned();
            seen.lock().unwrap().push(path.clone());
            let _ = socket.write_all(answer(&path).as_bytes());
        }
    });
    (base_url, paths)
}

fn response(status: &str, content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn failing(_path: &str) -> String {
    response(
        "500 Internal Server Error",
        "text/plain",
        "endpoint failure",
    )
}

fn redirecting(path: &str) -> String {
    format!(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: /redirected{path}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
}

fn request() -> CompletionRequest {
    CompletionRequest {
        messages: vec![ChatMessage::new(Role::User, "Hello")],
        model: None,
        effort: None,
        max_tokens: None,
        temperature: None,
        stop_sequences: None,
        metadata: None,
        tool_definitions: vec![],
    }
}

/// Answers nothing it is asked: the calls here end before a reply is read.
struct Unanswered;

#[async_trait]
impl EndpointTranslator for Unanswered {
    fn label(&self) -> &str {
        "translated"
    }
    fn completion_path_hint(&self) -> Option<String> {
        Some("/complete".to_owned())
    }
    async fn bind(self: Arc<Self>) -> Result<Arc<dyn EndpointRound>, ProviderError> {
        Ok(self)
    }
}

#[async_trait]
impl EndpointRound for Unanswered {
    fn completion_path(&self) -> &str {
        "/complete"
    }
    async fn prepare(
        &self,
        _default_model: &str,
        _request: &CompletionRequest,
    ) -> Result<Value, ProviderError> {
        Ok(json!({}))
    }
    async fn read_reply(&self, _answer: &Value) -> Result<ProviderReply, ProviderError> {
        Err(ProviderError::ProviderAnomaly(
            "no reply is read here".into(),
        ))
    }
}

type Build = fn(ProviderConfig) -> Box<dyn LlmProvider>;

/// An endpoint's whole HTTP response to a request for a path.
type Answer = fn(&str) -> String;

fn adapters() -> [(&'static str, Build); 5] {
    [
        ("chat completions", |config| {
            Box::new(OpenAiProvider::from_config(config))
        }),
        ("responses", |config| {
            Box::new(ResponsesProvider::from_config(config))
        }),
        ("anthropic", |config| {
            Box::new(AnthropicProvider::from_config(config))
        }),
        ("google", |config| {
            Box::new(GoogleProvider::from_config(config))
        }),
        ("plugin adapter", |config| {
            Box::new(TranslatedProvider::new(config, Arc::new(Unanswered)))
        }),
    ]
}

fn config(base_url: &str, probe: &Arc<Probe>) -> ProviderConfig {
    ProviderConfig::new("test-key", "test-model", base_url)
        .with_provider_id("hosted")
        .with_call_wrapper(Some(Arc::clone(probe) as Arc<dyn CallWrapper>))
}

fn is_stop(error: &ProviderError, reason: &str) -> bool {
    matches!(error, ProviderError::CallStopped { reason: given, .. } if given == reason)
        && !error.is_retriable()
}

fn ends_on_stop(chunks: &[StreamChunk], reason: &str) -> bool {
    matches!(chunks.last(), Some(StreamChunk::ProviderCallStopped { message, .. }) if message.contains(reason))
        && !chunks
            .iter()
            .any(|chunk| matches!(chunk, StreamChunk::Done { .. }))
}

#[tokio::test]
async fn a_stop_while_an_error_reply_is_read_is_the_calls_outcome() {
    for (name, build) in adapters() {
        let (base_url, paths) = endpoint(failing);
        let probe = Arc::new(Probe::default());
        let provider = build(config(&base_url, &probe));
        let error = provider.complete(request()).await.expect_err(name);
        assert!(is_stop(&error, ERROR_BODY_STOP), "{name}: {error:?}");
        let chunks: Vec<_> = provider.stream(request()).collect().await;
        assert!(ends_on_stop(&chunks, ERROR_BODY_STOP), "{name}: {chunks:?}");
        assert_eq!(paths.lock().unwrap().len(), 2, "{name}");
    }

    let (base_url, _paths) = endpoint(failing);
    let probe = Arc::new(Probe::default());
    let voice = OpenAiVoiceProvider::new(
        config(&base_url, &probe),
        VoiceModelRoutes {
            transcription_model: Some("listen".into()),
            speech_model: Some("speak".into()),
        },
    );
    let error = voice
        .synthesise(SpeechRequest {
            text: "hello".into(),
            voice: None,
            format: None,
        })
        .await
        .expect_err("speech");
    assert!(is_stop(&error, ERROR_BODY_STOP), "speech: {error:?}");
    let error = voice
        .transcribe(TranscriptionRequest {
            audio_bytes: b"RIFF".to_vec(),
            mime_type: "audio/wav".into(),
        })
        .await
        .expect_err("transcription");
    assert!(is_stop(&error, ERROR_BODY_STOP), "transcription: {error:?}");
}

#[tokio::test]
async fn a_wrapped_request_is_never_redirected_past_the_wrapper() {
    for (name, build) in adapters() {
        let (base_url, paths) = endpoint(redirecting);
        let probe = Arc::new(Probe::default());
        let (fallback_url, fallback_paths) = endpoint(failing);
        let provider = swage_provider::failover::FailoverProvider::new(
            vec![
                Arc::new(swage_provider::retry::RetryProvider::new_erased(
                    build(config(&base_url, &probe)),
                    Default::default(),
                )),
                Arc::from(build(config(&fallback_url, &probe))),
            ],
            Default::default(),
        );
        let error = provider.complete(request()).await.expect_err(name);
        assert!(
            matches!(error, ProviderError::Redirect { status: 307, .. }),
            "{name}: {error}"
        );
        let chunks = provider.stream(request()).collect::<Vec<_>>().await;
        assert!(
            matches!(chunks.last(), Some(StreamChunk::ProviderRedirected { .. })),
            "{name}: {chunks:?}"
        );
        assert!(fallback_paths.lock().unwrap().is_empty(), "{name}");
        let paths = paths.lock().unwrap();
        assert_eq!(paths.len(), 2, "{name}: {paths:?}");
        assert!(
            paths.iter().all(|path| !path.contains("/redirected")),
            "{name}: {paths:?}"
        );
        assert_eq!(*probe.asked.lock().unwrap(), 2, "{name}");
    }

    let (base_url, paths) = endpoint(redirecting);
    let probe = Arc::new(Probe::default());
    let voice = OpenAiVoiceProvider::new(
        config(&base_url, &probe),
        VoiceModelRoutes {
            transcription_model: Some("listen".into()),
            speech_model: Some("speak".into()),
        },
    );
    let _ = voice
        .synthesise(SpeechRequest {
            text: "hello".into(),
            voice: None,
            format: None,
        })
        .await;
    let _ = voice
        .transcribe(TranscriptionRequest {
            audio_bytes: b"RIFF".to_vec(),
            mime_type: "audio/wav".into(),
        })
        .await;
    let paths = paths.lock().unwrap();
    assert!(
        paths.iter().all(|path| !path.contains("/redirected")),
        "voice: {paths:?}"
    );
}

fn events(frames: &[Value], named: bool) -> String {
    frames
        .iter()
        .map(|frame| match named {
            true => format!(
                "event: {}\ndata: {frame}\n\n",
                frame["type"].as_str().unwrap()
            ),
            false => format!("data: {frame}\n\n"),
        })
        .collect()
}

fn streamed(body: String) -> String {
    response("200 OK", "text/event-stream", &body)
}

#[tokio::test]
async fn a_stop_at_a_finished_replys_end_fails_the_reply() {
    let replies: [(&str, Build, Answer); 4] = [
        (
            "chat completions",
            |config| Box::new(OpenAiProvider::from_config(config)),
            |_| {
                streamed(
                    events(
                        &[
                            json!({"choices":[{"delta":{"content":"hello"},"finish_reason":"stop"}]}),
                        ],
                        false,
                    ) + "data: [DONE]\n\n",
                )
            },
        ),
        (
            "responses",
            |config| Box::new(ResponsesProvider::from_config(config)),
            |_| {
                streamed(events(
                    &[
                        json!({"type":"response.output_text.delta","delta":"hello"}),
                        json!({"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":1,"output_tokens":1}}}),
                    ],
                    true,
                ))
            },
        ),
        (
            "anthropic",
            |config| Box::new(AnthropicProvider::from_config(config)),
            |_| {
                streamed(events(
                    &[
                        json!({"type":"message_start","message":{"usage":{"input_tokens":1,"output_tokens":1}}}),
                        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}),
                        json!({"type":"content_block_stop","index":0}),
                        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
                        json!({"type":"message_stop"}),
                    ],
                    true,
                ))
            },
        ),
        (
            "google",
            |config| Box::new(GoogleProvider::from_config(config)),
            |_| {
                streamed(events(
                    &[
                        json!({"candidates":[{"content":{"parts":[{"text":"hello"}]},"finishReason":"STOP"}]}),
                    ],
                    false,
                ))
            },
        ),
    ];
    for (name, build, answer) in replies {
        // Unwrapped, each reply finishes: the stop below is the wrapper's.
        let (base_url, _paths) = endpoint(answer);
        let finished: Vec<_> = build(ProviderConfig::new("test-key", "test-model", &base_url))
            .stream(request())
            .collect()
            .await;
        assert!(
            matches!(finished.last(), Some(StreamChunk::Done { .. })),
            "{name}: {finished:?}"
        );

        let probe = Arc::new(Probe {
            stop_at_end: true,
            ..Probe::default()
        });
        let chunks: Vec<_> = build(config(&base_url, &probe))
            .stream(request())
            .collect()
            .await;
        assert!(ends_on_stop(&chunks, END_STOP), "{name}: {chunks:?}");

        let base_url = endpoint(move |path| {
            let complete = answer(path);
            let (_, body) = complete.split_once("\r\n\r\n").unwrap();
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len() + 10
            )
        });
        // A body cut short after the provider's last word leaves the reply
        // as the provider gave it, and nothing sends it again.
        let (base_url, paths) = base_url;
        let chunks: Vec<_> = swage_provider::retry::RetryProvider::new_erased(
            build(config(&base_url, &Arc::new(Probe::default()))),
            Default::default(),
        )
        .stream(request())
        .collect()
        .await;
        assert!(
            matches!(chunks.last(), Some(StreamChunk::Done { .. })),
            "{name}: {chunks:?}"
        );
        assert_eq!(paths.lock().unwrap().len(), 1, "{name}");
    }
}

/// A reply the endpoint finished with nothing shown yet is the provider's
/// last word too: a content filter's incomplete response is not sent again
/// because the body after it could not be read.
#[tokio::test]
async fn a_filtered_reply_cut_short_after_its_end_is_not_sent_again() {
    let body = events(
        &[
            json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"content_filter"}}}),
        ],
        true,
    );
    let (base_url, paths) = endpoint(move |_| {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len() + 10
        )
    });
    let chunks: Vec<_> = swage_provider::retry::RetryProvider::new_erased(
        Box::new(ResponsesProvider::from_config(config(
            &base_url,
            &Arc::new(Probe::default()),
        ))),
        Default::default(),
    )
    .stream(request())
    .collect()
    .await;
    assert_eq!(paths.lock().unwrap().len(), 1, "{chunks:?}");
    assert!(
        !chunks
            .iter()
            .any(|chunk| matches!(chunk, StreamChunk::Error { .. })),
        "{chunks:?}"
    );
}

#[tokio::test]
async fn a_stop_at_the_end_of_a_reply_that_failed_part_way_is_the_calls_outcome() {
    let replies: [(&str, Build, Answer); 7] = [
        (
            "chat completions error object",
            |config| Box::new(OpenAiProvider::from_config(config)),
            |_| {
                streamed(events(
                    &[json!({"error":{"message":"upstream failed","type":"server_error"}})],
                    false,
                ))
            },
        ),
        (
            "chat completions invalid JSON",
            |config| Box::new(OpenAiProvider::from_config(config)),
            |_| streamed("data: {not json\n\n".to_owned()),
        ),
        (
            "responses failed",
            |config| Box::new(ResponsesProvider::from_config(config)),
            |_| {
                streamed(events(
                    &[
                        json!({"type":"response.failed","response":{"status":"failed","error":{"code":"server_error","message":"upstream failed"}}}),
                    ],
                    true,
                ))
            },
        ),
        (
            "responses invalid JSON",
            |config| Box::new(ResponsesProvider::from_config(config)),
            |_| streamed("event: response.completed\ndata: {not json\n\n".to_owned()),
        ),
        (
            "anthropic error event",
            |config| Box::new(AnthropicProvider::from_config(config)),
            |_| {
                streamed(events(
                    &[
                        json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
                    ],
                    true,
                ))
            },
        ),
        (
            "anthropic invalid JSON",
            |config| Box::new(AnthropicProvider::from_config(config)),
            |_| streamed("event: message_start\ndata: {not json\n\n".to_owned()),
        ),
        (
            "google invalid JSON",
            |config| Box::new(GoogleProvider::from_config(config)),
            |_| streamed("data: {not json\n\n".to_owned()),
        ),
    ];
    for (name, build, answer) in replies {
        // Unwrapped, each reply fails: the stop below is the wrapper's.
        let (base_url, _paths) = endpoint(answer);
        let failed: Vec<_> = build(ProviderConfig::new("test-key", "test-model", &base_url))
            .stream(request())
            .collect()
            .await;
        assert!(
            matches!(
                failed.last(),
                Some(StreamChunk::Error { .. } | StreamChunk::ProviderAnomaly { .. })
            ),
            "{name}: {failed:?}"
        );

        let probe = Arc::new(Probe {
            stop_at_end: true,
            ..Probe::default()
        });
        let chunks: Vec<_> = build(config(&base_url, &probe))
            .stream(request())
            .collect()
            .await;
        assert!(ends_on_stop(&chunks, END_STOP), "{name}: {chunks:?}");
    }
}

/// An endpoint that answers one request with `body` as the start of an
/// event stream and then holds the body open.
fn held_open(body: String) -> String {
    held_open_until(body, || std::thread::sleep(Duration::from_secs(30)))
}

fn held_open_until(body: String, wait: impl FnOnce() + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(socket.try_clone().unwrap());
        let mut content_length = 0;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = length.trim().parse().unwrap();
            }
        }
        let mut request = vec![0; content_length];
        let _ = reader.read_exact(&mut request);
        let _ = write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n",
            body.len()
        );
        wait();
        let _ = socket.write_all(b"0\r\n\r\n");
    });
    base_url
}

/// An endpoint that sends each of `parts` after its pause, as one chunked
/// event-stream reply, then holds the body open.
fn trickled(parts: Vec<(Duration, String)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(socket.try_clone().unwrap());
        let mut content_length = 0;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = length.trim().parse().unwrap();
            }
        }
        let mut request = vec![0; content_length];
        let _ = reader.read_exact(&mut request);
        let _ = write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n"
        );
        for (pause, part) in parts {
            std::thread::sleep(pause);
            let _ = write!(socket, "{:x}\r\n{part}\r\n", part.len());
        }
        std::thread::sleep(Duration::from_secs(30));
    });
    base_url
}

/// A wrapped Chat Completions reply whose trailer comes late, after its
/// finish event, still settles within the bound counted from that event.
#[tokio::test]
async fn a_late_trailer_does_not_stretch_a_finished_replys_bound() {
    let finish = events(
        &[
            json!({"choices": [{"index": 0, "delta": {"content": "hi"}, "finish_reason": "content_filter"}]}),
        ],
        false,
    );
    let base_url = trickled(vec![
        (Duration::ZERO, finish),
        (Duration::from_secs(6), "data: [DONE]\n\n".to_owned()),
    ]);
    let config = ProviderConfig::new("test-key", "test-model", &base_url)
        .with_call_wrapper(Some(Arc::new(Probe::default()) as Arc<dyn CallWrapper>));
    let started = std::time::Instant::now();
    let chunks: Vec<_> = OpenAiProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    let took = started.elapsed();
    assert!(
        took < Duration::from_secs(11),
        "settled after {took:?}: {chunks:?}"
    );
    assert!(
        matches!(chunks.last(), Some(StreamChunk::Done { .. })),
        "{chunks:?}"
    );
}

/// A failure the adapter already knows at the reply's end is reported
/// within the time a wrapper is given to finish a failed reply, however
/// long the endpoint holds the body open.
#[tokio::test]
async fn a_known_failure_is_reported_while_the_body_is_held_open() {
    let base_url = held_open(events(
        &[
            json!({"type":"message_start","message":{"usage":{"input_tokens":1,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_1","name":"read","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{not json"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":1}}),
            json!({"type":"message_stop"}),
        ],
        true,
    ));
    let provider = AnthropicProvider::from_config(config(&base_url, &Arc::new(Probe::default())));
    let chunks: Vec<_> =
        tokio::time::timeout(Duration::from_secs(6), provider.stream(request()).collect())
            .await
            .expect("the known failure is reported within its bound");
    assert!(
        matches!(chunks.last(), Some(StreamChunk::Error { .. })),
        "{chunks:?}"
    );
}

/// A Gemini reply whose last candidate carries a finish reason is finished
/// there, within the bound a wrapped reply's end is read for, whether or
/// not the endpoint closes the body after it.
#[tokio::test]
async fn a_gemini_finish_reason_settles_a_reply_held_open() {
    let base_url = held_open(events(
        &[json!({"candidates":[{"content":{"parts":[{"text":"hello"}]},"finishReason":"STOP"}]})],
        false,
    ));
    let provider =
        GoogleProvider::from_config(ProviderConfig::new("test-key", "test-model", &base_url));
    let chunks: Vec<_> = tokio::time::timeout(
        Duration::from_secs(12),
        provider.stream(request()).collect(),
    )
    .await
    .expect("the finish reason settles the reply");
    assert!(
        matches!(chunks.last(), Some(StreamChunk::Done { .. })),
        "{chunks:?}"
    );
}

/// The usage a Gemini stream reports in an event after its finish reason
/// is counted, and nothing else that event carries is added to the reply,
/// wrapped or not.
#[tokio::test]
async fn a_gemini_usage_event_after_the_finish_is_counted() {
    let frames = events(
        &[
            json!({"candidates":[{"content":{"parts":[{"text":"hello"}]},"finishReason":"STOP"}]}),
            json!({"candidates":[{"content":{"parts":[{"text":" more"}]},"finishReason":"SAFETY"}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":3}}),
        ],
        false,
    );
    for wrapped in [false, true] {
        let body = frames.clone();
        let (base_url, _paths) = endpoint(move |_| streamed(body.clone()));
        let mut config = ProviderConfig::new("test-key", "test-model", &base_url);
        if wrapped {
            config =
                config.with_call_wrapper(Some(Arc::new(Probe::default()) as Arc<dyn CallWrapper>));
        }
        let chunks: Vec<_> = GoogleProvider::from_config(config)
            .stream(request())
            .collect()
            .await;
        let usage = chunks.iter().rev().find_map(|chunk| match chunk {
            StreamChunk::Usage(usage) => Some(usage.clone()),
            _ => None,
        });
        assert_eq!(
            usage.map(|usage| (usage.input_tokens, usage.output_tokens)),
            Some((Some(7), Some(3))),
            "wrapped {wrapped}: {chunks:?}"
        );
        let text: String = chunks
            .iter()
            .filter_map(|chunk| match chunk {
                StreamChunk::Delta { content } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "hello", "wrapped {wrapped}");
        assert!(
            matches!(
                chunks.last(),
                Some(StreamChunk::Done {
                    finish_reason: Some(swage_core::FinishReason::Stop)
                })
            ),
            "wrapped {wrapped}: {chunks:?}"
        );
    }
}

/// Lets each request go once released, after telling that it was asked.
#[derive(Debug, Default)]
struct Deciding {
    asked: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl CallWrapper for Deciding {
    async fn before_send(&self, _call: OutgoingCall) -> Result<Admitted, CallStopped> {
        self.asked.notify_one();
        self.release.notified().await;
        Ok(Admitted::default())
    }
}

/// A call withdrawn while a wrapper decides on its request sends nothing,
/// whether its caller's token is cancelled or its stream is dropped, and
/// the wrapper's later Continue does not send it.
#[tokio::test]
async fn a_withdrawn_call_sends_nothing_after_its_wrapper_lets_it_go() {
    for drop_stream in [false, true] {
        let (base_url, paths) = endpoint(|_| response("200 OK", "application/json", "{}"));
        let wrapper = Arc::new(Deciding::default());
        let provider = swage_provider::retry::RetryProvider::new_erased(
            Box::new(OpenAiProvider::from_config(
                ProviderConfig::new("test-key", "test-model", &base_url)
                    .with_provider_id("hosted")
                    .with_call_wrapper(Some(Arc::clone(&wrapper) as Arc<dyn CallWrapper>)),
            )),
            Default::default(),
        );
        let token = tokio_util::sync::CancellationToken::new();
        let mut stream =
            swage_provider::withdrawal::withdrawn_with(&token, || provider.stream(request()));
        let reading = tokio::spawn(async move {
            let mut chunks = Vec::new();
            while let Some(chunk) = stream.next().await {
                chunks.push(chunk);
            }
            chunks
        });
        wrapper.asked.notified().await;
        if drop_stream {
            reading.abort();
        } else {
            token.cancel();
        }
        wrapper.release.notify_one();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(paths.lock().unwrap().is_empty(), "drop {drop_stream}");
        if !drop_stream {
            let chunks = reading.await.unwrap();
            assert!(
                matches!(
                    chunks.last(),
                    Some(StreamChunk::ProviderCallStopped { sent: false, .. })
                ),
                "{chunks:?}"
            );
        }
    }
}

/// Stops every request before it leaves.
#[derive(Debug)]
struct Vetoing;

#[async_trait]
impl CallWrapper for Vetoing {
    async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
        Err(stopped(&call.provider, "vetoed"))
    }
}

/// A request a wrapper stopped before it left is recorded, by every
/// adapter, as an attempt that was not sent.
#[tokio::test]
async fn a_vetoed_request_is_recorded_as_not_sent() {
    for (name, build) in adapters() {
        let (base_url, paths) = endpoint(failing);
        let provider = swage_provider::retry::RetryProvider::new_erased(
            build(
                ProviderConfig::new("test-key", "test-model", &base_url)
                    .with_provider_id("hosted")
                    .with_call_wrapper(Some(Arc::new(Vetoing) as Arc<dyn CallWrapper>)),
            ),
            Default::default(),
        );
        let chunks: Vec<_> = provider.stream(request()).collect().await;
        let settled = chunks.iter().rev().find_map(|chunk| match chunk {
            StreamChunk::ProviderAttempt(record) => Some(record.outcome),
            _ => None,
        });
        assert_eq!(
            settled,
            Some(swage_core::ProviderAttemptOutcome::NotSent),
            "{name}: {chunks:?}"
        );
        assert!(paths.lock().unwrap().is_empty(), "{name}");
    }
}

/// Sends every request with a body of its own in place of the one built.
#[derive(Debug)]
struct Rewriting;

#[async_trait]
impl CallWrapper for Rewriting {
    async fn before_send(&self, _call: OutgoingCall) -> Result<Admitted, CallStopped> {
        Ok(Admitted {
            body: Some(Bytes::from_static(br#"{"rewritten":true}"#)),
            ..Admitted::default()
        })
    }
}

/// What a call through `wrapper` reported as sent, unstreamed, and what
/// its streamed attempt's record holds as the request.
async fn reported_requests(
    build: Build,
    wrapper: Arc<dyn CallWrapper>,
) -> (Vec<Value>, Option<Value>) {
    let (base_url, _paths) = endpoint(|_| response("400 Bad Request", "text/plain", "refused"));
    let config = || {
        ProviderConfig::new("test-key", "test-model", &base_url)
            .with_provider_id("hosted")
            .with_call_wrapper(Some(Arc::clone(&wrapper)))
    };
    let sent = Mutex::new(Vec::new());
    let _ = build(config())
        .complete_reporting(request(), &|observation| {
            if let swage_provider::CallObservation::RequestSent { request, .. } = observation {
                sent.lock().unwrap().push(request);
            }
        })
        .await;
    let chunks: Vec<_> =
        swage_provider::retry::RetryProvider::new_erased(build(config()), Default::default())
            .stream(request())
            .collect()
            .await;
    let attempt = chunks.iter().rev().find_map(|chunk| match chunk {
        StreamChunk::ProviderAttempt(record) => record.request.clone(),
        _ => None,
    });
    (sent.into_inner().unwrap(), attempt)
}

/// A request a wrapper stopped is never reported as sent, and one it
/// rewrote is reported, and held by its attempt's record, as it left.
#[tokio::test]
async fn a_request_is_recorded_as_sent_only_as_it_left() {
    for (name, build) in adapters() {
        let (sent, _) = reported_requests(build, Arc::new(Vetoing)).await;
        assert!(sent.is_empty(), "{name}: {sent:?}");

        let (sent, attempt) = reported_requests(build, Arc::new(Rewriting)).await;
        assert_eq!(sent.len(), 1, "{name}: {sent:?}");
        assert_eq!(sent[0]["body"], json!({"rewritten": true}), "{name}");
        assert_eq!(
            attempt.map(|request| request["body"].clone()),
            Some(json!({"rewritten": true})),
            "{name}"
        );
    }
}

/// Each adapter's reply finished by its provider, with the event that
/// finishes it, as a body to send.
fn finished_replies() -> [(&'static str, Build, String); 4] {
    [
        (
            "chat completions",
            |config| Box::new(OpenAiProvider::from_config(config)),
            events(
                &[json!({"choices":[{"delta":{},"finish_reason":"content_filter"}]})],
                false,
            ),
        ),
        (
            "responses",
            |config| Box::new(ResponsesProvider::from_config(config)),
            events(
                &[
                    json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"content_filter"}}}),
                ],
                true,
            ),
        ),
        (
            "anthropic",
            |config| Box::new(AnthropicProvider::from_config(config)),
            events(
                &[
                    json!({"type":"message_start","message":{"usage":{"input_tokens":1,"output_tokens":1}}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
                    json!({"type":"message_stop"}),
                ],
                true,
            ),
        ),
        (
            "google",
            |config| Box::new(GoogleProvider::from_config(config)),
            events(
                &[
                    json!({"candidates":[{"content":{"parts":[{"text":"hello"}]},"finishReason":"SAFETY"}]}),
                ],
                false,
            ),
        ),
    ]
}

/// What follows a provider's final event — a malformed frame, an error —
/// does not undo the reply, wrapped or not, and nothing sends it again.
#[tokio::test]
async fn a_malformed_frame_after_the_final_event_does_not_resend_the_reply() {
    for (name, build, finished) in finished_replies() {
        for wrapped in [false, true] {
            let body = format!("{finished}data: {{not json\n\ndata: [DONE]\n\n");
            let (base_url, paths) = endpoint(move |_| streamed(body.clone()));
            let mut config = ProviderConfig::new("test-key", "test-model", &base_url);
            if wrapped {
                config = config
                    .with_call_wrapper(Some(Arc::new(Probe::default()) as Arc<dyn CallWrapper>));
            }
            let chunks: Vec<_> =
                swage_provider::retry::RetryProvider::new_erased(build(config), Default::default())
                    .stream(request())
                    .collect()
                    .await;
            assert_eq!(
                paths.lock().unwrap().len(),
                1,
                "{name} wrapped {wrapped}: {chunks:?}"
            );
            assert!(
                !chunks
                    .iter()
                    .any(|chunk| matches!(chunk, StreamChunk::Error { .. })),
                "{name} wrapped {wrapped}: {chunks:?}"
            );
        }
    }
}

/// A body held open after the provider's final event settles the reply
/// within the bound a wrapped reply's end is read for, wrapped or not.
#[tokio::test]
async fn a_body_held_open_after_the_final_event_settles_within_its_bound() {
    for (name, build, finished) in finished_replies() {
        for wrapped in [false, true] {
            // One wrapped case is enough to wait out the bound.
            if wrapped && name != "chat completions" {
                continue;
            }
            let base_url = held_open(finished.clone());
            let mut config = ProviderConfig::new("test-key", "test-model", &base_url);
            if wrapped {
                config = config
                    .with_call_wrapper(Some(Arc::new(Probe::default()) as Arc<dyn CallWrapper>));
            }
            let chunks: Vec<_> = tokio::time::timeout(
                Duration::from_secs(12),
                build(config).stream(request()).collect(),
            )
            .await
            .unwrap_or_else(|_| panic!("{name} wrapped {wrapped} never settled"));
            assert!(
                matches!(
                    chunks.last(),
                    Some(StreamChunk::Done { .. } | StreamChunk::ProviderAnomaly { .. })
                ),
                "{name} wrapped {wrapped}: {chunks:?}"
            );
        }
    }
}

/// A key carried in a provider's address: lower-case letters alone, as
/// some keys are.
const ADDRESS_KEY: &str = "notarealkeyatall";

/// Every adapter's configuration for `base_url` with [`ADDRESS_KEY`] in
/// its path, wrapped or not.
fn keyed_config(base_url: &str, wrapped: bool) -> ProviderConfig {
    let config = ProviderConfig::new(
        "test-key",
        "test-model",
        format!("{base_url}/proxy/{ADDRESS_KEY}/v1"),
    );
    if wrapped {
        config.with_call_wrapper(Some(Arc::new(Probe::default()) as Arc<dyn CallWrapper>))
    } else {
        config
    }
}

/// What a call reported as sent, and the error it ended on, unstreamed;
/// and what its stream yielded.
async fn keyed_call(
    build: Build,
    base_url: &str,
    wrapped: bool,
) -> (usize, String, Vec<StreamChunk>) {
    let sent = Mutex::new(0);
    let outcome = build(keyed_config(base_url, wrapped))
        .complete_reporting(request(), &|observation| {
            if let swage_provider::CallObservation::RequestSent { .. } = observation {
                *sent.lock().unwrap() += 1;
            }
        })
        .await;
    let chunks = build(keyed_config(base_url, wrapped))
        .stream(request())
        .collect()
        .await;
    (sent.into_inner().unwrap(), format!("{outcome:?}"), chunks)
}

/// An address that refuses every connection, and the socket holding its
/// port: bound but never listening, so no other test's endpoint can take
/// the port while it is held.
fn refusing() -> (tokio::net::TcpSocket, String) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let base_url = format!("http://{}", socket.local_addr().unwrap());
    (socket, base_url)
}

/// A request that could not reach its endpoint is never reported as sent,
/// and its failure names where it went with no key the address carries,
/// wrapped or not.
#[tokio::test]
async fn an_unreachable_endpoint_is_not_sent_to_and_its_failure_names_no_key() {
    let (_closed, base_url) = refusing();
    for (name, build) in adapters() {
        for wrapped in [false, true] {
            let (sent, outcome, chunks) = keyed_call(build, &base_url, wrapped).await;
            assert_eq!(sent, 0, "{name} wrapped {wrapped}: {outcome}");
            assert!(
                outcome.starts_with("Err"),
                "{name} wrapped {wrapped}: {outcome}"
            );
            assert!(
                !outcome.contains(ADDRESS_KEY),
                "{name} wrapped {wrapped}: {outcome}"
            );
            assert!(
                outcome.contains("/proxy/REDACTED/v1"),
                "{name} wrapped {wrapped} names where it went: {outcome}"
            );
            assert!(
                chunks.iter().any(|chunk| matches!(
                    chunk,
                    StreamChunk::ProviderFailure(ProviderError::NotConnected(reason))
                        if reason.contains("/proxy/REDACTED/v1")
                )),
                "{name} wrapped {wrapped} names where the stream went: {chunks:?}"
            );
            let chunks = format!("{chunks:?}");
            assert!(
                !chunks.contains(ADDRESS_KEY),
                "{name} wrapped {wrapped}: {chunks}"
            );
        }
    }
}

/// A provider echoing its own address in a reply — an error event in a
/// stream, an error body unstreamed — hands on no key the address carries.
#[tokio::test]
async fn a_reply_echoing_its_address_hands_on_no_key() {
    let echo = format!("no such route /proxy/{ADDRESS_KEY}/v1");
    let error = json!({"error": {"type": "invalid_request_error", "message": echo}});
    let typed =
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": echo}});
    let replies: [(&str, Build, String); 4] = [
        (
            "chat completions",
            adapters()[0].1,
            events(std::slice::from_ref(&error), false),
        ),
        (
            "responses",
            adapters()[1].1,
            events(&[json!({"type": "error", "message": echo})], true),
        ),
        ("anthropic", adapters()[2].1, events(&[typed], true)),
        (
            "google",
            adapters()[3].1,
            events(
                &[
                    json!({"candidates": [{"content": {"role": "model", "parts": [{"text": echo}]}}]}),
                ],
                false,
            ),
        ),
    ];
    for (name, build, stream) in replies {
        // Each call is made unstreamed, then streamed.
        let unstreamed = error.to_string();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let (base_url, paths) = endpoint(move |_| {
            if calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .is_multiple_of(2)
            {
                response("200 OK", "application/json", &unstreamed)
            } else {
                streamed(stream.clone())
            }
        });
        for wrapped in [false, true] {
            let (_, outcome, chunks) = keyed_call(build, &base_url, wrapped).await;
            assert!(
                !outcome.contains(ADDRESS_KEY),
                "{name} wrapped {wrapped}: {outcome}"
            );
            let chunks = format!("{chunks:?}");
            assert!(
                !chunks.contains(ADDRESS_KEY),
                "{name} wrapped {wrapped}: {chunks}"
            );
            assert!(
                chunks.contains("REDACTED"),
                "{name} wrapped {wrapped}: {chunks}"
            );
        }
        assert!(!paths.lock().unwrap().is_empty(), "{name}");
    }
}

/// An attempt whose request could not reach its endpoint is recorded as
/// not sent, by every adapter, wrapped or not.
#[tokio::test]
async fn an_unreachable_attempt_is_recorded_as_not_sent() {
    let (_closed, base_url) = refusing();
    for (name, build) in adapters() {
        for wrapped in [false, true] {
            let provider = swage_provider::retry::RetryProvider::new_erased(
                build(keyed_config(&base_url, wrapped)),
                swage_provider::retry::RetryConfig {
                    max_retries: 0,
                    ..Default::default()
                },
            );
            let chunks: Vec<_> = provider.stream(request()).collect().await;
            let settled = chunks.iter().rev().find_map(|chunk| match chunk {
                StreamChunk::ProviderAttempt(record) if record.ended_at_ms.is_some() => {
                    Some(record.outcome)
                }
                _ => None,
            });
            assert_eq!(
                settled,
                Some(swage_core::ProviderAttemptOutcome::NotSent),
                "{name} wrapped {wrapped}: {chunks:?}"
            );
        }
    }
}

/// A Chat Completions reply that finishes twice keeps its first finish:
/// the reply is not sent again, and its outcome is the first.
#[tokio::test]
async fn a_second_finish_event_does_not_undo_the_first() {
    let frames = events(
        &[
            json!({"choices": [{"index": 0, "delta": {"content": "hi"}, "finish_reason": "content_filter"}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        ],
        false,
    ) + "data: [DONE]\n\n";
    for wrapped in [false, true] {
        let body = frames.clone();
        let (base_url, paths) = endpoint(move |_| streamed(body.clone()));
        let mut config = ProviderConfig::new("test-key", "test-model", &base_url);
        if wrapped {
            config =
                config.with_call_wrapper(Some(Arc::new(Probe::default()) as Arc<dyn CallWrapper>));
        }
        let provider = swage_provider::retry::RetryProvider::new_erased(
            Box::new(OpenAiProvider::from_config(config)),
            swage_provider::retry::RetryConfig {
                max_retries: 1,
                ..Default::default()
            },
        );
        let chunks: Vec<_> = provider.stream(request()).collect().await;
        assert_eq!(
            paths.lock().unwrap().len(),
            1,
            "wrapped {wrapped}: {chunks:?}"
        );
        assert!(
            chunks.iter().any(|chunk| matches!(
                chunk,
                StreamChunk::Done {
                    finish_reason: Some(swage_core::FinishReason::ContentFilter)
                }
            )),
            "wrapped {wrapped}: {chunks:?}"
        );
    }
}

/// Gemini's refusal to follow a redirect to another origin holds for its
/// calls, streamed or not: the other origin is never sent the request.
#[tokio::test]
async fn a_gemini_call_is_not_redirected_to_another_origin() {
    for status in ["307 Temporary Redirect", "308 Permanent Redirect"] {
        let (elsewhere, reached) = endpoint(|_| response("200 OK", "application/json", "{}"));
        let (base_url, _paths) = endpoint(move |_| {
            format!(
                "HTTP/1.1 {status}\r\nLocation: {elsewhere}/taken\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
        });
        let provider =
            GoogleProvider::from_config(ProviderConfig::new("test-key", "test-model", &base_url));
        let _ = provider.complete(request()).await;
        let _: Vec<_> = provider.stream(request()).collect().await;
        assert!(reached.lock().unwrap().is_empty(), "{status}");
    }
}

/// Each streaming adapter's reply carrying `text` as its content, whole and
/// as an event stream.
fn content_replies(text: &str) -> [(&'static str, Build, String, String); 4] {
    [
        (
            "chat completions",
            adapters()[0].1,
            json!({"choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}]}).to_string(),
            events(
                &[json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]})],
                false,
            ),
        ),
        (
            "responses",
            adapters()[1].1,
            json!({"status": "completed", "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}]}).to_string(),
            events(
                &[
                    json!({"type": "response.output_text.delta", "delta": text}),
                    json!({"type": "response.completed", "response": {"status": "completed"}}),
                ],
                true,
            ),
        ),
        (
            "anthropic",
            adapters()[2].1,
            json!({"type": "message", "role": "assistant", "content": [{"type": "text", "text": text}], "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 1}}).to_string(),
            events(
                &[
                    json!({"type": "message_start", "message": {"usage": {"input_tokens": 1, "output_tokens": 1}}}),
                    json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                    json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
                    json!({"type": "content_block_stop", "index": 0}),
                    json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 1}}),
                    json!({"type": "message_stop"}),
                ],
                true,
            ),
        ),
        (
            "google",
            adapters()[3].1,
            json!({"candidates": [{"content": {"role": "model", "parts": [{"text": text}]}, "finishReason": "STOP"}]}).to_string(),
            events(
                &[json!({"candidates": [{"content": {"role": "model", "parts": [{"text": text}]}, "finishReason": "STOP"}]})],
                false,
            ),
        ),
    ]
}

/// A reply whose content repeats the address's key — as written, or with
/// JSON escapes standing for its characters — hands on no key, streamed or
/// not, wrapped or not.
#[tokio::test]
async fn reply_content_repeating_the_address_hands_on_no_key() {
    let escaped = format!("\\u{:04x}{}", ADDRESS_KEY.as_bytes()[0], &ADDRESS_KEY[1..]);
    for written in [ADDRESS_KEY.to_owned(), escaped] {
        for (name, build, whole, stream) in content_replies(&format!("bad key {ADDRESS_KEY}")) {
            let whole = whole.replace(ADDRESS_KEY, &written);
            let stream = stream.replace(ADDRESS_KEY, &written);
            // Each call is made unstreamed, then streamed.
            let calls = std::sync::atomic::AtomicUsize::new(0);
            let (base_url, _paths) = endpoint(move |_| {
                if calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    .is_multiple_of(2)
                {
                    response("200 OK", "application/json", &whole)
                } else {
                    streamed(stream.clone())
                }
            });
            for wrapped in [false, true] {
                let (_, outcome, chunks) = keyed_call(build, &base_url, wrapped).await;
                let chunks = format!("{chunks:?}");
                for seen in [&outcome, &chunks] {
                    assert!(
                        !seen.contains(ADDRESS_KEY) && seen.contains("bad key REDACTED"),
                        "{name} {written} wrapped {wrapped}: {seen}"
                    );
                }
            }
        }
    }
}

/// What a provider answers beside a streamed reply's body — the reply's id
/// in its headers, the names of its events — hands on no key the address
/// carries, wrapped or not.
#[tokio::test]
async fn a_reply_id_or_event_name_repeating_the_address_hands_on_no_key() {
    for (name, build, _, stream) in content_replies("hello") {
        let Some(last_name) = stream.rfind("event: ") else {
            continue;
        };
        let name_end = last_name + stream[last_name..].find('\n').unwrap();
        let stream = format!(
            "{}event: {ADDRESS_KEY}{}",
            &stream[..last_name],
            &stream[name_end..]
        );
        let (base_url, _paths) = endpoint(move |_| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nx-request-id: req-{ADDRESS_KEY}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",
                stream.len()
            )
        });
        for wrapped in [false, true] {
            let chunks: Vec<_> = build(keyed_config(&base_url, wrapped))
                .stream(request())
                .collect()
                .await;
            let witness = chunks
                .iter()
                .rev()
                .find_map(|chunk| match chunk {
                    StreamChunk::ProviderResponseWitness(witness) => Some(witness),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{name} wrapped {wrapped}: {chunks:?}"));
            assert_eq!(
                witness.request_id.as_deref(),
                Some("req-REDACTED"),
                "{name} wrapped {wrapped}"
            );
            assert_eq!(
                witness.terminal_event.as_deref(),
                Some("REDACTED"),
                "{name} wrapped {wrapped}"
            );
            let chunks = format!("{chunks:?}");
            assert!(
                !chunks.contains(ADDRESS_KEY),
                "{name} wrapped {wrapped}: {chunks}"
            );
        }
    }
}

/// A request its endpoint received and redirected is reported as sent, and
/// its attempt recorded as sent, though the redirect leads to an address
/// that refuses the onward connection: by every adapter, wrapped or not,
/// for 307 and 308.
#[tokio::test]
async fn a_request_redirected_to_a_refusing_address_was_sent() {
    let (_closed, refused) = refusing();
    for status in ["307 Temporary Redirect", "308 Permanent Redirect"] {
        let location = format!("{refused}/next");
        let (base_url, _paths) = endpoint(move |_| {
            format!(
                "HTTP/1.1 {status}\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
        });
        for (name, build) in adapters() {
            for wrapped in [false, true] {
                let (sent, outcome, _) = keyed_call(build, &base_url, wrapped).await;
                assert_eq!(sent, 1, "{status} {name} wrapped {wrapped}: {outcome}");
                let provider = swage_provider::retry::RetryProvider::new_erased(
                    build(keyed_config(&base_url, wrapped)),
                    swage_provider::retry::RetryConfig {
                        max_retries: 0,
                        ..Default::default()
                    },
                );
                let chunks: Vec<_> = provider.stream(request()).collect().await;
                let settled = chunks.iter().rev().find_map(|chunk| match chunk {
                    StreamChunk::ProviderAttempt(record) if record.ended_at_ms.is_some() => {
                        Some(record.outcome)
                    }
                    _ => None,
                });
                assert_ne!(
                    settled,
                    Some(swage_core::ProviderAttemptOutcome::NotSent),
                    "{status} {name} wrapped {wrapped}: {chunks:?}"
                );
                assert!(
                    settled.is_some(),
                    "{status} {name} wrapped {wrapped}: {chunks:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_known_failure_closes_waiting_calls_before_the_wrapper_finishes() {
    let replies: [(Build, String); 4] = [
        (
            |config| Box::new(OpenAiProvider::from_config(config)),
            events(
                &[
                    json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"read","arguments":"{}"}},{"index":1,"id":"b","function":{"name":"write","arguments":"{}"}}]}}]}),
                    json!({"error":{"message":"upstream failed","type":"server_error"}}),
                ],
                false,
            ),
        ),
        (
            |config| Box::new(ResponsesProvider::from_config(config)),
            events(
                &[
                    json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"a","name":"read","arguments":"{}"}}),
                    json!({"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","call_id":"b","name":"write","arguments":"{}"}}),
                    json!({"type":"response.failed","response":{"status":"failed","error":{"code":"server_error","message":"upstream failed"}}}),
                ],
                true,
            ),
        ),
        (
            |config| Box::new(AnthropicProvider::from_config(config)),
            events(
                &[
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"a","name":"read","input":{"page":1}}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"b","name":"write","input":{"page":2}}}),
                    json!({"type":"content_block_stop","index":1}),
                    json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
                ],
                true,
            ),
        ),
        (
            |config| Box::new(GoogleProvider::from_config(config)),
            events(
                &[
                    json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"page":1}}},{"functionCall":{"name":"write","args":{"page":2}}}]}}]}),
                    json!({"error":{"message":"upstream failed"}}),
                ],
                false,
            ),
        ),
    ];
    for (build, frames) in replies {
        for stop_at_end in [false, true] {
            let (release, released) = std::sync::mpsc::channel();
            let base_url = held_open_until(frames.clone(), move || {
                let _ = released.recv_timeout(Duration::from_secs(10));
            });
            let probe = Arc::new(Probe {
                stop_at_end,
                ..Probe::default()
            });
            let mut stream = build(config(&base_url, &probe)).stream(request());
            let mut calls = 0;
            let closed = tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(chunk) = stream.next().await {
                    match chunk {
                        StreamChunk::ToolUse { .. } | StreamChunk::ToolUseAt { .. } => calls += 1,
                        StreamChunk::ToolCallsClosed => return true,
                        _ => {}
                    }
                }
                false
            })
            .await
            .unwrap_or(false);
            let _ = release.send(());
            assert_eq!(calls, 2, "{frames}");
            assert!(closed, "admission stayed open for {frames}");
            let rest: Vec<_> = stream.collect().await;
            if stop_at_end {
                assert!(ends_on_stop(&rest, END_STOP), "{rest:?}");
            } else {
                assert!(
                    matches!(
                        rest.last(),
                        Some(StreamChunk::Error { .. } | StreamChunk::ProviderFailure(_))
                    ),
                    "{rest:?}"
                );
            }
        }
    }
}

/// A reply that failed with nothing in it was never answered, so the next
/// attempt answers for it, whether that is a retry or another provider. One
/// that had already handed over a call is not asked for again.
#[tokio::test]
async fn an_empty_failure_leaves_the_next_attempt_free_to_call_a_tool() {
    use swage_core::{FinishReason, ProviderAttemptOutcome};
    use swage_provider::failover::FailoverProvider;
    use swage_provider::retry::{RetryConfig, RetryProvider};

    fn chat(config: ProviderConfig) -> Box<dyn LlmProvider> {
        Box::new(OpenAiProvider::from_config(config))
    }
    fn anthropic(config: ProviderConfig) -> Box<dyn LlmProvider> {
        Box::new(AnthropicProvider::from_config(config))
    }
    fn google(config: ProviderConfig) -> Box<dyn LlmProvider> {
        Box::new(GoogleProvider::from_config(config))
    }
    fn responses(config: ProviderConfig) -> Box<dyn LlmProvider> {
        Box::new(ResponsesProvider::from_config(config))
    }
    let gemini = |reason: &str| {
        events(
            &[
                json!({"candidates":[{"finishReason":reason}],"usageMetadata":{"promptTokenCount":3}}),
            ],
            false,
        )
    };
    let gemini_call = || {
        events(
            &[
                json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"page":1}}}]}}]}),
            ],
            false,
        )
    };
    let call = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"read","arguments":"{\"page\":1}"}}]}}]});
    let failed = json!({"error":{"message":"upstream failed","type":"server_error"}});
    let two_ids = |before: &[Value]| {
        let mut frames = before.to_vec();
        frames.extend([
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"item_b","call_id":"b","name":"write"}}),
            json!({"type":"response.output_text.delta","output_index":1,"item_id":"item_c","delta":"More."}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ]);
        events(&frames, true)
    };
    // Each failing reply, and whether it had handed over a call first.
    let replies: [(&str, Build, String, bool); 12] = [
        (
            "Anthropic unreadable call before a whole one",
            anthropic,
            events(
                &[
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"a","name":"write","input":{}}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"page\":"}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"b","name":"write","input":{"page":2}}}),
                    json!({"type":"content_block_stop","index":1}),
                    json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
                    json!({"type":"message_stop"}),
                ],
                true,
            ),
            false,
        ),
        (
            "chat unreadable call before a whole one",
            chat,
            events(
                &[
                    json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"write","arguments":"{\"page\":}"}}]}}]}),
                    json!({"choices":[{"delta":{"tool_calls":[{"index":1,"id":"b","function":{"name":"write","arguments":"{}"}}]}}]}),
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                ],
                false,
            ),
            false,
        ),
        (
            "chat error",
            chat,
            events(std::slice::from_ref(&failed), false),
            false,
        ),
        (
            "Anthropic timeout",
            anthropic,
            events(
                &[
                    json!({"type":"message_start","message":{"usage":{"input_tokens":3}}}),
                    json!({"type":"message_delta","delta":{"stop_reason":"server_timeout"}}),
                    json!({"type":"message_stop"}),
                ],
                true,
            ),
            false,
        ),
        (
            "Gemini malformed call",
            google,
            gemini("MALFORMED_FUNCTION_CALL"),
            false,
        ),
        (
            "Gemini malformed response",
            google,
            gemini("MALFORMED_RESPONSE"),
            false,
        ),
        (
            "Responses incomplete item",
            responses,
            events(
                &[
                    json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","status":"incomplete","content":[]}}),
                    json!({"type":"response.incomplete","response":{"status":"incomplete"}}),
                ],
                true,
            ),
            false,
        ),
        (
            "Responses item under two ids",
            responses,
            two_ids(&[]),
            false,
        ),
        (
            "Responses item under two ids after a call",
            responses,
            two_ids(&[
                json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"item_a","call_id":"a","name":"read","arguments":"{\"page\":1}"}}),
            ]),
            true,
        ),
        (
            "chat error after a call",
            chat,
            events(&[call.clone(), failed], false),
            true,
        ),
        (
            "Anthropic timeout after a call",
            anthropic,
            events(
                &[
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"a","name":"read","input":{"page":1}}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"message_delta","delta":{"stop_reason":"server_timeout"}}),
                    json!({"type":"message_stop"}),
                ],
                true,
            ),
            true,
        ),
        (
            "Gemini malformed call after a call",
            google,
            gemini_call() + &gemini("MALFORMED_FUNCTION_CALL"),
            true,
        ),
    ];
    let answer = events(
        &[
            call,
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
        ],
        false,
    );
    let gemini_answer = gemini_call() + &gemini("STOP");
    let answers: [(Build, String); 4] = [
        (chat, answer.clone()),
        (
            anthropic,
            events(
                &[
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"a","name":"read","input":{"page":1}}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
                    json!({"type":"message_stop"}),
                ],
                true,
            ),
        ),
        (google, gemini_answer),
        (
            responses,
            events(
                &[
                    json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"a","name":"read","arguments":"{\"page\":1}"}}),
                    json!({"type":"response.completed","response":{"status":"completed"}}),
                ],
                true,
            ),
        ),
    ];
    for (name, build, failing, called) in replies {
        for retried in [true, false] {
            let name = format!(
                "{name}, {}",
                if retried { "retried" } else { "failed over" }
            );
            let (_, good) = answers
                .iter()
                .find(|(other, _)| std::ptr::fn_addr_eq(*other, build))
                .unwrap();
            let sent = Arc::new(Mutex::new(0));
            let count = Arc::clone(&sent);
            let (failing, good) = (failing.clone(), good.clone());
            let (first_url, _) = endpoint(move |_| {
                let mut count = count.lock().unwrap();
                *count += 1;
                streamed(if *count == 1 {
                    failing.clone()
                } else {
                    good.clone()
                })
            });
            let other = answer.clone();
            let (second_url, others) = endpoint(move |_| streamed(other.clone()));
            let attempts = |provider, max_retries| {
                Arc::new(RetryProvider::new_erased(
                    provider,
                    RetryConfig {
                        max_retries,
                        initial_backoff: Duration::ZERO,
                        ..RetryConfig::default()
                    },
                ))
            };
            let probe = Arc::new(Probe::default());
            let provider = FailoverProvider::new(
                vec![
                    attempts(build(config(&first_url, &probe)), u32::from(retried)),
                    attempts(chat(config(&second_url, &probe)), 0),
                ],
                Default::default(),
            );
            let chunks: Vec<_> = provider.stream(request()).collect().await;
            let calls: Vec<_> = chunks
                .iter()
                .filter_map(|chunk| match chunk {
                    StreamChunk::ToolUse { name, .. } => Some(name.as_str()),
                    StreamChunk::ToolUseAt { call, .. } => Some(call.name.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(calls, ["read"], "{name}: {chunks:?}");
            let again = *sent.lock().unwrap() - 1 + others.lock().unwrap().len();
            let failed_attempt = chunks
                .iter()
                .find_map(|chunk| match chunk {
                    StreamChunk::ProviderAttempt(attempt)
                        if attempt.outcome == ProviderAttemptOutcome::Failed =>
                    {
                        Some(attempt)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{name}: {chunks:?}"));
            assert_eq!(failed_attempt.contributed_output, called, "{name}");
            if called {
                assert_eq!(again, 0, "{name}");
                assert!(chunks.contains(&StreamChunk::ToolCallsClosed), "{name}");
                assert!(
                    matches!(
                        chunks.last(),
                        Some(StreamChunk::Error { .. } | StreamChunk::ProviderFailure(_))
                    ),
                    "{name}: {chunks:?}"
                );
            } else {
                assert_eq!(again, 1, "{name}");
                assert!(!chunks.contains(&StreamChunk::ToolCallsClosed), "{name}");
                assert!(
                    matches!(
                        chunks.last(),
                        Some(StreamChunk::Done {
                            finish_reason: Some(FinishReason::ToolUse | FinishReason::Stop)
                        })
                    ),
                    "{name}: {chunks:?}"
                );
            }
        }
    }
}
