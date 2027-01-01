#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use futures::StreamExt;
use serde_json::{Value, json};
use swage_core::{ChatMessage, CompletionRequest, FinishReason, Role, StreamChunk, TokenUsage};
use swage_provider::{
    LlmProvider, ProviderConfig, anthropic::AnthropicProvider, google::GoogleProvider,
    openai::OpenAiProvider, responses::ResponsesProvider,
};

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

fn server(
    content_type: &'static str,
    body: String,
) -> (ProviderConfig, std::thread::JoinHandle<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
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
                content_length = length.trim().parse().unwrap();
            }
        }
        let mut request = vec![0; content_length];
        reader.read_exact(&mut request).unwrap();
        drop(reader);
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ).unwrap();
        serde_json::from_slice(&request).unwrap()
    });
    (
        ProviderConfig::new("test-key", "test-model", format!("http://{address}")),
        server,
    )
}

fn events(frames: &[Value], named: bool) -> String {
    frames
        .iter()
        .map(|frame| {
            if named {
                format!(
                    "event: {}\ndata: {frame}\n\n",
                    frame["type"].as_str().unwrap()
                )
            } else {
                format!("data: {frame}\n\n")
            }
        })
        .collect()
}

#[tokio::test]
async fn chat_completions_keeps_usage_after_the_finish_choice() {
    let body = events(
        &[
            json!({"choices":[{"delta":{"content":"hello"},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":4}}),
        ],
        false,
    ) + "data: [DONE]\n\n";
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = OpenAiProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    assert!(
        chunks.ends_with(&[
            StreamChunk::Usage(TokenUsage::new(12, 4)),
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop)
            },
        ]),
        "{chunks:?}"
    );
}

/// The usage a caller that sums what it is sent arrives at.
fn summed_usage(chunks: &[StreamChunk]) -> TokenUsage {
    chunks
        .iter()
        .fold(TokenUsage::default(), |mut total, chunk| {
            if let StreamChunk::Usage(usage) = chunk {
                total.add(&TokenUsage::reported(
                    usage.input_tokens,
                    usage.output_tokens,
                ));
            }
            total
        })
}

/// A server that sends `frames` and then holds the stream open, as a reply
/// still being written does, until the returned sender releases it.
fn held_open_server(
    frames: String,
) -> (
    ProviderConfig,
    std::sync::mpsc::Sender<()>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
            line.clear();
        }
        drop(reader);
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{frames}"
        )
        .unwrap();
        socket.flush().unwrap();
        let _ = released.recv_timeout(Duration::from_secs(10));
    });
    (
        ProviderConfig::new("test-key", "test-model", format!("http://{address}")),
        release,
        server,
    )
}

/// The first `count` usage reports a held-open stream delivers; usage that
/// waited for the stream's end would never come, and fails the read.
async fn usage_while_open<P: LlmProvider>(
    provider: fn(ProviderConfig) -> P,
    frames: String,
    count: usize,
) -> Vec<TokenUsage> {
    let (config, release, server) = held_open_server(frames);
    let mut stream = provider(config).stream(request());
    let mut usage = Vec::new();
    while usage.len() < count {
        match tokio::time::timeout(Duration::from_secs(5), stream.next()).await {
            Ok(Some(StreamChunk::Usage(reported))) => usage.push(reported),
            Ok(Some(_)) => {}
            outcome => panic!("usage did not arrive while the stream was open: {outcome:?}"),
        }
    }
    drop(stream);
    release.send(()).unwrap();
    server.join().unwrap();
    usage
}

#[tokio::test]
async fn chat_completions_delivers_usage_as_it_is_reported() {
    let frames = events(
        &[
            json!({"choices":[{"delta":{"content":"hello"},"finish_reason":null}]}),
            json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2}}),
            json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}}),
        ],
        false,
    );
    let usage = usage_while_open(OpenAiProvider::from_config, frames, 2).await;
    // The second report repeats the first's totals; only its growth is sent.
    assert_eq!(usage, [TokenUsage::new(10, 2), TokenUsage::new(0, 3),]);
}

#[tokio::test]
async fn anthropic_delivers_usage_as_it_is_reported() {
    let frames = events(
        &[
            json!({"type":"message_start","message":{"usage":{"input_tokens":12,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}),
            json!({"type":"message_delta","delta":{"stop_reason":null},"usage":{"output_tokens":4}}),
        ],
        true,
    );
    let usage = usage_while_open(AnthropicProvider::from_config, frames, 2).await;
    assert_eq!(usage, [TokenUsage::new(12, 1), TokenUsage::new(0, 3),]);
}

/// An error event ends the stream after the provider reported its counts;
/// the counts still reach the caller.
#[tokio::test]
async fn anthropic_keeps_reported_usage_when_the_stream_fails() {
    let body = events(
        &[
            json!({"type":"message_start","message":{"usage":{"input_tokens":12,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}),
            json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
        ],
        true,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = AnthropicProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    assert!(
        matches!(chunks.last(), Some(StreamChunk::Error { .. })),
        "{chunks:?}"
    );
    let usage: Vec<_> = chunks
        .iter()
        .filter_map(|chunk| match chunk {
            StreamChunk::Usage(usage) => Some(usage.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(usage, [TokenUsage::new(12, 1)]);
}

/// A failed Responses reply reports what it spent before the failure; the
/// counts reach the caller ahead of the error.
#[tokio::test]
async fn responses_keeps_reported_usage_when_the_response_fails() {
    let body = events(
        &[
            json!({"type":"response.output_text.delta","delta":"hel"}),
            json!({"type":"response.failed","response":{"status":"failed","error":{"code":"server_error","message":"The server had an error"},"usage":{"input_tokens":21,"output_tokens":2}}}),
        ],
        true,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = ResponsesProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    let error = chunks
        .iter()
        .position(|chunk| matches!(chunk, StreamChunk::Error { .. }))
        .unwrap_or_else(|| panic!("no error in {chunks:?}"));
    assert_eq!(
        summed_usage(&chunks[..error]),
        TokenUsage::new(21, 2),
        "{chunks:?}"
    );
}

#[tokio::test]
async fn gemini_delivers_usage_as_it_is_reported() {
    let frames = events(
        &[
            json!({
                "candidates":[{"content":{"parts":[{"text":"hel"}]}}],
                "usageMetadata":{"promptTokenCount":12,"candidatesTokenCount":1}
            }),
            json!({
                "candidates":[{"content":{"parts":[{"text":"lo"}]}}],
                "usageMetadata":{"promptTokenCount":12,"candidatesTokenCount":3}
            }),
        ],
        false,
    );
    let usage = usage_while_open(GoogleProvider::from_config, frames, 2).await;
    assert_eq!(usage, [TokenUsage::new(12, 1), TokenUsage::new(0, 2),]);
}

#[tokio::test]
async fn chat_completions_delivers_a_tool_call_with_empty_arguments() {
    let body = events(
        &[
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"file_list","arguments":""}}]}}]}),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":4}}),
        ],
        false,
    ) + "data: [DONE]\n\n";
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = OpenAiProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    assert!(
        chunks.contains(&StreamChunk::ToolUse {
            call_id: "call_1".into(),
            name: "file_list".into(),
            arguments: json!({}),
        }),
        "{chunks:?}"
    );
    assert_eq!(
        chunks.last(),
        Some(&StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse)
        })
    );
}

#[tokio::test]
async fn anthropic_reports_both_token_counts_once() {
    let body = events(
        &[
            json!({"type":"message_start","message":{"usage":{"input_tokens":12,"output_tokens":1}}}),
            json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"hello"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}),
            json!({"type":"message_stop"}),
        ],
        true,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = AnthropicProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    // A caller sums the usage it is sent: the totals arrive once.
    assert_eq!(summed_usage(&chunks), TokenUsage::new(12, 4));
}

#[tokio::test]
async fn anthropic_withdraws_input_until_the_cache_breakdown_is_complete() {
    use swage_provider::retry::{RetryConfig, RetryProvider};
    let read = "cache_read_input_tokens";
    let write = "cache_creation_input_tokens";
    for (first, second) in [(read, write), (write, read)] {
        for (input, count, remaining, fails) in [
            (10, 3, None, false),
            (10, 3, None, true),
            (10, 0, None, false),
            (10, 3, Some(2), false),
            (0, 0, Some(0), false),
        ] {
            let mut frames = vec![
                json!({"type":"message_start","message":{"model":"served","usage":{"input_tokens":input}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}),
                json!({"type":"message_delta","usage":{"output_tokens":5,(first):count}}),
                json!({"type":"message_delta","usage":{(first):count}}),
            ];
            if let Some(n) = remaining {
                frames.push(json!({"type":"message_delta","usage":{(second):n}}));
            }
            frames.push(if fails {
                json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}})
            } else {
                json!({"type":"message_stop"})
            });
            let (config, server) = server("text/event-stream", events(&frames, true));
            let chunks: Vec<_> = RetryProvider::new(
                AnthropicProvider::from_config(config),
                RetryConfig {
                    max_retries: 0,
                    ..Default::default()
                },
            )
            .stream(request())
            .collect()
            .await;
            server.join().unwrap();
            let mut call = swage_provider::CallUsage::default();
            let mut attempt = None;
            let mut inputs = Vec::new();
            for chunk in &chunks {
                match chunk {
                    StreamChunk::ProviderAttempt(record) => attempt = Some(record),
                    StreamChunk::ProviderResponseWitness(w) => {
                        call.report_totals(w.usage.as_ref().unwrap())
                    }
                    StreamChunk::Usage(delta) => {
                        call.add_increment(delta);
                        // Both accounts must be right even if stopped at this chunk.
                        let totals = call.totals();
                        assert_eq!(attempt.unwrap().usage, totals);
                        inputs.push(totals.unwrap().input_tokens);
                    }
                    _ => {}
                }
            }
            let mut expected = vec![Some(input), None];
            let restored = remaining.map(|n| input + count + n);
            if restored.is_some() {
                expected.push(restored);
            }
            assert_eq!(inputs, expected);
            let totals = call.totals().unwrap();
            assert_eq!(totals.input_tokens, restored);
            assert_eq!(totals.output_tokens, Some(5));
            assert_eq!(
                totals.cache_read_input_tokens,
                if first == read {
                    Some(count)
                } else {
                    remaining
                }
            );
            assert_eq!(
                totals.cache_write_input_tokens,
                if first == write {
                    Some(count)
                } else {
                    remaining
                }
            );
            let settled = attempt.unwrap();
            assert!(settled.ended_at_ms.is_some());
            assert_eq!(settled.usage, Some(totals));
            assert_eq!(
                matches!(chunks.last(), Some(StreamChunk::Error { .. })),
                fails
            );
        }
    }
}

#[tokio::test]
async fn anthropic_rejects_malformed_tool_arguments() {
    let body = events(
        &[
            json!({"type":"content_block_start","content_block":{"type":"tool_use","id":"call_1","name":"search","input":{}}}),
            json!({"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":"{\"query\":"}}),
            json!({"type":"content_block_stop"}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            json!({"type":"message_stop"}),
        ],
        true,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = AnthropicProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    assert!(
        chunks
            .iter()
            .any(|chunk| matches!(chunk, StreamChunk::Error { .. })),
        "{chunks:?}"
    );
    assert!(!chunks.iter().any(|chunk| matches!(
        chunk,
        StreamChunk::ToolUse { .. } | StreamChunk::ToolUseAt { .. }
    )));
}

#[tokio::test]
async fn anthropic_rejects_an_unfinished_tool_block_at_eof() {
    let body = events(
        &[
            json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"Searching"}}),
            json!({"type":"content_block_start","content_block":{"type":"tool_use","id":"call_1","name":"search","input":{}}}),
            json!({"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":"{\"query\":"}}),
        ],
        true,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = AnthropicProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    assert!(
        matches!(chunks.last(), Some(StreamChunk::Error { .. })),
        "{chunks:?}"
    );
    assert!(!chunks.iter().any(|chunk| matches!(
        chunk,
        StreamChunk::ToolUse { .. } | StreamChunk::ToolUseAt { .. }
    )));
}

#[tokio::test]
async fn anthropic_accepts_a_redacted_thinking_block_in_a_whole_reply() {
    let body = json!({
        "content":[{"type":"redacted_thinking","data":"opaque"},{"type":"text","text":"hello"}],
        "stop_reason":"end_turn","usage":{"input_tokens":12,"output_tokens":4}
    });
    let (config, server) = server("application/json", body.to_string());
    let result = AnthropicProvider::from_config(config)
        .complete(request())
        .await;
    server.join().unwrap();
    assert_eq!(result.unwrap().content, "hello");
}

#[tokio::test]
async fn anthropic_sends_configured_sampling_and_stop_sequences() {
    let body = json!({
        "content":[{"type":"text","text":"hello"}],
        "stop_reason":"stop_sequence","usage":{"input_tokens":12,"output_tokens":4}
    });
    let (config, server) = server("application/json", body.to_string());
    let mut request = request();
    request.model = Some("claude-haiku-4-5".into());
    request.temperature = Some(0.3);
    request.stop_sequences = Some(vec!["END".into()]);
    AnthropicProvider::from_config(config)
        .complete(request)
        .await
        .unwrap();
    let body = server.join().unwrap();
    assert_eq!(
        (body["temperature"].clone(), body["stop_sequences"].clone()),
        (json!(0.3), json!(["END"]))
    );
}

/// What a stream says of the reply, without the chunk that holds whether
/// its request has left yet.
async fn reply_chunks(stream: impl futures::Stream<Item = StreamChunk>) -> Vec<StreamChunk> {
    stream
        .filter(|chunk| std::future::ready(!matches!(chunk, StreamChunk::ProviderRequestHeld(_))))
        .collect()
        .await
}

#[tokio::test]
async fn gemini_delivers_text_both_calls_and_usage_from_one_event() {
    let body = events(
        &[json!({
            "candidates":[{"content":{"parts":[
                {"text":"Searching"},
                {"functionCall":{"name":"search","args":{"query":"one"}}},
                {"functionCall":{"id":"provider-call-2","name":"search","args":{"query":"two"}}}
            ]},"finishReason":"STOP"}],
            "usageMetadata":{"promptTokenCount":12,"candidatesTokenCount":4}
        })],
        false,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks = reply_chunks(GoogleProvider::from_config(config).stream(request())).await;
    server.join().unwrap();
    assert_eq!(
        chunks.first(),
        Some(&StreamChunk::Delta {
            content: "Searching".into()
        })
    );
    let calls: Vec<_> = chunks
        .iter()
        .filter_map(|chunk| match chunk {
            StreamChunk::ToolUse {
                call_id, arguments, ..
            } => Some((call_id, &arguments["query"])),
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0].0, calls[1].0);
    assert_eq!(calls[1].0, "provider-call-2");
    assert_eq!((calls[0].1, calls[1].1), (&json!("one"), &json!("two")));
    assert!(
        chunks.ends_with(&[
            StreamChunk::Usage(TokenUsage::new(12, 4)),
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse)
            },
        ]),
        "{chunks:?}"
    );
}

#[tokio::test]
async fn gemini_delivers_text_and_length_from_the_same_event() {
    let body = events(
        &[json!({
            "candidates":[{"content":{"parts":[{"text":"Partial answer"}]},"finishReason":"MAX_TOKENS"}]
        })],
        false,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = GoogleProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    assert!(chunks.contains(&StreamChunk::Delta {
        content: "Partial answer".into()
    }));
    assert_eq!(
        chunks.last(),
        Some(&StreamChunk::Done {
            finish_reason: Some(FinishReason::Length)
        })
    );
}

#[tokio::test]
async fn gemini_reports_the_reason_for_a_blocked_streaming_prompt() {
    let body = events(
        &[json!({
            "promptFeedback":{"blockReason":"PROHIBITED_CONTENT","blockReasonMessage":"Blocked by provider."}
        })],
        false,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = GoogleProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    assert_eq!(
        chunks.last(),
        Some(&StreamChunk::Done {
            finish_reason: Some(FinishReason::ContentFilter)
        })
    );
    assert!(chunks.iter().any(|chunk| matches!(chunk, StreamChunk::ProviderResponseWitness(witness)
        if witness.stop_reason.as_deref() == Some("prompt blocked (PROHIBITED_CONTENT): Blocked by provider.")
    )));
}

#[test]
fn adapters_keep_the_array_item_schema_in_tool_requests() {
    let mut request = request();
    request.tool_definitions.push(json!({
        "name":"file_edit",
        "parameters":{"type":"object","properties":{"changes":{"type":"array","items":{
            "type":"object","properties":{"edits":{"type":"array","items":{
                "type":"object","properties":{"old_text":{"type":"string"}},"required":["old_text"],"additionalProperties":false
            }}}
        }}}}
    }));
    let config = ProviderConfig::new("test-key", "test-model", "http://localhost");
    let providers: [(&str, Box<dyn LlmProvider>); 4] = [
        (
            "/tools/0/function/parameters",
            Box::new(OpenAiProvider::from_config(config.clone())),
        ),
        (
            "/tools/0/input_schema",
            Box::new(AnthropicProvider::from_config(config.clone())),
        ),
        (
            "/tools/0/functionDeclarations/0/parametersJsonSchema",
            Box::new(GoogleProvider::from_config(config.clone())),
        ),
        (
            "/tools/0/parameters",
            Box::new(ResponsesProvider::from_config(config)),
        ),
    ];
    for (path, provider) in providers {
        let snapshot = provider.provider_request_snapshot(&request, true);
        let schema = snapshot["body"]
            .pointer(path)
            .unwrap_or_else(|| panic!("{path} absent: {snapshot}"));
        assert_eq!(
            schema.pointer("/properties/changes/items/properties/edits/items/required"),
            Some(&json!(["old_text"])),
            "{snapshot}"
        );
        assert_eq!(
            schema.pointer("/properties/changes/items/properties/edits/items/additionalProperties"),
            Some(&json!(false))
        );
    }
}

#[test]
fn responses_recognises_the_deployed_gpt_6_reasoning_model() {
    let provider = ResponsesProvider::from_config(ProviderConfig::new(
        "test-key",
        "gpt-6.1-sol",
        "http://localhost",
    ));
    assert!(provider.effort_capability("gpt-6.1-sol").is_some());
}

/// What every adapter reports when the output limit stops the model part-way
/// through a tool call's arguments: the reply cut short, with no tool call.
fn assert_cut_short_at_the_output_limit(chunks: &[StreamChunk]) {
    assert!(
        !chunks.iter().any(|chunk| matches!(
            chunk,
            StreamChunk::ToolUse { .. } | StreamChunk::ToolUseAt { .. } | StreamChunk::Error { .. }
        )),
        "{chunks:?}"
    );
    assert_eq!(
        chunks.last(),
        Some(&StreamChunk::Done {
            finish_reason: Some(FinishReason::Length)
        }),
        "{chunks:?}"
    );
}

#[tokio::test]
async fn a_cut_off_call_needs_explicit_arguments_even_for_a_tool_with_no_required_fields() {
    for (reason, expected) in [
        ("length", FinishReason::Length),
        ("content_filter", FinishReason::ContentFilter),
    ] {
        let calls = json!([
            {"index":0,"type":"function","id":"opening","function":{"name":"knowledge_orient","arguments":""}},
            {"index":1,"type":"function","id":"whole","function":{"name":"knowledge_orient","arguments":"{}"}},
            {"index":2,"type":"function","id":"partial","function":{"name":"knowledge_orient","arguments":""}}
        ]);
        let body = events(
            &[
                json!({"choices":[{"delta":{"tool_calls":calls}}]}),
                json!({"choices":[{"delta":{},"finish_reason":reason}]}),
            ],
            false,
        ) + "data: [DONE]\n\n";
        let (config, task) = server("text/event-stream", body);
        let chunks = reply_chunks(OpenAiProvider::from_config(config).stream(request())).await;
        task.join().unwrap();
        assert_eq!(
            chunks.last(),
            Some(&StreamChunk::Done {
                finish_reason: Some(expected.clone())
            })
        );
        assert_eq!(
            chunks
                .iter()
                .filter_map(|chunk| match chunk {
                    StreamChunk::ToolUseAt { call, .. } => Some(call.call_id.as_str()),
                    StreamChunk::ToolUse { call_id, .. } => Some(call_id.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            ["whole"]
        );

        let body = json!({"choices":[{"message":{"role":"assistant","tool_calls":calls},"finish_reason":reason}]}).to_string();
        let (config, task) = server("application/json", body);
        let result = OpenAiProvider::from_config(config)
            .complete_with_tools(swage_core::ToolCompletionRequest {
                messages: request().messages,
                model: None,
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .await
            .unwrap();
        task.join().unwrap();
        assert_eq!(result.finish_reason, expected);
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].call_id, "whole");
    }
}

#[tokio::test]
async fn chat_completions_reports_a_tool_call_cut_by_the_output_limit_as_cut_short() {
    let body = events(
        &[
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"write_file","arguments":"{\"path\":\"story.md\",\"content\":\"The lamp"}}]}}]}),
            json!({"choices":[{"delta":{},"finish_reason":"length"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":75,"completion_tokens":300}}),
        ],
        false,
    ) + "data: [DONE]\n\n";
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = OpenAiProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    assert_cut_short_at_the_output_limit(&chunks);
}

#[tokio::test]
async fn chat_completions_preserves_the_filter_that_cuts_off_tool_arguments() {
    let body = events(
        &[
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"write_file","arguments":"{\"path\":"}}]}}]}),
            json!({"choices":[{"delta":{},"finish_reason":"content_filter"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":75,"completion_tokens":30}}),
        ],
        false,
    ) + "data: [DONE]\n\n";
    let (config, server) = server("text/event-stream", body);
    let chunks = reply_chunks(OpenAiProvider::from_config(config).stream(request())).await;
    server.join().unwrap();
    // The filter closes admission before late usage arrives. The
    // preview stays a preview, and accounting still reaches the caller.
    assert!(chunks.contains(&StreamChunk::ToolPreparing {
        index: 0,
        name: Some("write_file".into()),
        arguments: r#"{"path":"#.into(),
    }));
    assert!(!chunks.iter().any(|chunk| matches!(
        chunk,
        StreamChunk::ToolUse { .. } | StreamChunk::ToolUseAt { .. } | StreamChunk::Error { .. }
    )));
    let usage = chunks
        .iter()
        .position(|chunk| matches!(chunk, StreamChunk::Usage(_)))
        .expect("usage after the filter");
    assert!(chunks[..usage].contains(&StreamChunk::ToolCallsClosed));
    assert_eq!(chunks[usage], StreamChunk::Usage(TokenUsage::new(75, 30)));
    assert_eq!(
        chunks.last(),
        Some(&StreamChunk::Done {
            finish_reason: Some(FinishReason::ContentFilter),
        })
    );
}

#[tokio::test]
async fn responses_reports_a_tool_call_cut_by_the_output_limit_as_cut_short() {
    let cut_call = json!({"type":"function_call","status":"incomplete","call_id":"call_1","name":"write_file","arguments":"{\"path\":\"story.md\",\"content\":\"The lamp"});
    let body = events(
        &[
            json!({"type":"response.output_item.done","item":cut_call}),
            json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[cut_call],"usage":{"input_tokens":75,"output_tokens":300}}}),
        ],
        true,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = ResponsesProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    assert_cut_short_at_the_output_limit(&chunks);
}

