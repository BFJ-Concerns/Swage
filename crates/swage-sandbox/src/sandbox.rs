//! Sandbox trait — platform-abstracted process isolation.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use swage_core::SandboxError;
use swage_tool::call_stop::CallStop;
use tokio::sync::Mutex;

use crate::egress::EgressProxy;
use crate::socket::SocketManager;

/// Result of a tool call dispatched to a sandboxed agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallResult {
    /// Tool output as JSON.
    pub output: Value,
    /// Execution time in milliseconds.
    pub duration_ms: u64,
    /// Error description if the call failed or was cancelled.
    pub error: Option<String>,
}

impl ToolCallResult {
    /// Creates a successful result with the given output and duration.
    pub fn success(output: Value, duration_ms: u64) -> Self {
        Self {
            output,
            duration_ms,
            error: None,
        }
    }

    /// Creates a failed result with the given error message and duration.
    pub fn failed(error: impl Into<String>, duration_ms: u64) -> Self {
        Self {
            output: Value::Null,
            duration_ms,
            error: Some(error.into()),
        }
    }

    /// Returns true if the tool call completed without an error.
    pub fn is_success(&self) -> bool {
        self.error.is_none()
    }
}

/// Platform-abstracted sandbox for agent process isolation.
///
/// Callers use the same API regardless of platform — Linux with full namespace
/// isolation or fallback mode without it. Implementations are selected at
/// runtime, not compile time.
#[async_trait]
pub trait Sandbox: Send + Sync {
    /// Launch an agent as a sandboxed child process.
    ///
    /// Sets up the IPC socket, spawns the child process, and waits for the
    /// ready signal before returning.
    async fn spawn_agent(&mut self) -> Result<(), SandboxError>;

    /// Dispatch a tool call to the sandboxed agent over IPC.
    ///
    /// Sends the tool name and parameters to the agent process; the agent
    /// executes the tool and returns the result.
    async fn execute_tool(
        &self,
        tool_name: &str,
        params: Value,
    ) -> Result<ToolCallResult, SandboxError> {
        self.execute_tool_in_call(tool_name, params, None, &[])
            .await
    }

    /// Dispatch with what the running call carries: the turn's Stop signal,
    /// if one exists, and the environment its programs have beside the
    /// sandbox's own.
    async fn execute_tool_in_call(
        &self,
        tool_name: &str,
        params: Value,
        stop: Option<&CallStop>,
        environment: &[(String, String)],
    ) -> Result<ToolCallResult, SandboxError>;

    /// Terminate the agent process and clean up resources.
    ///
    /// Sends a shutdown signal, waits for acknowledgement within the grace
    /// period, then forcefully terminates if needed. Idempotent — succeeds
    /// silently if the agent has already terminated.
    async fn shutdown(&self) -> Result<(), SandboxError>;
}

/// Retain the child handle while waiting so a cancelled shutdown can retry.
pub(crate) async fn shutdown_process(
    process: &Mutex<Option<crate::process::ChildProcessManager>>,
    grace_period: std::time::Duration,
) -> Result<(), SandboxError> {
    let mut process = process.lock().await;
    if let Some(child) = process.as_mut() {
        child.graceful_shutdown(grace_period).await?;
        process.take();
    }
    Ok(())
}

