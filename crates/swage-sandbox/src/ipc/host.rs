//! Host-side exchanges on the sandbox socket.

use std::{sync::Arc, time::Duration};

use serde_json::Value;
use swage_core::SandboxError;
use tokio::{sync::Mutex, time::Instant};
use uuid::Uuid;

use crate::ipc::in_flight::InFlightToolCall;
use crate::ipc::message::IpcMessage;
use crate::ipc::transport::IpcTransport;
use crate::sandbox::ToolCallResult;

pub(crate) async fn execute_tool(
    transport: &Arc<Mutex<Option<IpcTransport>>>,
    timeout: Duration,
    tool_name: &str,
    parameters: Value,
) -> Result<ToolCallResult, SandboxError> {
    let guard = Arc::clone(transport).lock_owned().await;
    if guard.is_none() {
        return Err(SandboxError::Unavailable {
            message: "no active agent connection — call spawn_agent first".into(),
        });
    }

    let mut call = InFlightToolCall::new(guard, Uuid::new_v4().to_string());
    let request_id = call.request_id().to_owned();
    call.transport()
        .send(&IpcMessage::ToolCallRequest {
            request_id: request_id.clone(),
            tool_name: tool_name.into(),
            parameters,
        })
        .await?;

    match receive_response(call.transport(), timeout).await? {
        IpcMessage::ToolCallResult {
            request_id: received,
            output,
            duration_ms,
            error,
        } => {
            if received != request_id {
                return Err(SandboxError::IpcError {
                    message: format!("request ID mismatch: sent {request_id}, got {received}"),
                });
            }
            call.settle();
            Ok(ToolCallResult {
                output,
                duration_ms,
                error,
            })
        }
        IpcMessage::ErrorMessage { description, .. } => Err(SandboxError::IpcError {
            message: description,
        }),
        other => Err(SandboxError::IpcError {
            message: format!("unexpected message during tool dispatch: {other:?}"),
        }),
    }
}

pub(crate) async fn shutdown(
    transport: &mut IpcTransport,
    grace_period: Duration,
) -> Result<(), SandboxError> {
    transport.send(&IpcMessage::Shutdown).await?;
    match receive_response(transport, grace_period).await? {
        IpcMessage::ShutdownAck => Ok(()),
        IpcMessage::ErrorMessage { description, .. } => Err(SandboxError::IpcError {
            message: format!("agent error during shutdown: {description}"),
        }),
        other => Err(SandboxError::IpcError {
            message: format!("expected ShutdownAck, got: {other:?}"),
        }),
    }
}

/// Read a current reply under one deadline, discarding replies to abandoned calls.
async fn receive_response(
    transport: &mut IpcTransport,
    timeout: Duration,
) -> Result<IpcMessage, SandboxError> {
    let started_at = Instant::now();
    loop {
        let response = transport
            .receive_timeout(timeout.saturating_sub(started_at.elapsed()))
            .await?;
        let request_id = match &response {
            IpcMessage::ToolCallResult { request_id, .. } => Some(request_id),
            IpcMessage::ErrorMessage { request_id, .. } => request_id.as_ref(),
            _ => None,
        };
        if !request_id.is_some_and(|id| transport.take_abandoned_tool_call(id)) {
            return Ok(response);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::message::ErrorCategory;
    use serde_json::json;
    use tokio::net::UnixStream;

    #[tokio::test]
    async fn shutdown_waits_for_ack_after_abandoned_replies() {
        let (host, agent) = UnixStream::pair().unwrap();
        let mut host = IpcTransport::new(host);
        let mut agent = IpcTransport::new(agent);
        host.abandon_tool_call("cancelled".into());
        host.abandon_tool_call("missing".into());
        let (result, ()) = tokio::join!(shutdown(&mut host, Duration::from_secs(5)), async {
            assert!(matches!(
                agent.receive().await.unwrap(),
                IpcMessage::Shutdown
            ));
            agent
                .send(&IpcMessage::ToolCallResult {
                    request_id: "cancelled".into(),
                    output: json!(null),
                    duration_ms: 10,
                    error: Some("tool call cancelled".into()),
                })
                .await
                .unwrap();
            agent
                .send(&IpcMessage::ErrorMessage {
                    request_id: Some("missing".into()),
                    category: ErrorCategory::ToolExecution,
                    description: "unknown tool".into(),
                })
                .await
                .unwrap();
            agent.send(&IpcMessage::ShutdownAck).await.unwrap();
        });
        result.unwrap();
    }

    #[tokio::test]
    async fn failed_cancel_write_leaves_the_original_receive_error() {
        let (host, agent) = UnixStream::pair().unwrap();
        let host = Arc::new(Mutex::new(Some(IpcTransport::new(host))));
        let mut agent = IpcTransport::new(agent);
        let (result, ()) = tokio::join!(
            execute_tool(&host, Duration::from_secs(5), "echo", json!({})),
            async move {
                assert!(matches!(
                    agent.receive().await.unwrap(),
                    IpcMessage::ToolCallRequest { .. }
                ));
                drop(agent);
            }
        );
        // The cancellation attempt releases the transport after the failure.
        drop(host.lock().await);
        let error = result.unwrap_err().to_string();
        assert!(error.contains("connection closed"), "{error}");
    }
}
