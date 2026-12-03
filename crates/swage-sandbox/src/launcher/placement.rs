//! Placement requests over the installation's private supervisor socket.

use std::io;
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Serialize, de::DeserializeOwned};
use swage_core::SandboxError;
use swage_protocol::client::settings::SandboxNetwork;
use swage_protocol::sandbox::placement::{
    MAX_FRAME_BYTES, PlacementReply, PlacementRequest, PlacementWorker,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

use super::managed::ManagedProcess;
use super::{GitBridge, RelaxedWorker, ToolPlacement, require_supervisor};
use crate::egress::EgressService;
use crate::{EgressSetup, SandboxConfig};

/// The gateway's connection to the installation's placement service.
#[derive(Debug, Clone)]
pub struct PlacementClient {
    socket: PathBuf,
    control_aliases: Arc<[IpAddr]>,
}

pub(super) struct PlacementProxy {
    setup: EgressSetup,
    excluded: Arc<[IpAddr]>,
}

impl PlacementProxy {
    pub(super) fn serve(self, descriptor: OwnedFd, directory: &Path) -> io::Result<EgressService> {
        EgressService::for_placement(descriptor, directory, self.setup, self.excluded)
    }
}

impl PlacementClient {
    pub fn new(socket: &Path, control_aliases: Arc<[IpAddr]>) -> io::Result<Self> {
        if !socket.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the placement supervisor requires an absolute socket path",
            ));
        }
        Ok(Self {
            socket: socket.to_path_buf(),
            control_aliases,
        })
    }

    /// Check the launch endpoint before accepting requests at the paired
    /// origin. It has no authority until its OS peer has been verified.
    pub async fn verify(&self) -> io::Result<()> {
        let supervisor = UnixStream::connect(&self.socket).await?;
        require_supervisor(&supervisor)
    }

    /// Acquire the view and worker as one lease. Each acquire opens a fresh
    /// connection, so cancelling any wait also cancels the placement.
    pub async fn acquire_tool(
        &self,
        request: &PlacementRequest,
        config: &SandboxConfig,
        egress: Option<EgressSetup>,
        git: Option<GitBridge>,
    ) -> Result<RelaxedWorker, SandboxError> {
        if !matches!(request.worker, PlacementWorker::Tool) {
            return Err(SandboxError::Unavailable {
                message: "this transport serves tool IPC workers".into(),
            });
        }
        require_git_handoff(request, &git).map_err(|error| SandboxError::SpawnFailed {
            message: error.to_string(),
        })?;
        let (placement, supervisor, tool_uid, worker_pid, proxy) = self
            .request(request, egress)
            .await
            .map_err(|error| SandboxError::SpawnFailed {
                message: error.to_string(),
            })?;
        placement
            .receive_worker(supervisor, tool_uid, Some(worker_pid), config, (proxy, git))
            .await
    }

    /// Acquire a supervisor-owned Python or plugin process. Its caller
    /// completes the runtime's own Ready exchange on the adopted socket.
    pub async fn acquire_process(
        &self,
        request: &PlacementRequest,
        egress: Option<EgressSetup>,
        git: Option<GitBridge>,
    ) -> io::Result<ManagedProcess> {
        if matches!(
            request.worker,
            PlacementWorker::Tool | PlacementWorker::CodexExecutor { .. }
        ) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a runtime process is required",
            ));
        }
        self.acquire_managed(request, egress, git)
            .await
            .map(|(process, _)| process)
    }

    pub async fn acquire_codex_executor(
        &self,
        request: &PlacementRequest,
        egress: Option<EgressSetup>,
        git: Option<GitBridge>,
    ) -> io::Result<(ManagedProcess, tokio::net::TcpListener)> {
        if !matches!(request.worker, PlacementWorker::CodexExecutor { .. }) {
            return Err(io::Error::other(
                "the Codex relay requires an executor placement",
            ));
        }
        let (process, relay) = self.acquire_managed(request, egress, git).await?;
        let relay = relay.ok_or_else(|| io::Error::other("the Codex relay is missing"))?;
        Ok((process, relay))
    }

    async fn acquire_managed(
        &self,
        request: &PlacementRequest,
        egress: Option<EgressSetup>,
        git: Option<GitBridge>,
    ) -> io::Result<(ManagedProcess, Option<tokio::net::TcpListener>)> {
        require_git_handoff(request, &git)?;
        let acquire = async {
            let (placement, supervisor, tool_uid, worker_pid, proxy) =
                self.request(request, egress).await?;
            let (calls, proxy, git) = placement
                .take_worker(&supervisor, tool_uid, (proxy, git))
                .await?;
            let relay = if matches!(request.worker, PlacementWorker::CodexExecutor { .. }) {
                let relay = std::net::TcpListener::from(
                    super::descriptor::receive_codex_relay(&supervisor).await?,
                );
                if !relay.local_addr()?.ip().is_loopback()
                    || super::socket_option(&relay, libc::SO_ACCEPTCONN)? == 0
                {
                    return Err(io::Error::other(
                        "the Codex relay is not a loopback listener",
                    ));
                }
                relay.set_nonblocking(true)?;
                Some(tokio::net::TcpListener::from_std(relay)?)
            } else {
                None
            };
            let mut process =
                placement.managed_process(supervisor, calls, tool_uid, worker_pid, proxy)?;
            process.lease.retain_git(git);
            Ok((process, relay))
        };
        tokio::time::timeout(Duration::from_secs(30), acquire)
            .await
            .map_err(io::Error::other)?
    }

    async fn request(
        &self,
        request: &PlacementRequest,
        egress: Option<EgressSetup>,
    ) -> io::Result<(
        ToolPlacement,
        UnixStream,
        u32,
        NonZeroU32,
        Option<PlacementProxy>,
    )> {
        let proxy = match (request.network, egress) {
            (SandboxNetwork::Proxy, Some(setup)) => Some(PlacementProxy {
                setup,
                excluded: Arc::clone(&self.control_aliases),
            }),
            (SandboxNetwork::Proxy, None) => {
                return Err(io::Error::other(
                    "a proxy placement requires the turn's egress policy",
                ));
            }
            _ => None,
        };
        let prepare = async {
            let mut supervisor = UnixStream::connect(&self.socket).await?;
            require_supervisor(&supervisor)?;
            write_frame(&mut supervisor, request).await?;
            let reply = read_frame(&mut supervisor).await?;
            Ok::<_, io::Error>((supervisor, reply))
        };
        let (supervisor, reply) = tokio::time::timeout(Duration::from_secs(30), prepare)
            .await
            .map_err(io::Error::other)??;
        match reply {
            PlacementReply::Placed {
                placement_id,
                tool_uid,
                worker_pid,
            } => Ok((
                ToolPlacement::new(placement_id),
                supervisor,
                tool_uid,
                worker_pid,
                proxy,
            )),
            PlacementReply::Refused { reason } => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("tool placement refused: {reason}"),
            )),
        }
    }
}

