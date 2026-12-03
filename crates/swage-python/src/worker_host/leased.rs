//! Adopt a Python call channel from the supervisor that owns the process.

use std::time::Duration;

use swage_config::model::PythonExecuteToolConfig;
use swage_sandbox::launcher::managed::{ManagedProcess, PlacementWorker, ProcessPlacement};

use super::{PythonWorkerError, WorkerTransport};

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
