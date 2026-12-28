//! Agent-side IPC connection.
//!
//! Runs inside the sandboxed child process. Receives tool call requests from
//! the host and sends results back.

use serde_json::Value;
use swage_core::SandboxError;

use crate::ipc::message::{ErrorCategory, IpcMessage};
use crate::ipc::transport::IpcTransport;

// ---------------------------------------------------------------------------
// AgentConnection
// ---------------------------------------------------------------------------

/// Agent-side half of the host-agent IPC channel.
///
/// Wraps an `IpcTransport` and provides typed send/receive methods suited to
/// the agent's role: sending lifecycle signals and tool results toward the host.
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
    /// operation the host sends `ToolCallRequest`, `ToolCallCancel` or
    /// `Shutdown`. Other variants receive a protocol error.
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
        let reply = IpcMessage::ToolCallResult {
            request_id: request_id.clone(),
            output,
            duration_ms,
            error,
        };
        if self.transport.queue(&reply)? {
            self.transport.flush_frame().await
        } else {
            self.send_error(
                Some(request_id),
                ErrorCategory::ToolExecution,
                crate::ipc::transport::frame_too_large().to_string(),
            )
            .await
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
    /// Reports an execution or protocol error. Use the originating request's
    /// ID when the error answers a specific call.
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
    use tokio::net::UnixStream;

    use super::AgentConnection;
    use crate::ipc::message::{ErrorCategory, IpcMessage};
    use crate::ipc::transport::IpcTransport;

    #[tokio::test]
    async fn an_oversized_result_reports_a_correlated_error_and_the_socket_survives() {
        let (host, agent) = UnixStream::pair().unwrap();
        let mut host = IpcTransport::new(host);
        let mut agent = AgentConnection::new(IpcTransport::new(agent));
        agent
            .send_tool_result("large".into(), json!("x".repeat(2 * 1024 * 1024)), 1, None)
            .await
            .unwrap();
        assert!(matches!(
            host.receive().await.unwrap(),
            IpcMessage::ErrorMessage { request_id: Some(id), description, .. }
                if id == "large" && description.contains("byte limit")
        ));
        agent
            .send_tool_result("next".into(), json!("ok"), 1, None)
            .await
            .unwrap();
        assert!(matches!(
            host.receive().await.unwrap(),
            IpcMessage::ToolCallResult { request_id, output, error: None, .. }
                if request_id == "next" && output == "ok"
        ));
    }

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
                environment: Default::default(),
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
            .send_error(None, ErrorCategory::Protocol, "unexpected message".into())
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
