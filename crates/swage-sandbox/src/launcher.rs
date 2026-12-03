//! Linux launch contract for a gateway that accepts operator pairing.
//!
//! The system service manager owns the installation's TCP listening socket.
//! It reserves the configured host and port before pairing, with port sharing
//! disabled, and retains the socket while the origin has paired clients,
//! including while the gateway is stopped, starting or being replaced. Every
//! address a paired hostname resolves to needs the same custody. Only the
//! gateway serves that origin, using its trusted UI bundle. The tool network
//! cannot bind or publish ports in the host network namespace.
//!
//! Foreground, detached, desktop and service starts all request the same
//! installation from the supervisor. Before activating operator bootstrap,
//! the gateway must route local tool execution through the provisioned tool
//! account. The supervisor verifies the installed worker unit, its effective
//! isolation and the gateway it launched. It passes a duplicate listener to
//! that gateway over their private Unix connection. Configuration under the
//! data root, an environment flag and the public health endpoint confer no
//! launch authority. A failed handoff keeps pairing disabled and the gateway
//! off the paired origin. Failure to place a tool fails the call in every preset.
//!
//! The supervisor prepares a private directory per placement under
//! `/run/swage-launch`. The system manager and trusted launcher alone can
//! replace its entries. `root` is a mounted filesystem view and `net` a
//! pinned network namespace with the turn's egress. The default tool network
//! has outbound connectivity. Tools use the git credential bridge. Routing
//! and bridges exclude operator control endpoints, including debugging ports.
//! Desktop IPC and the operator's session bus stay in the operator session.
//! The gateway-driven browser uses its own profile and private control channel.
//!
//! The view contains a trusted read-only runtime, a tool home, temporary
//! space and the turn's files at their granted access. The relaxed worker sees
//! its working directory at `/work`. An explicit data-root grant exposes
//! that tree at the granted access level. The operator credential store, CLI
//! pairings, browser and desktop profiles, and bootstrap and control sockets
//! belong outside the data root. The tool view excludes them and the code and
//! launch settings trusted to serve or replace the paired UI. The supervisor
//! projects grants from resolved, pinned filesystem objects and preserves
//! those exclusions across ancestor grants, aliases, nested mounts and writes.
//! Native file operations must use the same view, including recursive walks.
//!
//! The tool account is an unprivileged OS identity distinct from the gateway
//! and person, with no supplementary groups granting operator access. Each
//! process gets the tools' view, private processes and IPC, and only its own
//! environment and call descriptors. A per-turn sandbox further narrows this
//! placement. Relaxing it selects the same placement without that extra layer.
//!
//! The relaxed shell uses the existing sandbox-mode worker and tool IPC. The
//! supervisor binds `worker.sock` inside the private placement directory,
//! grants the tool account connect access to that socket, then starts the
//! root-owned system unit named by [`ToolPlacement::relaxed_worker_unit`]. The unit
//! mounts that endpoint at its worker-side name. The gateway takes one worker
//! connection and closes the call listener before dispatch. It uses the
//! existing Ready, tool call, cancellation and shutdown messages. The supervisor stops the unit and its descendants
//! before releasing the view and socket, including after startup failure.
//! Python and plugin workers take their own call transports into the same
//! placement. Only the supervisor may provision a view or start system units.

mod git;
pub mod managed;
pub use git::GitBridge;

use std::io;
use std::net::{SocketAddr, TcpListener};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixListener as StdUnixListener;
use std::path::PathBuf;

use serde_json::Value;
use swage_core::SandboxError;

use tokio::io::AsyncReadExt;
use tokio::net::{UnixListener, UnixStream};
use uuid::Uuid;

use crate::egress::EgressService;
use crate::ipc::{host::HostConnection, transport::IpcTransport};
use crate::{SandboxConfig, ToolCallResult};

mod descriptor;
mod placement;
pub mod supervisor;

pub use placement::PlacementClient;

/// The serving gateway's copy of the installation's reserved listener.
pub struct PairedOrigin(TcpListener);

impl PairedOrigin {
    /// Read a single listener offered on the supervisor's private connection.
    pub async fn receive_from_supervisor(
        supervisor: &UnixStream,
        expected: SocketAddr,
    ) -> io::Result<Self> {
        require_supervisor(supervisor)?;
        let listener = TcpListener::from(descriptor::receive(supervisor).await?);
        Self::from_supervisor(supervisor, listener, expected)
    }

