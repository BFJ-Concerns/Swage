use std::os::unix::fs::FileTypeExt;

use swage_core::SandboxError;
use swage_protocol::sandbox::worker::{PrivateBridge, WorkerSettings, WorkerStartup};
use swage_tool::tool::Tool;
use tokio::net::UnixStream;

use super::{SandboxToolContext, serve_tools};
use crate::egress::{EgressBridge, listen_for_egress};
use crate::ipc::{agent::AgentConnection, transport::IpcTransport};

/// Start a leased tool worker from the supervisor's read-only record. Its unit
/// starts in the projected workspace with a private network namespace.
pub async fn run_leased_tool_worker(
    build_tools: impl FnOnce(&WorkerSettings, Option<EgressBridge>) -> Vec<Box<dyn Tool>>,
) -> Result<(), SandboxError> {
    let failed = |error: std::io::Error| SandboxError::SpawnFailed {
        message: format!("leased tool worker startup failed: {error}"),
    };
    let file = std::fs::File::open(WorkerStartup::PATH).map_err(failed)?;
    let startup: WorkerStartup =
        serde_json::from_reader(file).map_err(|error| failed(std::io::Error::other(error)))?;
    let mut egress = None;
    for bridge in startup.bridges {
        match bridge {
            PrivateBridge::EgressProxy => {
                let socket = bridge.worker_path();
                if !std::fs::symlink_metadata(&socket)
                    .map_err(failed)?
                    .file_type()
                    .is_socket()
                {
                    return Err(failed(std::io::Error::other(format!(
                        "expected a private socket at {}",
                        socket.display()
                    ))));
                }
                egress = Some(listen_for_egress(socket).map_err(failed)?);
            }
        }
    }
    let tools = build_tools(&startup.settings, egress);
    let ctx = SandboxToolContext {
        working_directory: std::env::current_dir().map_err(failed)?,
        tool_output_directory: startup.settings.tool_output_directory,
    };
    let stream = UnixStream::connect("/run/swage/worker.sock")
        .await
        .map_err(failed)?;
    serve_tools(AgentConnection::new(IpcTransport::new(stream)), tools, ctx).await
}
