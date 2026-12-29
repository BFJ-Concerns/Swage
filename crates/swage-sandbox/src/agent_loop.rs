//! Agent process entry point — the main loop running inside the sandbox.
//!
//! Connects to the host via the Unix socket path from the SWAGE_IPC_SOCKET
//! environment variable, sends a ready signal, then processes incoming
//! messages. Tools execute in the child process.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::Value;
use swage_core::{SandboxError, ToolError};
use swage_tool::call_stop::CallStop;
use swage_tool::context::{ToolContext, UserInfo};
use swage_tool::tool::Tool;
use tokio::net::UnixStream;

use crate::ipc::agent::AgentConnection;
use crate::ipc::message::{ErrorCategory, IpcMessage};
use crate::ipc::transport::IpcTransport;

/// Read the host-provided configuration used by sandbox-mode tool setup.
pub fn child_sandbox_config_from_env() -> Result<Option<crate::config::SandboxConfig>, SandboxError>
{
    let Some(config_json) = std::env::var(crate::SANDBOX_CONFIG_ENV).ok() else {
        return Ok(None);
    };

    serde_json::from_str(&config_json)
        .map(Some)
        .map_err(|error| SandboxError::SpawnFailed {
            message: format!("invalid {}: {error}", crate::SANDBOX_CONFIG_ENV),
        })
}

