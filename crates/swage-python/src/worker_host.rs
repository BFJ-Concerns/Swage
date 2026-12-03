use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tempfile::TempDir;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::process::Command;
use tokio::task::{JoinHandle, JoinSet};
use uuid::Uuid;

use swage_config::model::PythonExecuteToolConfig;
#[cfg(target_os = "linux")]
use swage_sandbox::launcher::managed::ProcessLease;
use swage_sandbox::{ChildProcessManager, EgressSetup, SandboxConfig, find_bwrap};

use crate::runtime_resolver::{PythonRuntimeError, ResolvedPythonRuntime};
use crate::worker_protocol::{
    ExecutePayload, HostToWorkerMessage, WorkerToHostMessage, WorkerToolError,
};

#[cfg(target_os = "linux")]
pub mod leased;

const BOOTSTRAP_SCRIPT: &str = include_str!("../resources/worker.py");

// Bubblewrap's namespace child can block in setup before arming its own
// parent-death signal. Start the watchdog before bubblewrap so EOF on the
// host's pipe kills the entire, dedicated process group even in that window.
const SANDBOX_SUPERVISOR: &str = r#"
bootstrap=$1
shift
exec 3<&0
(
    while IFS= read -r line; do :; done
    kill -KILL 0
) <&3 3<&- &
watchdog=$!
exec 3<&-
"$@" < "$bootstrap"
status=$?
kill "$watchdog" 2>/dev/null
wait "$watchdog" 2>/dev/null
exit "$status"
"#;

#[derive(Debug, Error)]
pub enum PythonWorkerError {
    #[error(transparent)]
    Runtime(#[from] PythonRuntimeError),
    #[error("sandboxed Python workers are unavailable: {0}")]
    SandboxUnavailable(String),
    #[error("failed to spawn Python worker: {0}")]
    SpawnFailed(String),
    #[error("worker protocol error: {0}")]
    Protocol(String),
    #[error("worker startup timed out after {0}s")]
    StartupTimeout(u64),
    #[error("worker execution timed out after {0}s")]
    ExecutionTimeout(u64),
}

#[derive(Debug, Clone)]
pub struct PythonExecutionResult {
    pub stdout: String,
    pub exception_type: Option<String>,
    pub traceback: Option<String>,
    pub result: Option<Value>,
}

#[async_trait]
pub trait NestedToolHost: Send + Sync {
    async fn dispatch_tool(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value, WorkerToolError>;
}

#[derive(Debug, Clone)]
pub struct PythonWorkerRuntime {
    config: PythonExecuteToolConfig,
    runtime: Option<Arc<ResolvedPythonRuntime>>,
}

impl PythonWorkerRuntime {
    pub fn new(config: PythonExecuteToolConfig) -> Result<Self, PythonWorkerError> {
        let runtime = ResolvedPythonRuntime::resolve(&config)?;
        Ok(Self {
            config,
            runtime: Some(Arc::new(runtime)),
        })
    }

    /// A runtime whose interpreter is resolved inside its worker placement.
    #[cfg(target_os = "linux")]
    pub fn supervised(config: PythonExecuteToolConfig) -> Self {
        Self {
            config,
            runtime: None,
        }
    }

    pub fn config(&self) -> &PythonExecuteToolConfig {
        &self.config
    }

    pub fn sandbox_supported(&self) -> bool {
        cfg!(target_os = "linux") && find_bwrap().is_ok()
    }

    pub fn python_execute_available(&self) -> bool {
        self.config.enabled
    }

    // Startup timeout only cancels the socket accept; the error path below
    // terminates and reaps the just-spawned worker before returning.
    pub async fn spawn_ready_worker(
        &self,
        sandboxed: bool,
    ) -> Result<ReadyWorker, PythonWorkerError> {
        let placement = if sandboxed {
            Placement::Sandboxed(None)
        } else {
            Placement::Host
        };
        self.spawn_worker(placement, None).await
    }

    /// A worker for one turn's call, placed where `boundary` says — the
    /// boundary the calling turn's own commands run under. An egress setup
    /// puts the worker's network behind the recording proxy.
    pub async fn spawn_worker_for_turn(
        &self,
        boundary: WorkerBoundary,
        egress: Option<EgressSetup>,
    ) -> Result<ReadyWorker, PythonWorkerError> {
        let placement = match boundary {
            WorkerBoundary::Host => Placement::Host,
            WorkerBoundary::Sandboxed(policy) => Placement::Sandboxed(Some(policy)),
            WorkerBoundary::Governed(policy) => Placement::Governed(policy),
            #[cfg(target_os = "linux")]
            WorkerBoundary::Leased(placement) => {
                let worker = leased::acquire(placement.as_ref(), &self.config).await?;
                return Ok(ReadyWorker {
                    child: WorkerChild::Leased(Some(worker.lease)),
                    transport: worker.calls,
                    sandboxed: true,
                    uses_worker_directory: false,
                    _worker_dir: None,
                    _egress_proxy: None,
                    _egress_bridge: None,
                });
            }
        };
        self.spawn_worker(placement, egress).await
    }

