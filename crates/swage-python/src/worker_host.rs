use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tempfile::TempDir;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::process::Command;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use uuid::Uuid;

use swage_config::model::PythonExecuteToolConfig;
use swage_sandbox::{ChildProcessManager, EgressSetup, SandboxConfig, find_bwrap};

use crate::runtime_resolver::{PythonRuntimeError, ResolvedPythonRuntime};
use crate::worker_protocol::{
    ExecutePayload, HostToWorkerMessage, WorkerToHostMessage, WorkerToolError,
};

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
    /// The worker ended without saying so, before the program was done.
    #[error("the program's interpreter ended before the program finished")]
    Ended,
    #[error("worker startup timed out after {0}s")]
    StartupTimeout(u64),
    #[error("worker execution timed out after {0}s")]
    ExecutionTimeout(u64),
    #[error("Python program stopped before it finished")]
    Stopped,
    /// The program finished, and its worker did not then end on its own:
    /// it was killed, so what the program had left to do on exit — its
    /// exit handlers, and writes they would have flushed — may not have run.
    #[error(
        "the program finished, but its interpreter did not exit in time and was killed, so its exit handlers may not have run: {0}"
    )]
    ExitCutOff(String),
    /// The program finished, and its interpreter then exited abnormally.
    #[error(
        "the program finished, but its interpreter then exited abnormally ({0}), so what it did on exit may not have completed"
    )]
    ExitFailed(String),
}

/// How a program run ended. What it printed went to the run's
/// [`PrintoutSink`].
#[derive(Debug, Default)]
pub struct PythonExecutionResult {
    pub exception_type: Option<String>,
    pub traceback: Option<String>,
    /// Why the program ended before it finished, where it did.
    pub interruption: Option<PythonWorkerError>,
    /// Why the printout could not all be collected, where it could not:
    /// reading it failed, or something the program started outside its
    /// process group still held it open when collection had to end.
    pub output_incomplete: Option<String>,
}

/// A program run whose printout was collected whole, for a caller that
/// bounds nothing.
#[derive(Debug)]
pub struct CollectedExecution {
    pub result: PythonExecutionResult,
    pub stdout: String,
}

/// Where a program's printout goes as it is read. The gateway's sink keeps a
/// bounded part of it in memory and saves the rest, byte for byte.
///
/// `drain` reads `stream` to its end. It may be dropped part-way, at the
/// deadline for collecting the printout, so whatever it has read must
/// already be held in the sink, never only in the future.
#[async_trait]
pub trait PrintoutSink: Send {
    async fn drain(&mut self, stream: &mut (dyn AsyncRead + Unpin + Send)) -> std::io::Result<()>;
}

/// The whole printout, held in memory.
#[async_trait]
impl PrintoutSink for Vec<u8> {
    async fn drain(&mut self, stream: &mut (dyn AsyncRead + Unpin + Send)) -> std::io::Result<()> {
        let mut buffer = [0u8; 8192];
        loop {
            let read = stream.read(&mut buffer).await?;
            if read == 0 {
                return Ok(());
            }
            self.extend_from_slice(&buffer[..read]);
        }
    }
}

#[async_trait]
pub trait NestedToolHost: Send + Sync {
    async fn dispatch_tool(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value, WorkerToolError>;

    /// The program is being stopped while it waits on a call this host is
    /// running: stop that call, which is to answer by `answer_by`. The
    /// call's dispatch is awaited until then and dropped after. A host whose
    /// calls cannot answer a stop leaves this as it is, and its call is
    /// dropped at `answer_by`.
    fn stop_dispatch(&self, _answer_by: Instant) {}
}

#[derive(Debug, Clone)]
pub struct PythonWorkerRuntime {
    config: PythonExecuteToolConfig,
    runtime: Arc<ResolvedPythonRuntime>,
}

impl PythonWorkerRuntime {
    pub fn new(config: PythonExecuteToolConfig) -> Result<Self, PythonWorkerError> {
        let runtime = ResolvedPythonRuntime::resolve(&config)?;
        Ok(Self {
            config,
            runtime: Arc::new(runtime),
        })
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
        };
        self.spawn_worker(placement, egress).await
    }

