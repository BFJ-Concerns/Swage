//! Process-level sandboxing for agent execution.
//!
//! Provides platform-abstracted isolation using bubblewrap and Landlock on Linux,
//! with a fallback mode for unsupported platforms. Tool calls are dispatched and
//! LLM requests are proxied through the host via IPC — provider credentials stay on
//! the host. Every command started for an agent, sandboxed or not, is given
//! the environment [`constructed_environment`] builds rather than the
//! gateway's own, so no credential the gateway holds enters it.

use std::path::PathBuf;

use swage_core::SandboxError;

mod agent_loop;
mod bubblewrap;
pub mod completion;
mod config;
pub mod egress;
mod environment;
mod fallback;
#[cfg(target_os = "linux")]
pub mod first_run;
pub mod ipc;
mod landlock;
#[cfg(target_os = "linux")]
pub mod launcher;
pub mod llm_handler;
mod private_bridge;
mod process;
mod provider;
mod sandbox;
mod socket;

pub(crate) const SANDBOX_AGENT_BINARY_ENV: &str = "SWAGE_SANDBOX_AGENT_BINARY";

#[cfg(test)]
pub(crate) static SANDBOX_TEST_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn resolve_agent_binary() -> Result<PathBuf, SandboxError> {
    if let Some(path) = std::env::var_os(SANDBOX_AGENT_BINARY_ENV) {
        return Ok(PathBuf::from(path));
    }

    std::env::current_exe().map_err(|e| SandboxError::SpawnFailed {
        message: format!("cannot determine agent binary path: {e}"),
    })
}

pub use agent_loop::{
    child_sandbox_config_from_env, read_worker_startup, run_agent_loop, run_leased_egress_helper,
    run_leased_tool_worker,
};

/// The flag on which the host binary re-executes as the governor of a
/// sandboxed program: it applies the Landlock rules
/// `SWAGE_SANDBOX_CONFIG_JSON` describes and runs the program
/// ([`run_sandboxed_command`]).
pub const SANDBOX_EXEC_FLAG: &str = "--sandbox-exec";

/// The environment variable that carries the sandbox config to a child.
pub const SANDBOX_CONFIG_ENV: &str = "SWAGE_SANDBOX_CONFIG_JSON";

/// The command that runs `program` with `args` under the Landlock rules
/// `config` describes and nothing else: the host binary re-executes as the
/// governor, applies the rules from the environment and runs the program.
/// For a turn whose sandbox is the permitted fallback — the agent's own
/// boundary there.
pub fn governed_command(
    config: &SandboxConfig,
    program: &std::path::Path,
    args: &[String],
) -> Result<tokio::process::Command, SandboxError> {
    let host = resolve_agent_binary()?;
    let config_json = serde_json::to_string(config).map_err(|error| SandboxError::SpawnFailed {
        message: format!("failed to serialise sandbox config for the governed program: {error}"),
    })?;
    let mut command = tokio::process::Command::new(host);
    command.arg(SANDBOX_EXEC_FLAG).arg(program).args(args);
    // The constructed environment, the policy's own variables, the rules,
    // and what the caller adds — never the gateway's own variables.
    construct_environment(&mut command, CommandPlacement::Sandboxed);
    command.envs(&config.environment);
    command.env(SANDBOX_CONFIG_ENV, config_json);
    if let Some(root) = program.parent() {
        command.current_dir(root);
    }
    Ok(command)
}
pub use bubblewrap::BubblewrapSandbox;
pub use bubblewrap::{build_bwrap_command_for, find_bwrap, policy_command, probe_host};
pub use config::{SandboxConfig, SandboxConfigError, SubstitutedFile};
pub use egress::{
    EgressConnection, EgressPolicy, EgressRecorder, EgressRequest, EgressSetup, EgressVerdict,
};
pub use environment::{
    CommandPlacement, PROXY_VARIABLES, configure_environment_passthrough, construct_environment,
    constructed_environment,
};
pub use fallback::FallbackSandbox;
pub use process::{ChildProcessManager, cleanup_failed_startup_process};
pub use provider::IpcCompletionProvider;
pub use sandbox::{Sandbox, ToolCallResult};
pub use socket::SocketManager;

pub use agent_loop::run_sandboxed_command;
