//! The environment every command started for an agent is given.
//!
//! A command never inherits the gateway's own environment, which holds the
//! secret store's key, provider keys and whatever else the gateway was
//! started with. It is built from nothing: the development settings named
//! here, the operator's proxy and SSH agent where the command runs on the host,
//! the operator's session for the operator's own programs, the variables
//! the install lists in `[sandbox] environment_passthrough`,
//! and what the caller adds for the command itself.

use std::ffi::OsString;
use std::sync::RwLock;

/// The gateway's variables every agent command takes: where programs,
/// home, locale, terminal and the operator's tool caches and git
/// configuration are.
const DEVELOPMENT_VARIABLES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "TERM",
    "COLORTERM",
    "TZ",
    "TMPDIR",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    // Where the operator keeps Go's, uv's and npm's caches, which the
    // sandbox policy opens where these name them.
    "GOPATH",
    "GOMODCACHE",
    "GOCACHE",
    "UV_CACHE_DIR",
    "npm_config_cache",
    "NPM_CONFIG_CACHE",
    // Which system and global git configuration the operator uses.
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
];

/// The operator's proxy, which a command on the host's network uses as the
/// operator's own programs do.
pub const PROXY_VARIABLES: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

/// The operator's SSH agent, which a command on the host authenticates
/// through as a sandboxed one does, without reading a key.
const SSH_AGENT_VARIABLE: &str = "SSH_AUTH_SOCK";

/// What the operator's own programs on the host — their git credential
/// helpers and signing programs — also need: the session bus and agents a
/// keyring or a signing key is reached through.
const OPERATOR_SESSION_VARIABLES: &[&str] = &[
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "GNUPGHOME",
    "GPG_AGENT_INFO",
];

/// Where the command runs, which decides what it takes beyond the
/// development settings and the pass-through names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandPlacement {
    /// Inside the sandbox, whose policy names what else it is given.
    Sandboxed,
    /// On the host without the sandbox: the operator's proxy and SSH agent
    /// too.
    Host,
    /// One of the operator's own programs the gateway runs on the host for
    /// an agent's request: the proxy, the SSH agent and the operator's
    /// session too.
    OperatorProgram,
}

/// The install's pass-through names, `[sandbox] environment_passthrough`.
static PASSTHROUGH: RwLock<Vec<String>> = RwLock::new(Vec::new());

/// Set the names every command is also given from the gateway's
/// environment: the install's `[sandbox] environment_passthrough`, set once
/// the gateway has loaded its configuration.
pub fn configure_environment_passthrough(names: Vec<String>) {
    *PASSTHROUGH
        .write()
        .unwrap_or_else(|error| error.into_inner()) = names;
}

/// The gateway's variables a command started for an agent takes: the
/// development settings, what its placement adds, and the configured
/// pass-through names, each where the gateway has it set.
pub fn constructed_environment(placement: CommandPlacement) -> Vec<(OsString, OsString)> {
    let proxy: &[&str] = match placement {
        CommandPlacement::Sandboxed => &[],
        CommandPlacement::Host | CommandPlacement::OperatorProgram => PROXY_VARIABLES,
    };
    let ssh_agent: &[&str] = match placement {
        CommandPlacement::Sandboxed => &[],
        CommandPlacement::Host | CommandPlacement::OperatorProgram => &[SSH_AGENT_VARIABLE],
    };
    let session: &[&str] = match placement {
        CommandPlacement::OperatorProgram => OPERATOR_SESSION_VARIABLES,
        CommandPlacement::Sandboxed | CommandPlacement::Host => &[],
    };
    let passthrough = PASSTHROUGH
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let mut environment: Vec<(OsString, OsString)> = Vec::new();
    let names = DEVELOPMENT_VARIABLES
        .iter()
        .chain(proxy)
        .chain(ssh_agent)
        .chain(session)
        .copied()
        .chain(passthrough.iter().map(String::as_str));
    for name in names {
        if environment.iter().any(|(existing, _)| existing == name) {
            continue;
        }
        if let Some(value) = std::env::var_os(name) {
            environment.push((name.into(), value));
        }
    }
    environment
}

/// Replace `command`'s inherited environment with the constructed one.
/// What the caller sets afterwards is added to it.
pub fn construct_environment(command: &mut tokio::process::Command, placement: CommandPlacement) {
    command.env_clear();
    command.envs(constructed_environment(placement));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A variable the gateway has that nothing names stays behind; a
    /// development setting and a listed name are taken.
    #[test]
    fn only_named_variables_are_taken() {
        let _lock = crate::SANDBOX_TEST_ENV_LOCK.blocking_lock();
        // SAFETY: tests that change the process environment hold the lock.
        unsafe {
            std::env::set_var("SWAGE_TEST_UNNAMED_CREDENTIAL", "kept-out");
            std::env::set_var("SWAGE_TEST_LISTED", "listed");
        }
        configure_environment_passthrough(vec!["SWAGE_TEST_LISTED".to_owned()]);
        let environment = constructed_environment(CommandPlacement::Sandboxed);
        configure_environment_passthrough(Vec::new());
        unsafe {
            std::env::remove_var("SWAGE_TEST_UNNAMED_CREDENTIAL");
            std::env::remove_var("SWAGE_TEST_LISTED");
        }
        let names: Vec<_> = environment.iter().map(|(name, _)| name.clone()).collect();
        assert!(names.contains(&"SWAGE_TEST_LISTED".into()));
        assert!(!names.contains(&"SWAGE_TEST_UNNAMED_CREDENTIAL".into()));
        if std::env::var_os("PATH").is_some() {
            assert!(names.contains(&"PATH".into()));
        }
    }

    /// A command on the host reaches the operator's SSH agent, as a
    /// sandboxed one is given it by its policy.
    #[test]
    fn a_host_command_reaches_the_ssh_agent() {
        let _lock = crate::SANDBOX_TEST_ENV_LOCK.blocking_lock();
        let previous = std::env::var_os(SSH_AGENT_VARIABLE);
        // SAFETY: tests that change the process environment hold the lock.
        unsafe { std::env::set_var(SSH_AGENT_VARIABLE, "/run/user/1000/ssh-agent.socket") };
        let has_agent = |placement| {
            constructed_environment(placement)
                .iter()
                .any(|(name, _)| name == SSH_AGENT_VARIABLE)
        };
        let host = has_agent(CommandPlacement::Host);
        let operator = has_agent(CommandPlacement::OperatorProgram);
        unsafe {
            match previous {
                Some(value) => std::env::set_var(SSH_AGENT_VARIABLE, value),
                None => std::env::remove_var(SSH_AGENT_VARIABLE),
            }
        }
        assert!(host, "an unsandboxed command reaches the agent");
        assert!(operator, "the operator's programs reach the agent");
    }
}