    /// Receive the policy directory on the same authenticated generation
    /// connection that delivered the reserved HTTP listener.
    pub async fn receive_policy_directory(supervisor: &UnixStream) -> io::Result<std::fs::File> {
        require_supervisor(supervisor)?;
        let directory =
            std::fs::File::from(descriptor::receive_policy_directory(supervisor).await?);
        if !directory.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the supervisor's policy descriptor is not a directory",
            ));
        }
        Ok(directory)
    }

    /// Receive the keeper's second loopback reservation and paired secret.
    pub async fn receive_isolated_pairing(
        supervisor: &mut UnixStream,
    ) -> io::Result<(OwnedFd, String)> {
        require_supervisor(supervisor)?;
        let guard = descriptor::receive(supervisor).await?;
        let mut buffer = [0u8; 64];
        supervisor.read_exact(&mut buffer).await?;
        if !buffer.iter().all(u8::is_ascii_hexdigit) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid isolated pairing",
            ));
        }
        Ok((guard, String::from_utf8_lossy(&buffer).into_owned()))
    }

    /// Adopt the descriptor received from the authenticated supervisor. The
    /// expected address comes from its installation settings. Use the socket
    /// connected to the installation's protected supervisor endpoint and the
    /// descriptor received on that socket with SCM_RIGHTS and MSG_CMSG_CLOEXEC.
    pub fn from_supervisor(
        supervisor: &UnixStream,
        listener: TcpListener,
        expected: SocketAddr,
    ) -> io::Result<Self> {
        require_supervisor(supervisor)?;
        if listener.local_addr()? != expected
            || socket_option(&listener, libc::SO_ACCEPTCONN)? == 0
            || socket_option(&listener, libc::SO_REUSEPORT)? != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "paired origin requires the supervisor's exclusive installation listener",
            ));
        }
        listener.set_nonblocking(true)?;
        Ok(Self(listener))
    }

    /// Transfer this generation's copy to the HTTP server. The system manager
    /// retains its original throughout shutdown and replacement.
    pub fn into_listener(self) -> TcpListener {
        self.0
    }
}

fn require_supervisor(supervisor: &UnixStream) -> io::Result<()> {
    if supervisor.peer_cred()?.uid() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the launch supervisor must run as root",
        ));
    }
    Ok(())
}

