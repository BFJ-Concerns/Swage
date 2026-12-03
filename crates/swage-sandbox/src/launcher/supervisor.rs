//! Server side of the private placement handoff.

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::net::TcpListener;
use std::num::NonZeroU32;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;

use swage_protocol::client::settings::SandboxNetwork;
use swage_protocol::sandbox::placement::{PlacementReply, PlacementRequest, PlacementWorker};
use swage_protocol::sandbox::worker::PrivateBridge;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinSet;

use super::ToolPlacement;
use super::descriptor;
use super::placement::{read_frame, write_frame};

mod codex;
mod network;
mod view;
mod worker;

pub use codex::CodexPlacement;
use network::PlacementNetwork;
pub use network::{OpenToolNetwork, ToolSubnets};
pub use view::{ManagedExport, PlacementExports, RegisteredExport, RegisteredView, WorkerIdMap};
use worker::WorkerProcess;
pub use worker::{ToolUnit, start_tool_unit, verify_worker_unit};

/// Installation-owned inputs for a worker whose grants are independent
/// registered exports.
pub struct RegisteredToolWorker {
    pub exports: PlacementExports,
    pub runtime: PathBuf,
    pub plugins: PathBuf,
    pub ids: WorkerIdMap,
    pub open_network: Option<Arc<OpenToolNetwork>>,
    pub codex: Option<Arc<CodexPlacement>>,
    pub isolated: bool,
}

impl RegisteredToolWorker {
    /// Serve both supervisor endpoints for one installed gateway generation.
    /// When the process exits, close its leases before returning.
    pub async fn serve_generation(
        self: Arc<Self>,
        gateway: Arc<GatewayGeneration>,
        origin: Arc<TcpListener>,
        origins: UnixListener,
        placements: UnixListener,
    ) -> io::Result<()> {
        let exit = tokio::io::unix::AsyncFd::new(gateway.process.try_clone()?)?;
        let mut calls = JoinSet::new();
        let result = loop {
            tokio::select! {
                status = exit.readable() => break status.map(|_| ()),
                peer = origins.accept() => {
                    let (mut peer, _) = match peer {
                        Ok(peer) => peer,
                        Err(error) => break Err(error),
                    };
                    let gateway = Arc::clone(&gateway);
                    let origin = Arc::clone(&origin);
                    calls.spawn(async move { gateway.offer_origin(&mut peer, &origin).await });
                }
                peer = placements.accept() => {
                    let (peer, _) = match peer {
                        Ok(peer) => peer,
                        Err(error) => break Err(error),
                    };
                    let gateway = Arc::clone(&gateway);
                    let tools = Arc::clone(&self);
                    calls.spawn(async move { tools.serve(peer, &gateway).await });
                }
                Some(result) = calls.join_next() => {
                    if !matches!(result, Ok(Ok(()))) {
                        tracing::debug!(?result, "supervisor request ended without a placement");
                    }
                }
            }
        };
        calls.shutdown().await;
        result
    }

    /// Authenticate the generation before preparing any of its resources.
    pub async fn serve(
        self: Arc<Self>,
        stream: UnixStream,
        gateway: &GatewayGeneration,
    ) -> io::Result<()> {
        if self.ids.tool_uid == gateway.uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the tool account must be separate from the gateway",
            ));
        }
        serve_placement(stream, gateway, |request| self.prepare(request)).await
    }

    /// Build and start the installed tool unit. Views that this backend
    /// cannot materialise are refused before a worker starts.
    async fn prepare(
        self: Arc<Self>,
        request: PlacementRequest,
    ) -> io::Result<PreparedPlacement<ToolUnit<PlacementView>>> {
        let placement = ToolPlacement::new(uuid::Uuid::new_v4());
        let service = matches!(request.worker, PlacementWorker::CodexAppServer);
        let codex = match request.worker {
            PlacementWorker::CodexAppServer | PlacementWorker::CodexExecutor { .. } => {
                Some(self.codex.clone().ok_or_else(|| {
                    io::Error::other("the installation has no protected Codex runtime")
                })?)
            }
            _ => None,
        };
        let ids = if service {
            codex.as_ref().expect("App Server runtime").ids
        } else {
            self.ids
        };
        let isolated = self.isolated;
        let tool_uid = ids.tool_uid;
        let tool_gid = ids.tool_gid;
        let (placement, view, startup, codex_relay) = tokio::task::spawn_blocking(move || {
            let startup = request.worker_startup();
            let namespace = network::private_loopback()?;
            let network = match request.network {
                SandboxNetwork::None | SandboxNetwork::Proxy => None,
                SandboxNetwork::Open => Some(
                    self.open_network
                        .as_ref()
                        .ok_or_else(|| {
                            io::Error::other("the installation has no private tool uplink")
                        })?
                        .place(&namespace)?,
                ),
            };
            let view = RegisteredView::prepare(
                &placement,
                &request,
                &self.exports,
                &self.runtime,
                &ids,
                &namespace,
                network,
            )?;
            if let PlacementWorker::Plugin { name, revision } = &startup.program {
                view.mount_plugin(&self.plugins, name, *revision)?;
            }
            let mut registration = None;
            let mut codex_relay = None;
            if let Some(codex) = &codex {
                view.mount_codex(
                    codex.runtime(),
                    service.then_some((codex.state.as_path(), &ids)),
                )?;
                match request.worker {
                    PlacementWorker::CodexAppServer => {
                        registration = Some(codex.register(placement.id(), namespace)?);
                    }
                    PlacementWorker::CodexExecutor { app_server } => {
                        codex_relay = Some(codex.relay(app_server)?);
                    }
                    _ => unreachable!("Codex runtime requested by a different worker"),
                }
            }
            let resources = PlacementView {
                _view: view,
                _registration: registration,
                _codex: codex,
            };
            Ok::<_, io::Error>((placement, resources, startup, codex_relay))
        })
        .await??;
        let mut prepared =
            start_tool_unit(placement, tool_uid, tool_gid, startup, view, isolated).await?;
        prepared.codex_relay = codex_relay;
        Ok(prepared)
    }
}

