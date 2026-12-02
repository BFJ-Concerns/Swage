//! IPC-backed completion provider for sandboxed agents.
//!
//! Sends LLM completion requests over IPC to the host process, which executes
//! them through the real provider chain. Credentials never enter the agent
//! process. The interface uses swage-core request/response types, making it
//! interchangeable with in-process providers at the type level.

use swage_core::{
    CompletionRequest, CompletionResponse, SandboxError, ToolCompletionRequest,
    ToolCompletionResponse,
};
use tokio::sync::Mutex;

use crate::completion::{completion_response, tool_completion_response};
use crate::ipc::agent::AgentConnection;

// ---------------------------------------------------------------------------
// IpcCompletionProvider
// ---------------------------------------------------------------------------

/// Agent-side completion provider that proxies LLM requests through the host.
///
/// Wraps an `AgentConnection` in a `Mutex` so `complete` and `complete_with_tools`
/// can take `&self`, making the provider composable without passing mutable
/// references through every call site.
///
/// The host executes requests through the full provider chain (retry, circuit
/// breaker, failover). Credentials never cross the sandbox boundary.
pub struct IpcCompletionProvider {
    connection: Mutex<AgentConnection>,
}

impl IpcCompletionProvider {
    /// Wrap an `AgentConnection` in a completion provider.
    pub fn new(connection: AgentConnection) -> Self {
        Self {
            connection: Mutex::new(connection),
        }
    }

    /// Request an LLM completion through the host. Every request field
    /// crosses; the reply names the model that served it when the host
    /// knows, and leaves usage the provider did not report unreported.
    pub async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, SandboxError> {
        let response = self
            .connection
            .lock()
            .await
            .send_llm_request(request)
            .await?;
        Ok(completion_response(response))
    }

