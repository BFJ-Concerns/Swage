//! BubblewrapSandbox — full Sandbox trait implementation for Linux.
//!
//! Spawns agents inside bubblewrap with namespace isolation and IPC-mediated
//! tool dispatch. Landlock is applied by the child process
//! after bubblewrap has exec'd the agent binary.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use swage_core::SandboxError;
use tokio::sync::Mutex;

use crate::bubblewrap::command::build_bwrap_command;
use crate::config::SandboxConfig;
use crate::egress::{EgressProxy, EgressSetup};
use crate::ipc::host;
use crate::ipc::message::IpcMessage;
use crate::ipc::transport::IpcTransport;
use crate::process::{ChildProcessManager, cleanup_failed_startup_process};
use crate::resolve_agent_binary;
use crate::sandbox::{Sandbox, ToolCallResult};
use crate::socket::SocketManager;

// ---------------------------------------------------------------------------
// Sandbox stderr
// ---------------------------------------------------------------------------

/// How much of the sandbox's stderr a startup failure quotes.
const STDERR_TAIL_BYTES: usize = 4096;

/// How long a startup failure waits for the exited sandbox's stderr to close.
const STDERR_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Drains the sandbox's stderr for its whole life — relaying each line to the
/// host's log so the pipe never fills — and keeps a bounded tail for a
/// startup failure to quote.
struct StderrRelay {
    tail: Arc<std::sync::Mutex<String>>,
    task: tokio::task::JoinHandle<()>,
}

impl StderrRelay {
    /// Waits briefly for the pipe to close, then returns the captured tail.
    async fn finish(self) -> String {
        let _ = tokio::time::timeout(STDERR_DRAIN_TIMEOUT, self.task).await;
        let tail = self
            .tail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tail.trim().to_string()
    }
}

/// The startup error for a sandbox that exited before `stage` completed,
/// naming its exit status and quoting the tail of its stderr.
async fn exited_during_startup(
    exit: Result<std::process::ExitStatus, SandboxError>,
    stderr: Option<StderrRelay>,
    stage: &str,
) -> SandboxError {
    let status = match exit {
        Ok(status) => status.to_string(),
        Err(error) => error.to_string(),
    };
    let output = match stderr {
        Some(relay) => relay.finish().await,
        None => String::new(),
    };
    let cause = if output.is_empty() {
        "no error output".to_string()
    } else {
        output
    };
    SandboxError::SpawnFailed {
        message: format!("sandbox agent exited before {stage} ({status}): {cause}"),
    }
}

fn spawn_stderr_relay(stderr: tokio::process::ChildStderr) -> StderrRelay {
    use tokio::io::AsyncBufReadExt;

    let tail = Arc::new(std::sync::Mutex::new(String::new()));
    let captured = Arc::clone(&tail);
    let task = tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            tracing::warn!(target: "swage_sandbox::agent", "{line}");
            let mut tail = captured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            tail.push_str(&line);
            tail.push('\n');
            if tail.len() > STDERR_TAIL_BYTES {
                let mut cut = tail.len() - STDERR_TAIL_BYTES;
                while !tail.is_char_boundary(cut) {
                    cut += 1;
                }
                tail.drain(..cut);
            }
        }
    });
    StderrRelay { tail, task }
}

// ---------------------------------------------------------------------------
// BubblewrapSandbox
// ---------------------------------------------------------------------------

/// Bubblewrap-based process isolation for Linux.
///
/// Bubblewrap isolates the PID, mount, user, IPC and UTS namespaces. It also
/// isolates the network namespace unless the policy shares the host network.
/// The child receives a constructed environment, which excludes inherited
/// provider credentials by default.
///
/// `execute_tool` takes `&self` to satisfy the Sandbox trait, so the
/// transport is protected by a `Mutex` for interior mutability.
pub struct BubblewrapSandbox {
    config: SandboxConfig,
    /// The policy and recorder the egress proxy runs with; `None` leaves the
    /// sandbox with no route to the network.
    egress: Option<EgressSetup>,
    // Populated after spawn_agent.
    egress_proxy: Mutex<Option<EgressProxy>>,
    socket_manager: Mutex<Option<SocketManager>>,
    process: Mutex<Option<ChildProcessManager>>,
    // Mutex for interior mutability: execute_tool receives &self but must
    // send/receive on the transport. Populated after spawn_agent. Shared so
    // an abandoned tool call can keep it while its cancel is sent.
    transport: Arc<Mutex<Option<IpcTransport>>>,
}

