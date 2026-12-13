//! Sandbox policy projected from the shared wire contract.

pub use swage_protocol::hosting::sandbox::{
    SandboxPolicyError as SandboxConfigError, SubstitutedFile,
};
pub use swage_protocol::sandbox::SandboxPolicy as SandboxConfig;

use serde_json::Value;
use std::time::Duration;
use swage_core::ToolError;

/// Bound an agent's override independently of the operator's default.
pub const MAX_TOOL_TIMEOUT_SECS: u64 = 3600;
pub const MAX_SHELL_TIMEOUT_SECS: u64 = MAX_TOOL_TIMEOUT_SECS;
pub const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(300);

/// The command and the sandbox waiting for its reply must agree on the deadline.
pub fn shell_timeout(params: &Value, default: Duration) -> Result<Duration, ToolError> {
    tool_timeout(params, "shell", default)
}

/// Shared by the executor and its caller so a longer operation can still reply.
pub fn tool_timeout(params: &Value, name: &str, default: Duration) -> Result<Duration, ToolError> {
    let Some(value) = params.get("timeout_secs") else {
        return Ok(default);
    };
    value
        .as_u64()
        .filter(|seconds| (1..=MAX_TOOL_TIMEOUT_SECS).contains(seconds))
        .map(Duration::from_secs)
        .ok_or_else(|| ToolError::InvalidParameters {
            name: name.into(),
            message: format!(
                "timeout_secs must be a whole number from 1 to {MAX_TOOL_TIMEOUT_SECS}"
            ),
        })
}

/// Leave room for cleanup and the reply on exchanges with their own time
/// budget. Startup and unrelated calls keep their own deadlines.
pub(crate) fn reply_timeout(config: &SandboxConfig, name: &str, params: &Value) -> Duration {
    let default = match name {
        "file_search" | "file_list" => DISCOVERY_TIMEOUT,
        "shell" => Duration::from_secs(config.tool_runtime.as_ref().map_or_else(
            || swage_protocol::client::settings::ToolConfig::default().shell_timeout_secs,
            |settings| settings.shell_timeout_secs,
        )),
        _ => return config.tool_call_timeout,
    };
    match tool_timeout(params, name, default) {
        Ok(limit) => config
            .tool_call_timeout
            .max(limit.saturating_add(config.shutdown_grace_period)),
        Err(_) => config.tool_call_timeout, // The child refuses invalid arguments immediately.
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        time::Duration,
    };

    use super::*;

    #[test]
    fn build_with_working_directory_succeeds() {
        let config = SandboxConfig::builder()
            .working_directory("/tmp/agent-workspace")
            .build()
            .expect("build should succeed when working_directory is set");

        assert_eq!(config.working_directory, Path::new("/tmp/agent-workspace"));
    }

    #[test]
    fn the_working_directory_is_read_only_until_named_as_a_write_path() {
        let read_only = SandboxConfig::builder()
            .working_directory("/tmp/agent")
            .build()
            .unwrap();
        assert!(!read_only.working_directory_is_writable());
        assert!(read_only.write_paths.is_empty());
        assert!(read_only.read_only_paths.is_empty());
        assert!(read_only.masked_paths.is_empty());

        let writable = SandboxConfig::builder()
            .working_directory("/tmp/agent")
            .write_path("/tmp/agent")
            .build()
            .unwrap();
        assert!(writable.working_directory_is_writable());
    }

    #[test]
    fn defaults_are_sensible() {
        let config = SandboxConfig::builder()
            .working_directory("/tmp/agent")
            .build()
            .unwrap();

        assert_eq!(config.shutdown_grace_period, Duration::from_secs(5));
        assert_eq!(config.tool_call_timeout, Duration::from_secs(30));
    }

    #[test]
    fn timed_exchanges_wait_for_their_effective_deadline_and_cleanup() {
        let mut config = SandboxConfig::builder()
            .working_directory("/work")
            .build()
            .unwrap();
        let params = serde_json::json!({"timeout_secs": 600});
        let omitted = serde_json::json!({});
        assert_eq!(
            reply_timeout(&config, "shell", &omitted),
            Duration::from_secs(305)
        );
        for name in ["file_list", "file_search"] {
            assert_eq!(
                reply_timeout(&config, name, &omitted),
                Duration::from_secs(305)
            );
            assert_eq!(
                reply_timeout(&config, name, &params),
                Duration::from_secs(605)
            );
        }
        config.tool_runtime = Some(swage_protocol::client::settings::ToolConfig {
            shell_timeout_secs: 75,
            ..Default::default()
        });
        assert_eq!(
            reply_timeout(&config, "shell", &omitted),
            Duration::from_secs(80)
        );
        assert_eq!(
            reply_timeout(&config, "shell", &params),
            Duration::from_secs(605)
        );
        assert_eq!(
            reply_timeout(&config, "shell", &serde_json::json!({"timeout_secs": 1})),
            Duration::from_secs(30)
        );
        assert_eq!(
            reply_timeout(&config, "echo", &params),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn timeouts_can_be_overridden() {
        let config = SandboxConfig::builder()
            .working_directory("/tmp/agent")
            .shutdown_grace_period(Duration::from_secs(10))
            .tool_call_timeout(Duration::from_secs(15))
            .build()
            .unwrap();

        assert_eq!(config.shutdown_grace_period, Duration::from_secs(10));
        assert_eq!(config.tool_call_timeout, Duration::from_secs(15));
    }

    #[test]
    fn each_path_set_is_kept_in_order_without_duplicates() {
        let config = SandboxConfig::builder()
            .working_directory("/tmp/agent")
            .write_path("/tmp/agent")
            .write_path("/home/u/.cache")
            .write_path("/tmp/agent")
            .read_only_path("/tmp/agent/vendored")
            .masked_path("/home/u/.ssh")
            .masked_path("/home/u/.ssh")
            .build()
            .unwrap();

        assert_eq!(
            config.write_paths,
            vec![PathBuf::from("/tmp/agent"), PathBuf::from("/home/u/.cache")]
        );
        assert_eq!(
            config.read_only_paths,
            vec![PathBuf::from("/tmp/agent/vendored")]
        );
        assert_eq!(config.masked_paths, vec![PathBuf::from("/home/u/.ssh")]);
    }

    #[test]
    fn build_fails_without_working_directory() {
        match SandboxConfig::builder().build() {
            Err(SandboxConfigError::MissingField { field }) => {
                assert_eq!(field, "working_directory");
            }
            Ok(_) => panic!("expected Err(MissingField), but build succeeded"),
        }
    }

    #[test]
    fn config_round_trips_through_json_for_the_child() {
        let config = SandboxConfig::builder()
            .working_directory("/tmp/agent")
            .write_path("/tmp/agent")
            .masked_path("/home/u/.ssh")
            .build()
            .unwrap();

        let json = serde_json::to_string(&config).unwrap();
        let decoded: SandboxConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.working_directory, config.working_directory);
        assert_eq!(decoded.write_paths, config.write_paths);
        assert_eq!(decoded.masked_paths, config.masked_paths);
    }
}
