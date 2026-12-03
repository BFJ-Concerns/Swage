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
pub fn exec_app_server(call_socket: &Path) -> io::Result<()> {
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
pub fn exec_workspace_executor(call_socket: &Path) -> io::Result<()> {
    let mut command = Command::new(Path::new(RUNTIME).join("bin/codex-exec-server"));
    command
        .args(["--listen", "stdio://"])
        .env_clear()
        .env("HOME", "/home/tool")
        .env("PATH", "/usr/bin:/bin")
        .current_dir("/work");
    exec_on_socket(command, call_socket)
}

fn exec_on_socket(mut command: Command, call_socket: &Path) -> io::Result<()> {
    let stream = UnixStream::connect(call_socket)?;
    command
        .stdin(Stdio::from(OwnedFd::from(stream.try_clone()?)))
        .stdout(Stdio::from(OwnedFd::from(stream)))
        .stderr(Stdio::null());
    Err(command.exec())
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
            .await?;
        Ok(Self { id: placement_id })
    }

    /// Bind turn/start to this lease before recording and sending the request.
    pub fn bind_turn(&self, params: &mut Value) {
        params["environments"] = json!([{"environmentId": self.id, "cwd": "/work"}]);
        params["cwd"] = json!("/work");
    }
}