impl BubblewrapSandbox {
    /// Create a new bubblewrap sandbox.
    ///
    /// The sandbox is not yet running — call `spawn_agent` to start it.
    /// Returns `SandboxError::Unavailable` at spawn time if `bwrap` is not
    /// installed on the host.
    pub fn new(config: SandboxConfig) -> Self {
        Self {
            config,
            egress: None,
            egress_proxy: Mutex::new(None),
            socket_manager: Mutex::new(None),
            process: Mutex::new(None),
            transport: Arc::new(Mutex::new(None)),
        }
    }

    /// Give the sandbox a route to the network: a recording proxy deciding
    /// each destination by `setup`'s policy.
    pub fn with_egress(mut self, setup: EgressSetup) -> Self {
        self.egress = Some(setup);
        self
    }

    /// Test-only constructor that injects a pre-built transport.
    ///
    /// Allows unit tests to exercise the IPC dispatch loop without spawning a
    /// real bwrap process. Not part of the public API.
    #[cfg(test)]
    pub(crate) fn with_transport(config: SandboxConfig, transport: IpcTransport) -> Self {
        Self {
            config,
            egress: None,
            egress_proxy: Mutex::new(None),
            socket_manager: Mutex::new(None),
            process: Mutex::new(None),
            transport: Arc::new(Mutex::new(Some(transport))),
        }
    }
}

/// Whether bubblewrap could not make a mount. A mount is over a file found
/// just before, so one removed since, such as a local socket whose server
/// has ended, stops the whole sandbox, and finding them again mends it.
fn could_not_mount(error: &SandboxError) -> bool {
    matches!(error, SandboxError::SpawnFailed { message } if message.contains("bwrap: Can't"))
}

