//! Supervisor-owned resources for a gateway that can issue operator pairings.
//! The installation or isolated launcher prepares these before spawning the
//! gateway. See `systemd/first-run-resources.md` for both producers.

use std::fs::File;
use std::io;
use std::net::TcpListener;
use std::sync::Arc;

use tokio::net::UnixListener;

use crate::launcher::supervisor::{GatewayGeneration, RegisteredToolWorker};

pub struct FirstRunResources {
    workers: Arc<RegisteredToolWorker>,
    origin: Arc<TcpListener>,
    policy_directory: File,
}

impl FirstRunResources {
    /// Accept the launcher's copy of the reserved listener, its pinned
    /// installation policy directory and its verified worker registration.
    /// Their provenance is established by the launcher before this call.
    pub fn new(
        workers: RegisteredToolWorker,
        origin: TcpListener,
        policy_directory: File,
    ) -> io::Result<Self> {
        if workers.open_network.is_none() {
            return Err(io::Error::other("tool placements need an outbound route"));
        }
        Ok(Self {
            workers: Arc::new(workers),
            origin: Arc::new(origin),
            policy_directory,
        })
    }

    /// Serve the child the supervisor just spawned. Each generation gets a
    /// duplicate of the same listener and policy directory after peer checks.
    pub async fn serve_generation(
        &self,
        child_pid: u32,
        origins: UnixListener,
        placements: UnixListener,
    ) -> io::Result<()> {
        let gateway = GatewayGeneration::new(child_pid, self.workers.ids.operator_uid)?
            .with_policy_directory(self.policy_directory.try_clone()?)?;
        Arc::clone(&self.workers)
            .serve_generation(
                Arc::new(gateway),
                Arc::clone(&self.origin),
                origins,
                placements,
            )
            .await
    }
}