struct PlacementView {
    _view: RegisteredView<Option<PlacementNetwork>>,
    _registration: Option<codex::CodexRegistration>,
    _codex: Option<Arc<CodexPlacement>>,
}

/// Identity of the gateway process that the supervisor launched. The pidfd
/// stays tied to that generation even after the kernel recycles its PID.
pub struct GatewayGeneration {
    pid: u32,
    uid: u32,
    process: OwnedFd,
    policy_directory: Option<std::fs::File>,
    isolated_pairing: Option<(OwnedFd, String)>,
}

impl GatewayGeneration {
    pub fn new(pid: u32, uid: u32) -> io::Result<Self> {
        let process = pidfd(pid)?;
        Ok(Self {
            pid,
            uid,
            process,
            policy_directory: None,
            isolated_pairing: None,
        })
    }

    pub fn with_policy_directory(mut self, directory: std::fs::File) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = directory.metadata()?;
        if !metadata.is_dir() || metadata.uid() != self.uid || metadata.mode() & 0o7777 != 0o700 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "policy handoff requires the gateway's private directory",
            ));
        }
        self.policy_directory = Some(directory);
        Ok(self)
    }

    pub fn with_isolated_pairing(mut self, ipv6_guard: OwnedFd, credential: String) -> Self {
        self.isolated_pairing = Some((ipv6_guard, credential));
        self
    }

    fn verify(&self, socket: &UnixStream) -> io::Result<()> {
        let peer = socket.peer_cred()?;
        let mut process = libc::pollfd {
            fd: self.process.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll reads one initialised pollfd and returns immediately.
        let ready = unsafe { libc::poll(&raw mut process, 1, 0) };
        if ready < 0 {
            return Err(io::Error::last_os_error());
        }
        if ready != 0
            || peer.uid() != self.uid
            || peer.pid().and_then(|pid| u32::try_from(pid).ok()) != Some(self.pid)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "placement request must come from the serving gateway",
            ));
        }
        Ok(())
    }

    /// Pass a duplicate of the reserved origin to the serving generation.
    pub async fn offer_origin(
        &self,
        socket: &mut UnixStream,
        origin: &TcpListener,
    ) -> io::Result<()> {
        self.verify(socket)?;
        descriptor::send(socket, origin).await?;
        if let Some(directory) = &self.policy_directory {
            descriptor::send_policy_directory(socket, directory).await?;
        }
        if let Some((guard, credential)) = &self.isolated_pairing {
            descriptor::send(socket, guard).await?;
            socket.write_all(credential.as_bytes()).await?;
        }
        Ok(())
    }
}

fn pidfd(pid: u32) -> io::Result<OwnedFd> {
    // SAFETY: pidfd_open takes a PID and a zero flags argument.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, libc::c_uint::from(pid), 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pidfd_open returned ownership of this fd.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
}

