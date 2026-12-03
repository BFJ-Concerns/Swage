//! Adopt a Python call channel from the supervisor that owns the process.

use std::io::{self, Seek, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use swage_config::model::PythonExecuteToolConfig;
use swage_sandbox::launcher::managed::{
    ManagedProcess, PlacementWorker, ProcessPlacement, WorkerStartup,
};

use super::{PythonWorkerError, WorkerTransport};

/// Replace the unit's entry point with the installed interpreter while
/// preserving the PID the supervisor registered.
pub fn exec_program(
    runtime: Option<&Path>,
    bridge: Option<swage_sandbox::egress::EgressBridge>,
) -> io::Error {
    fn command(
        runtime: Option<&Path>,
        bridge: Option<swage_sandbox::egress::EgressBridge>,
    ) -> io::Result<Command> {
        let runtime = super::ResolvedPythonRuntime::resolve_leased(
            runtime.unwrap_or_else(|| Path::new("/usr/bin/python3")),
        )
        .map_err(io::Error::other)?;
        let mut bootstrap = tempfile::tempfile()?;
        bootstrap.write_all(super::BOOTSTRAP_SCRIPT.as_bytes())?;
        bootstrap.rewind()?;
        let mut command = Command::new(&runtime.executable_path);
        command
            .args(super::worker_python_startup_args(&runtime))
            .envs(&runtime.environment)
            .env("SWAGE_PYTHON_WORKER_SOCKET", WorkerStartup::CALL_SOCKET)
            .stdin(Stdio::from(bootstrap));
        if let Some(bridge) = bridge {
            command.envs(bridge.environment());
        }
        Ok(command)
    }
    match command(runtime, bridge) {
        Ok(mut command) => command.exec(),
        Err(error) => error,
    }
}

/// Ask for the installed bootstrap and the configured interpreter. The
/// supervisor supplies the call peer's PID and the placement's identity
/// through the returned lease. Dropping this future during startup releases
/// that lease, including when the deadline expires partway through Ready.
pub async fn acquire(
    placement: &dyn ProcessPlacement,
    config: &PythonExecuteToolConfig,
) -> Result<ManagedProcess<WorkerTransport>, PythonWorkerError> {
    let timeout = Duration::from_secs(config.startup_timeout_secs);
    let start = async {
        let ManagedProcess { calls, mut lease } = placement
            .acquire(PlacementWorker::Python {
                runtime: config.runtime_path.as_ref().map(Into::into),
            })
            .await
            .map_err(|error| PythonWorkerError::SpawnFailed(error.to_string()))?;
        let mut calls = WorkerTransport::new(calls);
        tokio::select! {
            biased;
            exit = lease.wait_for_exit() => {
                let status = exit.map_err(|error| PythonWorkerError::SpawnFailed(error.to_string()))?;
                Err(PythonWorkerError::SpawnFailed(format!("worker ended before Ready: {status:?}")))
            }
            ready = calls.wait_for_ready(timeout) => {
                ready?;
                Ok(ManagedProcess { calls, lease })
            }
        }
    };
    tokio::time::timeout(timeout, start)
        .await
        .map_err(|_| PythonWorkerError::StartupTimeout(config.startup_timeout_secs))?
}
