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

pub mod managed;

use std::io;
use std::net::{SocketAddr, TcpListener};
use std::os::fd::AsRawFd;
use std::path::PathBuf;

use tokio::net::UnixStream;
use uuid::Uuid;

use crate::ipc::transport::IpcTransport;

/// The serving gateway's copy of the installation's reserved listener.
pub struct PairedOrigin(TcpListener);

impl PairedOrigin {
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
