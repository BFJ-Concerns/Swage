//! Agent-side IPC connection.
//!
//! Runs inside the sandboxed child process. Receives tool call requests from
//! the host, sends results back, and proxies LLM completion requests through
//! the host.

use serde_json::Value;
use swage_core::{CompletionRequest, SandboxError};
use uuid::Uuid;

use crate::completion::request_payload;
use crate::ipc::message::{ErrorCategory, IpcMessage, LlmResponse};
use crate::ipc::transport::IpcTransport;

// ---------------------------------------------------------------------------
// AgentConnection
// ---------------------------------------------------------------------------

/// Agent-side half of the host-agent IPC channel.
///
/// Wraps an `IpcTransport` and provides typed send/receive methods suited to
/// the agent's role: sending lifecycle signals and tool results toward the host,
/// and making LLM completion requests that the host proxies to the real provider.
pub struct AgentConnection {
    transport: IpcTransport,
}

impl AgentConnection {
    /// Wrap a transport in an `AgentConnection`.
    pub fn new(transport: IpcTransport) -> Self {
        Self { transport }
    }

    /// Send the `Ready` lifecycle signal.
    ///
    /// Called once after the agent process has initialised its tool registry
    /// and is ready to receive tool call requests from the host.
    pub async fn send_ready(&mut self) -> Result<(), SandboxError> {
        self.transport.send(&IpcMessage::Ready).await
    }

    /// Receive the next message from the host.
    ///
    /// The caller is responsible for dispatching on the variant. In normal
    /// operation the host sends `ToolCallRequest` or `Shutdown` signals;
    /// any other variant should be treated as a protocol error.
    pub async fn receive_message(&mut self) -> Result<IpcMessage, SandboxError> {
        self.transport.receive().await
    }

    /// Send the result of a tool invocation back to the host.
    ///
    /// `request_id` must match the `request_id` from the originating
    /// `ToolCallRequest` so the host can correlate the response.
    pub async fn send_tool_result(
        &mut self,
        request_id: String,
        output: Value,
        duration_ms: u64,
        error: Option<String>,
    ) -> Result<(), SandboxError> {
        self.transport
            .send(&IpcMessage::ToolCallResult {
                request_id,
                output,
                duration_ms,
                error,
            })
            .await
    }

    /// Proxy an LLM completion request through the host.
    ///
    /// Generates a `request_id`, sends an `IpcMessage::LlmRequest`, then blocks
    /// until the host returns a matching `IpcMessage::LlmResponse`. If the host
    /// returns an `ErrorMessage` for the same request, that error is surfaced as
    /// a `SandboxError::IpcError`.
    ///
    /// Credentials (API keys) never cross the sandbox boundary — the host
    /// executes the actual provider call.
    pub async fn send_llm_request(
        &mut self,
        request: CompletionRequest,
    ) -> Result<LlmResponse, SandboxError> {
        let request_id = Uuid::new_v4().to_string();
        self.transport
            .send(&IpcMessage::LlmRequest(request_payload(
                request_id.clone(),
                request,
            )?))
            .await?;

        // The IPC channel is sequential (one outstanding LLM request at a
        // time), but the request_id is still checked to catch protocol
        // violations.
        match self.transport.receive().await? {
            IpcMessage::LlmResponse(response) if response.request_id == request_id => Ok(response),
            IpcMessage::ErrorMessage {
                request_id: Some(err_req_id),
                description,
                ..
            } if err_req_id == request_id => Err(SandboxError::IpcError {
                message: description,
            }),
            IpcMessage::LlmResponse(response) => Err(SandboxError::IpcError {
                message: format!(
                    "received LlmResponse for unexpected request_id '{}', expected '{request_id}'",
                    response.request_id
                ),
            }),
            other => Err(SandboxError::IpcError {
                message: format!("unexpected message while awaiting LlmResponse: {other:?}"),
            }),
        }
    }

    /// Acknowledge a `Shutdown` signal from the host.
    ///
    /// Must be sent before the agent process exits so the host knows the
    /// child has cleaned up and is safe to terminate.
    pub async fn send_shutdown_ack(&mut self) -> Result<(), SandboxError> {
        self.transport.send(&IpcMessage::ShutdownAck).await
    }