    /// Request an LLM completion with tool definitions through the host.
    ///
    /// Works as `complete` does, and collects the model's tool calls into
    /// `ToolCompletionResponse::tool_calls`; empty when it answered with
    /// text only.
    pub async fn complete_with_tools(
        &self,
        request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, SandboxError> {
        let request = CompletionRequest {
            messages: request.messages,
            model: request.model,
            effort: None,
            max_tokens: request.max_tokens,
            temperature: request.temperature,
            stop_sequences: request.stop_sequences,
            metadata: request.metadata,
            tool_definitions: request.tool_definitions,
        };
        let response = self
            .connection
            .lock()
            .await
            .send_llm_request(request)
            .await?;
        Ok(tool_completion_response(response))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use serde_json::json;
    use swage_core::tool::ToolCall;
    use swage_core::{ChatMessage, CompletionRequest, FinishReason, Role, ToolCompletionRequest};
    use tokio::net::UnixStream;

    use super::IpcCompletionProvider;
    use crate::ipc::agent::AgentConnection;
    use crate::ipc::message::{IpcMessage, LlmRequest, LlmResponse};
    use crate::ipc::transport::IpcTransport;

    /// The host's reply under `request_id`, as the handler writes it.
    fn reply(
        request_id: String,
        content: &str,
        usage: Option<(u32, u32)>,
        finish_reason: FinishReason,
        tool_calls: Vec<ToolCall>,
    ) -> IpcMessage {
        IpcMessage::LlmResponse(LlmResponse {
            request_id,
            model: None,
            content: content.into(),
            tool_calls,
            finish_reason,
            provider_stop_reason: None,
            usage: usage.map(|(input_tokens, output_tokens)| swage_core::TokenUsage {
                input_tokens,
                output_tokens,
            }),
            cost: None,
        })
    }

    fn make_pair() -> (AgentConnection, IpcTransport) {
        let (agent_stream, host_stream) = UnixStream::pair().unwrap();
        (
            AgentConnection::new(IpcTransport::new(agent_stream)),
            IpcTransport::new(host_stream),
        )
    }

    // -- complete -------------------------------------------------------------

    #[tokio::test]
    async fn complete_sends_request_and_returns_response() {
        let (agent_conn, mut host_transport) = make_pair();
        let provider = IpcCompletionProvider::new(agent_conn);

        let host_handle = tokio::spawn(async move {
            let msg = host_transport.receive().await.unwrap();
            match msg {
                IpcMessage::LlmRequest(LlmRequest { request_id, .. }) => {
                    host_transport
                        .send(&reply(
                            request_id,
                            "Hello, world!",
                            Some((8, 3)),
                            FinishReason::Stop,
                            vec![],
                        ))
                        .await
                        .unwrap();
                }
                other => panic!("expected LlmRequest, got {other:?}"),
            }
        });

        let response = provider
            .complete(CompletionRequest {
                effort: None,
                messages: vec![ChatMessage::new(Role::User, "Hi")],
                model: None,
                max_tokens: Some(50),
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .await
            .unwrap();

        host_handle.await.unwrap();

        assert_eq!(response.content, "Hello, world!");
        assert_eq!(response.input_tokens, 8);
        assert_eq!(response.output_tokens, 3);
        assert_eq!(response.finish_reason, FinishReason::Stop);
    }

    /// The host sends no counts when its provider reported none; both
    /// completion forms keep that apart from a measured zero.
    #[tokio::test]
    async fn absent_host_usage_reads_as_unreported() {
        for tools in [false, true] {
            let (agent_conn, mut host_transport) = make_pair();
            let provider = IpcCompletionProvider::new(agent_conn);

            let host_handle = tokio::spawn(async move {
                let IpcMessage::LlmRequest(LlmRequest { request_id, .. }) =
                    host_transport.receive().await.unwrap()
                else {
                    panic!("expected LlmRequest");
                };
                host_transport
                    .send(&reply(
                        request_id,
                        "answer",
                        None,
                        FinishReason::Stop,
                        vec![],
                    ))
                    .await
                    .unwrap();
            });

            let messages = vec![ChatMessage::new(Role::User, "Hi")];
            let usage_reported = if tools {
                provider
                    .complete_with_tools(ToolCompletionRequest {
                        messages,
                        model: None,
                        max_tokens: None,
                        temperature: None,
                        stop_sequences: None,
                        metadata: None,
                        tool_definitions: vec![],
                    })
                    .await
                    .unwrap()
                    .usage_reported
            } else {
                provider
                    .complete(CompletionRequest {
                        effort: None,
                        messages,
                        model: None,
                        max_tokens: None,
                        temperature: None,
                        stop_sequences: None,
                        metadata: None,
                        tool_definitions: vec![],
                    })
                    .await
                    .unwrap()
                    .usage_reported
            };
            host_handle.await.unwrap();

            assert!(!usage_reported, "tools={tools}");
        }
    }

    #[tokio::test]
    async fn complete_maps_request_fields_to_ipc_message() {
        let (agent_conn, mut host_transport) = make_pair();
        let provider = IpcCompletionProvider::new(agent_conn);

        let agent_handle = tokio::spawn(async move {
            provider
                .complete(CompletionRequest {
                    effort: None,
                    messages: vec![ChatMessage::new(Role::User, "test")],
                    model: Some("claude-3-opus".into()),
                    max_tokens: Some(512),
                    temperature: Some(0.5),
                    stop_sequences: None,
                    metadata: None,
                    tool_definitions: vec![],
                })
                .await
        });

        let received = host_transport.receive().await.unwrap();
        match received {
            IpcMessage::LlmRequest(LlmRequest {
                request_id,
                model,
                max_tokens,
                temperature,
                messages,
                ..
            }) => {
                assert!(!request_id.is_empty());
                assert_eq!(model, Some("claude-3-opus".into()));
                assert_eq!(max_tokens, Some(512));
                assert_eq!(temperature, Some(0.5));
                assert_eq!(messages.len(), 1);

                host_transport
                    .send(&reply(
                        request_id,
                        "done",
                        Some((1, 1)),
                        FinishReason::Stop,
                        vec![],
                    ))
                    .await
                    .unwrap();
            }
            other => panic!("expected LlmRequest, got {other:?}"),
        }

        agent_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn complete_no_credentials_in_ipc_message() {
        // Regression guard: API keys must never appear in IPC messages.
        let (agent_conn, mut host_transport) = make_pair();
        let provider = IpcCompletionProvider::new(agent_conn);

        let agent_handle = tokio::spawn(async move {
            provider
                .complete(CompletionRequest {
                    effort: None,
                    messages: vec![ChatMessage::new(Role::User, "hi")],
                    model: None,
                    max_tokens: None,
                    temperature: None,
                    stop_sequences: None,
                    metadata: None,
                    tool_definitions: vec![],
                })
                .await
        });

        let msg = host_transport.receive().await.unwrap();
        let serialised = serde_json::to_string(&msg).unwrap();

        // Common API key prefixes must not appear in the wire message.
        assert!(
            !serialised.contains("sk-"),
            "OpenAI key prefix found in IPC message"
        );
        assert!(
            !serialised.contains("sk-ant"),
            "Anthropic key prefix found in IPC message"
        );
        assert!(
            !serialised.contains("api_key"),
            "'api_key' field found in IPC message"
        );

        match msg {
            IpcMessage::LlmRequest(LlmRequest { request_id, .. }) => {
                host_transport
                    .send(&reply(
                        request_id,
                        "clean",
                        Some((1, 1)),
                        FinishReason::Stop,
                        vec![],
                    ))
                    .await
                    .unwrap();
            }
            other => panic!("expected LlmRequest, got {other:?}"),
        }

        agent_handle.await.unwrap().unwrap();
    }

    // -- round trip through the host's handler -------------------------------

    /// A completion asked for inside the sandbox reaches the host's provider
    /// with every request field and comes back naming the model that served
    /// it, with its usage, stop reason and cost — through the host
    /// connection and handler the sandboxes use.
    #[tokio::test]
    async fn a_completion_round_trips_through_the_host_handler() {
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        use swage_core::CompletionResponse;

        use crate::config::SandboxConfig;
        use crate::ipc::host::HostConnection;
        use crate::llm_handler::HostLlmHandler;

        let (agent_stream, host_stream) = UnixStream::pair().unwrap();
        let provider =
            IpcCompletionProvider::new(AgentConnection::new(IpcTransport::new(agent_stream)));
        let config = SandboxConfig::builder()
            .working_directory(std::env::temp_dir())
            .llm_request_timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let mut host = HostConnection::new(IpcTransport::new(host_stream), &config);
        let received = Arc::new(Mutex::new(None::<CompletionRequest>));
        let seen = Arc::clone(&received);
        let handler = HostLlmHandler::new(move |request: CompletionRequest| {
            *seen.lock().unwrap() = Some(request);
            async {
                Ok::<_, swage_core::SandboxError>(CompletionResponse {
                    content: "filtered".into(),
                    input_tokens: 9,
                    output_tokens: 0,
                    usage_reported: true,
                    finish_reason: FinishReason::ContentFilter,
                    provider_stop_reason: Some("SAFETY".into()),
                    cost: Some(0.001),
                    model: Some("second-candidate".into()),
                })
            }
        });
        let host_side = tokio::spawn(async move {
            let request = host.receive_llm_request().await.unwrap();
            let response = handler.handle_request(request).await.unwrap();
            host.send_llm_response(response).await.unwrap();
        });

        let response = provider
            .complete(CompletionRequest {
                effort: None,
                messages: vec![ChatMessage::new(Role::User, "Hi")],
                model: Some("first-candidate".into()),
                max_tokens: Some(64),
                temperature: Some(0.2),
                stop_sequences: Some(vec!["END".into()]),
                metadata: Some(json!({"user": "u-1"})),
                tool_definitions: vec![json!({"name": "read_file"})],
            })
            .await
            .unwrap();
        host_side.await.unwrap();

        let sent = received.lock().unwrap().take().unwrap();
        assert_eq!(sent.messages.len(), 1);
        assert_eq!(sent.model.as_deref(), Some("first-candidate"));
        assert_eq!(sent.max_tokens, Some(64));
        assert_eq!(sent.temperature, Some(0.2));
        assert_eq!(sent.stop_sequences, Some(vec!["END".to_owned()]));
        assert_eq!(sent.metadata, Some(json!({"user": "u-1"})));
        assert_eq!(sent.tool_definitions, vec![json!({"name": "read_file"})]);

        assert_eq!(response.model.as_deref(), Some("second-candidate"));
        assert!(response.usage_reported);
        assert_eq!((response.input_tokens, response.output_tokens), (9, 0));
        assert_eq!(response.finish_reason, FinishReason::ContentFilter);
        assert_eq!(response.provider_stop_reason.as_deref(), Some("SAFETY"));
        assert_eq!(response.cost, Some(0.001));
    }

    // -- complete_with_tools --------------------------------------------------

    #[tokio::test]
    async fn complete_with_tools_sends_tool_definitions() {
        let (agent_conn, mut host_transport) = make_pair();
        let provider = IpcCompletionProvider::new(agent_conn);

        let tool_def = json!({
            "type": "object",
            "name": "bash",
            "description": "Run a shell command",
            "input_schema": {
                "type": "object",
                "properties": { "command": { "type": "string" } }
            }
        });

        let agent_handle = tokio::spawn(async move {
            provider
                .complete_with_tools(ToolCompletionRequest {
                    messages: vec![ChatMessage::new(Role::User, "list files")],
                    model: None,
                    max_tokens: None,
                    temperature: None,
                    stop_sequences: None,
                    metadata: None,
                    tool_definitions: vec![tool_def],
                })
                .await
        });

        let received = host_transport.receive().await.unwrap();
        match received {
            IpcMessage::LlmRequest(LlmRequest {
                request_id,
                tool_definitions,
                ..
            }) => {
                // Tool definitions must be forwarded to the host.
                assert_eq!(tool_definitions.len(), 1);

                host_transport
                    .send(&reply(
                        request_id,
                        "",
                        Some((5, 2)),
                        FinishReason::ToolUse,
                        vec![ToolCall {
                            call_id: "call_1".into(),
                            name: "bash".into(),
                            arguments: json!({"command": "ls"}),
                        }],
                    ))
                    .await
                    .unwrap();
            }
            other => panic!("expected LlmRequest, got {other:?}"),
        }

        let response = agent_handle.await.unwrap().unwrap();
        assert_eq!(response.finish_reason, FinishReason::ToolUse);
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].name, "bash");
        assert_eq!(response.input_tokens, 5);
        assert_eq!(response.output_tokens, 2);
    }

    #[tokio::test]
    async fn complete_with_tools_empty_tool_calls_when_stop() {
        // When the model stops without calling a tool, tool_calls should be empty.
        let (agent_conn, mut host_transport) = make_pair();
        let provider = IpcCompletionProvider::new(agent_conn);

        let agent_handle = tokio::spawn(async move {
            provider
                .complete_with_tools(ToolCompletionRequest {
                    messages: vec![ChatMessage::new(Role::User, "just say hi")],
                    model: None,
                    max_tokens: None,
                    temperature: None,
                    stop_sequences: None,
                    metadata: None,
                    tool_definitions: vec![],
                })
                .await
        });

        let received = host_transport.receive().await.unwrap();
        match received {
            IpcMessage::LlmRequest(LlmRequest { request_id, .. }) => {
                host_transport
                    .send(&reply(
                        request_id,
                        "Hi!",
                        Some((2, 2)),
                        FinishReason::Stop,
                        vec![],
                    ))
                    .await
                    .unwrap();
            }
            other => panic!("expected LlmRequest, got {other:?}"),
        }

        let response = agent_handle.await.unwrap().unwrap();
        assert_eq!(response.content, "Hi!");
        assert!(
            response.tool_calls.is_empty(),
            "tool_calls should be empty when model didn't call tools"
        );
    }
}
