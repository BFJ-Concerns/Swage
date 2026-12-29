//! Process-level sandboxing for agent execution.
//!
//! Provides platform-abstracted isolation using bubblewrap and Landlock on Linux,
//! with a fallback mode for unsupported platforms. The host dispatches tool
//! calls over IPC. Every command started for an agent, sandboxed or not, is given
//! the environment [`constructed_environment`] builds rather than the
//! gateway's own, so no credential the gateway holds enters it.

use std::path::PathBuf;

use swage_core::SandboxError;

mod agent_loop;
mod bubblewrap;
mod config;
pub mod egress;
mod environment;
mod fallback;
#[cfg(any(test, feature = "test-fixtures"))]
pub mod fixtures;
mod held_file;
mod held_program;
pub mod ipc;
mod landlock;
mod local_sockets;
mod look_filter;
mod process;
mod sandbox;
mod socket;
mod socket_filter;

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

pub use agent_loop::{child_sandbox_config_from_env, confine_process, run_agent_loop};

/// The flag on which the host binary re-executes as the governor of a
/// sandboxed program: it applies the Landlock rules
/// `SWAGE_SANDBOX_CONFIG_JSON` describes and runs the program
/// ([`run_sandboxed_command`]).
pub const SANDBOX_EXEC_FLAG: &str = "--sandbox-exec";

pub use swage_protocol::sandbox::SANDBOX_CONFIG_ENV;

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

/// The command that runs `source` in a shell that only looks, and only at
/// `look`, over `path`. The person's own Git settings lie outside that, and
/// Git stops at settings it cannot open, so it is told of none.
pub fn looking_shell(
    look: LookOnly,
    source: &str,
    path: &str,
) -> Result<tokio::process::Command, SandboxError> {
    let mut config = SandboxConfig::builder()
        .working_directory("/")
        .build()
        .map_err(|error| SandboxError::SpawnFailed {
            message: error.to_string(),
        })?;
    config.looks_only = Some(look);
    config.environment = [
        ("PATH", path),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_OPTIONAL_LOCKS", "0"),
    ]
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .into();
    governed_command(
        &config,
        std::path::Path::new("sh"),
        &["-c".to_owned(), source.to_owned()],
    )
}
pub use bubblewrap::BubblewrapSandbox;
pub use bubblewrap::{
    ShownSocket, build_bwrap_command_for, find_bwrap, granted_sockets_in, policy_command,
    probe_host, reopened_sockets,
};
pub use config::{
    LookOnly, MAX_SHELL_TIMEOUT_SECS, MAX_TOOL_TIMEOUT_SECS, SandboxConfig, SandboxConfigError,
    SubstitutedFile, shell_timeout, tool_timeout,
};
pub use egress::{
    EgressConnection, EgressPolicy, EgressRecorder, EgressRequest, EgressSetup, EgressVerdict,
    TurnEgress, refused_destination,
};
pub use environment::{
    CommandPlacement, PROXY_VARIABLES, configure_environment_passthrough, construct_environment,
    constructed_environment,
};
pub use fallback::FallbackSandbox;
pub use held_file::HeldFile;
pub use held_program::{HeldProgram, held_program};
pub use landlock::KernelRefusals;
pub use local_sockets::{refuses_socket, sockets_in, sockets_named_in};
pub use process::{ChildProcessManager, cleanup_failed_startup_process};
pub use sandbox::{Sandbox, ToolCallResult};
pub use socket::{SocketManager, runtime_directory};

pub use agent_loop::run_sandboxed_command;