    /// Send an error notification to the host.
    ///
    /// Use when a tool execution or protocol error occurs that the host needs
    /// to know about. `request_id` should match the originating request when
    /// one is in flight; pass `None` for connection-level errors.
    pub async fn send_error(
        &mut self,
        request_id: Option<String>,
        category: ErrorCategory,
        description: String,
    ) -> Result<(), SandboxError> {
        self.transport
            .send(&IpcMessage::ErrorMessage {
                request_id,
                category,
                description,
            })
            .await
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use serde_json::json;
    use swage_core::{ChatMessage, CompletionRequest, FinishReason, Role, TokenUsage};
    use tokio::net::UnixStream;

    use super::AgentConnection;
    use crate::ipc::message::{ErrorCategory, IpcMessage, LlmResponse};
    use crate::ipc::transport::IpcTransport;

    #[tokio::test]
    async fn cancelled_receive_keeps_partial_frame_for_agent_connection() {
        use tokio::io::AsyncWriteExt;
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let mut agent = AgentConnection::new(IpcTransport::new(socket));
        peer.write_all(b"{\"kind\":").await.unwrap();
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                agent.receive_message()
            )
            .await
            .is_err()
        );
        peer.write_all(b"\"shutdown\"}\n").await.unwrap();
        assert!(
            matches!(agent.receive_message().await, Ok(IpcMessage::Shutdown)),
            "the agent must receive the whole interrupted frame"
        );
    }

    // -- send_ready -----------------------------------------------------------

    #[tokio::test]
    async fn send_ready_sends_ready_signal() {
        let (agent_stream, host_stream) = UnixStream::pair().unwrap();
        let mut agent = AgentConnection::new(IpcTransport::new(agent_stream));
        let mut host_transport = IpcTransport::new(host_stream);

        agent.send_ready().await.unwrap();

        let received = host_transport.receive().await.unwrap();
        assert!(matches!(received, IpcMessage::Ready));
    }

    // -- receive_message ------------------------------------------------------

    #[tokio::test]
    async fn receive_message_returns_tool_call_request() {
        let (agent_stream, host_stream) = UnixStream::pair().unwrap();
        let mut agent = AgentConnection::new(IpcTransport::new(agent_stream));
        let mut host_transport = IpcTransport::new(host_stream);

        // Host sends a tool call request.
        host_transport
            .send(&IpcMessage::ToolCallRequest {
                request_id: "req-42".into(),
                tool_name: "bash".into(),
                parameters: json!({"command": "ls"}),
            })
            .await
            .unwrap();

        let msg = agent.receive_message().await.unwrap();
        match msg {
            IpcMessage::ToolCallRequest {
                request_id,
                tool_name,
                ..
            } => {
                assert_eq!(request_id, "req-42");
                assert_eq!(tool_name, "bash");
            }
            other => panic!("expected ToolCallRequest, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn receive_message_returns_shutdown() {
        let (agent_stream, host_stream) = UnixStream::pair().unwrap();
        let mut agent = AgentConnection::new(IpcTransport::new(agent_stream));
        let mut host_transport = IpcTransport::new(host_stream);

        host_transport.send(&IpcMessage::Shutdown).await.unwrap();

        let msg = agent.receive_message().await.unwrap();
        assert!(matches!(msg, IpcMessage::Shutdown));
    }

    // -- send_tool_result -----------------------------------------------------

    #[tokio::test]
    async fn send_tool_result_success() {
        let (agent_stream, host_stream) = UnixStream::pair().unwrap();
        let mut agent = AgentConnection::new(IpcTransport::new(agent_stream));
        let mut host_transport = IpcTransport::new(host_stream);

        agent
            .send_tool_result("req-1".into(), json!({"lines": ["a", "b"]}), 17, None)
            .await
            .unwrap();

        let received = host_transport.receive().await.unwrap();
        match received {
            IpcMessage::ToolCallResult {
                request_id,
                output,
                duration_ms,
                error,
            } => {
                assert_eq!(request_id, "req-1");
                assert_eq!(output, json!({"lines": ["a", "b"]}));
                assert_eq!(duration_ms, 17);
                assert!(error.is_none());
            }
            other => panic!("expected ToolCallResult, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn send_tool_result_with_error() {
        let (agent_stream, host_stream) = UnixStream::pair().unwrap();
        let mut agent = AgentConnection::new(IpcTransport::new(agent_stream));
        let mut host_transport = IpcTransport::new(host_stream);

        agent
            .send_tool_result(
                "req-2".into(),
                serde_json::Value::Null,
                3,
                Some("command not found".into()),
            )
            .await
            .unwrap();

        let received = host_transport.receive().await.unwrap();
        match received {
            IpcMessage::ToolCallResult { error, .. } => {
                assert_eq!(error, Some("command not found".into()));
            }
            other => panic!("expected ToolCallResult, got {other:?}"),
        }
    }

    // -- send_llm_request -----------------------------------------------------

    fn completion_request(model: Option<&str>) -> CompletionRequest {
        CompletionRequest {
            messages: vec![ChatMessage::new(Role::User, "What is 6 * 7?")],
            model: model.map(str::to_owned),
            effort: None,
            max_tokens: Some(128),
            temperature: Some(0.7),
            stop_sequences: Some(vec!["END".into()]),
            metadata: Some(json!({"user": "u-1"})),
            tool_definitions: vec![json!({"name": "read_file"})],
        }
    }

    fn reply(request_id: String) -> IpcMessage {
        IpcMessage::LlmResponse(LlmResponse {
            request_id,
            model: Some("served-model".into()),
            content: "The answer is 42.".into(),
            tool_calls: vec![],
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            usage: Some(TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
            }),
            cost: None,
        })
    }

    #[tokio::test]
    async fn send_llm_request_receives_matching_response() {
        let (agent_stream, host_stream) = UnixStream::pair().unwrap();
        let mut agent = AgentConnection::new(IpcTransport::new(agent_stream));
        let mut host_transport = IpcTransport::new(host_stream);

        let host_handle = tokio::spawn(async move {
            match host_transport.receive().await.unwrap() {
                IpcMessage::LlmRequest(request) => {
                    host_transport
                        .send(&reply(request.request_id))
                        .await
                        .unwrap();
                }
                other => panic!("host expected LlmRequest, got {other:?}"),
            }
        });

        let response = agent
            .send_llm_request(completion_request(None))
            .await
            .unwrap();
        host_handle.await.unwrap();

        assert_eq!(response.content, "The answer is 42.");
        assert_eq!(response.model.as_deref(), Some("served-model"));
        assert_eq!(response.usage.unwrap().input_tokens, 10);
        assert_eq!(response.finish_reason, FinishReason::Stop);
    }

    #[tokio::test]
    async fn send_llm_request_sends_all_fields() {
        let (agent_stream, host_stream) = UnixStream::pair().unwrap();
        let mut agent = AgentConnection::new(IpcTransport::new(agent_stream));
        let mut host_transport = IpcTransport::new(host_stream);

        let agent_handle = tokio::spawn(async move {
            agent
                .send_llm_request(completion_request(Some("claude-3-opus")))
                .await
        });

        match host_transport.receive().await.unwrap() {
            IpcMessage::LlmRequest(request) => {
                assert!(
                    !request.request_id.is_empty(),
                    "request_id should be auto-generated"
                );
                assert_eq!(request.model.as_deref(), Some("claude-3-opus"));
                assert_eq!(request.max_tokens, Some(128));
                assert_eq!(request.temperature, Some(0.7));
                assert_eq!(request.stop_sequences, Some(vec!["END".to_owned()]));
                assert_eq!(request.metadata, Some(json!({"user": "u-1"})));
                assert_eq!(request.tool_definitions, vec![json!({"name": "read_file"})]);
                assert_eq!(request.messages.len(), 1);
                host_transport
                    .send(&reply(request.request_id))
                    .await
                    .unwrap();
            }
            other => panic!("expected LlmRequest, got {other:?}"),
        }

        agent_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn send_llm_request_returns_error_on_error_message() {
        let (agent_stream, host_stream) = UnixStream::pair().unwrap();
        let mut agent = AgentConnection::new(IpcTransport::new(agent_stream));
        let mut host_transport = IpcTransport::new(host_stream);

        let agent_handle =
            tokio::spawn(async move { agent.send_llm_request(completion_request(None)).await });

        match host_transport.receive().await.unwrap() {
            IpcMessage::LlmRequest(request) => {
                host_transport
                    .send(&IpcMessage::ErrorMessage {
                        request_id: Some(request.request_id),
                        category: ErrorCategory::Provider,
                        description: "provider unavailable".into(),
                    })
                    .await
                    .unwrap();
            }
            other => panic!("host expected LlmRequest, got {other:?}"),
        }

        let result = agent_handle.await.unwrap();
        assert!(
            result.is_err(),
            "should return error when host sends ErrorMessage"
        );
    }

    // -- send_shutdown_ack ----------------------------------------------------

    #[tokio::test]
    async fn send_shutdown_ack_sends_shutdown_ack() {
        let (agent_stream, host_stream) = UnixStream::pair().unwrap();
        let mut agent = AgentConnection::new(IpcTransport::new(agent_stream));
        let mut host_transport = IpcTransport::new(host_stream);

        agent.send_shutdown_ack().await.unwrap();

        let received = host_transport.receive().await.unwrap();
        assert!(matches!(received, IpcMessage::ShutdownAck));
    }

    // -- send_error -----------------------------------------------------------

    #[tokio::test]
    async fn send_error_sends_error_message() {
        let (agent_stream, host_stream) = UnixStream::pair().unwrap();
        let mut agent = AgentConnection::new(IpcTransport::new(agent_stream));
        let mut host_transport = IpcTransport::new(host_stream);

        agent
            .send_error(
                Some("req-99".into()),
                ErrorCategory::ToolExecution,
                "tool panicked".into(),
            )
            .await
            .unwrap();

        let received = host_transport.receive().await.unwrap();
        match received {
            IpcMessage::ErrorMessage {
                request_id,
                category,
                description,
            } => {
                assert_eq!(request_id, Some("req-99".into()));
                assert_eq!(category, ErrorCategory::ToolExecution);
                assert_eq!(description, "tool panicked");
            }
            other => panic!("expected ErrorMessage, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn send_error_without_request_id() {
        let (agent_stream, host_stream) = UnixStream::pair().unwrap();
        let mut agent = AgentConnection::new(IpcTransport::new(agent_stream));
        let mut host_transport = IpcTransport::new(host_stream);

        agent
            .send_error(None, ErrorCategory::Connection, "socket error".into())
            .await
            .unwrap();

        let received = host_transport.receive().await.unwrap();
        match received {
            IpcMessage::ErrorMessage { request_id, .. } => {
                assert!(request_id.is_none());
            }
            other => panic!("expected ErrorMessage, got {other:?}"),
        }
    }
}