fn socket_option(listener: &TcpListener, option: libc::c_int) -> io::Result<libc::c_int> {
    let mut value: libc::c_int = 0;
    let mut size = std::mem::size_of_val(&value) as libc::socklen_t;
    // SAFETY: these SOL_SOCKET options write one int into the supplied buffer.
    let result = unsafe {
        libc::getsockopt(
            listener.as_raw_fd(),
            libc::SOL_SOCKET,
            option,
            (&raw mut value).cast(),
            &raw mut size,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(value)
}

/// One supervisor-provisioned execution view. Its identifier is generated by
/// the supervisor. It never comes from tool arguments or grantable state.
pub struct ToolPlacement(Uuid);

impl ToolPlacement {
    /// Address the view provisioned for this launcher-issued identifier.
    pub fn new(id: Uuid) -> Self {
        Self(id)
    }

    pub fn id(&self) -> Uuid {
        self.0
    }

    /// The supervisor mounts root and net and binds worker.sock here before
    /// starting the unit. It keeps the directory private to the control plane.
    pub fn directory(&self) -> PathBuf {
        PathBuf::from("/run/swage-launch").join(self.0.to_string())
    }

    /// Installed from systemd/swage-relaxed-worker@.service. The system
    /// manager must support all its isolation directives (systemd 257+).
    pub fn relaxed_worker_unit(&self) -> String {
        format!("swage-relaxed-worker@{}.service", self.0)
    }

    pub fn codex_app_server_unit(&self) -> String {
        format!("swage-codex-app-server@{}.service", self.0)
    }

    /// Adopt a listener from the supervisor that provisioned this placement.
    ///
    /// The supervisor holds the placement while this control connection is
    /// open and stops its unit on disconnect. The listener is closed as soon
    /// as a worker connects, before the Ready exchange or any tool call.
    pub async fn receive_relaxed_worker(
        &self,
        supervisor: UnixStream,
        tool_uid: u32,
        config: &SandboxConfig,
    ) -> Result<RelaxedWorker, SandboxError> {
        self.receive_worker(supervisor, tool_uid, None, config, (None, None))
            .await
    }

    async fn receive_worker(
        &self,
        supervisor: UnixStream,
        tool_uid: u32,
        worker_pid: Option<std::num::NonZeroU32>,
        config: &SandboxConfig,
        bridges: (Option<placement::PlacementProxy>, Option<GitBridge>),
    ) -> Result<RelaxedWorker, SandboxError> {
        let (calls, egress, git) = tokio::time::timeout(
            config.tool_call_timeout,
            self.take_worker(&supervisor, tool_uid, bridges),
        )
        .await
        .map_err(|_| SandboxError::SpawnFailed {
            message: "timed out waiting for the supervisor's tool worker".into(),
        })?
        .map_err(|error| SandboxError::SpawnFailed {
            message: error.to_string(),
        })?;
        let pid = self
            .worker_pid(&calls, tool_uid)
            .map_err(|error| SandboxError::SpawnFailed {
                message: error.to_string(),
            })?;
        if worker_pid.is_some_and(|expected| expected.get() != pid) {
            return Err(SandboxError::SpawnFailed {
                message: "the call peer differs from the process the supervisor started".into(),
            });
        }
        let connection = HostConnection::new(IpcTransport::new(calls), config);
        let mut worker = RelaxedWorker::ready(connection, supervisor).await?;
        worker.egress = egress;
        worker.git = git;
        Ok(worker)
    }

    async fn take_worker(
        &self,
        supervisor: &UnixStream,
        tool_uid: u32,
        (proxy, git): (Option<placement::PlacementProxy>, Option<GitBridge>),
    ) -> io::Result<(UnixStream, Option<EgressService>, Option<git::GitService>)> {
        require_supervisor(supervisor)?;
        let listener = StdUnixListener::from(descriptor::receive(supervisor).await?);
        if listener.local_addr()?.as_pathname()
            != Some(self.directory().join("worker.sock").as_path())
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the worker listener belongs to a different placement",
            ));
        }
        listener.set_nonblocking(true)?;
        let listener = UnixListener::from_std(listener)?;
        let egress = if let Some(proxy) = proxy {
            let descriptor = descriptor::receive(supervisor).await?;
            Some(proxy.serve(descriptor, &self.directory())?)
        } else {
            None
        };
        let git = match git {
            Some(start) => Some(start(
                self.id(),
                tool_uid,
                self.receive_git_listener(supervisor).await?,
            )?),
            None => None,
        };
        let (stream, _) = listener.accept().await?;
        Ok((stream, egress, git))
    }

    /// Accept the worker side of this placement's private call channel.
    /// The expected UID comes from the supervisor's tool account lookup.
    /// Filesystem isolation of the per-placement socket distinguishes workers
    /// that share that account.
    pub fn worker_transport(&self, stream: UnixStream, tool_uid: u32) -> io::Result<IpcTransport> {
        self.worker_pid(&stream, tool_uid)?;
        Ok(IpcTransport::new(stream))
    }

    fn worker_pid(&self, stream: &UnixStream, tool_uid: u32) -> io::Result<u32> {
        let peer = stream.peer_cred()?;
        // SAFETY: geteuid takes no arguments and has no preconditions.
        let gateway_uid = unsafe { libc::geteuid() };
        if tool_uid == 0
            || tool_uid == gateway_uid
            || peer.uid() != tool_uid
            || stream.local_addr()?.as_pathname() != Some(&self.directory().join("worker.sock"))
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "tool worker must connect as the installation's separate tool account",
            ));
        }
        peer.pid()
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|pid| *pid != 0)
            .ok_or_else(|| io::Error::other("worker PID unavailable on the call socket"))
    }
}

/// A ready worker and its lease on the system supervisor.
pub struct RelaxedWorker {
    connection: HostConnection,
    supervisor: Option<UnixStream>,
    egress: Option<EgressService>,
    git: Option<git::GitService>,
}

impl RelaxedWorker {
    async fn ready(
        mut connection: HostConnection,
        mut supervisor: UnixStream,
    ) -> Result<Self, SandboxError> {
        let mut control = [0; 1];
        tokio::select! {
            biased;
            _ = supervisor.read(&mut control) => return Err(supervisor_lease_lost()),
            result = connection.wait_for_ready() => result?,
        }
        Ok(Self {
            connection,
            supervisor: Some(supervisor),
            egress: None,
            git: None,
        })
    }

    /// Run one call through the existing tool IPC.
    pub async fn execute(
        &mut self,
        tool: &str,
        arguments: Value,
    ) -> Result<ToolCallResult, SandboxError> {
        // The in-flight call owns the lease. Dropping a cancelled call
        // releases its placement instead of reusing a worker with a pending
        // reply.
        let mut supervisor = self.supervisor.take().ok_or_else(supervisor_lease_lost)?;
        let egress = self.egress.take();
        let git = self.git.take();
        let mut control = [0; 1];
        let result = tokio::select! {
            biased;
            _ = supervisor.read(&mut control) => return Err(supervisor_lease_lost()),
            result = self.connection.send_tool_call(tool, arguments) => result?,
        };
        self.supervisor = Some(supervisor);
        self.egress = egress;
        self.git = git;
        Ok(ToolCallResult {
            output: result.output,
            duration_ms: result.duration_ms,
            error: result.error,
        })
    }