/// The tool_use block is left open: no `content_block_stop` arrives for it.
#[tokio::test]
async fn anthropic_reports_a_tool_call_cut_by_the_output_limit_as_cut_short() {
    let body = events(
        &[
            json!({"type":"message_start","message":{"usage":{"input_tokens":4,"output_tokens":32}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"write_file","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"story.md\",\"content\":\"The lamp"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"input_tokens":4,"output_tokens":300}}),
            json!({"type":"message_stop"}),
        ],
        true,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = AnthropicProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    assert_cut_short_at_the_output_limit(&chunks);
}

#[tokio::test]
async fn anthropic_counts_the_cached_prompt_among_the_input_tokens() {
    let body = events(
        &[
            json!({"type":"message_start","message":{"usage":{"input_tokens":2,"cache_creation_input_tokens":0,"cache_read_input_tokens":27121,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":2,"cache_creation_input_tokens":543,"cache_read_input_tokens":27121,"output_tokens":9}}),
            json!({"type":"message_stop"}),
        ],
        true,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = AnthropicProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    assert_eq!(
        summed_usage(&chunks),
        TokenUsage::new(2 + 543 + 27121, 9),
        "{chunks:?}"
    );
}

/// What every adapter reports when its stream ends after some of the reply
/// arrived but before the protocol's closing signal: the text it delivered,
/// then a reply cut off — not an endpoint that sent nothing.
fn assert_cut_off_after(chunks: &[StreamChunk], text: &str) {
    assert!(
        chunks.contains(&StreamChunk::Delta {
            content: text.into()
        }),
        "{chunks:?}"
    );
    assert!(
        !chunks
            .iter()
            .any(|chunk| matches!(chunk, StreamChunk::Done { .. })),
        "{chunks:?}"
    );
    match chunks.last() {
        Some(StreamChunk::ProviderAnomaly { message }) => {
            assert!(message.contains("the reply was cut off"), "{message}")
        }
        other => panic!("expected a cut-off report, got {other:?}"),
    }
}

#[tokio::test]
async fn chat_completions_reports_a_stream_ending_before_its_finish_as_cut_off() {
    let body = events(
        &[json!({"choices":[{"delta":{"content":"Visible text"},"finish_reason":null}]})],
        false,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = OpenAiProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    assert_cut_off_after(&chunks, "Visible text");
}

#[tokio::test]
async fn anthropic_reports_a_stream_ending_before_message_stop_as_cut_off() {
    let body = events(
        &[
            json!({"type":"message_start","message":{"usage":{"input_tokens":4,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Visible text"}}),
        ],
        true,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = AnthropicProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    assert_cut_off_after(&chunks, "Visible text");
}

#[tokio::test]
async fn gemini_reports_a_stream_ending_without_a_finish_reason_as_cut_off() {
    let body = events(
        &[json!({
            "candidates":[{"content":{"parts":[{"text":"Visible text"}]}}],
            "usageMetadata":{"promptTokenCount":12,"candidatesTokenCount":4}
        })],
        false,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = GoogleProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    assert_cut_off_after(&chunks, "Visible text");
    assert!(
        chunks.contains(&StreamChunk::Usage(TokenUsage::new(12, 4))),
        "{chunks:?}"
    );
}

/// The block is closed on arguments that do not parse, before the stop
/// reason names the output limit.
#[tokio::test]
async fn anthropic_reports_a_closed_tool_call_cut_by_the_output_limit_as_cut_short() {
    let body = events(
        &[
            json!({"type":"message_start","message":{"usage":{"input_tokens":4,"output_tokens":32}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"write_file","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"story.md\",\"content\":\"The lamp"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":300}}),
            json!({"type":"message_stop"}),
        ],
        true,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = AnthropicProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    assert_cut_short_at_the_output_limit(&chunks);
}

#[tokio::test]
async fn anthropic_reports_unparsable_tool_arguments_without_an_output_limit() {
    let body = events(
        &[
            json!({"type":"message_start","message":{"usage":{"input_tokens":4,"output_tokens":32}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"write_file","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":30}}),
            json!({"type":"message_stop"}),
        ],
        true,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = AnthropicProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    assert!(
        matches!(chunks.last(), Some(StreamChunk::Error { message }) if message.starts_with("invalid Anthropic tool arguments")),
        "{chunks:?}"
    );
}

#[tokio::test]
async fn responses_reports_the_output_limit_after_a_finished_tool_call() {
    let finished = json!({"type":"function_call","status":"completed","call_id":"call_1","name":"shell","arguments":"{\"command\":\"ls\"}"});
    let cut = json!({"type":"function_call","status":"incomplete","call_id":"call_2","name":"write_file","arguments":"{\"path\":\"story.md\",\"content\":\"The lamp"});
    let body = events(
        &[
            json!({"type":"response.output_item.done","item":finished}),
            json!({"type":"response.output_item.done","item":cut}),
            json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[finished, cut],"usage":{"input_tokens":75,"output_tokens":300}}}),
        ],
        true,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks: Vec<_> = ResponsesProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    server.join().unwrap();
    assert_eq!(
        chunks.last(),
        Some(&StreamChunk::Done {
            finish_reason: Some(FinishReason::Length)
        }),
        "{chunks:?}"
    );
}

#[tokio::test]
async fn native_non_streamed_calls_report_the_sent_body_serving_model_and_usage() {
    use std::sync::Mutex;
    use swage_provider::CallObservation;

    type NativeAdapter = fn(ProviderConfig) -> Box<dyn LlmProvider>;
    let fixtures: [(NativeAdapter, Value); 4] = [
        (
            |config| Box::new(OpenAiProvider::from_config(config)),
            json!({
                "model": "serving-version",
                "choices": [{"message": {"content": "answer"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 3, "completion_tokens": 2}
            }),
        ),
        (
            |config| Box::new(ResponsesProvider::from_config(config)),
            json!({
                "model": "serving-version", "status": "completed",
                "output": [{"type": "message", "content": [{"type": "output_text", "text": "answer"}]}],
                "usage": {"input_tokens": 3, "output_tokens": 2}
            }),
        ),
        (
            |config| Box::new(AnthropicProvider::from_config(config)),
            json!({
                "model": "serving-version", "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "answer"}],
                "usage": {"input_tokens": 3, "output_tokens": 2}
            }),
        ),
        (
            |config| Box::new(GoogleProvider::from_config(config)),
            json!({
                "modelVersion": "serving-version",
                "candidates": [{"content": {"parts": [{"text": "answer"}]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 2}
            }),
        ),
    ];
    for (provider, answer) in fixtures {
        let mut partial = answer.clone();
        for (key, count) in [
            ("usage", "output_tokens"),
            ("usage", "completion_tokens"),
            ("usageMetadata", "candidatesTokenCount"),
        ] {
            if let Some(obj) = partial.get_mut(key).and_then(Value::as_object_mut) {
                obj.remove(count);
            }
        }
        for (answer, expected) in [
            (answer, TokenUsage::new(3, 2)),
            (partial, TokenUsage::reported(Some(3), None)),
        ] {
            let (config, endpoint) = server("application/json", answer.to_string());
            let provider = provider(config);
            let observed = Mutex::new(Vec::new());
            let response = provider
                .complete_reporting(request(), &|observation| {
                    observed.lock().unwrap().push(observation)
                })
                .await
                .unwrap();
            let sent = endpoint.join().unwrap();
            assert_eq!(response.model.as_deref(), Some("serving-version"));
            assert_eq!(response.content, "answer");
            assert_eq!(response.usage.as_ref(), Some(&expected));

            let observed = observed.into_inner().unwrap();
            let [
                CallObservation::RequestSent { model, request },
                CallObservation::ResponseModel(served),
                CallObservation::Usage(usage),
            ] = observed.as_slice()
            else {
                panic!("expected request, serving model and usage: {observed:?}");
            };
            assert_eq!(model, "test-model");
            assert_eq!(request["body"], sent);
            assert_eq!(served, "serving-version");
            assert_eq!(usage, &expected);
        }
    }
}

#[tokio::test]
async fn responses_counts_before_output_are_kept_on_the_failed_attempt() {
    use swage_core::ProviderAttemptOutcome;
    use swage_provider::retry::{RetryConfig, RetryProvider};

    let body = events(
        &[json!({
            "type": "response.failed",
            "response": {
                "status": "failed",
                "usage": {"input_tokens": 21, "output_tokens": 0},
                "error": {"message": "failed before output"}
            }
        })],
        true,
    );
    let (config, endpoint) = server("text/event-stream", body);
    let provider = RetryProvider::new(
        ResponsesProvider::from_config(config),
        RetryConfig {
            max_retries: 0,
            ..Default::default()
        },
    );
    let chunks: Vec<_> = provider.stream(request()).collect().await;
    endpoint.join().unwrap();
    let attempt = chunks
        .iter()
        .find_map(|chunk| match chunk {
            StreamChunk::ProviderAttempt(attempt)
                if attempt.outcome == ProviderAttemptOutcome::Failed =>
            {
                Some(attempt)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("failed attempt missing from {chunks:?}"));
    assert_eq!(attempt.usage, Some(TokenUsage::new(21, 0)));
}

#[tokio::test]
async fn partial_stream_reports_preserve_each_count_including_zero() {
    type NativeAdapter = fn(ProviderConfig) -> Box<dyn LlmProvider>;
    let cases: [(NativeAdapter, Value, TokenUsage); 5] = [
        (
            |c| Box::new(OpenAiProvider::from_config(c)),
            json!({"error":"stopped","usage":{"prompt_tokens":12}}),
            TokenUsage::reported(Some(12), None),
        ),
        (
            |c| Box::new(ResponsesProvider::from_config(c)),
            json!({"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":4}}}),
            TokenUsage::reported(Some(4), None),
        ),
        (
            |c| Box::new(ResponsesProvider::from_config(c)),
            json!({"type":"response.failed","response":{"usage":{"input_tokens":"unknown"}}}),
            TokenUsage::default(),
        ),
        (
            |c| Box::new(GoogleProvider::from_config(c)),
            json!({"candidates":[{"finishReason":"STOP"}],"usageMetadata":{"candidatesTokenCount":0}}),
            TokenUsage::reported(None, Some(0)),
        ),
        (
            |c| Box::new(AnthropicProvider::from_config(c)),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
            TokenUsage::reported(None, Some(2)),
        ),
    ];
    for (adapter, frame, expected) in cases {
        let named = frame.get("type").is_some();
        let (config, endpoint) = server("text/event-stream", events(&[frame], named));
        let chunks: Vec<_> = adapter(config).stream(request()).collect().await;
        endpoint.join().unwrap();
        assert_eq!(summed_usage(&chunks), expected, "{chunks:?}");
    }
}

#[tokio::test]
async fn an_interrupted_reply_already_names_the_serving_model_on_the_call_and_attempt() {
    use swage_provider::retry::{RetryConfig, RetryProvider};

    async fn until_text(provider: impl FnOnce(ProviderConfig) -> RetryProvider, frames: String) {
        let (config, release, server) = held_open_server(frames);
        let mut stream = provider(config).stream(request());
        let mut witnessed = None;
        let mut attempt = None;
        loop {
            match tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .unwrap()
                .unwrap()
            {
                StreamChunk::ProviderResponseWitness(w) => witnessed = w.model,
                StreamChunk::ProviderAttempt(record) => attempt = Some(record.model_id),
                StreamChunk::Usage(_) => assert_eq!(witnessed.as_deref(), Some("served")),
                StreamChunk::Delta { .. } => break,
                _ => {}
            }
        }
        drop(stream);
        release.send(()).unwrap();
        server.join().unwrap();
        assert_eq!(witnessed.as_deref(), Some("served"));
        assert_eq!(attempt.as_deref(), Some("served"));
    }
    until_text(|c| RetryProvider::new(AnthropicProvider::from_config(c),RetryConfig::default()),events(&[
        json!({"type":"message_start","message":{"model":"served","usage":{"input_tokens":12,"output_tokens":1}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}})
    ],true)).await;
    until_text(
        |c| RetryProvider::new(ResponsesProvider::from_config(c), RetryConfig::default()),
        events(
            &[
                json!({"type":"response.created","response":{"model":"served"}}),
                json!({"type":"response.output_text.delta","delta":"Hi"}),
            ],
            true,
        ),
    )
    .await;
    until_text(
        |c| RetryProvider::new(OpenAiProvider::from_config(c), RetryConfig::default()),
        events(
            &[json!({"model":"served","choices":[{"delta":{"content":"Hi"}}]})],
            false,
        ),
    )
    .await;
    until_text(|c| RetryProvider::new(GoogleProvider::from_config(c),RetryConfig::default()),events(&[
        json!({"modelVersion":"served","candidates":[{"content":{"parts":[{"text":"Hi"}]}}]})
    ],false)).await;
}

#[tokio::test]
async fn gemini_counts_thoughts_once_on_whole_and_streamed_replies() {
    use swage_provider::retry::{RetryConfig, RetryProvider};
    let reply = json!({"candidates":[{"content":{"parts":[{"text":"Answer"}]},"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":100,"candidatesTokenCount":20,"thoughtsTokenCount":80}});
    let (config, endpoint) = server("application/json", reply.to_string());
    let whole = GoogleProvider::from_config(config)
        .complete(request())
        .await
        .unwrap();
    endpoint.join().unwrap();
    assert_eq!(whole.usage, Some(TokenUsage::new(100, 100)));

    for frames in [
        vec![reply.clone()],
        vec![
            json!({"usageMetadata":{"thoughtsTokenCount":80}}),
            reply.clone(),
        ],
        vec![
            json!({"candidates":reply["candidates"],"usageMetadata":{"promptTokenCount":100,"candidatesTokenCount":20}}),
            json!({"usageMetadata":{"thoughtsTokenCount":80}}),
            json!({"usageMetadata":{"thoughtsTokenCount":80}}),
        ],
    ] {
        let (config, endpoint) = server("text/event-stream", events(&frames, false));
        let provider =
            RetryProvider::new(GoogleProvider::from_config(config), RetryConfig::default());
        let chunks: Vec<_> = provider.stream(request()).collect().await;
        endpoint.join().unwrap();
        assert_eq!(summed_usage(&chunks), TokenUsage::new(100, 100));
        let attempt = chunks
            .iter()
            .rev()
            .find_map(|c| match c {
                StreamChunk::ProviderAttempt(record) => Some(record),
                _ => None,
            })
            .unwrap();
        assert_eq!(attempt.usage, whole.usage);
    }
}

#[tokio::test]
async fn a_complete_call_reaches_the_turn_while_the_provider_holds_the_next_back() {
    async fn check<P: LlmProvider>(provider: fn(ProviderConfig) -> P, frames: String) {
        let (config, release, server) = held_open_server(frames);
        let mut stream = provider(config).stream(request());
        let first = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(chunk) = stream.next().await {
                match chunk {
                    StreamChunk::ToolUse {
                        name, arguments, ..
                    } => return Some((name, arguments)),
                    StreamChunk::ToolUseAt { call, .. } => {
                        return Some((call.name, call.arguments));
                    }
                    _ => {}
                }
            }
            None
        })
        .await;
        drop(stream);
        release.send(()).unwrap();
        server.join().unwrap();
        assert_eq!(first.unwrap(), Some(("search".into(), json!({"q":"a"}))));
    }
    check(OpenAiProvider::from_config, events(&[
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"first","function":{"name":"search","arguments":"{\"q\":"}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a\"}"}}]}}]}),
    ], false)).await;
    check(AnthropicProvider::from_config, events(&[
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"first","name":"search","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"q\":\"a\"}"}}),
        json!({"type":"content_block_stop","index":0}),
    ], true)).await;
    check(AnthropicProvider::from_config, events(&[
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"first","name":"search","input":{"q":"a"}}}),
    ], true)).await;
    check(ResponsesProvider::from_config, events(&[
        json!({"type":"response.function_call_arguments.done","output_index":3,"item_id":"item","arguments":"{\"q\":\"a\"}"}),
        json!({"type":"response.output_item.added","item":{"type":"function_call","id":"item","call_id":"first","name":"search","arguments":""}}),
    ], true)).await;
    check(ResponsesProvider::from_config, events(&[
        json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"item","call_id":"first","name":"search","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"q\":\"a\"}"}),
        json!({"type":"response.function_call_arguments.done","output_index":1,"item_id":"item","arguments":"{\"q\":\"a\"}"}),
    ], true)).await;
    check(ResponsesProvider::from_config, events(&[
        json!({"type":"response.output_item.added","item":{"type":"function_call","id":"item","call_id":"first","name":"search"}}),
        json!({"type":"response.function_call_arguments.done","item_id":"item","arguments":"{\"q\":\"a\"}"}),
    ], true)).await;
    check(ResponsesProvider::from_config, events(&[
        json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"first","name":"search"}}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"q\":"}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"\"a\"}"}),
    ], true)).await;
    check(AnthropicProvider::from_config, events(&[
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"first","name":"search","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"q\":"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"a\"}"}}),
    ], true)).await;
    check(ResponsesProvider::from_config, events(&[
        json!({"type":"response.output_item.done","item":{"type":"function_call","call_id":"first","name":"search","arguments":"{\"q\":\"a\"}"}}),
    ], true)).await;
    check(GoogleProvider::from_config, events(&[
        json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"search","args":{"q":"a"}}}]}}]}),
    ], false)).await;
}