    async fn spawn_worker(
        &self,
        placement: Placement,
        egress: Option<EgressSetup>,
    ) -> Result<ReadyWorker, PythonWorkerError> {
        let runtime = self.runtime.as_ref().ok_or_else(|| {
            PythonWorkerError::SandboxUnavailable(
                "a supervised Python runtime needs a worker placement".into(),
            )
        })?;
        let sandboxed = matches!(placement, Placement::Sandboxed(_));
        if sandboxed && !self.sandbox_supported() {
            return Err(PythonWorkerError::SandboxUnavailable(
                "bubblewrap is required".to_string(),
            ));
        }

        let worker_dir = WorkerDirectory::new()?;
        let listener = UnixListener::bind(worker_dir.socket_path()).map_err(|error| {
            PythonWorkerError::SpawnFailed(format!(
                "failed to bind worker socket {}: {error}",
                worker_dir.socket_path().display()
            ))
        })?;

        let scoped = !matches!(placement, Placement::Host | Placement::Sandboxed(None));
        let proxy = egress
            .map(swage_sandbox::egress::EgressProxy::start)
            .transpose()
            .map_err(|error| PythonWorkerError::SandboxUnavailable(error.to_string()))?;
        // Workers outside bubblewrap do not enter the sandbox command
        // launcher, so their TCP-to-Unix proxy bridge lives beside the worker
        // on the host.
        let bridge = if !sandboxed {
            match proxy.as_ref() {
                Some(proxy) => Some(WorkerEgressBridge::start(proxy.socket_path()).await?),
                None => None,
            }
        } else {
            None
        };
        let mut command = match placement {
            Placement::Sandboxed(policy) => {
                let policy = policy.unwrap_or_else(|| {
                    SandboxConfig::builder()
                        .working_directory(worker_dir.work_dir())
                        .write_path(worker_dir.work_dir())
                        .build()
                        .expect("worker directory")
                });
                std::fs::write(worker_dir.bootstrap_path(), BOOTSTRAP_SCRIPT)
                    .map_err(|error| PythonWorkerError::SpawnFailed(error.to_string()))?;
                build_sandboxed_command(runtime, &worker_dir, policy, proxy.as_ref())?
            }
            Placement::Governed(policy) => {
                let mut command = build_governed_command(runtime, &worker_dir, policy)?;
                command.kill_on_drop(true);
                command
            }
            Placement::Host => {
                let mut command = build_unsandboxed_command(runtime, &worker_dir);
                command.kill_on_drop(true);
                command
            }
        };

        if let Some(bridge) = &bridge {
            command.envs(bridge.endpoint.environment());
        }
        command.stdin(Stdio::piped());
        let mut child = ChildProcessManager::spawn(command).map_err(|error| {
            PythonWorkerError::SpawnFailed(format!("child spawn failed: {error}"))
        })?;

        if !sandboxed {
            let stdin = match child.take_stdin() {
                Some(stdin) => stdin,
                None => {
                    let _ = stop_worker_process(&mut child, false).await;
                    return Err(PythonWorkerError::SpawnFailed(
                        "worker stdin was not piped".into(),
                    ));
                }
            };
            tokio::spawn(async move {
                let mut stdin = stdin;
                let _ = stdin.write_all(BOOTSTRAP_SCRIPT.as_bytes()).await;
                let _ = stdin.shutdown().await;
            });
        }

        let startup_result = async {
            let stream = tokio::time::timeout(
                Duration::from_secs(self.config.startup_timeout_secs),
                listener.accept(),
            )
            .await
            .map_err(|_| PythonWorkerError::StartupTimeout(self.config.startup_timeout_secs))?
            .map_err(|error| PythonWorkerError::SpawnFailed(error.to_string()))?
            .0;

            let mut transport = WorkerTransport::new(stream);
            transport
                .wait_for_ready(Duration::from_secs(self.config.startup_timeout_secs))
                .await?;
            Ok(transport)
        }
        .await;

        match startup_result {
            Ok(transport) => Ok(ReadyWorker {
                child: WorkerChild::Local(child),
                transport,
                sandboxed,
                uses_worker_directory: sandboxed && !scoped,
                _egress_proxy: proxy,
                _egress_bridge: bridge,
                _worker_dir: Some(worker_dir),
            }),
            Err(error) => {
                let _ = stop_worker_process(&mut child, sandboxed).await;
                Err(error)
            }
        }
    }

    pub async fn execute_python(
        &self,
        worker: &mut ReadyWorker,
        code: &str,
        logical_working_directory: &Path,
        tool_host: &dyn NestedToolHost,
    ) -> Result<PythonExecutionResult, PythonWorkerError> {
        let execution_working_directory =
            worker.execution_working_directory(logical_working_directory);
        let payload = ExecutePayload::PythonExecute {
            code: code.to_string(),
            working_directory: execution_working_directory.display().to_string(),
        };
        self.run_payload(worker, payload, Some(tool_host)).await
    }

