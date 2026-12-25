//! Host-side exchanges on the sandbox socket.

use std::{sync::Arc, time::Duration};

use serde_json::Value;
use swage_core::SandboxError;
use swage_tool::call_stop::{CallStop, CutOff};
use tokio::{sync::Mutex, time::Instant};
use uuid::Uuid;

use crate::ipc::in_flight::InFlightToolCall;
use crate::ipc::message::{IpcMessage, TOOL_CALL_CANCELLED};
use crate::ipc::transport::{IpcTransport, frame_too_large};
use crate::sandbox::ToolCallResult;

pub(crate) async fn execute_tool(
    transport: &Arc<Mutex<Option<IpcTransport>>>,
    timeout: Duration,
    tool_name: &str,
    parameters: Value,
    stop: Option<&CallStop>,
    environment: &[(String, String)],
) -> Result<ToolCallResult, SandboxError> {
    let deadline = Instant::now() + timeout;
    let mut guard = by_deadline(deadline, Arc::clone(transport).lock_owned()).await?;
    let socket = guard.as_mut().ok_or_else(|| SandboxError::Unavailable {
        message: "no active agent connection — call spawn_agent first".into(),
    })?;

    // The child sends the previous reply before reading the next request.
    // Drain it first so two large frames cannot block each other.
    while socket.has_abandoned_tool_calls() {
        let reply = by_deadline(deadline, socket.receive()).await??;
        if !discard_abandoned(socket, &reply) {
            return Err(ipc_error(format!(
                "unexpected reply to abandoned call: {reply:?}"
            )));
        }
    }

    // Recovery of the preceding exchange has its own bounded wait. Give
    // the new request its full exchange budget once the socket is ready.
    let deadline = Instant::now() + timeout;
    let request_id = Uuid::new_v4().to_string();
    if !socket.queue(&IpcMessage::ToolCallRequest {
        request_id: request_id.clone(),
        tool_name: tool_name.into(),
        parameters,
        environment: environment.iter().cloned().collect(),
    })? {
        return Err(frame_too_large());
    }
    let mut call = InFlightToolCall::new(guard, request_id.clone());
    let mut attended = stop.map(CallStop::attend);
    let exchange = async {
        by_deadline(deadline, call.send()).await??;
        receive_response(call.transport(), deadline).await
    };
    let reply = if let Some(attended) = &mut attended {
        tokio::select! {
            biased;
            answer_by = attended.raised() => {
                if !call.request_sent() {
                    return Err(ipc_error(attended.cut_off(CutOff::NotStarted, tool_name).to_string()));
                }
                let cancelled = async {
                    call.cancel().await?;
                    receive_response(call.transport(), answer_by).await
                };
                match by_deadline(answer_by, cancelled).await.and_then(|result| result) {
                    Ok(IpcMessage::ToolCallResult { request_id: id, error: Some(error), .. })
                        if id == request_id && error == TOOL_CALL_CANCELLED =>
                    {
                        call.settle();
                        return Err(ipc_error(attended.cut_off(CutOff::Started, tool_name).to_string()));
                    }
                    Ok(reply) => Ok(reply),
                    Err(error) => {
                        tracing::warn!(%error, %request_id, "sandbox call did not answer Stop");
                        attended.cut_off(CutOff::Started, tool_name);
                        return Err(error);
                    }
                }
            }
            reply = exchange => reply,
        }
    } else {
        exchange.await
    }?;

    match reply {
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
            if let Some(attended) = attended {
                attended.answered();
            }
            Ok(ToolCallResult {
                output,
                duration_ms,
                error,
            })
        }
        IpcMessage::ErrorMessage {
            request_id: received,
            description,
            ..
        } => {
            if let Some(received) = received {
                if received != request_id {
                    return Err(ipc_error(format!(
                        "request ID mismatch: sent {request_id}, got {received}"
                    )));
                }
                call.settle();
                if let Some(attended) = attended {
                    attended.answered();
                }
            }
            Err(ipc_error(description))
        }
        other => Err(SandboxError::IpcError {
            message: format!("unexpected message during tool dispatch: {other:?}"),
        }),
    }
}