fn delivered_calls(chunks: &[StreamChunk]) -> Vec<(&str, Value)> {
    chunks
        .iter()
        .filter_map(|chunk| match chunk {
            StreamChunk::ToolUseAt { call, .. } => {
                Some((call.call_id.as_str(), call.arguments.clone()))
            }
            StreamChunk::ToolUse {
                call_id, arguments, ..
            } => Some((call_id.as_str(), arguments.clone())),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn interleaved_chat_calls_arrive_once_as_each_finishes() {
    let body = events(
        &[
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"first","function":{"name":"search","arguments":"{\"q\":"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":1,"id":"second","function":{"name":"search","arguments":"{}"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a\"}"}}]}}]}),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
        ],
        false,
    ) + "data: [DONE]\n\n";
    let (config, server) = server("text/event-stream", body);
    let chunks = reply_chunks(OpenAiProvider::from_config(config).stream(request())).await;
    server.join().unwrap();
    assert_eq!(
        delivered_calls(&chunks),
        [("second", json!({})), ("first", json!({"q":"a"}))]
    );
}

#[tokio::test]
async fn a_search_finishing_first_is_delivered_while_the_earlier_search_stays_open() {
    async fn check<P: LlmProvider>(provider: fn(ProviderConfig) -> P, frames: String) {
        let (config, release, server) = held_open_server(frames);
        let mut stream = provider(config).stream(request());
        let first = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(chunk) = stream.next().await {
                match chunk {
                    StreamChunk::ToolUseAt { earlier, call, .. } => return Some((earlier, call)),
                    StreamChunk::ToolUse { .. } | StreamChunk::Error { .. } => return None,
                    _ => {}
                }
            }
            None
        })
        .await;
        drop(stream);
        release.send(()).unwrap();
        server.join().unwrap();
        let (earlier, call) = first.unwrap().unwrap();
        assert_eq!(earlier.len(), 1);
        assert_eq!(earlier[0].1, "knowledge_search");
        assert_eq!(call.call_id, "second");
        assert_eq!(call.arguments, json!({"query":"second"}));
    }
    check(OpenAiProvider::from_config, events(&[
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"first","function":{"name":"knowledge_search","arguments":"{\"query\":"}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":1,"id":"second","function":{"name":"knowledge_search","arguments":"{\"query\":\"second\"}"}}]}}]}),
    ], false)).await;
    check(ResponsesProvider::from_config, events(&[
        json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"first","name":"knowledge_search"}}),
        json!({"type":"response.output_item.done","output_index":2,"item":{"type":"function_call","call_id":"second","name":"knowledge_search","arguments":"{\"query\":\"second\"}"}}),
    ], true)).await;
    check(ResponsesProvider::from_config, events(&[
        json!({"type":"response.output_item.added","item":{"type":"function_call","id":"item-1","call_id":"first","name":"knowledge_search"}}),
        json!({"type":"response.output_item.done","item":{"type":"function_call","id":"item-2","call_id":"second","name":"knowledge_search","arguments":"{\"query\":\"second\"}"}}),
    ], true)).await;
    check(AnthropicProvider::from_config, events(&[
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"first","name":"knowledge_search","input":{}}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"query\":"}}),
        json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"second","name":"knowledge_search","input":{}}}),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"second\"}"}}),
        json!({"type":"content_block_stop","index":2}),
    ], true)).await;
}

#[tokio::test]
async fn responses_confirms_each_interleaved_call_once_even_when_call_ids_repeat() {
    let first = json!({"type":"function_call","id":"one","call_id":"same","name":"search","arguments":"{\"q\":1}"});
    let second = json!({"type":"function_call","id":"two","call_id":"same","name":"search","arguments":"{\"q\":2}"});
    let body = events(
        &[
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"one","call_id":"same","name":"search"}}),
            json!({"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","id":"two","call_id":"same","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"one","delta":"{\"q\":"}),
            json!({"type":"response.function_call_arguments.done","item_id":"two","arguments":second["arguments"]}),
            json!({"type":"response.function_call_arguments.done","output_index":2,"arguments":second["arguments"]}),
            json!({"type":"response.function_call_arguments.delta","item_id":"one","delta":"1}"}),
            json!({"type":"response.function_call_arguments.done","item_id":"one","arguments":first["arguments"]}),
            json!({"type":"response.output_item.done","item":first}),
            json!({"type":"response.output_item.done","item":second}),
            json!({"type":"response.completed","response":{"status":"completed","output":[first,second]}}),
        ],
        true,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    server.join().unwrap();
    assert_eq!(
        delivered_calls(&chunks),
        [("same", json!({"q":2})), ("same", json!({"q":1}))]
    );
    assert!(matches!(
        chunks.last(),
        Some(StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse)
        })
    ));
}

#[tokio::test]
async fn responses_needs_a_complete_identified_call_before_a_cut_off() {
    let body = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","name":"search","call_id":"partial","arguments":"{}"}}),
            json!({"type":"response.function_call_arguments.done","output_index":0,"arguments":"{\"q\":"}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","name":"search","id":"item-id-only"}}),
            json!({"type":"response.function_call_arguments.done","output_index":1,"arguments":"{}"}),
            json!({"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","name":"search","call_id":"empty"}}),
            json!({"type":"response.function_call_arguments.done","output_index":2,"arguments":""}),
            json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}),
        ],
        true,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    server.join().unwrap();
    assert_cut_short_at_the_output_limit(&chunks);
}

#[tokio::test]
async fn anthropic_block_stops_confirm_streamed_arguments_or_finish_an_empty_call() {
    let body = events(
        &[
            json!({"type":"content_block_start","content_block":{"type":"tool_use","id":"first","name":"search","input":{}}}),
            json!({"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":"{\"q\":1}"}}),
            json!({"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":" "}}),
            json!({"type":"content_block_stop"}),
            json!({"type":"content_block_start","content_block":{"type":"tool_use","id":"second","name":"list","input":{}}}),
            json!({"type":"content_block_stop"}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            json!({"type":"message_stop"}),
        ],
        true,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks = reply_chunks(AnthropicProvider::from_config(config).stream(request())).await;
    server.join().unwrap();
    assert_eq!(
        delivered_calls(&chunks),
        [("first", json!({"q":1})), ("second", json!({}))]
    );
}

#[tokio::test]
async fn responses_does_not_attribute_unknown_item_id_arguments_to_another_unnamed_call() {
    let body = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"first_tool"}}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"c2","name":"second_tool"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"a\":1}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"first_tool","arguments":"{\"a\":1}"}}),
            json!({"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","id":"fc_2","call_id":"c2","name":"second_tool","arguments":"{\"b\":2}"}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ],
        true,
    );
    let (config, server) = server("text/event-stream", body);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    server.join().unwrap();
    let calls: Vec<_> = chunks
        .iter()
        .filter_map(|chunk| match chunk {
            StreamChunk::ToolUseAt { index, call, .. } => Some((
                *index,
                call.call_id.as_str(),
                call.name.as_str(),
                call.arguments.clone(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        calls,
        [
            (0, "c1", "first_tool", json!({"a":1})),
            (1, "c2", "second_tool", json!({"b":2})),
        ],
        "{chunks:?}"
    );
}

#[tokio::test]
async fn responses_late_item_id_on_output_item_done_confirms_without_duplicating() {
    // 1. One unnamed call opened at output_index 0, arguments complete at index 0,
    // then output_item.done carries item.id for the first time without output_index.
    let done_item = json!({"type":"function_call","id":"fc1","call_id":"c1","name":"search","arguments":"{\"q\":\"a\"}"});
    let single = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"q\":\"a\"}"}),
            json!({"type":"response.output_item.done","item":done_item}),
            json!({"type":"response.completed","response":{"status":"completed","output":[done_item]}}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", single);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    endpoint.join().unwrap();
    assert_eq!(
        delivered_calls(&chunks),
        [("c1", json!({"q":"a"}))],
        "{chunks:?}"
    );
    assert!(matches!(
        chunks.last(),
        Some(StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse)
        })
    ));

    // 2. Two unnamed calls with distinct call_ids: late item.id on output_item.done
    // without output_index binds unambiguously to its own slot.
    let item0 = json!({"type":"function_call","id":"fc0","call_id":"c0","name":"search","arguments":"{\"q\":\"a\"}"});
    let item1 = json!({"type":"function_call","id":"fc1","call_id":"c1","name":"search","arguments":"{\"q\":\"b\"}"});
    let pair = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c0","name":"search"}}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"q\":\"a\"}"}),
            json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"q\":\"b\"}"}),
            json!({"type":"response.output_item.done","item":item0}),
            json!({"type":"response.output_item.done","item":item1}),
            json!({"type":"response.completed","response":{"status":"completed","output":[item0,item1]}}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", pair);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    endpoint.join().unwrap();
    assert_eq!(
        delivered_calls(&chunks),
        [("c0", json!({"q":"a"})), ("c1", json!({"q":"b"}))],
        "{chunks:?}"
    );
    assert!(matches!(
        chunks.last(),
        Some(StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse)
        })
    ));

    // 3. Two unnamed calls sharing the same call_id: late item.id without output_index
    // is ambiguous and must error rather than emit a duplicate third call.
    let ambiguous = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"same","name":"search"}}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"same","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"q\":\"a\"}"}),
            json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"q\":\"b\"}"}),
            json!({"type":"response.output_item.done","item":{"type":"function_call","id":"fc_amb","call_id":"same","name":"search","arguments":"{\"q\":\"a\"}"}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", ambiguous);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    endpoint.join().unwrap();
    assert_eq!(
        delivered_calls(&chunks),
        [("same", json!({"q":"a"})), ("same", json!({"q":"b"}))],
        "{chunks:?}"
    );
    assert!(
        chunks
            .iter()
            .any(|c| matches!(c, StreamChunk::Error { .. })),
        "expected error on ambiguous late item.id: {chunks:?}"
    );

    // 4. Repeated output_item.done supplying item.id after an unnamed output_item.done
    // already closed index 0 must confirm index 0 instead of duplicating at index 1.
    let repeated_done = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"q\":\"a\"}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search","arguments":"{\"q\":\"a\"}"}}),
            json!({"type":"response.output_item.done","item":done_item}),
            json!({"type":"response.completed","response":{"status":"completed","output":[done_item]}}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", repeated_done);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    endpoint.join().unwrap();
    assert_eq!(
        delivered_calls(&chunks),
        [("c1", json!({"q":"a"}))],
        "{chunks:?}"
    );
    assert!(matches!(
        chunks.last(),
        Some(StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse)
        })
    ));

    // 5. A conflicting repeated output_item.done with late item.id on a closed unnamed
    // call must report an error instead of duplicating.
    let conflicting_repeat = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"q\":\"a\"}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search","arguments":"{\"q\":\"a\"}"}}),
            json!({"type":"response.output_item.done","item":{"type":"function_call","id":"fc1","call_id":"c1","name":"search","arguments":"{\"q\":\"different\"}"}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", conflicting_repeat);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    endpoint.join().unwrap();
    assert_eq!(delivered_calls(&chunks), [("c1", json!({"q":"a"}))]);
    assert!(
        chunks
            .iter()
            .any(|c| matches!(c, StreamChunk::Error { .. })),
        "expected error on conflicting repeat: {chunks:?}"
    );
    assert!(!chunks.iter().any(|c| matches!(c, StreamChunk::Done { .. })));

    // 6. A genuinely new second call with a distinct call_id after a closed unnamed call
    // still delivers both calls.
    let new_second = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"q\":\"a\"}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search","arguments":"{\"q\":\"a\"}"}}),
            json!({"type":"response.output_item.done","item":{"type":"function_call","id":"fc2","call_id":"c2","name":"search","arguments":"{\"q\":\"b\"}"}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", new_second);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    endpoint.join().unwrap();
    assert_eq!(
        delivered_calls(&chunks),
        [("c1", json!({"q":"a"})), ("c2", json!({"q":"b"}))],
        "{chunks:?}"
    );
    assert!(matches!(
        chunks.last(),
        Some(StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse)
        })
    ));

    // 7. Repeated output_item.done containing only call_id (neither output_index nor
    // item.id) after output_item.done closed index 0 must not execute the call twice.
    for with_initial_id in [false, true] {
        let added_item = if with_initial_id {
            json!({"type":"function_call","id":"fc1","call_id":"c1","name":"search"})
        } else {
            json!({"type":"function_call","call_id":"c1","name":"search"})
        };
        let done_item_0 = if with_initial_id {
            json!({"type":"function_call","id":"fc1","call_id":"c1","name":"search","arguments":"{\"q\":\"a\"}"})
        } else {
            json!({"type":"function_call","call_id":"c1","name":"search","arguments":"{\"q\":\"a\"}"})
        };
        let bare_repeat = events(
            &[
                json!({"type":"response.output_item.added","output_index":0,"item":added_item}),
                json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"q\":\"a\"}"}),
                json!({"type":"response.output_item.done","output_index":0,"item":done_item_0}),
                json!({"type":"response.output_item.done","item":{"type":"function_call","call_id":"c1","name":"search","arguments":"{\"q\":\"a\"}"}}),
                json!({"type":"response.completed","response":{"status":"completed","output":[done_item_0]}}),
            ],
            true,
        );
        let (config, endpoint) = server("text/event-stream", bare_repeat);
        let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
        endpoint.join().unwrap();
        assert_eq!(
            delivered_calls(&chunks),
            [("c1", json!({"q":"a"}))],
            "with_initial_id={with_initial_id}: {chunks:?}"
        );
        assert!(matches!(
            chunks.last(),
            Some(StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse)
            })
        ));
    }

    // 8. A conflicting repeated output_item.done with neither output_index nor item.id
    // must report an error without duplicating.
    let conflicting_bare_repeat = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"q\":\"a\"}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search","arguments":"{\"q\":\"a\"}"}}),
            json!({"type":"response.output_item.done","item":{"type":"function_call","call_id":"c1","name":"search","arguments":"{\"q\":\"different\"}"}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", conflicting_bare_repeat);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    endpoint.join().unwrap();
    assert_eq!(delivered_calls(&chunks), [("c1", json!({"q":"a"}))]);
    assert!(
        chunks
            .iter()
            .any(|c| matches!(c, StreamChunk::Error { .. })),
        "expected error on conflicting bare repeat: {chunks:?}"
    );
    assert!(!chunks.iter().any(|c| matches!(c, StreamChunk::Done { .. })));
}

#[tokio::test]
async fn responses_preserves_buffered_middle_argument_deltas_when_item_id_binds() {
    // 1. Middle delta buffered under item_id alone must be spliced before the final
    // delta that binds item_id to output_index 0.
    let bound_on_final_delta = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"knowledge_search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"query\":\"red "}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc1","delta":"and blue "}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc1","delta":"cars\"}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc1","call_id":"c1","name":"knowledge_search","arguments":"{\"query\":\"red and blue cars\"}"}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", bound_on_final_delta);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    endpoint.join().unwrap();
    assert_eq!(
        delivered_calls(&chunks),
        [("c1", json!({"query":"red and blue cars"}))],
        "{chunks:?}"
    );
    assert!(matches!(
        chunks.last(),
        Some(StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse)
        })
    ));

    // 2. If the closing delta omits item_id while unplaced fragments are buffered,
    // do not emit the partial "red cars" early before output_item.done resolves fc1.
    let bound_only_on_done = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"knowledge_search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"query\":\"red "}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc1","delta":"and blue "}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"cars\"}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc1","call_id":"c1","name":"knowledge_search","arguments":"{\"query\":\"red and blue cars\"}"}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", bound_only_on_done);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    endpoint.join().unwrap();
    assert_eq!(
        delivered_calls(&chunks),
        [("c1", json!({"query":"red and blue cars"}))],
        "{chunks:?}"
    );
    assert!(matches!(
        chunks.last(),
        Some(StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse)
        })
    ));

    // 3. Alternating indexed and unidentified fragments must keep their exact
    // arrival order when item_id binds on the final delta.
    let alternating = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"knowledge_search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"query\":\"red "}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc1","delta":"and "}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"blue "}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc1","delta":"cars\"}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc1","call_id":"c1","name":"knowledge_search","arguments":"{\"query\":\"red and blue cars\"}"}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", alternating);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    endpoint.join().unwrap();
    assert_eq!(
        delivered_calls(&chunks),
        [("c1", json!({"query":"red and blue cars"}))],
        "{chunks:?}"
    );
    assert!(matches!(
        chunks.last(),
        Some(StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse)
        })
    ));
}