impl BubblewrapSandbox {
    /// Builds the `bwrap` command in the constructed environment, and waits for
    /// the agent's `Ready` signal before returning.
    // Timeout only cancels `listener.accept()` while startup owns the socket and
    // child process; the timeout arm immediately tears down that child.
    async fn start_agent(&mut self) -> Result<(), SandboxError> {
        // Create the IPC socket before spawning so the child can connect.
        let (socket_manager, listener) = SocketManager::create("swage-sandbox")?;
        let socket_path = socket_manager.path().to_path_buf();

        // Determine the agent binary — the host re-execs itself in sandbox mode.
        let agent_binary = resolve_agent_binary()?;

        // The egress proxy starts before the child so its socket can be bound
        // in; it lives as long as the sandbox.
        let egress_proxy = match &self.egress {
            Some(setup) => Some(EgressProxy::start(setup.clone())?),
            None => None,
        };

        // Build the bwrap command with namespace isolation and mount config.
        // The socket paths are injected via --setenv in the command builder.
        let mut cmd = build_bwrap_command(
            &self.config,
            &socket_path,
            egress_proxy.as_ref().map(EgressProxy::socket_path),
            &agent_binary,
        )?;

        // Capture stderr so a sandbox that dies before connecting reports why.
        cmd.stderr(std::process::Stdio::piped());

        let mut process = ChildProcessManager::spawn(cmd)?;
        tracing::debug!(pid = process.pid(), "bubblewrap sandbox agent spawned");
        let mut stderr = process.take_stderr().map(spawn_stderr_relay);

        // Accept the agent's incoming connection, unless the sandbox exits
        // first — waiting out the timeout then would only hide the cause.
        let accepted = tokio::select! {
            accepted = tokio::time::timeout(self.config.tool_call_timeout, listener.accept()) => accepted,
            exit = process.wait_for_exit() => {
                return Err(exited_during_startup(exit, stderr, "connecting").await);
            }
        };
        let (stream, _addr) = match accepted {
            Ok(Ok(connection)) => connection,
            Ok(Err(error)) => {
                cleanup_failed_startup_process(
                    process,
                    self.config.shutdown_grace_period,
                    "failed to shut down bubblewrap sandbox after IPC accept error",
                )
                .await;
                return Err(SandboxError::SpawnFailed {
                    message: format!("IPC accept failed: {error}"),
                });
            }
            Err(_) => {
                cleanup_failed_startup_process(
                    process,
                    self.config.shutdown_grace_period,
                    "failed to shut down bubblewrap sandbox after IPC accept timeout",
                )
                .await;
                return Err(SandboxError::SpawnFailed {
                    message: "timed out waiting for sandbox agent IPC connection".into(),
                });
            }
        };

        let mut transport = IpcTransport::new(stream);

        // Wait for the agent to signal it is initialised and ready.
        let msg = match transport
            .receive_timeout(self.config.tool_call_timeout)
            .await
        {
            Ok(message) => message,
            Err(error) => {
                // A handshake broken by the sandbox exiting reports why it
                // exited, not the closed connection that followed.
                if let Ok(exit) =
                    tokio::time::timeout(STDERR_DRAIN_TIMEOUT, process.wait_for_exit()).await
                {
                    return Err(
                        exited_during_startup(exit, stderr.take(), "reporting ready").await,
                    );
                }
                cleanup_failed_startup_process(
                    process,
                    self.config.shutdown_grace_period,
                    "failed to shut down bubblewrap sandbox after startup handshake error",
                )
                .await;
                return Err(error);
            }
        };

        match msg {
            IpcMessage::Ready => {}
            IpcMessage::ErrorMessage { description, .. } => {
                cleanup_failed_startup_process(
                    process,
                    self.config.shutdown_grace_period,
                    "failed to shut down bubblewrap sandbox after startup error message",
                )
                .await;
                return Err(SandboxError::IpcError {
                    message: format!("agent error during startup: {description}"),
                });
            }
            other => {
                cleanup_failed_startup_process(
                    process,
                    self.config.shutdown_grace_period,
                    "failed to shut down bubblewrap sandbox after unexpected startup message",
                )
                .await;
                return Err(SandboxError::IpcError {
                    message: format!("expected Ready signal, got: {other:?}"),
                });
            }
        }

        *self.socket_manager.get_mut() = Some(socket_manager);
        *self.egress_proxy.get_mut() = egress_proxy;
        *self.process.get_mut() = Some(process);
        *self.transport.lock().await = Some(transport);

        Ok(())
    }
}

#[async_trait]
impl Sandbox for BubblewrapSandbox {
    /// Spawn the agent inside a bubblewrap sandbox.
    async fn spawn_agent(&mut self) -> Result<(), SandboxError> {
        match self.start_agent().await {
            Err(error) if could_not_mount(&error) => {
                tracing::debug!(%error, "starting the sandbox again");
                self.start_agent().await
            }
            started => started,
        }
    }

    /// Dispatch a tool call to the sandboxed agent.
    ///
    /// A result or an error carrying this request's ID settles the call.
    async fn execute_tool_in_call(
        &self,
        tool_name: &str,
        params: Value,
        stop: Option<&swage_tool::call_stop::CallStop>,
        environment: &[(String, String)],
    ) -> Result<ToolCallResult, SandboxError> {
        host::execute_tool(
            &self.transport,
            crate::config::reply_timeout(&self.config, tool_name, &params),
            tool_name,
            params,
            stop,
            environment,
        )
        .await
    }