/// Whether [`confine_process`] has run here.
static CONFINED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Put this process under the Landlock rules the sandbox config in
/// `SWAGE_SANDBOX_CONFIG_JSON` describes, and under the socket filter where
/// it refuses a port; nothing when the variable is unset, or the second time.
/// Both persist across `exec`, so a process that applies them and then execs
/// another program hands that program the reach the sandboxed agent gets.
///
/// The rules hold the calling thread and what it starts. The host binary
/// calls this before it starts any other thread, so no thread of the agent
/// is left outside them for a command to work through.
pub fn confine_process() -> Result<(), SandboxError> {
    use std::sync::atomic::Ordering;
    if CONFINED.load(Ordering::SeqCst) {
        return Ok(());
    }
    if let Some(config) = child_sandbox_config_from_env()? {
        confine_to(&config)?;
        CONFINED.store(true, Ordering::SeqCst);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn confine_to(config: &crate::config::SandboxConfig) -> Result<(), SandboxError> {
    if let Some(look) = &config.looks_only {
        if !crate::landlock::KernelRefusals::holds_to_looking() {
            return Err(SandboxError::SpawnFailed {
                message: "this machine cannot keep a command from changing anything".into(),
            });
        }
        crate::landlock::LandlockRuleset::looking(look)?.apply()?;
        return crate::look_filter::apply();
    }
    let status = crate::landlock::LandlockRuleset::new(config).apply()?;
    // The filter closes the ways round a port Landlock refuses. Where the
    // kernel lacks either, `tcp_ports` is false: the port is reported as
    // reachable, though Landlock may still refuse a plain connection to it.
    if !config.refused_ports.is_empty() && crate::landlock::KernelRefusals::here().tcp_ports {
        crate::socket_filter::apply()?;
    }
    tracing::debug!(?status, "child sandbox policy applied");
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn confine_to(_: &crate::config::SandboxConfig) -> Result<(), SandboxError> {
    Ok(())
}

// ---------------------------------------------------------------------------
// Sandbox tool context
// ---------------------------------------------------------------------------

/// Minimal `ToolContext` supplied to tools running inside the sandboxed process.
///
/// The agent process has no access to session storage, so identifiers are
/// fixed sentinel values. Tools should rely on `working_directory` for any
/// path operations.
struct SandboxToolContext {
    stop: CallStop,
    working_directory: PathBuf,
    tool_output_directory: Option<PathBuf>,
    environment: Vec<(String, String)>,
    // Allowed paths are empty by default; the Landlock layer enforces kernel-
    // level restrictions, so the context doesn't need to duplicate them.
}

impl ToolContext for SandboxToolContext {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn agent_id(&self) -> &str {
        "sandbox"
    }

    fn session_id(&self) -> &str {
        "sandbox"
    }

    fn call_stop(&self) -> Option<&CallStop> {
        Some(&self.stop)
    }

    fn working_directory(&self) -> &Path {
        &self.working_directory
    }

    fn tool_output_directory(&self) -> Option<&Path> {
        self.tool_output_directory.as_deref()
    }

    fn call_environment(&self) -> &[(String, String)] {
        &self.environment
    }

    fn allowed_paths(&self) -> &[PathBuf] {
        &[]
    }

    fn user_info(&self) -> Option<&UserInfo> {
        None
    }
}

// ---------------------------------------------------------------------------
// Internal loop — accepts a pre-built connection for testability
// ---------------------------------------------------------------------------

/// Core message loop shared by the public entry point and unit tests.
///
/// Sends `Ready`, then dispatches incoming messages until `Shutdown` arrives:
///
/// A request returns a tool result, or a matching error if dispatch is
/// refused. A cancel stops a matching execution and is ignored after it
/// answers. Shutdown ends the loop after acknowledgement. Unexpected frames
/// get a protocol error.
///
/// This function is `pub(crate)` so tests can inject a pre-connected
/// `AgentConnection` without touching the filesystem or environment.
pub(crate) async fn run_loop(
    mut conn: AgentConnection,
    tools: Vec<Box<dyn Tool>>,
) -> Result<(), SandboxError> {
    let config = child_sandbox_config_from_env()?;
    let tool_output_directory = config
        .as_ref()
        .and_then(|config| config.tool_output_directory.clone());
    let working_directory = config
        .map(|config| config.working_directory)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")));

    // Index tools by name for O(1) lookup per request.
    let tool_map: HashMap<String, Box<dyn Tool>> = tools
        .into_iter()
        .map(|t| (t.name().to_owned(), t))
        .collect();

    // Signal readiness before entering the dispatch loop.
    conn.send_ready().await?;

    loop {
        match conn.receive_message().await? {
            IpcMessage::ToolCallRequest {
                request_id,
                tool_name,
                parameters,
                environment,
            } => {
                match tool_map.get(&tool_name) {
                    Some(tool) => {
                        let ctx = SandboxToolContext {
                            stop: CallStop::default(),
                            working_directory: working_directory.clone(),
                            tool_output_directory: tool_output_directory.clone(),
                            environment: environment.into_iter().collect(),
                        };
                        let start = Instant::now();
                        let outcome = execute_until_cancelled(
                            &mut conn,
                            &request_id,
                            &ctx.stop,
                            tool.execute(parameters, &ctx),
                        )
                        .await?;
                        let duration_ms = start.elapsed().as_millis() as u64;

                        match outcome {
                            ToolOutcome::Finished(Ok(output)) => {
                                conn.send_tool_result(request_id, output, duration_ms, None)
                                    .await?;
                            }
                            ToolOutcome::Finished(Err(e)) => {
                                // Tool ran but errored — send a result with the error
                                // field set so the host can surface the failure.
                                conn.send_tool_result(
                                    request_id,
                                    Value::Null,
                                    duration_ms,
                                    Some(e.to_string()),
                                )
                                .await?;
                            }
                            ToolOutcome::Cancelled => {
                                conn.send_tool_result(
                                    request_id,
                                    Value::Null,
                                    duration_ms,
                                    Some(crate::ipc::message::TOOL_CALL_CANCELLED.into()),
                                )
                                .await?;
                            }
                            ToolOutcome::ShutdownRequested => {
                                conn.send_shutdown_ack().await?;
                                break;
                            }
                        }
                    }
                    None => {
                        conn.send_error(
                            Some(request_id),
                            ErrorCategory::ToolExecution,
                            format!("unknown tool: {tool_name}"),
                        )
                        .await?;
                    }
                }
            }

            IpcMessage::Shutdown => {
                conn.send_shutdown_ack().await?;
                break;
            }

            // The call it names already finished; its result is on its way.
            IpcMessage::ToolCallCancel { .. } => {}

            // Any other variant (Ready, ShutdownAck, etc.) is
            // unexpected in the inbound direction — report it and continue.
            unexpected => {
                conn.send_error(
                    None,
                    ErrorCategory::Protocol,
                    format!("unexpected message in agent loop: {unexpected:?}"),
                )
                .await?;
            }
        }
    }

    Ok(())
}

/// How a tool execution ended.
enum ToolOutcome {
    Finished(Result<Value, ToolError>),
    /// The host cancelled the call; the execution was dropped.
    Cancelled,
    /// The host asked the agent to exit; the execution was dropped.
    ShutdownRequested,
}

/// A tool attending Stop can return what it collected before cancellation.
/// Drop other executions immediately and bound the wait for an answer.
async fn execute_until_cancelled(
    conn: &mut AgentConnection,
    request_id: &str,
    stop: &CallStop,
    execution: impl Future<Output = Result<Value, ToolError>>,
) -> Result<ToolOutcome, SandboxError> {
    tokio::pin!(execution);
    loop {
        tokio::select! {
            biased;
            result = &mut execution => return Ok(ToolOutcome::Finished(result)),
            message = conn.receive_message() => match message? {
                IpcMessage::ToolCallCancel { request_id: cancelled } if cancelled == request_id => {
                    if let Some(deadline) = stop.raise()
                        && let Ok(result) = tokio::time::timeout_at(deadline, execution).await
                        && stop.reported_cut_off().is_none()
                    {
                        return Ok(ToolOutcome::Finished(result));
                    }
                    return Ok(ToolOutcome::Cancelled);
                }
                // A cancel for an earlier call that has already been answered.
                IpcMessage::ToolCallCancel { .. } => {}
                IpcMessage::Shutdown => return Ok(ToolOutcome::ShutdownRequested),
                unexpected => {
                    conn.send_error(
                        None,
                        ErrorCategory::Protocol,
                        format!("unexpected message during tool execution: {unexpected:?}"),
                    )
                    .await?;
                }
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Run the agent's main loop inside a sandboxed child process.
///
/// Reads `SWAGE_IPC_SOCKET` from the environment, connects to the host's
/// Unix domain socket, then delegates to [`run_loop`]. Returns when the host
/// sends a `Shutdown` signal.
///
/// `tools` is the set of tools the agent can execute. The caller constructs
/// them before calling this function — typically the binary's sandbox-mode
/// entry point.
pub async fn run_agent_loop(tools: Vec<Box<dyn Tool>>) -> Result<(), SandboxError> {
    confine_process()?;

    // The one route to the network: a bridge on this namespace's loopback to
    // the host's proxy socket, named in the environment every command this
    // process starts inherits. Set before any other task runs, so nothing
    // reads the environment while it changes.
    if let Some(bridge) = crate::egress::start_egress_bridge() {
        for (name, value) in bridge.environment() {
            // Safety: the loop's own tasks are not yet spawned, and the
            // runtime's workers read no environment variable concurrently.
            unsafe { std::env::set_var(name, value) };
        }
        tracing::debug!(address = %bridge.address, "egress bridge listening");
    }

    let socket_path = std::env::var("SWAGE_IPC_SOCKET").map_err(|_| SandboxError::IpcError {
        message: "SWAGE_IPC_SOCKET environment variable not set".into(),
    })?;

    let stream = UnixStream::connect(&socket_path)
        .await
        .map_err(|e| SandboxError::IpcError {
            message: format!("failed to connect to host socket at {socket_path}: {e}"),
        })?;

    let conn = AgentConnection::new(IpcTransport::new(stream));

    run_loop(conn, tools).await
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Run a child command under the same Landlock and network bridge as tools.
/// With no bridge to keep running, the governor becomes the program (its
/// pid, its signals, its exit), so whoever started the governor holds the
/// program itself; with one, it waits on the program and answers its exit
/// code, and the program is killed if the governor ends first.
pub async fn run_sandboxed_command(args: Vec<std::ffi::OsString>) -> Result<i32, SandboxError> {
    confine_process()?;
    let bridge = crate::egress::start_egress_bridge();
    let (program, arguments) = args
        .split_first()
        .ok_or_else(|| SandboxError::SpawnFailed {
            message: "sandbox command is missing".into(),
        })?;
    if bridge.is_none() {
        use std::os::unix::process::CommandExt;
        let error = std::process::Command::new(program).args(arguments).exec();
        return Err(SandboxError::SpawnFailed {
            message: format!("failed to exec {}: {error}", program.to_string_lossy()),
        });
    }
    let mut command = tokio::process::Command::new(program);
    command.args(arguments);
    if let Some(bridge) = &bridge {
        command.envs(bridge.environment());
    }
    // Without a sandbox's process namespace nothing else would end the
    // program with the governor that whoever started it holds. Linux sends
    // this as the thread that started the program ends: here the governor's
    // main thread, which its caller blocks on this function.
    #[cfg(target_os = "linux")]
    // Safety: prctl is async-signal-safe; this runs between fork and exec in
    // the child process.
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let status = command
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .status()
        .await
        .map_err(|error| SandboxError::SpawnFailed {
            message: error.to_string(),
        })?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use serde_json::{Value, json};
    use swage_core::ToolError;
    use swage_tool::context::ToolContext;
    use swage_tool::tool::Tool;
    use tokio::net::UnixStream;

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::run_loop;
    use crate::ipc::agent::AgentConnection;
    use crate::ipc::message::{ErrorCategory, IpcMessage};
    use crate::ipc::transport::IpcTransport;

    // -- Test helpers ---------------------------------------------------------

    fn make_connection_pair() -> (AgentConnection, IpcTransport) {
        let (agent_stream, host_stream) = UnixStream::pair().unwrap();
        (
            AgentConnection::new(IpcTransport::new(agent_stream)),
            IpcTransport::new(host_stream),
        )
    }

    /// Failing tool — always returns an error.
    struct FailingTool;

    #[async_trait]
    impl Tool for FailingTool {
        fn name(&self) -> &str {
            "fail"
        }
        fn description(&self) -> &str {
            "Always errors."
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        async fn execute(
            &self,
            _params: Value,
            _ctx: &dyn ToolContext,
        ) -> Result<Value, ToolError> {
            Err(ToolError::ExecutionFailed {
                name: "fail".into(),
                message: "intentional failure".into(),
            })
        }
    }

    /// Tool that never finishes on its own and records when its execution is
    /// dropped — the moment a real tool's processes would be stopped. One
    /// that attends its stop says it will answer one, and then never does.
    struct HangingTool {
        started: Arc<tokio::sync::Notify>,
        dropped: Arc<AtomicBool>,
        attends_stop: bool,
    }

    struct SetOnDrop(Arc<AtomicBool>);

    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl Tool for HangingTool {
        fn name(&self) -> &str {
            "hang"
        }
        fn description(&self) -> &str {
            "Never returns."
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        async fn execute(&self, _params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
            let _attended = self.attends_stop.then(|| {
                ctx.call_stop()
                    .expect("the loop gives each call a stop")
                    .attend()
            });
            let _running = SetOnDrop(Arc::clone(&self.dropped));
            self.started.notify_one();
            std::future::pending().await
        }
    }

    // -- Tests ----------------------------------------------------------------

    #[tokio::test]
    async fn loop_sends_ready_on_start() {
        let (conn, mut host) = make_connection_pair();

        let loop_handle = tokio::spawn(async move { run_loop(conn, vec![]).await });

        // The first message from the agent should be Ready.
        let first_msg = host.receive().await.unwrap();
        assert!(matches!(first_msg, IpcMessage::Ready));

        // Send Shutdown to end the loop cleanly.
        host.send(&IpcMessage::Shutdown).await.unwrap();
        let ack = host.receive().await.unwrap();
        assert!(matches!(ack, IpcMessage::ShutdownAck));

        loop_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn loop_cancel_drops_running_tool_and_answers_cancelled() {
        let (conn, mut host) = make_connection_pair();
        let dropped = Arc::new(AtomicBool::new(false));
        let started = Arc::new(tokio::sync::Notify::new());
        let tool = HangingTool {
            started: Arc::clone(&started),
            dropped: Arc::clone(&dropped),
            attends_stop: false,
        };
        let loop_handle = tokio::spawn(async move { run_loop(conn, vec![Box::new(tool)]).await });
        let _ = host.receive().await.unwrap();

        host.send(&IpcMessage::ToolCallRequest {
            request_id: "req-hang".into(),
            tool_name: "hang".into(),
            parameters: json!({}),
            environment: Default::default(),
        })
        .await
        .unwrap();
        started.notified().await;
        host.send(&IpcMessage::ErrorMessage {
            request_id: Some("req-hang".into()),
            category: ErrorCategory::ToolExecution,
            description: "host-side diagnostic".into(),
        })
        .await
        .unwrap();
        let reply = host.receive_timeout(Duration::from_secs(5)).await.unwrap();
        assert!(matches!(
            reply,
            IpcMessage::ErrorMessage {
                category: ErrorCategory::Protocol,
                ..
            }
        ));
        assert!(!dropped.load(Ordering::SeqCst));

        host.send(&IpcMessage::ToolCallCancel {
            request_id: "req-hang".into(),
        })
        .await
        .unwrap();

        let reply = host
            .receive_timeout(Duration::from_secs(5))
            .await
            .expect("a cancelled call must be answered promptly");
        match reply {
            IpcMessage::ToolCallResult {
                request_id, error, ..
            } => {
                assert_eq!(request_id, "req-hang");
                assert_eq!(error.as_deref(), Some("tool call cancelled"));
            }
            other => panic!("expected ToolCallResult, got {other:?}"),
        }
        assert!(
            dropped.load(Ordering::SeqCst),
            "the running execution must be dropped so its processes stop"
        );

        // The loop keeps serving after a cancel.
        host.send(&IpcMessage::Shutdown).await.unwrap();
        assert!(matches!(
            host.receive().await.unwrap(),
            IpcMessage::ShutdownAck
        ));
        loop_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn loop_handles_shutdown_cleanly() {
        let (conn, mut host) = make_connection_pair();

        let loop_handle = tokio::spawn(async move { run_loop(conn, vec![]).await });

        // Consume Ready.
        let _ = host.receive().await.unwrap();

        // Send Shutdown — loop should send ShutdownAck and exit.
        host.send(&IpcMessage::Shutdown).await.unwrap();

        let ack = host.receive().await.unwrap();
        assert!(matches!(ack, IpcMessage::ShutdownAck));

        let result = loop_handle.await.unwrap();
        assert!(result.is_ok(), "loop should return Ok after shutdown");
    }

    #[tokio::test]
    async fn loop_executes_tool_and_sends_result() {
        let (conn, mut host) = make_connection_pair();

        let loop_handle = tokio::spawn(async move {
            run_loop(
                conn,
                vec![Box::new(
                    swage_tool::fixtures::EchoTool::accepting_any_object(),
                )],
            )
            .await
        });

        // Consume Ready.
        let _ = host.receive().await.unwrap();

        // Send a tool call request.
        host.send(&IpcMessage::ToolCallRequest {
            request_id: "req-1".into(),
            tool_name: "echo".into(),
            parameters: json!({"text": "hello sandbox"}),
            environment: Default::default(),
        })
        .await
        .unwrap();

        // Agent should execute and send back the result.
        let result_msg = host.receive().await.unwrap();
        match result_msg {
            IpcMessage::ToolCallResult {
                request_id,
                output,
                error,
                ..
            } => {
                assert_eq!(request_id, "req-1");
                assert_eq!(output, json!({"text": "hello sandbox"}));
                assert!(error.is_none());
            }
            other => panic!("expected ToolCallResult, got {other:?}"),
        }

        // Shut down.
        host.send(&IpcMessage::Shutdown).await.unwrap();
        let _ = host.receive().await.unwrap();
        loop_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn loop_sends_error_message_for_unknown_tool() {
        let (conn, mut host) = make_connection_pair();

        let loop_handle = tokio::spawn(async move { run_loop(conn, vec![]).await });

        let _ = host.receive().await.unwrap();

        host.send(&IpcMessage::ToolCallRequest {
            request_id: "req-2".into(),
            tool_name: "nonexistent_tool".into(),
            parameters: json!({}),
            environment: Default::default(),
        })
        .await
        .unwrap();

        let err_msg = host.receive().await.unwrap();
        match err_msg {
            IpcMessage::ErrorMessage {
                request_id,
                category,
                description,
            } => {
                assert_eq!(request_id, Some("req-2".into()));
                assert_eq!(category, ErrorCategory::ToolExecution);
                assert!(description.contains("nonexistent_tool"));
            }
            other => panic!("expected ErrorMessage, got {other:?}"),
        }

        host.send(&IpcMessage::Shutdown).await.unwrap();
        let _ = host.receive().await.unwrap();
        loop_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn loop_sends_tool_result_with_error_on_execution_failure() {
        let (conn, mut host) = make_connection_pair();

        let loop_handle =
            tokio::spawn(async move { run_loop(conn, vec![Box::new(FailingTool)]).await });

        let _ = host.receive().await.unwrap();

        host.send(&IpcMessage::ToolCallRequest {
            request_id: "req-3".into(),
            tool_name: "fail".into(),
            parameters: json!({}),
            environment: Default::default(),
        })
        .await
        .unwrap();

        // Tool execution failed — agent should still send a ToolCallResult
        // with the error field set, so the host can surface the failure.
        let result_msg = host.receive().await.unwrap();
        match result_msg {
            IpcMessage::ToolCallResult {
                request_id, error, ..
            } => {
                assert_eq!(request_id, "req-3");
                assert!(
                    error.is_some(),
                    "error field should be set on execution failure"
                );
                assert!(error.unwrap().contains("intentional failure"));
            }
            other => panic!("expected ToolCallResult, got {other:?}"),
        }

        host.send(&IpcMessage::Shutdown).await.unwrap();
        let _ = host.receive().await.unwrap();
        loop_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn loop_reports_protocol_error_for_unexpected_message() {
        let (conn, mut host) = make_connection_pair();

        let loop_handle = tokio::spawn(async move { run_loop(conn, vec![]).await });

        let _ = host.receive().await.unwrap();

        // Send an unexpected message type (Ready is only valid agent→host).
        host.send(&IpcMessage::Ready).await.unwrap();

        let err_msg = host.receive().await.unwrap();
        match err_msg {
            IpcMessage::ErrorMessage { category, .. } => {
                assert_eq!(category, ErrorCategory::Protocol);
            }
            other => panic!("expected ErrorMessage, got {other:?}"),
        }

        host.send(&IpcMessage::Shutdown).await.unwrap();
        let _ = host.receive().await.unwrap();
        loop_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn loop_measures_tool_duration() {
        let (conn, mut host) = make_connection_pair();

        let loop_handle = tokio::spawn(async move {
            run_loop(
                conn,
                vec![Box::new(
                    swage_tool::fixtures::EchoTool::accepting_any_object(),
                )],
            )
            .await
        });

        let _ = host.receive().await.unwrap();

        host.send(&IpcMessage::ToolCallRequest {
            request_id: "req-time".into(),
            tool_name: "echo".into(),
            parameters: json!({"x": 1}),
            environment: Default::default(),
        })
        .await
        .unwrap();

        let result = host.receive().await.unwrap();
        match result {
            // Verify duration_ms field is present and is a reasonable value.
            IpcMessage::ToolCallResult { duration_ms, .. } => {
                // An echo tool should complete far under any sane timeout.
                assert!(
                    duration_ms < 5_000,
                    "duration_ms should be reasonable, got {duration_ms}"
                );
            }
            other => panic!("expected ToolCallResult, got {other:?}"),
        }

        host.send(&IpcMessage::Shutdown).await.unwrap();
        let _ = host.receive().await.unwrap();
        loop_handle.await.unwrap().unwrap();
    }

    /// A tool that attends its stop and never answers holds the loop only
    /// until the answer is due: the cancelled call is answered then, its
    /// execution dropped, and the loop takes its next call.
    #[tokio::test]
    async fn a_stop_attended_but_never_answered_frees_the_loop_at_the_deadline() {
        let (conn, mut host) = make_connection_pair();
        let dropped = Arc::new(AtomicBool::new(false));
        let started = Arc::new(tokio::sync::Notify::new());
        let tool = HangingTool {
            started: Arc::clone(&started),
            dropped: Arc::clone(&dropped),
            attends_stop: true,
        };
        let loop_handle = tokio::spawn(async move {
            run_loop(conn, vec![Box::new(tool), Box::new(FailingTool)]).await
        });
        let _ = host.receive().await.unwrap();

        host.send(&IpcMessage::ToolCallRequest {
            request_id: "req-hang".into(),
            tool_name: "hang".into(),
            parameters: json!({}),
            environment: Default::default(),
        })
        .await
        .unwrap();
        started.notified().await;
        let cancelled_at = tokio::time::Instant::now();
        host.send(&IpcMessage::ToolCallCancel {
            request_id: "req-hang".into(),
        })
        .await
        .unwrap();
        let reply = host
            .receive_timeout(Duration::from_secs(5))
            .await
            .expect("the cancelled call is answered at the deadline");
        let waited = cancelled_at.elapsed();
        match reply {
            IpcMessage::ToolCallResult {
                request_id, error, ..
            } => {
                assert_eq!(request_id, "req-hang");
                assert_eq!(error.as_deref(), Some("tool call cancelled"));
            }
            other => panic!("expected ToolCallResult, got {other:?}"),
        }
        assert!(
            waited >= swage_tool::call_stop::STOP_ANSWER_WAIT - Duration::from_millis(20),
            "the loop gave up before the answer was due: {waited:?}"
        );
        assert!(
            waited < Duration::from_secs(2),
            "the loop waited past the deadline: {waited:?}"
        );
        assert!(dropped.load(Ordering::SeqCst));

        host.send(&IpcMessage::ToolCallRequest {
            request_id: "req-next".into(),
            tool_name: "fail".into(),
            parameters: json!({}),
            environment: Default::default(),
        })
        .await
        .unwrap();
        match host.receive_timeout(Duration::from_secs(5)).await.unwrap() {
            IpcMessage::ToolCallResult { request_id, .. } => assert_eq!(request_id, "req-next"),
            other => panic!("expected ToolCallResult, got {other:?}"),
        }

        host.send(&IpcMessage::Shutdown).await.unwrap();
        assert!(matches!(
            host.receive().await.unwrap(),
            IpcMessage::ShutdownAck
        ));
        loop_handle.await.unwrap().unwrap();
    }
}