pub(crate) async fn shutdown(
    transport: &mut IpcTransport,
    grace_period: Duration,
) -> Result<(), SandboxError> {
    let deadline = Instant::now() + grace_period;
    by_deadline(deadline, transport.send(&IpcMessage::Shutdown)).await??;
    match receive_response(transport, deadline).await? {
        IpcMessage::ShutdownAck => Ok(()),
        IpcMessage::ErrorMessage { description, .. } => Err(SandboxError::IpcError {
            message: format!("agent error during shutdown: {description}"),
        }),
        other => Err(SandboxError::IpcError {
            message: format!("expected ShutdownAck, got: {other:?}"),
        }),
    }
}

fn ipc_error(message: impl Into<String>) -> SandboxError {
    SandboxError::IpcError {
        message: message.into(),
    }
}

async fn by_deadline<T>(
    deadline: Instant,
    operation: impl std::future::Future<Output = T>,
) -> Result<T, SandboxError> {
    let timeout = || ipc_error("timeout waiting for IPC message");
    tokio::pin!(operation);
    let before_deadline = std::future::poll_fn(|cx| {
        if Instant::now() >= deadline {
            std::task::Poll::Ready(Err(timeout()))
        } else {
            operation.as_mut().poll(cx).map(Ok)
        }
    });
    tokio::select! {
        biased;
        () = tokio::time::sleep_until(deadline) => Err(timeout()),
        result = before_deadline => result,
    }
}

async fn receive_response(
    transport: &mut IpcTransport,
    deadline: Instant,
) -> Result<IpcMessage, SandboxError> {
    loop {
        let response = by_deadline(deadline, transport.receive()).await??;
        if !discard_abandoned(transport, &response) {
            return Ok(response);
        }
    }
}