/// Release the IPC socket and egress proxy even if the process failed to stop.
pub(crate) async fn finish_shutdown(
    process: impl Future<Output = Result<(), SandboxError>>,
    socket: &Mutex<Option<SocketManager>>,
    egress: &Mutex<Option<EgressProxy>>,
) -> Result<(), SandboxError> {
    let result = process.await;
    drop(socket.lock().await.take());
    drop(egress.lock().await.take());
    result
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn a_failed_process_stop_still_removes_the_ipc_and_egress_sockets() {
        use std::sync::Arc;

        use crate::egress::{
            EgressConnection, EgressPolicy, EgressRecorder, EgressRequest, EgressSetup,
            EgressVerdict,
        };

        struct UnusedEgress;

        #[async_trait]
        impl EgressPolicy for UnusedEgress {
            async fn decide(&self, _: &EgressRequest) -> EgressVerdict {
                unreachable!("no egress connections")
            }
        }

        #[async_trait]
        impl EgressRecorder for UnusedEgress {
            async fn record(&self, _: EgressConnection) -> Result<(), String> {
                unreachable!("no egress connections")
            }
        }

        let (socket, _listener) = SocketManager::create("swage-stop-test").unwrap();
        let proxy = EgressProxy::start(EgressSetup {
            policy: Arc::new(UnusedEgress),
            recorder: Arc::new(UnusedEgress),
            gateway_port: None,
        })
        .unwrap();
        let socket_path = socket.path().to_owned();
        let proxy_path = proxy.socket_path().to_owned();
        let socket = Mutex::new(Some(socket));
        let proxy = Mutex::new(Some(proxy));
        assert!(socket_path.exists() && proxy_path.exists());
        let error = finish_shutdown(
            async {
                Err(SandboxError::SpawnFailed {
                    message: "wait failed".into(),
                })
            },
            &socket,
            &proxy,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("wait failed"));
        assert!(!socket_path.exists() && !proxy_path.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dropped_shutdown_keeps_the_child_available_to_stop_again() {
        use std::process::Stdio;
        use std::time::Duration;

        use tokio::io::{AsyncBufReadExt, BufReader};

        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", "trap '' TERM; echo ready; exec sleep 60"])
            .stdout(Stdio::piped());
        let mut child = crate::process::ChildProcessManager::spawn(command).unwrap();
        let stdout = child.take_stdout().unwrap();
        let ready = BufReader::new(stdout).lines().next_line().await.unwrap();
        assert_eq!(ready.as_deref(), Some("ready"));
        let process = Mutex::new(Some(child));

        assert!(
            tokio::time::timeout(
                Duration::from_millis(10),
                shutdown_process(&process, Duration::from_secs(10)),
            )
            .await
            .is_err()
        );
        assert!(process.lock().await.as_mut().unwrap().is_running());
        shutdown_process(&process, Duration::from_millis(10))
            .await
            .unwrap();
        assert!(process.lock().await.is_none());
    }

    // -- Serde round-trip -----------------------------------------------------

    #[test]
    fn tool_call_result_serialises_to_json() {
        let result = ToolCallResult {
            output: json!({"count": 42}),
            duration_ms: 150,
            error: None,
        };

        let json = serde_json::to_string(&result).expect("serialisation must succeed");
        assert!(json.contains("42"));
        assert!(json.contains("150"));
    }

    #[test]
    fn tool_call_result_deserialises_from_json() {
        let json = r#"{"output":{"count":42},"duration_ms":150,"error":null}"#;
        let result: ToolCallResult =
            serde_json::from_str(json).expect("deserialisation must succeed");

        assert_eq!(result.duration_ms, 150);
        assert!(result.error.is_none());
    }

    #[test]
    fn tool_call_result_serde_round_trip() {
        let original = ToolCallResult {
            output: json!({"key": "value"}),
            duration_ms: 200,
            error: Some("something went wrong".into()),
        };

        let json = serde_json::to_string(&original).unwrap();
        let decoded: ToolCallResult = serde_json::from_str(&json).unwrap();

        assert_eq!(decoded.duration_ms, original.duration_ms);
        assert_eq!(decoded.error, original.error);
        assert_eq!(decoded.output, original.output);
    }

    // -- Constructor helpers --------------------------------------------------

    #[test]
    fn success_constructor_sets_no_error() {
        let result = ToolCallResult::success(json!({"result": "ok"}), 75);

        assert_eq!(result.output, json!({"result": "ok"}));
        assert_eq!(result.duration_ms, 75);
        assert!(result.error.is_none());
        assert!(result.is_success());
    }

    #[test]
    fn failed_constructor_sets_null_output_and_error() {
        let result = ToolCallResult::failed("tool not found", 10);

        assert_eq!(result.output, Value::Null);
        assert_eq!(result.duration_ms, 10);
        assert_eq!(result.error.as_deref(), Some("tool not found"));
        assert!(!result.is_success());
    }

    #[test]
    fn is_success_true_when_no_error() {
        let result = ToolCallResult {
            output: json!(null),
            duration_ms: 0,
            error: None,
        };
        assert!(result.is_success());
    }

    #[test]
    fn is_success_false_when_error_present() {
        let result = ToolCallResult {
            output: json!(null),
            duration_ms: 0,
            error: Some("timeout".into()),
        };
        assert!(!result.is_success());
    }

    // -- Clone + Debug --------------------------------------------------------

    #[test]
    fn tool_call_result_is_clone() {
        let original = ToolCallResult::success(json!(1), 50);
        let clone = original.clone();
        assert_eq!(clone.duration_ms, original.duration_ms);
        assert_eq!(clone.output, original.output);
    }

    #[test]
    fn tool_call_result_is_debug() {
        let result = ToolCallResult::success(json!("hello"), 10);
        let debug = format!("{result:?}");
        assert!(debug.contains("ToolCallResult"));
    }

    // -- Object safety --------------------------------------------------------

    // Verifies the trait is object-safe by constructing a Box<dyn Sandbox>.
    // This is a compile-time check — if the trait is not object-safe, this
    // function will not compile.
    fn _assert_object_safe(_sandbox: Box<dyn Sandbox>) {}
}