    async fn run_payload(
        &self,
        worker: &mut ReadyWorker,
        payload: ExecutePayload,
        tool_host: Option<&dyn NestedToolHost>,
    ) -> Result<PythonExecutionResult, PythonWorkerError> {
        self.run_payload_with_timeout(
            worker,
            payload,
            Duration::from_secs(self.config.timeout_secs),
            tool_host,
        )
        .await
    }

    // `timeout` is the program's own running time. A nested tool call the
    // program waits on is the host's work — it may be waiting on the person,
    // under its question's own timer — so the clock stops while it runs and
    // the call is never abandoned part-way by the program's budget. When the
    // budget runs out the in-flight protocol receive is abandoned, because
    // this path immediately kills the worker and removes it from reuse.
    async fn run_payload_with_timeout(
        &self,
        worker: &mut ReadyWorker,
        payload: ExecutePayload,
        timeout: Duration,
        tool_host: Option<&dyn NestedToolHost>,
    ) -> Result<PythonExecutionResult, PythonWorkerError> {
        let request_id = Uuid::new_v4().to_string();
        let transport = &mut worker.transport;
        transport
            .send(&HostToWorkerMessage::Execute {
                request_id: request_id.clone(),
                payload: Box::new(payload),
            })
            .await?;

        let execution = async {
            let mut remaining = timeout;
            loop {
                let waited_from = tokio::time::Instant::now();
                let Ok(message) = tokio::time::timeout(remaining, transport.receive()).await else {
                    return Err(PythonWorkerError::ExecutionTimeout(timeout.as_secs()));
                };
                remaining = remaining.saturating_sub(waited_from.elapsed());
                match message? {
                    WorkerToHostMessage::DispatchTool {
                        request_id: incoming_request_id,
                        call_id,
                        tool_name,
                        arguments,
                    } => {
                        if incoming_request_id != request_id {
                            return Err(PythonWorkerError::Protocol(
                                "dispatch request_id mismatch".into(),
                            ));
                        }

                        let tool_host = tool_host.ok_or_else(|| {
                            PythonWorkerError::Protocol(
                                "worker attempted nested tool dispatch in a mode that does not support it"
                                    .into(),
                            )
                        })?;

                        let reply = match tool_host.dispatch_tool(&tool_name, arguments).await {
                            Ok(result) => HostToWorkerMessage::DispatchToolResult {
                                request_id: request_id.clone(),
                                call_id,
                                result: Some(result),
                                error: None,
                            },
                            Err(error) => HostToWorkerMessage::DispatchToolResult {
                                request_id: request_id.clone(),
                                call_id,
                                result: None,
                                error: Some(error),
                            },
                        };
                        transport.send(&reply).await?;
                    }
                    WorkerToHostMessage::ExecutionResult {
                        request_id: incoming_request_id,
                        stdout,
                        exception_type,
                        traceback,
                        timed_out,
                        result,
                    } => {
                        if incoming_request_id != request_id {
                            return Err(PythonWorkerError::Protocol(
                                "execution_result request_id mismatch".into(),
                            ));
                        }

                        return Ok(PythonExecutionResult {
                            stdout,
                            exception_type: if timed_out {
                                Some("TimeoutError".to_string())
                            } else {
                                exception_type
                            },
                            traceback,
                            result,
                        });
                    }
                    WorkerToHostMessage::Error { message } => {
                        return Err(PythonWorkerError::Protocol(message));
                    }
                    WorkerToHostMessage::Ready | WorkerToHostMessage::ShutdownAck => {
                        return Err(PythonWorkerError::Protocol(
                            "unexpected worker message during execution".into(),
                        ));
                    }
                }
            }
        };
        #[cfg(target_os = "linux")]
        let execution = match &mut worker.child {
            WorkerChild::Leased(Some(lease)) => tokio::select! {
                result = execution => result,
                exit = lease.wait_for_exit() => Err(PythonWorkerError::Protocol(match exit {
                    Ok(status) => format!("worker exited during execution: {status:?}"),
                    Err(error) => format!("worker exit could not be confirmed: {error}"),
                })),
            },
            _ => execution.await,
        };
        #[cfg(not(target_os = "linux"))]
        let execution = execution.await;

        let shutdown_result = worker.shutdown().await;
        if shutdown_result.is_err() {
            worker.force_kill().await;
        }

        execution
    }
}

struct WorkerEgressBridge {
    endpoint: swage_sandbox::egress::EgressBridge,
    task: JoinHandle<()>,
}

impl WorkerEgressBridge {
    async fn start(socket: &Path) -> Result<Self, PythonWorkerError> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|error| {
            PythonWorkerError::SpawnFailed(format!("failed to bind Python egress bridge: {error}"))
        })?;
        let address = listener
            .local_addr()
            .map_err(|error| PythonWorkerError::SpawnFailed(error.to_string()))?;
        let socket = socket.to_owned();
        let task = tokio::spawn(async move {
            // Dropping this task aborts every connection as well as accepting.
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (mut client, _) = match accepted {
                            Ok(connection) => connection,
                            Err(error) => {
                                tracing::warn!(%error, "Python egress bridge stopped accepting");
                                break;
                            }
                        };
                        let socket = socket.clone();
                        connections.spawn(async move {
                            let mut proxy = UnixStream::connect(socket).await?;
                            tokio::io::copy_bidirectional(&mut client, &mut proxy)
                                .await.map(|_| ())
                        });
                    }
                    Some(result) = connections.join_next(), if !connections.is_empty() => {
                        if !matches!(result, Ok(Ok(()))) {
                            tracing::debug!(?result, "Python egress bridge connection ended");
                        }
                    }
                }
            }
        });
        Ok(Self {
            endpoint: swage_sandbox::egress::EgressBridge { address },
            task,
        })
    }
}