fn discard_abandoned(transport: &mut IpcTransport, response: &IpcMessage) -> bool {
    let request_id = match response {
        IpcMessage::ToolCallResult { request_id, .. } => Some(request_id),
        IpcMessage::ErrorMessage { request_id, .. } => request_id.as_ref(),
        _ => None,
    };
    request_id.is_some_and(|id| transport.take_abandoned_tool_call(id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::message::ErrorCategory;
    use serde_json::json;
    use tokio::net::UnixStream;

    async fn request_id(agent: &mut IpcTransport) -> String {
        match agent.receive_timeout(Duration::from_secs(2)).await.unwrap() {
            IpcMessage::ToolCallRequest { request_id, .. } => request_id,
            other => panic!("expected a request, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn only_a_matching_error_settles_the_call() {
        for matching in [false, true] {
            let (host, agent) = UnixStream::pair().unwrap();
            let host = Arc::new(Mutex::new(Some(IpcTransport::new(host))));
            let mut agent = IpcTransport::new(agent);
            let (reply, id) = tokio::join!(
                execute_tool(
                    &host,
                    Duration::from_secs(2),
                    "missing",
                    json!({}),
                    None,
                    &[]
                ),
                async {
                    let id = request_id(&mut agent).await;
                    agent
                        .send(&IpcMessage::ErrorMessage {
                            request_id: Some(if matching {
                                id.clone()
                            } else {
                                "unrelated".into()
                            }),
                            category: ErrorCategory::ToolExecution,
                            description: "unknown tool".into(),
                        })
                        .await
                        .unwrap();
                    id
                }
            );
            let error = reply.unwrap_err().to_string();
            let guard = host.lock().await;
            assert_eq!(
                guard.as_ref().unwrap().has_abandoned_tool_calls(),
                !matching
            );
            if matching {
                assert!(error.contains("unknown tool"), "{error}");
                assert!(
                    agent
                        .receive_timeout(Duration::from_millis(20))
                        .await
                        .is_err()
                );
            } else {
                assert!(error.contains("ID mismatch"), "{error}");
                assert!(
                    matches!(agent.receive().await.unwrap(), IpcMessage::ToolCallCancel { request_id } if request_id == id)
                );
            }
        }
    }

    #[tokio::test]
    async fn an_attended_stop_keeps_a_reply_that_won_and_reports_a_cut_off() {
        for finished in [true, false] {
            let (host, agent) = UnixStream::pair().unwrap();
            let host = Arc::new(Mutex::new(Some(IpcTransport::new(host))));
            let mut agent = IpcTransport::new(agent);
            let stop = CallStop::default();
            let (reply, ()) = tokio::join!(
                execute_tool(
                    &host,
                    Duration::from_secs(2),
                    "file_write",
                    json!({}),
                    Some(&stop),
                    &[]
                ),
                async {
                    let id = request_id(&mut agent).await;
                    assert!(stop.raise().is_some());
                    assert!(
                        matches!(agent.receive().await.unwrap(), IpcMessage::ToolCallCancel { request_id } if request_id == id)
                    );
                    agent
                        .send(&IpcMessage::ToolCallResult {
                            request_id: id,
                            output: json!({"written": finished}),
                            duration_ms: 1,
                            error: (!finished).then(|| TOOL_CALL_CANCELLED.to_owned()),
                        })
                        .await
                        .unwrap();
                }
            );
            if finished {
                assert_eq!(reply.unwrap().output, json!({"written": true}));
                assert_eq!(stop.reported_cut_off(), None);
            } else {
                assert!(reply.is_err());
                assert_eq!(stop.reported_cut_off(), Some(CutOff::Started));
            }
            assert!(
                !host
                    .lock()
                    .await
                    .as_ref()
                    .unwrap()
                    .has_abandoned_tool_calls()
            );
        }
    }

    #[tokio::test]
    async fn a_socket_fault_during_stop_keeps_the_ipc_error() {
        let (host, agent) = UnixStream::pair().unwrap();
        let host = Arc::new(Mutex::new(Some(IpcTransport::new(host))));
        let mut agent = IpcTransport::new(agent);
        let stop = CallStop::default();
        let (reply, ()) = tokio::join!(
            execute_tool(
                &host,
                Duration::from_secs(2),
                "echo",
                json!({}),
                Some(&stop),
                &[]
            ),
            async {
                let id = request_id(&mut agent).await;
                assert!(stop.raise().is_some());
                assert!(matches!(
                    agent.receive().await.unwrap(),
                    IpcMessage::ToolCallCancel { request_id } if request_id == id
                ));
                drop(agent);
            },
        );
        let error = reply.unwrap_err().to_string();
        assert!(error.contains("connection closed"), "{error}");
        assert_eq!(stop.reported_cut_off(), Some(CutOff::Started));
    }

    #[tokio::test]
    async fn stopping_a_partial_send_never_finishes_the_request_frame() {
        let (host, agent) = UnixStream::pair().unwrap();
        let host = Arc::new(Mutex::new(Some(IpcTransport::new(host))));
        let mut agent = IpcTransport::new(agent);
        let stop = CallStop::default();
        let dispatch = execute_tool(
            &host,
            Duration::from_secs(5),
            "echo",
            json!({"text": "x".repeat(900_000)}),
            Some(&stop),
            &[],
        );
        tokio::pin!(dispatch);
        // A large request cannot finish writing while the peer is idle.
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut dispatch)
                .await
                .is_err()
        );
        assert!(stop.raise().is_some());
        assert!(dispatch.await.is_err());

        assert_eq!(stop.reported_cut_off(), Some(CutOff::NotStarted));
        assert!(host.lock().await.is_none());
        let error = agent.receive().await.unwrap_err().to_string();
        assert!(error.contains("before the IPC frame delimiter"), "{error}");
    }

    #[tokio::test]
    async fn a_stop_can_keep_a_reply_after_the_ordinary_exchange_deadline() {
        let (host, agent) = UnixStream::pair().unwrap();
        let host = Arc::new(Mutex::new(Some(IpcTransport::new(host))));
        let mut agent = IpcTransport::new(agent);
        let stop = CallStop::default();
        let dispatch = execute_tool(
            &host,
            Duration::from_millis(100),
            "echo",
            json!({}),
            Some(&stop),
            &[],
        );
        tokio::pin!(dispatch);
        let id = tokio::select! {
            result = &mut dispatch => panic!("dispatch ended before Stop: {result:?}"),
            id = request_id(&mut agent) => id,
        };
        // Both the ordinary deadline and the Stop are ready when the host
        // next runs. The Stop's deadline governs the reply.
        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(100)).await;
        assert!(stop.raise().is_some());
        tokio::time::resume();
        let (reply, ()) = tokio::join!(dispatch, async {
            assert!(
                matches!(agent.receive().await.unwrap(), IpcMessage::ToolCallCancel { request_id } if request_id == id)
            );
            agent
                .send(&IpcMessage::ToolCallResult {
                    request_id: id,
                    output: json!("finished"),
                    duration_ms: 100,
                    error: None,
                })
                .await
                .unwrap();
        });
        assert_eq!(reply.unwrap().output, "finished");
        assert_eq!(stop.reported_cut_off(), None);
    }

    #[tokio::test]
    async fn draining_an_abandoned_exchange_leaves_the_next_call_its_own_deadline() {
        let (host, agent) = UnixStream::pair().unwrap();
        let mut socket = IpcTransport::new(host);
        socket.abandon_tool_call("previous".into());
        let host = Arc::new(Mutex::new(Some(socket)));
        let mut agent = IpcTransport::new(agent);
        let dispatch = execute_tool(
            &host,
            Duration::from_millis(500),
            "echo",
            json!({}),
            None,
            &[],
        );
        tokio::pin!(dispatch);
        tokio::select! {
            biased;
            result = &mut dispatch => panic!("dispatch ended before the abandoned reply: {result:?}"),
            () = std::future::ready(()) => {}
        }

        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(350)).await;
        tokio::time::resume();
        agent
            .send(&IpcMessage::ToolCallResult {
                request_id: "previous".into(),
                output: json!("abandoned"),
                duration_ms: 0,
                error: None,
            })
            .await
            .unwrap();
        let id = tokio::select! {
            result = &mut dispatch => panic!("dispatch ended before the next reply: {result:?}"),
            id = request_id(&mut agent) => id,
        };

        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(350)).await;
        tokio::time::resume();
        agent
            .send(&IpcMessage::ToolCallResult {
                request_id: id,
                output: json!("current"),
                duration_ms: 0,
                error: None,
            })
            .await
            .unwrap();
        assert_eq!(dispatch.await.unwrap().output, "current");
    }

    #[tokio::test]
    async fn dropping_a_partial_send_releases_the_transport_lock() {
        let (host, _idle_peer) = UnixStream::pair().unwrap();
        let host = Arc::new(Mutex::new(Some(IpcTransport::new(host))));
        let dispatch = execute_tool(
            &host,
            Duration::from_secs(5),
            "echo",
            json!({"text": "x".repeat(900_000)}),
            None,
            &[],
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), dispatch)
                .await
                .is_err()
        );
        let guard = tokio::time::timeout(Duration::from_secs(1), host.lock())
            .await
            .unwrap();
        assert!(
            guard.is_none(),
            "an unfinished request must release the socket"
        );
    }

    #[tokio::test]
    async fn buffered_replies_cannot_be_accepted_after_the_deadline() {
        let (host, agent) = UnixStream::pair().unwrap();
        let mut host = IpcTransport::new(host);
        let mut agent = IpcTransport::new(agent);
        agent.send(&IpcMessage::ShutdownAck).await.unwrap();
        let error = receive_response(&mut host, Instant::now())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("timeout"));
        assert!(matches!(
            host.receive().await.unwrap(),
            IpcMessage::ShutdownAck
        ));
    }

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
            execute_tool(&host, Duration::from_secs(5), "echo", json!({}), None, &[]),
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