    /// Request a graceful stop, then release the supervisor's lease.
    pub async fn shutdown(mut self) -> Result<(), SandboxError> {
        if self.supervisor.is_some() {
            self.connection.send_shutdown().await?;
        }
        Ok(())
    }
}

fn supervisor_lease_lost() -> SandboxError {
    SandboxError::Unavailable {
        message: "the supervisor no longer holds the tool placement".into(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::ipc::agent::AgentConnection;

    #[tokio::test]
    async fn a_worker_keeps_its_lease_through_ready_call_and_shutdown() {
        let config = SandboxConfig::builder()
            .working_directory("/work")
            .tool_call_timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let (host, agent) = UnixStream::pair().unwrap();
        let (lease, supervisor) = UnixStream::pair().unwrap();
        let worker = tokio::spawn(async move {
            use crate::ipc::message::IpcMessage;

            let mut agent = AgentConnection::new(IpcTransport::new(agent));
            agent.send_ready().await.unwrap();
            let IpcMessage::ToolCallRequest {
                request_id,
                tool_name,
                parameters,
            } = agent.receive_message().await.unwrap()
            else {
                panic!("expected a tool call");
            };
            assert_eq!(tool_name, "shell");
            agent
                .send_tool_result(request_id, parameters, 1, None)
                .await
                .unwrap();
            assert!(matches!(
                agent.receive_message().await.unwrap(),
                IpcMessage::Shutdown
            ));
            agent.send_shutdown_ack().await.unwrap();
        });

        let mut client =
            RelaxedWorker::ready(HostConnection::new(IpcTransport::new(host), &config), lease)
                .await
                .unwrap();
        let args = serde_json::json!({"command":"pwd"});
        assert_eq!(
            client.execute("shell", args.clone()).await.unwrap().output,
            args
        );
        let mut byte = [0; 1];
        assert_eq!(
            supervisor.try_read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        client.shutdown().await.unwrap();
        worker.await.unwrap();
        supervisor.readable().await.unwrap();
        assert_eq!(supervisor.try_read(&mut byte).unwrap(), 0);
    }

    #[tokio::test]
    async fn a_worker_refuses_a_call_after_its_supervisor_disconnects() {
        let config = SandboxConfig::builder()
            .working_directory("/work")
            .tool_call_timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let (host, agent) = UnixStream::pair().unwrap();
        let (lease, supervisor) = UnixStream::pair().unwrap();
        let mut agent = AgentConnection::new(IpcTransport::new(agent));
        agent.send_ready().await.unwrap();
        let mut worker =
            RelaxedWorker::ready(HostConnection::new(IpcTransport::new(host), &config), lease)
                .await
                .unwrap();

        drop(supervisor);
        worker
            .supervisor
            .as_ref()
            .unwrap()
            .readable()
            .await
            .unwrap();
        let result = worker.execute("shell", Value::Null).await;
        assert!(matches!(result, Err(SandboxError::Unavailable { .. })));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), agent.receive_message())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn cancelling_a_call_releases_its_placement() {
        use crate::ipc::message::IpcMessage;

        let config = SandboxConfig::builder()
            .working_directory("/work")
            .build()
            .unwrap();
        let (host, agent) = UnixStream::pair().unwrap();
        let (lease, mut supervisor) = UnixStream::pair().unwrap();
        let mut agent = AgentConnection::new(IpcTransport::new(agent));
        agent.send_ready().await.unwrap();
        let mut worker =
            RelaxedWorker::ready(HostConnection::new(IpcTransport::new(host), &config), lease)
                .await
                .unwrap();

        {
            let call = worker.execute("shell", Value::Null);
            tokio::pin!(call);
            tokio::select! {
                request = agent.receive_message() => {
                    assert!(matches!(request.unwrap(), IpcMessage::ToolCallRequest { .. }));
                }
                result = &mut call => panic!("call finished without a reply: {result:?}"),
            }
        }
        let mut control = [0; 1];
        assert_eq!(supervisor.read(&mut control).await.unwrap(), 0);
        assert!(matches!(
            worker.execute("shell", Value::Null).await,
            Err(SandboxError::Unavailable { .. })
        ));
    }

    #[tokio::test]
    async fn an_unprivileged_supervisor_cannot_offer_the_gateway_origin() {
        // SAFETY: geteuid takes no arguments and has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let (_peer, gateway) = UnixStream::pair().unwrap();
        let addr = "127.0.0.1:9123".parse().unwrap();
        let Err(error) = PairedOrigin::receive_from_supervisor(&gateway, addr).await else {
            panic!("unprivileged launcher received authority");
        };
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