/// A placement whose resource owner cleans up on drop, including when the
/// reply fails or the gateway closes before taking the listener.
pub struct PreparedPlacement<Resources> {
    pub placement: ToolPlacement,
    pub tool_uid: u32,
    pub worker_pid: NonZeroU32,
    pub listener: UnixListener,
    pub bridges: BTreeMap<PrivateBridge, UnixListener>,
    codex_relay: Option<TcpListener>,
    pub resources: Resources,
    process: Option<WorkerProcess>,
}

/// Serve one authenticated request. `prepare` owns partial resources while
/// it runs, so dropping that future on EOF releases an interrupted acquire.
pub async fn serve_placement<Resources, Prepare>(
    mut stream: UnixStream,
    gateway: &GatewayGeneration,
    prepare: impl FnOnce(PlacementRequest) -> Prepare,
) -> io::Result<()>
where
    Prepare: Future<Output = io::Result<PreparedPlacement<Resources>>>,
{
    gateway.verify(&stream)?;
    let request: PlacementRequest = read_frame(&mut stream).await?;
    let managed = !matches!(request.worker, PlacementWorker::Tool);
    let expected_bridges = request.worker_startup().bridges;
    let needs_codex_relay = matches!(request.worker, PlacementWorker::CodexExecutor { .. });
    let mut unexpected = [0; 1];
    let prepared = tokio::select! {
        biased;
        status = stream.read(&mut unexpected) => return expect_close(status),
        ready = prepare(request) => ready,
    };

    let PreparedPlacement {
        placement,
        tool_uid,
        worker_pid,
        listener,
        bridges,
        codex_relay,
        resources,
        process,
    } = match prepared {
        Ok(placement) => placement,
        Err(error) => {
            return write_frame(
                &mut stream,
                &PlacementReply::Refused {
                    reason: error.to_string(),
                },
            )
            .await;
        }
    };
    if !bridges.keys().copied().eq(expected_bridges)
        || (managed && process.is_none())
        || codex_relay.is_some() != needs_codex_relay
    {
        return write_frame(
            &mut stream,
            &PlacementReply::Refused {
                reason: "the worker's private endpoints or lifecycle could not be prepared".into(),
            },
        )
        .await;
    }
    write_frame(
        &mut stream,
        &PlacementReply::Placed {
            placement_id: placement.id(),
            tool_uid,
            worker_pid,
        },
    )
    .await?;
    descriptor::send(&stream, &listener).await?;
    drop(listener);
    for listener in bridges.into_values() {
        descriptor::send(&stream, &listener).await?;
    }
    if let Some(relay) = codex_relay {
        descriptor::send_codex_relay(&stream, &relay).await?;
    }
    if let Some(process) = process.filter(|_| managed) {
        tokio::select! {
            status = stream.read(&mut unexpected) => {
                expect_close(status)?;
                process.kill()?;
                process.exited().await?;
            }
            exit = process.exited() => exit?,
        }
        let status = process.exit_status().await;
        drop(resources);
        match std::fs::symlink_metadata(placement.directory()) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => return Err(io::Error::other("the worker placement was not released")),
        }
        let bytes = serde_json::to_vec(&status?).map_err(io::Error::other)?;
        stream.write_all(&bytes).await?;
        stream.shutdown().await
    } else {
        let status = expect_close(stream.read(&mut unexpected).await);
        drop(resources);
        status
    }
}