impl Drop for WorkerEgressBridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Where a turn's Python worker runs: the boundary the turn's own commands
/// run under.
#[derive(Clone)]
pub enum WorkerBoundary {
    /// On the host with no boundary: the turn's sandbox is switched off.
    Host,
    /// Inside bubblewrap under the policy.
    Sandboxed(SandboxConfig),
    /// On the host under the policy's Landlock rules, applied by the
    /// governor where the kernel has Landlock: the permitted fallback on a
    /// machine where bubblewrap cannot run, as the turn's shell commands run
    /// there.
    Governed(SandboxConfig),
    #[cfg(target_os = "linux")]
    Leased(Arc<dyn swage_sandbox::launcher::managed::ProcessPlacement>),
}

/// [`WorkerBoundary`] as a spawn sees it, where a warm sandboxed worker
/// takes a policy of its own directory alone.
enum Placement {
    Host,
    Sandboxed(Option<SandboxConfig>),
    Governed(SandboxConfig),
}

pub struct ReadyWorker {
    child: WorkerChild,
    transport: WorkerTransport,
    sandboxed: bool,
    uses_worker_directory: bool,
    _worker_dir: Option<WorkerDirectory>,
    _egress_proxy: Option<swage_sandbox::egress::EgressProxy>,
    _egress_bridge: Option<WorkerEgressBridge>,
}

enum WorkerChild {
    Local(ChildProcessManager),
    #[cfg(target_os = "linux")]
    Leased(Option<ProcessLease>),
}

#[cfg(test)]
impl WorkerChild {
    fn is_running(&mut self) -> bool {
        match self {
            Self::Local(child) => child.is_running(),
            #[cfg(target_os = "linux")]
            Self::Leased(child) => child.is_some(),
        }
    }
}

impl ReadyWorker {
    fn execution_working_directory<'a>(&'a self, logical_working_directory: &'a Path) -> &'a Path {
        #[cfg(target_os = "linux")]
        if matches!(self.child, WorkerChild::Leased(_)) {
            return Path::new("/work");
        }
        if self.uses_worker_directory {
            // Sandboxed workers are pooled before a turn supplies its logical
            // workspace, so only the worker directory is guaranteed mounted.
            // Host-side nested tools still receive the logical workspace.
            self._worker_dir
                .as_ref()
                .expect("the pooled worker has a local work directory")
                .work_dir()
        } else {
            logical_working_directory
        }
    }

    pub async fn shutdown(&mut self) -> Result<(), PythonWorkerError> {
        self.transport.send(&HostToWorkerMessage::Shutdown).await?;
        match self
            .transport
            .receive_timeout(Duration::from_secs(2))
            .await?
        {
            WorkerToHostMessage::ShutdownAck => {
                tokio::time::timeout(Duration::from_secs(2), self.wait_for_exit())
                    .await
                    .map_err(|_| {
                        PythonWorkerError::Protocol("worker did not exit after shutdown".into())
                    })?
            }
            other => Err(PythonWorkerError::Protocol(format!(
                "expected shutdown_ack, got {other:?}"
            ))),
        }
    }

    async fn wait_for_exit(&mut self) -> Result<(), PythonWorkerError> {
        match &mut self.child {
            WorkerChild::Local(child) => {
                // Keep the sandbox's lifeline open while the acknowledged
                // worker exits on its own.
                let _lifeline = child.take_stdin();
                child.wait_for_exit().await.map(|_| ()).map_err(exit_failed)
            }
            #[cfg(target_os = "linux")]
            WorkerChild::Leased(lease) => {
                let Some(lease) = lease.as_mut() else {
                    return Ok(());
                };
                match lease.wait_for_exit().await.map_err(exit_failed)? {
                    swage_sandbox::launcher::managed::ProcessExit::Exited { code: 0 } => Ok(()),
                    status => Err(PythonWorkerError::Protocol(format!(
                        "worker exit: {status:?}"
                    ))),
                }
            }
        }
    }

    pub async fn terminate(&mut self) {
        if self.shutdown().await.is_err() {
            match &mut self.child {
                WorkerChild::Local(child) => {
                    let _ = stop_worker_process(child, self.sandboxed).await;
                }
                #[cfg(target_os = "linux")]
                WorkerChild::Leased(lease) => cancel_lease(lease).await,
            }
        }
    }

