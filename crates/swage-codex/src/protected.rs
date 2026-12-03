#![doc = include_str!("../protected-launch.md")]

use std::io;
use std::num::NonZeroU16;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

use crate::{AppServerClient, AppServerHandle, ClientError};

/// Mount the supervisor's pinned CLI distribution read-only at this location.
pub const RUNTIME: &str = "/opt/swage/codex";
/// Private, persistent mount in the App Server's view only.
pub const STATE: &str = "/var/lib/swage-codex";

/// Replace the installed service entry point inside its provider-only view.
pub fn exec_app_server(call_socket: &Path) -> io::Error {
    let mut command = Command::new(Path::new(RUNTIME).join("bin/codex"));
    command
        .args(["app-server", "--listen", "stdio://"])
        .env_clear()
        .env("HOME", STATE)
        .env("CODEX_HOME", STATE)
        .env("PATH", "/usr/bin:/bin")
        .current_dir("/");
    exec_on_socket(command, call_socket)
}

/// Replace the installed worker entry point inside this turn's projected view.
pub fn exec_workspace_executor(
    call_socket: &Path,
    egress: Option<swage_sandbox::egress::EgressBridge>,
) -> io::Error {
    let mut command = Command::new(Path::new(RUNTIME).join("bin/codex-exec-server"));
    command
        .args(["--listen", "stdio://"])
        .env_clear()
        .env("HOME", "/home/tool")
        .env("PATH", "/usr/bin:/bin")
        .current_dir("/work");
    if let Some(bridge) = egress {
        command.envs(bridge.environment());
    }
    exec_on_socket(command, call_socket)
}

fn exec_on_socket(mut command: Command, call_socket: &Path) -> io::Error {
    let (input, output) = match UnixStream::connect(call_socket)
        .and_then(|stream| Ok((stream.try_clone()?, stream)))
    {
        Ok(pair) => pair,
        Err(error) => return error,
    };
    command
        .stdin(Stdio::from(OwnedFd::from(input)))
        .stdout(Stdio::from(OwnedFd::from(output)))
        .stderr(Stdio::null());
    command.exec()
}

/// Initialise the authenticated App Server call stream. The shared supervisor
/// retains the process lease through the handshake and the client's lifetime.
pub async fn connect(
    calls: tokio::net::UnixStream,
    timeout: Duration,
) -> Result<AppServerHandle, ClientError> {
    let (read, write) = calls.into_split();
    let client = AppServerClient::new(write, read, timeout);
    let user_agent = client.initialise().await?;
    Ok(AppServerHandle {
        client,
        user_agent,
        cli_version: None,
        placement_id: None,
    })
}

/// A workspace executor registered on this App Server connection. Its relay
/// and worker lease belong to the turn and close together on revocation.
pub struct WorkspaceEnvironment {
    id: String,
}

impl WorkspaceEnvironment {
    /// The ID is the supervisor-issued placement ID. The listener is on the
    /// App Server's private loopback and authenticates its lease-scoped bearer.
    pub async fn register(
        client: &AppServerClient,
        placement_id: String,
        relay_port: NonZeroU16,
        bearer: &str,
    ) -> Result<Self, ClientError> {
        client
            .request(
                "environment/add",
                json!({
                    "environmentId": placement_id,
                    "execServerUrl": format!("ws://127.0.0.1:{relay_port}"),
                    "authBearerToken": bearer,
                }),
            )
            .await
            .map_err(|_| {
                ClientError::Malformed("workspace environment registration failed".into())
            })?;
        Ok(Self { id: placement_id })
    }

    /// Bind turn/start to this lease before recording and sending the request.
    pub fn bind_turn(&self, params: &mut Value) {
        params["environments"] = json!([{"environmentId": self.id, "cwd": "/work"}]);
        params["cwd"] = json!("/work");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex, split};

    #[tokio::test]
    async fn an_executor_is_registered_once_and_each_request_can_bind_its_lease() {
        let (gateway, endpoint) = duplex(1024);
        let (read, write) = split(gateway);
        let client = AppServerClient::new(write, read, Duration::from_secs(2));
        let server = tokio::spawn(async move {
            let (read, mut write) = split(endpoint);
            let mut lines = BufReader::new(read).lines();
            let frame: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(frame["method"], "environment/add");
            assert_eq!(frame["params"]["execServerUrl"], "ws://127.0.0.1:4242");
            assert_eq!(frame["params"]["authBearerToken"], "fixture-credential");
            let reply = json!({"id":frame["id"], "result":{}});
            write
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        });
        let environment = WorkspaceEnvironment::register(
            &client,
            "fixture-placement".to_string(),
            NonZeroU16::new(4242).unwrap(),
            "fixture-credential",
        )
        .await
        .unwrap();
        for input in ["first input", "structured output retry"] {
            let mut request = json!({"input": input, "cwd": "/host/path"});
            environment.bind_turn(&mut request);
            assert_eq!(
                request,
                json!({
                    "input": input,
                    "cwd": "/work",
                    "environments": [{"environmentId":"fixture-placement","cwd":"/work"}],
                }),
            );
        }
        server.await.unwrap();
    }
}