fn require_git_handoff(request: &PlacementRequest, git: &Option<GitBridge>) -> io::Result<()> {
    if request.git.is_some() != git.is_some() {
        return Err(io::Error::other(
            "the Git listener requires a lease-owned broker",
        ));
    }
    Ok(())
}

pub(super) async fn read_frame<T: DeserializeOwned>(stream: &mut UnixStream) -> io::Result<T> {
    let length = stream.read_u32().await?;
    if length > MAX_FRAME_BYTES || length == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "placement frame length is outside the permitted range",
        ));
    }
    let mut payload = vec![0; length as usize];
    // Avoid buffered reads so the SCM_RIGHTS byte stays on the socket.
    stream.read_exact(&mut payload).await?;
    serde_json::from_slice(&payload).map_err(io::Error::other)
}

pub(super) async fn write_frame<T: Serialize>(
    stream: &mut UnixStream,
    message: &T,
) -> io::Result<()> {
    let payload = serde_json::to_vec(message).map_err(io::Error::other)?;
    let length = u32::try_from(payload.len()).map_err(io::Error::other)?;
    if length > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "placement frame exceeds the permitted length",
        ));
    }
    stream.write_u32(length).await?;
    stream.write_all(&payload).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_protocol::client::{question::LocationAccess, settings::SandboxNetwork};
    use swage_protocol::sandbox::placement::{PlacementGrant, PlacementWorker};

    #[tokio::test]
    async fn the_placement_frame_leaves_the_next_byte_for_the_descriptor_receiver() {
        let (mut gateway, mut supervisor) = UnixStream::pair().unwrap();
        let request = PlacementRequest {
            git: None,
            worker: PlacementWorker::Tool,
            working_directory: "/srv/project".into(),
            grants: vec![PlacementGrant {
                path: "/srv/project".into(),
                access: LocationAccess::Write,
            }],
            network: SandboxNetwork::Open,
            settings: swage_protocol::sandbox::worker::WorkerSettings::from_turn(
                &Default::default(),
                None,
            ),
        };
        write_frame(&mut gateway, &request).await.unwrap();
        gateway.write_u8(b'L').await.unwrap();
        let got: PlacementRequest = read_frame(&mut supervisor).await.unwrap();
        assert_eq!(got.working_directory, request.working_directory);
        assert_eq!(got.grants[0].access, LocationAccess::Write);
        assert_eq!(supervisor.read_u8().await.unwrap(), b'L');
    }

    #[tokio::test]
    async fn a_large_placement_frame_is_refused_on_its_header() {
        let (mut gateway, mut supervisor) = UnixStream::pair().unwrap();
        gateway.write_u32(MAX_FRAME_BYTES + 1).await.unwrap();
        assert_eq!(
            read_frame::<PlacementRequest>(&mut supervisor)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }
}