    pub async fn force_kill(&mut self) {
        match &mut self.child {
            WorkerChild::Local(child) if self.sandboxed => {
                let _ = stop_worker_process(child, true).await;
            }
            WorkerChild::Local(child) => {
                let _ = child.force_kill();
            }
            #[cfg(target_os = "linux")]
            WorkerChild::Leased(lease) => cancel_lease(lease).await,
        }
    }

    #[cfg(test)]
    pub fn pid(&self) -> u32 {
        match &self.child {
            WorkerChild::Local(child) => child.pid(),
            #[cfg(target_os = "linux")]
            WorkerChild::Leased(lease) => lease.as_ref().map_or(0, ProcessLease::pid),
        }
    }
}

fn exit_failed(error: impl std::fmt::Display) -> PythonWorkerError {
    PythonWorkerError::SpawnFailed(error.to_string())
}

#[cfg(target_os = "linux")]
async fn cancel_lease(lease: &mut Option<ProcessLease>) {
    if let Some(lease) = lease.take() {
        let _ = tokio::time::timeout(Duration::from_secs(2), lease.cancel()).await;
    }
}
async fn stop_worker_process(
    child: &mut ChildProcessManager,
    sandboxed: bool,
) -> Result<(), PythonWorkerError> {
    let result = if sandboxed {
        // Closing this pipe also works during bootstrap, before the socket
        // exists or Bubblewrap can propagate a signal to all its children.
        drop(child.take_stdin());
        child.wait_for_exit().await.map(|_| ())
    } else {
        child.graceful_shutdown(Duration::from_secs(2)).await
    };
    result.map_err(|error| PythonWorkerError::SpawnFailed(error.to_string()))
}

/// The Python worker's line-framed call channel.
pub struct WorkerTransport {
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: BufWriter<tokio::net::unix::OwnedWriteHalf>,
}

impl WorkerTransport {
    fn new(stream: UnixStream) -> Self {
        let (read_half, write_half) = stream.into_split();
        Self {
            reader: BufReader::new(read_half),
            writer: BufWriter::new(write_half),
        }
    }

    pub async fn send(&mut self, message: &HostToWorkerMessage) -> Result<(), PythonWorkerError> {
        let mut line = serde_json::to_string(message)
            .map_err(|error| PythonWorkerError::Protocol(error.to_string()))?;
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .map_err(|error| PythonWorkerError::Protocol(error.to_string()))?;
        self.writer
            .flush()
            .await
            .map_err(|error| PythonWorkerError::Protocol(error.to_string()))
    }

    pub async fn receive(&mut self) -> Result<WorkerToHostMessage, PythonWorkerError> {
        let mut line = String::new();
        let bytes = self
            .reader
            .read_line(&mut line)
            .await
            .map_err(|error| PythonWorkerError::Protocol(error.to_string()))?;
        if bytes == 0 {
            return Err(PythonWorkerError::Protocol(
                "worker connection closed".into(),
            ));
        }
        serde_json::from_str(line.trim_end())
            .map_err(|error| PythonWorkerError::Protocol(error.to_string()))
    }

    async fn wait_for_ready(&mut self, timeout: Duration) -> Result<(), PythonWorkerError> {
        match self.receive_timeout(timeout).await? {
            WorkerToHostMessage::Ready => Ok(()),
            WorkerToHostMessage::Error { message } => Err(PythonWorkerError::Protocol(message)),
            other => Err(PythonWorkerError::Protocol(format!(
                "expected ready message, got {other:?}"
            ))),
        }
    }

    // Worker messages are line-framed; dropping `read_until` preserves buffered
    // bytes for a later receive instead of committing partial protocol state.
    async fn receive_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<WorkerToHostMessage, PythonWorkerError> {
        tokio::time::timeout(timeout, self.receive())
            .await
            .map_err(|_| PythonWorkerError::Protocol("timeout waiting for worker message".into()))?
    }
}

struct WorkerDirectory {
    _temp_dir: TempDir,
    socket_dir: PathBuf,
    work_dir: PathBuf,
}

impl WorkerDirectory {
    fn new() -> Result<Self, PythonWorkerError> {
        let temp_dir = tempfile::tempdir()
            .map_err(|error| PythonWorkerError::SpawnFailed(error.to_string()))?;
        let socket_dir = temp_dir.path().join("socket");
        let work_dir = temp_dir.path().join("work");
        std::fs::create_dir_all(&socket_dir)
            .and_then(|_| std::fs::create_dir_all(&work_dir))
            .map_err(|error| PythonWorkerError::SpawnFailed(error.to_string()))?;

        Ok(Self {
            _temp_dir: temp_dir,
            socket_dir,
            work_dir,
        })
    }

    fn bootstrap_path(&self) -> PathBuf {
        self._temp_dir.path().join("bootstrap.py")
    }

    fn socket_path(&self) -> PathBuf {
        self.socket_dir.join("worker.sock")
    }

    fn work_dir(&self) -> &Path {
        &self.work_dir
    }
}