fn expect_close(status: io::Result<usize>) -> io::Result<()> {
    match status? {
        0 => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a placement lease carries no further messages",
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use swage_protocol::client::settings::SandboxNetwork;
    use swage_protocol::sandbox::placement::PlacementWorker;
    use tokio::sync::oneshot;

    use super::*;

    struct Lease(Arc<AtomicBool>);

    impl Drop for Lease {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn self_generation() -> GatewayGeneration {
        // SAFETY: geteuid takes no arguments.
        GatewayGeneration::new(std::process::id(), unsafe { libc::geteuid() }).unwrap()
    }

    fn request() -> PlacementRequest {
        PlacementRequest {
            git: None,
            worker: PlacementWorker::Tool,
            working_directory: "/srv/project".into(),
            grants: vec![],
            network: SandboxNetwork::None,
            settings: swage_protocol::sandbox::worker::WorkerSettings::from_turn(
                &Default::default(),
                None,
            ),
        }
    }

    #[tokio::test]
    async fn only_the_registered_gateway_can_prepare_a_placement() {
        let wrong_uid = if self_generation().uid == 0 { 1 } else { 0 };
        let generation = GatewayGeneration::new(std::process::id(), wrong_uid).unwrap();
        let (_client, server) = UnixStream::pair().unwrap();
        let prepared = AtomicBool::new(false);
        let result = serve_placement(server, &generation, |_| async {
            prepared.store(true, Ordering::SeqCst);
            Err::<PreparedPlacement<Lease>, _>(io::Error::other("unexpected placement"))
        })
        .await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert!(!prepared.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_failed_preparation_returns_a_refusal_without_a_listener() {
        let generation = self_generation();
        let (mut client, server) = UnixStream::pair().unwrap();
        let task = tokio::spawn(async move {
            serve_placement(server, &generation, |_| async {
                Err::<PreparedPlacement<Lease>, _>(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unregistered grant",
                ))
            })
            .await
        });
        write_frame(&mut client, &request()).await.unwrap();
        let reply: PlacementReply = read_frame(&mut client).await.unwrap();
        assert!(
            matches!(reply, PlacementReply::Refused { reason } if reason == "unregistered grant")
        );
        assert_eq!(client.read(&mut [0; 1]).await.unwrap(), 0);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn disconnect_during_prepare_drops_its_partial_resources() {
        let generation = self_generation();
        let (mut client, server) = UnixStream::pair().unwrap();
        let released = Arc::new(AtomicBool::new(false));
        let guard = Lease(Arc::clone(&released));
        let (started, started_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            serve_placement(server, &generation, |_| async move {
                let _guard = guard;
                started.send(()).unwrap();
                std::future::pending::<io::Result<PreparedPlacement<Lease>>>().await
            })
            .await
        });
        write_frame(&mut client, &request()).await.unwrap();
        started_rx.await.unwrap();
        drop(client);
        task.await.unwrap().unwrap();
        assert!(released.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_placed_reply_holds_resources_until_the_client_closes() {
        let generation = self_generation();
        let directory = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(directory.path().join("worker.sock")).unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        let released = Arc::new(AtomicBool::new(false));
        let resources = Lease(Arc::clone(&released));
        let placement = ToolPlacement::new(uuid::Uuid::new_v4());
        let placement_id = placement.id();
        let task = tokio::spawn(async move {
            serve_placement(server, &generation, |_| async move {
                Ok(PreparedPlacement {
                    placement,
                    tool_uid: 62001,
                    worker_pid: NonZeroU32::MIN,
                    listener,
                    bridges: BTreeMap::new(),
                    codex_relay: None,
                    resources,
                    process: None,
                })
            })
            .await
        });
        write_frame(&mut client, &request()).await.unwrap();
        let reply: PlacementReply = read_frame(&mut client).await.unwrap();
        assert!(matches!(reply, PlacementReply::Placed {
            placement_id: id,
            tool_uid: 62001,
            ..
        } if id == placement_id));
        let descriptor = descriptor::receive(&client).await.unwrap();
        assert!(!released.load(Ordering::SeqCst));
        drop(descriptor);
        drop(client);
        task.await.unwrap().unwrap();
        assert!(released.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_proxy_git_placement_sends_call_egress_and_git_in_order() {
        use std::os::unix::net::UnixListener as StdListener;

        let generation = self_generation();
        let directory = tempfile::tempdir().unwrap();
        let call_path = directory.path().join("worker.sock");
        let bridge = PrivateBridge::EgressProxy;
        let egress_path = directory.path().join(bridge.socket_name());
        let git_path = directory.path().join(PrivateBridge::Git.socket_name());
        let git = UnixListener::bind(&git_path).unwrap();
        let listener = UnixListener::bind(&call_path).unwrap();
        let egress = UnixListener::bind(&egress_path).unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        let task = tokio::spawn(async move {
            serve_placement(server, &generation, |request| async move {
                assert_eq!(request.settings.max_output_bytes, 17);
                Ok(PreparedPlacement {
                    placement: ToolPlacement::new(uuid::Uuid::new_v4()),
                    tool_uid: 62001,
                    worker_pid: NonZeroU32::MIN,
                    listener,
                    bridges: BTreeMap::from([(bridge, egress), (PrivateBridge::Git, git)]),
                    codex_relay: None,
                    resources: (),
                    process: None,
                })
            })
            .await
        });
        let mut request = request();
        request.network = SandboxNetwork::Proxy;
        request.settings.max_output_bytes = 17;
        request.git = Some(Default::default());
        write_frame(&mut client, &request).await.unwrap();
        assert!(matches!(
            read_frame::<PlacementReply>(&mut client).await.unwrap(),
            PlacementReply::Placed { .. }
        ));
        for path in [call_path, egress_path, git_path] {
            let listener = StdListener::from(descriptor::receive(&client).await.unwrap());
            assert_eq!(
                listener.local_addr().unwrap().as_pathname(),
                Some(path.as_path())
            );
        }
        drop(client);
        task.await.unwrap().unwrap();
    }
}