    /// Send a shutdown signal, wait for acknowledgement, and clean up.
    ///
    /// Idempotent — silently succeeds if the agent has already terminated or
    /// was never spawned.
    async fn shutdown(&self) -> Result<(), SandboxError> {
        let transport_opt = self.transport.lock().await.take();

        if let Some(mut transport) = transport_opt
            && let Err(error) =
                host::shutdown(&mut transport, self.config.shutdown_grace_period).await
        {
            tracing::warn!("sandbox shutdown handshake failed: {error}");
        }

        crate::sandbox::finish_shutdown(
            crate::sandbox::shutdown_process(&self.process, self.config.shutdown_grace_period),
            &self.socket_manager,
            &self.egress_proxy,
        )
        .await
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use serde_json::json;
    use swage_core::SandboxError;
    use tokio::net::UnixStream;

    use super::BubblewrapSandbox;
    use crate::config::SandboxConfig;
    use crate::ipc::message::IpcMessage;
    use crate::ipc::transport::IpcTransport;
    use crate::sandbox::Sandbox;

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    fn test_config() -> SandboxConfig {
        SandboxConfig::builder()
            .working_directory(std::env::temp_dir())
            .tool_call_timeout(Duration::from_secs(5))
            .shutdown_grace_period(Duration::from_secs(2))
            .build()
            .unwrap()
    }

    fn startup_timeout_config() -> SandboxConfig {
        SandboxConfig::builder()
            .working_directory(std::env::temp_dir())
            .tool_call_timeout(Duration::from_millis(50))
            .shutdown_grace_period(Duration::from_millis(250))
            .build()
            .unwrap()
    }

    fn write_non_connecting_bwrap_script(dir: &Path) -> (PathBuf, PathBuf) {
        let pid_file = dir.join("bwrap.pid");
        let script_path = dir.join("bwrap");
        crate::fixtures::write_executable(
            &script_path,
            &format!(
                "#!/bin/sh\necho $$ > '{}'\nexec /bin/sleep 60\n",
                pid_file.display()
            ),
        );
        (script_path, pid_file)
    }

    fn read_pid(pid_file: &Path) -> u32 {
        fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap()
    }

    fn is_pid_running(pid: u32) -> bool {
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }

    /// Creates a BubblewrapSandbox wired to the host side of a socket pair.
    /// Returns the sandbox and the mock "agent" transport for injecting messages.
    fn sandbox_with_mock_agent() -> (BubblewrapSandbox, IpcTransport) {
        let (host_stream, agent_stream) = UnixStream::pair().unwrap();
        let sandbox =
            BubblewrapSandbox::with_transport(test_config(), IpcTransport::new(host_stream));
        (sandbox, IpcTransport::new(agent_stream))
    }

    #[tokio::test]
    async fn cancelled_receive_keeps_partial_frame_for_next_call() {
        use tokio::io::AsyncWriteExt;
        let (host, peer) = UnixStream::pair().unwrap();
        let sandbox = BubblewrapSandbox::with_transport(test_config(), IpcTransport::new(host));
        let (read, mut write) = peer.into_split();
        let mut read = tokio::io::BufReader::new(read);
        let first = sandbox.execute_tool("echo", json!({}));
        let peer = async {
            let mut line = String::new();
            tokio::io::AsyncBufReadExt::read_line(&mut read, &mut line)
                .await
                .unwrap();
            let request: IpcMessage = serde_json::from_str(&line).unwrap();
            let IpcMessage::ToolCallRequest { request_id, .. } = request else {
                panic!("expected request")
            };
            let frame = serde_json::to_vec(&IpcMessage::ToolCallResult {
                request_id,
                output: json!("old"),
                duration_ms: 1,
                error: None,
            })
            .unwrap();
            write.write_all(&frame[..8]).await.unwrap();
            frame
        };
        let (cancelled, frame) = tokio::join!(
            tokio::time::timeout(std::time::Duration::from_millis(50), first),
            peer
        );
        assert!(cancelled.is_err());
        write.write_all(&frame[8..]).await.unwrap();
        write.write_all(b"\n").await.unwrap();
        let peer = async {
            loop {
                let mut line = String::new();
                tokio::io::AsyncBufReadExt::read_line(&mut read, &mut line)
                    .await
                    .unwrap();
                if let IpcMessage::ToolCallRequest { request_id, .. } =
                    serde_json::from_str(&line).unwrap()
                {
                    let frame = serde_json::to_vec(&IpcMessage::ToolCallResult {
                        request_id,
                        output: json!("fresh"),
                        duration_ms: 1,
                        error: None,
                    })
                    .unwrap();
                    write.write_all(&frame).await.unwrap();
                    write.write_all(b"\n").await.unwrap();
                    break;
                }
            }
        };
        let (result, ()) = tokio::join!(sandbox.execute_tool("echo", json!({})), peer);
        assert_eq!(
            result
                .expect("a split late result must not corrupt the next call")
                .output,
            json!("fresh")
        );
    }

    #[tokio::test]
    async fn spawn_agent_timeout_kills_spawned_bwrap_child() {
        let _env_guard = crate::SANDBOX_TEST_ENV_LOCK.lock().await;
        let temp_dir = tempfile::tempdir().unwrap();
        let (_script_path, pid_file) = write_non_connecting_bwrap_script(temp_dir.path());
        let previous_path = std::env::var_os("PATH");
        let test_path = match &previous_path {
            Some(path) => {
                let mut paths = vec![temp_dir.path().to_path_buf()];
                paths.extend(std::env::split_paths(path));
                std::env::join_paths(paths).unwrap()
            }
            None => temp_dir.path().as_os_str().to_owned(),
        };
        unsafe { std::env::set_var("PATH", test_path) };

        let mut sandbox = BubblewrapSandbox::new(startup_timeout_config());
        let result = sandbox.spawn_agent().await;

        match previous_path {
            Some(value) => unsafe { std::env::set_var("PATH", value) },
            None => unsafe { std::env::remove_var("PATH") },
        }

        assert!(
            result.is_err(),
            "spawn should time out when bwrap child never connects"
        );
        let pid = read_pid(&pid_file);
        assert!(
            !is_pid_running(pid),
            "timed-out bubblewrap startup should terminate and reap child process {pid}"
        );
    }

    /// Runs `spawn_agent` with `script` installed as `bwrap` at the front of
    /// `PATH`, returning the startup result and how long it took.
    async fn spawn_with_fake_bwrap(
        script: &str,
    ) -> (Result<(), SandboxError>, std::time::Duration) {
        let temp_dir = tempfile::tempdir().unwrap();
        let script_path = temp_dir.path().join("bwrap");
        crate::fixtures::write_executable(&script_path, script);
        let previous_path = std::env::var_os("PATH");
        let test_path = match &previous_path {
            Some(path) => {
                let mut paths = vec![temp_dir.path().to_path_buf()];
                paths.extend(std::env::split_paths(path));
                std::env::join_paths(paths).unwrap()
            }
            None => temp_dir.path().as_os_str().to_owned(),
        };
        unsafe { std::env::set_var("PATH", test_path) };

        let mut sandbox = BubblewrapSandbox::new(test_config());
        let started = std::time::Instant::now();
        let result = sandbox.spawn_agent().await;
        let elapsed = started.elapsed();

        match previous_path {
            Some(value) => unsafe { std::env::set_var("PATH", value) },
            None => unsafe { std::env::remove_var("PATH") },
        }
        (result, elapsed)
    }

    fn assert_startup_quotes_cause(result: Result<(), SandboxError>, elapsed: Duration) {
        let error = result.expect_err("a sandbox that exits during startup must fail it");
        assert!(
            error
                .to_string()
                .contains("failed to connect to host socket at /x.sock"),
            "startup error must quote the sandbox's own cause: {error}"
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "startup must fail when the sandbox exits, not after the {:?} timeout (took {elapsed:?})",
            test_config().tool_call_timeout
        );
    }

    #[tokio::test]
    async fn spawn_agent_reports_the_exited_sandbox_stderr_without_waiting_out_the_timeout() {
        let _env_guard = crate::SANDBOX_TEST_ENV_LOCK.lock().await;
        let (result, elapsed) = spawn_with_fake_bwrap(
            "#!/bin/sh\necho 'Error: failed to connect to host socket at /x.sock: No such file or directory' >&2\nexit 1\n",
        )
        .await;
        assert_startup_quotes_cause(result, elapsed);
    }

    #[tokio::test]
    async fn a_start_that_lost_a_file_it_mounts_over_is_tried_once_more() {
        let _env_guard = crate::SANDBOX_TEST_ENV_LOCK.lock().await;
        let (result, _) = spawn_with_fake_bwrap(
            "#!/bin/sh\necho start >> \"$0.starts\"\n\
             echo \"bwrap: Can't create file /x.sock: Read-only file system\" >&2\n\
             echo \"starts: $(grep -c start \"$0.starts\")\" >&2\nexit 1\n",
        )
        .await;
        let error = result.unwrap_err().to_string();
        assert!(error.contains("starts: 2"), "{error}");
    }

    #[tokio::test]
    async fn spawn_agent_reports_the_sandbox_stderr_when_it_exits_after_connecting() {
        let _env_guard = crate::SANDBOX_TEST_ENV_LOCK.lock().await;
        // Connects to the socket named in bwrap's --setenv arguments, then
        // exits with a diagnostic before ever sending Ready.
        let (result, elapsed) = spawn_with_fake_bwrap(
            r#"#!/usr/bin/env python3
import socket, sys, time
args = sys.argv[1:]
path = args[args.index("SWAGE_IPC_SOCKET") + 1]
s = socket.socket(socket.AF_UNIX)
s.connect(path)
time.sleep(0.1)
sys.stderr.write("Error: failed to connect to host socket at /x.sock: No such file or directory\n")
sys.exit(1)
"#,
        )
        .await;
        assert_startup_quotes_cause(result, elapsed);
    }

    // -----------------------------------------------------------------------
    // Platform — spawn without bwrap
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn spawn_agent_fails_gracefully_without_bwrap() {
        let _env_guard = crate::SANDBOX_TEST_ENV_LOCK.lock().await;
        // This test only asserts when bwrap is absent — when present, the real
        // spawn path runs. We verify the error variant on the failure path.
        use crate::bubblewrap::find_bwrap;

        if find_bwrap().is_err() {
            let mut sandbox = BubblewrapSandbox::new(test_config());
            let result = sandbox.spawn_agent().await;
            assert!(result.is_err(), "spawn should fail without bwrap");
            match result.unwrap_err() {
                SandboxError::Unavailable { .. } => {}
                other => panic!("expected Unavailable, got {other:?}"),
            }
        }
    }

    // -----------------------------------------------------------------------
    // execute_tool — dispatch loop
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn execute_tool_returns_result_on_tool_call_result() {
        let (sandbox, mut agent) = sandbox_with_mock_agent();

        let sandbox_handle =
            tokio::spawn(
                async move { sandbox.execute_tool("echo", json!({"text": "hello"})).await },
            );

        // Receive ToolCallRequest.
        let msg = agent.receive().await.unwrap();
        let req_id = match &msg {
            IpcMessage::ToolCallRequest { request_id, .. } => request_id.clone(),
            other => panic!("expected ToolCallRequest, got {other:?}"),
        };

        // Send ToolCallResult.
        agent
            .send(&IpcMessage::ToolCallResult {
                request_id: req_id,
                output: json!("hello"),
                duration_ms: 10,
                error: None,
            })
            .await
            .unwrap();

        let result = sandbox_handle.await.unwrap().unwrap();
        assert_eq!(result.output, json!("hello"));
        assert_eq!(result.duration_ms, 10);
        assert!(result.error.is_none());
    }

    #[tokio::test]
    async fn execute_tool_returns_error_on_error_message() {
        let (sandbox, mut agent) = sandbox_with_mock_agent();

        let sandbox_handle =
            tokio::spawn(async move { sandbox.execute_tool("bad_tool", json!({})).await });

        // Receive the request.
        let _ = agent.receive().await.unwrap();

        // Agent sends an error.
        agent
            .send(&IpcMessage::ErrorMessage {
                request_id: None,
                category: crate::ipc::message::ErrorCategory::ToolExecution,
                description: "tool execution context unavailable".into(),
            })
            .await
            .unwrap();

        let result = sandbox_handle.await.unwrap();
        assert!(result.is_err());
        match result.unwrap_err() {
            SandboxError::IpcError { message } => {
                assert!(message.contains("tool execution context unavailable"));
            }
            other => panic!("expected IpcError, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn execute_tool_before_spawn_returns_unavailable() {
        let sandbox = BubblewrapSandbox::new(test_config());

        let result = sandbox.execute_tool("echo", json!({})).await;
        assert!(result.is_err(), "expected error before spawn_agent");
        match result.unwrap_err() {
            SandboxError::Unavailable { .. } => {}
            other => panic!("expected SandboxError::Unavailable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dropped_execute_tool_cancels_the_call_and_skips_its_late_result() {
        let (sandbox, mut agent) = sandbox_with_mock_agent();
        let sandbox = std::sync::Arc::new(sandbox);

        // The turn is cancelled while the call is in flight: its future drops.
        let abandoned = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            sandbox.execute_tool("shell", json!({"command": "sleep 300"})),
        );
        let abandoned_id = tokio::join!(abandoned, async {
            match agent.receive().await.unwrap() {
                IpcMessage::ToolCallRequest { request_id, .. } => request_id,
                other => panic!("expected ToolCallRequest, got {other:?}"),
            }
        })
        .1;

        match agent
            .receive_timeout(std::time::Duration::from_secs(5))
            .await
            .expect("the agent must be told the call was cancelled")
        {
            IpcMessage::ToolCallCancel { request_id } => assert_eq!(request_id, abandoned_id),
            other => panic!("expected ToolCallCancel, got {other:?}"),
        }

        // The agent answers the cancelled call after the host has moved on;
        // the next call must still receive its own result.
        let next = tokio::spawn({
            let sandbox = std::sync::Arc::clone(&sandbox);
            async move { sandbox.execute_tool("echo", json!({})).await }
        });
        agent
            .send(&IpcMessage::ToolCallResult {
                request_id: abandoned_id,
                output: json!("stale"),
                duration_ms: 1,
                error: None,
            })
            .await
            .unwrap();
        let next_id = match agent.receive().await.unwrap() {
            IpcMessage::ToolCallRequest { request_id, .. } => request_id,
            other => panic!("expected ToolCallRequest, got {other:?}"),
        };
        agent
            .send(&IpcMessage::ToolCallResult {
                request_id: next_id,
                output: json!("fresh"),
                duration_ms: 1,
                error: None,
            })
            .await
            .unwrap();

        let result = next.await.unwrap().expect("next call must not desync");
        assert_eq!(result.output, json!("fresh"));
    }

    #[tokio::test]
    async fn execute_tool_returns_error_on_request_id_mismatch() {
        let (sandbox, mut agent) = sandbox_with_mock_agent();

        let sandbox_handle =
            tokio::spawn(async move { sandbox.execute_tool("echo", json!({})).await });

        // Receive the request (we'll ignore the request_id intentionally).
        let _ = agent.receive().await.unwrap();

        // Send a result with a wrong request ID.
        agent
            .send(&IpcMessage::ToolCallResult {
                request_id: "wrong-id".into(),
                output: json!("oops"),
                duration_ms: 1,
                error: None,
            })
            .await
            .unwrap();

        let result = sandbox_handle.await.unwrap();
        assert!(result.is_err());
        match result.unwrap_err() {
            SandboxError::IpcError { message } => {
                assert!(
                    message.contains("mismatch"),
                    "error should mention mismatch; got: {message}"
                );
            }
            other => panic!("expected IpcError, got {other:?}"),
        }
    }

    // -----------------------------------------------------------------------
    // shutdown — idempotency
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn shutdown_before_spawn_is_idempotent() {
        let sandbox = BubblewrapSandbox::new(test_config());
        sandbox
            .shutdown()
            .await
            .expect("shutdown before spawn must succeed");
    }

    #[tokio::test]
    async fn shutdown_sends_shutdown_and_awaits_ack() {
        let (sandbox, mut agent) = sandbox_with_mock_agent();

        let shutdown_handle = tokio::spawn(async move { sandbox.shutdown().await });

        // Agent side: receive Shutdown and respond with Ack.
        let msg = agent.receive().await.unwrap();
        assert!(matches!(msg, IpcMessage::Shutdown));
        agent.send(&IpcMessage::ShutdownAck).await.unwrap();

        shutdown_handle
            .await
            .unwrap()
            .expect("shutdown must succeed");
    }

    #[tokio::test]
    async fn shutdown_tolerates_missing_ack() {
        let config = SandboxConfig::builder()
            .working_directory(std::env::temp_dir())
            .shutdown_grace_period(Duration::from_millis(50))
            .tool_call_timeout(Duration::from_secs(5))
            .build()
            .unwrap();

        let (host_stream, _agent_stream) = UnixStream::pair().unwrap();
        let sandbox = BubblewrapSandbox::with_transport(config, IpcTransport::new(host_stream));

        // _agent_stream kept alive but sends nothing — host will time out.
        sandbox
            .shutdown()
            .await
            .expect("shutdown must succeed even without ShutdownAck");
    }
}