fn build_unsandboxed_command(
    runtime: &ResolvedPythonRuntime,
    worker_dir: &WorkerDirectory,
) -> Command {
    let mut command = Command::new(&runtime.executable_path);
    swage_sandbox::construct_environment(&mut command, swage_sandbox::CommandPlacement::Host);
    command.args(worker_python_startup_args(runtime));
    command.current_dir(worker_dir.work_dir());
    apply_environment(&mut command, &runtime.environment);
    command.env(
        "SWAGE_PYTHON_WORKER_SOCKET",
        worker_dir.socket_path().display().to_string(),
    );
    command
}

/// The worker on the host under `policy`'s Landlock rules, through the
/// governor the turn's own fallback commands run under: what the policy lets
/// it write, it writes, and — where the kernel has Landlock — nothing else
/// outside `/tmp`. Its bootstrap
/// arrives on stdin as a host worker's does.
fn build_governed_command(
    runtime: &ResolvedPythonRuntime,
    worker_dir: &WorkerDirectory,
    mut policy: SandboxConfig,
) -> Result<Command, PythonWorkerError> {
    policy.write_paths.push(worker_dir.work_dir().to_owned());
    let args: Vec<String> = worker_python_startup_args(runtime)
        .iter()
        .map(|arg| (*arg).to_owned())
        .collect();
    let mut command = swage_sandbox::governed_command(&policy, &runtime.executable_path, &args)
        .map_err(|error| PythonWorkerError::SandboxUnavailable(error.to_string()))?;
    command.current_dir(worker_dir.work_dir());
    apply_environment(&mut command, &runtime.environment);
    command.env(
        "SWAGE_PYTHON_WORKER_SOCKET",
        worker_dir.socket_path().display().to_string(),
    );
    Ok(command)
}

fn build_sandboxed_command(
    runtime: &ResolvedPythonRuntime,
    worker_dir: &WorkerDirectory,
    mut policy: SandboxConfig,
    proxy: Option<&swage_sandbox::egress::EgressProxy>,
) -> Result<Command, PythonWorkerError> {
    let map_error =
        |error: swage_core::SandboxError| PythonWorkerError::SandboxUnavailable(error.to_string());
    let bwrap = find_bwrap().map_err(map_error)?;
    policy.write_paths.push(worker_dir.work_dir().to_owned());
    for mount in &runtime.read_only_mounts {
        // System runtime roots can be aliases such as /lib -> /usr/lib;
        // bubblewrap requires the mount destination itself to be a real path.
        let mount = mount.canonicalize().map_err(|error| {
            PythonWorkerError::SpawnFailed(format!(
                "failed to resolve runtime mount {}: {error}",
                mount.display()
            ))
        })?;
        policy.read_only_paths.push(mount);
    }
    let agent_binary = swage_sandbox::resolve_agent_binary().map_err(map_error)?;
    let mut command = swage_sandbox::policy_command(
        &bwrap,
        &policy,
        &[&worker_dir.socket_path()],
        &[&agent_binary, &runtime.executable_path],
        proxy.map(|proxy| proxy.socket_path()),
    )
    .map_err(map_error)?;
    command.arg("--chdir").arg(&policy.working_directory);
    command
        .arg("--setenv")
        .arg("SWAGE_PYTHON_WORKER_SOCKET")
        .arg(worker_dir.socket_path());
    for (key, value) in &runtime.environment {
        command.arg("--setenv").arg(key).arg(value);
    }
    command
        .arg("--")
        .arg(agent_binary)
        .arg("--sandbox-exec")
        .arg(&runtime.executable_path)
        .args(worker_python_startup_args(runtime));
    Ok(under_supervisor(&command, &worker_dir.bootstrap_path()))
}

/// Run a bubblewrap command beneath [`SANDBOX_SUPERVISOR`] in a process group
/// of its own, keeping the environment the command was built with.
fn under_supervisor(bwrap: &Command, bootstrap: &Path) -> Command {
    let bwrap = bwrap.as_std();
    let mut command = Command::new("/bin/sh");
    command.env_clear();
    for (key, value) in bwrap.get_envs() {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    command
        .process_group(0)
        .args(["-c", SANDBOX_SUPERVISOR, "swage-python-supervisor"])
        .arg(bootstrap)
        .arg(bwrap.get_program())
        .args(bwrap.get_args());
    command
}

fn worker_python_startup_args(runtime: &ResolvedPythonRuntime) -> &'static [&'static str] {
    if runtime.environment.contains_key("PYTHONHOME")
        || runtime.environment.contains_key("PYTHONPATH")
    {
        // Bundled runtimes rely on these variables to bootstrap their stdlib path.
        &["-B", "-S", "-u", "-"]
    } else {
        &["-I", "-B", "-S", "-u", "-"]
    }
}

fn apply_environment(command: &mut Command, environment: &BTreeMap<String, String>) {
    for (key, value) in environment {
        command.env(key, value);
    }
}

#[cfg(test)]
mod tests {
    // Test timeouts bound polling loops around dedicated worker processes; the
    // assertions verify those processes have already been terminated.