#[tokio::test]
async fn responses_completed_delivers_pending_call_resolved_by_final_output() {
    // 1. Two unnamed searches: c1 completes by index, c2's arguments arrive under fc2
    // alone, and response.completed resolves and delivers c2 alongside c1.
    let item1 = json!({"type":"function_call","id":"fc1","call_id":"c1","name":"search","arguments":"{\"q\":\"one\"}"});
    let item2 = json!({"type":"function_call","id":"fc2","call_id":"c2","name":"search","arguments":"{\"q\":\"two\"}"});
    let resolved_in_completed = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search"}}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"c2","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"q\":\"one\"}"}),
            json!({"type":"response.function_call_arguments.done","item_id":"fc2","arguments":"{\"q\":\"two\"}"}),
            json!({"type":"response.completed","response":{"status":"completed","output":[item1,item2]}}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", resolved_in_completed);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    endpoint.join().unwrap();
    assert_eq!(
        delivered_calls(&chunks),
        [("c1", json!({"q":"one"})), ("c2", json!({"q":"two"}))],
        "{chunks:?}"
    );
    assert!(matches!(
        chunks.last(),
        Some(StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse)
        })
    ));

    // 2. If response.completed contradicts buffered arguments.done for pending c2,
    // report an error and do not emit c2 or finish Done.
    let conflicting_in_completed = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search"}}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"c2","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"q\":\"one\"}"}),
            json!({"type":"response.function_call_arguments.done","item_id":"fc2","arguments":"{\"q\":\"two\"}"}),
            json!({"type":"response.completed","response":{"status":"completed","output":[
                {"type":"function_call","id":"fc1","call_id":"c1","name":"search","arguments":"{\"q\":\"one\"}"},
                {"type":"function_call","id":"fc2","call_id":"c2","name":"search","arguments":"{\"q\":\"other\"}"}
            ]}}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", conflicting_in_completed);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    endpoint.join().unwrap();
    assert_eq!(delivered_calls(&chunks), [("c1", json!({"q":"one"}))]);
    assert!(
        chunks
            .iter()
            .any(|c| matches!(c, StreamChunk::Error { .. })),
        "expected error when response.completed conflicts with buffered c2: {chunks:?}"
    );
    assert!(!chunks.iter().any(|c| matches!(c, StreamChunk::Done { .. })));

    // 3. response.completed supplying two calls sharing call_id c1 (without item.ids)
    // must assign them distinct provider positions 0 and 1.
    let shared_call_id = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"knowledge_search"}}),
            json!({"type":"response.completed","response":{"status":"completed","output":[
                {"type":"function_call","call_id":"c1","name":"knowledge_search","arguments":"{\"q\":\"a\"}"},
                {"type":"function_call","call_id":"c1","name":"knowledge_search","arguments":"{\"q\":\"b\"}"}
            ]}}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", shared_call_id);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    endpoint.join().unwrap();
    let indexed: Vec<_> = chunks
        .iter()
        .filter_map(|c| match c {
            StreamChunk::ToolUseAt { index, call, .. } => {
                Some((*index, call.call_id.as_str(), call.arguments.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        indexed,
        [(0, "c1", json!({"q":"a"})), (1, "c1", json!({"q":"b"}))],
        "{chunks:?}"
    );
    assert!(matches!(
        chunks.last(),
        Some(StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse)
        })
    ));

    // 4. With fc1 already confirmed at index 0, response.completed adding fc2 with the
    // same call_id c1 must emit fc2 at index 1 rather than claiming index 0 was reused.
    let shared_call_id_with_ids = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc1","call_id":"c1","name":"knowledge_search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc1","delta":"{\"q\":\"a\"}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc1","call_id":"c1","name":"knowledge_search","arguments":"{\"q\":\"a\"}"}}),
            json!({"type":"response.completed","response":{"status":"completed","output":[
                {"type":"function_call","id":"fc1","call_id":"c1","name":"knowledge_search","arguments":"{\"q\":\"a\"}"},
                {"type":"function_call","id":"fc2","call_id":"c1","name":"knowledge_search","arguments":"{\"q\":\"b\"}"}
            ]}}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", shared_call_id_with_ids);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    endpoint.join().unwrap();
    let indexed: Vec<_> = chunks
        .iter()
        .filter_map(|c| match c {
            StreamChunk::ToolUseAt { index, call, .. } => {
                Some((*index, call.call_id.as_str(), call.arguments.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        indexed,
        [(0, "c1", json!({"q":"a"})), (1, "c1", json!({"q":"b"}))],
        "{chunks:?}"
    );
    assert!(matches!(
        chunks.last(),
        Some(StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse)
        })
    ));
}

#[tokio::test]
async fn responses_failed_or_refused_final_output_releases_no_unstarted_calls() {
    // 1. response.completed with status failed and an error must not emit an
    // unstarted call whose arguments first appear in response.output.
    let failed = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc1","call_id":"c1","name":"edit_file"}}),
            json!({"type":"response.completed","response":{"status":"failed","error":{"message":"upstream failure"},"output":[
                {"type":"function_call","id":"fc1","call_id":"c1","name":"edit_file","arguments":"{\"path\":\"a\"}"}
            ]}}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", failed);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    endpoint.join().unwrap();
    assert!(
        delivered_calls(&chunks).is_empty(),
        "failed response emitted unstarted call: {chunks:?}"
    );
    assert!(
        chunks.iter().any(|c| matches!(
            c,
            StreamChunk::Error { .. } | StreamChunk::ProviderFailure(_)
        )),
        "expected failure chunk: {chunks:?}"
    );
    assert!(!chunks.iter().any(|c| matches!(c, StreamChunk::Done { .. })));

    // 2. response.completed with a refusal content part and an unstarted call must
    // not emit the unstarted call and must end as Refusal.
    let refused_unstarted = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc1","call_id":"c1","name":"edit_file"}}),
            json!({"type":"response.completed","response":{"status":"completed","output":[
                {"type":"function_call","id":"fc1","call_id":"c1","name":"edit_file","arguments":"{\"path\":\"a\"}"},
                {"type":"message","content":[{"type":"refusal","refusal":"I cannot do that."}]}
            ]}}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", refused_unstarted);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    endpoint.join().unwrap();
    assert!(
        delivered_calls(&chunks).is_empty(),
        "refused response emitted unstarted call: {chunks:?}"
    );
    assert!(
        matches!(
            chunks.last(),
            Some(StreamChunk::Done {
                finish_reason: Some(FinishReason::Refusal)
            })
        ),
        "expected Done(Refusal): {chunks:?}"
    );

    // 3. Even when an earlier call already emitted before a refusal content part
    // arrives in response.completed, finish_reason must be Refusal (not ToolUse).
    let refused_after_started = events(
        &[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc1","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc1","delta":"{\"q\":\"a\"}"}),
            json!({"type":"response.completed","response":{"status":"completed","output":[
                {"type":"function_call","id":"fc1","call_id":"c1","name":"search","arguments":"{\"q\":\"a\"}"},
                {"type":"message","content":[{"type":"refusal","refusal":"Cannot continue."}]}
            ]}}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", refused_after_started);
    let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
    endpoint.join().unwrap();
    assert_eq!(delivered_calls(&chunks), [("c1", json!({"q":"a"}))]);
    assert!(
        matches!(
            chunks.last(),
            Some(StreamChunk::Done {
                finish_reason: Some(FinishReason::Refusal)
            })
        ),
        "refusal must take precedence over ToolUse: {chunks:?}"
    );
}

#[tokio::test]
async fn responses_rejects_split_argument_contradiction_on_pending_binding() {
    for binding in [
        // Bound via function_call_arguments.done
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"query\":\""}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc1","delta":"b\"}"}),
            json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"fc1","arguments":"{\"query\":\"a\"}"}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ],
        // Bound via output_item.done
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"query\":\""}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc1","delta":"b\"}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc1","call_id":"c1","name":"search","arguments":"{\"query\":\"a\"}"}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ],
        // Bound via response.completed
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"query\":\""}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc1","delta":"b\"}"}),
            json!({"type":"response.completed","response":{"status":"completed","output":[
                {"type":"function_call","id":"fc1","call_id":"c1","name":"search","arguments":"{\"query\":\"a\"}"}
            ]}}),
        ],
    ] {
        let (config, endpoint) = server("text/event-stream", events(&binding, true));
        let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
        endpoint.join().unwrap();
        assert!(
            delivered_calls(&chunks).is_empty(),
            "contradicted pending call must not be delivered: {chunks:?}"
        );
        assert!(
            chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::Error { .. })),
            "expected error for split argument contradiction: {chunks:?}"
        );
        assert!(!chunks.iter().any(|c| matches!(c, StreamChunk::Done { .. })));
    }
}

#[tokio::test]
async fn responses_reports_conflicting_or_malformed_continuations_after_early_delivery() {
    for conflicting in [
        // Extra non-whitespace delta after complete arguments
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"{\"q\":1}"}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":",\"extra\":2}"}),
        ],
        // Non-string delta after complete arguments
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"{\"q\":1}"}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":{"q":1}}),
        ],
        // Conflicting arguments on arguments.done
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"{\"q\":1}"}),
            json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"fc_1","arguments":"{\"q\":2}"}),
        ],
        // Non-string arguments (JSON object) on arguments.done after early delivery
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"{\"q\":1}"}),
            json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"fc_1","arguments":{"q":1}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ],
        // Conflicting arguments on output_item.done
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"{\"q\":1}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"other","arguments":"{\"q\":1}"}}),
        ],
        // Conflicting arguments in response.completed output after confirmation
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"{\"q\":1}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"search","arguments":"{\"q\":1}"}}),
            json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","id":"fc_1","call_id":"c1","name":"search","arguments":"{\"q\":2}"}]}}),
        ],
        // response.incomplete marking already-emitted call as incomplete
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"{\"q\":1}"}),
            json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"function_call","id":"fc_1","call_id":"c1","name":"search","status":"incomplete","arguments":"{\"q\":1}"}]}}),
        ],
        // Buffered conflicting arguments.done later bound via tool_progress confirmation
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"q\":1}"}),
            json!({"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{\"q\":2}"}),
            json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"fc_1","arguments":"{\"q\":1}"}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ],
        // Buffered conflicting arguments.done later bound only via response.completed
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"q\":1}"}),
            json!({"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{\"q\":2}"}),
            json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","id":"fc_1","call_id":"c1","name":"search","arguments":"{\"q\":1}"}]}}),
        ],
        // output_item.done changing emitted function_call's index to a message
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"{\"q\":1}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"fc_1","content":[]}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ],
        // response.completed changing emitted function_call's item type to a message
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"{\"q\":1}"}),
            json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","id":"fc_1","content":[]}]}}),
        ],
        // response.completed replacing unnamed emitted function_call at position 0 with labelled message
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"q\":1}"}),
            json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","id":"msg1","content":[]}]}}),
        ],
        // Orphan unbound arguments.done remaining at response.completed
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"search"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"q\":1}"}),
            json!({"type":"response.function_call_arguments.done","item_id":"fc_orphan","arguments":"{\"q\":2}"}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ],
    ] {
        let (config, server) = server("text/event-stream", events(&conflicting, true));
        let chunks = reply_chunks(ResponsesProvider::from_config(config).stream(request())).await;
        server.join().unwrap();
        assert_eq!(delivered_calls(&chunks), [("c1", json!({"q":1}))]);
        assert!(
            chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::Error { .. })),
            "expected error for conflicting continuation: {chunks:?}"
        );
        assert!(
            !chunks.iter().any(|c| matches!(c, StreamChunk::Done { .. })),
            "conflicting continuation must not finish Done: {chunks:?}"
        );
    }
}

#[tokio::test]
async fn anthropic_reports_conflicting_continuations_and_keeps_interleaved_byte_counts() {
    // 1. Conflicting non-whitespace delta before or after content_block_stop must report an error.
    for bad_events in [
        // Before content_block_stop
        vec![
            json!({"type":"message_start","message":{"usage":{"input_tokens":4,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c1","name":"search","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"q\":1}"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"q\":2}"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            json!({"type":"message_stop"}),
        ],
        // After content_block_stop (single block, inputs map empty)
        vec![
            json!({"type":"message_start","message":{"usage":{"input_tokens":4,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c1","name":"search","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"q\":1}"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":",\"extra\":2}"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            json!({"type":"message_stop"}),
        ],
        // After content_block_stop while another block is open
        vec![
            json!({"type":"message_start","message":{"usage":{"input_tokens":4,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c1","name":"search","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"q\":1}"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"c2","name":"search","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"extra"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            json!({"type":"message_stop"}),
        ],
        // Reusing a tool_use block index as a text block
        vec![
            json!({"type":"message_start","message":{"usage":{"input_tokens":4,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c1","name":"search","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"q\":1}"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            json!({"type":"message_stop"}),
        ],
    ] {
        let (config, endpoint) = server("text/event-stream", events(&bad_events, true));
        let chunks = reply_chunks(AnthropicProvider::from_config(config).stream(request())).await;
        endpoint.join().unwrap();
        assert_eq!(delivered_calls(&chunks), [("c1", json!({"q":1}))]);
        assert!(
            chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::Error { .. })),
            "expected error for conflicting Anthropic continuation: {chunks:?}"
        );
        assert!(
            !chunks.iter().any(|c| matches!(c, StreamChunk::Done { .. })),
            "conflicting Anthropic continuation must not finish Done: {chunks:?}"
        );
    }

    // 2. Closing block 1 must not stop byte counting for still-open block 0.
    let frag0a = "{\"q\":";
    let frag1 = "{\"q\":2}";
    let frag0b = "1}";
    let interleaved = events(
        &[
            json!({"type":"message_start","message":{"usage":{"input_tokens":4,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c0","name":"search","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":frag0a}}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"c1","name":"search","input":{}}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":frag1}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":frag0b}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            json!({"type":"message_stop"}),
        ],
        true,
    );
    let (config, endpoint) = server("text/event-stream", interleaved);
    let chunks: Vec<_> = AnthropicProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    endpoint.join().unwrap();
    let witness = chunks
        .iter()
        .rev()
        .find_map(|c| match c {
            StreamChunk::ProviderResponseWitness(w) => Some(w),
            _ => None,
        })
        .expect("witness");
    let tool_block = witness
        .content_blocks
        .iter()
        .find(|b| b.block_type == "tool_use")
        .expect("tool_use witness");
    assert_eq!(tool_block.count, 2);
    assert_eq!(
        tool_block.bytes,
        (frag0a.len() + frag1.len() + frag0b.len()) as u64,
        "{witness:?}"
    );
}

#[tokio::test]
async fn chat_completions_reports_conflicting_id_or_name_after_early_delivery() {
    for second in [
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"other_id"}]},"finish_reason":null}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"other_tool"}}]},"finish_reason":null}]}),
    ] {
        let body = events(
            &[
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"search","arguments":"{\"q\":1}"}}]},"finish_reason":null}]}),
                second,
                json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            ],
            false,
        );
        let (config, endpoint) = server("text/event-stream", body);
        let chunks = reply_chunks(OpenAiProvider::from_config(config).stream(request())).await;
        endpoint.join().unwrap();
        assert_eq!(delivered_calls(&chunks), [("c1", json!({"q":1}))]);
        assert!(
            chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::Error { .. })),
            "expected error for conflicting Chat Completions continuation: {chunks:?}"
        );
        assert!(
            !chunks.iter().any(|c| matches!(c, StreamChunk::Done { .. })),
            "conflicting Chat Completions continuation must not finish Done: {chunks:?}"
        );
    }
}

/// Usage after the cutoff reaches the caller before the stream ends. A
/// change waiting for a read must already have lost its place by then.
fn assert_closed_before_usage(chunks: &[StreamChunk], expected: impl Into<Option<FinishReason>>) {
    let usage = chunks
        .iter()
        .position(|chunk| matches!(chunk, StreamChunk::Usage(u) if u.output_tokens == Some(7)))
        .unwrap();
    assert!(
        chunks[..usage].contains(&StreamChunk::ToolCallsClosed),
        "{chunks:?}"
    );
    match expected.into() {
        Some(reason) => assert_eq!(
            chunks.last(),
            Some(&StreamChunk::Done {
                finish_reason: Some(reason)
            }),
            "{chunks:?}"
        ),
        None => assert!(
            matches!(
                chunks.last(),
                Some(StreamChunk::Error { .. } | StreamChunk::ProviderFailure(_))
            ),
            "{chunks:?}"
        ),
    }
    assert_eq!(delivered_calls(chunks).len(), 2, "{chunks:?}");
}

#[tokio::test]
async fn anthropic_closes_waiting_calls_on_the_stop_reason_before_message_stop() {
    for (reason, expected) in [
        ("refusal", Some(FinishReason::Refusal)),
        ("max_tokens", Some(FinishReason::Length)),
        ("model_context_window_exceeded", Some(FinishReason::Length)),
        ("schema_enforcement_failed", None),
        ("server_timeout", None),
        ("pause_turn", None),
    ] {
        let frames = events(
            &[
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"a","name":"read","input":{"page":1}}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"b","name":"write","input":{"page":2}}}),
                json!({"type":"content_block_stop","index":1}),
                json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"c","name":"write","input":{}}}),
                json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{"}}),
                json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":7}}),
                json!({"type":"message_stop"}),
            ],
            true,
        );
        let (config, endpoint) = server("text/event-stream", frames);
        let chunks: Vec<_> = AnthropicProvider::from_config(config)
            .stream(request())
            .collect()
            .await;
        endpoint.join().unwrap();
        assert_closed_before_usage(&chunks, expected);
    }
}

/// A reply can be known to have failed some way before its end. A call that
/// waits its turn must have lost it before anything more of the reply is told.
#[tokio::test]
async fn a_known_failure_closes_waiting_calls_before_the_rest_of_the_reply() {
    async fn check<P: LlmProvider>(build: fn(ProviderConfig) -> P, frames: &[Value], named: bool) {
        let (config, endpoint) = server("text/event-stream", events(frames, named));
        let chunks: Vec<_> = build(config).stream(request()).collect().await;
        endpoint.join().unwrap();
        assert_closed_before_usage(&chunks, None);
    }
    let block = |index: u32, id: &str, input: Value| json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":id,"name":"write","input":input}});
    check(
        AnthropicProvider::from_config,
        &[
            block(0, "a", json!({"page":1})),
            json!({"type":"content_block_stop","index":0}),
            block(1, "b", json!({"page":2})),
            json!({"type":"content_block_stop","index":1}),
            block(2, "c", json!({})),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"page\":"}}),
            json!({"type":"content_block_stop","index":2}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}),
            json!({"type":"message_stop"}),
        ],
        true,
    )
    .await;

    let calls = json!({"choices":[{"delta":{"tool_calls":[
        {"index":0,"id":"a","function":{"name":"read","arguments":"{}"}},
        {"index":1,"id":"b","function":{"name":"write","arguments":"{}"}}]}}]});
    let usage = json!({"prompt_tokens":9,"completion_tokens":7});
    for last in [
        json!({"error":{"message":"upstream failed","type":"server_error"},"usage":usage}),
        // More of a call that was already whole.
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]}}],"usage":usage}),
        // A last call whose arguments never parse.
        json!({"choices":[{"delta":{"tool_calls":[{"index":2,"id":"c","function":{"name":"write","arguments":"{"}}]},"finish_reason":"tool_calls"}],"usage":usage}),
    ] {
        check(OpenAiProvider::from_config, &[calls.clone(), last], false).await;
    }
}

/// Once one call's arguments can never be read the reply has failed, so a
/// whole call that follows it is not given out, whether or not one before it
/// was.
#[tokio::test]
async fn no_call_follows_one_whose_arguments_cannot_be_read() {
    async fn check<P: LlmProvider>(
        build: fn(ProviderConfig) -> P,
        frames: &[Value],
        named: bool,
        before: &[&str],
    ) {
        let (config, endpoint) = server("text/event-stream", events(frames, named));
        let chunks: Vec<_> = build(config).stream(request()).collect().await;
        endpoint.join().unwrap();
        let ids: Vec<_> = delivered_calls(&chunks).iter().map(|call| call.0).collect();
        assert_eq!(ids, before, "{chunks:?}");
        assert_eq!(
            chunks.contains(&StreamChunk::ToolCallsClosed),
            !before.is_empty(),
            "{chunks:?}"
        );
        assert!(
            matches!(chunks.last(), Some(StreamChunk::Error { .. })),
            "{chunks:?}"
        );
    }
    for first in [false, true] {
        let before: &[&str] = if first { &["a"] } else { &[] };
        // The bad call's arguments stop short, or go wrong part-way.
        for bad in ["{\"page\":", "{\"page\":}", "{\"page\":]"] {
            let block = |index: u32, id: &str, arguments: &str| {
                [
                    json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":id,"name":"write","input":{}}}),
                    json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":arguments}}),
                    json!({"type":"content_block_stop","index":index}),
                ]
            };
            let mut frames = Vec::new();
            if first {
                frames.extend(block(0, "a", "{}"));
            }
            frames.extend(block(1, "b", bad));
            frames.extend(block(2, "c", "{}"));
            frames.push(json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}));
            frames.push(json!({"type":"message_stop"}));
            check(AnthropicProvider::from_config, &frames, true, before).await;

            let item = |index: u32, id: &str, arguments: &str| json!({"type":"response.output_item.done","output_index":index,"item":{"type":"function_call","call_id":id,"name":"write","arguments":arguments}});
            let mut frames = Vec::new();
            if first {
                frames.push(item(0, "a", "{}"));
            }
            frames.push(item(1, "b", bad));
            frames.push(item(2, "c", "{}"));
            frames.push(json!({"type":"response.completed","response":{"status":"completed"}}));
            check(ResponsesProvider::from_config, &frames, true, before).await;
        }

        // Chat Completions does not say where a call ends, and a later frame
        // may go on with arguments that only stop short.
        let call = |index: usize, id: &str, arguments: &str| json!({"choices":[{"delta":{"tool_calls":[{"index":index,"id":id,"function":{"name":"write","arguments":arguments}}]}}]});
        let mut frames = Vec::new();
        if first {
            frames.push(call(0, "a", "{}"));
        }
        frames.push(call(before.len(), "b", "{\"page\":}"));
        frames.push(call(before.len() + 1, "c", "{}"));
        frames.push(json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}));
        check(OpenAiProvider::from_config, &frames, false, before).await;
    }
}

