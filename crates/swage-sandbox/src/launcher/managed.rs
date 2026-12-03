//! A Python or plugin process acquired under the current session's placement.

use std::io;
use std::num::NonZeroU32;

use async_trait::async_trait;
use swage_protocol::sandbox::placement::MAX_FRAME_BYTES;
pub use swage_protocol::sandbox::placement::{PlacementWorker, ProcessExit};
pub use swage_protocol::sandbox::worker::WorkerStartup;
use tokio::io::{AsyncReadExt, AsyncWriteExt, Take};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use uuid::Uuid;

use super::{ToolPlacement, require_supervisor};
use crate::egress::EgressService;

/// Bound to the effective grants, network policy and private services for
/// this placement. Acquire owns partial resources until it returns a handle.
/// Dropping the acquire future releases a placement still starting up.
#[async_trait]
pub trait ProcessPlacement: Send + Sync {
    async fn acquire(&self, program: PlacementWorker) -> io::Result<ManagedProcess>;
}

/// The runtime supplies its existing codec for the authenticated call stream.
/// Keep the lease through Ready and all calls. Race protocol work against
/// wait_for_exit, including while waiting for nested calls.
pub struct ManagedProcess<T = UnixStream> {
    pub calls: T,
    pub lease: ProcessLease,
}

impl ToolPlacement {
    /// Adopt the accepted stream and the control connection on which this
    /// placement and tool UID were supplied. All descriptor handoffs on the
    /// control connection must be complete.
    pub fn managed_process(
        &self,
        control: UnixStream,
        calls: UnixStream,
        tool_uid: u32,
        worker_pid: NonZeroU32,
        egress: Option<EgressService>,
    ) -> io::Result<ManagedProcess> {
        require_supervisor(&control)?;
        if self.worker_pid(&calls, tool_uid)? != worker_pid.get() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the call peer differs from the process the supervisor started",
            ));
        }
        let (report, release) = control.into_split();
        Ok(ManagedProcess {
            calls,
            lease: ProcessLease {
                placement_id: self.0,
                pid: worker_pid,
                release,
                report: report.take(u64::from(MAX_FRAME_BYTES) + 1),
                bytes: Vec::new(),
                _egress: egress,
                _git: None,
            },
        })
    }
}

/// Sole owner of the placement. Dropping it closes the control connection,
/// even if a runtime reader still holds the separate call socket.
pub struct ProcessLease {
    placement_id: Uuid,
    pid: NonZeroU32,
    release: OwnedWriteHalf,
    report: Take<OwnedReadHalf>,
    bytes: Vec<u8>,
    _egress: Option<EgressService>,
    _git: Option<super::git::GitService>,
}

impl ProcessLease {
    pub(super) fn retain_git(&mut self, service: Option<super::git::GitService>) {
        self._git = service;
    }

    pub fn placement_id(&self) -> Uuid {
        self.placement_id
    }

    /// Kernel-reported call peer, for observation only. The supervisor
    /// retains authority to stop the cgroup through PID reuse.
    pub fn pid(&self) -> u32 {
        self.pid.get()
    }

    /// Cancel-safe across select and timeout. Only the supervisor can
    /// confirm exit. A closed call socket supplies no exit status.
    pub async fn wait_for_exit(&mut self) -> io::Result<ProcessExit> {
        while self.report.read_buf(&mut self.bytes).await? != 0 {}
        if self.bytes.len() > MAX_FRAME_BYTES as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized worker exit report",
            ));
        }
        if self.bytes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "supervisor disconnected without a worker exit report",
            ));
        }
        serde_json::from_slice(&self.bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    /// Request cgroup cleanup by closing the gateway's write half. A caller
    /// needing confirmation can wait for the supervisor even after release.
    pub async fn cancel(mut self) -> io::Result<ProcessExit> {
        self.release.shutdown().await?;
        self.wait_for_exit().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelling_releases_the_write_half_and_waits_for_the_exit_report() {
        let (gateway, mut supervisor) = UnixStream::pair().unwrap();
        let (report, release) = gateway.into_split();
        let lease = ProcessLease {
            placement_id: Uuid::nil(),
            pid: NonZeroU32::MIN,
            release,
            report: report.take(u64::from(MAX_FRAME_BYTES) + 1),
            bytes: Vec::new(),
            _egress: None,
            _git: None,
        };
        let monitor = tokio::spawn(async move {
            assert_eq!(supervisor.read(&mut [0; 1]).await.unwrap(), 0);
            supervisor
                .write_all(br#"{"exited":{"code":7}}"#)
                .await
                .unwrap();
            supervisor.shutdown().await.unwrap();
        });
        assert!(matches!(
            lease.cancel().await.unwrap(),
            ProcessExit::Exited { code: 7 }
        ));
        monitor.await.unwrap();
    }
}