    async fn spawn_worker(
        &self,
        placement: Placement,
        egress: Option<EgressSetup>,
    ) -> Result<ReadyWorker, PythonWorkerError> {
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
                build_sandboxed_command(&self.runtime, &worker_dir, policy, proxy.as_ref())?
            }
            // A worker outside bubblewrap leads a process group of its own,
            // which everything the program starts joins, so ending the
            // group ends all of it (`WorkerProcess`).
            Placement::Governed(policy) => {
                let mut command = build_governed_command(&self.runtime, &worker_dir, policy)?;
                command.kill_on_drop(true).process_group(0);
                adopt_orphans(&mut command);
                command
            }
            Placement::Host => {
                let mut command = build_unsandboxed_command(&self.runtime, &worker_dir);
                command.kill_on_drop(true).process_group(0);
                adopt_orphans(&mut command);
                command
            }
        };

        if let Some(bridge) = &bridge {
            command.envs(bridge.endpoint.environment());
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = WorkerProcess {
            child: ChildProcessManager::spawn(command).map_err(|error| {
                PythonWorkerError::SpawnFailed(format!("child spawn failed: {error}"))
            })?,
            sandboxed,
            reaped: false,
            own: Vec::new(),
        };

        let errors = child.child.take_stderr().map(StartupErrors::read_from);

        if !sandboxed {
            let stdin = match child.child.take_stdin() {
                Some(stdin) => stdin,
                None => {
                    child.end().await;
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
            // Each worker has its own listener. The bootstrap connects
            // the control socket first and the printout second, before user code.
            let accept = async || {
                let limit = Duration::from_secs(self.config.startup_timeout_secs);
                tokio::select! {
                    biased;
                    accepted = listener.accept() => accepted
                        .map(|(stream, _)| stream)
                        .map_err(|error| PythonWorkerError::SpawnFailed(error.to_string())),
                    ended = child.exited(limit) => Err(if ended {
                        PythonWorkerError::Ended
                    } else {
                        PythonWorkerError::StartupTimeout(self.config.startup_timeout_secs)
                    }),
                }
            };
            let mut transport = WorkerTransport::new(accept().await?);
            match transport
                .receive_timeout(Duration::from_secs(self.config.startup_timeout_secs))
                .await?
            {
                WorkerToHostMessage::Ready => Ok((transport, accept().await?)),
                WorkerToHostMessage::Error { message } => Err(PythonWorkerError::Protocol(message)),
                other => Err(PythonWorkerError::Protocol(format!(
                    "expected ready message, got {other:?}"
                ))),
            }
        }
        .await;

        match startup_result {
            Ok((transport, stdout)) => Ok(ReadyWorker {
                child: child.with_own_processes_found(),
                stdout: Some(stdout),
                transport,
                uses_worker_directory: sandboxed && !scoped,
                program_environment: Default::default(),
                _egress_proxy: proxy,
                _egress_bridge: bridge,
                _worker_dir: worker_dir,
            }),
            Err(error) => {
                child.end().await;
                let said = match errors {
                    Some(errors) => errors.said().await,
                    None => String::new(),
                };
                Err(match error {
                    // No program had been given to it yet.
                    PythonWorkerError::Ended => PythonWorkerError::SpawnFailed(match &*said {
                        "" => "the interpreter ended before it was ready".into(),
                        said => format!("the interpreter ended before it was ready: {said}"),
                    }),
                    error => {
                        if !said.is_empty() {
                            tracing::warn!(%error, %said, "a Python worker did not start");
                        }
                        error
                    }
                })
            }
        }
    }

    /// Run `code` to its end or its time limit, holding its whole printout.
    pub async fn execute_python(
        &self,
        worker: &mut ReadyWorker,
        code: &str,
        logical_working_directory: &Path,
        tool_host: &dyn NestedToolHost,
    ) -> Result<CollectedExecution, PythonWorkerError> {
        let mut stdout = Vec::new();
        let result = self
            .execute_python_with_timeout(
                worker,
                code,
                logical_working_directory,
                tool_host,
                Duration::from_secs(self.config.timeout_secs),
                std::future::pending(),
                &mut stdout,
            )
            .await?;
        Ok(CollectedExecution {
            result,
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
        })
    }

    /// Run `code` until it ends, `timeout` runs out, or `stop` gives the
    /// instant by which a stopped program's result is due. Its printout
    /// goes to `printout` as it is written.
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_python_with_timeout(
        &self,
        worker: &mut ReadyWorker,
        code: &str,
        logical_working_directory: &Path,
        tool_host: &dyn NestedToolHost,
        timeout: Duration,
        stop: impl Future<Output = Instant>,
        printout: &mut dyn PrintoutSink,
    ) -> Result<PythonExecutionResult, PythonWorkerError> {
        let execution_working_directory =
            worker.execution_working_directory(logical_working_directory);
        let payload = ExecutePayload::PythonExecute {
            code: code.to_string(),
            working_directory: execution_working_directory.display().to_string(),
            environment: std::mem::take(&mut worker.program_environment),
        };
        self.run_payload_with_timeout(worker, payload, timeout, tool_host, stop, printout)
            .await
    }

    // `timeout` is the program's own running time. A nested tool call the
    // program waits on is the host's work — it may be waiting on the person,
    // under its question's own timer — so the clock stops while it runs and
    // the call is never abandoned part-way by the program's budget. When the
    // budget runs out the in-flight protocol receive is abandoned, because
    // this path immediately kills the worker and removes it from reuse.
    //
    // Where the program's end and a stop or the time limit are ready
    // together, the end is reported: the program finished. Between a stop
    // and the time limit, the stop is.
    //
    // A stop is answered by the instant it gives, out of which a nested
    // call still running is given the first half of what remains, and the
    // printout's collection half of what is left after the worker is
    // killed; the rest is the gateway's, to save the printout and reply.
    async fn run_payload_with_timeout(
        &self,
        worker: &mut ReadyWorker,
        payload: ExecutePayload,
        timeout: Duration,
        tool_host: &dyn NestedToolHost,
        stop: impl Future<Output = Instant>,
        printout: &mut dyn PrintoutSink,
    ) -> Result<PythonExecutionResult, PythonWorkerError> {
        let request_id = Uuid::new_v4().to_string();
        worker
            .transport
            .send(&HostToWorkerMessage::Execute {
                request_id: request_id.clone(),
                payload: Box::new(payload),
            })
            .await?;

        let mut output_stream = worker
            .stdout
            .take()
            .ok_or_else(|| PythonWorkerError::Protocol("worker output already consumed".into()))?;
        let stopped_by = std::sync::OnceLock::new();
        // The status socket may never answer. Drain the unbuffered printout
        // stream while waiting, including while a nested call is in progress.
        let run = async {
            tokio::pin!(stop);
            let status = worker
                .transport
                .program_status(&request_id, tool_host, timeout, &mut stop, &stopped_by)
                .await;
            // The worker is spent either way: it ends, and everything the
            // program started ends with it.
            let mut result = PythonExecutionResult::default();
            match status {
                Ok((exception_type, traceback)) => {
                    result.exception_type = exception_type;
                    result.traceback = traceback;
                    // What the program left running ends before its
                    // interpreter runs its exit handlers and exits.
                    worker.child.kill_program_processes();
                    if let Err(error) = worker.finish().await {
                        worker.child.kill().await;
                        result.interruption = Some(error);
                    }
                }
                Err(error) => {
                    worker.child.kill().await;
                    result.interruption = Some(error);
                }
            }
            result
        };
        let (mut result, drained) = {
            let read = printout.drain(&mut output_stream);
            tokio::pin!(read, run);
            tokio::select! {
                biased;
                result = &mut run => {
                    // The program and its group are gone, so the stream ends
                    // unless something that left the group holds it.
                    let deadline = match stopped_by.get().copied() {
                        Some(by) => halfway_to(by),
                        None => Instant::now() + OUTPUT_DRAIN_AFTER_END,
                    };
                    let drained = tokio::time::timeout_at(deadline, read).await;
                    (result, drained)
                }
                drained = &mut read => (run.await, Ok(drained)),
            }
        };
        result.output_incomplete = match drained {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(format!("Reading the program's printout failed: {error}")),
            Err(_) => Some(
                "Something the program started outside its process group still held its printout open, so what was written after the program ended was not collected."
                    .to_owned(),
            ),
        };
        Ok(result)
    }
}

/// How long a printout is still read once its program has ended and its
/// process group is gone, where no stop sets the time.
const OUTPUT_DRAIN_AFTER_END: Duration = Duration::from_secs(1);

/// The instant halfway from now to `by`.
fn halfway_to(by: Instant) -> Instant {
    let now = Instant::now();
    now + by.saturating_duration_since(now) / 2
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
#[derive(Debug, Clone)]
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
}

/// [`WorkerBoundary`] as a spawn sees it, where a warm sandboxed worker
/// takes a policy of its own directory alone.
enum Placement {
    Host,
    Sandboxed(Option<SandboxConfig>),
    Governed(SandboxConfig),
}

pub struct ReadyWorker {
    stdout: Option<UnixStream>,
    child: WorkerProcess,
    transport: WorkerTransport,
    uses_worker_directory: bool,
    program_environment: std::collections::BTreeMap<String, String>,
    _worker_dir: WorkerDirectory,
    _egress_proxy: Option<swage_sandbox::egress::EgressProxy>,
    _egress_bridge: Option<WorkerEgressBridge>,
}

impl ReadyWorker {
    /// Give the program this worker runs `environment` beside the worker's
    /// own, which was settled before any call took the worker.
    pub fn set_program_environment(&mut self, environment: &[(String, String)]) {
        self.program_environment = environment.iter().cloned().collect();
    }

    fn execution_working_directory<'a>(&'a self, logical_working_directory: &'a Path) -> &'a Path {
        if self.uses_worker_directory {
            // Sandboxed workers are pooled before a turn supplies its logical
            // workspace, so only the worker directory is guaranteed mounted.
            // Host-side nested tools still receive the logical workspace.
            self._worker_dir.work_dir()
        } else {
            logical_working_directory
        }
    }

    /// Ask the worker to exit, and end whatever it leaves running. A worker
    /// that does not exit in time is [`PythonWorkerError::ExitCutOff`], and
    /// one that exits abnormally [`PythonWorkerError::ExitFailed`].
    async fn finish(&mut self) -> Result<(), PythonWorkerError> {
        let cut_off = |error: PythonWorkerError| PythonWorkerError::ExitCutOff(error.to_string());
        let answer = async {
            self.transport.send(&HostToWorkerMessage::Shutdown).await?;
            self.transport.receive_timeout(Duration::from_secs(2)).await
        };
        let answer = match answer.await {
            // It went by itself, and was not killed for taking too long.
            Err(PythonWorkerError::Ended) => {
                let status = self
                    .child
                    .exit_after_shutdown(Duration::from_secs(2))
                    .await
                    .map_err(cut_off)?;
                return Err(PythonWorkerError::ExitFailed(status.to_string()));
            }
            answer => answer.map_err(cut_off)?,
        };
        match answer {
            WorkerToHostMessage::ShutdownAck => {
                let status = self
                    .child
                    .exit_after_shutdown(Duration::from_secs(2))
                    .await
                    .map_err(cut_off)?;
                if status.success() {
                    Ok(())
                } else {
                    Err(PythonWorkerError::ExitFailed(status.to_string()))
                }
            }
            other => Err(cut_off(PythonWorkerError::Protocol(format!(
                "expected shutdown_ack, got {other:?}"
            )))),
        }
    }

    /// End the worker, asking it first where it has not ended already.
    pub async fn terminate(&mut self) {
        if self.child.reaped {
            return;
        }
        if self.finish().await.is_err() {
            self.child.end().await;
        }
    }

    /// End the worker and everything it started at once.
    pub async fn force_kill(&mut self) {
        self.child.kill().await;
    }

    #[cfg(test)]
    pub fn pid(&self) -> u32 {
        self.child.child.pid()
    }
}

/// A worker's process, and everything the program it runs starts.
///
/// A worker outside bubblewrap leads a process group of its own. The group
/// is signalled only while its leader is unreaped, so its id cannot yet have
/// been given to another process. A sandboxed worker runs under the
/// supervisor, whose watchdog kills the supervisor's whole group when the
/// host closes its lifeline, the worker's stdin.
struct WorkerProcess {
    child: ChildProcessManager,
    sandboxed: bool,
    reaped: bool,
    /// The worker's own processes beneath the one the host started — the
    /// interpreter, which the bootstrap forks off while staying behind to
    /// hold everything beneath it (`_hold_descendants`), and any launcher
    /// between them — found once the worker is ready, before a program runs.
    own: Vec<u32>,
}

impl WorkerProcess {
    fn signal_group(&self, signal: libc::c_int) {
        if !self.sandboxed && !self.reaped {
            // Safety: the leader is unreaped, so its pid is still the
            // group's id and no other process's.
            unsafe { libc::kill(-(self.child.pid() as libc::pid_t), signal) };
        }
    }

    async fn reap(&mut self) -> Result<std::process::ExitStatus, PythonWorkerError> {
        let reaped = self.child.wait_for_exit().await;
        self.reaped = true;
        reaped.map_err(|error| PythonWorkerError::SpawnFailed(error.to_string()))
    }

    /// Note the worker's own processes: once it is ready and before any
    /// program runs, everything beneath the process the host started.
    fn with_own_processes_found(mut self) -> Self {
        if !self.sandboxed {
            self.own = live_descendants(self.child.pid());
        }
        self
    }

    /// Kill every process the worker started, the interpreter included,
    /// wherever its group or session: as their subreaper (`adopt_orphans`),
    /// the worker holds them all as descendants while it lives, however
    /// they were started.
    fn kill_descendants(&self) {
        self.kill_descendants_but(&[]);
    }

    /// Kill every process the program started, leaving the worker's own to
    /// shut down.
    fn kill_program_processes(&self) {
        self.kill_descendants_but(&self.own);
    }

    fn kill_descendants_but(&self, spared: &[u32]) {
        if self.sandboxed || self.reaped {
            return;
        }
        // A descendant may fork while it is being killed; a few rounds
        // catch what each one started.
        for _ in 0..16 {
            let mut descendants = live_descendants(self.child.pid());
            descendants.retain(|pid| !spared.contains(pid));
            if descendants.is_empty() {
                return;
            }
            for pid in descendants {
                // Safety: a live descendant of the unreaped worker has not
                // been reaped, so its pid is still its own.
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            }
        }
    }

    /// End the worker and everything it started now.
    async fn kill(&mut self) {
        if self.reaped {
            return;
        }
        if self.sandboxed {
            // Closing this pipe also works during bootstrap, before the
            // socket exists or Bubblewrap can propagate a signal to all its
            // children.
            drop(self.child.take_stdin());
        } else {
            self.kill_descendants();
            self.signal_group(libc::SIGKILL);
            // The leader too, should the group not have been its own.
            let _ = self.child.force_kill();
        }
        let _ = self.reap().await;
    }

    /// Ask the worker and everything it started to end, then end them.
    async fn end(&mut self) {
        if !self.sandboxed && !self.reaped {
            self.signal_group(libc::SIGTERM);
            let _ = self.exited(Duration::from_secs(2)).await;
        }
        self.kill().await;
    }

    /// After the worker acknowledged a shutdown: wait up to `limit` for it
    /// to exit on its own, then end what it leaves running.
    async fn exit_after_shutdown(
        &mut self,
        limit: Duration,
    ) -> Result<std::process::ExitStatus, PythonWorkerError> {
        if self.sandboxed {
            // Keep the sandbox's lifeline open while the worker exits.
            let _lifeline = self.child.take_stdin();
            tokio::time::timeout(limit, self.reap())
                .await
                .map_err(|_| {
                    PythonWorkerError::Protocol("worker did not exit after shutdown".into())
                })?
        } else {
            if !self.exited(limit).await {
                return Err(PythonWorkerError::Protocol(
                    "worker did not exit after shutdown".into(),
                ));
            }
            self.signal_group(libc::SIGKILL);
            self.reap().await
        }
    }

    /// Whether the leader exits within `limit`, leaving it unreaped so its
    /// group can still be signalled.
    async fn exited(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            // Safety: `info` is a plain C struct the call fills; WNOWAIT
            // leaves the child to be reaped by its handle.
            let exited = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                let polled = libc::waitid(
                    libc::P_PID,
                    self.child.pid() as libc::id_t,
                    &raw mut info,
                    libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
                );
                polled != 0 || info.si_pid() != 0
            };
            if exited {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

#[cfg(test)]
impl WorkerProcess {
    fn is_running(&mut self) -> bool {
        self.child.is_running()
    }
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        // The handle's own kill-on-drop ends the leader alone.
        self.kill_descendants();
        self.signal_group(libc::SIGKILL);
    }
}

/// Make the worker its descendants' subreaper, so a process the program
/// starts stays its descendant when the process that started it exits —
/// whatever session or group it moves to — and can be found and ended. The
/// bootstrap keeps the process the host started alive past the
/// interpreter, to end what the interpreter leaves when it exits.
fn adopt_orphans(command: &mut Command) {
    // Safety: prctl is async-signal-safe and allocates nothing; the
    // setting survives the exec that follows.
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// The processes descended from `root` that have not exited, from `/proc`.
fn live_descendants(root: u32) -> Vec<u32> {
    let mut processes = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        // Bytes, not text: the kernel cuts a process's name at 15 bytes,
        // which can leave half a character.
        let Ok(stat) = std::fs::read(entry.path().join("stat")) else {
            continue;
        };
        // `pid (comm) state ppid ...`, where comm may hold spaces or ')'.
        let Some(after) = stat
            .iter()
            .rposition(|&byte| byte == b')')
            .and_then(|end| std::str::from_utf8(&stat[end + 1..]).ok())
        else {
            continue;
        };
        let mut fields = after.split_whitespace();
        let (Some(state), Some(ppid)) = (fields.next(), fields.next()) else {
            continue;
        };
        if let Ok(ppid) = ppid.parse::<u32>() {
            processes.push((pid, ppid, matches!(state, "Z" | "X")));
        }
    }
    let mut found = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for &(pid, ppid, exited) in &processes {
            if ppid == parent && pid != root && !frontier.contains(&pid) {
                frontier.push(pid);
                if !exited {
                    found.push(pid);
                }
            }
        }
    }
    found
}

struct WorkerTransport {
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

    /// The program's own end, or why it did not reach it. A stop sets
    /// `stopped_by` to the instant it is to be answered by.
    async fn program_status(
        &mut self,
        request_id: &str,
        tool_host: &dyn NestedToolHost,
        timeout: Duration,
        stop: &mut std::pin::Pin<&mut impl Future<Output = Instant>>,
        stopped_by: &std::sync::OnceLock<Instant>,
    ) -> Result<(Option<String>, Option<String>), PythonWorkerError> {
        let mut remaining = timeout;
        loop {
            let waited_from = Instant::now();
            // The program's own message first, then a stop, then the limit.
            let message = tokio::select! {
                biased;
                message = self.receive() => message,
                by = stop.as_mut() => {
                    let _ = stopped_by.set(by);
                    return Err(PythonWorkerError::Stopped);
                }
                () = tokio::time::sleep(remaining) => {
                    return Err(PythonWorkerError::ExecutionTimeout(timeout.as_secs()));
                }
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

                    // A request that arrived together with a stop is not
                    // begun: the call would start with no stop raised.
                    tokio::select! {
                        biased;
                        by = stop.as_mut() => {
                            let _ = stopped_by.set(by);
                            return Err(PythonWorkerError::Stopped);
                        }
                        () = std::future::ready(()) => {}
                    }
                    let dispatch = tool_host.dispatch_tool(&tool_name, arguments);
                    tokio::pin!(dispatch);
                    // The stop is looked at before the call is polled, so
                    // the call is never polled on past a stop it has not
                    // been given, even where what it waited on became ready
                    // together with the stop.
                    let dispatched = tokio::select! {
                        biased;
                        by = stop.as_mut() => {
                            // The call keeps what it had done on its own
                            // record: it is stopped, and given the first
                            // half of the time left to answer.
                            let _ = stopped_by.set(by);
                            let call_by = halfway_to(by);
                            tool_host.stop_dispatch(call_by);
                            let _ = tokio::time::timeout_at(call_by, dispatch).await;
                            return Err(PythonWorkerError::Stopped);
                        }
                        dispatched = &mut dispatch => dispatched,
                    };
                    let reply = match dispatched {
                        Ok(result) => HostToWorkerMessage::DispatchToolResult {
                            request_id: request_id.to_owned(),
                            call_id,
                            result: Some(result),
                            error: None,
                        },
                        Err(error) => HostToWorkerMessage::DispatchToolResult {
                            request_id: request_id.to_owned(),
                            call_id,
                            result: None,
                            error: Some(error),
                        },
                    };
                    self.send(&reply).await?;
                }
                WorkerToHostMessage::ExecutionResult {
                    request_id: incoming_request_id,
                    exception_type,
                    traceback,
                } => {
                    if incoming_request_id != request_id {
                        return Err(PythonWorkerError::Protocol(
                            "execution_result request_id mismatch".into(),
                        ));
                    }

                    return Ok((exception_type, traceback));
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
    }

    async fn send(&mut self, message: &HostToWorkerMessage) -> Result<(), PythonWorkerError> {
        let mut line = serde_json::to_string(message)
            .map_err(|error| PythonWorkerError::Protocol(error.to_string()))?;
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .map_err(|error| transport_failed(&error))?;
        self.writer
            .flush()
            .await
            .map_err(|error| transport_failed(&error))
    }

    async fn receive(&mut self) -> Result<WorkerToHostMessage, PythonWorkerError> {
        let mut line = String::new();
        self.reader
            .read_line(&mut line)
            .await
            .map_err(|error| transport_failed(&error))?;
        // Nothing, or a message it was part-way through.
        if !line.ends_with('\n') {
            return Err(PythonWorkerError::Ended);
        }
        serde_json::from_str(line.trim_end())
            .map_err(|error| PythonWorkerError::Protocol(error.to_string()))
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

/// A read or a write that failed: because the worker is gone, or for the
/// reason the system gives.
fn transport_failed(error: &std::io::Error) -> PythonWorkerError {
    use std::io::ErrorKind::{BrokenPipe, ConnectionReset};
    match error.kind() {
        BrokenPipe | ConnectionReset => PythonWorkerError::Ended,
        _ => PythonWorkerError::Protocol(error.to_string()),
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
/// outside `/tmp`; the ports and local sockets the policy refuses are refused
/// as far as the kernel can. Its bootstrap
/// arrives on stdin as a host worker's does.
fn build_governed_command(
    runtime: &ResolvedPythonRuntime,
    worker_dir: &WorkerDirectory,
    mut policy: SandboxConfig,
) -> Result<Command, PythonWorkerError> {
    policy.write_paths.push(worker_dir.work_dir().to_owned());
    policy.reachable_sockets.push(worker_dir.socket_path());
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

/// The start of what a worker writes to its error output, where the
/// interpreter or the sandbox launcher says why one did not start. All of it
/// is read, so that nothing in the worker is held up writing there.
struct StartupErrors {
    start: Arc<Mutex<Vec<u8>>>,
    reading: JoinHandle<()>,
}

impl StartupErrors {
    const KEPT: usize = 4096;

    fn read_from(mut output: tokio::process::ChildStderr) -> Self {
        let start = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&start);
        let reading = tokio::spawn(async move {
            let mut buffer = [0; 1024];
            while let Ok(read @ 1..) = output.read(&mut buffer).await {
                let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
                let room = Self::KEPT - kept.len();
                kept.extend_from_slice(&buffer[..read.min(room)]);
            }
        });
        Self { start, reading }
    }

    /// What it said, once the worker has ended. Something it started may hold
    /// the output open after it.
    async fn said(self) -> String {
        let _ = tokio::time::timeout(Duration::from_secs(1), self.reading).await;
        let start = self.start.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&start).trim().to_owned()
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
            runtime: Arc::new(ResolvedPythonRuntime {
                executable_path,
                runtime_root: None,
                environment,
                read_only_mounts: vec![],
            }),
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
    async fn python_forwards_selected_tool_options_and_omits_defaults() {
        struct Echo;
        #[async_trait]
        impl NestedToolHost for Echo {
            async fn dispatch_tool(
                &self,
                tool: &str,
                args: Value,
            ) -> Result<Value, WorkerToolError> {
                Ok(serde_json::json!([tool, args]))
            }
        }
        let runtime = unsandboxed_test_runtime(5);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let directory = TempDir::new().unwrap();
        let code = r#"
assert swage.read_file("a") == ["file_read", {"path":"a"}]
assert swage.read_file("a", start_line=3,line_count=2)[1] == {"path":"a","start_line":3,"line_count":2}
assert swage.write_file("a","b",append=True)[1]["append"]
for wrapper, args in [(swage.read_file, ("a",)), (swage.write_file, ("a","b")),
                      (swage.edit_files, ([],)), (swage.list_files, ()),
                      (swage.search_files, ("X",))]:
    assert wrapper(*args, justification="why")[1]["justification"] == "why"
assert swage.list_files(glob="*.rs",offset_bytes=10)[1] == {"path":".","glob":"*.rs","offset_bytes":10}
assert swage.search_files("X",files_only=True,case_sensitive=False)[1] == {"path":".","pattern":"X","files_only":True,"case_sensitive":False}
assert swage.web_search("x",page=2,max_results=1)[1]["page"] == 2
assert swage.fetch_url("https://example.org",offset_bytes=5)[1]["offset_bytes"] == 5
print("checked")
"#;
        let execution = runtime
            .execute_python(&mut worker, code, directory.path(), &Echo)
            .await
            .unwrap();
        assert_eq!(execution.result.traceback, None);
        assert!(execution.result.interruption.is_none());
        // Every assertion above ran.
        assert_eq!(execution.stdout, "checked\n");
        if worker.child.is_running() {
            worker.force_kill().await;
        }
    }

    #[tokio::test]
    async fn the_printout_includes_standard_error_from_python_and_its_children() {
        let runtime = unsandboxed_test_runtime(5);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let directory = TempDir::new().unwrap();
        let execution = runtime
            .execute_python(
                &mut worker,
                r#"import subprocess, sys
print("first")
print("second", file=sys.stderr)
subprocess.run(["sh", "-c", "echo third >&2"], check=True)
print("fourth")
"#,
                directory.path(),
                &NoopToolHost,
            )
            .await
            .unwrap();
        assert_eq!(execution.result.traceback, None);
        assert_eq!(execution.stdout, "first\nsecond\nthird\nfourth\n");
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

        assert_eq!(execution.result.exception_type, None);
        assert_eq!(execution.result.traceback, None);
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

        assert_eq!(execution.result.exception_type, None);
        assert_eq!(execution.result.traceback, None);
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
        assert_eq!(
            execution.result.exception_type, None,
            "{:?}",
            execution.result.traceback
        );
        assert_eq!(execution.stdout, "list 1.2 True\n[]\n");
    }

    /// A host whose call never returns, and which notes when it is asked
    /// to stop it.
    #[derive(Default)]
    struct BlockingToolHost {
        dispatched: tokio::sync::Notify,
        stopped_by: std::sync::Mutex<Option<Instant>>,
    }

    #[async_trait]
    impl NestedToolHost for BlockingToolHost {
        async fn dispatch_tool(
            &self,
            _name: &str,
            _arguments: Value,
        ) -> Result<Value, WorkerToolError> {
            self.dispatched.notify_one();
            std::future::pending().await
        }

        fn stop_dispatch(&self, answer_by: Instant) {
            *self.stopped_by.lock().unwrap() = Some(answer_by);
        }
    }

    /// A program stopped while it waits on a call that never answers is
    /// answered within the stop's window, with its printout, and the call
    /// was told to stop by the first half of that window.
    #[tokio::test]
    async fn stop_while_waiting_on_a_tool_returns_the_printout_within_the_window() {
        let runtime = unsandboxed_test_runtime(10);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let directory = TempDir::new().unwrap();
        let host = BlockingToolHost::default();
        let window = Duration::from_millis(200);
        let answer_by = std::cell::Cell::new(None);
        let mut stdout = Vec::new();
        let run = runtime.execute_python_with_timeout(
            &mut worker,
            "print('x'*100000, end='')\nswage.shell('waiting')",
            directory.path(),
            &host,
            Duration::from_secs(10),
            async {
                host.dispatched.notified().await;
                let by = Instant::now() + window;
                answer_by.set(Some(by));
                by
            },
            &mut stdout,
        );
        let result = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap()
            .unwrap();
        let by = answer_by.get().unwrap();
        assert!(Instant::now() <= by, "answered after the stop's window");
        let call_by = host.stopped_by.lock().unwrap().unwrap();
        assert!(call_by <= by - window / 2 + Duration::from_millis(5));
        assert_eq!(stdout, "x".repeat(100_000).as_bytes());
        assert!(matches!(
            result.interruption,
            Some(PythonWorkerError::Stopped)
        ));
        assert_eq!(result.output_incomplete, None);
    }

    /// A host whose call waits on a handover and then runs, unless it was
    /// told to stop first, as a gateway call that attends its stop does.
    #[derive(Default)]
    struct HandoverToolHost {
        asked: std::sync::atomic::AtomicBool,
        handover: tokio::sync::Notify,
        stopped: std::sync::atomic::AtomicBool,
        ran: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl NestedToolHost for HandoverToolHost {
        async fn dispatch_tool(
            &self,
            _name: &str,
            _arguments: Value,
        ) -> Result<Value, WorkerToolError> {
            use std::sync::atomic::Ordering;
            self.asked.store(true, Ordering::SeqCst);
            self.handover.notified().await;
            if self.stopped.load(Ordering::SeqCst) {
                return Err(WorkerToolError {
                    message: "not run: the program was stopped".into(),
                    result: None,
                });
            }
            self.ran.store(true, Ordering::SeqCst);
            Ok(Value::Null)
        }

        fn stop_dispatch(&self, _answer_by: Instant) {
            self.stopped
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Poll `future` once, saying whether it is still pending.
    async fn poll_once<F: Future>(future: std::pin::Pin<&mut F>) -> bool {
        let mut future = Some(future);
        std::future::poll_fn(|cx| {
            std::task::Poll::Ready(future.take().unwrap().poll(cx).is_pending())
        })
        .await
    }

    /// A call whose handover, or whose very request, is ready together
    /// with the stop is given the stop before it is polled, or never
    /// begun: nothing a stopped program's call had not begun is started.
    #[tokio::test]
    async fn a_call_ready_together_with_the_stop_does_not_run() {
        use std::sync::atomic::Ordering;
        let directory = TempDir::new().unwrap();
        let marker = directory.path().join("asking");
        let code = format!(
            "open({:?}, 'w').close()\nswage.shell('w')\n",
            marker.display().to_string()
        );
        for request_with_the_stop in [false, true] {
            let _ = fs::remove_file(&marker);
            let runtime = unsandboxed_test_runtime(10);
            let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
            let host = HandoverToolHost::default();
            let (raise, raised) = tokio::sync::oneshot::channel::<()>();
            let mut stdout = Vec::new();
            let mut run = std::pin::pin!(runtime.execute_python_with_timeout(
                &mut worker,
                &code,
                directory.path(),
                &host,
                Duration::from_secs(10),
                async {
                    raised.await.unwrap();
                    Instant::now() + Duration::from_millis(200)
                },
                &mut stdout,
            ));
            if request_with_the_stop {
                // Sent the program, then left unpolled until its request
                // is waiting together with the stop.
                assert!(poll_once(run.as_mut()).await);
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !marker.exists() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("the program runs");
                tokio::time::sleep(Duration::from_millis(300)).await;
                host.handover.notify_one();
                raise.send(()).unwrap();
            } else {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while poll_once(run.as_mut()).await && !host.asked.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("the call is asked for");
                // The stop is raised and the handover released before the
                // call is next polled.
                raise.send(()).unwrap();
                host.handover.notify_one();
            }
            let result = run.await.unwrap();
            assert!(
                matches!(result.interruption, Some(PythonWorkerError::Stopped)),
                "{:?}",
                result.interruption
            );
            assert!(
                !host.ran.load(Ordering::SeqCst),
                "the call ran after the stop (request with the stop: {request_with_the_stop})"
            );
            if request_with_the_stop {
                assert!(!host.asked.load(Ordering::SeqCst), "the call was begun");
            }
        }
    }

    /// Wait for `pid` to be gone, as far as `/proc` shows.
    async fn gone(pid: &str) -> bool {
        let path = PathBuf::from(format!("/proc/{pid}"));
        tokio::time::timeout(Duration::from_secs(5), async {
            while path.exists()
                && !fs::read_to_string(path.join("stat"))
                    .is_ok_and(|stat| stat.split(' ').nth(2) == Some("Z"))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok()
    }

    /// A process the program started, holding the printout open, ends with
    /// the program at its time limit, and the printout is then whole.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_process_the_program_started_ends_at_its_time_limit() {
        let runtime = unsandboxed_test_runtime(1);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let mut stdout = Vec::new();
        let result = runtime
            .execute_python_with_timeout(
                &mut worker,
                "import subprocess\nchild = subprocess.Popen(['sleep', '30'])\nprint(child.pid, flush=True)\nwhile True:\n    pass\n",
                Path::new("/tmp"),
                &NoopToolHost,
                Duration::from_secs(1),
                std::future::pending(),
                &mut stdout,
            )
            .await
            .unwrap();
        assert!(matches!(
            result.interruption,
            Some(PythonWorkerError::ExecutionTimeout(1))
        ));
        assert_eq!(result.output_incomplete, None);
        let pid = String::from_utf8(stdout).unwrap();
        assert!(gone(pid.trim()).await, "the program's child outlived it");
    }

    /// A process the program started and left running ends with the
    /// program when the program finishes too.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_process_the_program_left_running_ends_when_it_finishes() {
        let runtime = unsandboxed_test_runtime(5);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let execution = runtime
            .execute_python(
                &mut worker,
                "import subprocess\nprint(subprocess.Popen(['sleep', '30'], stdout=subprocess.DEVNULL).pid)\n",
                Path::new("/tmp"),
                &NoopToolHost,
            )
            .await
            .unwrap();
        assert!(execution.result.interruption.is_none());
        assert!(
            gone(execution.stdout.trim()).await,
            "the program's child outlived it"
        );
    }

    /// A process the program started in a session of its own, outside its
    /// process group, ends with the program at a Stop and at its time limit,
    /// and so cannot hold the printout open.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_process_in_a_new_session_ends_at_a_stop_and_at_the_time_limit() {
        let code = "import subprocess, time\nchild = subprocess.Popen(['sleep', '30'], start_new_session=True)\nprint(child.pid, flush=True)\ntime.sleep(30)\n";
        for stopped in [true, false] {
            let runtime = unsandboxed_test_runtime(1);
            let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
            let mut stdout = Vec::new();
            let result = runtime
                .execute_python_with_timeout(
                    &mut worker,
                    code,
                    Path::new("/tmp"),
                    &NoopToolHost,
                    Duration::from_secs(if stopped { 30 } else { 1 }),
                    async {
                        if !stopped {
                            std::future::pending::<()>().await;
                        }
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        Instant::now() + Duration::from_millis(200)
                    },
                    &mut stdout,
                )
                .await
                .unwrap();
            assert_eq!(result.output_incomplete, None, "stopped: {stopped}");
            let pid = String::from_utf8(stdout).unwrap();
            assert!(
                gone(pid.trim()).await,
                "the program's child outlived it (stopped: {stopped})"
            );
        }
    }

    /// Where a Stop and the time limit are both due when the run is next
    /// looked at, the Stop is reported.
    #[tokio::test(flavor = "current_thread")]
    async fn a_stop_due_with_the_time_limit_is_reported_as_a_stop() {
        let runtime = unsandboxed_test_runtime(1);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let mut stdout = Vec::new();
        let run = runtime.execute_python_with_timeout(
            &mut worker,
            "import time\ntime.sleep(30)\n",
            Path::new("/tmp"),
            &NoopToolHost,
            Duration::from_secs(1),
            async {
                tokio::time::sleep(Duration::from_millis(1200)).await;
                Instant::now() + Duration::from_millis(200)
            },
            &mut stdout,
        );
        tokio::pin!(run);
        // Polled once, which starts the run and its two timers.
        assert!(
            tokio::time::timeout(Duration::ZERO, run.as_mut())
                .await
                .is_err()
        );
        // Neither timer is looked at until both are due.
        std::thread::sleep(Duration::from_millis(1500));
        let result = run.await.unwrap();
        assert!(
            matches!(result.interruption, Some(PythonWorkerError::Stopped)),
            "{:?}",
            result.interruption
        );
    }

    /// A process in a session of its own ends with the program when the
    /// interpreter exits before it can be swept: abruptly in the program,
    /// or after a handler run at exit started it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_process_started_as_the_interpreter_exits_ends_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let start = format!(
            "import subprocess\ndef start():\n    child = subprocess.Popen(['sleep', '30'], start_new_session=True, stdout=subprocess.DEVNULL)\n    open({:?}, 'w').write(str(child.pid))\n",
            pid_file.display().to_string()
        );
        for (exit, code) in [
            (
                "abrupt",
                format!("{start}import os\nstart()\nos._exit(7)\n"),
            ),
            (
                "at exit",
                format!("{start}import atexit\natexit.register(start)\n"),
            ),
        ] {
            let _ = fs::remove_file(&pid_file);
            let runtime = unsandboxed_test_runtime(5);
            let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
            let _ = runtime
                .execute_python(&mut worker, &code, Path::new("/tmp"), &NoopToolHost)
                .await;
            let pid = fs::read_to_string(&pid_file).expect("the child was started");
            assert!(
                gone(pid.trim()).await,
                "the child outlived the program ({exit})"
            );
        }
    }

    /// A process whose name the kernel cuts part-way through a character
    /// is found and ended like any other.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_process_whose_name_is_cut_mid_character_ends_with_the_program() {
        let dir = tempfile::tempdir().unwrap();
        let named = dir.path().join("12345678901234é");
        std::os::unix::fs::symlink(which_sleep().expect("sleep is installed"), &named).unwrap();
        let code = format!(
            "import subprocess, time\nprint(subprocess.Popen([{:?}, '30'], start_new_session=True, stdout=subprocess.DEVNULL).pid, flush=True)\ntime.sleep(30)\n",
            named.display().to_string()
        );
        let runtime = unsandboxed_test_runtime(1);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let mut stdout = Vec::new();
        let result = runtime
            .execute_python_with_timeout(
                &mut worker,
                &code,
                Path::new("/tmp"),
                &NoopToolHost,
                Duration::from_secs(1),
                std::future::pending(),
                &mut stdout,
            )
            .await
            .unwrap();
        assert!(matches!(
            result.interruption,
            Some(PythonWorkerError::ExecutionTimeout(_))
        ));
        let pid = String::from_utf8(stdout).unwrap();
        assert!(gone(pid.trim()).await, "the child outlived the program");
    }

    fn which_sleep() -> Option<PathBuf> {
        ["/usr/bin/sleep", "/bin/sleep"]
            .into_iter()
            .map(PathBuf::from)
            .find(|path| path.exists())
    }

    #[tokio::test]
    async fn an_interpreter_that_ends_part_way_is_said_to_have_ended() {
        let runtime = unsandboxed_test_runtime(5);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let execution = runtime
            .execute_python(
                &mut worker,
                "import os\nprint(123, flush=True)\nos.kill(os.getpid(), 9)\n",
                Path::new("/tmp"),
                &NoopToolHost,
            )
            .await
            .unwrap();
        assert_eq!(execution.stdout, "123\n");
        assert!(
            matches!(
                execution.result.interruption,
                Some(PythonWorkerError::Ended)
            ),
            "{:?}",
            execution.result.interruption
        );
    }

    /// Kills the interpreter that asked for the call, and waits for it to go.
    #[cfg(target_os = "linux")]
    struct EndsTheInterpreter;

    #[cfg(target_os = "linux")]
    #[async_trait]
    impl NestedToolHost for EndsTheInterpreter {
        async fn dispatch_tool(&self, _: &str, arguments: Value) -> Result<Value, WorkerToolError> {
            let pid = arguments["path"].as_str().unwrap().parse::<u32>().unwrap();
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            assert!(gone(&pid.to_string()).await);
            Ok(Value::Null)
        }
    }

    /// The host finds the interpreter gone as it writes: the answer to a call
    /// the program made, and the program itself to a worker kept ready.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_interpreter_gone_before_it_is_written_to_is_said_to_have_ended() {
        let runtime = unsandboxed_test_runtime(5);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let execution = runtime
            .execute_python(
                &mut worker,
                "import os\nswage.read_file(str(os.getpid()))\n",
                Path::new("/tmp"),
                &EndsTheInterpreter,
            )
            .await
            .unwrap();
        assert!(
            matches!(
                execution.result.interruption,
                Some(PythonWorkerError::Ended)
            ),
            "{:?}",
            execution.result.interruption
        );

        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        worker.child.kill().await;
        let error = runtime
            .execute_python(&mut worker, "print(1)", Path::new("/tmp"), &NoopToolHost)
            .await
            .unwrap_err();
        assert!(matches!(error, PythonWorkerError::Ended), "{error}");
    }

    #[tokio::test]
    async fn a_message_cut_off_by_the_interpreters_end_is_its_end() {
        let (host, mut worker) = UnixStream::pair().unwrap();
        let mut transport = WorkerTransport::new(host);
        worker.write_all(b"{\"type\":").await.unwrap();
        drop(worker);
        let error = transport.receive().await.unwrap_err();
        assert!(matches!(error, PythonWorkerError::Ended), "{error}");
    }

    /// The program had finished, so its end is not taken for the program's,
    /// nor said to have been a kill for taking too long.
    #[tokio::test]
    async fn an_interpreter_gone_before_it_is_told_to_exit_exited_abnormally() {
        let runtime = unsandboxed_test_runtime(5);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        worker.child.signal_group(libc::SIGKILL);
        assert!(worker.child.exited(Duration::from_secs(5)).await);
        let error = worker.finish().await.unwrap_err();
        assert!(matches!(error, PythonWorkerError::ExitFailed(_)), "{error}");
    }

    /// An interpreter that exits abnormally after the program finished is
    /// not reported as having run to its end.
    #[tokio::test]
    async fn an_abnormal_exit_after_the_program_is_not_reported_finished() {
        let runtime = unsandboxed_test_runtime(5);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let execution = runtime
            .execute_python(
                &mut worker,
                "import atexit, os\natexit.register(os._exit, 7)\nprint(123)\n",
                Path::new("/tmp"),
                &NoopToolHost,
            )
            .await
            .unwrap();
        assert_eq!(execution.stdout, "123\n");
        assert!(
            matches!(
                execution.result.interruption,
                Some(PythonWorkerError::ExitFailed(_))
            ),
            "{:?}",
            execution.result.interruption
        );
    }

    /// A program that raised keeps its traceback when its exit is then
    /// cut off.
    #[tokio::test]
    async fn an_exception_is_kept_when_the_exit_is_cut_off() {
        let runtime = unsandboxed_test_runtime(5);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let execution = runtime
            .execute_python(
                &mut worker,
                "import atexit, time\natexit.register(time.sleep, 30)\nraise ValueError(42)\n",
                Path::new("/tmp"),
                &NoopToolHost,
            )
            .await
            .unwrap();
        assert_eq!(
            execution.result.exception_type.as_deref(),
            Some("ValueError")
        );
        assert!(
            execution
                .result
                .traceback
                .is_some_and(|traceback| traceback.contains("ValueError: 42"))
        );
        assert!(matches!(
            execution.result.interruption,
            Some(PythonWorkerError::ExitCutOff(_))
        ));
    }

    /// A program whose exit handlers outlast the worker's shutdown is not
    /// reported as having run to its end.
    #[tokio::test]
    async fn a_program_whose_exit_is_cut_off_is_not_reported_finished() {
        let runtime = unsandboxed_test_runtime(5);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let execution = runtime
            .execute_python(
                &mut worker,
                "import atexit, time\natexit.register(time.sleep, 30)\nprint('done')\n",
                Path::new("/tmp"),
                &NoopToolHost,
            )
            .await
            .unwrap();
        assert_eq!(execution.stdout, "done\n");
        assert!(
            matches!(
                execution.result.interruption,
                Some(PythonWorkerError::ExitCutOff(_))
            ),
            "{:?}",
            execution.result.interruption
        );
    }

    /// The printout reaches the sink as the bytes the program wrote, text
    /// or not.
    #[tokio::test]
    async fn a_printout_that_is_not_text_arrives_as_written() {
        let runtime = unsandboxed_test_runtime(5);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let mut stdout = Vec::new();
        let result = runtime
            .execute_python_with_timeout(
                &mut worker,
                "import sys\nsys.stdout.buffer.write(b'caf\\xe9 \\xff\\xfe end')\n",
                Path::new("/tmp"),
                &NoopToolHost,
                Duration::from_secs(5),
                std::future::pending(),
                &mut stdout,
            )
            .await
            .unwrap();
        assert_eq!(result.traceback, None);
        assert_eq!(stdout, b"caf\xe9 \xff\xfe end");
    }

    /// A printout whose reading fails is said to be incomplete, though the
    /// program itself ran to its end.
    #[tokio::test]
    async fn a_failed_printout_read_is_told_apart_from_a_finished_one() {
        struct Failing;
        #[async_trait]
        impl PrintoutSink for Failing {
            async fn drain(
                &mut self,
                stream: &mut (dyn AsyncRead + Unpin + Send),
            ) -> std::io::Result<()> {
                let mut first = [0u8; 1];
                stream.read_exact(&mut first).await?;
                Err(std::io::Error::other("disk full"))
            }
        }
        let runtime = unsandboxed_test_runtime(5);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let result = runtime
            .execute_python_with_timeout(
                &mut worker,
                "print('written')",
                Path::new("/tmp"),
                &NoopToolHost,
                Duration::from_secs(5),
                std::future::pending(),
                &mut Failing,
            )
            .await
            .unwrap();
        assert!(result.interruption.is_none(), "{:?}", result.interruption);
        assert!(
            result
                .output_incomplete
                .as_deref()
                .is_some_and(|reason| reason.contains("disk full")),
            "{:?}",
            result.output_incomplete
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn aborting_an_execution_that_owns_the_worker_terminates_it() {
        let runtime = unsandboxed_test_runtime(10);
        let mut worker = runtime.spawn_ready_worker(false).await.unwrap();
        let pid = worker.pid();
        let directory = TempDir::new().unwrap();
        let host = Arc::new(BlockingToolHost::default());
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

        tokio::time::timeout(Duration::from_secs(5), host.dispatched.notified())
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

        assert_eq!(execution.result.exception_type, None);
        assert_eq!(execution.result.traceback, None);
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
                name: &str,
                arguments: Value,
            ) -> Result<Value, WorkerToolError> {
                assert_eq!(name, "shell");
                assert_eq!(
                    arguments,
                    serde_json::json!({
                        "command": "echo waiting", "timeout_secs": 600, "needs": ["login:mail"],
                    })
                );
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
                "print(swage.shell('echo waiting', timeout_secs=600, needs=['login:mail'])['output'])",
                directory.path(),
                &SlowToolHost,
            )
            .await
            .expect("the program finishes after its nested call");
        assert_eq!(
            execution.result.exception_type, None,
            "{:?}",
            execution.result.traceback
        );
        assert_eq!(execution.stdout, "answered\n");
    }

    #[tokio::test]
    async fn execution_timeout_force_kills_the_worker_before_returning() {
        let runtime = unsandboxed_test_runtime(1);
        let mut worker = runtime
            .spawn_ready_worker(false)
            .await
            .expect("worker should start");

        let mut stdout = Vec::new();
        let execution = runtime
            .run_payload_with_timeout(
                &mut worker,
                ExecutePayload::PythonExecute {
                    code: "print(42, end='')\nwhile True:\n    pass\n".to_string(),
                    working_directory: "/tmp".to_string(),
                    environment: Default::default(),
                },
                Duration::from_secs(1),
                &NoopToolHost,
                std::future::pending(),
                &mut stdout,
            )
            .await;

        let execution = execution.unwrap();
        assert_eq!(stdout, b"42");
        assert!(matches!(
            execution.interruption,
            Some(PythonWorkerError::ExecutionTimeout(1))
        ));

        tokio::time::timeout(Duration::from_secs(2), async {
            while worker.child.is_running() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("timed-out worker should be terminated promptly");
    }

    /// Whether it ends before it connects or after, a worker that ends as it
    /// starts is said to have ended, without waiting out the start-up limit.
    #[tokio::test]
    async fn a_worker_that_ends_as_it_starts_is_said_to_have_ended() {
        let temp_dir = TempDir::new().unwrap();
        let python = unsandboxed_test_runtime(1).runtime.executable_path.clone();
        let connects = format!(
            "exec {} -c 'import os, socket\nsocket.socket(socket.AF_UNIX).connect(os.environ[\"SWAGE_PYTHON_WORKER_SOCKET\"])'",
            python.display()
        );
        for (name, ends) in [
            (
                "at-once",
                "echo 'no permissions to create a namespace' >&2; exit 3",
            ),
            ("connected", connects.as_str()),
        ] {
            let script = temp_dir.path().join(name);
            fs::write(&script, format!("#!/bin/sh\n{ends}\n")).unwrap();
            fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let runtime = custom_test_runtime(script, 30, BTreeMap::new());
            let started = Instant::now();
            let error = runtime.spawn_ready_worker(false).await.err().unwrap();
            assert!(
                error.to_string().contains("ended before it was ready"),
                "{name}: {error}"
            );
            assert_eq!(
                error.to_string().contains("no permissions to create"),
                name == "at-once",
                "{name}: {error}"
            );
            assert!(started.elapsed() < Duration::from_secs(20), "{name}");
        }
    }

    /// A worker that says it is ready and never connects its printout is
    /// given up at the start-up limit, and ended.
    #[tokio::test]
    async fn startup_timeout_covers_the_printout_connection() {
        let temp_dir = TempDir::new().expect("temp dir");
        let pid_file = temp_dir.path().join("worker-pid");
        let python = unsandboxed_test_runtime(1).runtime.executable_path.clone();
        let script_path = temp_dir.path().join("ready-worker.sh");
        fs::write(
            &script_path,
            format!(
                "#!/bin/sh\necho $$ > \"$SWAGE_TEST_PID_FILE\"\nexec {} -c 'import os, socket, time\ns = socket.socket(socket.AF_UNIX)\ns.connect(os.environ[\"SWAGE_PYTHON_WORKER_SOCKET\"])\ns.sendall(b\"{{\\\"type\\\": \\\"ready\\\"}}\\n\")\ntime.sleep(30)'\n",
                python.display()
            ),
        )
        .expect("script should be written");
        fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
            .expect("script should be executable");
        let runtime = custom_test_runtime(
            script_path,
            1,
            BTreeMap::from([(
                "SWAGE_TEST_PID_FILE".to_string(),
                pid_file.display().to_string(),
            )]),
        );

        let started = Instant::now();
        let result = runtime.spawn_ready_worker(false).await;

        assert!(
            matches!(result, Err(PythonWorkerError::StartupTimeout(1))),
            "{:?}",
            result.err()
        );
        // The ready message was read, so the second wait timed out.
        assert!(started.elapsed() >= Duration::from_secs(1));
        let pid = fs::read_to_string(&pid_file).expect("the worker started");
        assert!(gone(pid.trim()).await, "the worker outlived its start-up");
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
