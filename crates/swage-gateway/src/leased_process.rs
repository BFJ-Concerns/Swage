//! Exec the selected program in the supervisor's worker unit.

use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use swage_protocol::plugin::PLUGIN_SOCKET_ENV;
use swage_protocol::sandbox::placement::PlacementWorker;
use swage_protocol::sandbox::worker::{PrivateBridge, WorkerStartup};
use swage_sandbox::egress::EgressBridge;
use tokio::io::{AsyncBufReadExt, BufReader};

pub async fn exec(startup: WorkerStartup) -> io::Error {
    let egress = if startup.bridges.contains(&PrivateBridge::EgressProxy) {
        match open_bridge().await {
            Ok(bridge) => Some(bridge),
            Err(error) => return error,
        }
    } else {
        None
    };
    let bridge = egress.as_ref().map(|(_, bridge)| bridge.clone());
    // Keep the helper until exec succeeds. It remains in the unit's cgroup
    // and retains the private bridge after the program replaces this process.
    match startup.program {
        PlacementWorker::Python { runtime } => {
            swage_python::worker_host::leased::exec_program(runtime.as_deref(), bridge)
        }
        PlacementWorker::Plugin { name, revision } => match plugin_command(&name, revision, bridge)
        {
            Ok(mut command) => command.exec(),
            Err(error) => error,
        },
        PlacementWorker::CodexAppServer => {
            swage_codex::protected::exec_app_server(Path::new(WorkerStartup::CALL_SOCKET))
        }
        PlacementWorker::CodexExecutor { .. } => swage_codex::protected::exec_workspace_executor(
            Path::new(WorkerStartup::CALL_SOCKET),
            bridge,
        ),
        PlacementWorker::Tool => io::Error::other("expected a leased runtime process"),
    }
}

fn plugin_command(name: &str, revision: u32, bridge: Option<EgressBridge>) -> io::Result<Command> {
    let root = Path::new(WorkerStartup::PLUGIN_DIRECTORY);
    let package = swage_plugin::read_package(root).map_err(io::Error::other)?;
    if package.manifest.name != name {
        return Err(io::Error::other(
            "the mounted package differs from the selected plugin",
        ));
    }
    let spec = swage_plugin::ProcessSpec::new(&package.manifest, root, revision)
        .ok_or_else(|| io::Error::other("the selected package has no process"))?;
    let executable = spec.command.canonicalize()?;
    if !executable.starts_with(root) {
        return Err(io::Error::other(
            "the plugin executable is outside its installed package",
        ));
    }
    let mut command = Command::new(&executable);
    command
        .args(spec.args)
        .current_dir(executable.parent().unwrap_or(root))
        .env(PLUGIN_SOCKET_ENV, WorkerStartup::CALL_SOCKET)
        .stdin(Stdio::null());
    if let Some(bridge) = bridge {
        command.envs(bridge.environment());
    }
    Ok(command)
}

async fn open_bridge() -> io::Result<(tokio::process::Child, EgressBridge)> {
    let mut child = tokio::process::Command::new(std::env::current_exe()?)
        .arg("--leased-egress-helper")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing bridge address pipe"))?;
    let mut line = String::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        BufReader::new(stdout).read_line(&mut line),
    )
    .await
    .map_err(io::Error::other)??;
    let address = line.trim().parse().map_err(io::Error::other)?;
    Ok((child, EgressBridge { address }))
}