/// A call waiting its turn loses it when a later call's arguments go wrong,
/// not when the provider comes to the end of that call or of the reply.
/// Arguments that are only unfinished take nothing from it.
#[tokio::test]
async fn arguments_beyond_repair_close_waiting_calls_as_they_arrive() {
    async fn check<P: LlmProvider>(
        build: fn(ProviderConfig) -> P,
        frames: &[Value],
        named: bool,
        lost: bool,
        calls: usize,
    ) {
        let (config, endpoint) = server("text/event-stream", events(frames, named));
        let chunks: Vec<_> = build(config).stream(request()).collect().await;
        endpoint.join().unwrap();
        let text = chunks
            .iter()
            .position(|chunk| matches!(chunk, StreamChunk::Delta { .. }))
            .unwrap();
        assert_eq!(
            chunks[..text].contains(&StreamChunk::ToolCallsClosed),
            lost,
            "{frames:?} {chunks:?}"
        );
        assert_eq!(
            matches!(chunks.last(), Some(StreamChunk::Error { .. })),
            lost,
            "{chunks:?}"
        );
        let given = if lost { 1 } else { calls };
        assert_eq!(delivered_calls(&chunks).len(), given, "{chunks:?}");
    }
    // Deeper than the finished arguments are read.
    let nested = format!("{{\"page\":{}1{}}}", "[".repeat(200), "]".repeat(200));
    // The arguments as they have come when the reply goes on to something
    // else, and what would finish them, had they not gone wrong.
    for (arrived, rest) in [
        (r#"{"page":}"#, None),
        (r#"{"page":]"#, None),
        (r#"{"page":1,,"#, None),
        ("page", None),
        (r#"{"page":1]"#, None),
        (r#"{"page":"\x"#, None),
        (r#"{"page":"\uZ"#, None),
        (r#"{"page":"\udc"#, None),
        (r#"{"page":"\udc00"}"#, None),
        (r#"{"page":"\ud83dx"}"#, None),
        (r#"{"page":1e9999"#, None),
        (r#"{"page":1e9999}"#, None),
        (&nested, None),
        (r#"{"page":"#, Some("1}")),
        (r#"{"page":"]"#, Some(r#""}"#)),
        (r#"{"page":"a}"#, Some(r#""}"#)),
        (r#"{"page":"\u00"#, Some(r#"e9"}"#)),
        (r#"{"page":"\ud83d"#, Some(r#"\ude00"}"#)),
        (r#"{"page":1e"#, Some("5}")),
        (r#"{"page":tr"#, Some("ue}")),
        (r#"{"page":-"#, Some("1}")),
        (r#"{"page":[1,{"a":2}"#, Some("]}")),
    ] {
        let lost = rest.is_none();
        let rest = rest.unwrap_or_default();
        // Once whole, and once a character at a time.
        for pieces in [
            vec![arrived.to_owned()],
            arrived.chars().map(String::from).collect(),
        ] {
            let delta = |arguments: &str| json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":arguments}});
            let mut frames = vec![
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"a","name":"write","input":{}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"b","name":"write","input":{}}}),
            ];
            frames.extend(pieces.iter().map(|piece| delta(piece)));
            frames.push(json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}));
            frames.push(json!({"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"More."}}));
            frames.push(delta(rest));
            frames.push(json!({"type":"content_block_stop","index":1}));
            frames.push(json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}));
            frames.push(json!({"type":"message_stop"}));
            check(AnthropicProvider::from_config, &frames, true, lost, 2).await;

            let call = |index: usize, id: &str, arguments: &str| json!({"choices":[{"delta":{"tool_calls":[{"index":index,"id":id,"function":{"name":"write","arguments":arguments}}]}}]});
            let mut frames = vec![call(0, "a", "{}")];
            frames.extend(pieces.iter().map(|piece| call(1, "b", piece)));
            frames.push(json!({"choices":[{"delta":{"content":"More."}}]}));
            frames.push(call(1, "b", rest));
            frames.push(json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}));
            check(OpenAiProvider::from_config, &frames, false, lost, 2).await;
        }

        // Responses says when a call's arguments are finished. Until then
        // they are progress, and its last word on them replaces it.
        let item = |index: u32, id: &str, arguments: &str| json!({"type":"function_call","id":format!("item_{index}"),"call_id":id,"name":"write","arguments":arguments});
        let whole = format!("{arrived}{rest}");
        let unnamed = |mut item: Value| {
            item.as_object_mut().unwrap().remove("id");
            item
        };
        // The event may name its item by its place, by an id not met before,
        // or by nothing that tells it from the others that are open.
        for (says, opened) in [
            (
                json!({"item_id":"item_1","output_index":1}),
                item(1, "b", ""),
            ),
            (json!({"item_id":"item_1"}), unnamed(item(1, "b", ""))),
            (json!({"call_id":"b"}), item(1, "b", "")),
            (
                json!({"item_id":"","call_id":"b"}),
                unnamed(item(1, "b", "")),
            ),
            (json!({}), item(1, "b", "")),
        ] {
            let mut finished = says;
            finished["type"] = json!("response.function_call_arguments.done");
            finished["arguments"] = json!(whole);
            let frames = [
                json!({"type":"response.output_item.done","output_index":0,"item":item(0, "a", "{}")}),
                json!({"type":"response.output_item.added","output_index":1,"item":opened}),
                json!({"type":"response.output_item.added","output_index":2,"item":item(2, "c", "")}),
                finished,
                json!({"type":"response.output_text.delta","output_index":3,"delta":"More."}),
                json!({"type":"response.output_item.done","output_index":1,"item":item(1, "b", &whole)}),
                json!({"type":"response.output_item.done","output_index":2,"item":item(2, "c", "{}")}),
                json!({"type":"response.completed","response":{"status":"completed"}}),
            ];
            check(ResponsesProvider::from_config, &frames, true, lost, 3).await;
        }
    }
}

/// What a server says of one call's arguments under its item's id and at its
/// place has to be true of one call. Where no later event could make it so,
/// calls still waiting lose their turn then, and not when the item comes.
/// Anything that can still be true takes nothing from them.
#[tokio::test]
async fn contradicting_arguments_close_waiting_calls_as_they_arrive() {
    const PAGE: &str = r#"{"page":1}"#;
    let item = |index: u32, id: &str, arguments: &str| json!({"type":"function_call","id":format!("item_{index}"),"call_id":id,"name":"write","arguments":arguments});
    let delta = |said: Value, fragment: &str| {
        let mut event = said;
        event["type"] = json!("response.function_call_arguments.delta");
        event["delta"] = json!(fragment);
        event
    };
    let done = |said: Value, arguments: &str| {
        let mut event = said;
        event["type"] = json!("response.function_call_arguments.done");
        event["arguments"] = json!(arguments);
        event
    };
    let by_id = || json!({"item_id":"item_1"});
    let by_place = || json!({"output_index":1});
    let by_both = || json!({"item_id":"item_1","output_index":1});
    let named = |said: fn() -> Value, name: &str| {
        let mut said = said();
        said["name"] = json!(name);
        said
    };
    // What is said before the gap, and the arguments of the item after it,
    // where the two can be reconciled.
    let mut cases = Vec::new();
    for said in [by_id as fn() -> Value, by_place, by_both] {
        cases.extend([
            (vec![done(said(), PAGE), done(said(), "{}")], None),
            (vec![done(said(), "{}"), done(said(), PAGE)], None),
            (vec![delta(said(), PAGE), done(said(), "{}")], None),
            (
                vec![
                    delta(said(), r#"{"page":"#),
                    delta(said(), "1}"),
                    done(said(), "{}"),
                ],
                None,
            ),
            (vec![done(said(), PAGE), delta(said(), PAGE)], None),
            (
                vec![done(said(), PAGE), done(said(), r#" { "page" : 1 } "#)],
                Some(PAGE),
            ),
            (vec![delta(said(), PAGE), done(said(), PAGE)], Some(PAGE)),
            (
                vec![done(said(), ""), done(said(), PAGE), done(said(), " ")],
                Some(PAGE),
            ),
            (
                vec![delta(said(), r#"{"pa"#), done(said(), PAGE)],
                Some(PAGE),
            ),
        ]);
    }
    cases.extend([
        (
            vec![
                done(named(by_id, "write"), PAGE),
                done(named(by_id, "read"), PAGE),
            ],
            None,
        ),
        // Arguments that come with the opening item.
        (
            vec![
                json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","arguments":PAGE}}),
                done(by_place(), "{}"),
            ],
            None,
        ),
        (
            vec![
                json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","arguments":r#"{"pa"#}}),
                delta(by_id(), r#"ge":1}"#),
                done(by_id(), PAGE),
            ],
            Some(PAGE),
        ),
        // Fragments of one call under both names for it, in turn.
        (
            vec![
                delta(by_place(), r#"{"pa"#),
                delta(by_id(), r#"ge":"#),
                delta(by_place(), "1}"),
                done(by_id(), PAGE),
            ],
            Some(PAGE),
        ),
        // Either part can look whole without the other.
        (
            vec![
                delta(by_place(), r#"{"in":"#),
                delta(by_id(), PAGE),
                delta(by_place(), "}"),
                done(by_id(), r#"{"in":{"page":1}}"#),
            ],
            Some(r#"{"in":{"page":1}}"#),
        ),
        (
            vec![
                delta(by_place(), r#"{"q":"red "#),
                delta(by_id(), "and blue "),
                delta(by_place(), r#"cars"}"#),
                done(by_place(), r#"{"q":"red and blue cars"}"#),
            ],
            Some(r#"{"q":"red and blue cars"}"#),
        ),
        // The id turns out to be of another item.
        (
            vec![
                done(by_place(), PAGE),
                done(json!({"item_id":"item_2"}), "{}"),
            ],
            Some(PAGE),
        ),
        // The one place whose fragments could have made it true turns out to
        // be another item's.
        (
            vec![
                delta(by_place(), r#"{"in":"#),
                delta(json!({"item_id":"item_9"}), PAGE),
                done(json!({"item_id":"item_9"}), r#"{"in":{"page":1}}"#),
                delta(by_both(), "2}"),
            ],
            None,
        ),
    ]);
    for (said, arguments) in cases {
        // Whether the item opens with its name, and how it finishes.
        for (opens_named, item_done) in [(true, true), (true, false), (false, true), (false, false)]
        {
            for after_a_call in [true, false] {
                let mut opened = item(1, "b", "");
                opened.as_object_mut().unwrap().remove("id");
                if !opens_named {
                    opened.as_object_mut().unwrap().remove("name");
                }
                let whole = [
                    item(0, "a", "{}"),
                    item(1, "b", arguments.unwrap_or("{}")),
                    item(2, "c", "{}"),
                ];
                let first = if after_a_call {
                    json!({"type":"response.output_item.done","output_index":0,"item":whole[0]})
                } else {
                    json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"item_0"}})
                };
                let mut frames = vec![
                    first,
                    json!({"type":"response.output_item.added","output_index":1,"item":opened}),
                ];
                frames.extend(said.iter().cloned());
                frames.push(
                    json!({"type":"response.output_text.delta","output_index":3,"delta":"More."}),
                );
                if item_done {
                    frames.push(json!({"type":"response.output_item.done","output_index":1,"item":whole[1]}));
                    frames.push(json!({"type":"response.output_item.done","output_index":2,"item":whole[2]}));
                }
                let mut output = whole.to_vec();
                if !after_a_call {
                    output[0] = json!({"type":"message","id":"item_0","content":[]});
                }
                frames.push(json!({"type":"response.completed","response":{"status":"completed","output":output}}));
                let (config, endpoint) = server("text/event-stream", events(&frames, true));
                let chunks: Vec<_> = ResponsesProvider::from_config(config)
                    .stream(request())
                    .collect()
                    .await;
                endpoint.join().unwrap();
                let text = chunks
                    .iter()
                    .position(|chunk| matches!(chunk, StreamChunk::Delta { .. }));
                let closed = chunks
                    .iter()
                    .position(|chunk| *chunk == StreamChunk::ToolCallsClosed);
                let mut calls = delivered_calls(&chunks);
                calls.sort_by_key(|(id, _)| *id);
                let mut expected = Vec::new();
                if after_a_call {
                    expected.push(("a", json!({})));
                }
                if let Some(arguments) = arguments {
                    expected.push(("b", serde_json::from_str(arguments).unwrap()));
                    expected.push(("c", json!({})));
                    assert!(
                        closed.is_none_or(|closed| closed > text.unwrap()),
                        "{frames:?} {chunks:?}"
                    );
                    assert!(
                        matches!(
                            chunks.last(),
                            Some(StreamChunk::Done {
                                finish_reason: Some(FinishReason::ToolUse)
                            })
                        ),
                        "{frames:?} {chunks:?}"
                    );
                } else {
                    // Nothing has gone out for a retry to repeat, where no
                    // call has.
                    let given = chunks
                        .iter()
                        .any(|chunk| matches!(chunk, StreamChunk::ToolUseAt { .. }));
                    assert_eq!(closed.is_some(), given, "{frames:?} {chunks:?}");
                    assert_eq!(text, None, "{frames:?} {chunks:?}");
                    assert!(
                        matches!(chunks.last(), Some(StreamChunk::Error { message }) if message.contains("item_1") || message.contains("at index 1") || message.contains("item_9")),
                        "{frames:?} {chunks:?}"
                    );
                    // A call whole in its first account, and known by then,
                    // has gone out already.
                    calls.retain(|(id, _)| *id != "b");
                }
                assert_eq!(calls, expected, "{frames:?} {chunks:?}");
            }
        }
    }
}

/// Two calls can be open at once, each said in pieces at its place and under
/// its id. An id is of one place only, so two that need the same one cannot
/// both be right, and that shows before either is tied to a place. Nothing
/// can be added to arguments already finished, whichever way each was said;
/// where the two ways are not yet known to be of one call, that shows once
/// its item ties them.
#[tokio::test]
async fn what_is_said_of_two_open_calls_has_to_be_true_of_both() {
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Lost {
        AtOnce,
        WithItsItem,
        Never,
    }
    let delta = |said: &Value, fragment: &str| {
        let mut event = said.clone();
        event["type"] = json!("response.function_call_arguments.delta");
        event["delta"] = json!(fragment);
        event
    };
    let done = |said: &Value, arguments: &str| {
        let mut event = said.clone();
        event["type"] = json!("response.function_call_arguments.done");
        event["arguments"] = json!(arguments);
        event
    };
    let item = |id: &str, call_id: &str, arguments: &str| json!({"type":"function_call","id":id,"call_id":call_id,"name":"write","arguments":arguments});
    let closed_by_place = |index: u64, call_id: &str, arguments: &str| json!({"type":"response.output_item.done","output_index":index,"item":{"type":"function_call","call_id":call_id,"name":"write","arguments":arguments}});
    let (one, two) = (&json!({"output_index":1}), &json!({"output_index":2}));
    let (b, c) = (&json!({"item_id":"item_b"}), &json!({"item_id":"item_c"}));
    const IN: &str = r#"{"x":{}}"#;
    const MORE: &str = r#"{"page":"#;
    let open_at = |place: &Value| delta(place, r#"{"x":"#);
    let close_at = |place: &Value| delta(place, "}");

    // What is said before the gap, when it fails the reply, and what the
    // items say after the gap: the id and arguments at each place.
    let mut cases = vec![
        // Both ids need the one place whose pieces go round theirs.
        (
            vec![
                open_at(one),
                delta(b, "{}"),
                delta(c, "{}"),
                close_at(one),
                done(b, IN),
                done(c, IN),
            ],
            Lost::AtOnce,
            [("item_b", IN), ("item_c", IN)],
        ),
        // One of them is whole without it.
        (
            vec![
                open_at(one),
                delta(b, "{}"),
                delta(c, "{}"),
                close_at(one),
                done(b, IN),
                done(c, "{}"),
            ],
            Lost::Never,
            [("item_b", IN), ("item_c", "{}")],
        ),
        // There is a place for each.
        (
            vec![
                open_at(one),
                open_at(two),
                delta(b, "{}"),
                delta(c, "{}"),
                close_at(one),
                close_at(two),
                done(b, IN),
                done(c, IN),
            ],
            Lost::Never,
            [("item_b", IN), ("item_c", IN)],
        ),
        // The first id fits either place, and the second only the first.
        (
            vec![
                open_at(one),
                delta(c, "{}"),
                open_at(two),
                delta(b, "{}"),
                close_at(one),
                close_at(two),
                done(b, IN),
                done(c, IN),
            ],
            Lost::Never,
            [("item_c", IN), ("item_b", IN)],
        ),
        // Both places need the one id whose piece goes inside theirs.
        (
            vec![
                delta(one, "{"),
                delta(two, "{"),
                delta(b, r#""x":{}"#),
                delta(one, "}"),
                delta(two, "}"),
                done(one, IN),
                done(two, IN),
            ],
            Lost::AtOnce,
            [("item_b", IN), ("item_c", IN)],
        ),
        (
            vec![
                delta(one, "{"),
                delta(two, "{"),
                delta(b, r#""x":{}"#),
                delta(one, "}"),
                delta(two, "}"),
                done(one, IN),
                done(two, "{}"),
            ],
            Lost::Never,
            [("item_b", IN), ("item_c", "{}")],
        ),
        // The item at a place can finish before its id is known.
        (
            vec![delta(b, "{}"), closed_by_place(1, "b", "{}")],
            Lost::Never,
            [("item_b", "{}"), ("item_c", "{}")],
        ),
        (
            vec![
                delta(one, "{"),
                delta(b, r#""x":{}"#),
                delta(one, "}"),
                closed_by_place(1, "b", IN),
            ],
            Lost::Never,
            [("item_b", IN), ("item_c", "{}")],
        ),
        (
            vec![closed_by_place(1, "b", "{}"), delta(b, MORE)],
            Lost::WithItsItem,
            [("item_b", "{}"), ("item_c", "{}")],
        ),
    ];
    for (first, then) in [(b, one), (one, b)] {
        for (said, lost) in [
            (
                vec![done(first, "{}"), delta(then, MORE)],
                Lost::WithItsItem,
            ),
            (
                vec![done(first, "{}"), delta(then, "{}")],
                Lost::WithItsItem,
            ),
            // Finished again, the same, does not make room for more.
            (
                vec![done(first, "{}"), delta(then, MORE), done(then, "{}")],
                Lost::WithItsItem,
            ),
            (vec![delta(then, MORE), done(first, "{}")], Lost::Never),
            (vec![done(first, "{}"), delta(then, " ")], Lost::Never),
        ] {
            cases.push((said, lost, [("item_b", "{}"), ("item_c", "{}")]));
        }
        // What follows is of the other call.
        let other = if then == one { two } else { c };
        cases.push((
            vec![done(first, "{}"), delta(other, MORE), delta(other, "1}")],
            Lost::Never,
            [("item_b", "{}"), ("item_c", r#"{"page":1}"#)],
        ));
    }

    // The place that one id needs, or that needs it, turns out to have
    // another, whatever the event was that said so and however little else.
    let wrapped = vec![open_at(one), delta(b, "{}"), close_at(one), done(b, IN)];
    let inside = vec![
        delta(one, "{"),
        delta(b, r#""x":{}"#),
        delta(one, "}"),
        done(one, IN),
    ];
    let mut needs = Vec::new();
    for said in [wrapped, inside] {
        // The call at the place has gone out by then, or not.
        let mut sent = said.clone();
        sent.push(closed_by_place(1, "b", IN));
        needs.extend([said, sent]);
    }
    for said in needs {
        for (id, lost) in [("item_d", Lost::AtOnce), ("item_b", Lost::Never)] {
            let both = &json!({"item_id":id,"output_index":1});
            let item = json!({"type":"function_call","id":id,"call_id":"b","name":"write"});
            for event in [
                done(both, IN),
                done(both, " "),
                delta(both, ""),
                delta(both, " "),
                json!({"type":"response.output_item.added","output_index":1,"item":item}),
                json!({"type":"response.output_item.done","output_index":1,"item":closed_by_place(1, "b", IN)["item"],"item_id":id}),
            ] {
                let mut said = said.clone();
                said.push(event);
                cases.push((said, lost, [(id, IN), ("item_c", "{}")]));
            }
            // Only a reasoning item has a summary, so none is of item_b.
            if lost == Lost::AtOnce {
                for kind in ["part.added", "part.done", "text.delta", "text.done"] {
                    let mut event = both.clone();
                    event["type"] = json!(format!("response.reasoning_summary_{kind}"));
                    let mut said = said.clone();
                    said.push(event);
                    cases.push((said, lost, [(id, IN), ("item_c", "{}")]));
                }
            }
        }
    }

    for (said, lost, [first, second]) in cases {
        for (opens_named, item_done) in [(true, true), (true, false), (false, true), (false, false)]
        {
            let opened = |index: u64| {
                let mut item = json!({"type":"function_call"});
                if opens_named {
                    item["name"] = json!("write");
                    item["call_id"] = json!(if index == 1 { "b" } else { "c" });
                }
                json!({"type":"response.output_item.added","output_index":index,"item":item})
            };
            let items = [
                item("item_a", "a", "{}"),
                item(first.0, "b", first.1),
                item(second.0, "c", second.1),
            ];
            let ends = |index: usize| json!({"type":"response.output_item.done","output_index":index,"item":items[index]});
            let mut frames = vec![ends(0), opened(1), opened(2)];
            frames.extend(said.iter().cloned());
            frames.push(
                json!({"type":"response.output_text.delta","output_index":3,"delta":"More."}),
            );
            if item_done {
                frames.extend([ends(1), ends(2)]);
            }
            frames.push(json!({"type":"response.completed","response":{"status":"completed","output":items}}));
            let (config, endpoint) = server("text/event-stream", events(&frames, true));
            let chunks: Vec<_> = ResponsesProvider::from_config(config)
                .stream(request())
                .collect()
                .await;
            endpoint.join().unwrap();
            let context = format!("{lost:?} {frames:#?} {chunks:#?}");
            let text = chunks
                .iter()
                .position(|chunk| matches!(chunk, StreamChunk::Delta { .. }));
            let closed = chunks
                .iter()
                .position(|chunk| *chunk == StreamChunk::ToolCallsClosed);
            assert_eq!(text.is_none(), lost == Lost::AtOnce, "{context}");
            if lost == Lost::Never {
                assert!(
                    closed.is_none_or(|closed| closed > text.unwrap()),
                    "{context}"
                );
                assert!(
                    matches!(
                        chunks.last(),
                        Some(StreamChunk::Done {
                            finish_reason: Some(FinishReason::ToolUse)
                        })
                    ),
                    "{context}"
                );
                let mut calls = delivered_calls(&chunks);
                calls.sort_by_key(|(id, _)| *id);
                let read = |arguments: &str| serde_json::from_str::<Value>(arguments).unwrap();
                assert_eq!(
                    calls,
                    [
                        ("a", json!({})),
                        ("b", read(first.1)),
                        ("c", read(second.1))
                    ],
                    "{context}"
                );
            } else {
                assert!(closed.is_some(), "{context}");
                assert!(
                    matches!(chunks.last(), Some(StreamChunk::Error { .. })),
                    "{context}"
                );
                // A call whole before the gap has gone out already.
                let after = text.unwrap_or(chunks.len());
                assert!(
                    !chunks[after..]
                        .iter()
                        .any(|chunk| matches!(chunk, StreamChunk::ToolUseAt { .. })),
                    "{context}"
                );
            }
        }
    }
}

/// An item's id and its place can come with any event about it, and beside
/// the item, in it or both. The first event that gives an item a second id,
/// or an id a second place, ends the reply, whatever else it was for. An id
/// or place that is left out contradicts nothing, and one that comes late is
/// taken up from the event that brings it.
#[tokio::test]
async fn every_event_has_to_keep_to_the_ids_and_places_already_given() {
    let call = |id: &str, call_id: &str, arguments: &str| json!({"type":"function_call","id":id,"call_id":call_id,"name":"write","arguments":arguments});
    let without_id = |mut item: Value| {
        item.as_object_mut().unwrap().remove("id");
        item
    };
    let (a, b) = (call("item_a", "a", "{}"), call("item_b", "b", "{}"));
    let part = json!({"type":"output_text","text":""});
    let kinds = [
        ("output_text.delta", json!({"delta":""})),
        ("output_text.done", json!({"text":""})),
        ("output_text.annotation.added", json!({"annotation":{}})),
        ("content_part.added", json!({"part":part})),
        ("content_part.done", json!({"part":part})),
        ("reasoning_summary_part.added", json!({})),
        ("reasoning_summary_part.done", json!({})),
        ("reasoning_summary_text.delta", json!({"delta":""})),
        ("reasoning_summary_text.done", json!({"text":""})),
        ("reasoning_text.delta", json!({"delta":""})),
        ("reasoning_text.done", json!({"text":""})),
        ("function_call_arguments.delta", json!({"delta":""})),
        ("function_call_arguments.done", json!({"arguments":""})),
        ("web_search_call.in_progress", json!({})),
        ("output_item.added", json!({})),
        (
            "output_item.added",
            json!({"item":without_id(call("", "b", ""))}),
        ),
        ("output_item.done", json!({})),
        ("output_item.done", json!({"item":without_id(b.clone())})),
    ];
    // Each event, and whether the reply can go on after it.
    let mut cases = Vec::new();
    for (kind, fields) in kinds {
        for (names, agrees) in [
            (json!({"item_id":"item_z","output_index":1}), false),
            (json!({"item_id":"item_b","output_index":2}), false),
            (json!({"item_id":"item_b","output_index":1}), true),
            (json!({"item_id":"","output_index":1}), true),
            (json!({"output_index":1}), true),
            (json!({"item_id":"item_b"}), true),
        ] {
            let mut event = fields.clone();
            event["type"] = json!(format!("response.{kind}"));
            for (field, value) in names.as_object().unwrap() {
                event[field] = value.clone();
            }
            cases.push((event, agrees));
        }
    }
    for (beside, inside, agrees) in [
        ("item_b", "item_z", false),
        ("item_z", "item_b", false),
        ("", "item_z", false),
        ("", "item_b", true),
        ("item_b", "", true),
        ("item_b", "item_b", true),
    ] {
        for (kind, arguments) in [("added", ""), ("done", "{}")] {
            cases.push((
                json!({"type":format!("response.output_item.{kind}"),"output_index":1,"item_id":beside,"item":call(inside, "b", arguments)}),
                agrees,
            ));
        }
    }
    for (event, agrees) in cases {
        // Whether the item's id was known from its start, or from a text
        // event after it, and whether a call has gone out before.
        for known_late in [false, true] {
            for after_a_call in [true, false] {
                let mut opened = call("item_b", "b", "");
                let mut frames = vec![if after_a_call {
                    json!({"type":"response.output_item.done","output_index":0,"item":a})
                } else {
                    json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"item_a"}})
                }];
                if known_late {
                    opened = without_id(opened);
                }
                frames.push(
                    json!({"type":"response.output_item.added","output_index":1,"item":opened}),
                );
                if known_late {
                    frames.push(json!({"type":"response.output_text.done","output_index":1,"item_id":"item_b","text":""}));
                }
                frames.push(event.clone());
                frames.push(json!({"type":"response.output_text.delta","delta":"More."}));
                frames.push(json!({"type":"response.output_item.done","output_index":1,"item":b}));
                let first = if after_a_call {
                    a.clone()
                } else {
                    json!({"type":"message","id":"item_a","content":[]})
                };
                frames.push(json!({"type":"response.completed","response":{"status":"completed","output":[first, b]}}));
                let (config, endpoint) = server("text/event-stream", events(&frames, true));
                let chunks: Vec<_> = ResponsesProvider::from_config(config)
                    .stream(request())
                    .collect()
                    .await;
                endpoint.join().unwrap();
                let context = format!("{event} {known_late} {after_a_call} {chunks:?}");
                let text = chunks
                    .iter()
                    .any(|chunk| matches!(chunk, StreamChunk::Delta { .. }));
                assert_eq!(text, agrees, "{context}");
                let mut expected = Vec::new();
                if after_a_call {
                    expected.push(("a", json!({})));
                }
                if agrees {
                    expected.push(("b", json!({})));
                    assert!(
                        matches!(chunks.last(), Some(StreamChunk::Done { .. })),
                        "{context}"
                    );
                } else {
                    assert_eq!(
                        chunks.contains(&StreamChunk::ToolCallsClosed),
                        after_a_call,
                        "{context}"
                    );
                    assert!(
                        matches!(chunks.last(), Some(StreamChunk::Error { message }) if message.contains("item_")),
                        "{context}"
                    );
                }
                assert_eq!(delivered_calls(&chunks), expected, "{context}");
            }
        }
    }
}

/// The pieces that came under an item's id are of its call from the event
/// that gives the id its place, and so is any other way of saying where.
#[tokio::test]
async fn a_call_is_whole_once_any_event_gives_its_id_a_place() {
    for kind in [
        "output_text.done",
        "content_part.added",
        "reasoning_summary_part.added",
    ] {
        let item = json!({"type":"function_call","id":"item_b","call_id":"b","name":"write","arguments":r#"{"q":"a b"}"#});
        let delta = |mut said: Value, fragment: &str| {
            said["type"] = json!("response.function_call_arguments.delta");
            said["delta"] = json!(fragment);
            said
        };
        let frames = [
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"b","name":"write"}}),
            delta(json!({"output_index":1}), r#"{"q":"a"#),
            delta(json!({"item_id":"item_b"}), " "),
            delta(json!({"output_index":1}), r#"b"}"#),
            json!({"type":format!("response.{kind}"),"output_index":1,"item_id":"item_b"}),
            json!({"type":"response.output_text.delta","delta":"More."}),
            json!({"type":"response.completed","response":{"status":"completed","output":[item]}}),
        ];
        let (config, endpoint) = server("text/event-stream", events(&frames, true));
        let chunks: Vec<_> = ResponsesProvider::from_config(config)
            .stream(request())
            .collect()
            .await;
        endpoint.join().unwrap();
        let text = chunks
            .iter()
            .position(|chunk| matches!(chunk, StreamChunk::Delta { .. }))
            .unwrap();
        assert_eq!(
            delivered_calls(&chunks[..text]),
            [("b", json!({"q": "a b"}))],
            "{chunks:?}"
        );
        assert_eq!(delivered_calls(&chunks).len(), 1, "{chunks:?}");
        assert!(
            matches!(chunks.last(), Some(StreamChunk::Done { .. })),
            "{chunks:?}"
        );
    }
}

/// The chunks of a Responses reply made of these events.
async fn responses_chunks(frames: &[Value]) -> Vec<StreamChunk> {
    let (config, endpoint) = server("text/event-stream", events(frames, true));
    let chunks = ResponsesProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    endpoint.join().unwrap();
    chunks
}

/// An item whose place was left out has none until an event says it. Another
/// item can turn up where it might have been, and it can turn up later
/// itself, wherever that is. Each call is still given once.
#[tokio::test]
async fn an_item_without_a_place_gives_way_to_one_that_has_it() {
    let call = |id: &str, call_id: &str, arguments: &str| json!({"type":"function_call","id":id,"call_id":call_id,"name":"write","arguments":arguments});
    let without_id = |mut item: Value| {
        item.as_object_mut().unwrap().remove("id");
        item
    };
    let b = call("item_b", "b", r#"{"n":1}"#);
    let c = call("item_c", "c", r#"{"n":2}"#);
    let opened = |item: Value| json!({"type":"response.output_item.added","item":item});
    let at = |index: u64, mut event: Value| {
        event["output_index"] = json!(index);
        event
    };
    let arguments = |kind: &str, field: &str, text: &str| {
        let mut event =
            json!({"type":format!("response.function_call_arguments.{kind}"),"item_id":"item_b"});
        event[field] = json!(text);
        event
    };
    // How the call without a place is met.
    let first_met = [
        vec![opened(call("item_b", "b", ""))],
        vec![
            opened(call("item_b", "b", "")),
            arguments("delta", "delta", r#"{"n":"#),
        ],
        vec![arguments("done", "arguments", r#"{"n":1}"#)],
        vec![
            opened(call("item_b", "b", "")),
            arguments("done", "arguments", r#"{"n":1}"#),
        ],
        vec![opened(without_id(call("", "b", "")))],
        vec![json!({"type":"response.output_item.done","item":b})],
    ];
    let text = |kind: &str, field: &str| {
        let mut event = json!({"type":format!("response.{kind}"),"item_id":"item_m"});
        event[field] = json!("");
        event
    };
    let message = json!({"type":"message","id":"item_m","content":[]});
    let c_done = json!({"type":"response.output_item.done","item":c});
    // What then comes at the place after the first call's, and whether it is
    // a call.
    let intruders = [
        (vec![text("output_text.delta", "delta")], false),
        (vec![text("content_part.added", "part")], false),
        (vec![text("reasoning_summary_text.delta", "delta")], false),
        (vec![opened(message.clone())], false),
        (vec![opened(call("item_c", "c", "")), c_done.clone()], true),
        (vec![c_done], true),
        (
            vec![
                opened(without_id(call("", "c", ""))),
                json!({"type":"response.output_item.done","item":without_id(c.clone())}),
            ],
            true,
        ),
    ];
    for met in &first_met {
        for (intruder, is_call) in &intruders {
            for place in [Some(2), Some(4), None] {
                let a = call("item_a", "a", "{}");
                let mut frames =
                    vec![json!({"type":"response.output_item.done","output_index":0,"item":a})];
                frames.extend(met.iter().cloned());
                frames.extend(intruder.iter().cloned().map(|event| at(1, event)));
                // Its own place, or only the final output.
                if let Some(place) = place {
                    frames.push(at(
                        place,
                        json!({"type":"response.output_item.done","item":b}),
                    ));
                }
                let between = if *is_call { &c } else { &message };
                frames.push(json!({"type":"response.completed","response":{"status":"completed","output":[a, between, b]}}));
                let chunks = responses_chunks(&frames).await;
                let mut expected = vec![("a", json!({})), ("b", json!({"n":1}))];
                if *is_call {
                    expected.push(("c", json!({"n":2})));
                }
                let mut calls = delivered_calls(&chunks);
                calls.sort_by_key(|(id, _)| *id);
                assert_eq!(calls, expected, "{frames:#?} {chunks:?}");
                assert!(
                    matches!(chunks.last(), Some(StreamChunk::Done { .. })),
                    "{frames:#?} {chunks:?}"
                );
            }
        }
    }
}

/// A call can be met twice, under its id and at its place. The event that
/// gives the two together makes them one: its pieces are put in order, and
/// what does not fit fails the reply there. A place once given stays.
#[tokio::test]
async fn an_id_and_a_place_met_apart_become_one_call() {
    let item = |arguments: &str| json!({"type":"function_call","id":"item_b","call_id":"b","name":"write","arguments":arguments});
    let whole = r#"{"x":{}}"#;
    let opened = json!({"type":"response.output_item.added","item":item("")});
    let delta = |said: Value, fragment: &str| {
        let mut event = said;
        event["type"] = json!("response.function_call_arguments.delta");
        event["delta"] = json!(fragment);
        event
    };
    let at_place = || json!({"output_index":3});
    let by_id = || json!({"item_id":"item_b"});
    let apart = [
        opened.clone(),
        delta(at_place(), r#"{"x":"#),
        delta(by_id(), "{}"),
        delta(at_place(), "}"),
    ];
    let differing = [
        opened.clone(),
        delta(at_place(), "{}"),
        delta(at_place(), " "),
    ];
    for (said, fits) in [(&apart[..], true), (&differing[..], false)] {
        for tie in [
            json!({"type":"response.function_call_arguments.done","output_index":3,"item_id":"item_b","arguments":whole}),
            json!({"type":"response.output_item.done","output_index":3,"item":item(whole)}),
        ] {
            let mut frames = said.to_vec();
            frames.push(tie);
            frames.push(json!({"type":"response.output_text.delta","delta":"More."}));
            frames.push(json!({"type":"response.completed","response":{"status":"completed","output":[item(whole)]}}));
            let chunks = responses_chunks(&frames).await;
            let text = chunks
                .iter()
                .any(|chunk| matches!(chunk, StreamChunk::Delta { .. }));
            assert_eq!(text, fits, "{frames:#?} {chunks:?}");
            let calls = delivered_calls(&chunks);
            if fits {
                assert_eq!(calls, [("b", json!({"x":{}}))], "{frames:#?} {chunks:?}");
                assert!(matches!(chunks.last(), Some(StreamChunk::Done { .. })));
            } else {
                assert_eq!(calls, [], "{frames:#?} {chunks:?}");
                assert!(matches!(chunks.last(), Some(StreamChunk::Error { .. })));
            }
        }
    }

    // Nothing but the reply's end says that the two are one.
    let end = json!({"type":"response.completed","response":{"status":"completed"}});
    let chunks = responses_chunks(&[
        opened.clone(),
        delta(at_place(), r#"{"x":"#),
        delta(at_place(), "{}}"),
        end.clone(),
    ])
    .await;
    assert_eq!(
        delivered_calls(&chunks),
        [("b", json!({"x":{}}))],
        "{chunks:?}"
    );
    assert!(
        matches!(
            chunks.last(),
            Some(StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse)
            })
        ),
        "{chunks:?}"
    );

    let text = |index: u64| json!({"type":"response.output_text.delta","output_index":index,"item_id":"item_b","delta":"More."});
    let chunks = responses_chunks(&[opened, text(3), text(4), end]).await;
    assert!(
        matches!(chunks.last(), Some(StreamChunk::Error { message }) if message.contains("from output_index 3 to 4")),
        "{chunks:?}"
    );
}

/// What is known of a call by its id and what is known of one by its place
/// can be of one call or of two, however alike they are. Neither is given
/// twice, and neither is lost: an event that says where the id belongs tells
/// them apart, or else the final output does.
#[tokio::test]
async fn accounts_by_id_and_by_place_are_one_call_only_where_the_reply_says_so() {
    let item = |id: &str, arguments: &str| {
        let mut item =
            json!({"type":"function_call","call_id":"w","name":"write","arguments":arguments});
        if !id.is_empty() {
            item["id"] = json!(id);
        }
        item
    };
    let at = |index: u64, mut event: Value| {
        event["output_index"] = json!(index);
        event
    };
    let opened = |id: &str| json!({"type":"response.output_item.added","item":item(id, "")});
    let done = |id: &str, arguments: &str| json!({"type":"response.output_item.done","item":item(id, arguments)});
    let said = |kind: &str, field: &str, text: &str| {
        let mut event = json!({"type":format!("response.function_call_arguments.{kind}")});
        event[field] = json!(text);
        event
    };
    const X: &str = r#"{"x":1}"#;
    let mut cases = Vec::new();
    // One call, opened under its id and finished at its place.
    for pieces in [
        vec![at(0, said("done", "arguments", "{}"))],
        vec![at(0, said("delta", "delta", "{}"))],
        vec![
            at(0, said("delta", "delta", "{")),
            at(0, said("delta", "delta", "}")),
        ],
        vec![],
    ] {
        let mut frames = vec![opened("b")];
        frames.extend(pieces);
        frames.push(at(0, done("", "{}")));
        cases.push((frames, Some(vec![item("b", "{}")]), Some(vec!["{}"])));
    }
    // Two calls alike, where the id turns out to be of another place.
    for frames in [
        vec![at(0, opened("")), done("b", "{}"), at(4, done("b", "{}"))],
        vec![
            at(0, done("", "{}")),
            done("b", "{}"),
            at(4, done("b", "{}")),
        ],
        vec![done("b", "{}"), at(0, opened("")), at(4, done("b", "{}"))],
        vec![
            done("b", "{}"),
            at(0, done("", "{}")),
            at(4, said("done", "arguments", "{}")),
            at(4, done("b", "{}")),
        ],
    ] {
        for output in [
            vec![item("a", "{}"), item("b", "{}")],
            vec![item("", "{}"), item("b", "{}")],
            vec![item("b", "{}"), item("", "{}")],
        ] {
            cases.push((frames.clone(), Some(output), Some(vec!["{}", "{}"])));
        }
        if frames
            .iter()
            .any(|frame| frame["output_index"] == 0 && frame["type"] == "response.output_item.done")
        {
            cases.push((frames, None, Some(vec!["{}", "{}"])));
        }
    }
    // The listing that is just what the stream gave is that call, and not one
    // that only shares its call_id.
    for place in [Some(0), Some(4), None] {
        for mut output in [
            [item("", "{}"), item("b", X)],
            [item("", "{}"), item("", X)],
        ] {
            for _ in 0..2 {
                output.reverse();
                let frame = match place {
                    Some(place) => at(place, done("", "{}")),
                    None => done("", "{}"),
                };
                cases.push((vec![frame], Some(output.to_vec()), Some(vec!["{}", X])));
            }
        }
    }
    // Arguments given at a place have to be those of the call listed there.
    for kind in [("done", "arguments"), ("delta", "delta")] {
        let frames = |text: &str| vec![opened("b"), at(0, said(kind.0, kind.1, text))];
        cases.push((frames(X), Some(vec![item("b", "{}")]), None));
        cases.push((frames(X), Some(vec![item("b", X)]), Some(vec![X])));
        cases.push((frames(X), None, Some(vec![X])));
        let swapped = vec![at(0, opened("")), {
            let mut event = said(kind.0, kind.1, X);
            event["item_id"] = json!("b");
            event
        }];
        cases.push((swapped.clone(), Some(vec![item("b", "{}")]), None));
        cases.push((swapped, Some(vec![item("b", X)]), Some(vec![X])));
    }
    for (mut frames, output, expected) in cases {
        let mut response = json!({"status":"completed"});
        if let Some(output) = output {
            response["output"] = json!(output);
        }
        frames.push(json!({"type":"response.completed","response":response}));
        let chunks = responses_chunks(&frames).await;
        let mut given: Vec<String> = delivered_calls(&chunks)
            .iter()
            .map(|(_, arguments)| arguments.to_string())
            .collect();
        given.sort_by_key(String::len);
        assert_eq!(
            matches!(chunks.last(), Some(StreamChunk::Done { .. })),
            expected.is_some(),
            "{frames:#?} {chunks:?}"
        );
        assert_eq!(
            given,
            expected.unwrap_or_default(),
            "{frames:#?} {chunks:?}"
        );
    }
}

/// A call is opened under its id or at its place, and its arguments come the
/// other way, in part or whole. Nothing but the reply's end says that the two
/// are of one call. If it ends well they are, whether its output names the
/// call, lists nothing or is left out, and whether or not the call was given
/// out before then.
#[tokio::test]
async fn arguments_told_the_other_way_reach_their_call_at_the_end() {
    const IN: &str = r#"{"x":{}}"#;
    let by = |id: bool, mut event: Value| {
        if id {
            event["item_id"] = json!("b");
        } else {
            event["output_index"] = json!(0);
        }
        event
    };
    let item = |id: bool, arguments: &str| {
        let mut item =
            json!({"type":"function_call","call_id":"w","name":"write","arguments":arguments});
        if id {
            item["id"] = json!("b");
        }
        item
    };
    let about = |id: bool, kind: &str, arguments: &str| {
        let mut event = json!({"type":format!("response.output_item.{kind}"),
            "item":item(id, arguments)});
        if !id {
            event["output_index"] = json!(0);
        }
        event
    };
    let delta = |id: bool, text: &str| {
        by(
            id,
            json!({"type":"response.function_call_arguments.delta","delta":text}),
        )
    };
    let done = |id: bool, text: &str| {
        by(
            id,
            json!({"type":"response.function_call_arguments.done","arguments":text}),
        )
    };
    let ends = |arguments: &str| {
        [
            json!({"status":"completed"}),
            json!({"status":"completed","output":[]}),
            json!({"status":"completed","output":[item(true, arguments)]}),
            json!({"status":"completed","output":[item(false, arguments)]}),
        ]
    };
    let mut cases = Vec::new();
    for own in [true, false] {
        let other = !own;
        for (pieces, whole) in [
            (vec![done(other, "{}")], "{}"),
            (vec![delta(other, "{}")], "{}"),
            (vec![delta(other, "{"), delta(other, "}")], "{}"),
            (vec![delta(own, "{"), delta(other, "}")], "{}"),
            (vec![delta(other, "{"), delta(own, "}")], "{}"),
            // The middle would pass for the whole of it.
            (
                vec![
                    delta(other, r#"{"x":"#),
                    delta(own, "{}"),
                    delta(other, "}"),
                ],
                IN,
            ),
            (
                vec![delta(own, r#"{"x":"#), delta(other, "{}"), delta(own, "}")],
                IN,
            ),
        ] {
            for finish in [
                vec![],
                vec![done(own, whole)],
                vec![done(other, whole)],
                vec![about(own, "done", whole)],
                vec![about(other, "done", whole)],
                vec![done(own, whole), done(other, whole)],
                vec![done(other, whole), about(other, "done", whole)],
            ] {
                for end in ends(whole) {
                    let mut frames = vec![about(own, "added", "")];
                    frames.extend(pieces.iter().cloned());
                    frames.extend(finish.iter().cloned());
                    cases.push((frames, end, Some(whole)));
                }
            }
        }
        // Two accounts of it that cannot both be true.
        for said in [
            vec![done(other, "{}"), done(own, IN)],
            vec![done(own, IN), done(other, "{}")],
            vec![delta(other, r#"{"y":"#), delta(own, "{}"), done(own, "{}")],
        ] {
            let conflict = said.len() == 2;
            for end in ends(IN).into_iter().chain(ends("{}")) {
                let listed = &end["output"][0]["arguments"];
                if conflict || *listed == IN {
                    let mut frames = vec![about(own, "added", "")];
                    frames.extend(said.iter().cloned());
                    cases.push((frames, end, None));
                }
            }
        }
        // Arguments that either of two calls could be asking with.
        for arguments in [done(other, "{}"), delta(other, "{}")] {
            for end in &ends("{}")[..2] {
                let mut second = about(own, "added", "");
                second["item"]["call_id"] = json!("v");
                if own {
                    second["item"]["id"] = json!("c");
                } else {
                    second["output_index"] = json!(1);
                }
                let frames = vec![about(own, "added", ""), second, arguments.clone()];
                cases.push((frames, end.clone(), None));
            }
        }
    }
    for (mut frames, end, whole) in cases {
        frames.push(json!({"type":"response.completed","response":end}));
        let chunks = responses_chunks(&frames).await;
        let calls = delivered_calls(&chunks);
        if let Some(whole) = whole {
            let whole: Value = serde_json::from_str(whole).unwrap();
            assert_eq!(calls, [("w", whole)], "{frames:#?} {chunks:?}");
            assert!(
                matches!(
                    chunks.last(),
                    Some(StreamChunk::Done {
                        finish_reason: Some(FinishReason::ToolUse)
                    })
                ),
                "{frames:#?} {chunks:?}"
            );
        } else {
            assert!(calls.len() < 2, "{frames:#?} {chunks:?}");
            assert!(
                matches!(chunks.last(), Some(StreamChunk::Error { .. })),
                "{frames:#?} {chunks:?}"
            );
        }
    }
}

/// Arguments come the other way from the call they are of, between two calls
/// that are told of in full. They can repeat as much of the call as they like,
/// and the output can leave out any of the three. All are given, in order.
#[tokio::test]
async fn arguments_reach_a_call_that_the_final_output_leaves_out() {
    const B: &str = r#"{"n":1}"#;
    let item = |id: &str, arguments: &str| json!({"type":"function_call","id":id,"call_id":id,"name":"write","arguments":arguments});
    let done = |index: u64, item: &Value| json!({"type":"response.output_item.done","output_index":index,"item":item});
    let (a, b, c) = (
        item("a", r#"{"n":0}"#),
        item("b", B),
        item("c", r#"{"n":2}"#),
    );
    let named = |id: bool, mut event: Value| {
        if id && event["item"].is_object() {
            event["item"]["id"] = json!("b");
        } else if id {
            event["item_id"] = json!("b");
        } else {
            event["output_index"] = json!(1);
        }
        event
    };
    let about = |id: bool, kind: &str, arguments: &str| {
        let item =
            json!({"type":"function_call","call_id":"b","name":"write","arguments":arguments});
        named(
            id,
            json!({"type":format!("response.output_item.{kind}"),"item":item}),
        )
    };
    let arguments = |id: bool, kind: &str, field: &str, text: &str| {
        named(
            id,
            json!({"type":format!("response.function_call_arguments.{kind}"),field:text}),
        )
    };
    let listed = [a.clone(), b.clone(), c.clone()];
    let mut outputs: Vec<Option<Vec<Value>>> = vec![None];
    for which in 0..8 {
        let kept = (0..3).filter(|at| which >> at & 1 == 1);
        outputs.push(Some(kept.map(|at| listed[at].clone()).collect()));
    }
    for own in [true, false] {
        let confirmed = |also: &[&str]| {
            let mut event = arguments(!own, "done", "arguments", B);
            for field in also {
                event[field] = b[field].clone();
            }
            event
        };
        let mut nameless = about(own, "added", "");
        nameless["item"].as_object_mut().unwrap().remove("call_id");
        let opened = || about(own, "added", "");
        let fragment = |own: bool, text: &str| arguments(own, "delta", "delta", text);
        // The second way can open the call again, and say as much of it.
        let mut opened_twice = Vec::new();
        for left_out in [&[][..], &["name"], &["call_id"], &["name", "call_id"]] {
            let mut again = about(!own, "added", "");
            for field in left_out {
                again["item"].as_object_mut().unwrap().remove(*field);
            }
            let both = || vec![opened(), again.clone()];
            opened_twice.push([both(), vec![confirmed(&[])]].concat());
            for first in [own, !own] {
                let texts = [r#"{"n""#, ":", "1}"].into_iter().enumerate();
                let parts = texts.map(|(at, text)| fragment((at % 2 == 0) == first, text));
                opened_twice.push(both().into_iter().chain(parts).collect());
            }
        }
        let once = [
            vec![opened(), confirmed(&[])],
            vec![opened(), confirmed(&["name"])],
            vec![opened(), confirmed(&["call_id"])],
            vec![opened(), confirmed(&["name", "call_id"])],
            vec![nameless.clone(), confirmed(&["call_id"])],
            vec![nameless, confirmed(&["name", "call_id"])],
            vec![opened(), fragment(!own, B)],
            vec![opened(), fragment(own, r#"{"n":"#), fragment(!own, "1}")],
        ];
        for said in once.into_iter().chain(opened_twice) {
            for finished in [false, true] {
                for output in &outputs {
                    let mut frames = vec![done(0, &a)];
                    frames.extend(said.iter().cloned());
                    if finished {
                        frames.push(about(own, "done", B));
                    }
                    frames.push(done(2, &c));
                    let mut response = json!({"status":"completed"});
                    if let Some(output) = output {
                        response["output"] = json!(output);
                    }
                    frames.push(json!({"type":"response.completed","response":response}));
                    let chunks = responses_chunks(&frames).await;
                    let mut places = std::collections::BTreeMap::new();
                    let mut calls = Vec::new();
                    for chunk in &chunks {
                        match chunk {
                            StreamChunk::ToolOrder { calls } => {
                                places =
                                    calls.iter().map(|call| (call.index, call.place)).collect();
                            }
                            StreamChunk::ToolUseAt { index, call, .. } => {
                                calls.push((*index, call.call_id.as_str(), &call.arguments["n"]));
                            }
                            _ => {}
                        }
                    }
                    calls.sort_by_key(|(index, ..)| *places.get(index).unwrap_or(index));
                    let calls: Vec<_> = calls.into_iter().map(|(_, id, n)| (id, n)).collect();
                    assert_eq!(
                        calls,
                        [("a", &json!(0)), ("b", &json!(1)), ("c", &json!(2))],
                        "{frames:#?} {chunks:?}"
                    );
                    assert!(
                        matches!(chunks.last(), Some(StreamChunk::Done { .. })),
                        "{frames:#?} {chunks:?}"
                    );
                }
            }
        }
        // Another tool's name, or other arguments, are of no call here.
        let mut other = confirmed(&[]);
        other["name"] = json!("read");
        for (said, finished) in [
            (other, false),
            (arguments(!own, "done", "arguments", "{}"), true),
        ] {
            for output in &outputs {
                let mut frames = vec![done(0, &a), opened(), said.clone()];
                if finished {
                    frames.push(about(own, "done", B));
                }
                let mut response = json!({"status":"completed"});
                if let Some(output) = output {
                    response["output"] = json!(output);
                }
                frames.push(json!({"type":"response.completed","response":response}));
                let chunks = responses_chunks(&frames).await;
                assert!(
                    matches!(chunks.last(), Some(StreamChunk::Error { .. })),
                    "{frames:#?} {chunks:?}"
                );
            }
        }
        // Halves that name two calls make neither.
        let mut another = about(!own, "added", "");
        another["item"]["call_id"] = json!("x");
        for response in [
            json!({"status":"completed"}),
            json!({"status":"completed","output":[]}),
        ] {
            let chunks = responses_chunks(&[
                opened(),
                another.clone(),
                fragment(own, r#"{"n":"#),
                fragment(!own, "1}"),
                json!({"type":"response.completed","response":response}),
            ])
            .await;
            assert_eq!(delivered_calls(&chunks), [], "{chunks:?}");
        }
    }
}

/// However many calls a reply has, one that is told of by its id in one event
/// and by its place in the next is given once, with its own arguments,
/// whatever the final output leaves out.
#[tokio::test]
async fn every_call_of_a_long_reply_is_given_however_it_was_told() {
    for count in [11, 20] {
        let arguments = |at: usize| json!({ "n": at }).to_string();
        let listed: Vec<Value> = (0..count)
            .map(|at| json!({"type":"function_call","id":format!("item_{at}"),"call_id":format!("call_{at}"),"name":"write","arguments":arguments(at)}))
            .collect();
        let nameless = |items: &[Value]| -> Vec<Value> {
            let mut items = items.to_vec();
            for item in &mut items {
                item.as_object_mut().unwrap().remove("id");
            }
            items
        };
        let every_other: Vec<Value> = listed.iter().step_by(2).cloned().collect();
        let outputs = [
            None,
            Some(vec![]),
            Some(listed[..1].to_vec()),
            Some(nameless(&listed[..1])),
            Some(listed[count - 1..].to_vec()),
            Some(every_other.clone()),
            Some(nameless(&every_other)),
            Some(listed[1..].to_vec()),
            Some(nameless(&listed[1..])),
            Some(listed.clone()),
            Some(nameless(&listed)),
        ];
        for by_id in [true, false] {
            let named = |id: bool, at: usize, mut event: Value| {
                if !id {
                    event["output_index"] = json!(at);
                } else if event["item"].is_object() {
                    event["item"]["id"] = listed[at]["id"].clone();
                } else {
                    event["item_id"] = listed[at]["id"].clone();
                }
                event
            };
            let opened = |id: bool, at: usize| {
                let mut item = nameless(&listed[at..=at]).remove(0);
                item["arguments"] = json!("");
                named(
                    id,
                    at,
                    json!({"type":"response.output_item.added","item":item}),
                )
            };
            let finished = |at: usize| {
                let mut event = json!({"type":"response.function_call_arguments.done","arguments":arguments(at)});
                event["call_id"] = listed[at]["call_id"].clone();
                vec![opened(by_id, at), named(!by_id, at, event)]
            };
            let in_halves = |at: usize| {
                let whole = arguments(at);
                let (start, rest) = whole.split_at(5);
                let fragment = |id, text: &str| {
                    let event =
                        json!({"type":"response.function_call_arguments.delta","delta":text});
                    named(id, at, event)
                };
                vec![
                    opened(by_id, at),
                    opened(!by_id, at),
                    fragment(by_id, start),
                    fragment(!by_id, rest),
                ]
            };
            let told: [&dyn Fn(usize) -> Vec<Value>; 2] = [&finished, &in_halves];
            for told in told {
                let calls: Vec<Vec<Value>> = (0..count).map(told).collect();
                let in_turn = calls.concat();
                let together = (0..calls[0].len())
                    .flat_map(|step| calls.iter().map(move |call| call[step].clone()))
                    .collect();
                for frames in [in_turn, together] {
                    for output in &outputs {
                        let mut frames = frames.clone();
                        let mut response = json!({"status":"completed"});
                        if let Some(output) = output {
                            response["output"] = json!(output);
                        }
                        frames.push(json!({"type":"response.completed","response":response}));
                        let chunks = responses_chunks(&frames).await;
                        let mut given = delivered_calls(&chunks);
                        given.sort_by_key(|(_, arguments)| arguments["n"].as_u64());
                        let context = || format!("{count} {by_id} {output:?} {:?}", chunks.last());
                        assert_eq!(given.len(), count, "{}", context());
                        for (at, (call_id, arguments)) in given.iter().enumerate() {
                            assert_eq!(*call_id, listed[at]["call_id"], "{}", context());
                            assert_eq!(arguments["n"], at, "{}", context());
                        }
                        assert!(
                            matches!(chunks.last(), Some(StreamChunk::Done { .. })),
                            "{}",
                            context()
                        );
                    }
                }
            }
        }
    }
}

/// Arguments that do not say which of many calls they are of need not, where
/// all of them are the same. Where they differ, only the final output tells,
/// and without it nothing is started on a guess.
#[tokio::test]
async fn arguments_of_many_calls_are_matched_only_where_it_is_plain() {
    const COUNT: usize = 24;
    for same in [true, false] {
        let item = |at: usize, arguments: &str| json!({"type":"function_call","call_id":format!("call_{at}"),"name":"write","arguments":arguments});
        let arguments = |at: usize| json!({ "n": if same { 0 } else { at } }).to_string();
        let listed: Vec<Value> = (0..COUNT).map(|at| item(at, &arguments(at))).collect();
        for by_id in [true, false] {
            let named = |id: bool, at: usize, mut event: Value| {
                if !id {
                    event["output_index"] = json!(at);
                } else if event["item"].is_object() {
                    event["item"]["id"] = json!(format!("item_{at}"));
                } else {
                    event["item_id"] = json!(format!("item_{at}"));
                }
                event
            };
            let opened = (0..COUNT).map(|at| {
                let event = json!({"type":"response.output_item.added","item":item(at, "")});
                named(by_id, at, event)
            });
            let finished = (0..COUNT).map(|at| {
                let event = json!({"type":"response.function_call_arguments.done","arguments":arguments(at)});
                named(!by_id, at, event)
            });
            let frames: Vec<Value> = opened.chain(finished).collect();
            for output in [None, Some(&[][..]), Some(&listed)] {
                let mut response = json!({"status":"completed"});
                if let Some(output) = output {
                    response["output"] = json!(output);
                }
                let end = json!({"type":"response.completed","response":response});
                let chunks = responses_chunks(&[&frames[..], &[end]].concat()).await;
                let mut given = delivered_calls(&chunks);
                given
                    .sort_by_key(|(call_id, _)| call_id["call_".len()..].parse::<usize>().unwrap());
                let plain = same || output.is_some_and(|output| !output.is_empty());
                let asked = (0..if plain { COUNT } else { 0 }).map(|at| {
                    (
                        format!("call_{at}"),
                        json!({ "n": if same { 0 } else { at } }),
                    )
                });
                let given = given.into_iter().map(|(id, said)| (id.to_owned(), said));
                let last = chunks.last();
                assert!(given.eq(asked), "{same} {by_id} {output:?} {last:?}");
                assert_eq!(
                    matches!(last, Some(StreamChunk::Done { .. })),
                    plain,
                    "{same} {by_id} {output:?} {last:?}"
                );
            }
        }
    }
}

/// The final output says of each item which it is, and that settles all of
/// them before any: a call listed without an id is never taken for one that
/// is listed under its own.
#[tokio::test]
async fn a_call_listed_without_an_id_takes_no_other_listed_calls_place() {
    let call = |id: Option<&str>, arguments: &str| {
        let mut item =
            json!({"type":"function_call","call_id":"w","name":"write","arguments":arguments});
        if let Some(id) = id {
            item["id"] = json!(id);
        }
        item
    };
    for index in [Some(0), Some(1), Some(4), None] {
        for streamed_id in [Some("b"), None] {
            for arguments in ["{}", r#"{"n":1}"#] {
                for mut output in [
                    vec![call(None, arguments), call(Some("b"), "{}")],
                    vec![call(Some("d"), arguments), call(Some("b"), "{}")],
                    vec![call(None, arguments), call(None, "{}")],
                ] {
                    // Where the stream gave no id, another's is as good.
                    if streamed_id.is_none() && output[0]["id"] == "d" && arguments == "{}" {
                        continue;
                    }
                    for _ in 0..2 {
                        output.reverse();
                        let mut done = json!({"type":"response.output_item.done","item":call(streamed_id, "{}")});
                        if let Some(index) = index {
                            done["output_index"] = json!(index);
                        }
                        let frames = [
                            done,
                            json!({"type":"response.completed","response":{"status":"completed","output":output}}),
                        ];
                        let chunks = responses_chunks(&frames).await;
                        let calls = delivered_calls(&chunks);
                        let whole: Value = serde_json::from_str(arguments).unwrap();
                        assert_eq!(
                            calls,
                            [("w", json!({})), ("w", whole)],
                            "{frames:#?} {chunks:?}"
                        );
                        assert!(
                            matches!(chunks.last(), Some(StreamChunk::Done { .. })),
                            "{frames:#?} {chunks:?}"
                        );
                    }
                }
            }
        }
    }
}

/// One id cannot be a call's and another kind of item's, wherever in the
/// reply each is said. The call does not run.
#[tokio::test]
async fn an_id_listed_for_two_kinds_of_item_gives_no_call() {
    let call = |id: &str| json!({"type":"function_call","id":id,"call_id":"b","name":"write","arguments":"{}"});
    for kind in ["message", "reasoning", "web_search_call"] {
        for (other, lost) in [("b", true), ("m", false)] {
            let other = json!({"type":kind,"id":other});
            for streamed in [false, true] {
                for mut output in [[other.clone(), call("b")], [call("b"), other.clone()]] {
                    for _ in 0..2 {
                        output.reverse();
                        let mut frames = Vec::new();
                        if streamed {
                            frames.push(
                                json!({"type":"response.output_item.done","output_index":0,"item":other}),
                            );
                        }
                        frames.push(json!({"type":"response.completed","response":{"status":"completed","output":output}}));
                        let chunks = responses_chunks(&frames).await;
                        assert_eq!(
                            delivered_calls(&chunks).len(),
                            usize::from(!lost),
                            "{frames:#?} {chunks:?}"
                        );
                        assert_eq!(
                            matches!(chunks.last(), Some(StreamChunk::Error { .. })),
                            lost,
                            "{frames:#?} {chunks:?}"
                        );
                    }
                }
            }
        }
    }
}

/// The output a reply ends with can add calls the stream never had. One that
/// stands in for a call the stream did have is that call under another id,
/// and fails the reply. Calls that share a name, arguments and even a call_id
/// are still separate items where the output lists each.
#[tokio::test]
async fn the_final_output_adds_no_call_in_place_of_another() {
    let call = |id: &str, call_id: &str| {
        let mut item =
            json!({"type":"function_call","call_id":call_id,"name":"write","arguments":"{}"});
        if !id.is_empty() {
            item["id"] = json!(id);
        }
        item
    };
    let message = json!({"type":"message","id":"said","content":[]});
    // Where the one streamed call was, its item, the final output, and how
    // often a call is given in all, if the reply ends well.
    for (index, streamed, output, given) in [
        (0, call("b", "b"), vec![call("b", "b")], Some(1)),
        (0, call("", "b"), vec![call("b", "b")], Some(1)),
        (0, call("b", "b"), vec![call("", "b")], Some(1)),
        (0, call("b", "b"), vec![], Some(1)),
        // Items the stream numbered and the output leaves out.
        (
            4,
            call("b", "b"),
            vec![message.clone(), call("b", "b")],
            Some(1),
        ),
        (
            0,
            call("b", "b"),
            vec![call("b", "b"), call("d", "d")],
            Some(2),
        ),
        (
            0,
            call("b", "b"),
            vec![call("b", "b"), call("d", "b")],
            Some(2),
        ),
        (
            0,
            call("b", "b"),
            vec![call("d", "b"), call("b", "b")],
            Some(2),
        ),
        (0, call("b", "b"), vec![call("d", "b")], None),
        (0, call("b", "b"), vec![call("d", "d")], None),
        (
            0,
            call("b", "b"),
            vec![message.clone(), call("d", "b")],
            None,
        ),
        (
            4,
            call("b", "b"),
            vec![message.clone(), call("d", "b")],
            None,
        ),
    ] {
        let frames = [
            json!({"type":"response.output_item.done","output_index":index,"item":streamed}),
            json!({"type":"response.completed","response":{"status":"completed","output":output}}),
        ];
        let (config, endpoint) = server("text/event-stream", events(&frames, true));
        let chunks: Vec<_> = ResponsesProvider::from_config(config)
            .stream(request())
            .collect()
            .await;
        endpoint.join().unwrap();
        assert_eq!(
            delivered_calls(&chunks).len(),
            given.unwrap_or(1),
            "{frames:?} {chunks:?}"
        );
        assert_eq!(
            matches!(chunks.last(), Some(StreamChunk::Done { .. })),
            given.is_some(),
            "{frames:?} {chunks:?}"
        );
    }
}

/// A server may say that a call's arguments are finished without repeating
/// them, whether or not it has said by then which item it means. The call is
/// whole in its pieces or its item, and nothing waiting is lost.
#[tokio::test]
async fn a_finishing_event_without_the_arguments_takes_nothing_from_the_reply() {
    let whole = r#"{"page":1}"#;
    let item = |index: u32, id: &str, arguments: &str| json!({"type":"function_call","id":format!("item_{index}"),"call_id":id,"name":"write","arguments":arguments});
    for blank in ["", " "] {
        for bound in [true, false] {
            // What came of the arguments before the event, and after it.
            for (before, after) in [
                ("", ""),
                ("", whole),
                (r#"{"page":"#, ""),
                (r#"{"page":"#, "1}"),
                (whole, ""),
            ] {
                for item_done in [true, false] {
                    let about = |mut event: Value| {
                        event["item_id"] = json!("item_1");
                        if bound {
                            event["output_index"] = json!(1);
                        }
                        event
                    };
                    let delta = |arguments: &str| {
                        about(
                            json!({"type":"response.function_call_arguments.delta","delta":arguments}),
                        )
                    };
                    let mut opened = item(1, "b", "");
                    if !bound {
                        opened.as_object_mut().unwrap().remove("id");
                    }
                    let mut frames = vec![
                        json!({"type":"response.output_item.done","output_index":0,"item":item(0, "a", "{}")}),
                        json!({"type":"response.output_item.added","output_index":1,"item":opened}),
                    ];
                    frames.extend((!before.is_empty()).then(|| delta(before)));
                    frames.push(about(
                        json!({"type":"response.function_call_arguments.done","arguments":blank}),
                    ));
                    frames.extend((!after.is_empty()).then(|| delta(after)));
                    frames.push(json!({"type":"response.output_text.delta","output_index":2,"delta":"More."}));
                    if item_done {
                        frames.push(json!({"type":"response.output_item.done","output_index":1,"item":item(1, "b", whole)}));
                    }
                    frames.push(json!({"type":"response.completed","response":{"status":"completed","output":[
                        item(0, "a", "{}"), item(1, "b", whole),
                    ]}}));
                    let (config, endpoint) = server("text/event-stream", events(&frames, true));
                    let chunks: Vec<_> = ResponsesProvider::from_config(config)
                        .stream(request())
                        .collect()
                        .await;
                    endpoint.join().unwrap();
                    assert_eq!(
                        delivered_calls(&chunks),
                        [("a", json!({})), ("b", json!({"page": 1}))],
                        "{frames:?} {chunks:?}"
                    );
                    assert!(
                        matches!(
                            chunks.last(),
                            Some(StreamChunk::Done {
                                finish_reason: Some(FinishReason::ToolUse)
                            })
                        ),
                        "{frames:?} {chunks:?}"
                    );
                    let text = chunks
                        .iter()
                        .position(|chunk| matches!(chunk, StreamChunk::Delta { .. }))
                        .unwrap();
                    assert!(
                        !chunks[..text].contains(&StreamChunk::ToolCallsClosed),
                        "{frames:?} {chunks:?}"
                    );
                }
            }
        }
    }
}

/// Arguments cut off by the output limit are not the provider's mistake,
/// even where the cut leaves text that could never have been finished.
#[tokio::test]
async fn the_output_limit_stays_the_reason_when_it_leaves_unreadable_arguments() {
    async fn check<P: LlmProvider>(build: fn(ProviderConfig) -> P, frames: &[Value], named: bool) {
        let (config, endpoint) = server("text/event-stream", events(frames, named));
        let chunks: Vec<_> = build(config).stream(request()).collect().await;
        endpoint.join().unwrap();
        assert!(
            matches!(
                chunks.last(),
                Some(StreamChunk::Done {
                    finish_reason: Some(FinishReason::Length)
                })
            ),
            "{chunks:?}"
        );
        assert!(delivered_calls(&chunks).is_empty(), "{chunks:?}");
    }
    for arguments in [r#"{"page":]"#, r#"{"page":"#] {
        check(
            AnthropicProvider::from_config,
            &[
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"a","name":"write","input":{}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":arguments}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"}}),
                json!({"type":"message_stop"}),
            ],
            true,
        )
        .await;
        check(
            OpenAiProvider::from_config,
            &[
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"write","arguments":arguments}}]}}]}),
                json!({"choices":[{"delta":{},"finish_reason":"length"}]}),
            ],
            false,
        )
        .await;
        check(
            ResponsesProvider::from_config,
            &[
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"a","name":"write"}}),
                json!({"type":"response.function_call_arguments.done","output_index":0,"arguments":arguments}),
                json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}),
            ],
            true,
        )
        .await;
    }
}

#[tokio::test]
async fn gemini_closes_waiting_calls_before_trailing_usage_and_withholds_the_cut_off_call() {
    async fn check(cutoff: Value, expected: impl Into<Option<FinishReason>>) {
        let frames = events(
            &[
                json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"page":1}}},{"functionCall":{"name":"write","args":{"page":2}}}]}}]}),
                cutoff,
                json!({"usageMetadata":{"promptTokenCount":15,"candidatesTokenCount":7}}),
            ],
            false,
        );
        let (config, endpoint) = server("text/event-stream", frames);
        let chunks: Vec<_> = GoogleProvider::from_config(config)
            .stream(request())
            .collect()
            .await;
        endpoint.join().unwrap();
        assert_closed_before_usage(&chunks, expected);
    }
    for (reason, expected) in [
        ("MAX_TOKENS", FinishReason::Length),
        ("CONTINUATION", FinishReason::Length),
        ("ESCALATION", FinishReason::ContentFilter),
        ("LANGUAGE", FinishReason::ContentFilter),
        ("PUP_LIMITED_DISABLED", FinishReason::Refusal),
        ("SAFETY", FinishReason::ContentFilter),
        ("RECITATION", FinishReason::ContentFilter),
        ("BLOCKLIST", FinishReason::ContentFilter),
        ("PROHIBITED_CONTENT", FinishReason::ContentFilter),
        ("SPII", FinishReason::ContentFilter),
        ("IMAGE_SAFETY", FinishReason::ContentFilter),
        ("IMAGE_PROHIBITED_CONTENT", FinishReason::ContentFilter),
        ("IMAGE_RECITATION", FinishReason::ContentFilter),
    ] {
        check(json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"write","args":{"page":3}}}]},"finishReason":reason}]}),expected).await;
    }
    for reason in [
        "MALFORMED_FUNCTION_CALL",
        "MALFORMED_RESPONSE",
        "TOO_MANY_TOOL_CALLS",
        "UNEXPECTED_TOOL_CALL",
        "MISSING_THOUGHT_SIGNATURE",
        "IMAGE_OTHER",
        "NO_IMAGE",
    ] {
        check(json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"write","args":{"page":3}}}]},"finishReason":reason}]}),None).await;
    }
    check(
        json!({"promptFeedback":{"blockReason":"SAFETY"}}),
        FinishReason::ContentFilter,
    )
    .await;
    check(json!({"candidates":[{"safetyRatings":[{"category":"HARM_CATEGORY_DANGEROUS_CONTENT","blocked":true}]}]}), FinishReason::ContentFilter).await;
}

#[tokio::test]
async fn a_refused_whole_reply_withholds_calls_even_when_they_precede_the_refusal() {
    async fn check<P: LlmProvider>(build: fn(ProviderConfig) -> P, reply: Value) -> usize {
        let (config, endpoint) = server("application/json", reply.to_string());
        let result = build(config)
            .complete_with_tools(swage_core::ToolCompletionRequest {
                messages: request().messages,
                model: None,
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .await
            .unwrap();
        endpoint.join().unwrap();
        assert_eq!(result.finish_reason, FinishReason::Refusal);
        assert_eq!(result.content, "No.");
        result.tool_calls.len()
    }
    let anthropic = check(AnthropicProvider::from_config, json!({
        "content":[{"type":"tool_use","id":"a","name":"write","input":{}},{"type":"text","text":"No."}],
        "stop_reason":"refusal"
    })).await;
    let responses = check(ResponsesProvider::from_config, json!({
        "status":"completed","output":[{"type":"function_call","call_id":"a","name":"write","arguments":"{}"},
        {"type":"message","content":[{"type":"refusal","refusal":"No."}]}]
    })).await;
    let chat = check(OpenAiProvider::from_config, json!({"choices":[{"message":{"role":"assistant","refusal":"No.",
        "tool_calls":[{"type":"function","id":"a","function":{"name":"write","arguments":"{}"}}]},"finish_reason":"stop"}]})).await;
    assert_eq!((anthropic, responses, chat), (0, 0, 0));
}

#[tokio::test]
async fn a_chat_frame_that_fails_validation_releases_none_of_its_calls() {
    let body = events(
        &[json!({"choices":[{"delta":{"tool_calls":[
        {"index":0,"id":"a","function":{"name":"write","arguments":"{}"}},
        {"index":1,"id":"b","function":{"name":"read","arguments":"{"}}
    ]},"finish_reason":"tool_calls"}]})],
        false,
    );
    let (config, endpoint) = server("text/event-stream", body);
    let chunks: Vec<_> = OpenAiProvider::from_config(config)
        .stream(request())
        .collect()
        .await;
    endpoint.join().unwrap();
    assert!(
        matches!(chunks.last(), Some(StreamChunk::Error { .. })),
        "{chunks:?}"
    );
    assert!(delivered_calls(&chunks).is_empty(), "{chunks:?}");
}

#[tokio::test]
async fn a_failed_generation_cannot_supply_a_whole_tool_call() {
    async fn check<P: LlmProvider>(build: fn(ProviderConfig) -> P, body: Value) {
        let (config, endpoint) = server("application/json", body.to_string());
        let reply = build(config)
            .complete_with_tools(swage_core::ToolCompletionRequest {
                messages: request().messages,
                model: None,
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .await;
        endpoint.join().unwrap();
        assert!(reply.is_err(), "{body} produced {reply:?}");
    }
    check(
        AnthropicProvider::from_config,
        json!({"stop_reason":"schema_enforcement_failed",
        "content":[{"type":"tool_use","id":"a","name":"write","input":{"page":3}}]}),
    )
    .await;
    check(GoogleProvider::from_config, json!({"candidates":[{"content":{"parts":[
        {"functionCall":{"name":"write","args":{"page":3}}}]},"finishReason":"MALFORMED_RESPONSE"}]})).await;
    for mut reply in [
        json!({"status":"incomplete"}),
        json!({"status":"incomplete","incomplete_details":{"reason":"unrecognised"}}),
        json!({"status":"cancelled"}),
        json!({"status":"in_progress"}),
        json!({"status":"queued"}),
        json!({"status":"completed","output":[{"type":"message","status":"incomplete"}]}),
    ] {
        let call = json!({"type":"function_call","call_id":"a","name":"write","arguments":"{}"});
        if let Some(items) = reply["output"].as_array_mut() {
            items.insert(0, call);
        } else {
            reply["output"] = json!([call]);
        }
        check(ResponsesProvider::from_config, reply).await;
    }
}

/// The last word on why generation stopped can arrive after the first
/// incomplete item. Only the two calls sent before that item can escape.
#[tokio::test]
async fn responses_closes_waiting_calls_at_an_incomplete_item() {
    for kind in ["response.output_item.done", "response.output_item.added"] {
        for item in [
            json!({"type":"function_call","status":"incomplete","call_id":"cut","name":"write","arguments":"{"}),
            json!({"type":"message","status":"incomplete","content":[]}),
        ] {
            let frames = events(
                &[
                    json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"a","name":"read","arguments":"{}"}}),
                    json!({"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","call_id":"b","name":"write","arguments":"{}"}}),
                    json!({"type":kind,"output_index":2,"item":item}),
                    json!({"type":"response.output_text.delta","delta":"trailing text"}),
                    json!({"type":"response.output_item.added","output_index":3,"item":{"type":"function_call","call_id":"late","name":"write","arguments":""}}),
                    json!({"type":"response.function_call_arguments.done","output_index":3,"arguments":"{}"}),
                    json!({"type":"response.output_item.done","output_index":3,"item":{"type":"function_call","call_id":"late","name":"write","arguments":"{}"}}),
                    json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":9,"output_tokens":7}}}),
                ],
                true,
            );
            let (config, endpoint) = server("text/event-stream", frames);
            let chunks: Vec<_> = ResponsesProvider::from_config(config)
                .stream(request())
                .collect()
                .await;
            endpoint.join().unwrap();
            let text = chunks
                .iter()
                .position(|part| matches!(part, StreamChunk::Delta { .. }))
                .unwrap();
            assert!(
                chunks[..text].contains(&StreamChunk::ToolCallsClosed),
                "{kind} {item} {chunks:?}"
            );
            assert_closed_before_usage(&chunks, FinishReason::Length);
        }
    }
}

#[tokio::test]
async fn responses_never_treats_an_unexplained_cutoff_as_a_successful_tool_round() {
    for mut terminal in [
        json!({"type":"response.incomplete","response":{"status":"incomplete"}}),
        json!({"type":"response.incomplete","response":{}}),
        json!({"type":"response.completed","response":{"status":"incomplete"}}),
        json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"unrecognised"}}}),
        json!({"type":"response.completed","response":{"status":"completed","output":[
            {"type":"function_call","call_id":"a","name":"read","arguments":"{}"},
            {"type":"function_call","call_id":"b","name":"write","arguments":"{}"},
            {"type":"function_call","call_id":"late","name":"write","arguments":"{}"},
            {"type":"message","status":"incomplete"}]}}),
        json!({"type":"response.completed","response":{"status":"cancelled"}}),
        json!({"type":"response.completed","response":{"status":"in_progress"}}),
        json!({"type":"response.completed","response":{"status":"queued"}}),
    ] {
        terminal["response"]["usage"] = json!({"input_tokens":9,"output_tokens":7});
        let frames = events(
            &[
                json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"a","name":"read","arguments":"{}"}}),
                json!({"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","call_id":"b","name":"write","arguments":"{}"}}),
                terminal,
            ],
            true,
        );
        let (config, endpoint) = server("text/event-stream", frames);
        let chunks: Vec<_> = ResponsesProvider::from_config(config)
            .stream(request())
            .collect()
            .await;
        endpoint.join().unwrap();
        assert_closed_before_usage(&chunks, None);
    }
}

#[tokio::test]
async fn a_whole_responses_reply_keeps_the_cutoff_reason_and_only_complete_calls() {
    for (reason, expected) in [
        ("content_filter", FinishReason::ContentFilter),
        ("max_output_tokens", FinishReason::Length),
    ] {
        let body = json!({"status":"incomplete","incomplete_details":{"reason":reason},"output":[
            {"type":"function_call","call_id":"read","name":"read","status":"completed","arguments":"{}"},
            {"type":"function_call","call_id":"cut","name":"write","status":"incomplete","arguments":"{"}
        ]});
        let (config, endpoint) = server("application/json", body.to_string());
        let reply = ResponsesProvider::from_config(config)
            .complete_with_tools(swage_core::ToolCompletionRequest {
                messages: request().messages,
                model: None,
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .await
            .unwrap();
        endpoint.join().unwrap();
        assert_eq!(reply.finish_reason, expected);
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].call_id, "read");
    }
}
