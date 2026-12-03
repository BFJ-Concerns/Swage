use std::io::{self, Write};
use std::os::unix::fs::FileTypeExt;

use swage_core::SandboxError;
use swage_protocol::client::question::LocationAccess;
use swage_protocol::sandbox::worker::{PrivateBridge, WorkerSettings, WorkerStartup};
use swage_tool::context::{SerializableToolContext, ToolOutputLocation};
use swage_tool::tool::Tool;
use tokio::net::UnixStream;

use super::serve_tools;
use crate::egress::{EgressBridge, listen_for_egress};
use crate::ipc::{agent::AgentConnection, transport::IpcTransport};

/// Start a leased tool worker from the supervisor's read-only record. Its unit
/// starts in the projected workspace with a private network namespace.
pub async fn run_leased_tool_worker(
    startup: WorkerStartup,
    build_tools: impl FnOnce(&WorkerSettings, Option<EgressBridge>) -> Vec<Box<dyn Tool>>,
) -> Result<(), SandboxError> {
    let failed = |error: std::io::Error| SandboxError::SpawnFailed {
        message: format!("leased tool worker startup failed: {error}"),
    };
    let mut egress = None;
    for bridge in startup.bridges {
        match bridge {
            PrivateBridge::EgressProxy => {
                let socket = bridge.worker_path();
                egress = Some(bridge_at(socket).map_err(failed)?);
            }
            PrivateBridge::Git => {
                if !std::fs::symlink_metadata(bridge.worker_path())
                    .map_err(failed)?
                    .file_type()
                    .is_socket()
                {
                    return Err(failed(io::Error::other("expected a private Git socket")));
                }
            }
        }
    }
    let tools = build_tools(&startup.settings, egress);
    let (allowed_paths, read_granted_paths) = startup
        .grants
        .into_iter()
        .partition::<Vec<_>, _>(|grant| grant.access == LocationAccess::Write);
    let ctx = SerializableToolContext {
        agent_id: "sandbox".into(),
        session_id: "sandbox".into(),
        working_directory: startup.working_directory,
        allowed_paths: allowed_paths.into_iter().map(|grant| grant.path).collect(),
        read_granted_paths: read_granted_paths
            .into_iter()
            .map(|grant| grant.path)
            .collect(),
        tool_output_directory: startup
            .settings
            .tool_output_directory
            .map(|directory| ToolOutputLocation { directory }),
        user_info: None,
        call_id: None,
        turn_id: None,
    };
    let stream = UnixStream::connect("/run/swage/worker.sock")
        .await
        .map_err(failed)?;
    serve_tools(AgentConnection::new(IpcTransport::new(stream)), tools, ctx).await
}

pub fn read_worker_startup() -> std::io::Result<WorkerStartup> {
    let file = std::fs::File::open(WorkerStartup::PATH)?;
    serde_json::from_reader(file).map_err(std::io::Error::other)
}

/// Keep the proxy bridge alive across the launched program's exec. The unit
/// stops this helper with the rest of the placement's cgroup.
pub async fn run_leased_egress_helper() -> io::Result<()> {
    let bridge = bridge_at(PrivateBridge::EgressProxy.worker_path())?;
    {
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "{}", bridge.address)?;
        stdout.flush()?;
    }
    std::future::pending().await
}

fn bridge_at(socket: std::path::PathBuf) -> io::Result<EgressBridge> {
    if !std::fs::symlink_metadata(&socket)?.file_type().is_socket() {
        return Err(io::Error::other(format!(
            "expected a private socket at {}",
            socket.display()
        )));
    }
    listen_for_egress(socket)
}
