use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use swage_core::SandboxError;
use swage_sandbox::ToolCallResult;

use super::*;

// -----------------------------------------------------------------------
// Sandbox guard
// -----------------------------------------------------------------------

struct RetryingShutdownSandbox {
    shutdown_attempts: AtomicUsize,
    failures_before_success: usize,
}

impl RetryingShutdownSandbox {
    fn new(failures_before_success: usize) -> Self {
        Self {
            shutdown_attempts: AtomicUsize::new(0),
            failures_before_success,
        }
    }

    fn shutdown_attempts(&self) -> usize {
        self.shutdown_attempts.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Sandbox for RetryingShutdownSandbox {
    async fn spawn_agent(&mut self) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn execute_tool_in_call(
        &self,
        _tool_name: &str,
        _params: serde_json::Value,
        _stop: Option<&swage_tool::call_stop::CallStop>,
        _environment: &[(String, String)],
    ) -> Result<ToolCallResult, SandboxError> {
        unimplemented!("not used by SandboxGuard tests")
    }

    async fn shutdown(&self) -> Result<(), SandboxError> {
        let attempt = self.shutdown_attempts.fetch_add(1, Ordering::SeqCst) + 1;
        if attempt <= self.failures_before_success {
            return Err(SandboxError::SpawnFailed {
                message: "shutdown failed".to_string(),
            });
        }
        Ok(())
    }
}

#[tokio::test]
async fn sandbox_guard_retries_shutdown_after_failure() {
    let sandbox = Arc::new(RetryingShutdownSandbox::new(1));
    let guard = SandboxGuard::new(sandbox.clone());

    assert!(guard.shutdown().await.is_err());
    assert_eq!(sandbox.shutdown_attempts(), 1);

    guard.shutdown().await.unwrap();
    assert_eq!(sandbox.shutdown_attempts(), 2);

    guard.shutdown().await.unwrap();
    assert_eq!(sandbox.shutdown_attempts(), 2);
}