    use super::*;

    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use async_trait::async_trait;
    use tempfile::TempDir;

    struct NoopToolHost;

    #[async_trait]
    impl NestedToolHost for NoopToolHost {
        async fn dispatch_tool(
            &self,
            _tool_name: &str,
            _arguments: Value,
        ) -> Result<Value, WorkerToolError> {
            panic!("unexpected nested tool dispatch in worker_host test");
        }
    }

    fn unsandboxed_test_runtime(timeout_secs: u64) -> PythonWorkerRuntime {
        let config = PythonExecuteToolConfig {
            warm_target: 0,
            timeout_secs,
            ..PythonExecuteToolConfig::default()
        };
        PythonWorkerRuntime::new(config).expect("test runtime should resolve a Python executable")
    }

    fn custom_test_runtime(
        executable_path: PathBuf,
        startup_timeout_secs: u64,
        environment: BTreeMap<String, String>,
    ) -> PythonWorkerRuntime {
        let config = PythonExecuteToolConfig {
            warm_target: 0,
            startup_timeout_secs,
            timeout_secs: startup_timeout_secs,
            ..PythonExecuteToolConfig::default()
        };

        PythonWorkerRuntime {
            config,
            runtime: Some(Arc::new(ResolvedPythonRuntime {
                executable_path,
                runtime_root: None,
                environment,
                read_only_mounts: vec![],
            })),
        }
    }

