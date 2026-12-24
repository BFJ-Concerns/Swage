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

/// What a program on the host needs to reach the operator's keyring and
/// signer — a git credential helper, a signing program, or a command that
/// runs one: the session bus and agents they are reached through.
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
    /// On the host without the sandbox — an agent's command where the
    /// sandbox is off, or one of the operator's own programs the gateway
    /// runs for an agent's request: the operator's proxy, SSH agent and
    /// session too, so it reaches what their own programs reach.
    Host,
    /// On the host, in a program of the operator's that works on the account
    /// they signed in to it with. It takes what [`Self::Host`] does without
    /// the pass-through names: any of those may be a key the program would
    /// use, and bill, in place of that account.
    OperatorAccount,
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
/// development settings, what its placement adds, and the pass-through names
/// where the placement takes them, each where the gateway has it set.
pub fn constructed_environment(placement: CommandPlacement) -> Vec<(OsString, OsString)> {
    let proxy: &[&str] = match placement {
        CommandPlacement::Sandboxed => &[],
        CommandPlacement::Host | CommandPlacement::OperatorAccount => PROXY_VARIABLES,
    };
    let ssh_agent: &[&str] = match placement {
        CommandPlacement::Sandboxed => &[],
        CommandPlacement::Host | CommandPlacement::OperatorAccount => &[SSH_AGENT_VARIABLE],
    };
    let session: &[&str] = match placement {
        CommandPlacement::Host | CommandPlacement::OperatorAccount => OPERATOR_SESSION_VARIABLES,
        CommandPlacement::Sandboxed => &[],
    };
    let passthrough = match placement {
        CommandPlacement::OperatorAccount => Vec::new(),
        CommandPlacement::Sandboxed | CommandPlacement::Host => PASSTHROUGH
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone(),
    };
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
    /// development setting and a listed name are taken, the listed name by
    /// every command but one that works on the operator's own account.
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
        let on_host = constructed_environment(CommandPlacement::Host);
        let on_account = constructed_environment(CommandPlacement::OperatorAccount);
        configure_environment_passthrough(Vec::new());
        unsafe {
            std::env::remove_var("SWAGE_TEST_UNNAMED_CREDENTIAL");
            std::env::remove_var("SWAGE_TEST_LISTED");
        }
        let names: Vec<_> = environment.iter().map(|(name, _)| name.clone()).collect();
        assert!(names.contains(&"SWAGE_TEST_LISTED".into()));
        let without_listed: Vec<_> = on_host
            .into_iter()
            .filter(|(name, _)| name != "SWAGE_TEST_LISTED")
            .collect();
        assert_eq!(on_account, without_listed);
        assert!(!names.contains(&"SWAGE_TEST_UNNAMED_CREDENTIAL".into()));
        if std::env::var_os("PATH").is_some() {
            assert!(names.contains(&"PATH".into()));
        }
    }

    /// A command on the host reaches the operator's SSH agent and session —
    /// the keyring and signer their own programs reach — where a sandboxed
    /// one is given only what its policy names.
    #[test]
    fn a_host_command_reaches_the_operators_agent_and_session() {
        let _lock = crate::SANDBOX_TEST_ENV_LOCK.blocking_lock();
        let names = [
            SSH_AGENT_VARIABLE,
            "DBUS_SESSION_BUS_ADDRESS",
            "XDG_RUNTIME_DIR",
        ];
        let previous: Vec<_> = names.iter().map(std::env::var_os).collect();
        // SAFETY: tests that change the process environment hold the lock.
        unsafe {
            std::env::set_var(SSH_AGENT_VARIABLE, "/run/user/1000/ssh-agent.socket");
            std::env::set_var("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus");
            std::env::set_var("XDG_RUNTIME_DIR", "/run/user/1000");
        }
        let taken = |placement| {
            let environment = constructed_environment(placement);
            names
                .iter()
                .map(|name| environment.iter().any(|(taken, _)| taken == name))
                .collect::<Vec<_>>()
        };
        let host = taken(CommandPlacement::Host);
        let sandboxed = taken(CommandPlacement::Sandboxed);
        unsafe {
            for (name, value) in names.iter().zip(previous) {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
        assert_eq!(host, [true, true, true], "a host command reaches all three");
        assert_eq!(
            sandboxed,
            [false, false, false],
            "a sandboxed one is given none"
        );
    }
}
