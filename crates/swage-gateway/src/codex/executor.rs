//! Gateway end of the lease-owned App Server to executor transport.

use std::io;
use std::num::NonZeroU16;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::Value;
use sha2::{Digest, Sha256};
use swage_codex::{AppServerClient, protected::WorkspaceEnvironment};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::server::{ErrorResponse, Request, Response},
    http,
    protocol::WebSocketConfig,
};
use tokio_util::codec::{Framed, LinesCodec};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{CodexTurnRequest, sandbox_mode};
use swage_agent::AgentError;

const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

pub(super) struct Executor {
    environment: WorkspaceEnvironment,
    _relay: tokio_util::task::AbortOnDropHandle<()>,
    ended: CancellationToken,
    pub writable_workspace: bool,
}

impl Executor {
    pub async fn register(
        client: &AppServerClient,
        app_server: Uuid,
        request: &CodexTurnRequest,
    ) -> Result<Self, AgentError> {
        let sandbox = request
            .turn_sandbox
            .as_ref()
            .ok_or_else(|| unavailable("the turn has no protected workspace policy"))?;
        let context = swage_agent::context::AgentToolContext::new(
            request.agent_id.clone(),
            request.session_id.to_string(),
            request.agent_config.working_directory.clone(),
        )
        .with_turn_id(request.turn_id)
        .with_thread_id(request.thread_id);
        let write = sandbox_mode(&request.permissions, request.agent_config.permission_preset)
            == "workspace-write";
        let (process, listener, mut grants, writable_workspace) = sandbox
            .acquire_codex_executor(app_server, write, &context)
            .await
            .map_err(|error| unavailable(error.to_string()))?;
        let port = listener
            .local_addr()
            .ok()
            .and_then(|address| NonZeroU16::new(address.port()))
            .ok_or_else(|| unavailable("the workspace relay has no listening port"))?;
        let placement = process.lease.placement_id();
        let bearer = crate::access_gate::random_hex(32);
        let authorised = Sha256::digest(format!("Bearer {bearer}")).into();
        let ended = CancellationToken::new();
        let end_guard = ended.clone().drop_guard();
        let released = request.cancellation.clone();
        let app_client = client.clone();
        let relay = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            let _end_guard = end_guard;
            let mut lease = process.lease;
            tokio::select! {
                biased;
                () = released.cancelled() => {}
                () = app_client.closed() => {}
                _ = grants.changed() => {}
                _ = lease.wait_for_exit() => {}
                _ = relay(listener, process.calls, authorised) => {}
            }
        }));
        let environment = tokio::select! {
            biased;
            () = request.cancellation.cancelled() => Err(AgentError::Cancelled),
            () = ended.cancelled() => Err(unavailable("the workspace executor stopped before registration")),
            result = WorkspaceEnvironment::register(client, placement.to_string(), port, &bearer) =>
                result.map_err(|_| unavailable("the App Server refused the workspace environment")),
        }?;
        Ok(Self {
            environment,
            _relay: relay,
            ended,
            writable_workspace,
        })
    }

    pub fn bind_turn(&self, request: &mut Value) {
        self.environment.bind_turn(request);
    }

    pub async fn ended(&self) {
        self.ended.cancelled().await;
    }
}

pub(super) fn unavailable(message: impl Into<String>) -> AgentError {
    AgentError::ProviderFailed(swage_core::ProviderError::InvalidResponse(message.into()))
}

async fn relay(
    listener: TcpListener,
    executor: UnixStream,
    authorised: [u8; 32],
) -> io::Result<()> {
    let websocket = loop {
        let (stream, address) = listener.accept().await?;
        if address.ip().is_loopback()
            && let Ok(Ok(socket)) =
                tokio::time::timeout(Duration::from_secs(5), authenticate(stream, authorised)).await
        {
            break socket;
        }
    };
    drop(listener);
    let (mut outgoing_ws, mut incoming_ws) = websocket.split();
    let (mut outgoing_exec, mut incoming_exec) =
        Framed::new(executor, LinesCodec::new_with_max_length(MAX_MESSAGE_BYTES)).split();
    let to_executor = async {
        while let Some(message) = incoming_ws.next().await {
            match message.map_err(io::Error::other)? {
                Message::Text(message) => outgoing_exec
                    .send(compact_json(message.as_str())?)
                    .await
                    .map_err(io::Error::other)?,
                Message::Close(_) => break,
                Message::Ping(_) | Message::Pong(_) => {}
                _ => return Err(io::Error::other("expected a JSON text message")),
            }
        }
        Ok(())
    };
    let to_app_server = async {
        while let Some(line) = incoming_exec.next().await {
            let message = compact_json(&line.map_err(io::Error::other)?)?;
            outgoing_ws
                .send(Message::Text(message.into()))
                .await
                .map_err(io::Error::other)?;
        }
        Ok(())
    };
    tokio::select! {
        result = to_executor => result,
        result = to_app_server => result,
    }
}

async fn authenticate(
    stream: TcpStream,
    authorised: [u8; 32],
) -> Result<tokio_tungstenite::WebSocketStream<TcpStream>, tokio_tungstenite::tungstenite::Error> {
    let limits = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_MESSAGE_BYTES));
    tokio_tungstenite::accept_hdr_async_with_config(
        stream,
        // tungstenite's header callback fixes the rejection type.
        #[allow(clippy::result_large_err)]
        |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
            let bearer = request.headers().get(http::header::AUTHORIZATION);
            if request.uri().path() == "/"
                && bearer.is_some_and(|value| {
                    let digest: [u8; 32] = Sha256::digest(value.as_bytes()).into();
                    crate::access_gate::constant_time_eq(&digest, &authorised)
                })
            {
                Ok(response)
            } else {
                let mut refusal = ErrorResponse::new(None);
                *refusal.status_mut() = http::StatusCode::UNAUTHORIZED;
                Err(refusal)
            }
        },
        Some(limits),
    )
    .await
}

fn compact_json(message: &str) -> io::Result<String> {
    let value: Value = serde_json::from_str(message).map_err(io::Error::other)?;
    if !value.is_object() {
        return Err(io::Error::other("expected a JSON RPC object"));
    }
    serde_json::to_string(&value).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    #[tokio::test]
    async fn only_the_lease_bearer_can_exchange_executor_frames() {
        let (stream, executor) = UnixStream::pair().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(relay(
            listener,
            stream,
            Sha256::digest("Bearer fixture").into(),
        ));
        let unpaired = tokio_tungstenite::connect_async(&url).await;
        assert!(
            matches!(unpaired, Err(tokio_tungstenite::tungstenite::Error::Http(reply))
            if reply.status() == http::StatusCode::UNAUTHORIZED)
        );
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            http::header::AUTHORIZATION,
            "Bearer fixture".parse().unwrap(),
        );
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let (read, mut write) = executor.into_split();
        let mut lines = BufReader::new(read).lines();
        socket
            .send(Message::Text("{\n\"id\": 1\n}".into()))
            .await
            .unwrap();
        assert_eq!(
            lines.next_line().await.unwrap().as_deref(),
            Some("{\"id\":1}")
        );
        write
            .write_all(b"{\"id\": 1, \"result\": {}}\n")
            .await
            .unwrap();
        assert_eq!(
            socket.next().await.unwrap().unwrap().into_text().unwrap(),
            "{\"id\":1,\"result\":{}}"
        );
        drop(socket);
        let _ = task.await.unwrap();
        assert!(lines.next_line().await.unwrap().is_none());
    }
}