    #[test]
    fn worker_startup_args_keep_isolated_mode_without_runtime_python_env() {
        let runtime = ResolvedPythonRuntime {
            executable_path: "python3".into(),
            runtime_root: None,
            environment: BTreeMap::from([("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string())]),
            read_only_mounts: vec![],
        };

        assert_eq!(
            worker_python_startup_args(&runtime),
            ["-I", "-B", "-S", "-u", "-"]
        );
    }

    #[test]
    fn worker_startup_args_drop_isolated_mode_for_bundled_runtime_env() {
        let runtime = ResolvedPythonRuntime {
            executable_path: "python3".into(),
            runtime_root: Some("/tmp/swage-python".into()),
            environment: BTreeMap::from([
                ("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string()),
                ("PYTHONHOME".to_string(), "/tmp/swage-python".to_string()),
                (
                    "PYTHONPATH".to_string(),
                    "/tmp/swage-python/lib".to_string(),
                ),
            ]),
            read_only_mounts: vec![],
        };

        assert_eq!(
            worker_python_startup_args(&runtime),
            ["-B", "-S", "-u", "-"]
        );
    }

    #[tokio::test]
    async fn python_execute_uses_shared_globals_and_locals_namespace() {
        let runtime = unsandboxed_test_runtime(5);
        let mut worker = runtime
            .spawn_ready_worker(false)
            .await
            .expect("worker should start");
        let working_directory = TempDir::new().expect("temp dir");

        let execution = runtime
            .execute_python(
                &mut worker,
                "x = 1\n\ndef f():\n    print(x)\n\nf()\n",
                working_directory.path(),
                &NoopToolHost,
            )
            .await
            .expect("python execution should succeed");

        assert_eq!(execution.exception_type, None);
        assert_eq!(execution.traceback, None);
        assert_eq!(execution.stdout, "1\n");

        if worker.child.is_running() {
            worker.force_kill().await;
        }
    }

    #[tokio::test]
    async fn python_execute_allows_standard_library_imports() {
        let runtime = unsandboxed_test_runtime(5);
        let mut worker = runtime
            .spawn_ready_worker(false)
            .await
            .expect("worker should start");
        let working_directory = TempDir::new().expect("temp dir");

        let execution = runtime
            .execute_python(
                &mut worker,
                "import math\nprint(math.sqrt(16))\n",
                working_directory.path(),
                &NoopToolHost,
            )
            .await
            .expect("python execution should succeed");

        assert_eq!(execution.exception_type, None);
        assert_eq!(execution.traceback, None);
        assert_eq!(execution.stdout, "4.0\n");

        if worker.child.is_running() {
            worker.force_kill().await;
        }
    }

    #[tokio::test]
    async fn python_execute_has_standard_builtins_and_no_memory_helpers() {
        let runtime = unsandboxed_test_runtime(5);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let directory = TempDir::new().unwrap();
        let execution = runtime
            .execute_python(
                &mut worker,
                r#"
import swage
with open("values", "w") as values:
    values.write("1.24")
with open("values") as values:
    numbers = list(map(float, values))
print(type(numbers).__name__, round(numbers[0], 1), globals()["swage"] is swage)
print([name for name in dir(swage) if name.startswith("memory_")])
"#,
                directory.path(),
                &NoopToolHost,
            )
            .await
            .unwrap();
        assert_eq!(execution.exception_type, None, "{:?}", execution.traceback);
        assert_eq!(execution.stdout, "list 1.2 True\n[]\n");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn aborting_an_execution_that_owns_the_worker_terminates_it() {
        struct BlockingToolHost(tokio::sync::Notify);

        #[async_trait]
        impl NestedToolHost for BlockingToolHost {
            async fn dispatch_tool(
                &self,
                _name: &str,
                _arguments: Value,
            ) -> Result<Value, WorkerToolError> {
                self.0.notify_one();
                std::future::pending().await
            }
        }

        let runtime = unsandboxed_test_runtime(10);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let pid = worker.pid();
        let directory = TempDir::new().unwrap();
        let host = Arc::new(BlockingToolHost(tokio::sync::Notify::new()));
        let execution = tokio::spawn({
            let host = Arc::clone(&host);
            async move {
                runtime
                    .execute_python(
                        &mut worker,
                        "swage.shell('echo waiting')",
                        directory.path(),
                        host.as_ref(),
                    )
                    .await
            }
        });

        tokio::time::timeout(Duration::from_secs(5), host.0.notified())
            .await
            .expect("execution should reach the nested tool");
        execution.abort();
        assert!(execution.await.unwrap_err().is_cancelled());
        let path = PathBuf::from(format!("/proc/{pid}"));
        tokio::time::timeout(Duration::from_secs(5), async {
            while path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cancelled worker should exit and be reaped");
    }

    #[tokio::test]
    async fn python_execute_uses_requested_working_directory() {
        let runtime = unsandboxed_test_runtime(5);
        let mut worker = runtime
            .spawn_ready_worker(false)
            .await
            .expect("worker should start");
        let working_directory = TempDir::new().expect("temp dir");

        let execution = runtime
            .execute_python(
                &mut worker,
                "import os\nprint(os.getcwd())\n",
                working_directory.path(),
                &NoopToolHost,
            )
            .await
            .expect("python execution should succeed");

        assert_eq!(execution.exception_type, None);
        assert_eq!(execution.traceback, None);
        assert_eq!(
            execution.stdout,
            format!("{}\n", working_directory.path().display())
        );

        if worker.child.is_running() {
            worker.force_kill().await;
        }
    }

    /// A nested call the program waits on — such as one waiting on the
    /// person's answer — is the host's time, not the program's: it runs to
    /// its end however long it takes, and the program then finishes.
    #[tokio::test]
    async fn a_nested_call_outlasting_the_budget_is_not_cut_short() {
        struct SlowToolHost;

        #[async_trait]
        impl NestedToolHost for SlowToolHost {
            async fn dispatch_tool(
                &self,
                _name: &str,
                _arguments: Value,
            ) -> Result<Value, WorkerToolError> {
                tokio::time::sleep(Duration::from_millis(2500)).await;
                Ok(serde_json::json!({ "output": "answered" }))
            }
        }

        let runtime = unsandboxed_test_runtime(1);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let directory = TempDir::new().unwrap();
        let execution = runtime
            .execute_python(
                &mut worker,
                "print(swage.shell('echo waiting')['output'])",
                directory.path(),
                &SlowToolHost,
            )
            .await
            .expect("the program finishes after its nested call");
        assert_eq!(execution.exception_type, None, "{:?}", execution.traceback);
        assert_eq!(execution.stdout, "answered\n");
    }

    #[tokio::test]
    async fn execution_timeout_force_kills_the_worker_before_returning() {
        let runtime = unsandboxed_test_runtime(1);
        let mut worker = runtime
            .spawn_ready_worker(false)
            .await
            .expect("worker should start");

        let execution = runtime
            .run_payload_with_timeout(
                &mut worker,
                ExecutePayload::PythonExecute {
                    code: "while True:\n    pass\n".to_string(),
                    working_directory: "/tmp".to_string(),
                },
                Duration::from_secs(1),
                None,
            )
            .await;

        assert!(
            matches!(execution, Err(PythonWorkerError::ExecutionTimeout(1))),
            "expected execution timeout, got {execution:?}"
        );

        tokio::time::timeout(Duration::from_secs(2), async {
            while worker.child.is_running() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("timed-out worker should be terminated promptly");
    }

    #[tokio::test]
    async fn startup_timeout_kills_startup_failed_worker_before_returning() {
        let temp_dir = TempDir::new().expect("temp dir");
        let termination_file = temp_dir.path().join("worker-terminated");
        let script_path = temp_dir.path().join("hung-worker.sh");
        fs::write(
            &script_path,
            "#!/bin/sh\nsleep 30 &\nchild=$!\ntrap 'kill \"$child\"; wait \"$child\"; printf terminated > \"$SWAGE_TEST_TERMINATION_FILE\"; exit 0' TERM\nwait \"$child\"\n",
        )
        .expect("script should be written");
        fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
            .expect("script should be executable");

        let runtime = custom_test_runtime(
            script_path,
            1,
            BTreeMap::from([(
                "SWAGE_TEST_TERMINATION_FILE".to_string(),
                termination_file.display().to_string(),
            )]),
        );

        let result = runtime.spawn_ready_worker(false).await;

        assert!(matches!(result, Err(PythonWorkerError::StartupTimeout(1))));
        assert_eq!(
            fs::read_to_string(&termination_file)
                .expect("worker termination must complete before startup returns"),
            "terminated"
        );
    }
}
